//! The arrangement of computers. One landscape continues across all connected screens, so
//! the picture itself shows which devices are joined up and which are not.

use super::theme::{self, Palette};
use crate::{
    config::Show,
    id::DeviceId,
    ipc::{Command, DeviceView, View},
    layout::Cell,
};
use egui::{
    self, Align2, Color32, CursorIcon, FontId, Painter, Pos2, Rect, Sense, Shape, Stroke,
    StrokeKind, Ui, Vec2, emath,
    epaint::Mesh,
    pos2,
    text::{LayoutJob, TextWrapping},
    vec2,
};

/// Space between neighbouring computers.
const GAP: f32 = 8.0;
/// Height of a computer compared to its width, with the stand.
const ASPECT: f32 = 0.7;
/// Size of the button that pins a screen, if there is enough room.
const PIN: f32 = 26.0;

struct Tile<'a> {
    id: DeviceId,
    name: &'a str,
    cell: Cell,
    /// Nothing for this computer.
    device: Option<&'a DeviceView>,
}

impl Tile<'_> {
    fn is_on(&self) -> bool {
        self.device.is_none_or(|d| d.online)
    }
}

/// Shows the arrangement and returns what the user asked for.
pub fn show(ui: &mut Ui, view: &View) -> Vec<Command> {
    let mut commands = vec![];
    let (canvas, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
    let Some(me) = view.id else { return commands };

    let here = Tile {
        id: me,
        name: &view.name,
        cell: view.cell,
        device: None,
    };
    let others = view.devices.iter().map(|d| Tile {
        id: d.id,
        name: &d.name,
        cell: d.cell,
        device: Some(d),
    });
    let tiles: Vec<Tile> = std::iter::once(here).chain(others).collect();
    let grid = Grid::fit(canvas, tiles.iter().map(|t| t.cell));
    let p = theme::palette(ui.ctx());
    let painter = ui.painter_at(canvas);

    // Work out where everything is first, so that the dragged screen is drawn on top.
    let mut placed = vec![];
    let mut dragged = None;
    for tile in &tiles {
        let id = ui.scope_id().with(tile.id.0);
        let home = grid.rect(tile.cell);
        let time = if ui.ctx().is_being_dragged(id) {
            0.0
        } else {
            0.18
        };
        let x = ui
            .ctx()
            .animate_value_with_time(id.with("x"), home.left(), time);
        let y = ui
            .ctx()
            .animate_value_with_time(id.with("y"), home.top(), time);
        let mut rect = Rect::from_min_size(pos2(x, y), home.size());

        let sense = if tiles.len() > 1 {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        };
        let response = ui.interact(rect, id, sense);
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tile.name));
        // The distance is no longer known once the button is released, so remember it.
        let moved = response.total_drag_delta();
        if let Some(offset) = moved {
            ui.data_mut(|d| d.insert_temp(id, offset));
        }
        let dropped = response
            .drag_stopped()
            .then(|| ui.data(|d| d.get_temp(id)))
            .flatten();
        if let Some(offset) = moved.or(dropped) {
            rect = rect.translate(offset);
            let target = grid.cell_at(rect.center());
            if dropped.is_some() {
                // Continue from where it was let go instead of jumping back first.
                ui.ctx()
                    .animate_value_with_time(id.with("x"), rect.left(), 0.0);
                ui.ctx()
                    .animate_value_with_time(id.with("y"), rect.top(), 0.0);
                if target != tile.cell {
                    commands.push(Command::Move(tile.id, target));
                }
            } else {
                dragged = Some((placed.len(), target));
            }
        }
        placed.push((tile, rect, response));
    }

    if let Some((_, target)) = dragged {
        let slot = grid.rect(target).shrink(1.0);
        painter.rect_stroke(slot, 0.0, Stroke::new(2.0, p.accent), StrokeKind::Inside);
    }
    let on = placed
        .iter()
        .filter(|(t, ..)| t.is_on())
        .map(|(_, rect, _)| screen_of(*rect));
    let scene = on.fold(Rect::NOTHING, Rect::union);
    let order = (0..placed.len()).filter(|i| Some(*i) != dragged.map(|d| d.0));
    for i in order.chain(dragged.map(|d| d.0)) {
        let (tile, rect, response) = &placed[i];
        draw(
            &painter,
            p,
            tile,
            *rect,
            scene,
            response.hovered() || response.has_focus(),
        );
        let pointer_is_here = view.focus.unwrap_or(me) == tile.id;
        if pointer_is_here && tiles.len() > 1 {
            draw_pointer(&painter, screen_of(*rect).right_top() + vec2(-24.0, 12.0));
        }
        if let Some(command) = tile
            .device
            .and_then(|device| pin_button(ui, &painter, p, screen_of(*rect), device, view))
        {
            commands.push(command);
        }
    }

    if tiles.len() == 1 {
        let text = "Your other computers appear here once they are connected.";
        let at = placed[0].1.center_bottom() + vec2(0.0, 20.0);
        painter.text(
            at,
            Align2::CENTER_TOP,
            text,
            FontId::proportional(14.0),
            p.muted,
        );
    }

    for (tile, _, response) in placed {
        let response = response.on_hover_cursor(CursorIcon::Grab);
        if let Some(device) = tile.device {
            menu(&response, device, view, &mut commands);
        }
    }
    commands
}

/// Whether the screen of this device is pinned to a monitor of this one, or nothing if that is not
/// possible.
fn is_pinned(device: &DeviceView, view: &View) -> Option<bool> {
    let pinned = device.show.as_ref().is_some_and(|show| show.pinned);
    let can_pin = device.online && device.has_video && view.monitors.len() > 1;
    (pinned || can_pin).then_some(pinned)
}

fn pin(device: &DeviceView, pinned: bool) -> Command {
    let show = device.show.clone().unwrap_or_default();
    Command::Show(device.id, Some(Show { pinned, ..show }))
}

/// The pin in the corner of a screen. Returns what to do if it was clicked.
fn pin_button(
    ui: &Ui,
    painter: &Painter,
    p: &Palette,
    screen: Rect,
    device: &DeviceView,
    view: &View,
) -> Option<Command> {
    let pinned = is_pinned(device, view)?;
    let size = PIN.min(screen.height() * 0.5);
    let rect = Rect::from_min_size(screen.min + Vec2::splat(size * 0.25), Vec2::splat(size));
    let id = ui.scope_id().with((device.id.0, "pin"));
    let text = if pinned {
        "Unpin its screen from your monitor"
    } else {
        "Pin its screen to your monitor"
    };
    let response = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(text);
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, pinned, text));
    let lit = response.hovered() || response.has_focus();
    let (fill, ink) = if pinned {
        (p.accent, p.on_accent)
    } else {
        (
            p.hills[3].gamma_multiply(if lit { 0.95 } else { 0.6 }),
            Color32::WHITE,
        )
    };
    painter.circle_filled(rect.center(), size / 2.0, fill);
    if lit {
        let ring = Stroke::new(1.5, Color32::WHITE);
        painter.circle_stroke(rect.center(), size / 2.0, ring);
    }
    draw_pin(painter, rect.shrink(size * 0.2), ink, pinned);
    response.clicked().then(|| pin(device, !pinned))
}

fn menu(response: &egui::Response, device: &DeviceView, view: &View, commands: &mut Vec<Command>) {
    let clicked = response.clicked() || response.secondary_clicked();
    let open = clicked.then_some(egui::SetOpenCommand::Bool(true));
    egui::Popup::menu(response)
        .open_memory(open)
        .at_pointer_fixed()
        .show(|ui| {
            ui.set_min_width(150.0);
            if let Some(latency) = device.latency.filter(|_| device.online) {
                let text = format!("Connected, {:.1} ms away", latency as f32 / 1000.0);
                ui.label(theme::muted(ui, text));
                if ui.button("Send files…").clicked() {
                    commands.push(Command::SendFiles(device.id, vec![]));
                    ui.close();
                }
            } else {
                ui.label(theme::muted(
                    ui,
                    "Not connected. It reconnects when it is on.",
                ));
            }
            if let Some(pinned) = is_pinned(device, view) {
                let text = if pinned {
                    "Unpin its screen"
                } else {
                    "Pin its screen here"
                };
                if ui.button(text).clicked() {
                    commands.push(pin(device, !pinned));
                    ui.close();
                }
            }
            if ui.button("Remove").clicked() {
                commands.push(Command::Unpair(device.id));
                ui.close();
            }
        });
}

/// The part of a computer that shows something.
fn screen_of(computer: Rect) -> Rect {
    let mut monitor = computer;
    monitor.max.y -= computer.height() * 0.15;
    monitor.shrink(bezel(computer))
}

fn bezel(computer: Rect) -> f32 {
    (computer.width() * 0.024).clamp(2.0, 5.0)
}

/// Draws a monitor on its stand, around `screen_of` the same area.
pub fn computer(painter: &Painter, rect: Rect, casing: Color32) {
    let (bezel, screen) = (bezel(rect), screen_of(rect));
    let monitor = screen.expand(bezel);
    let stroke = Stroke::new(bezel, casing);
    painter.rect_stroke(monitor, bezel * 1.4, stroke, StrokeKind::Inside);

    let (x, unit) = (rect.center().x, rect.width() / 100.0);
    let foot = Rect::from_min_max(
        pos2(x - 17.0 * unit, rect.bottom() - 2.6 * unit),
        pos2(x + 17.0 * unit, rect.bottom()),
    );
    let neck = vec![
        pos2(x - 5.5 * unit, monitor.bottom() - 0.5),
        pos2(x + 5.5 * unit, monitor.bottom() - 0.5),
        pos2(x + 7.5 * unit, foot.top() + 0.5),
        pos2(x - 7.5 * unit, foot.top() + 0.5),
    ];
    let shade = casing.gamma_multiply(0.75);
    painter.add(Shape::convex_polygon(neck, shade, Stroke::NONE));
    painter.rect_filled(foot, 1.3 * unit, casing);
}

fn draw(painter: &Painter, p: &Palette, tile: &Tile, rect: Rect, scene: Rect, lit: bool) {
    let screen = screen_of(rect);
    let (name_color, detail_color, casing);
    if tile.is_on() {
        // Reaches a little under the casing, so that nothing shines through in between.
        let picture = screen.expand(1.0);
        let inside = painter.with_clip_rect(picture);
        landscape(&inside, p, picture, scene);
        shade_for_text(&inside, p.hills[3], picture);
        (name_color, detail_color) = (Color32::WHITE, Color32::from_white_alpha(205));
        casing = p.casing;
    } else {
        painter.rect_filled(screen, 0.0, p.line.gamma_multiply(0.35));
        (name_color, detail_color) = (p.muted, p.muted);
        casing = p.line;
    }
    computer(painter, rect, if lit { p.accent } else { casing });
    let detail = match tile.device {
        None => "This computer",
        Some(device) if device.online => "Connected",
        Some(_) => "Off or out of reach",
    };
    let mut at = screen.left_bottom() + vec2(10.0, -8.0);
    let lines = [
        (detail, FontId::proportional(12.0), detail_color),
        (tile.name, theme::semibold(14.0), name_color),
    ];
    // With many computers in a small window there is only room for the name.
    let skip = if screen.width() < 116.0 { 1 } else { 0 };
    for (text, font, color) in lines.into_iter().skip(skip) {
        let mut line = LayoutJob::simple_singleline(text.into(), font, color);
        line.wrap = TextWrapping::truncate_at_width(screen.width() - 20.0);
        let line = painter.layout_job(line);
        at.y -= line.size().y;
        painter.galley(at, line, color);
        at.y -= 1.0;
    }
}

/// Darkens the lower part of a screen, because a screen high up shows only bright sky.
fn shade_for_text(painter: &Painter, color: Color32, rect: Rect) {
    let mut shade = Mesh::default();
    let top = rect.bottom() - 78.0f32.min(rect.height());
    for (y, color) in [
        (top, Color32::TRANSPARENT),
        (rect.bottom() - 38.0, color.gamma_multiply(0.72)),
        (rect.bottom(), color.gamma_multiply(0.9)),
    ] {
        shade.colored_vertex(pos2(rect.left(), y), color);
        shade.colored_vertex(pos2(rect.right(), y), color);
    }
    for n in [0, 2] {
        shade.add_triangle(n, n + 1, n + 2);
        shade.add_triangle(n + 1, n + 2, n + 3);
    }
    painter.add(shade);
}

/// Draws the part of the landscape that is visible through `view`. `scene` is the area
/// around all connected screens, so the same hill continues from one to the next.
pub fn landscape(painter: &Painter, p: &Palette, view: Rect, scene: Rect) {
    let mut sky = Mesh::default();
    for (corner, color) in [
        (view.left_top(), p.sky[0]),
        (view.right_top(), p.sky[0]),
        (view.right_bottom(), p.sky[1]),
        (view.left_bottom(), p.sky[1]),
    ] {
        // The horizon glows a little above the nearest hills.
        let t = emath::remap(
            corner.y,
            scene.top()..=scene.top() + scene.height() * 0.7,
            0.0..=1.0,
        );
        let shade = p.sky[0].lerp_to_gamma(p.sky[1], t.clamp(0.0, 1.0));
        sky.colored_vertex(corner, if scene.is_positive() { shade } else { color });
    }
    sky.add_triangle(0, 1, 2);
    sky.add_triangle(0, 2, 3);
    painter.add(sky);

    for (i, color) in p.hills.iter().enumerate() {
        let i = i as f32;
        let base = scene.top() + scene.height() * (0.46 + 0.13 * i);
        let height = scene.height().min(160.0) * (0.15 - 0.015 * i);
        let ridge = |x: f32| {
            let x = (x - scene.center().x) / (62.0 + 16.0 * i) + i * 2.3;
            base - height * (0.6 * x.sin() + 0.3 * (2.3 * x + i).sin() + 0.1 * (5.9 * x).sin())
        };
        let mut hill = Mesh::default();
        let steps = (view.width() / 3.0).ceil().max(1.0) as u32;
        for step in 0..=steps {
            let x = emath::lerp(view.x_range(), step as f32 / steps as f32);
            hill.colored_vertex(pos2(x, ridge(x)), *color);
            hill.colored_vertex(pos2(x, view.bottom().max(ridge(x))), *color);
            if step > 0 {
                let n = step * 2;
                hill.add_triangle(n - 2, n - 1, n);
                hill.add_triangle(n - 1, n, n + 1);
            }
        }
        painter.add(hill);
    }
}

/// A drawing pin, upright and filled if it is stuck in, and otherwise tilted.
fn draw_pin(painter: &Painter, rect: Rect, color: Color32, stuck: bool) {
    let unit = rect.width() / 16.0;
    let turn = emath::Rot2::from_angle(if stuck { 0.0 } else { 0.7 });
    let at = |x: f32, y: f32| rect.center() + turn * (vec2(x - 8.0, y - 8.0) * unit);
    let line = Stroke::new(1.6 * unit.max(0.6), color);
    let body = vec![at(5.6, 1.5), at(10.4, 1.5), at(11.2, 8.5), at(4.8, 8.5)];
    let fill = if stuck { color } else { Color32::TRANSPARENT };
    painter.add(Shape::convex_polygon(body, fill, line));
    painter.line_segment([at(4.2, 1.2), at(11.8, 1.2)], line);
    painter.line_segment([at(2.8, 8.8), at(13.2, 8.8)], line);
    painter.line_segment([at(8.0, 8.8), at(8.0, 15.0)], line);
}

fn draw_pointer(painter: &Painter, tip: Pos2) {
    let points = [
        (0.0, 0.0),
        (0.0, 15.5),
        (3.6, 12.2),
        (6.2, 17.6),
        (8.6, 16.5),
        (6.1, 11.2),
        (10.9, 11.0),
    ];
    let outline: Vec<Pos2> = points.iter().map(|(x, y)| tip + vec2(*x, *y)).collect();
    // Two convex parts; the outline on top hides the seam.
    for part in [vec![0, 1, 2, 5, 6], vec![2, 3, 4, 5]] {
        let part = part.into_iter().map(|i| outline[i]).collect();
        painter.add(Shape::convex_polygon(part, Color32::WHITE, Stroke::NONE));
    }
    let ink = Color32::from_rgb(0x12, 0x27, 0x33);
    painter.add(Shape::closed_line(outline, Stroke::new(1.2, ink)));
}

/// Maps cells to positions, with the whole arrangement centred and as large as fits.
struct Grid {
    origin: Pos2,
    step: Vec2,
}

impl Grid {
    fn fit(canvas: Rect, cells: impl Iterator<Item = Cell> + Clone) -> Self {
        let range = |values: &mut dyn Iterator<Item = i32>| {
            values.fold((i32::MAX, i32::MIN), |(lo, hi), v| (lo.min(v), hi.max(v)))
        };
        let (left, right) = range(&mut cells.clone().map(|c| c.0));
        let (top, bottom) = range(&mut cells.map(|c| c.1));
        let (columns, rows) = ((right - left + 1) as f32, (bottom - top + 1) as f32);
        // Leave room around the edge to drag a screen to a new side.
        let width = ((canvas.width() - 120.0) / columns)
            .min((canvas.height() - 70.0) / rows / ASPECT)
            .clamp(60.0, 200.0);
        let step = vec2(width, width * ASPECT);
        let size = vec2(columns * step.x, rows * step.y);
        let corner = canvas.center() - size / 2.0;
        Self {
            origin: corner - vec2(left as f32 * step.x, top as f32 * step.y),
            step,
        }
    }

    fn rect(&self, cell: Cell) -> Rect {
        let min = self.origin + vec2(cell.0 as f32 * self.step.x, cell.1 as f32 * self.step.y);
        Rect::from_min_size(min, self.step - Vec2::splat(GAP))
    }

    fn cell_at(&self, p: Pos2) -> Cell {
        let offset = p - self.origin;
        (
            (offset.x / self.step.x).floor() as i32,
            (offset.y / self.step.y).floor() as i32,
        )
    }
}
