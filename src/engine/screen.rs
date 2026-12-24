//! Shows the screens of other devices here, and this device's screen on them.
//!
//! The video link is opened together with the others and stays idle. A screen is shown for as
//! long as the router says that the pointer is on that device, or all the time if it is pinned.
//! The router in turn is told which monitors that takes away from this device, but only while
//! they really show something.

use super::{Engine, VideoLink};
use crate::{
    config::{Config, Show},
    geometry::{Screen, Side},
    id::{DeviceId, random_u64},
    log,
    menu::{Part, Visitor},
    pins,
    platform::{
        self, input,
        screen::{Source, Viewer, monitors},
    },
    proto::{Button, Msg, Purpose, Reply, Video},
    screen::{Assembler, Item, Monitor, choose_monitor},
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
    /// It stays when the pointer leaves.
    is_pinned: bool,
    /// The user knows that the other device does not allow it. A pinned screen is asked for again
    /// and again.
    is_refused: bool,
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
        self: &Arc<Self>,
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
                    let shared = shared.entry(link).or_insert_with(|| {
                        let engine = self.clone();
                        Shared {
                            source: Source::start(queue.clone(), move || engine.main_screen()),
                            link: queue.clone(),
                        }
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
            message => match assembler.add(message)? {
                Some(item) => item,
                None => return Ok(()),
            },
        };
        if let Item::Failed(reason) = &item {
            let name = self.name_of(id);
            self.notice(format!("{name} cannot show its screen: {reason}."));
        }
        let is_refused = item == Item::Refused;
        let mut is_known = false;
        if let Some(shown) = self.shown_screens.lock().unwrap().get_mut(&id)
            && shown.link == link
        {
            if is_refused {
                is_known = shown.is_pinned && shown.is_refused;
                shown.is_refused = true;
            } else if matches!(item, Item::Picture(_)) {
                shown.is_refused = false;
            }
            shown.viewer.receive(item)?;
        }
        if is_refused && !is_known {
            let name = self.name_of(id);
            self.notice(format!(
                "{name} does not show its screen to others. Turn on “Let other computers show \
                 this screen” in the settings there."
            ));
        }
        Ok(())
    }

    /// Whether and where to show the screen of a device.
    pub(super) fn set_show(self: &Arc<Self>, id: DeviceId, show: Option<Show>) {
        {
            let mut config = self.config();
            let Some(paired) = config.paired.get_mut(&id) else {
                return;
            };
            paired.show = show;
            paired.show_offered = true;
            self.make_room(&mut config, id);
            config.save();
        }
        self.update_viewers();
        self.refresh();
    }

    /// There is only room for one screen on a monitor, and one monitor has to be left. If this
    /// one is pinned, others that are in the way are not any more.
    fn make_room(&self, config: &mut Config, id: DeviceId) {
        let monitors = self.monitors.lock().unwrap();
        let place = |config: &Config, id| {
            let monitor = self.pinned_to(config, &monitors, id)?;
            Some(monitor.id.clone())
        };
        let Some(taken) = place(config, id) else {
            return;
        };
        let others: Vec<DeviceId> = config
            .paired
            .keys()
            .filter(|o| **o != id)
            .copied()
            .collect();
        let mut left = monitors.len().saturating_sub(2);
        for other in others {
            let Some(monitor) = place(config, other) else {
                continue;
            };
            if monitor != taken && left > 0 {
                left -= 1;
            } else if let Some(paired) = config.paired.get_mut(&other)
                && let Some(show) = &mut paired.show
            {
                show.pinned = false;
            }
        }
    }

    /// The monitor that the screen of a device is shown on, if it is.
    fn monitor_for<'a>(
        &self,
        config: &Config,
        monitors: &'a [Monitor],
        id: DeviceId,
    ) -> Option<&'a Monitor> {
        let show = config.paired.get(&id)?.show.as_ref()?;
        let edge = config.layout.side_of(self.identity.id, id);
        choose_monitor(
            monitors,
            show.monitor.as_deref(),
            edge.unwrap_or(Side::Right),
        )
    }

    /// The monitor that it is pinned to. If a certain one was chosen and is not connected, that is
    /// none: the screen would cover another one all the time that nobody has chosen for it.
    fn pinned_to<'a>(
        &self,
        config: &Config,
        monitors: &'a [Monitor],
        id: DeviceId,
    ) -> Option<&'a Monitor> {
        let monitor = self.monitor_for(config, monitors, id)?;
        let show = config.paired[&id].show.as_ref()?;
        let is_right = show.monitor.as_ref().is_none_or(|m| *m == monitor.id);
        (show.pinned && is_right).then_some(monitor)
    }

    /// The screen of this device that others can see. It is the main one, unless that shows the
    /// screen of another device all the time.
    fn main_screen(&self) -> Option<Screen> {
        // The router hears about changes a moment later.
        let screens = input::desktop().screens;
        let router = self.router.lock().unwrap();
        let free = screens.iter().find(|screen| !router.is_taken(screen));
        free.or(screens.first()).copied()
    }

    /// Makes the screen of a device stay here when the pointer leaves, or no longer.
    pub(super) fn toggle_pin(self: &Arc<Self>, id: DeviceId) {
        if self.monitors.lock().unwrap().len() < 2 {
            let text = "This computer has only one monitor, and needs that itself.";
            platform::notify("That screen cannot stay here", text, |h| h.open_window());
            return;
        }
        // What the user sees counts. It may not be what they have chosen, for example because that
        // monitor is not connected.
        let shown = self.shown_screens.lock().unwrap();
        let is_pinned = shown.get(&id).map(|shown| shown.is_pinned);
        drop(shown);
        let show = {
            let config = self.config();
            let monitors = self.monitors.lock().unwrap();
            let Some(paired) = config.paired.get(&id) else {
                return;
            };
            let mut show = paired.show.clone().unwrap_or_default();
            show.pinned = !is_pinned.unwrap_or(show.pinned);
            if show.pinned && show.monitor.is_some() {
                let monitor = self.monitor_for(&config, &monitors, id);
                show.monitor = monitor.map(|monitor| monitor.id.clone());
            }
            show
        };
        self.set_show(id, Some(show));
    }

    /// A button of the mouse is pressed. True if that was on the menu of a screen that is shown
    /// here, so that the device it belongs to must not know about it.
    pub(super) fn press_menu(self: &Arc<Self>, button: Button) -> bool {
        let pressed = {
            let shown = self.shown_screens.lock().unwrap();
            let mut router = self.router.lock().unwrap();
            let on = router.position().map(|(id, _)| id);
            let part = on.and_then(|id| Some((id, shown.get(&id)?.viewer.press()?)));
            if part.is_some() {
                router.keep_press(button);
            }
            part
        };
        if let Some((id, Part::Pin)) = pressed
            && button == Button::Left
        {
            // This writes a file, and the input thread must not wait for that.
            self.spawn("pin-screen", move |e| e.toggle_pin(id));
        }
        pressed.is_some()
    }

    /// Tells the router which monitors show the screen of another device all the time, and the
    /// other devices which ones are left. Until there is something to see, and whenever there is
    /// not, a monitor belongs to this device as usual.
    pub(super) fn update_pins(&self) {
        let pointer = {
            let shown = self.shown_screens.lock().unwrap();
            let pins = shown
                .iter()
                .filter(|(_, s)| s.is_pinned && s.viewer.is_visible())
                .map(|(id, s)| (*id, s.area))
                .collect();
            let is_shown = |id| shown.get(&id).is_some_and(|s| s.viewer.is_visible());
            self.router.lock().unwrap().set_pins(pins, is_shown)
        };
        if pointer.is_some() {
            self.set_pointer(pointer);
        }
        if self.announce_screens() {
            for shared in self.shared_screens.lock().unwrap().values() {
                shared.source.screens_changed();
            }
        }
    }

    /// Tells the other devices which monitors their pointer can go to here, if that has changed.
    /// True if the main one is not the same as before.
    pub(super) fn announce_screens(&self) -> bool {
        let mut told = self.told_screens.lock().unwrap();
        let desktop = self.router.lock().unwrap().desktop().clone();
        if *told == desktop {
            return false;
        }
        self.broadcast(&Msg::Screens(desktop.clone()), None);
        let old = std::mem::replace(&mut *told, desktop);
        old.screens.first() != told.screens.first()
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
        let (pointer, is_pressing) = {
            let router = self.router.lock().unwrap();
            (router.position(), router.is_button_held())
        };
        for (id, shown) in shown.iter() {
            let visitor = pointer.filter(|(on, _)| on == id);
            let visitor = visitor.map(|(_, at)| Visitor { at, is_pressing });
            shown.viewer.follow(visitor, shown.is_pinned);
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
        let (wanted, pins, names) = {
            let config = self.config();
            let peers = self.peers.lock().unwrap();
            let monitors = self.monitors.lock().unwrap();
            let wanted = config.paired.keys().filter_map(|id| {
                let monitor = self.monitor_for(&config, &monitors, *id)?;
                let video = peers.get(id)?.video.as_ref()?;
                Some((*id, (video.id, monitor.area, video.queue.clone())))
            });
            let wanted: HashMap<DeviceId, (u64, Screen, Sender<Video>)> = wanted.collect();
            let pinned = config.paired.keys().filter(|id| wanted.contains_key(id));
            let pinned = pinned.filter_map(|id| {
                let monitor = self.pinned_to(&config, &monitors, *id)?;
                Some((*id, monitor.area))
            });
            let pins = pins::choose(pinned, monitors.len());
            // With only one monitor, there is nothing to choose in the menu.
            let named = config.paired.iter().filter(|_| monitors.len() > 1);
            let names: HashMap<DeviceId, String> = named
                .map(|(id, paired)| (*id, paired.name.clone()))
                .collect();
            (wanted, pins, names)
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
            let engine = self.clone();
            let appeared = move || engine.update_pins();
            match Viewer::open(area, queue, report, appeared) {
                Ok(viewer) => {
                    let shown = Shown {
                        link,
                        area,
                        is_pinned: false,
                        is_refused: false,
                        viewer,
                    };
                    self.shown_screens.lock().unwrap().insert(id, shown);
                }
                Err(e) => log!("opening a viewer: {e:#}"),
            }
        }
        for (id, shown) in self.shown_screens.lock().unwrap().iter_mut() {
            shown.is_pinned = pins.contains_key(id);
            shown.viewer.set_menu(names.get(id).map(String::as_str));
        }
        self.follow_pointer();
        self.update_pins();
    }
}
