//! Shows the screens of other devices here, and this device's screen on them.
//!
//! The video link is opened together with the others and stays idle. A screen is shown for
//! exactly as long as the router says that the pointer is on that device, so there is nothing
//! else that could disagree about it.

use super::{Engine, VideoLink};
use crate::{
    geometry::{Screen, Side},
    id::{DeviceId, random_u64},
    log,
    platform::{
        self, input,
        screen::{Source, Viewer, monitors},
    },
    proto::{Purpose, Reply, Video},
    screen::{Assembler, Item, choose_monitor},
    secure::Link,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    net::Shutdown,
    sync::{
        Arc,
        mpsc::{Sender, channel},
    },
    time::{Duration, Instant},
};

/// Another device's screen that is ready to be shown here.
pub struct Shown {
    /// The video link and the part of this desktop it was made for.
    link: u64,
    area: Screen,
    viewer: Viewer,
}

/// This device's screen, for another device.
pub struct Shared {
    source: Source,
    link: Sender<Video>,
}

impl Engine {
    /// Opens the video links that are missing, as far as that is up to this device. Older
    /// versions turn them away, so the attempts get rarer and rarer.
    pub(super) fn redial_videos(self: &Arc<Self>) {
        let now = Instant::now();
        let mut due = vec![];
        for (id, peer) in self.peers.lock().unwrap().iter_mut() {
            if let Some((address, redial)) = &mut peer.video_dial
                && peer.video.is_none()
                && !redial.busy
                && redial.next.is_none_or(|next| next <= now)
            {
                // It worked for a while.
                if redial
                    .next
                    .is_some_and(|n| now - n > Duration::from_secs(60))
                {
                    redial.failures = 0;
                }
                redial.busy = true;
                due.push((*id, peer.session, *address));
            }
        }
        for (id, session, address) in due {
            self.spawn("dial-video", move |e| {
                let result = e
                    .open(address, Some(id), Purpose::Video { session })
                    .and_then(|(link, reply)| {
                        ensure!(matches!(reply, Reply::Welcome { .. }), "refused: {reply:?}");
                        e.add_video(link, session, None)
                    });
                if let Err(error) = result {
                    log!("{id:?} has no video link: {error:#}");
                }
                if let Some(peer) = e.peers.lock().unwrap().get_mut(&id)
                    && peer.session == session
                    && let Some((_, redial)) = &mut peer.video_dial
                {
                    redial.busy = false;
                    redial.failures += 1;
                    let delay = Duration::from_secs(1 << redial.failures.min(9));
                    redial.next = Some(Instant::now() + delay);
                }
            });
        }
    }

    pub(super) fn add_video(
        self: &Arc<Self>,
        mut link: Link,
        session: u64,
        greeting: Option<Reply>,
    ) -> Result<()> {
        let id = link.peer;
        // This queue has no limit, so that the input thread never has to wait. It stays short
        // because only a few pictures are sent before the other device has taken them.
        let (queue, outgoing) = channel::<Video>();
        let this = random_u64();
        let new = VideoLink {
            id: this,
            queue: queue.clone(),
            stream: link.stream().try_clone()?,
        };
        {
            let mut peers = self.peers.lock().unwrap();
            let peer = peers.get_mut(&id).filter(|p| p.session == session);
            let peer = peer.context("no matching control link")?;
            // If there is one, the other device has found out first that it is dead.
            if let Some(old) = peer.video.replace(new) {
                let _ = old.stream.shutdown(Shutdown::Both);
            }
        }
        let greeted = greeting.map_or(Ok(()), |reply| link.tx.send(&reply));
        if let Err(e) = greeted.and_then(|()| link.rx.set_timeout(None)) {
            self.remove_video(id, this);
            return Err(e);
        }

        let (mut tx, mut rx) = (link.tx, link.rx);
        self.spawn("video-send", move |_| {
            input::raise_thread_priority();
            while let Ok(message) = outgoing.recv() {
                if tx.send(&message).is_err() {
                    break;
                }
            }
            tx.close();
        });
        self.spawn("video-receive", move |e| {
            input::raise_thread_priority();
            let mut assembler = Assembler::default();
            loop {
                let message = rx.recv::<Video>();
                let handled =
                    message.and_then(|m| e.received_video(id, this, m, &mut assembler, &queue));
                if let Err(error) = handled {
                    log!("{id:?} video link closed: {error:#}");
                    break;
                }
            }
            e.remove_video(id, this);
        });
        self.update_viewers();
        self.refresh();
        Ok(())
    }

    fn remove_video(self: &Arc<Self>, id: DeviceId, link: u64) {
        self.shared_screens.lock().unwrap().remove(&link);
        if let Some(peer) = self.peers.lock().unwrap().get_mut(&id)
            && peer.video.as_ref().is_some_and(|v| v.id == link)
        {
            peer.video = None;
        }
        self.update_viewers();
        self.refresh();
    }

    fn received_video(
        &self,
        id: DeviceId,
        link: u64,
        message: Video,
        assembler: &mut Assembler,
        queue: &Sender<Video>,
    ) -> Result<()> {
        let item = match message {
            Video::Prepare(_) | Video::Play { .. } => {
                // Locked first, so that turning the setting off or removing the device cannot
                // slip in between.
                let mut shared = self.shared_screens.lock().unwrap();
                let is_allowed = {
                    let config = self.config();
                    config.settings.share_screen && config.paired.contains_key(&id)
                };
                if is_allowed {
                    let shared = shared.entry(link).or_insert_with(|| Shared {
                        source: Source::start(queue.clone()),
                        link: queue.clone(),
                    });
                    shared.source.handle(&message);
                } else {
                    let _ = queue.send(Video::Refused);
                }
                return Ok(());
            }
            Video::Pause | Video::Taken => {
                if let Some(shared) = self.shared_screens.lock().unwrap().get(&link) {
                    shared.source.handle(&message);
                }
                return Ok(());
            }
            Video::Refused => {
                let name = self.name_of(id);
                self.notice(format!(
                    "{name} does not show its screen to others. Turn on “Let other computers \
                     show this screen” in the settings there."
                ));
                Item::Interrupted
            }
            message => match assembler.add(message)? {
                Some(item) => item,
                None => return Ok(()),
            },
        };
        if let Item::Failed(reason) = &item {
            let name = self.name_of(id);
            self.notice(format!("{name} cannot show its screen: {reason}."));
        }
        if let Some(shown) = self.shown_screens.lock().unwrap().get(&id)
            && shown.link == link
        {
            shown.viewer.receive(item)?;
        }
        Ok(())
    }

    /// Tells the user once that the screen of the device the pointer has gone to can be shown
    /// here. It has to be turned on first, and nothing else would tell them.
    pub(super) fn offer_screen(&self, id: DeviceId) {
        let name = {
            let mut config = self.config();
            let peers = self.peers.lock().unwrap();
            let has_video = peers.get(&id).is_some_and(|p| p.video.is_some());
            drop(peers);
            let Some(paired) = config.paired.get_mut(&id) else {
                return;
            };
            if !has_video || paired.show.is_some() || paired.show_offered {
                return;
            }
            paired.show_offered = true;
            let name = paired.name.clone();
            config.save();
            name
        };
        let text = format!(
            "Turn on “Show the screen of {name} here” in the settings, and “Let other computers \
             show this screen” in the settings there."
        );
        platform::notify("That screen can be shown here", &text, |h| h.open_window());
        self.notice(text);
    }

    /// Nobody sees this device's screen any more.
    pub(super) fn stop_sharing_screen(&self) {
        for (_, shared) in self.shared_screens.lock().unwrap().drain() {
            drop(shared.source); // Nothing is sent after this.
            let _ = shared.link.send(Video::Refused);
        }
    }

    /// Tells the viewers where the pointer is. Called on the input thread for every movement
    /// on another device, and whenever the pointer may have come back for another reason.
    pub(super) fn follow_pointer(&self) {
        // Locked first: if two threads get here at once, the later one knows the latest.
        let shown = self.shown_screens.lock().unwrap();
        if shown.is_empty() {
            return;
        }
        let pointer = self.router.lock().unwrap().position();
        for (id, shown) in shown.iter() {
            let at = pointer.filter(|(on, _)| on == id).map(|(_, at)| at);
            shown.viewer.follow(at);
        }
    }

    pub(super) fn update_monitors(self: &Arc<Self>) {
        *self.monitors.lock().unwrap() = monitors();
        for shared in self.shared_screens.lock().unwrap().values() {
            shared.source.screens_changed();
        }
        self.update_viewers();
        self.refresh();
    }

    /// Makes sure that there is a viewer for every screen that may have to be shown, on the
    /// right monitor. Those that are still right are left alone.
    pub(super) fn update_viewers(self: &Arc<Self>) {
        let _one_at_a_time = self.viewer_update.lock().unwrap();
        let wanted: HashMap<DeviceId, (u64, Screen, Sender<Video>)> = {
            let config = self.config();
            let peers = self.peers.lock().unwrap();
            let monitors = self.monitors.lock().unwrap();
            let wanted = config.paired.iter().filter_map(|(id, paired)| {
                let show = paired.show.as_ref()?;
                let peer = peers.get(id)?;
                let video = peer.video.as_ref()?;
                let edge = config.layout.side_of(self.identity.id, *id);
                let edge = edge.unwrap_or(Side::Right);
                let monitor = choose_monitor(&monitors, show.monitor.as_deref(), edge)?;
                Some((*id, (video.id, monitor.area, video.queue.clone())))
            });
            wanted.collect()
        };
        // The input thread needs this lock, so it is never held for long.
        let is_right = |id: &DeviceId, shown: &mut Shown| {
            let wanted = wanted.get(id);
            wanted.is_some_and(|w| (w.0, w.1) == (shown.link, shown.area))
        };
        self.shown_screens.lock().unwrap().retain(is_right);
        for (id, (link, area, queue)) in wanted {
            if self.shown_screens.lock().unwrap().contains_key(&id) {
                continue;
            }
            let engine = self.clone();
            let report = move |error: String| {
                let name = engine.name_of(id);
                engine.notice(format!("The screen of {name} cannot be shown: {error}."));
            };
            match Viewer::open(area, queue, report) {
                Ok(viewer) => {
                    let shown = Shown { link, area, viewer };
                    self.shown_screens.lock().unwrap().insert(id, shown);
                }
                Err(e) => log!("opening a viewer: {e:#}"),
            }
        }
        self.follow_pointer();
    }
}
