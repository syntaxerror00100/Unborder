//! Draws the menu over the picture. See `crate::menu`.

use super::libraries;
use crate::menu::{Area, Bar, Look};
use anyhow::Result;
use windows::{
    Win32::Graphics::{
        Direct2D::{Common::*, *},
        DirectWrite::*,
    },
    core::w,
};
use windows_numerics::Vector2;

/// The colors of the window at night, because this is on top of whatever is on that screen.
const GROUND: D2D1_COLOR_F = color(0x13222A, 0.76);
const INK: D2D1_COLOR_F = color(0xFFFFFF, 1.0);
const LINE: D2D1_COLOR_F = color(0xFFFFFF, 0.22);
const BUTTON: D2D1_COLOR_F = color(0xFFFFFF, 0.16);
const LIT: D2D1_COLOR_F = color(0xFFFFFF, 0.32);

const fn color(rgb: u32, alpha: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((rgb >> 16) & 0xFF) as f32 / 255.0,
        g: ((rgb >> 8) & 0xFF) as f32 / 255.0,
        b: (rgb & 0xFF) as f32 / 255.0,
        a: alpha,
    }
}

fn rect(area: Area) -> D2D_RECT_F {
    D2D_RECT_F {
        left: area.left,
        top: area.top,
        right: area.right,
        bottom: area.bottom,
    }
}

fn rounded(rect: D2D_RECT_F, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT {
        rect,
        radiusX: radius,
        radiusY: radius,
    }
}

pub struct Painter {
    brush: ID2D1SolidColorBrush,
    font: IDWriteTextFormat,
    scale: f32,
}

impl Painter {
    pub fn new(drawing: &ID2D1DeviceContext, scale: f32) -> Result<Self> {
        unsafe {
            let texts = libraries::text_factory()?;
            let font = texts.CreateTextFormat(
                w!("Segoe UI"),
                None,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                14.0 * scale,
                w!(""),
            )?;
            font.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            font.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            // Long names end in three dots.
            let trimming = DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                ..Default::default()
            };
            font.SetTrimming(&trimming, &texts.CreateEllipsisTrimmingSign(&font)?)?;
            Ok(Self {
                brush: drawing.CreateSolidColorBrush(&INK, None)?,
                font,
                scale,
            })
        }
    }

    /// Has to be called between `BeginDraw` and `EndDraw`.
    pub fn draw(&self, drawing: &ID2D1DeviceContext, look: &Look, name: &str) {
        match look {
            Look::Tab(area) => self.tab(drawing, *area),
            Look::Bar(bar) => self.bar(drawing, bar, name),
        }
    }

    fn tab(&self, drawing: &ID2D1DeviceContext, area: Area) {
        let s = self.scale;
        let (x, y) = (
            (area.left + area.right) / 2.0,
            (area.top + area.bottom) / 2.0,
        );
        unsafe {
            drawing.PushAxisAlignedClip(&rect(area), D2D1_ANTIALIAS_MODE_ALIASED);
            self.ground(drawing, rect(area), 5.0 * s);
            self.brush.SetColor(&INK);
            // An arrow that points down.
            for side in [-1.0, 1.0] {
                let at = |dx: f32, dy: f32| Vector2 {
                    X: x + dx * side * s,
                    Y: y + dy * s,
                };
                drawing.DrawLine(at(5.0, -2.0), at(-0.4, 1.4), &self.brush, 1.5 * s, None);
            }
            drawing.PopAxisAlignedClip();
        }
    }

    /// Something that hangs from the edge. Only the lower corners are round. The others are above
    /// the edge, where nothing is drawn.
    unsafe fn ground(&self, drawing: &ID2D1DeviceContext, area: D2D_RECT_F, radius: f32) {
        let hanging = D2D_RECT_F {
            top: area.top - 20.0 * self.scale,
            ..area
        };
        let inner = D2D_RECT_F {
            left: hanging.left + 0.5,
            top: hanging.top,
            right: hanging.right - 0.5,
            bottom: hanging.bottom - 0.5,
        };
        unsafe {
            self.brush.SetColor(&GROUND);
            drawing.FillRoundedRectangle(&rounded(hanging, radius), &self.brush);
            self.brush.SetColor(&LINE);
            drawing.DrawRoundedRectangle(&rounded(inner, radius), &self.brush, 1.0, None);
        }
    }

    fn bar(&self, drawing: &ID2D1DeviceContext, look: &Bar, name: &str) {
        let s = self.scale;
        let (bar, button) = (rect(look.area), rect(look.button));
        unsafe {
            let visible = D2D_RECT_F {
                top: look.top,
                ..bar
            };
            drawing.PushAxisAlignedClip(&visible, D2D1_ANTIALIAS_MODE_ALIASED);
            self.ground(drawing, bar, 9.0 * s);

            self.brush
                .SetColor(if look.is_lit { &LIT } else { &BUTTON });
            drawing.FillRoundedRectangle(&rounded(button, 5.0 * s), &self.brush);

            self.brush.SetColor(&INK);
            self.text(
                drawing,
                name,
                bar.left + 14.0 * s,
                bar,
                button.left - 8.0 * s,
            );
            let middle = (button.top + button.bottom) / 2.0;
            self.pin(drawing, button.left + 17.0 * s, middle, look.is_pinned);
            let action = if look.is_pinned { "Unpin" } else { "Pin" };
            self.text(
                drawing,
                action,
                button.left + 32.0 * s,
                button,
                button.right,
            );
            drawing.PopAxisAlignedClip();
        }
    }

    /// In the middle of the height of `row`.
    unsafe fn text(
        &self,
        drawing: &ID2D1DeviceContext,
        text: &str,
        left: f32,
        row: D2D_RECT_F,
        right: f32,
    ) {
        let text: Vec<u16> = text.encode_utf16().collect();
        // The letters look too low otherwise.
        let up = self.scale;
        let room = D2D_RECT_F {
            left,
            top: row.top - up,
            right: right.max(left),
            bottom: row.bottom - up,
        };
        unsafe {
            // Colored edges do not work on something that shines through.
            drawing.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            drawing.DrawText(
                &text,
                &self.font,
                &room,
                &self.brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    /// The same drawing pin as in the window: upright if it is stuck in, and otherwise tilted.
    unsafe fn pin(&self, drawing: &ID2D1DeviceContext, x: f32, y: f32, stuck: bool) {
        let s = self.scale * 0.95;
        let (sin, cos) = if stuck { 0.0f32 } else { 0.7 }.sin_cos();
        let at = |dx: f32, dy: f32| Vector2 {
            X: x + (dx * cos - dy * sin) * s,
            Y: y + (dx * sin + dy * cos) * s,
        };
        let line = |from, to, width: f32| unsafe {
            drawing.DrawLine(from, to, &self.brush, width * s, None);
        };
        if stuck {
            line(at(0.0, -6.5), at(0.0, 0.5), 5.4);
        } else {
            line(at(-2.4, -6.5), at(-3.0, 0.5), 1.4);
            line(at(2.4, -6.5), at(3.0, 0.5), 1.4);
        }
        line(at(-3.8, -6.6), at(3.8, -6.6), 1.5);
        line(at(-5.0, 0.7), at(5.0, 0.7), 1.5);
        line(at(0.0, 0.7), at(0.0, 6.6), 1.5);
    }
}
