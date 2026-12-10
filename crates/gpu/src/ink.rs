//! What every system's faces share: a cell's size, what a cell holds, the
//! drawn glyph handed to the atlas, the emoji test and the bundled Gohu,
//! drawn with ab_glyph pixel for pixel as the page draws it. The system's
//! own text (CoreText on macOS, `fonts.rs`; DirectWrite on Windows,
//! `dwrite.rs`) is drawn in those modules.

use ab_glyph::{Font, FontVec, PxScale, point};

/// Attribute bits a glyph is drawn with (the frame's A_BOLD and A_ITALIC).
pub(crate) const BOLD: u8 = 1;
pub(crate) const ITALIC: u8 = 2;

/// A narrow glyph's room left of its cell, as a share of the slot: enough
/// for an italic's descender (Gohu's sheared j leans about a quarter of its
/// descent; Menlo Italic's j and f reach about 2 device pixels), leaving
/// the rest of the pair for the italic top and bold strike on the right.
pub(crate) fn pad(slot_w: u32) -> u32 {
    (slot_w * 3).div_ceil(10)
}

/// The slant of a synthesised italic (WebKit's synthetic oblique is about
/// 14 degrees; tan 14° ≈ 0.25), as x per y.
pub(crate) const SLANT: f32 = 0.25;

/// One cell in device pixels: the atlas slot (a glyph is drawn into a pair
/// of slots, 2*slot.0 by slot.1), the page's cell size, font size and
/// baseline, the pixel ratio, and how far into the pair a narrow glyph's
/// cell starts (room for ink left of it: an italic j's or f's tail).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Cell {
    pub slot: (u32, u32),
    pub pad: u32,
    pub cw: f32,
    pub ch: f32,
    pub px: f32,
    pub base: f32,
    pub dpr: f32,
}

/// What a cell holds: one character, or a grapheme cluster's text.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Text<'a> {
    Char(char),
    Cluster(&'a str),
}

impl Text<'_> {
    /// The text itself, as a string.
    pub(crate) fn string(&self) -> String {
        match self {
            Text::Char(c) => c.to_string(),
            Text::Cluster(s) => s.to_string(),
        }
    }
}

/// A drawn glyph, 2*slot.0 by slot.1, rows top down: coverage (one byte a
/// pixel, tinted by the cell's colour) or colour (RGBA, straight alpha,
/// drawn as it is).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ink {
    Mono(Vec<u8>),
    Color(Vec<u8>),
}

/// The page's emoji test (ui/view/frame.js isEmoji, PICTO): a two-column
/// grapheme with an emoji code point or emoji joiner, unless VS15 asks for
/// text.
pub(crate) fn is_emoji(t: Text<'_>, wide: bool) -> bool {
    if !wide {
        return false;
    }
    match t {
        Text::Char(c) => pictographic(c),
        Text::Cluster(s) => {
            !s.contains('\u{fe0e}')
                && s.chars()
                    .any(|c| pictographic(c) || matches!(c, '\u{fe0f}' | '\u{200d}' | '\u{20e3}'))
        }
    }
}

/// Extended_Pictographic and Regional_Indicator, near enough for a
/// two-column cell (CJK, the other wide script, is outside every range).
fn pictographic(c: char) -> bool {
    matches!(c as u32,
        0xa9 | 0xae | 0x203c | 0x2049 | 0x2122 | 0x2139 | 0x2190..=0x21ff
        | 0x2300..=0x23ff | 0x24c2 | 0x25a0..=0x25ff | 0x2600..=0x27bf
        | 0x2934 | 0x2935 | 0x2b00..=0x2bff | 0x3030 | 0x303d | 0x3297 | 0x3299
        | 0x1f000..=0x1faff | 0x1fc00..=0x1fffd)
}

/// The bundled face, loaded.
pub(crate) fn load_gohu(bytes: &[u8]) -> Result<FontVec, String> {
    FontVec::try_from_vec(bytes.to_vec()).map_err(|e| format!("font: {e}"))
}

/// Whether Gohu draws c (not its notdef).
pub(crate) fn gohu_has(gohu: &FontVec, c: char) -> bool {
    gohu.glyph_id(c).0 != 0
}

/// Gohu's own glyph, as the page draws it: baseline at the page's, a wide
/// glyph centred in its two cells. Bold is a second strike a CSS pixel to
/// the right (the page's double strike for Gohu), italic a shear about the
/// baseline (Gohu has neither face).
pub(crate) fn gohu_glyph(font: &FontVec, c: char, attrs: u8, wide: bool, cell: &Cell) -> Vec<u8> {
    let (sw, sh) = cell.slot;
    let w = 2 * sw;
    let draw_w = if wide { w } else { sw };
    let mut out = vec![0u8; (w * sh) as usize];
    // px is the em size; ab_glyph scales by ascent - descent.
    let em = font.units_per_em().unwrap_or(1000.0);
    let scale = PxScale::from(cell.px * font.height_unscaled() / em);
    let glyph = font
        .glyph_id(c)
        .with_scale_and_position(scale, point(0.0, 0.0));
    let Some(g) = font.outline_glyph(glyph) else {
        return out;
    };
    let base = cell.base.round() as i32;
    let b = g.px_bounds();
    let top = base + b.min.y.floor() as i32;
    let left = if wide {
        ((draw_w as f32 - b.width()) / 2.0).max(0.0) as i32
    } else {
        // At its own bearing, as fillText puts it: a negative one reaches
        // into the pad.
        cell.pad as i32 + (b.min.x.floor() as i32).max(-(cell.pad as i32))
    };
    let strike = if attrs & BOLD != 0 {
        cell.dpr.round().max(1.0) as i32
    } else {
        0
    };
    let italic = attrs & ITALIC != 0;
    g.draw(|x, y, v| {
        let cy = y as i32 + top;
        // Whole pixels per row, so the pixel face stays crisp.
        let lean = if italic {
            ((base - cy) as f32 * SLANT).round() as i32
        } else {
            0
        };
        let v = (v.clamp(0.0, 1.0) * 255.0) as u8;
        for dx in [0, strike] {
            let cx = x as i32 + left + lean + dx;
            if cx < 0 || cy < 0 || cx >= w as i32 || cy >= sh as i32 {
                continue;
            }
            let p = &mut out[(cy as u32 * w + cx as u32) as usize];
            *p = (*p).max(v);
        }
    });
    out
}

/// Premultiplied RGBA of white text as coverage (every channel equals
/// alpha) or, when any pixel has colour, straight-alpha RGBA.
pub(crate) fn classify(mut px: Vec<u8>) -> Ink {
    let color = px.chunks_exact(4).any(|p| {
        let a = p[3] as i32;
        (0..3).any(|i| (p[i] as i32 - a).abs() > 4)
    });
    if !color {
        return Ink::Mono(px.chunks_exact(4).map(|p| p[3]).collect());
    }
    for p in px.chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a == 0 {
            p[..3].fill(0);
        } else if a < 255 {
            for v in &mut p[..3] {
                *v = ((*v as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    Ink::Color(px)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn gohu() -> Vec<u8> {
        std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../ui/view/fonts/GohuFontuni14NerdFontMono-Regular.ttf"
        ))
        .expect("bundled font")
    }

    /// A 2x cell, as the font tests use.
    pub(crate) fn cell() -> Cell {
        Cell {
            slot: (16, 34),
            pad: pad(16),
            cw: 16.0,
            ch: 34.0,
            px: 28.0,
            base: 26.0,
            dpr: 2.0,
        }
    }

    pub(crate) fn mono(i: Ink) -> Vec<u8> {
        match i {
            Ink::Mono(v) => v,
            Ink::Color(_) => panic!("colour ink"),
        }
    }

    #[test]
    fn vs15_asks_for_text() {
        assert!(!is_emoji(Text::Cluster("❤\u{fe0e}"), true));
        assert!(is_emoji(Text::Cluster("❤\u{fe0f}"), true));
        // Narrow cells are never emoji.
        assert!(!is_emoji(Text::Char('😀'), false));
    }

    #[test]
    fn white_coverage_is_mono_and_colour_is_straight_alpha() {
        let grey = vec![128, 128, 128, 128, 0, 0, 0, 0];
        assert_eq!(classify(grey), Ink::Mono(vec![128, 0]));
        // Premultiplied red at half alpha comes out full red.
        let red = vec![128, 0, 0, 128];
        assert_eq!(classify(red), Ink::Color(vec![255, 0, 0, 128]));
    }

    #[test]
    fn gohu_bold_and_italic_differ() {
        let f = load_gohu(&gohu()).unwrap();
        let up = gohu_glyph(&f, 'H', 0, false, &cell());
        assert!(up.iter().any(|&v| v > 200));
        assert_ne!(up, gohu_glyph(&f, 'H', ITALIC, false, &cell()));
        assert_ne!(up, gohu_glyph(&f, 'H', BOLD, false, &cell()));
    }
}
