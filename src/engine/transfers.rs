//! Clipboard and file transfers over the bulk link.

use super::Engine;
use crate::{
    id::{DeviceId, clean_name, random_u64},
    log, platform,
    proto::{Bulk, ClipKind, ClipOffer, Msg, Reply},
    secure::Link,
    transfer::{Incoming, MAX_IN_MEMORY, Plan, Progress, Received, send_bytes, send_files},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::Ordering::Relaxed,
        mpsc::{self, RecvTimeoutError, SyncSender, sync_channel},
    },
    time::Duration,
};

/// Pasted files are kept here until the next start, because the program they are pasted
/// into reads them when it likes.
pub const PASTE_FOLDER: &str = "paste";

/// A file transfer the window can show.
pub struct Transfer {
    pub device: DeviceId,
    pub incoming: bool,
    pub progress: Arc<Progress>,
}

/// Clipboard contents on their way here.
pub struct Pull {
    pub from: DeviceId,
    /// How many bytes may arrive.
    limit: u64,
    done: mpsc::Sender<Option<Received>>,
    progress: Option<Arc<Progress>>,
}

/// Files on their way to another device with the pointer.
pub struct Dragged {
    to: DeviceId,
    token: u64,
    /// Only known once they have been let go.
    pub files: Option<Vec<PathBuf>>,
}

impl Dragged {
    pub fn new(to: DeviceId, token: u64) -> Self {
        Self {
            to,
            token,
            files: None,
        }
    }
}

type Active = HashMap<u64, Incoming>;

impl Engine {
    // -----------------------------------------------------------------------------------
    // Clipboard

    /// Another device copied something, or passes on what a third one copied.
    pub(super) fn offered(&self, from: DeviceId, offer: ClipOffer) {
        if !self.config().settings.share_clipboard {
            return;
        }
        let offer = offer.without_private();
        {
            let mut source = self.clip_source.lock().unwrap();
            if source.is_some_and(|(token, _)| token == offer.token) {
                return; // Already here by another route.
            }
            *source = Some((offer.token, from));
        }
        self.broadcast(&Msg::Clipboard(offer.clone()), Some(from));
        platform::clipboard::set_offer(offer);
    }

    /// Fetches what another device offered, or what was dragged here from it. Blocks the
    /// program that is asking.
    pub(super) fn fetch(&self, token: u64, kind: ClipKind) -> Option<Received> {
        let is_it = |source: &(u64, DeviceId)| source.0 == token;
        let dragged = self.drag_source.lock().unwrap().filter(is_it);
        let copied = self.clip_source.lock().unwrap().filter(is_it);
        let (_, from) = dragged.or(copied)?;
        // The system gives up on programs that take too long to paste.
        let limit = if dragged.is_some() {
            u64::MAX
        } else {
            MAX_IN_MEMORY
        };
        let bulk = self.bulk_of(from)?;
        let id = random_u64();
        let (done, result) = mpsc::channel();
        self.pulls.lock().unwrap().insert(
            id,
            Pull {
                from,
                limit,
                done,
                progress: None,
            },
        );
        bulk.send(Bulk::Pull { id, token, kind }).ok()?;

        // Wait as long as data keeps coming.
        let mut seen = 0;
        loop {
            match result.recv_timeout(Duration::from_secs(8)) {
                Ok(received) => return received,
                Err(RecvTimeoutError::Disconnected) => return None,
                Err(RecvTimeoutError::Timeout) => {
                    let mut pulls = self.pulls.lock().unwrap();
                    let progress = pulls.get(&id).and_then(|p| p.progress.as_ref());
                    let done = progress.map_or(0, |p| p.done.load(Relaxed));
                    if done == seen {
                        pulls.remove(&id);
                        return None;
                    }
                    seen = done;
                }
            }
        }
    }

    /// Answers another device's `fetch`.
    fn serve_pull(self: &Arc<Self>, to: DeviceId, id: u64, token: u64, kind: ClipKind) {
        let Some(bulk) = self.bulk_of(to) else { return };
        self.spawn("clipboard-send", move |e| {
            let send = || -> Result<()> {
                platform::use_normal_rights()?;
                if let Some(files) = e.dragged_files(to, token) {
                    return e.send_plan(to, id, Plan::new(&files?)?, &bulk);
                }
                ensure!(
                    e.config().settings.share_clipboard,
                    "clipboard sharing is off"
                );
                match platform::clipboard::read(token, kind).context("the clipboard has changed")? {
                    Received::Bytes(bytes) => send_bytes(id, &bytes, &bulk),
                    Received::Files(files) => e.send_plan(to, id, Plan::new(&files)?, &bulk),
                }
            };
            if let Err(error) = send() {
                log!("sending clipboard contents: {error:#}");
                let _ = bulk.send(Bulk::Stop { id });
            }
        });
    }

    /// The files that were dragged to this device, if that is what `token` refers to. They
    /// are let go here and there at the same time, so it can take a moment to learn them.
    fn dragged_files(&self, to: DeviceId, token: u64) -> Option<Result<Vec<PathBuf>>> {
        let (dragged, changed) = &self.dragged;
        let is_it =
            |d: &Option<Dragged>| d.as_ref().is_some_and(|d| d.to == to && d.token == token);
        let dragged = dragged.lock().unwrap();
        if !is_it(&dragged) {
            return None;
        }
        let (dragged, _) = changed
            .wait_timeout_while(dragged, Duration::from_secs(1), |d| {
                is_it(d) && d.as_ref().is_some_and(|d| d.files.is_none())
            })
            .unwrap();
        let files = dragged.as_ref().and_then(|d| d.files.clone());
        Some(
            files
                .filter(|_| is_it(&dragged))
                .context("these are not files"),
        )
    }

    // -----------------------------------------------------------------------------------
    // Sending files

    pub(super) fn send_to(self: &Arc<Self>, to: DeviceId, paths: Vec<PathBuf>) {
        let Some(bulk) = self.bulk_of(to) else {
            return self.notice(format!("{} is not connected.", self.name_of(to)));
        };
        self.spawn("file-send", move |e| {
            let id = random_u64();
            let result = platform::use_normal_rights();
            let result = result
                .and_then(|_| Plan::new(&paths))
                .and_then(|plan| e.send_plan(to, id, plan, &bulk));
            if let Err(error) = result {
                log!("sending files: {error:#}");
                let _ = bulk.send(Bulk::Stop { id });
                if error.to_string() != "stopped" {
                    let name = e.name_of(to);
                    e.notice(format!("Sending to {name} did not finish: {error}."));
                }
            }
        });
    }

    pub(super) fn received_dir(&self) -> PathBuf {
        self.config()
            .save_to
            .clone()
            .unwrap_or_else(platform::received_dir)
    }

    /// Sends files, showing the progress meanwhile.
    fn send_plan(&self, to: DeviceId, id: u64, plan: Plan, bulk: &SyncSender<Bulk>) -> Result<()> {
        let progress = Progress::new(id, plan.label.clone(), plan.total);
        let transfer = Transfer {
            device: to,
            incoming: false,
            progress: progress.clone(),
        };
        self.transfers.lock().unwrap().push(transfer);
        self.refresh();
        let result = send_files(plan, &progress, bulk);
        self.transfers
            .lock()
            .unwrap()
            .retain(|t| !Arc::ptr_eq(&t.progress, &progress));
        self.refresh();
        result
    }

    /// Whichever end notices this first tells the other one.
    pub(super) fn stop_transfer(&self, id: u64) {
        for transfer in self.transfers.lock().unwrap().iter() {
            if transfer.progress.id == id {
                transfer.progress.stopped.store(true, Relaxed);
            }
        }
    }

    // -----------------------------------------------------------------------------------
    // The bulk link

    pub(super) fn add_bulk(
        self: &Arc<Self>,
        mut link: Link,
        session: u64,
        greeting: Option<Reply>,
    ) -> Result<()> {
        let id = link.peer;
        // A short queue keeps memory low and lets a stopped transfer stop quickly.
        let (bulk, outgoing) = sync_channel::<Bulk>(4);
        let outbox = {
            let mut peers = self.peers.lock().unwrap();
            let peer = peers.get_mut(&id).filter(|p| p.session == session);
            let peer = peer.context("no matching control link")?;
            peer.streams.push(link.stream().try_clone()?);
            peer.bulk = Some(bulk);
            peer.outbox.clone()
        };
        if let Some(reply) = greeting {
            link.tx.send(&reply)?;
        }
        link.rx.set_timeout(None)?;

        let (mut tx, mut rx) = (link.tx, link.rx);
        self.spawn("bulk-send", move |_| {
            while let Ok(message) = outgoing.recv() {
                if tx.send(&message).is_err() {
                    return tx.abort();
                }
            }
            tx.close();
        });
        self.spawn("bulk-receive", move |e| {
            let mut active = Active::new();
            while let Ok(message) = rx.recv::<Bulk>()
                && !outbox.is_closed()
            {
                e.received_bulk(id, message, &mut active);
            }
            for unfinished in active.into_keys() {
                e.finish_receiving(id, unfinished, None);
            }
        });
        Ok(())
    }

    fn bulk_of(&self, id: DeviceId) -> Option<SyncSender<Bulk>> {
        self.peers.lock().unwrap().get(&id)?.bulk.clone()
    }

    fn received_bulk(self: &Arc<Self>, from: DeviceId, message: Bulk, active: &mut Active) {
        let (id, result) = match message {
            Bulk::Pull { id, token, kind } => {
                self.serve_pull(from, id, token, kind);
                return;
            }
            Bulk::Stop { id } => {
                // Either side may stop a transfer, in either direction.
                self.stop_transfer(id);
                active.remove(&id);
                self.finish_receiving(from, id, None);
                return;
            }
            Bulk::Start { id, label, total } => {
                (id, self.begin_receiving(from, id, label, total, active))
            }
            Bulk::Folder { id, path } => (id, with(active, id, |i| i.folder(&path))),
            Bulk::File {
                id,
                path,
                size,
                modified,
            } => (id, with(active, id, |i| i.file(&path, size, modified))),
            Bulk::Data { id, bytes } => (id, with(active, id, |i| i.data(&bytes))),
            Bulk::Done { id } => {
                let finished = active.remove(&id).map(Incoming::finish).transpose();
                (id, finished.map(|r| self.finish_receiving(from, id, r)))
            }
        };
        if let Err(error) = result {
            log!("receiving from {from:?}: {error:#}");
            active.remove(&id);
            self.finish_receiving(from, id, None);
            // On another thread: if both ends waited here to send, neither would read.
            if let Some(bulk) = self.bulk_of(from) {
                self.spawn("stop", move |_| drop(bulk.send(Bulk::Stop { id })));
            }
        }
    }

    fn begin_receiving(
        &self,
        from: DeviceId,
        id: u64,
        label: String,
        total: u64,
        active: &mut Active,
    ) -> Result<()> {
        platform::use_normal_rights()?;
        ensure!(
            !active.contains_key(&id) && active.len() < 32,
            "unexpected transfer"
        );
        let progress = Progress::new(id, clean_name(&label), total);
        let limit = {
            let mut pulls = self.pulls.lock().unwrap();
            let pull = pulls.get_mut(&id);
            let pull = pull.filter(|p| p.from == from && p.progress.is_none());
            pull.map(|p| {
                p.progress = Some(progress.clone());
                p.limit
            })
        };
        let (root, memory_limit) = if let Some(limit) = limit {
            if total > limit {
                let name = self.name_of(from);
                let hint = format!("Use Send files on {name} instead.");
                platform::notify("This is too large to paste", &hint, |h| h.open_window());
                bail!("too large to paste");
            }
            let root = self.dir.join(PASTE_FOLDER).join(format!("{id:016x}"));
            (root, MAX_IN_MEMORY)
        } else {
            // Nobody asked for this, so it can only be files.
            (self.received_dir(), 0)
        };
        // Only files have a label. Other clipboard contents are not worth showing.
        if !label.is_empty() {
            let transfer = Transfer {
                device: from,
                incoming: true,
                progress: progress.clone(),
            };
            self.transfers.lock().unwrap().push(transfer);
            self.refresh();
        }
        active.insert(id, Incoming::new(progress, root, memory_limit));
        Ok(())
    }

    /// `received` is nothing if the transfer failed or was stopped.
    fn finish_receiving(&self, from: DeviceId, id: u64, received: Option<Received>) {
        let transfer = {
            let mut transfers = self.transfers.lock().unwrap();
            let at = transfers
                .iter()
                .position(|t| t.incoming && t.progress.id == id);
            at.map(|at| transfers.remove(at))
        };
        let pull = self.pulls.lock().unwrap().remove(&id);
        if let Some(pull) = pull {
            let _ = pull.done.send(received);
        } else if let (Some(transfer), Some(_)) = (transfer, received) {
            let title = format!("Received from {}", self.name_of(from));
            let label = &transfer.progress.label;
            platform::notify(&title, label, |h| h.show_received());
        }
        self.refresh();
    }
}

fn with(active: &mut Active, id: u64, act: impl FnOnce(&mut Incoming) -> Result<()>) -> Result<()> {
    // Data for a transfer that was just stopped may still be on its way; ignore it.
    active.get_mut(&id).map_or(Ok(()), act)
}
