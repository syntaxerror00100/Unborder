//! Clipboard and file transfers over the bulk link.

use super::Engine;
use crate::{
    id::{DeviceId, clean_name, random_u64},
    log, platform,
    proto::{Bulk, ClipKind, ClipOffer, Reply},
    secure::Link,
    transfer::{Incoming, MAX_IN_MEMORY, Plan, Progress, Received, send_bytes, send_files},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    net::Shutdown,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
        mpsc::{self, RecvTimeoutError, SyncSender, TrySendError, sync_channel},
    },
    thread,
    time::{Duration, Instant},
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
    /// Nobody waits for it any more.
    is_late: bool,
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

/// Programs give up on their own when the other device takes much longer than this to answer.
pub const PASTE_FOR: Duration = Duration::from_secs(30);
/// The same if nothing arrives any more.
const SILENCE: Duration = Duration::from_secs(8);
/// How many requests of one device are answered at the same time.
const MAX_ANSWERS: usize = 16;

/// What goes on over one bulk link.
#[derive(Default)]
struct Active {
    incoming: HashMap<u64, Incoming>,
    answering: Arc<AtomicUsize>,
}

impl Engine {
    // -----------------------------------------------------------------------------------
    // Clipboard

    /// Another device copied something. That is not passed on: a third one may be connected to this
    /// device, but not, or no longer, to the one where it was copied. Versions before 1.0.1 do.
    pub(super) fn offered(&self, from: DeviceId, offer: ClipOffer) {
        if !self.config().settings.share_clipboard {
            return;
        }
        let offer = offer.without_private();
        {
            let mut source = self.clip_source.lock().unwrap();
            if source.is_some_and(|(token, _)| token == offer.token) {
                return; // Already here by another route, or it was copied here.
            }
            *source = Some((offer.token, from));
        }
        platform::clipboard::set_offer(offer);
    }

    /// Fetches `token`, which is what `source` has offered or what was dragged here from it.
    /// Blocks the program that is asking.
    ///
    /// While a program waits to paste something, no other one can use the clipboard. So there is a
    /// `patience`, and the other device must not be able to draw it out. It does not decide whether
    /// this is about the clipboard either, because both kinds of tokens come from there.
    pub(super) fn fetch(
        &self,
        source: Option<(u64, DeviceId)>,
        token: u64,
        kind: ClipKind,
        patience: Option<Duration>,
    ) -> Option<Received> {
        let (_, from) = source.filter(|source| source.0 == token)?;
        let deadline = patience.map(|patience| Instant::now() + patience);
        // The system gives up on programs that take too long to paste.
        let limit = patience.map_or(u64::MAX, |_| MAX_IN_MEMORY);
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
                is_late: false,
            },
        );
        // If other transfers are on their way, there may be no room for this for a while.
        while let Err(error) = bulk.try_send(Bulk::Pull { id, token, kind }) {
            let is_over = deadline.is_some_and(|at| at <= Instant::now());
            if is_over || matches!(error, TrySendError::Disconnected(_)) {
                self.pulls.lock().unwrap().remove(&id);
                return None;
            }
            thread::sleep(Duration::from_millis(5));
        }

        // Wait as long as data keeps coming.
        let mut seen = 0;
        loop {
            let left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
            match result.recv_timeout(left.map_or(SILENCE, |left| left.min(SILENCE))) {
                Ok(received) => return received,
                Err(RecvTimeoutError::Disconnected) => return None,
                Err(RecvTimeoutError::Timeout) => {
                    let mut pulls = self.pulls.lock().unwrap();
                    let pull = pulls.get_mut(&id)?;
                    let progress = pull.progress.as_ref();
                    let done = progress.map_or(0, |p| p.done.load(Relaxed));
                    let is_over = deadline.is_some_and(|at| at <= Instant::now());
                    if done == seen || is_over {
                        // Still known, so that what arrives later is not taken for files that
                        // somebody sends.
                        pull.is_late = true;
                        if let Some(progress) = progress {
                            progress.stopped.store(true, Relaxed);
                        }
                        let _ = bulk.try_send(Bulk::Stop { id });
                        return None;
                    }
                    seen = done;
                }
            }
        }
    }

    /// Answers another device's `fetch`.
    fn serve_pull(
        self: &Arc<Self>,
        to: DeviceId,
        id: u64,
        token: u64,
        kind: ClipKind,
        answering: &Arc<AtomicUsize>,
    ) {
        let Some(bulk) = self.bulk_of(to) else { return };
        if answering.fetch_add(1, Relaxed) >= MAX_ANSWERS {
            answering.fetch_sub(1, Relaxed);
            let _ = bulk.try_send(Bulk::Stop { id });
            return;
        }
        let answering = answering.clone();
        self.spawn("clipboard-send", move |e| {
            let send = || -> Result<()> {
                platform::use_normal_rights()?;
                if let Some(files) = e.dragged_files(to, token) {
                    return e.send_plan(to, id, Plan::new(&files?)?, &bulk);
                }
                // To answer, this device would have to ask the one where it was copied. That one
                // could keep the clipboard busy although nobody pastes anything, and may not want
                // to share it with whoever asks.
                let source = *e.clip_source.lock().unwrap();
                let is_ours = source == Some((token, e.identity.id));
                ensure!(is_ours, "that was not copied here");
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
            answering.fetch_sub(1, Relaxed);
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
            // There must not be two. What is said on one could hide what arrives on the other.
            if let Some(old) = peer.bulk_stream.replace(link.stream().try_clone()?) {
                let _ = old.shutdown(Shutdown::Both);
            }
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
            let mut active = Active::default();
            while let Ok(message) = rx.recv::<Bulk>()
                && !outbox.is_closed()
            {
                e.received_bulk(id, message, &mut active);
            }
            for (unfinished, incoming) in active.incoming {
                e.give_up_receiving(id, unfinished, Some(incoming));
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
                self.serve_pull(from, id, token, kind, &active.answering);
                return;
            }
            Bulk::Stop { id } => {
                // Either side may stop a transfer, in either direction.
                self.stop_transfer(id);
                let incoming = active.incoming.remove(&id);
                self.give_up_receiving(from, id, incoming);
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
                let finished = active.incoming.get_mut(&id).map(Incoming::finish);
                let finished = finished.transpose().map(|received| {
                    let incoming = active.incoming.remove(&id);
                    self.finish_receiving(from, id, incoming, received);
                });
                (id, finished)
            }
        };
        if let Err(error) = result {
            log!("receiving from {from:?}: {error:#}");
            let incoming = active.incoming.remove(&id);
            self.give_up_receiving(from, id, incoming);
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
            !active.incoming.contains_key(&id) && active.incoming.len() < 32,
            "unexpected transfer"
        );
        let is_late = |pull: &Pull| pull.is_late;
        ensure!(
            !self.pulls.lock().unwrap().get(&id).is_some_and(is_late),
            "too late"
        );
        // Only files have a label.
        let has_label = !label.trim().is_empty();
        let label = if has_label { &label } else { "Files" };
        let progress = Progress::new(id, clean_name(label), total);
        let limit = {
            let mut pulls = self.pulls.lock().unwrap();
            let pull = pulls.get_mut(&id);
            let pull = pull.filter(|p| p.from == from && p.progress.is_none());
            pull.map(|p| {
                // If it is refused, it has not begun.
                p.progress = (total <= p.limit).then(|| progress.clone());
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
        // Other clipboard contents are not worth showing. But whatever ends up in the user's folder
        // is, with or without a label.
        if has_label || limit.is_none() {
            let transfer = Transfer {
                device: from,
                incoming: true,
                progress: progress.clone(),
            };
            self.transfers.lock().unwrap().push(transfer);
            self.refresh();
        }
        let incoming = Incoming::new(progress, root, memory_limit);
        active.incoming.insert(id, incoming);
        Ok(())
    }

    /// `incoming` and `received` are nothing if this transfer was not known.
    fn finish_receiving(
        &self,
        from: DeviceId,
        id: u64,
        incoming: Option<Incoming>,
        received: Option<Received>,
    ) {
        let has_files = matches!(received, Some(Received::Files(_)));
        let progress = incoming.map(|incoming| incoming.progress.clone());
        if let Some(label) = self.end_receiving(from, id, progress, has_files, received) {
            let title = format!("Received from {}", self.name_of(from));
            platform::notify(&title, &label, |h| h.show_received());
        }
    }

    /// The transfer failed or was stopped. Files that were complete by then are still there, and
    /// must not go unnoticed.
    fn give_up_receiving(&self, from: DeviceId, id: u64, incoming: Option<Incoming>) {
        let has_files = incoming.as_ref().is_some_and(Incoming::has_files);
        let progress = incoming.map(|incoming| incoming.progress.clone());
        if let Some(label) = self.end_receiving(from, id, progress, has_files, None) {
            let title = format!("Not everything has arrived from {}", self.name_of(from));
            platform::notify(&title, &label, |h| h.show_received());
        }
    }

    /// Returns what the transfer is called if `has_files`, and those are in the user's folder.
    ///
    /// The other device chooses the number, and can use it for several at once. So only the one
    /// with this `progress` ends, or a paste that has not begun yet if there is none. Otherwise
    /// the end of one could hide what arrives with another.
    fn end_receiving(
        &self,
        from: DeviceId,
        id: u64,
        progress: Option<Arc<Progress>>,
        has_files: bool,
        received: Option<Received>,
    ) -> Option<String> {
        let transfer = {
            let mut transfers = self.transfers.lock().unwrap();
            let is_it = |t: &Transfer| {
                progress
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(p, &t.progress))
            };
            let at = transfers.iter().position(is_it);
            at.map(|at| transfers.remove(at))
        };
        self.refresh();
        let pull = {
            let mut pulls = self.pulls.lock().unwrap();
            let is_it = |pull: &Pull| {
                let (one, other) = (pull.progress.as_ref(), progress.as_ref());
                pull.from == from && one.map(Arc::as_ptr) == other.map(Arc::as_ptr)
            };
            let is_it = pulls.get(&id).is_some_and(is_it);
            is_it.then(|| pulls.remove(&id)).flatten()
        };
        if let Some(pull) = pull {
            let _ = pull.done.send(received);
            return None;
        }
        let transfer = transfer.filter(|_| has_files)?;
        Some(transfer.progress.label.clone())
    }
}

fn with(active: &mut Active, id: u64, act: impl FnOnce(&mut Incoming) -> Result<()>) -> Result<()> {
    // Data for a transfer that was just stopped may still be on its way; ignore it.
    active.incoming.get_mut(&id).map_or(Ok(()), act)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> (Arc<Engine>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("unborder-test-{:x}", random_u64()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = serde_json::json!({ "listen_on": "127.0.0.1", "port": 0 });
        std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
        let engine = Engine::start(&dir, platform::input::desktop(), None).unwrap();
        (engine, dir)
    }

    fn start(label: &str, total: u64) -> Bulk {
        let label = label.into();
        Bulk::Start {
            id: 7,
            label,
            total,
        }
    }

    fn paste_from(from: DeviceId, engine: &Engine) -> mpsc::Receiver<Option<Received>> {
        let (done, pasted) = mpsc::channel();
        let pull = Pull {
            from,
            limit: 10,
            done,
            progress: None,
            is_late: false,
        };
        engine.pulls.lock().unwrap().insert(7, pull);
        pasted
    }

    /// A connection that is closed already can still have messages that have not been read yet.
    #[test]
    fn a_paste_and_files_with_the_same_number_are_kept_apart() {
        let sender = DeviceId([1; 32]);
        for is_paste_first in [true, false] {
            let (engine, dir) = engine();
            let pasted = paste_from(sender, &engine);
            let (mut paste, mut files) = (Active::default(), Active::default());
            engine.received_bulk(sender, start("", 3), &mut paste);
            engine.received_bulk(sender, start("", 3), &mut files);
            let shown = || engine.transfers.lock().unwrap().len();
            let is_waiting = || matches!(pasted.try_recv(), Err(mpsc::TryRecvError::Empty));
            assert!(shown() == 1 && is_waiting());

            let end = || Bulk::Stop { id: 7 };
            if is_paste_first {
                engine.received_bulk(sender, end(), &mut paste);
                assert!(shown() == 1 && !is_waiting());
            } else {
                engine.received_bulk(sender, end(), &mut files);
                assert!(shown() == 0 && is_waiting());
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// Otherwise the program that pastes would have to wait for nothing.
    #[test]
    fn a_paste_ends_if_it_is_refused() {
        let sender = DeviceId([1; 32]);
        for answer in [start("", 11), Bulk::Stop { id: 7 }] {
            let (engine, dir) = engine();
            let pasted = paste_from(sender, &engine);
            engine.received_bulk(sender, answer, &mut Active::default());
            assert!(matches!(pasted.try_recv(), Ok(None)));
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_transfer_is_shown_until_those_who_send_it_end_it() {
        let (engine, dir) = engine();
        let (sender, other) = (DeviceId([1; 32]), DeviceId([2; 32]));
        let mut connection = Active::default();
        engine.received_bulk(sender, start("trip", 3), &mut connection);
        let is_shown = || engine.transfers.lock().unwrap().len() == 1;
        assert!(is_shown());
        for from in [sender, other] {
            // On another connection.
            for end in [Bulk::Done { id: 7 }, Bulk::Stop { id: 7 }] {
                engine.received_bulk(from, end, &mut Active::default());
                assert!(is_shown(), "{from:?}");
            }
        }
        engine.received_bulk(sender, Bulk::Stop { id: 7 }, &mut connection);
        assert!(!is_shown());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
