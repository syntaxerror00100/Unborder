//! Colours, type and the few controls the window is made of.

use egui::{
    self, Align2, Color32, Context, CornerRadius, CursorIcon, FontData, FontDefinitions,
    FontFamily, FontId, Response, RichText, Role, Sense, Stroke, StrokeKind, TextStyle, Theme, Ui,
    Visuals, WidgetInfo, vec2,
};
use std::sync::Arc;

/// Taken from the landscape that runs across all screens: daybreak in the light theme, the
/// same hills at night in the dark one.
pub struct Palette {
    pub ground: Color32,
    pub surface: Color32,
    pub ink: Color32,
    pub muted: Color32,
    pub line: Color32,
    /// The casing of the computers.
    pub casing: Color32,
    pub accent: Color32,
    pub on_accent: Color32,
    pub sky: [Color32; 2],
    /// From far to near.
    pub hills: [Color32; 4],
}

const fn hex(rgb: u32) -> Color32 {
    Color32::from_rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

const DAY: Palette = Palette {
    ground: hex(0xE6EDF0),
    surface: hex(0xF8FAFB),
    ink: hex(0x15303B),
    muted: hex(0x56707B),
    line: hex(0xC6D3D9),
    casing: hex(0x21404C),
    accent: hex(0x1C5F73),
    on_accent: hex(0xFFFFFF),
    sky: [hex(0x9CC8DC), hex(0xFBE3C6)],
    hills: [hex(0x8FB6C5), hex(0x5C90A4), hex(0x326679), hex(0x194454)],
};

const NIGHT: Palette = Palette {
    ground: hex(0x13222A),
    surface: hex(0x1B2D36),
    ink: hex(0xE3EDF1),
    muted: hex(0x93AAB4),
    line: hex(0x2F4651),
    casing: hex(0x587480),
    accent: hex(0x86C7DA),
    on_accent: hex(0x0C1E26),
    sky: [hex(0x1C3A55), hex(0x6C7F9A)],
    hills: [hex(0x47677F), hex(0x2F4E63), hex(0x1F394A), hex(0x122733)],
};

pub fn palette(ctx: &Context) -> &'static Palette {
    match ctx.theme() {
        Theme::Light => &DAY,
        Theme::Dark => &NIGHT,
    }
}

pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}

pub fn install(ctx: &Context) {
    ctx.set_fonts(fonts());
    for (theme, p, base) in [
        (Theme::Light, &DAY, Visuals::light()),
        (Theme::Dark, &NIGHT, Visuals::dark()),
    ] {
        let mut v = base;
        v.panel_fill = p.ground;
        v.window_fill = p.surface;
        v.window_stroke = Stroke::new(1.0, p.line);
        v.window_corner_radius = CornerRadius::same(8);
        v.menu_corner_radius = CornerRadius::same(8);
        v.extreme_bg_color = p.surface;
        v.override_text_color = Some(p.ink);
        v.hyperlink_color = p.accent;
        v.selection.bg_fill = p.accent.gamma_multiply(0.35);
        v.selection.stroke = Stroke::new(1.0, p.ink);
        let w = &mut v.widgets;
        for state in [&mut w.inactive, &mut w.hovered, &mut w.active, &mut w.open] {
            state.corner_radius = CornerRadius::same(6);
            state.bg_stroke = Stroke::new(1.0, p.line);
            state.fg_stroke = Stroke::new(1.0, p.ink);
            state.weak_bg_fill = Color32::TRANSPARENT;
            state.expansion = 0.0;
        }
        w.hovered.weak_bg_fill = p.line.gamma_multiply(0.5);
        w.active.weak_bg_fill = p.line;
        w.noninteractive.bg_stroke = Stroke::new(1.0, p.line);
        ctx.set_visuals_of(theme, v);
    }
    ctx.all_styles_mut(|style| {
        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(14.0));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::proportional(14.0));
        style
            .text_styles
            .insert(TextStyle::Small, FontId::proportional(12.5));
        style.text_styles.insert(TextStyle::Heading, semibold(20.0));
        style.spacing.item_spacing = vec2(8.0, 6.0);
        style.spacing.button_padding = vec2(12.0, 6.0);
        style.interaction.selectable_labels = false;
    });
}

/// Uses the system's own typeface so the window looks at home, with the bundled one for
/// anything it does not cover.
fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let bundled = fonts.families[&FontFamily::Proportional].clone();
    let mut semibold = bundled;
    for (name, file) in [
        ("system", "segoeui.ttf"),
        ("system-semibold", "seguisb.ttf"),
    ] {
        let windows = std::env::var("WINDIR").unwrap_or_default();
        let Ok(bytes) = std::fs::read(format!("{windows}/Fonts/{file}")) else {
            continue;
        };
        fonts
            .font_data
            .insert(name.into(), Arc::new(FontData::from_owned(bytes)));
        if name == "system" {
            let family = fonts.families.get_mut(&FontFamily::Proportional);
            family.expect("always present").insert(0, name.into());
        } else {
            semibold.insert(0, name.into());
        }
    }
    fonts
        .families
        .insert(FontFamily::Name("semibold".into()), semibold);
    fonts
}

pub fn muted(ui: &Ui, text: impl Into<String>) -> RichText {
    RichText::new(text).small().color(palette(ui.ctx()).muted)
}

/// The one thing to do next. At most one of these per view.
pub fn primary_button(ui: &mut Ui, text: &str) -> Response {
    let p = palette(ui.ctx());
    solid_button(ui, text, p.accent, p.on_accent)
}

pub fn button(ui: &mut Ui, text: &str) -> Response {
    let p = palette(ui.ctx());
    solid_button(ui, text, p.line.gamma_multiply(0.7), p.ink)
}

fn solid_button(ui: &mut Ui, text: &str, fill: Color32, ink: Color32) -> Response {
    let text = RichText::new(text).font(semibold(13.5)).color(ink);
    // Not in a scope of its own: a row can only move a button to the next line, instead of
    // breaking its text, if the button is directly in it.
    let style = ui.style().clone();
    let w = &mut ui.visuals_mut().widgets;
    for (state, shade) in [
        (&mut w.inactive, 1.0),
        (&mut w.hovered, 0.88),
        (&mut w.active, 0.75),
    ] {
        state.weak_bg_fill = fill.gamma_multiply(shade);
        state.bg_stroke = Stroke::NONE;
    }
    let button = egui::Button::new(text)
        .wrap_mode(egui::TextWrapMode::Extend)
        .min_size(vec2(84.0, 32.0));
    let response = ui.add(button);
    ui.set_style(style);
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// One of several, of which one is selected.
pub fn choice(ui: &mut Ui, selected: bool, text: &str) -> Response {
    let p = palette(ui.ctx());
    let response = if selected {
        solid_button(ui, text, p.accent, p.on_accent)
    } else {
        solid_button(ui, text, p.line.gamma_multiply(0.7), p.ink)
    };
    response.widget_info(|| WidgetInfo::selected(Role::RadioButton, true, selected, text));
    response
}

/// Looks like text, for things that are rarely needed.
pub fn quiet_button(ui: &mut Ui, text: &str) -> Response {
    let text = RichText::new(text).color(palette(ui.ctx()).accent);
    let button = egui::Button::new(text)
        .frame_when_inactive(false)
        .stroke(Stroke::NONE);
    ui.add(button).on_hover_cursor(CursorIcon::PointingHand)
}

/// A labelled switch, with a text that explains it. Clicking the text works too.
pub fn toggle(ui: &mut Ui, on: &mut bool, title: &str, detail: &str) -> bool {
    let p = palette(ui.ctx());
    let width = ui.available_width();
    let size = vec2(40.0, 22.0);
    let (small, room) = (FontId::proportional(12.5), width - size.x - 16.0);
    let detail = ui.painter().layout(detail.into(), small, p.muted, room);
    // One line of it has room anyway.
    let more: f32 = detail.rows.iter().skip(1).map(|row| row.height()).sum();
    let (rect, response) = ui.allocate_exact_size(vec2(width, 52.0 + more), Sense::click());
    let changed = response.clicked();
    if changed {
        *on = !*on;
    }
    response.widget_info(|| WidgetInfo::selected(Role::CheckBox, true, *on, title));

    let painter = ui.painter();
    let left = rect.left_top();
    painter.text(
        left + vec2(0.0, 8.0),
        Align2::LEFT_TOP,
        title,
        FontId::proportional(14.5),
        p.ink,
    );
    painter.galley(left + vec2(0.0, 28.0), detail, p.muted);

    let track = egui::Rect::from_center_size(rect.right_center() - vec2(size.x / 2.0, 0.0), size);
    let t = ui.ctx().animate_bool_responsive(response.id, *on);
    let fill = p.line.lerp_to_gamma(p.accent, t);
    painter.rect_filled(track, 11.0, fill);
    let knob = egui::pos2(
        egui::lerp(track.left() + 11.0..=track.right() - 11.0, t),
        track.center().y,
    );
    painter.circle_filled(knob, 8.0, p.surface);
    if response.has_focus() {
        let ring = Stroke::new(2.0, p.accent);
        painter.rect_stroke(track.expand(3.0), 14.0, ring, StrokeKind::Middle);
    }
    response.on_hover_cursor(CursorIcon::PointingHand);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{RawInput, Rect, Shape, pos2};

    const SHORT: &str = "Your devices reconnect by themselves.";
    const LONG: &str = "Your connected devices can see it at any time, also the lock screen. Until \
                        you lock this computer, it stays on and does not lock itself while one of \
                        them shows it.";

    /// Where everything in a row is, if there is so much room for it.
    struct Row {
        all: Rect,
        title: Rect,
        detail: Rect,
        switch: Rect,
    }

    fn row(width: f32, detail: &str) -> Row {
        let ctx = Context::default();
        install(&ctx);
        let mut all = Rect::NOTHING;
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(820.0, 600.0))),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let row = ui.scope(|ui| {
                ui.set_max_width(width);
                toggle(ui, &mut true, "A title", detail);
            });
            all = row.response.rect;
        });
        output.textures_delta.clear(); // Nobody draws it.
        let (mut texts, mut switch) = (vec![], None);
        for shape in &output.shapes {
            match &shape.shape {
                Shape::Text(text) => texts.push(Rect::from_min_size(text.pos, text.galley.size())),
                Shape::Rect(rect) => switch = Some(rect.rect),
                _ => {}
            }
        }
        let [title, detail] = texts[..] else {
            panic!("{texts:?}");
        };
        let switch = switch.expect("there is no switch");
        Row {
            all,
            title,
            detail,
            switch,
        }
    }

    /// The settings have the first width. The smallest window has only room for the second.
    #[test]
    fn no_text_gets_below_its_switch_or_out_of_its_row() {
        for width in [540.0, 520.0] {
            let below = |row: &Row| row.all.bottom() - row.detail.bottom();
            let short = row(width, SHORT);
            for (row, text) in [(&short, SHORT), (&row(width, LONG), LONG)] {
                for place in [row.title, row.detail] {
                    assert!(row.all.contains_rect(place), "{width}: {place:?}, {text}");
                    assert!(
                        place.right() < row.switch.left(),
                        "{width}: {place:?}, {text}"
                    );
                }
                assert_eq!(row.all.width(), width);
                assert_eq!(row.switch.right(), row.all.right());
                assert_eq!(row.switch.center().y, row.all.center().y);
                // As much room above and below as with a single line.
                assert_eq!(row.title.left_top(), row.all.left_top() + vec2(0.0, 8.0));
                assert_eq!(row.detail.left_top(), row.all.left_top() + vec2(0.0, 28.0));
                assert_eq!(below(row), below(&short));
            }
            assert_eq!(short.all.height(), 52.0);
        }
    }
}
