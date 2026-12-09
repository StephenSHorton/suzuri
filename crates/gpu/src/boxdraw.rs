//! Box drawing (U+2500-257F), block elements (U+2580-259F) and the
//! powerline wedges, drawn edge to edge in the cell instead of from the
//! font: font ink has padding, so stacked │, joined ─ and rows of ▀ would
//! show seams. A port of the page painter's ui/view/boxdraw.js (which
//! follows Go suzuri's internal/ui/boxdraw_software.go), with the same
//! integer maths and the same coverage: what it leaves to the font, this
//! does too.
//!
//! Positions come from the cell's own box in device pixels (snapped to
//! whole pixels by the caller, so neighbours share an edge). Stroke weights
//! (line thickness, the ═ gap, corner radius, shade step) are the page's,
//! worked out on the CSS cell and scaled by the device pixel ratio, so a
//! line is as heavy as on the page and the same in every cell of a row. At
//! a ratio of 1 the result is the page's exactly (the golden test).

/// A cell's box in device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cell {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// A filled rectangle; with `step` > 0 only its checkerboard of step-sized
/// squares (from its top left) is filled, as the page's shade() does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Piece {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub step: u16,
}

impl Piece {
    /// Whether the piece inks pixel (px, py) (the shader's rule).
    #[cfg(test)]
    pub fn covers(&self, px: i32, py: i32) -> bool {
        if px < self.x || py < self.y || px >= self.x + self.w || py >= self.y + self.h {
            return false;
        }
        if self.step == 0 {
            return true;
        }
        let s = self.step as i32;
        ((px - self.x) / s + (py - self.y) / s) % 2 == 0
    }
}

/// Stroke weights for one style: worked out once, so every cell of a row
/// draws its lines alike even when snapped widths differ by a pixel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Weights {
    /// Light and heavy line thickness.
    light: i32,
    heavy: i32,
    /// The offset of ═'s and ║'s two lines from the centre.
    double: i32,
    /// The rounded corners' radius (and the CSS radius, for the arc's
    /// steps at a ratio of 1).
    radius: i32,
    /// The shade steps of ░, ▒ and ▓.
    shade: [i32; 3],
}

/// JS's Math.trunc(a / b) for the page's integers.
fn div(a: i32, b: i32) -> i32 {
    a / b
}

fn line_thick(cw: i32, ch: i32, heavy: bool) -> i32 {
    let mut t = if cw < ch { div(cw, 10) } else { div(ch, 10) };
    if heavy {
        t = if cw < ch { div(cw, 6) } else { div(ch, 6) };
    }
    if t < 1 {
        t = 1;
    }
    if heavy && t < 2 {
        t = 2;
    }
    t
}

impl Weights {
    /// For a CSS cell of cw by ch at device pixel ratio dpr.
    pub fn new(cw: f32, ch: f32, dpr: f32) -> Weights {
        let (cw, ch) = (cw.trunc().max(1.0) as i32, ch.trunc().max(1.0) as i32);
        let k = if dpr > 0.0 { dpr } else { 1.0 };
        let sc = |v: i32| ((v as f32 * k).round() as i32).max(1);
        let light = line_thick(cw, ch, false);
        // roundCorner's radius, on the CSS cell.
        let mut r = div(cw.min(ch), 2) - light;
        if r < 2 {
            r = 2;
        }
        let m = div(cw, 2);
        if r > m - 1 && m > 2 {
            r = m - 1;
        }
        let m = div(ch, 2);
        if r > m - 1 && m > 2 {
            r = m - 1;
        }
        Weights {
            light: sc(light),
            heavy: sc(line_thick(cw, ch, true)),
            double: sc(light + 1),
            radius: sc(r),
            shade: [sc(3), sc(2), sc(1)],
        }
    }
}

struct Ink<'a> {
    out: &'a mut Vec<Piece>,
}

impl Ink<'_> {
    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32) {
        if w > 0 && h > 0 {
            self.out.push(Piece {
                x,
                y,
                w,
                h,
                step: 0,
            });
        }
    }

    fn h_stroke(&mut self, mut x0: i32, mut x1: i32, y: i32, t: i32) {
        let t = t.max(1);
        if x1 < x0 {
            std::mem::swap(&mut x0, &mut x1);
        }
        let top = y - div(t, 2);
        if x1 > x0 {
            self.rect(x0, top, x1 - x0, t);
        }
    }

    fn v_stroke(&mut self, x: i32, mut y0: i32, mut y1: i32, t: i32) {
        let t = t.max(1);
        if y1 < y0 {
            std::mem::swap(&mut y0, &mut y1);
        }
        let left = x - div(t, 2);
        if y1 > y0 {
            self.rect(left, y0, t, y1 - y0);
        }
    }
}

const N: u8 = 1;
const S: u8 = 2;
const E: u8 = 4;
const W: u8 = 8;

/// Light and heavy junctions: arms and heavy. Double corners are heavy
/// single arms, as in Go ("approximate double corners with heavy single
/// arms").
fn join(c: char) -> Option<(u8, bool)> {
    Some(match c {
        '┌' => (S | E, false),
        '┐' => (S | W, false),
        '└' => (N | E, false),
        '┘' => (N | W, false),
        '├' => (N | S | E, false),
        '┤' => (N | S | W, false),
        '┬' => (S | E | W, false),
        '┴' => (N | E | W, false),
        '┼' => (N | S | E | W, false),
        '┏' => (S | E, true),
        '┓' => (S | W, true),
        '┗' => (N | E, true),
        '┛' => (N | W, true),
        '┣' => (N | S | E, true),
        '┫' => (N | S | W, true),
        '┳' => (S | E | W, true),
        '┻' => (N | E | W, true),
        '╋' => (N | S | E | W, true),
        '╔' => (S | E, true),
        '╗' => (S | W, true),
        '╚' => (N | E, true),
        '╝' => (N | W, true),
        _ => return None,
    })
}

/// The cell's centre, as the page has it.
fn centre(c: Cell) -> (i32, i32) {
    (c.x + div(c.w, 2), c.y + div(c.h, 2))
}

fn arms(ink: &mut Ink, c: Cell, a: u8, t: i32) {
    let (cx, cy) = centre(c);
    if a & N != 0 {
        ink.v_stroke(cx, c.y, cy + div(t, 2), t);
    }
    if a & S != 0 {
        ink.v_stroke(cx, cy - div(t, 2), c.y + c.h, t);
    }
    if a & E != 0 {
        ink.h_stroke(cx - div(t, 2), c.x + c.w, cy, t);
    }
    if a & W != 0 {
        ink.h_stroke(c.x, cx + div(t, 2), cy, t);
    }
}

/// JS's Math.round: halves go up.
fn js_round(v: f64) -> i32 {
    (v + 0.5).floor() as i32
}

#[allow(clippy::too_many_arguments)]
fn ellipse(ink: &mut Ink, cx: i32, cy: i32, rx: i32, ry: i32, t: i32, start: f64, end: f64) {
    if rx < 1 || ry < 1 {
        return;
    }
    let t = t.max(1);
    let arc = (end - start).abs() * ((rx + ry) as f64 / 2.0);
    let steps = ((arc + 0.5).trunc() as i32).clamp(16, 96);
    let half = div(t, 2);
    for i in 0..=steps {
        let th = start + ((end - start) * i as f64) / steps as f64;
        let x = cx + js_round(rx as f64 * th.cos());
        let y = cy + js_round(ry as f64 * th.sin());
        ink.rect(x - half, y - half, t, t);
    }
}

fn round_corner(ink: &mut Ink, c: Cell, which: char, wt: &Weights) {
    use std::f64::consts::PI;
    let (t, r) = (wt.light, wt.radius);
    let (cx, cy) = centre(c);
    match which {
        '╭' => {
            ellipse(ink, cx + r, cy + r, r, r, t, PI, 3.0 * PI / 2.0);
            ink.h_stroke(cx + r, c.x + c.w, cy, t);
            ink.v_stroke(cx, cy + r, c.y + c.h, t);
        }
        '╮' => {
            ellipse(ink, cx - r, cy + r, r, r, t, 3.0 * PI / 2.0, 2.0 * PI);
            ink.h_stroke(c.x, cx - r, cy, t);
            ink.v_stroke(cx, cy + r, c.y + c.h, t);
        }
        '╯' => {
            ellipse(ink, cx - r, cy - r, r, r, t, 0.0, PI / 2.0);
            ink.h_stroke(c.x, cx - r, cy, t);
            ink.v_stroke(cx, c.y, cy - r, t);
        }
        _ => {
            ellipse(ink, cx + r, cy - r, r, r, t, PI / 2.0, PI);
            ink.h_stroke(cx + r, c.x + c.w, cy, t);
            ink.v_stroke(cx, c.y, cy - r, t);
        }
    }
}

fn box_drawing(ink: &mut Ink, ch: char, c: Cell, wt: &Weights) -> bool {
    let (cx, cy) = centre(c);
    let (light, heavy) = (wt.light, wt.heavy);
    match ch {
        '─' => ink.h_stroke(c.x, c.x + c.w, cy, light),
        '│' => ink.v_stroke(cx, c.y, c.y + c.h, light),
        '━' => ink.h_stroke(c.x, c.x + c.w, cy, heavy),
        '┃' => ink.v_stroke(cx, c.y, c.y + c.h, heavy),
        '═' => {
            ink.h_stroke(c.x, c.x + c.w, cy - wt.double, light);
            ink.h_stroke(c.x, c.x + c.w, cy + wt.double, light);
        }
        '║' => {
            ink.v_stroke(cx - wt.double, c.y, c.y + c.h, light);
            ink.v_stroke(cx + wt.double, c.y, c.y + c.h, light);
        }
        '╭' | '╮' | '╯' | '╰' => round_corner(ink, c, ch, wt),
        _ => {
            let Some((a, h)) = join(ch) else {
                return false;
            };
            arms(ink, c, a, if h { heavy } else { light });
        }
    }
    true
}

fn block(ink: &mut Ink, ch: char, c: Cell, wt: &Weights) {
    let Cell { x, y, w, h } = c;
    match ch {
        '▀' => ink.rect(x, y, w, div(h, 2)),
        '▄' => ink.rect(x, y + div(h, 2), w, h - div(h, 2)),
        '▌' => ink.rect(x, y, div(w, 2), h),
        '▐' => ink.rect(x + div(w, 2), y, w - div(w, 2), h),
        '▔' => ink.rect(x, y, w, div(h, 8).max(1)),
        '▁' => {
            let hh = div(h, 8).max(1);
            ink.rect(x, y + h - hh, w, hh);
        }
        '▏' => ink.rect(x, y, div(w, 8).max(1), h),
        '▎' => ink.rect(x, y, div(w, 4).max(1), h),
        '▍' => ink.rect(x, y, div(w * 3, 8).max(1), h),
        '░' | '▒' | '▓' => {
            let level = match ch {
                '░' => 0,
                '▒' => 1,
                _ => 2,
            };
            if w > 0 && h > 0 {
                ink.out.push(Piece {
                    x,
                    y,
                    w,
                    h,
                    step: wt.shade[level] as u16,
                });
            }
        }
        // Lower eighths ▂▃▅▆▇ and left eighths ▉▊▋, as the page draws them.
        '▂' | '▃' | '▅' | '▆' | '▇' => {
            let n = match ch {
                '▂' => 2,
                '▃' => 3,
                '▅' => 5,
                '▆' => 6,
                _ => 7,
            };
            let hh = div(h * n, 8).max(1);
            ink.rect(x, y + h - hh, w, hh);
        }
        '▉' | '▊' | '▋' => {
            let n = match ch {
                '▉' => 7,
                '▊' => 6,
                _ => 5,
            };
            ink.rect(x, y, div(w * n, 8).max(1), h);
        }
        '▕' => {
            let ww = div(w, 8).max(1);
            ink.rect(x + w - ww, y, ww, h);
        }
        // Quadrants: upper-left 1, upper-right 2, lower-left 4, lower-right 8.
        '▖' | '▗' | '▘' | '▙' | '▚' | '▛' | '▜' | '▝' | '▞' | '▟' => {
            let q = match ch {
                '▖' => 4,
                '▗' => 8,
                '▘' => 1,
                '▙' => 13,
                '▚' => 9,
                '▛' => 7,
                '▜' => 11,
                '▝' => 2,
                '▞' => 6,
                _ => 14,
            };
            let (hw, hh) = (div(w, 2), div(h, 2));
            if q & 1 != 0 {
                ink.rect(x, y, hw, hh);
            }
            if q & 2 != 0 {
                ink.rect(x + hw, y, w - hw, hh);
            }
            if q & 4 != 0 {
                ink.rect(x, y + hh, hw, h - hh);
            }
            if q & 8 != 0 {
                ink.rect(x + hw, y + hh, w - hw, h - hh);
            }
        }
        // █ and anything left: the whole cell.
        _ => ink.rect(x, y, w, h),
    }
}

/// The page's wedge, a row at a time; rows of equal span are one rect.
fn triangle(ink: &mut Ink, c: Cell, right: bool) {
    let Cell { x, y, w, h } = c;
    if w < 1 || h < 1 {
        return;
    }
    let half = div(h, 2).max(1);
    let span = |row: i32| {
        if row <= half {
            div(w * row, half)
        } else {
            div(w * (h - 1 - row), half)
        }
        .max(1)
    };
    let mut row = 0;
    while row < h {
        let s = span(row);
        let mut end = row + 1;
        while end < h && span(end) == s {
            end += 1;
        }
        ink.rect(if right { x } else { x + w - s }, y + row, s, end - row);
        row = end;
    }
}

/// Draw cp into cell c as pieces (appended to out); false when cp is left
/// to the font (out untouched).
pub(crate) fn draw(cp: u32, c: Cell, wt: &Weights, out: &mut Vec<Piece>) -> bool {
    let Some(ch) = char::from_u32(cp) else {
        return false;
    };
    let mut ink = Ink { out };
    match cp {
        0x2580..=0x259f => {
            block(&mut ink, ch, c, wt);
            true
        }
        0x2500..=0x257f => box_drawing(&mut ink, ch, c, wt),
        0xe0b0 | 0x25b6 | 0x25b8 | 0x25ba => {
            triangle(&mut ink, c, true);
            true
        }
        0xe0b2 | 0x25c0 | 0x25c2 | 0x25c4 => {
            triangle(&mut ink, c, false);
            true
        }
        _ => false,
    }
}

/// Whether cp may be one of ours (a cheap test before [`draw`]).
pub(crate) fn maybe(cp: u32) -> bool {
    (0x2500..=0x259f).contains(&cp)
        || (0x25b6..=0x25c4).contains(&cp)
        || cp == 0xe0b0
        || cp == 0xe0b2
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: i32 = 8;

    /// The 0/1 bitmap of pieces over the cell plus an M-pixel margin, as
    /// testdata/boxdraw_golden.mjs rasterizes the page's rects.
    fn bitmap(pieces: &[Piece], w: i32, h: i32) -> Vec<u8> {
        let (bw, bh) = (w + 2 * M, h + 2 * M);
        let mut bm = vec![0u8; (bw * bh) as usize];
        for py in 0..bh {
            for px in 0..bw {
                if pieces.iter().any(|p| p.covers(px, py)) {
                    bm[(py * bw + px) as usize] = 1;
                }
            }
        }
        bm
    }

    fn fnv(bm: &[u8]) -> u64 {
        bm.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
            (h ^ b as u64).wrapping_mul(0x0100_0000_01b3)
        })
    }

    fn art(bm: &[u8], w: i32) -> String {
        bm.chunks((w + 2 * M) as usize)
            .map(|r| {
                r.iter()
                    .map(|&b| if b == 1 { '#' } else { '.' })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn matches_the_page_painter_at_one_device_pixel_per_css_pixel() {
        let golden = include_str!("../testdata/boxdraw_golden.txt");
        let mut checked = 0;
        for line in golden.lines() {
            let f: Vec<&str> = line.split(' ').collect();
            let (w, h): (i32, i32) = (f[0].parse().unwrap(), f[1].parse().unwrap());
            let cp = u32::from_str_radix(f[2], 16).unwrap();
            let wt = Weights::new(w as f32, h as f32, 1.0);
            let mut out = Vec::new();
            let drew = draw(cp, Cell { x: M, y: M, w, h }, &wt, &mut out);
            let ch = char::from_u32(cp).unwrap();
            if f[3] == "-" {
                assert!(
                    !drew && out.is_empty(),
                    "{ch} U+{cp:04X} at {w}x{h} is the font's"
                );
                continue;
            }
            assert!(drew, "{ch} U+{cp:04X} at {w}x{h} should be drawn");
            assert!(maybe(cp), "U+{cp:04X}");
            let bm = bitmap(&out, w, h);
            let n = bm.iter().filter(|&&b| b == 1).count();
            let want = (
                f[3].parse::<usize>().unwrap(),
                u64::from_str_radix(f[4], 16).unwrap(),
            );
            assert_eq!(
                (n, fnv(&bm)),
                want,
                "{ch} U+{cp:04X} at {w}x{h} differs from boxdraw.js; ours:\n{}",
                art(&bm, w)
            );
            checked += 1;
        }
        assert_eq!(checked, 360);
    }

    #[test]
    fn quadrants_leave_their_missing_corner_empty() {
        // Claude Code's mascot draws its eyes as the gap in ▛ and ▜.
        let wt = Weights::new(8.0, 16.0, 1.0);
        let c = Cell {
            x: M,
            y: M,
            w: 8,
            h: 16,
        };
        let mut out = Vec::new();
        draw('▛' as u32, c, &wt, &mut out);
        let bm = bitmap(&out, 8, 16);
        let at = |x: i32, y: i32| bm[((y + M) * (8 + 2 * M) + x + M) as usize];
        assert_eq!((at(1, 1), at(6, 1), at(1, 14), at(6, 14)), (1, 1, 1, 0));
        out.clear();
        draw('▜' as u32, c, &wt, &mut out);
        let bm = bitmap(&out, 8, 16);
        let at = |x: i32, y: i32| bm[((y + M) * (8 + 2 * M) + x + M) as usize];
        assert_eq!((at(1, 1), at(6, 1), at(1, 14), at(6, 14)), (1, 1, 0, 1));
    }

    #[test]
    fn blocks_fill_their_cell_edge_to_edge() {
        let wt = Weights::new(7.3, 15.3, 2.0);
        let c = Cell {
            x: 15,
            y: 31,
            w: 14,
            h: 31,
        };
        let mut out = Vec::new();
        assert!(draw('█' as u32, c, &wt, &mut out));
        assert_eq!(
            out,
            [Piece {
                x: 15,
                y: 31,
                w: 14,
                h: 31,
                step: 0
            }]
        );
        out.clear();
        draw('▀' as u32, c, &wt, &mut out);
        assert_eq!(
            out,
            [Piece {
                x: 15,
                y: 31,
                w: 14,
                h: 15,
                step: 0
            }]
        );
        out.clear();
        draw('▄' as u32, c, &wt, &mut out);
        assert_eq!(
            out,
            [Piece {
                x: 15,
                y: 46,
                w: 14,
                h: 16,
                step: 0
            }]
        );
        out.clear();
        // ─ spans the whole width.
        draw('─' as u32, c, &wt, &mut out);
        assert_eq!((out[0].x, out[0].w), (15, 14));
        out.clear();
        // ▓ is one shaded piece, not a rect per square.
        draw('▓' as u32, c, &wt, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].step, 2);
    }

    #[test]
    fn weights_follow_the_css_cell_scaled() {
        // An 8x17 CSS cell at 2x: light 1 CSS px = 2, heavy 2 = 4.
        let wt = Weights::new(8.0, 17.0, 2.0);
        assert_eq!((wt.light, wt.heavy, wt.double), (2, 4, 4));
        assert_eq!(wt.shade, [6, 4, 2]);
        // At 1x they are the page's own.
        let wt = Weights::new(8.0, 17.0, 1.0);
        assert_eq!((wt.light, wt.heavy, wt.double), (1, 2, 2));
        // Same weights whatever the snapped width of a cell: ─ in a 14 and
        // a 15 pixel cell of one row is the same thickness.
        let wt = Weights::new(7.3, 15.3, 2.0);
        let (mut a, mut b) = (Vec::new(), Vec::new());
        draw(
            '─' as u32,
            Cell {
                x: 0,
                y: 0,
                w: 14,
                h: 30,
            },
            &wt,
            &mut a,
        );
        draw(
            '─' as u32,
            Cell {
                x: 14,
                y: 0,
                w: 15,
                h: 30,
            },
            &wt,
            &mut b,
        );
        assert_eq!((a[0].y, a[0].h), (b[0].y, b[0].h));
        assert_eq!(a[0].x + a[0].w, b[0].x);
    }

    #[test]
    fn the_font_keeps_what_the_page_leaves_it() {
        let wt = Weights::new(8.0, 16.0, 2.0);
        let c = Cell {
            x: 0,
            y: 0,
            w: 16,
            h: 32,
        };
        let mut out = Vec::new();
        for cp in ['╱', '┄', '╠', '╬', 'a', '▶'] {
            let drew = draw(cp as u32, c, &wt, &mut out);
            assert_eq!(drew, cp == '▶', "{cp}");
        }
    }
}
