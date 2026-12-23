//! What the pointer looks like.

use crate::screen::PointerImage;

/// The three ways the system describes a pointer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// Two masks of one bit per pixel, one below the other.
    Monochrome,
    Color,
    /// Colors that either replace what is below or are combined with it.
    Masked,
}

enum Pixel {
    /// Blue, green, red and alpha.
    Color([u8; 4]),
    /// Shows the opposite of what is below.
    Inverted,
}

const CLEAR: Pixel = Pixel::Color([0; 4]);
const BLACK: [u8; 4] = [0, 0, 0, 255];
const WHITE: [u8; 4] = [255; 4];

/// Nothing if the description does not add up. `pitch` is the length of a row in bytes.
pub fn image(
    kind: Kind,
    (width, height): (u32, u32),
    pitch: u32,
    hot: (i32, i32),
    data: &[u8],
) -> Option<PointerImage> {
    let (w, h, pitch) = (width as usize, height as usize, pitch as usize);
    let shown = if kind == Kind::Monochrome { h / 2 } else { h };
    let row = if kind == Kind::Monochrome {
        w.div_ceil(8)
    } else {
        w * 4
    };
    if w == 0 || shown == 0 || w > 512 || h > 1024 || pitch < row || data.len() < pitch * h {
        return None;
    }
    let bit = |x: usize, y: usize| data[y * pitch + x / 8] >> (7 - x % 8) & 1 == 1;
    let pixel = |x: usize, y: usize| match kind {
        Kind::Monochrome => match (bit(x, y), bit(x, y + shown)) {
            (false, false) => Pixel::Color(BLACK),
            (false, true) => Pixel::Color(WHITE),
            (true, false) => CLEAR,
            (true, true) => Pixel::Inverted,
        },
        Kind::Color | Kind::Masked => {
            let at = y * pitch + x * 4;
            let [b, g, r, a] = [data[at], data[at + 1], data[at + 2], data[at + 3]];
            if kind == Kind::Color {
                let part = |v: u8| ((v as u32 * a as u32 + 127) / 255) as u8;
                Pixel::Color([part(b), part(g), part(r), a])
            } else if a == 0 {
                Pixel::Color([b, g, r, 255])
            } else if [b, g, r] == [0; 3] {
                CLEAR
            } else {
                Pixel::Inverted
            }
        }
    };

    let mut image = vec![0; w * shown * 4];
    let mut inverted = vec![];
    for y in 0..shown {
        for x in 0..w {
            let color = match pixel(x, y) {
                Pixel::Color(color) => color,
                Pixel::Inverted => {
                    inverted.push((x, y));
                    BLACK
                }
            };
            image[(y * w + x) * 4..][..4].copy_from_slice(&color);
        }
    }
    // The pointer for text usually inverts. Drawn in black with a white edge instead, it is
    // visible on any background, too.
    for (x, y) in inverted {
        for ny in y.saturating_sub(1)..(y + 2).min(shown) {
            for nx in x.saturating_sub(1)..(x + 2).min(w) {
                let near = &mut image[(ny * w + nx) * 4..][..4];
                if near[3] == 0 {
                    near.copy_from_slice(&WHITE);
                }
            }
        }
    }
    Some(PointerImage {
        data: image,
        size: (width, shown as u32),
        hot,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixels(image: &PointerImage) -> Vec<[u8; 4]> {
        let chunks = image.data.chunks(4);
        chunks.map(|c| c.try_into().unwrap()).collect()
    }

    #[test]
    fn colors_are_multiplied_by_alpha() {
        let data = [200, 100, 50, 255, 200, 100, 50, 128, 200, 100, 50, 0];
        let image = image(Kind::Color, (3, 1), 12, (1, 0), &data).unwrap();
        let expected = [[200, 100, 50, 255], [100, 50, 25, 128], [0; 4]];
        assert_eq!(pixels(&image), expected);
        assert_eq!((image.size, image.hot), ((3, 1), (1, 0)));
    }

    #[test]
    fn inverting_pointers_get_an_outline() {
        // Five pixels: clear, clear, inverted, clear, clear.
        let data = [0b1111_1000, 0, 0b0010_0000, 0];
        let image = image(Kind::Monochrome, (5, 2), 2, (2, 0), &data).unwrap();
        assert_eq!(image.size, (5, 1), "both masks describe the same pixels");
        assert_eq!(pixels(&image), [[0; 4], WHITE, BLACK, WHITE, [0; 4]]);

        // Black and white pixels stay as they are.
        let data = [0b0000_0000, 0, 0b0100_0000, 0];
        let image = super::image(Kind::Monochrome, (2, 2), 2, (0, 0), &data).unwrap();
        assert_eq!(pixels(&image), [BLACK, WHITE]);
    }

    #[test]
    fn masked_colors_replace_or_invert() {
        let data = [1, 2, 3, 0, 0, 0, 0, 255, 0, 0, 0, 255, 9, 9, 9, 255];
        let image = image(Kind::Masked, (4, 1), 16, (0, 0), &data).unwrap();
        assert_eq!(pixels(&image), [[1, 2, 3, 255], [0; 4], WHITE, BLACK]);
    }

    #[test]
    fn nonsense_is_ignored() {
        assert!(image(Kind::Color, (32, 32), 128, (0, 0), &[0; 100]).is_none());
        assert!(image(Kind::Color, (32, 1), 4, (0, 0), &[0; 128]).is_none());
        assert!(image(Kind::Monochrome, (8, 1), 1, (0, 0), &[0; 8]).is_none());
        assert!(image(Kind::Color, (0, 0), 0, (0, 0), &[]).is_none());
    }
}
