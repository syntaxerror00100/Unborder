//! Draws the window on the CPU.
//!
//! The window is small and only redrawn when something changes, so a graphics card would
//! not make it noticeably faster. It would cost a few hundred megabytes of driver memory,
//! and leave the window blank on virtual machines and remote sessions without one.

use egui::{
    ClippedPrimitive, Color32, ImageData, TextureId, TexturesDelta,
    epaint::{ImageDelta, Primitive, Vertex},
};
use std::{collections::HashMap, ops::Range};

/// Positions are whole numbers of 1/256 pixel. With exact arithmetic, neighbouring
/// triangles never overlap or leave a gap.
const SUB: i64 = 256;

#[derive(Default)]
pub struct Painter {
    textures: HashMap<TextureId, Texture>,
}

struct Texture {
    size: [usize; 2],
    pixels: Vec<Color32>,
}

/// The pixels of the window, as 0x00RRGGBB.
pub struct Target<'a> {
    pub pixels: &'a mut [u32],
    pub width: usize,
    pub height: usize,
}

impl Painter {
    pub fn paint(
        &mut self,
        target: &mut Target,
        scale: f32,
        primitives: &[ClippedPrimitive],
        mut textures: TexturesDelta,
    ) {
        for (id, deltas) in textures.set.drain() {
            for delta in deltas {
                self.update(id, delta);
            }
        }
        for ClippedPrimitive {
            clip_rect,
            primitive,
        } in primitives
        {
            let Primitive::Mesh(mesh) = primitive else {
                continue;
            };
            let Some(texture) = self.textures.get(&mesh.texture_id) else {
                continue;
            };
            let pixel = |v: f32, max: usize| (v * scale).round().clamp(0.0, max as f32) as i64;
            let clip = Clip {
                x: pixel(clip_rect.min.x, target.width)..pixel(clip_rect.max.x, target.width),
                y: pixel(clip_rect.min.y, target.height)..pixel(clip_rect.max.y, target.height),
            };
            for corners in mesh.indices.as_chunks::<3>().0 {
                let corners = corners.map(|i| mesh.vertices[i as usize]);
                triangle(target, &clip, texture, scale, corners);
            }
        }
        for id in textures.free.drain() {
            self.textures.remove(&id);
        }
    }

    fn update(&mut self, id: TextureId, delta: ImageDelta) {
        let ImageData::Color(image) = delta.image;
        let [w, h] = image.resolution();
        let Some([left, top]) = delta.pos else {
            self.textures.insert(
                id,
                Texture {
                    size: [w, h],
                    pixels: image.pixels().to_vec(),
                },
            );
            return;
        };
        let Some(texture) = self.textures.get_mut(&id) else {
            return;
        };
        for row in 0..h {
            let start = (top + row) * texture.size[0] + left;
            let from = row * w;
            texture.pixels[start..start + w].copy_from_slice(&image.pixels()[from..from + w]);
        }
    }
}

struct Clip {
    x: Range<i64>,
    y: Range<i64>,
}

fn triangle(target: &mut Target, clip: &Clip, texture: &Texture, scale: f32, v: [Vertex; 3]) {
    let at = |v: &Vertex| {
        let sub = |p: f32| (p * scale * SUB as f32).round() as i64;
        (sub(v.pos.x), sub(v.pos.y))
    };
    let (mut v, mut p) = (v, v.each_ref().map(at));
    let cross = |a: (i64, i64), b: (i64, i64), c: (i64, i64)| {
        (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
    };
    let mut area = cross(p[0], p[1], p[2]);
    if area == 0 {
        return;
    }
    if area < 0 {
        v.swap(1, 2);
        p.swap(1, 2);
        area = -area;
    }

    // A pixel is covered if its centre is on the inner side of all three edges. Each edge
    // is a line a*x + b*y + c, and the same for every pixel apart from x and y.
    let edges = [(p[1], p[2]), (p[2], p[0]), (p[0], p[1])].map(|(from, to)| {
        let (a, b) = (from.1 - to.1, to.0 - from.0);
        // A centre exactly on a shared edge belongs to only one of the two triangles.
        let owns_edge = a > 0 || (a == 0 && b > 0);
        let half = SUB / 2;
        let c = -(a * from.0 + b * from.1) + (a + b) * half - i64::from(!owns_edge);
        (a * SUB, b * SUB, c)
    });

    let (top, bottom) = (p.iter().map(|p| p.1).min(), p.iter().map(|p| p.1).max());
    let rows = top.unwrap_or(0).div_euclid(SUB)..bottom.unwrap_or(0).div_euclid(SUB) + 1;
    let shade = Shade::new(texture, &v, &edges, area);

    for y in rows.start.max(clip.y.start)..rows.end.min(clip.y.end) {
        let (mut start, mut end) = (clip.x.start, clip.x.end);
        for (a, b, c) in edges {
            let rest = b * y + c;
            match a {
                0 if rest < 0 => end = start,
                0 => {}
                1.. => {
                    start = start.max((-rest).div_euclid(a) + i64::from((-rest).rem_euclid(a) > 0))
                }
                _ => end = end.min(rest.div_euclid(-a) + 1),
            }
        }
        if start < end {
            let row = y as usize * target.width;
            let pixels = &mut target.pixels[row + start as usize..row + end as usize];
            shade.fill(pixels, start, y);
        }
    }
}

/// How to colour the inside of a triangle.
enum Shade<'a> {
    Solid(Color32),
    /// Colours that change across the triangle: red, green, blue, alpha.
    Gradient([Plane; 4]),
    /// Text: one colour, with the texture as the stencil.
    Textured {
        texture: &'a Texture,
        u: Plane,
        v: Plane,
        tint: Color32,
    },
}

/// A value that changes linearly: `base + x * dx + y * dy`.
#[derive(Clone, Copy)]
struct Plane {
    base: f32,
    dx: f32,
    dy: f32,
}

impl Plane {
    fn at(&self, x: i64, y: i64) -> f32 {
        self.base + x as f32 * self.dx + y as f32 * self.dy
    }
}

impl<'a> Shade<'a> {
    fn new(texture: &'a Texture, v: &[Vertex; 3], edges: &[(i64, i64, i64); 3], area: i64) -> Self {
        // Each edge function, divided by the area, is the weight of the opposite corner.
        let plane = |values: [f32; 3]| {
            let mut sum = [0.0f64; 3];
            for ((a, b, c), value) in edges.iter().zip(values) {
                let value = value as f64 / area as f64;
                sum[0] += *c as f64 * value;
                sum[1] += *a as f64 * value;
                sum[2] += *b as f64 * value;
            }
            Plane {
                base: sum[0] as f32,
                dx: sum[1] as f32,
                dy: sum[2] as f32,
            }
        };
        let one_color = v[0].color == v[1].color && v[0].color == v[2].color;
        if v[0].uv != v[1].uv || v[0].uv != v[2].uv {
            let [w, h] = texture.size.map(|s| s as f32);
            return Self::Textured {
                texture,
                u: plane(v.map(|v| v.uv.x * w)),
                v: plane(v.map(|v| v.uv.y * h)),
                tint: v[0].color,
            };
        }
        if one_color {
            return Self::Solid(v[0].color);
        }
        let channel = |i: usize| plane(v.map(|v| v.color.to_array()[i] as f32));
        Self::Gradient([channel(0), channel(1), channel(2), channel(3)])
    }

    fn fill(&self, pixels: &mut [u32], x: i64, y: i64) {
        match self {
            Self::Solid(color) if color.a() == 255 => pixels.fill(pack(*color)),
            Self::Solid(color) => pixels.iter_mut().for_each(|p| blend(p, *color)),
            Self::Gradient(channels) => {
                let mut value = channels.map(|c| c.at(x, y) + 0.5);
                for pixel in pixels {
                    let [r, g, b, a] = value.map(|v| v as u8);
                    blend(pixel, Color32::from_rgba_premultiplied(r, g, b, a));
                    for (value, channel) in value.iter_mut().zip(channels) {
                        *value += channel.dx;
                    }
                }
            }
            Self::Textured {
                texture,
                u,
                v,
                tint,
            } => {
                let [w, h] = texture.size;
                let (mut tx, mut ty) = (u.at(x, y), v.at(x, y));
                for pixel in pixels {
                    let (column, row) = ((tx as usize).min(w - 1), (ty as usize).min(h - 1));
                    let texel = texture.pixels[row * w + column];
                    if texel.a() != 0 {
                        blend(pixel, *tint * texel);
                    }
                    tx += u.dx;
                    ty += v.dx;
                }
            }
        }
    }
}

fn pack(c: Color32) -> u32 {
    (c.r() as u32) << 16 | (c.g() as u32) << 8 | c.b() as u32
}

/// Puts a premultiplied colour over a pixel.
fn blend(pixel: &mut u32, color: Color32) {
    let rest = 255 - color.a() as u32;
    let part = |shift: u32, add: u8| {
        let below = (*pixel >> shift & 0xFF) * rest;
        // Divides by 255 with correct rounding.
        (add as u32 + ((below + 128 + (below >> 8)) >> 8)).min(255) << shift
    };
    *pixel = part(16, color.r()) | part(8, color.g()) | part(0, color.b());
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Mesh, Rect, pos2};

    fn paint(meshes: Vec<Mesh>, background: u32) -> Vec<u32> {
        let mut pixels = vec![background; 20 * 20];
        let mut target = Target {
            pixels: &mut pixels,
            width: 20,
            height: 20,
        };
        let white = egui::ColorImage::filled([1, 1], Color32::WHITE);
        let mut textures = TexturesDelta::default();
        textures
            .set
            .entry(TextureId::default())
            .or_default()
            .push(ImageDelta::full(white, Default::default()));
        let primitives: Vec<_> = meshes
            .into_iter()
            .map(|mesh| ClippedPrimitive {
                clip_rect: Rect::from_min_max(pos2(0.0, 0.0), pos2(20.0, 20.0)),
                primitive: Primitive::Mesh(mesh),
            })
            .collect();
        Painter::default().paint(&mut target, 1.0, &primitives, textures);
        pixels
    }

    #[test]
    fn rectangles_cover_exactly_their_pixels() {
        let mut mesh = Mesh::default();
        let rect = Rect::from_min_max(pos2(2.0, 3.0), pos2(7.0, 9.0));
        mesh.add_colored_rect(rect, Color32::from_rgb(1, 2, 3));
        let pixels = paint(vec![mesh], 0);
        for (i, pixel) in pixels.iter().enumerate() {
            let (x, y) = (i % 20, i / 20);
            let inside = (2..7).contains(&x) && (3..9).contains(&y);
            assert_eq!(*pixel, if inside { 0x010203 } else { 0 }, "{x},{y}");
        }
    }

    #[test]
    fn shared_edges_are_drawn_once() {
        // Two triangles of a tilted, half transparent quad. A pixel drawn twice would be
        // brighter than the others, and one drawn by neither would stay black.
        let color = Color32::from_rgba_premultiplied(100, 100, 100, 128);
        let mut mesh = Mesh::default();
        for (x, y) in [(3.3, 1.2), (18.1, 6.7), (14.9, 18.4), (1.6, 12.8)] {
            mesh.colored_vertex(pos2(x, y), color);
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        let pixels = paint(vec![mesh], 0);
        assert!(pixels.iter().all(|p| *p == 0 || *p == 0x646464));
        let covered = pixels.iter().filter(|p| **p != 0).count();
        assert!((170..200).contains(&covered), "{covered}");
        assert_eq!(pixels[10 * 20 + 10], 0x646464, "on the shared diagonal");
    }

    #[test]
    fn gradients_run_from_corner_to_corner() {
        let mut mesh = Mesh::default();
        for (x, y, c) in [
            (0.0, 0.0, 0),
            (20.0, 0.0, 200),
            (20.0, 20.0, 200),
            (0.0, 20.0, 0),
        ] {
            mesh.colored_vertex(pos2(x, y), Color32::from_rgb(c, c, c));
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        let pixels = paint(vec![mesh], 0xFF);
        assert_eq!(pixels[0] & 0xFF, 5);
        assert_eq!(pixels[19] & 0xFF, 195);
        assert!(pixels[..20].windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn shapes_outside_the_window_are_ignored() {
        let mut mesh = Mesh::default();
        let rect = Rect::from_min_max(pos2(-5000.0, -50.0), pos2(5000.0, 5000.0));
        mesh.add_colored_rect(rect, Color32::WHITE);
        assert!(paint(vec![mesh], 0).iter().all(|p| *p == 0xFFFFFF));
    }
}
