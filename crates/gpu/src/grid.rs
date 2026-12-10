//! A pane's screen as cells, kept up to date from rsz-term frames
//! (crates/term/src/frame.rs has the layout; ui/view/frame.js is the canvas
//! painter that reads the same bytes). A frame carries only dirty rows, and
//! each row only its dirty column range, so the grid is the state between
//! frames: apply() clears each row's range and writes its runs, as the
//! canvas does.

use std::collections::HashMap;

/// The wire format's version this decoder knows (frame.rs FORMAT_VERSION).
pub const FORMAT_VERSION: u8 = 1;
pub const HEADER_LEN: usize = 32;
/// bg meaning "the theme background": not painted.
pub const DEFAULT_BG: u32 = 0x0100_0000;

pub const A_BOLD: u16 = 1;
pub const A_ITALIC: u16 = 2;
pub const A_UNDERLINE: u16 = 4;
pub const A_STRIKE: u16 = 8;
pub const A_DIM: u16 = 16;
pub const A_HIDDEN: u16 = 32;
pub const A_SELECTED: u16 = 64;

/// What the page needs after a frame is painted: the cursor, modes, the
/// scroll state and the seq to ack. The field names are the page's
/// (decodeHeader in ui/view/frame.js).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Header {
    pub full: bool,
    pub cols: u16,
    pub rows: u16,
    pub cx: u16,
    pub cy: u16,
    pub shape: u8,
    pub modes: u32,
    pub offset: u32,
    pub history: u32,
    pub seq: u32,
    pub nrows: u16,
    pub nclusters: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    /// The codepoint; 0 is the right half of a wide glyph.
    pub cp: u32,
    pub fg: u32,
    pub bg: u32,
    pub attrs: u16,
}

pub const BLANK: Cell = Cell {
    cp: b' ' as u32,
    fg: 0,
    bg: DEFAULT_BG,
    attrs: 0,
};

#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    /// Fewer bytes than the 32-byte header, or a run past the end.
    Short(usize),
    /// Not a frame (byte 0 is not 'F').
    Magic(u8),
    /// A format this decoder does not know.
    Version(u8),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::Short(n) => write!(f, "terminal frame cut short at {n} bytes"),
            FrameError::Magic(b) => write!(f, "not a terminal frame (first byte {b:#04x})"),
            FrameError::Version(v) => write!(
                f,
                "terminal format v{v}, this painter knows v{FORMAT_VERSION}"
            ),
        }
    }
}

pub fn decode_header(b: &[u8]) -> Result<Header, FrameError> {
    if b.len() < HEADER_LEN {
        return Err(FrameError::Short(b.len()));
    }
    if b[0] != b'F' {
        return Err(FrameError::Magic(b[0]));
    }
    if b[11] != FORMAT_VERSION {
        return Err(FrameError::Version(b[11]));
    }
    let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    Ok(Header {
        full: b[1] & 1 != 0,
        cols: u16_at(2),
        rows: u16_at(4),
        cx: u16_at(6),
        cy: u16_at(8),
        shape: b[10],
        modes: u32_at(12),
        offset: u32_at(16),
        history: u32_at(20),
        seq: u32_at(24),
        nrows: u16_at(28),
        nclusters: u16_at(30),
    })
}

#[derive(Debug, Clone, Default)]
pub struct Grid {
    pub cols: u16,
    pub rows: u16,
    cells: Vec<Cell>,
    /// Multi-codepoint graphemes (👍🏽, e + U+0301) by (row, col): their
    /// width in columns and text. The cell keeps the base codepoint.
    clusters: HashMap<(u16, u16), (u8, String)>,
    /// The cursor as the last frame placed it: column, row and shape (the
    /// header's cx, cy and shape; 0 hides it).
    pub cursor: (u16, u16, u8),
}

impl Grid {
    pub fn cell(&self, x: u16, y: u16) -> Cell {
        if x >= self.cols || y >= self.rows {
            return BLANK;
        }
        self.cells[y as usize * self.cols as usize + x as usize]
    }

    pub fn row(&self, y: u16) -> &[Cell] {
        let w = self.cols as usize;
        let s = y as usize * w;
        self.cells.get(s..s + w).unwrap_or(&[])
    }

    pub fn cluster(&self, x: u16, y: u16) -> Option<(u8, &str)> {
        self.clusters.get(&(y, x)).map(|(w, s)| (*w, s.as_str()))
    }

    /// Become a copy of `other`, reusing this grid's allocations (the
    /// painter snapshots changed grids every frame).
    pub fn copy_from(&mut self, other: &Grid) {
        self.cols = other.cols;
        self.rows = other.rows;
        self.cells.clone_from(&other.cells);
        self.clusters.clone_from(&other.clusters);
        self.cursor = other.cursor;
    }

    /// The text of row y, for tests and logs ("" for blanks past the end).
    pub fn text(&self, y: u16) -> String {
        let s: String = self
            .row(y)
            .iter()
            .filter(|c| c.cp != 0)
            .map(|c| char::from_u32(c.cp).unwrap_or('\u{fffd}'))
            .collect();
        s.trim_end().to_string()
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        if cols == self.cols && rows == self.rows {
            return;
        }
        // The canvas starts over on a new size, and the core sends a full
        // frame with it; keep what fits so a short frame can't leave holes.
        let mut cells = vec![BLANK; cols as usize * rows as usize];
        for y in 0..rows.min(self.rows) {
            for x in 0..cols.min(self.cols) {
                cells[y as usize * cols as usize + x as usize] = self.cell(x, y);
            }
        }
        self.cells = cells;
        self.clusters.retain(|(y, x), _| *y < rows && *x < cols);
        self.cols = cols;
        self.rows = rows;
    }

    /// Apply one frame. On an error the grid may hold part of the frame;
    /// the caller asks for a full redraw.
    pub fn apply(&mut self, b: &[u8]) -> Result<Header, FrameError> {
        let h = decode_header(b)?;
        self.resize(h.cols, h.rows);
        self.cursor = (h.cx, h.cy, h.shape);
        let u16_at = |i: usize| -> Result<u16, FrameError> {
            b.get(i..i + 2)
                .map(|s| u16::from_le_bytes([s[0], s[1]]))
                .ok_or(FrameError::Short(b.len()))
        };
        let u32_at = |i: usize| -> Result<u32, FrameError> {
            b.get(i..i + 4)
                .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
                .ok_or(FrameError::Short(b.len()))
        };
        let cols = self.cols as usize;
        let mut p = HEADER_LEN;
        for _ in 0..h.nrows {
            let y = u16_at(p)?;
            let nruns = u16_at(p + 2)?;
            let x0 = u16_at(p + 4)?.min(self.cols);
            let x1 = u16_at(p + 6)?.min(self.cols);
            p += 8;
            let in_grid = y < self.rows;
            if in_grid {
                let base = y as usize * cols;
                for c in &mut self.cells[base + x0 as usize..base + x1.max(x0) as usize] {
                    *c = BLANK;
                }
                self.clusters
                    .retain(|(cy, cx), _| *cy != y || *cx < x0 || *cx >= x1);
            }
            for _ in 0..nruns {
                let col = u16_at(p)? as usize;
                let n = u16_at(p + 2)? as usize;
                let fg = u32_at(p + 4)?;
                let bg = u32_at(p + 8)?;
                let attrs = u16_at(p + 12)?;
                p += 16;
                if p + 4 * n > b.len() {
                    return Err(FrameError::Short(b.len()));
                }
                if in_grid {
                    let base = y as usize * cols;
                    for i in 0..n {
                        let x = col + i;
                        if x >= cols {
                            break;
                        }
                        let cp = u32_at(p + 4 * i)?;
                        self.cells[base + x] = Cell { cp, fg, bg, attrs };
                    }
                }
                p += 4 * n;
            }
        }
        for _ in 0..h.nclusters {
            let (Ok(y), Ok(col)) = (u16_at(p), u16_at(p + 2)) else {
                break;
            };
            let (Some(&w), Some(&n)) = (b.get(p + 4), b.get(p + 5)) else {
                break;
            };
            let end = p + 6 + 4 * n as usize;
            if end > b.len() {
                break;
            }
            let s: String = (0..n as usize)
                .filter_map(|i| {
                    char::from_u32(u32::from_le_bytes(
                        b[p + 6 + 4 * i..p + 10 + 4 * i].try_into().unwrap(),
                    ))
                })
                .collect();
            if y < self.rows && col < self.cols {
                self.clusters.insert((y, col), (w, s));
            }
            p = end;
        }
        Ok(h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsz_term::frame as f;

    fn cell(c: char, fg: u32, bg: u32, attrs: u16) -> f::CellOut {
        f::CellOut {
            cp: c as u32,
            fg,
            bg,
            attrs,
        }
    }

    fn frame(
        cols: u16,
        rows: u16,
        seq: u32,
        rows_in: &[(u16, u16, Vec<f::CellOut>)],
        clusters: &[(u16, u16, u8, Vec<u32>)],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        f::encode_header(
            &mut out,
            &f::FrameHeader {
                full: false,
                cols,
                rows,
                cursor_x: 3,
                cursor_y: 1,
                cursor_shape: 1,
                modes: f::M_ALT_SCREEN,
                display_offset: 0,
                history: 7,
                seq,
                nrows: rows_in.len() as u16,
            },
        );
        for (y, x0, cells) in rows_in {
            f::encode_row(&mut out, *y, *x0, cells);
        }
        let mut table = Vec::new();
        for (y, col, w, cps) in clusters {
            f::encode_cluster(&mut table, *y, *col, *w, cps);
        }
        f::finish_clusters(&mut out, 0, clusters.len() as u16, &table);
        out
    }

    fn line(s: &str, fg: u32) -> Vec<f::CellOut> {
        s.chars().map(|c| cell(c, fg, f::DEFAULT_BG, 0)).collect()
    }

    #[test]
    fn header_matches_the_encoder() {
        let b = frame(80, 24, 9, &[], &[]);
        let h = decode_header(&b).unwrap();
        assert_eq!(
            (h.cols, h.rows, h.cx, h.cy, h.shape, h.seq, h.history),
            (80, 24, 3, 1, 1, 9, 7)
        );
        assert_eq!(h.modes, f::M_ALT_SCREEN);
        assert_eq!(f::FORMAT_VERSION, FORMAT_VERSION);
        assert_eq!(f::DEFAULT_BG, DEFAULT_BG);
        assert_eq!(
            (f::A_SELECTED, f::A_UNDERLINE, f::A_HIDDEN),
            (A_SELECTED, A_UNDERLINE, A_HIDDEN)
        );
    }

    #[test]
    fn rows_land_and_dirty_ranges_clear() {
        let mut g = Grid::default();
        g.apply(&frame(
            10,
            3,
            1,
            &[
                (0, 0, line("hello", 0xff0000)),
                (1, 0, line("world", 0x00ff00)),
            ],
            &[],
        ))
        .unwrap();
        assert_eq!(g.text(0), "hello");
        assert_eq!(g.text(1), "world");
        assert_eq!(g.cell(0, 0).fg, 0xff0000);
        // Row 0 again, only columns 2..4: the rest of the row stays.
        g.apply(&frame(10, 3, 2, &[(0, 2, line("LL", 1))], &[]))
            .unwrap();
        assert_eq!(g.text(0), "heLLo");
        assert_eq!(g.text(1), "world");
    }

    #[test]
    fn a_blank_tail_the_encoder_drops_is_cleared() {
        let mut g = Grid::default();
        g.apply(&frame(10, 2, 1, &[(0, 0, line("abcdefghij", 1))], &[]))
            .unwrap();
        // "ab" plus 8 spaces in their own run: the encoder sends no run for
        // that blank tail, so only the row's range says to clear it.
        let mut cells = line("ab", 1);
        cells.extend(line("        ", 2));
        let b = frame(10, 2, 2, &[(0, 0, cells)], &[]);
        assert_eq!(decode_header(&b).unwrap().nrows, 1);
        g.apply(&b).unwrap();
        assert_eq!(g.text(0), "ab");
        assert_eq!(g.cell(5, 0), BLANK);
    }

    #[test]
    fn wide_glyphs_and_clusters() {
        let mut g = Grid::default();
        let mut cells = vec![
            cell('日', 1, f::DEFAULT_BG, 0),
            f::CellOut {
                cp: 0,
                fg: 1,
                bg: f::DEFAULT_BG,
                attrs: 0,
            },
        ];
        cells.push(cell('👍', 1, f::DEFAULT_BG, 0));
        cells.push(f::CellOut {
            cp: 0,
            fg: 1,
            bg: f::DEFAULT_BG,
            attrs: 0,
        });
        g.apply(&frame(
            8,
            1,
            1,
            &[(0, 0, cells)],
            &[(0, 2, 2, vec!['👍' as u32, 0x1F3FD])],
        ))
        .unwrap();
        assert_eq!(g.cell(0, 0).cp, '日' as u32);
        assert_eq!(g.cell(1, 0).cp, 0);
        assert_eq!(g.cluster(2, 0), Some((2, "👍🏽")));
        // A later frame over that range drops the cluster.
        g.apply(&frame(8, 1, 2, &[(0, 0, line("xxxx", 1))], &[]))
            .unwrap();
        assert_eq!(g.cluster(2, 0), None);
    }

    #[test]
    fn colours_and_attributes() {
        let mut g = Grid::default();
        let sel = vec![cell('s', 2, 0x123456, A_SELECTED | A_UNDERLINE)];
        g.apply(&frame(4, 1, 1, &[(0, 1, sel)], &[])).unwrap();
        let c = g.cell(1, 0);
        assert_eq!(
            (c.cp, c.fg, c.bg, c.attrs),
            ('s' as u32, 2, 0x123456, A_SELECTED | A_UNDERLINE)
        );
    }

    #[test]
    fn a_resize_keeps_what_fits() {
        let mut g = Grid::default();
        g.apply(&frame(10, 2, 1, &[(0, 0, line("keep me", 1))], &[]))
            .unwrap();
        g.apply(&frame(4, 3, 2, &[], &[])).unwrap();
        assert_eq!((g.cols, g.rows), (4, 3));
        assert_eq!(g.text(0), "keep");
        assert_eq!(g.text(2), "");
    }

    #[test]
    fn bad_frames_are_refused() {
        let mut g = Grid::default();
        assert_eq!(g.apply(&[b'F'; 10]), Err(FrameError::Short(10)));
        let mut b = frame(4, 1, 1, &[], &[]);
        b[11] = 2;
        assert_eq!(g.apply(&b), Err(FrameError::Version(2)));
        b[0] = b'X';
        assert_eq!(g.apply(&b), Err(FrameError::Magic(b'X')));
        // A row that claims more cells than the frame holds.
        let mut cut = frame(10, 1, 1, &[(0, 0, line("abcdef", 1))], &[]);
        cut.truncate(cut.len() - 6);
        assert!(matches!(g.apply(&cut), Err(FrameError::Short(_))));
    }

    #[test]
    fn copy_from_matches_the_source() {
        let mut g = Grid::default();
        g.apply(&frame(
            6,
            2,
            1,
            &[(0, 0, line("ab", 1)), (1, 0, line("cd", 2))],
            &[(0, 0, 1, vec!['e' as u32, 0x301])],
        ))
        .unwrap();
        // A bigger grid with other contents, so stale cells would show.
        let mut c = Grid::default();
        c.apply(&frame(9, 3, 1, &[(2, 0, line("zzzzzzzzz", 3))], &[]))
            .unwrap();
        c.copy_from(&g);
        assert_eq!((c.cols, c.rows), (6, 2));
        for y in 0..g.rows {
            assert_eq!(c.row(y), g.row(y));
        }
        assert_eq!(c.cluster(0, 0), Some((1, "e\u{301}")));
        assert_eq!(c.cell(0, 2), BLANK);
    }

    #[test]
    fn rows_outside_the_grid_are_skipped() {
        let mut g = Grid::default();
        g.apply(&frame(
            4,
            1,
            1,
            &[(5, 0, line("zz", 1)), (0, 0, line("ok", 1))],
            &[],
        ))
        .unwrap();
        assert_eq!(g.text(0), "ok");
    }

    /// Frames as rsz-term's encoder wrote them at `term-v0.10.0` (the
    /// rsz-term Hearth's desktop app pins; testdata/frames is byte for byte
    /// the same at that tag): the painter decodes them, so a host need not
    /// move its rsz-term to take rsz-gpu (the cluster table is additive).
    #[test]
    fn frames_from_term_v0_10_0_decode() {
        let mut g = Grid::default();
        let full = include_bytes!("../../../testdata/frames/full.bin");
        let h = g.apply(full).expect("full.bin");
        assert!(h.full);
        assert_eq!(h.nclusters, 0);
        assert!(h.cols > 0 && h.rows > 0);
        let partial = include_bytes!("../../../testdata/frames/partial.bin");
        let h2 = g.apply(partial).expect("partial.bin");
        assert!(!h2.full);
        assert_eq!((h2.cols, h2.rows), (h.cols, h.rows));
    }
}
