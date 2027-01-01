//! The window. It only shows the engine's `View` and sends back `Command`s, and looks for a newer
//! version.

mod desk;
mod raster;
mod theme;
mod window;

use crate::{
    config::Show,
    geometry::Side,
    id::DeviceId,
    ipc::{self, Command, DeviceView, PairingView, ToWindow, TransferView, View},
    platform,
    update::{self, Version},
};
use anyhow::Result;
use egui::{
    self, Align, CentralPanel, Context, Event, Frame, Key, Layout, Margin, Panel, Rect, RichText,
    ScrollArea, Sense, Stroke, TextEdit, Ui, UserAttentionType, ViewportBuilder, ViewportCommand,
    WindowLevel, vec2,
};
use std::{
    io::BufReader,
    net::TcpStream,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
};

/// Height of a nearby device and of a transfer, and how many devices show without scrolling.
const ROW: f32 = 42.0;
const TRANSFER: f32 = 46.0;
const MAX_ROWS: usize = 3;
/// A code has to be there for this long, in seconds, before anybody can say that it matches. With the
/// keyboard, also since the last key.
const READ_FOR: f64 = 1.0;

/// Shows the window until it is closed.
pub fn run(mut updates: BufReader<TcpStream>, commands: TcpStream) -> Result<()> {
    // If this opens because somebody asks to connect, the user is busy with something else.
    let mut is_wanted = true;
    let view = loop {
        match ipc::read_line(&mut updates)? {
            ToWindow::View(view) => break *view,
            ToWindow::Focus => is_wanted = true,
            ToWindow::Appear => is_wanted = false,
            ToWindow::Close => return Ok(()), // Another window just came to the front.
        }
    };
    let ctx = Context::default();
    theme::install(&ctx);
    is_wanted &= !view.asks();
    let mut window = Window {
        name: view.name.clone(),
        view: Arc::new(Mutex::new(view)),
        commands: Arc::new(Mutex::new(commands)),
        settings_open: false,
        address: None,
        dropped: None,
        newer: Default::default(),
        is_on_top: false,
    };
    if window.view.lock().unwrap().settings.look_for_updates {
        window.look_for_updates(&ctx);
    }

    let (shared, context) = (window.view.clone(), ctx.clone());
    thread::spawn(move || {
        while let Ok(message) = ipc::read_line(&mut updates) {
            match message {
                ToWindow::View(view) => *shared.lock().unwrap() = *view,
                ToWindow::Focus => {
                    context.send_viewport_cmd(ViewportCommand::Minimized(false));
                    context.send_viewport_cmd(ViewportCommand::Focus);
                }
                // `window` also brings it back if it is minimised.
                ToWindow::Appear => context.send_viewport_cmd(
                    ViewportCommand::RequestUserAttention(UserAttentionType::Critical),
                ),
                ToWindow::Close => break,
            }
            context.request_repaint();
        }
        // The background process has ended, and there is nothing to show without it.
        context.send_viewport_cmd(ViewportCommand::Close);
    });

    let builder = ViewportBuilder::default()
        .with_title(concat!("Unborder ", env!("CARGO_PKG_VERSION")))
        .with_inner_size([820.0, 600.0])
        .with_min_inner_size([560.0, 460.0])
        .with_active(is_wanted);
    let mut background = window.commands.lock().unwrap().try_clone()?;
    window::run(ctx, builder, |ui| window.show(ui))?;
    // This fails if the window closed because the background process has ended.
    let _ = ipc::write_line(&mut background, &Command::Closed);
    Ok(())
}

struct Window {
    view: Arc<Mutex<View>>,
    commands: Arc<Mutex<TcpStream>>,
    settings_open: bool,
    /// Text in the field for connecting by address, while it is shown.
    address: Option<String>,
    /// This device's name while it is being edited.
    name: String,
    /// Files waiting for the user to choose where they go.
    dropped: Option<Vec<PathBuf>>,
    /// A version that is newer than this one, once it is known.
    newer: Arc<Mutex<Option<Version>>>,
    /// Of all other windows, because there is a question that the user has to see.
    is_on_top: bool,
}

impl Window {
    fn show(&mut self, ui: &mut Ui) {
        let view = self.view.lock().unwrap().clone();
        let ctx = ui.ctx().clone();
        ui.painter()
            .rect_filled(ui.max_rect(), 0.0, theme::palette(&ctx).ground);

        self.header(ui, &view);
        if self.settings_open {
            self.settings(ui, &view);
        } else {
            self.footer(ui, &view);
            CentralPanel::no_frame().show(ui, |ui| {
                for command in desk::show(ui, &view) {
                    match command {
                        Command::SendFiles(id, files) if files.is_empty() => self.choose_files(id),
                        Command::Show(id, show) => self.show_screen(id, show),
                        command => self.send(command),
                    }
                }
            });
        }
        self.files(&ctx, &view);
        // It does not get the keyboard: what the user is writing elsewhere could answer. The question
        // of the background process must not end up behind it.
        let is_on_top = view.asks() && view.pairing.as_ref().is_some_and(|p| !p.asking);
        if self.is_on_top != is_on_top {
            self.is_on_top = is_on_top;
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(if self.is_on_top {
                WindowLevel::AlwaysOnTop
            } else {
                WindowLevel::Normal
            }));
        }
        if let Some(pairing) = &view.pairing {
            self.pairing(&ctx, pairing);
        }
    }

    fn send(&self, command: Command) {
        // If this fails the background process is gone, and the window closes by itself.
        let _ = ipc::write_line(&mut self.commands.lock().unwrap(), &command);
    }

    fn look_for_updates(&self, ctx: &Context) {
        let (newer, context) = (self.newer.clone(), ctx.clone());
        thread::spawn(move || {
            *newer.lock().unwrap() = update::find();
            context.request_repaint();
        });
    }

    fn header(&mut self, ui: &mut Ui, view: &View) {
        let p = theme::palette(ui.ctx());
        Panel::top("header")
            .frame(margin(20, 14))
            .show_separator_line(false)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let title = if self.settings_open {
                        "Settings"
                    } else {
                        "Unborder"
                    };
                    ui.label(RichText::new(title).heading());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let label = if self.settings_open {
                            "Done"
                        } else {
                            "Settings"
                        };
                        let escape = self.settings_open && ui.input(|i| i.key_pressed(Key::Escape));
                        if theme::quiet_button(ui, label).clicked() || escape {
                            self.settings_open = !self.settings_open;
                            self.name = view.name.clone();
                        }
                        let newer = *self.newer.lock().unwrap();
                        if let Some(version) = newer.filter(|_| view.settings.look_for_updates) {
                            if theme::quiet_button(ui, "Download").clicked() {
                                update::show_page();
                            }
                            let text = format!("Version {version} is available");
                            ui.label(theme::muted(ui, text));
                        }
                    });
                });
                if let Some(notice) = &view.notice {
                    ui.add_space(4.0);
                    Frame::new()
                        .fill(p.surface)
                        .corner_radius(6)
                        .inner_margin(Margin::symmetric(14, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if theme::quiet_button(ui, "Dismiss").clicked() {
                                        self.send(Command::DismissNotice);
                                    }
                                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                        ui.add(egui::Label::new(notice).wrap());
                                    });
                                });
                            });
                        });
                }
            });
    }

    // -----------------------------------------------------------------------------------
    // Nearby devices and transfers

    fn footer(&mut self, ui: &mut Ui, view: &View) {
        let p = theme::palette(ui.ctx());
        let frame = margin(20, 14).fill(p.surface);
        let shown = view.nearby.len().clamp(1, MAX_ROWS) as f32 * ROW;
        let height = 28.0 + 42.0 + shown + view.transfers.len() as f32 * TRANSFER;
        let panel = Panel::bottom("footer")
            .frame(frame)
            .resizable(false)
            .exact_size(height);
        panel.show_separator_line(false).show(ui, |ui| {
            ui.set_min_height(ui.available_height());
            ui.spacing_mut().item_spacing.y = 0.0;
            for transfer in &view.transfers {
                self.transfer(ui, view, transfer);
            }
            row(ui, 34.0, |ui| {
                ui.label(RichText::new("Nearby").font(theme::semibold(15.0)));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| self.by_address(ui));
            });
            ui.add_space(8.0);
            if view.nearby.is_empty() {
                let text = if view.settings.discoverable {
                    "Open Unborder on another computer on this network. It shows up here by itself."
                } else {
                    "This computer is hidden, so others cannot find it. You can change that in Settings."
                };
                ui.label(theme::muted(ui, text));
            }
            // Without a minimum of its own, because that could be more than there is room for.
            let list = ScrollArea::vertical().min_scrolled_height(0.0);
            list.auto_shrink(false).show(ui, |ui| {
                for device in &view.nearby {
                    row(ui, ROW, |ui| {
                        let (icon, _) = ui.allocate_exact_size(vec2(30.0, 22.0), Sense::hover());
                        desk::computer(ui.painter(), icon, p.muted);
                        ui.add_space(4.0);
                        ui.label(RichText::new(&device.name).font(theme::semibold(14.0)));
                        ui.label(theme::muted(ui, &device.address));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if theme::primary_button(ui, "Connect").clicked() {
                                self.send(Command::Pair(device.id));
                            }
                        });
                    });
                }
            });
        });
    }

    fn by_address(&mut self, ui: &mut Ui) {
        let Some(address) = &mut self.address else {
            if theme::quiet_button(ui, "Connect by IP address").clicked() {
                self.address = Some(String::new());
            }
            return;
        };
        let cancel = theme::quiet_button(ui, "Cancel").clicked();
        let connect = theme::button(ui, "Connect").clicked();
        let field = TextEdit::singleline(address)
            .hint_text("192.168.1.20")
            .desired_width(140.0);
        let field = ui.add(field.margin(vec2(10.0, 7.0)));
        let entered = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        if ui.ctx().memory(|m| m.focused()).is_none() && address.is_empty() {
            field.request_focus();
        }
        if cancel {
            self.address = None;
        } else if (connect || entered) && !address.trim().is_empty() {
            let address = std::mem::take(&mut self.address).unwrap_or_default();
            self.send(Command::PairAddress(address));
        }
    }

    fn transfer(&self, ui: &mut Ui, view: &View, transfer: &TransferView) {
        let p = theme::palette(ui.ctx());
        let name = view.devices.iter().find(|d| d.id == transfer.device);
        let name = name.map_or("another device", |d| d.name.as_str());
        let action = if transfer.incoming {
            "Receiving"
        } else {
            "Sending"
        };
        let way = if transfer.incoming { "from" } else { "to" };
        let part = (transfer.done as f32 / transfer.total.max(1) as f32).min(1.0);
        row(ui, TRANSFER - 16.0, |ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::quiet_button(ui, "Stop").clicked() {
                    self.send(Command::StopTransfer(transfer.id));
                }
                ui.label(theme::muted(ui, format!("{:.0}%", part * 100.0)));
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let text = format!("{action} {} {way} {name}", transfer.label);
                    ui.add(egui::Label::new(text).truncate());
                });
            });
        });
        let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 4.0), Sense::hover());
        ui.painter().rect_filled(bar, 2.0, p.line);
        let done = Rect::from_min_size(bar.min, vec2(bar.width() * part, bar.height()));
        ui.painter().rect_filled(done, 2.0, p.accent);
        ui.add_space(12.0);
    }

    // -----------------------------------------------------------------------------------
    // Pairing

    fn pairing(&self, ctx: &Context, pairing: &PairingView) {
        let name = &pairing.name;
        let Some(code) = &pairing.code else {
            // An incoming request is only worth showing once there is something to compare.
            if !pairing.incoming {
                dialog(ctx, |ui| {
                    ui.label(RichText::new(format!("Connecting to {name}")).heading());
                    ui.add_space(6.0);
                    ui.add(egui::Spinner::new());
                    ui.add_space(10.0);
                    if theme::button(ui, "Cancel").clicked() {
                        self.send(Command::CancelPairing(pairing.id));
                    }
                });
            }
            return;
        };
        // A request can appear at any moment, also right under a click that was meant for something
        // else, and while the user is writing. What they write must not press the button.
        let (now, is_typing) = ctx.input(|input| {
            let is_key = |e: &Event| matches!(e, Event::Key { pressed: true, .. } | Event::Text(_));
            (input.time, input.events.iter().any(is_key))
        });
        let key = egui::Id::unique("code since");
        let shown = ctx.data(|d| d.get_temp::<(u64, f64, bool)>(key));
        // Since when there is nothing new, and whether the last key was meant for this.
        let (since, is_meant) = match shown {
            Some((id, since, is_meant)) if id == pairing.id => (since, is_meant),
            _ => (now, false),
        };
        let left = since + READ_FOR - now;
        let (since, is_meant) = if is_typing {
            (now, left <= 0.0)
        } else {
            (since, is_meant)
        };
        ctx.data_mut(|d| d.insert_temp(key, (pairing.id, since, is_meant)));
        if since + READ_FOR > now {
            ctx.request_repaint_after_secs((since + READ_FOR - now) as f32);
        }
        dialog(ctx, |ui| {
            let title = if pairing.incoming {
                format!("{name} wants to connect")
            } else {
                format!("Connect to {name}")
            };
            ui.label(RichText::new(title).heading());
            ui.label("Check that both screens show the same number.");
            ui.add_space(8.0);
            show_code(ui, code);
            ui.add_space(8.0);
            row(ui, 32.0, |ui| {
                if pairing.confirmed {
                    ui.add(egui::Spinner::new());
                    ui.label(format!("Now confirm on {name}."));
                } else if pairing.asking {
                    ui.add(egui::Spinner::new());
                    ui.label("Now answer the question that has opened.");
                } else {
                    let button = if left > 0.0 {
                        theme::button(ui, "Numbers match")
                    } else {
                        theme::primary_button(ui, "Numbers match")
                    };
                    if !is_meant {
                        button.surrender_focus();
                    }
                    if left <= 0.0 && button.clicked() {
                        // The background process may have a question, which should not stay behind.
                        platform::allow_focus_handover();
                        self.send(Command::ConfirmPairing(pairing.id));
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::button(ui, "Cancel").clicked() {
                        self.send(Command::CancelPairing(pairing.id));
                    }
                });
            });
        });
    }

    // -----------------------------------------------------------------------------------
    // Files

    fn choose_files(&self, id: DeviceId) {
        let commands = self.commands.clone();
        thread::spawn(move || {
            if let Some(files) = rfd::FileDialog::new().set_title("Send files").pick_files() {
                let command = Command::SendFiles(id, files);
                let _ = ipc::write_line(&mut commands.lock().unwrap(), &command);
            }
        });
    }

    /// Files can be dropped anywhere on the window.
    fn files(&mut self, ctx: &Context, view: &View) {
        let online: Vec<_> = view.devices.iter().filter(|d| d.online).collect();
        let (hovering, dropped) = ctx.input(|i| {
            let dropped: Vec<_> = i
                .raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_owned())
                .collect();
            (!i.raw.hovered_files.is_empty(), dropped)
        });
        if hovering {
            dialog(ctx, |ui| {
                let text = match online[..] {
                    [] => "Connect a device first".into(),
                    [device] => format!("Drop to send to {}", device.name),
                    _ => "Drop to send".into(),
                };
                ui.label(RichText::new(text).heading());
            });
        }
        if !dropped.is_empty() {
            match online[..] {
                [] => {}
                [device] => self.send(Command::SendFiles(device.id, dropped)),
                _ => self.dropped = Some(dropped),
            }
        }
        if let Some(files) = self.dropped.take() {
            let mut keep = true;
            dialog(ctx, |ui| {
                ui.label(RichText::new("Send to").heading());
                ui.add_space(4.0);
                for device in &online {
                    if theme::button(ui, &device.name).clicked() {
                        self.send(Command::SendFiles(device.id, files.clone()));
                        keep = false;
                    }
                }
                ui.add_space(4.0);
                if theme::quiet_button(ui, "Cancel").clicked() {
                    keep = false;
                }
            });
            self.dropped = keep.then_some(files);
        }
    }

    // -----------------------------------------------------------------------------------
    // Settings

    fn settings(&mut self, ui: &mut Ui, view: &View) {
        CentralPanel::no_frame()
            .frame(margin(20, 4))
            .show(ui, |ui| {
                ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    ui.set_max_width(540.0);
                    ui.label("Name shown to other devices");
                    let field = TextEdit::singleline(&mut self.name)
                        .desired_width(260.0)
                        .char_limit(40);
                    let field = ui.add(field.margin(vec2(10.0, 7.0)));
                    if field.lost_focus() && self.name != view.name {
                        self.send(Command::Rename(self.name.clone()));
                    }
                    ui.add_space(12.0);

                    let mut s = view.settings.clone();
                    theme::toggle(
                        ui,
                        &mut s.switch_at_edges,
                        "Switch screens at the edge",
                        "Push the pointer past the edge to move to the next device.",
                    );
                    theme::toggle(
                        ui,
                        &mut s.share_clipboard,
                        "Share the clipboard",
                        "Copy on one device and paste on another, including images and files.",
                    );
                    theme::toggle(
                        ui,
                        &mut s.discoverable,
                        "Visible to nearby devices",
                        "Turn this off to hide this computer and refuse new devices.",
                    );
                    theme::toggle(
                        ui,
                        &mut s.start_at_sign_in,
                        "Start when you sign in",
                        "Your devices reconnect by themselves.",
                    );
                    theme::toggle(
                        ui,
                        &mut s.share_screen,
                        "Let other computers show this screen",
                        "Your connected devices can see it at any time, also the lock screen. Until you \
                         lock this computer, it stays on and does not lock itself while one of them \
                         shows it.",
                    );
                    theme::toggle(
                        ui,
                        &mut s.look_for_updates,
                        "Look for new versions",
                        "Asks GitHub when you open this window. Nothing is installed by itself.",
                    );
                    if s != view.settings {
                        if s.look_for_updates && !view.settings.look_for_updates {
                            self.look_for_updates(ui.ctx());
                        }
                        // Show the change right away; the engine confirms it a moment later.
                        self.view.lock().unwrap().settings = s.clone();
                        self.send(Command::Change(s));
                    }
                    for device in &view.devices {
                        self.screen_settings(ui, view, device);
                    }

                    ui.add_space(16.0);
                    ui.label(RichText::new("Keyboard shortcuts").font(theme::semibold(15.0)));
                    egui::Grid::new("shortcuts")
                        .spacing([24.0, 8.0])
                        .show(ui, |ui| {
                            for (keys, action) in [
                                (
                                    "Ctrl + Alt + Shift + Arrow",
                                    "Move to the device on that side",
                                ),
                                ("Ctrl + Alt + Shift + Home", "Bring the pointer back here"),
                                (
                                    "Ctrl + Alt + Shift + P",
                                    "Pin the screen that the pointer is on, or unpin it",
                                ),
                                ("Ctrl + Alt + Shift + L", "Lock all devices"),
                            ] {
                                ui.label(RichText::new(keys).font(theme::semibold(13.5)));
                                ui.label(action);
                                ui.end_row();
                            }
                        });

                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        if theme::button(ui, "Show received files").clicked() {
                            self.send(Command::ShowReceived);
                        }
                        ui.label(theme::muted(
                            ui,
                            concat!("Version ", env!("CARGO_PKG_VERSION")),
                        ));
                    });
                    ui.add_space(16.0);
                });
            });
    }
}

impl Window {
    /// Whether and where to show the screen of another device.
    fn screen_settings(&self, ui: &mut Ui, view: &View, device: &DeviceView) {
        let DeviceView { id, name, .. } = device;
        let mut on = device.show.is_some();
        let changed = theme::toggle(
            ui,
            &mut on,
            &format!("Show the screen of {name} here"),
            "It fills one of your monitors while the pointer is on that computer.",
        );
        if changed {
            self.show_screen(*id, on.then(Show::default));
        }
        let Some(show) = &device.show else { return };
        if device.online && !device.has_video {
            let text = format!(
                "{name} is not ready for this. If that does not change in a moment, install this \
                 version of Unborder there, too."
            );
            ui.label(theme::muted(ui, text));
        }
        ui.label("When the pointer leaves through the");
        ui.horizontal_wrapped(|ui| {
            for (side, text) in [
                (Side::Left, "Left edge"),
                (Side::Right, "Right edge"),
                (Side::Up, "Top edge"),
                (Side::Down, "Bottom edge"),
            ] {
                if theme::choice(ui, device.edge == Some(side), text).clicked() {
                    self.send(Command::Place(*id, side));
                }
            }
        });
        ui.label("Show it on");
        ui.horizontal_wrapped(|ui| {
            // A monitor that is not connected counts as not chosen until it is back.
            let chosen = view
                .monitors
                .iter()
                .find(|m| Some(&m.id) == show.monitor.as_ref());
            if theme::choice(ui, chosen.is_none(), "The monitor at that edge").clicked() {
                let monitor = None;
                self.show_screen(*id, Some(Show { monitor, ..*show }));
            }
            for monitor in &view.monitors {
                let is_chosen = chosen.is_some_and(|c| c.id == monitor.id);
                if theme::choice(ui, is_chosen, &monitor.name).clicked() {
                    let monitor = Some(monitor.id.clone());
                    self.show_screen(*id, Some(Show { monitor, ..*show }));
                }
            }
        });
        if view.monitors.len() > 1 {
            let mut pinned = show.pinned;
            let changed = theme::toggle(
                ui,
                &mut pinned,
                "Pin it to that monitor",
                "It stays when the pointer leaves, as if that monitor were connected to it.",
            );
            if changed {
                self.show_screen(
                    *id,
                    Some(Show {
                        pinned,
                        ..show.clone()
                    }),
                );
            }
        }
        ui.add_space(8.0);
    }

    fn show_screen(&self, id: DeviceId, show: Option<Show>) {
        // Show the change right away; the engine confirms it a moment later.
        let mut view = self.view.lock().unwrap();
        if let Some(device) = view.devices.iter_mut().find(|d| d.id == id) {
            device.show = show.clone();
        }
        drop(view);
        self.send(Command::Show(id, show));
    }
}

fn row(ui: &mut Ui, height: f32, content: impl FnOnce(&mut Ui)) {
    let size = vec2(ui.available_width(), height);
    ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
        ui.set_min_size(size);
        content(ui);
    });
}

fn margin(x: i8, y: i8) -> Frame {
    Frame::new().inner_margin(Margin::symmetric(x, y))
}

fn dialog(ctx: &Context, content: impl FnOnce(&mut Ui)) {
    let p = theme::palette(ctx);
    let frame = Frame::new()
        .fill(p.surface)
        .corner_radius(10)
        .stroke(Stroke::new(1.0, p.line))
        .inner_margin(Margin::same(24));
    let backdrop = p.ground.gamma_multiply(0.8);
    egui::Modal::new(egui::Id::unique("dialog"))
        .frame(frame)
        .backdrop_color(backdrop)
        .show(ctx, |ui| {
            ui.set_width(340.0);
            content(ui);
        });
}

/// The code sits on the same landscape as the screens: these two are about to be joined.
fn show_code(ui: &mut Ui, code: &str) {
    let p = theme::palette(ui.ctx());
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), 108.0), Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, code));
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, p.hills[3]);
    let scene = Rect::from_min_size(rect.min - vec2(0.0, 24.0), rect.size());
    desk::landscape(&painter, p, rect, scene);
    let digits = format!("{} {}", &code[..code.len() / 2], &code[code.len() / 2..]);
    let font = theme::semibold(46.0);
    let white = egui::Color32::WHITE;
    painter.text(
        rect.center() + vec2(0.0, 16.0),
        egui::Align2::CENTER_CENTER,
        digits,
        font,
        white,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{RawInput, pos2};
    use std::{
        io::Read,
        net::{Shutdown, TcpListener},
    };

    /// Shows a request to connect for some seconds while these keys are pressed, and returns what
    /// the window has answered.
    fn answer_to(presses: &[(f64, Key)]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let commands = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut background, _) = listener.accept().unwrap();
        let window = Window {
            view: Default::default(),
            commands: Arc::new(Mutex::new(commands)),
            settings_open: false,
            address: None,
            name: String::new(),
            dropped: None,
            newer: Default::default(),
            is_on_top: false,
        };
        let pairing = PairingView {
            id: 7,
            name: "stranger".into(),
            code: Some("123456".into()),
            incoming: true,
            asking: false,
            confirmed: false,
        };
        let ctx = Context::default();
        theme::install(&ctx);
        let screen = Rect::from_min_size(pos2(0.0, 0.0), vec2(820.0, 600.0));
        for frame in 0..100 {
            let time = frame as f64 / 20.0;
            let mut input = RawInput {
                time: Some(time),
                screen_rect: Some(screen),
                ..Default::default()
            };
            for (at, key) in presses {
                for (at, pressed) in [(*at, true), (*at + 0.05, false)] {
                    if (at - time).abs() < 0.01 {
                        input.events.push(Event::Key {
                            key: *key,
                            physical_key: None,
                            pressed,
                            repeat: false,
                            modifiers: Default::default(),
                        });
                    }
                }
            }
            let mut output = ctx.run_ui(input, |ui| window.pairing(ui.ctx(), &pairing));
            output.textures_delta.clear();
        }
        let _ = window.commands.lock().unwrap().shutdown(Shutdown::Write);
        let mut answer = String::new();
        background.read_to_string(&mut answer).unwrap();
        answer.trim().into()
    }

    /// The window can have the keyboard when somebody asks, and the user be writing something else.
    #[test]
    fn nobody_is_let_in_by_what_the_user_was_writing() {
        use Key::{A, Enter, Space, Tab};
        for presses in [
            &[(0.3, A), (0.6, Space), (1.2, A), (1.5, Space), (2.0, Enter)][..],
            &[(0.5, Tab), (1.5, Space)],
            &[(0.5, Tab), (1.5, Enter)],
            &[(0.5, Tab), (0.8, A), (3.0, Space)],
            &[(1.3, Tab), (1.6, A), (2.0, Space)],
            &[(1.3, Tab), (1.6, Space)],
            &[(0.3, A), (1.2, Tab), (3.0, Space)],
        ] {
            assert_eq!(answer_to(presses), "", "{presses:?}");
        }
    }

    #[test]
    fn a_request_can_be_answered_with_the_keyboard() {
        for key in [Key::Space, Key::Enter] {
            let answer = answer_to(&[(1.2, Key::Tab), (2.4, key)]);
            assert_eq!(answer, r#"{"ConfirmPairing":7}"#);
        }
        // To say no, nobody has to wait.
        let answer = answer_to(&[(1.2, Key::Tab), (1.4, Key::Tab), (1.6, Key::Space)]);
        assert_eq!(answer, r#"{"CancelPairing":7}"#);
    }
}
