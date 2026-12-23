//! What the window shows, and what it can ask for.

use super::Engine;
use crate::{
    config::Settings,
    id::{clean_name, random_u64},
    ipc::{Command, DeviceView, NearbyView, ToWindow, TransferView, View},
    layout::Layout,
    log::now_ms,
    platform,
    proto::Msg,
};
use std::{
    sync::{Arc, Condvar, Mutex, atomic::Ordering::Relaxed},
    time::Duration,
};

/// The open window, if any, and how much it has seen.
#[derive(Default)]
pub struct Window {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    open: Option<u64>,
    version: u64,
    sent: u64,
    focus: bool,
    notice: Option<String>,
}

impl Engine {
    /// Something the window shows has changed.
    pub(super) fn refresh(&self) {
        self.window.state.lock().unwrap().version += 1;
        self.window.changed.notify_all();
    }

    /// Tells the user about a problem.
    pub(super) fn notice(&self, text: String) {
        self.window.state.lock().unwrap().notice = Some(text);
        self.refresh();
    }

    pub(super) fn show_window(&self) {
        if !self.focus_window() {
            platform::launch_window();
        }
    }

    fn focus_window(&self) -> bool {
        let mut state = self.window.state.lock().unwrap();
        state.focus = state.open.is_some();
        self.window.changed.notify_all();
        state.focus
    }

    /// Returns a number for the new window, or nothing if one is already open.
    pub fn window_opened(&self) -> Option<u64> {
        if self.focus_window() {
            return None;
        }
        self.look_around();
        let window = random_u64();
        let mut state = self.window.state.lock().unwrap();
        state.open = Some(window);
        state.version += 1;
        Some(window)
    }

    pub fn window_closed(&self, window: u64) {
        {
            let mut state = self.window.state.lock().unwrap();
            if state.open == Some(window) {
                state.open = None;
            }
            self.window.changed.notify_all();
        }
        // Closing the window while a code is showing is an answer too.
        self.answer_pairing(false);
    }

    /// Waits for the next thing to tell the window. Ends when the window is closed.
    pub fn next_update(&self, window: u64) -> Option<ToWindow> {
        loop {
            // Transfers move on without anyone calling `refresh`.
            let busy = !self.transfers.lock().unwrap().is_empty();
            let wait = Duration::from_millis(if busy { 100 } else { 1000 });

            let state = self.window.state.lock().unwrap();
            let (mut state, timeout) = self
                .window
                .changed
                .wait_timeout_while(state, wait, |s| {
                    s.open == Some(window) && !s.focus && s.version == s.sent
                })
                .unwrap();
            if state.open != Some(window) {
                return None;
            }
            if std::mem::take(&mut state.focus) {
                return Some(ToWindow::Focus);
            }
            if state.version != state.sent || (busy && timeout.timed_out()) {
                state.sent = state.version;
                drop(state);
                return Some(ToWindow::View(Box::new(self.view())));
            }
        }
    }

    pub fn view(&self) -> View {
        let config = self.config();
        let cell = |id| config.layout.cells.get(&id).copied().unwrap_or_default();
        let peers = self.peers.lock().unwrap();
        let devices = config.paired.iter().map(|(id, paired)| DeviceView {
            id: *id,
            name: paired.name.clone(),
            cell: cell(*id),
            online: peers.contains_key(id),
            latency: peers
                .get(id)
                .map(|p| p.latency.load(Relaxed))
                .filter(|l| *l > 0),
            edge: config.layout.side_of(self.identity.id, *id),
            show: paired.show.clone(),
            has_video: peers.get(id).is_some_and(|p| p.video.is_some()),
        });
        let devices = devices.collect();
        drop(peers);

        let nearby = self.nearby.lock().unwrap();
        let unpaired = nearby
            .values()
            .filter(|n| !config.paired.contains_key(&n.beacon.id));
        let mut found: Vec<_> = unpaired
            .map(|n| NearbyView {
                id: n.beacon.id,
                name: n.beacon.name.clone(),
                address: n.address.ip().to_string(),
            })
            .collect();
        drop(nearby);
        found.sort_by(|a, b| (&a.name, a.id).cmp(&(&b.name, b.id)));

        let transfers = self.transfers.lock().unwrap();
        let transfers = transfers.iter().map(|t| TransferView {
            id: t.progress.id,
            device: t.device,
            label: t.progress.label.clone(),
            incoming: t.incoming,
            done: t.progress.done.load(Relaxed),
            total: t.progress.total,
        });
        View {
            id: Some(self.identity.id),
            name: config.name.clone(),
            cell: cell(self.identity.id),
            devices,
            nearby: found,
            pairing: self
                .pairing
                .lock()
                .unwrap()
                .as_ref()
                .map(|p| p.view.clone()),
            transfers: transfers.collect(),
            settings: config.settings.clone(),
            monitors: self.monitors.lock().unwrap().clone(),
            focus: self.router.lock().unwrap().focus(),
            notice: self.window.state.lock().unwrap().notice.clone(),
        }
    }

    pub fn command(self: &Arc<Self>, command: Command) {
        match command {
            Command::Pair(id) => self.pair_with_nearby(id),
            Command::PairAddress(text) => self.pair_with_address(&text),
            Command::ConfirmPairing => self.answer_pairing(true),
            Command::CancelPairing => {
                self.answer_pairing(false);
                self.refresh();
            }
            Command::Unpair(id) => {
                if let Some(peer) = self.peers.lock().unwrap().get(&id) {
                    peer.outbox.push(Msg::Unpair);
                }
                self.forget(id);
            }
            Command::Move(id, cell) => self.arrange(|layout| layout.move_to(id, cell)),
            Command::Place(id, side) => {
                self.arrange(|layout| layout.place(self.identity.id, id, side));
            }
            Command::Show(id, show) => {
                {
                    let mut config = self.config();
                    if let Some(paired) = config.paired.get_mut(&id) {
                        paired.show = show;
                        paired.show_offered = true;
                        config.save();
                    }
                }
                self.update_viewers();
                self.refresh();
            }
            Command::SendFiles(id, paths) => self.send_to(id, paths),
            Command::StopTransfer(id) => self.stop_transfer(id),
            Command::Change(settings) => self.change_settings(settings),
            Command::Rename(name) => {
                let name = clean_name(&name);
                {
                    let mut config = self.config();
                    config.name = name.clone();
                    config.save();
                }
                self.broadcast(&Msg::Name(name), None);
                self.look_around();
                self.refresh();
            }
            Command::ShowReceived => platform::open_folder(&self.received_dir()),
            Command::DismissNotice => {
                self.window.state.lock().unwrap().notice = None;
                self.refresh();
            }
            Command::Closed => platform::notify(
                "Unborder is still running",
                "It keeps your computers connected in the background. To close it completely, \
                 right-click its icon near the clock and choose Quit.",
                |handler| handler.open_window(),
            ),
        }
    }

    /// Changes the arrangement here and on all other devices.
    fn arrange(self: &Arc<Self>, change: impl FnOnce(&mut Layout)) {
        let layout = {
            let mut config = self.config();
            change(&mut config.layout);
            config.layout.rev = now_ms();
            config.save();
            config.layout.clone()
        };
        self.router.lock().unwrap().set_layout(layout.clone());
        self.broadcast(&Msg::Layout(layout), None);
        self.update_viewers();
        self.refresh();
    }

    fn change_settings(&self, settings: Settings) {
        let share_screen = settings.share_screen;
        self.router.lock().unwrap().switch_at_edges = settings.switch_at_edges;
        {
            let mut config = self.config();
            config.settings = settings;
            config.save();
        }
        if !share_screen {
            self.stop_sharing_screen();
        }
        self.look_around();
        self.refresh();
    }
}
