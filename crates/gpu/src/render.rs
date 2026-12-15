//! The render thread: waits for a change, takes the next drawable, draws
//! every placed pane from its grid in one pass (one instanced draw per pane,
//! clipped to it), presents, then reports the frames it showed.

use crate::boxdraw;
use crate::fonts::{self, Fonts, Ink, Text};
use crate::grid::Grid;
use crate::grid::{A_BOLD, A_HIDDEN, A_ITALIC, A_SELECTED, A_STRIKE, A_UNDERLINE, DEFAULT_BG};
use crate::platform::{self, Target};
use crate::shown::{Image, Look, Watch};
use crate::{Place, Shared, State, Style};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The atlas's slot pairs per row, at most, and its rows to start with.
/// Every entry takes a pair of cell-sized slots side by side, so a wide
/// glyph fits wherever a narrow one did and eviction is one uniform pool.
const PAIRS: u32 = 32;
const START_ROWS: u32 = 64;
/// The colour atlas starts smaller: emoji are few next to text.
const START_COLOR_ROWS: u32 = 4;
/// The glyph index of a solid fill; atlas indices stay below it.
const SOLID: u32 = 0xffff;
const WIDE: u32 = 1 << 30;
/// Bit 29 marks a shade (░▒▓): a solid fill inked as a checkerboard of
/// squares the low 16 bits wide, from the instance's top left.
const SHADE: u32 = 1 << 29;
/// Bit 28 marks a colour glyph: its index is in the colour atlas, and it is
/// drawn as it is rather than tinted.
const COLOR: u32 = 1 << 28;
/// Bit 27 marks a pane corner (see shader.wgsl): page colour outside the
/// pane's arc; the low 2 bits say which corner (1 right, 2 bottom), bits
/// 2-15 the arc's inset in 16ths of a pixel.
const CORNER: u32 = 1 << 27;
/// The page cursor's opacity, in a focused pane and in another one
/// (style.css .pane .cursor, .pane:not(.focused) .cursor).
const CURSOR_ON: f32 = 0.85;
const CURSOR_DIM: f32 = 0.35;
const MAX_INSTANCES: u64 = 400_000;
/// Clusters named at once before the names start over (see
/// Glyphs::next_frame); a cluster's key is its name.
const MAX_CLUSTERS: usize = 1 << 14;
/// Keys whose kind (coverage or colour) is remembered, at most.
const MAX_KINDS: usize = 1 << 16;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Inst {
    pos: [f32; 2],
    size: [f32; 2],
    glyph: u32,
    color: u32,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Uni {
    screen: [f32; 2],
    slot: [f32; 2],
    /// The coverage atlas's size, and the colour atlas's.
    atlas: [f32; 2],
    catlas: [f32; 2],
    cols: f32,
    _p: [f32; 3],
}

fn rgba(c: [u8; 4]) -> u32 {
    u32::from_le_bytes(c)
}

/// A frame colour (0xRRGGBB), opaque.
fn rgb(v: u32) -> u32 {
    rgba([(v >> 16) as u8, (v >> 8) as u8, v as u8, 255])
}

/// What the page's cursor makes of colour c (packed RGBA): the block is
/// fill at opacity k with mix-blend-mode: difference, so each channel
/// shows (1 - k) c + k |fill - c|. Alpha is kept. The surface is not sRGB,
/// so this is the page's own 8-bit arithmetic.
fn difference(c: u32, fill: [u8; 4], k: f32) -> u32 {
    let mut v = c.to_le_bytes();
    for i in 0..3 {
        let (c, f) = (v[i] as f32, fill[i] as f32);
        v[i] = ((1.0 - k) * c + k * (f - c).abs())
            .round()
            .clamp(0.0, 255.0) as u8;
    }
    u32::from_le_bytes(v)
}

/// a with b washed over it at b's alpha, opaque (a selected cell's
/// background as it shows).
fn over(a: [u8; 4], b: [u8; 4]) -> [u8; 4] {
    let k = b[3] as f32 / 255.0;
    let mix = |x: u8, y: u8| ((1.0 - k) * x as f32 + k * y as f32).round() as u8;
    [mix(a[0], b[0]), mix(a[1], b[1]), mix(a[2], b[2]), 255]
}

/// What [`Slots::get`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Got {
    /// Already there.
    Hit(u32),
    /// A slot to draw it into.
    New(u32),
    /// Every slot holds something this frame uses.
    Full,
}

/// The atlas's bookkeeping, apart from the texture: which key is in which
/// slot, and when each slot was last used. When the slots run out, the
/// least recently used quarter of those this frame has not used is freed
/// in one go (one sort per batch, not a scan per miss). A slot this frame
/// already uses is never taken: instances point at it.
struct Slots<K> {
    map: HashMap<K, u32>,
    keys: Vec<Option<K>>,
    used: Vec<u64>,
    free: Vec<u32>,
    cap: u32,
    frame: u64,
}

impl<K: std::hash::Hash + Eq + Copy> Slots<K> {
    fn new(cap: u32) -> Slots<K> {
        Slots {
            map: HashMap::new(),
            keys: Vec::new(),
            used: Vec::new(),
            free: Vec::new(),
            cap,
            frame: 1,
        }
    }

    /// Start a frame: what the last one used may now be evicted.
    fn next_frame(&mut self) {
        self.frame += 1;
    }

    /// k's slot if it holds one, marked used this frame.
    fn touch(&mut self, k: K) -> Option<u32> {
        let s = *self.map.get(&k)?;
        self.used[s as usize] = self.frame;
        Some(s)
    }

    fn get(&mut self, k: K) -> Got {
        if let Some(s) = self.touch(k) {
            return Got::Hit(s);
        }
        let s = match self.free.pop() {
            Some(s) => s,
            None if (self.keys.len() as u32) < self.cap => {
                self.keys.push(None);
                self.used.push(0);
                self.keys.len() as u32 - 1
            }
            None => {
                if !self.evict() {
                    return Got::Full;
                }
                self.free.pop().expect("evict freed a slot")
            }
        };
        self.keys[s as usize] = Some(k);
        self.used[s as usize] = self.frame;
        self.map.insert(k, s);
        Got::New(s)
    }

    /// Free the least recently used quarter (at least one) of the slots
    /// this frame has not used. False when there are none.
    fn evict(&mut self) -> bool {
        let mut old: Vec<(u64, u32)> = (0..self.keys.len() as u32)
            .filter(|&s| self.keys[s as usize].is_some() && self.used[s as usize] < self.frame)
            .map(|s| (self.used[s as usize], s))
            .collect();
        if old.is_empty() {
            return false;
        }
        let n = (self.keys.len() / 4).clamp(1, old.len());
        if n < old.len() {
            old.select_nth_unstable(n - 1);
        }
        for &(_, s) in &old[..n] {
            if let Some(k) = self.keys[s as usize].take() {
                self.map.remove(&k);
            }
            self.free.push(s);
        }
        true
    }

    /// Free every slot whose key matches (between frames only: nothing
    /// may point at them).
    fn drop_where(&mut self, f: impl Fn(&K) -> bool) {
        for (s, k) in self.keys.iter_mut().enumerate() {
            if k.as_ref().is_some_and(&f) {
                self.map.remove(&k.take().expect("checked"));
                self.free.push(s as u32);
            }
        }
    }

    /// Room for more slots (the atlas grew).
    fn grow(&mut self, cap: u32) {
        self.cap = self.cap.max(cap);
    }

    fn len(&self) -> usize {
        self.map.len()
    }
}

/// A glyph's atlas key: what it draws (a code point, or CLUSTER_BASE plus
/// the cluster's name) and how (fonts::BOLD, fonts::ITALIC, and WIDE_KEY).
type Key = (u32, u8);
const WIDE_KEY: u8 = 4;
/// Cluster names start past the last code point.
const CLUSTER_BASE: u32 = 0x11_0000;

/// One glyph atlas texture: coverage (R8) or colour (RGBA8), entries of a
/// pair of cell-sized slots. It starts small, grows (keeping what it holds)
/// when a single frame needs more than it has, up to the device's texture
/// limit, and otherwise evicts what has gone unused.
struct Atlas {
    tex: wgpu::Texture,
    view: wgpu::TextureView,
    slot: (u32, u32),
    slots: Slots<Key>,
    /// Pairs per row (the shader's columns are twice this), rows now, and
    /// the most rows the device and the 16-bit glyph index allow.
    pairs: u32,
    rows: u32,
    max_rows: u32,
    format: wgpu::TextureFormat,
    /// Bumped whenever the texture is replaced (the bind group must be).
    version: u64,
}

/// Atlas versions, unique across every atlas the process makes, so a bind
/// group is never reused for another atlas's texture.
static VERSIONS: AtomicU64 = AtomicU64::new(1);

fn next_version() -> u64 {
    VERSIONS.fetch_add(1, Ordering::Relaxed)
}

/// How an atlas fits the device: slot size, pairs per row, rows to start
/// with and the most rows. Pure, for the tests.
fn atlas_shape(slot: (u32, u32), max_dim: u32) -> ((u32, u32), u32, u32, u32) {
    let max_dim = max_dim.max(2);
    let slot = (slot.0.clamp(1, max_dim / 2), slot.1.clamp(1, max_dim));
    let pairs = (max_dim / (2 * slot.0)).clamp(1, PAIRS);
    // Every index (row * cols + col) stays below SOLID.
    let max_rows = (max_dim / slot.1).min(SOLID / (2 * pairs)).max(1);
    (slot, pairs, START_ROWS.min(max_rows), max_rows)
}

fn atlas_texture(
    device: &wgpu::Device,
    w: u32,
    h: u32,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rsz-gpu glyphs"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

impl Atlas {
    fn new(
        device: &wgpu::Device,
        st: &Style,
        max_dim: u32,
        format: wgpu::TextureFormat,
        start_rows: u32,
    ) -> Atlas {
        let want = (
            (st.cw * st.dpr).ceil().max(1.0) as u32,
            (st.ch * st.dpr).ceil().max(1.0) as u32,
        );
        let (slot, pairs, rows, max_rows) = atlas_shape(want, max_dim);
        let rows = rows.min(start_rows).max(1);
        let tex = atlas_texture(device, 2 * pairs * slot.0, rows * slot.1, format);
        let view = tex.create_view(&Default::default());
        Atlas {
            tex,
            view,
            slot,
            slots: Slots::new(pairs * rows),
            pairs,
            rows,
            max_rows,
            format,
            version: next_version(),
        }
    }

    /// Bytes a texel.
    fn bpp(&self) -> u32 {
        if self.format == wgpu::TextureFormat::R8Unorm {
            1
        } else {
            4
        }
    }

    /// The shader's columns of cell-sized slots.
    fn cols(&self) -> u32 {
        2 * self.pairs
    }

    /// The texture's size in texels.
    fn size(&self) -> [f32; 2] {
        [
            (self.cols() * self.slot.0) as f32,
            (self.rows * self.slot.1) as f32,
        ]
    }

    /// The shader's index of entry e: its left slot.
    fn index(&self, e: u32) -> u32 {
        (e / self.pairs) * self.cols() + 2 * (e % self.pairs)
    }

    /// Double the rows, keeping every entry where it is (indices count
    /// along rows, so they stay valid). False at the device's limit.
    fn grow(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) -> bool {
        let rows = (self.rows * 2).min(self.max_rows);
        if rows <= self.rows {
            return false;
        }
        let w = self.cols() * self.slot.0;
        let tex = atlas_texture(device, w, rows * self.slot.1, self.format);
        let mut enc = device.create_command_encoder(&Default::default());
        enc.copy_texture_to_texture(
            self.tex.as_image_copy(),
            tex.as_image_copy(),
            wgpu::Extent3d {
                width: w,
                height: self.rows * self.slot.1,
                depth_or_array_layers: 1,
            },
        );
        // Glyphs written to the old texture so far land before the copy;
        // later ones go to the new texture after it.
        queue.submit(Some(enc.finish()));
        self.view = tex.create_view(&Default::default());
        self.tex = tex;
        self.rows = rows;
        self.slots.grow(self.pairs * rows);
        self.version = next_version();
        true
    }

    /// A slot pair for k, growing the texture when every slot is in use
    /// this frame: the entry and whether it is new (to be drawn). None only
    /// when one frame needs more than the largest atlas holds.
    fn slot_for(
        &mut self,
        k: Key,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Option<(u32, bool)> {
        loop {
            match self.slots.get(k) {
                Got::Hit(e) => return Some((self.index(e), false)),
                Got::New(e) => return Some((self.index(e), true)),
                Got::Full => {
                    if !self.grow(device, queue) {
                        return None;
                    }
                }
            }
        }
    }

    /// Put a drawn pair (2*slot.0 by slot.1 texels) at shader index i.
    fn write(&self, i: u32, texels: &[u8], queue: &wgpu::Queue) {
        let (sw, sh) = self.slot;
        let w = 2 * sw;
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.tex,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: (i % self.cols()) * sw,
                    y: (i / self.cols()) * sh,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            texels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * self.bpp()),
                rows_per_image: Some(sh),
            },
            wgpu::Extent3d {
                width: w,
                height: sh,
                depth_or_array_layers: 1,
            },
        );
    }
}

/// Every glyph the painter has drawn for one look: the faces, a coverage
/// atlas for text and a colour atlas for emoji. Rebuilt when the style's
/// generation changes (font, size, cell or pixel ratio).
struct Glyphs {
    mono: Atlas,
    color: Atlas,
    fonts: Fonts,
    cell: fonts::Cell,
    generation: u64,
    /// Whether a key was drawn in colour, so a hit needs no drawing to know
    /// which atlas to look in.
    kinds: HashMap<Key, bool>,
    /// Cluster text to its name (CLUSTER_BASE + n in a key).
    clusters: HashMap<Box<str>, u32>,
}

impl Glyphs {
    fn new(
        device: &wgpu::Device,
        st: &Style,
        generation: u64,
        max_dim: u32,
        gohu: &[u8],
    ) -> Result<Glyphs, String> {
        let mono = Atlas::new(
            device,
            st,
            max_dim,
            wgpu::TextureFormat::R8Unorm,
            START_ROWS,
        );
        let color = Atlas::new(
            device,
            st,
            max_dim,
            wgpu::TextureFormat::Rgba8Unorm,
            START_COLOR_ROWS,
        );
        let cell = fonts::Cell {
            slot: mono.slot,
            pad: fonts::pad(mono.slot.0),
            cw: st.cw * st.dpr,
            ch: st.ch * st.dpr,
            px: st.px * st.dpr,
            base: st.base * st.dpr,
            dpr: st.dpr,
        };
        let fonts = Fonts::new(gohu, st.face.as_deref(), &cell)?;
        Ok(Glyphs {
            mono,
            color,
            fonts,
            cell,
            generation,
            kinds: HashMap::new(),
            clusters: HashMap::new(),
        })
    }

    /// Start a frame. Past MAX_CLUSTERS names (or MAX_KINDS kinds), every
    /// cluster's slots are freed and the names start over: nothing points
    /// at a slot between frames.
    fn next_frame(&mut self) {
        self.mono.slots.next_frame();
        self.color.slots.next_frame();
        if self.clusters.len() > MAX_CLUSTERS || self.kinds.len() > MAX_KINDS {
            let cluster = |k: &Key| k.0 >= CLUSTER_BASE;
            self.mono.slots.drop_where(cluster);
            self.color.slots.drop_where(cluster);
            self.clusters.clear();
            self.kinds.clear();
        }
    }

    /// t's shader index (with COLOR when it is in the colour atlas), drawn
    /// the first time. None only when one frame needs more glyphs than the
    /// largest atlas holds.
    fn get(
        &mut self,
        t: Text<'_>,
        attrs: u8,
        wide: bool,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Option<u32> {
        let emoji = fonts::is_emoji(t, wide);
        // Emoji take no bold or italic, so their styles share an entry.
        let attrs = if emoji { 0 } else { attrs };
        let name = match t {
            Text::Char(c) => c as u32,
            Text::Cluster(s) => match self.clusters.get(s) {
                Some(&n) => n,
                None => {
                    let n = CLUSTER_BASE + self.clusters.len() as u32;
                    self.clusters.insert(s.into(), n);
                    n
                }
            },
        };
        let key = (name, attrs | if wide { WIDE_KEY } else { 0 });
        if let Some(&color) = self.kinds.get(&key) {
            let a = if color {
                &mut self.color
            } else {
                &mut self.mono
            };
            if let Some(e) = a.slots.touch(key) {
                return Some(a.index(e) | if color { COLOR } else { 0 });
            }
        }
        let ink = self.fonts.draw(t, attrs, wide, &self.cell);
        let (color, texels) = match &ink {
            Ink::Mono(v) => (false, v),
            Ink::Color(v) => (true, v),
        };
        self.kinds.insert(key, color);
        let a = if color {
            &mut self.color
        } else {
            &mut self.mono
        };
        let (i, new) = a.slot_for(key, device, queue)?;
        if new {
            a.write(i, texels, queue);
        }
        Some(i | if color { COLOR } else { 0 })
    }
}

/// One pane's share of the instances, and its clip in device pixels.
struct Span {
    clip: (u32, u32, u32, u32),
    range: std::ops::Range<u32>,
}

/// A placed pane as the render thread last copied it, so it can build
/// without the painter's lock.
struct Snap {
    place: Place,
    /// The pane's ticket when grid was copied.
    ticket: u64,
    grid: Grid,
}

/// The placed panes, copied out of the state. Only grids that changed since
/// the last copy are copied again, so the lock is held for about one copy
/// of what changed.
#[derive(Default)]
struct Snaps {
    by_id: HashMap<u32, Snap>,
    /// Placed panes in id order (the draw order).
    order: Vec<u32>,
}

impl Snaps {
    fn take(&mut self, st: &State) {
        self.by_id
            .retain(|id, _| st.panes.get(id).is_some_and(|p| p.place.is_some()));
        self.order.clear();
        for (id, p) in &st.panes {
            let Some(place) = p.place else { continue };
            self.order.push(*id);
            let s = self.by_id.entry(*id).or_insert_with(|| Snap {
                place,
                ticket: u64::MAX,
                grid: Grid::default(),
            });
            s.place = place;
            if s.ticket != p.ticket {
                s.grid.copy_from(&p.grid);
                s.ticket = p.ticket;
            }
        }
        self.order.sort_unstable();
    }
}

/// The device-pixel edge before cell i of a row or column starting at o
/// with cells step wide: rounded per edge, so cells tile with no gap or
/// overlap.
fn edge(o: f32, i: usize, step: f32) -> f32 {
    (o + i as f32 * step).round()
}

/// A snapped (whole) device-pixel coordinate as an integer.
fn whole(v: f32) -> i32 {
    v as i32
}

/// Build every placed pane's instances for a surface of `size` with the
/// page's top at `top`. A glyph the atlas cannot hold is left out; the rest
/// of the frame still draws. Returns how many were left out.
#[allow(clippy::too_many_arguments)]
fn build(
    snaps: &Snaps,
    s: &Style,
    size: (u32, u32),
    top: f32,
    glyphs: &mut Glyphs,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    out: &mut Vec<Inst>,
    spans: &mut Vec<Span>,
) -> usize {
    out.clear();
    spans.clear();
    let d = s.dpr;
    let (sw, sh) = (size.0 as f32, size.1 as f32);
    let mut missed = 0;
    let (cw, ch) = (s.cw * d, s.ch * d);
    let (slot_w, slot_h) = (glyphs.mono.slot.0 as f32, glyphs.mono.slot.1 as f32);
    let line = d.round().max(1.0);
    let void = rgba(s.void);
    let selection = rgba(s.selection);
    let weights = boxdraw::Weights::new(s.cw, s.ch, d);
    let pad = glyphs.cell.pad as f32;
    let mut pieces = Vec::new();
    for id in &snaps.order {
        let p = &snaps.by_id[id];
        let pl = p.place;
        let [fx, fy, fw, fh] = pl.fill;
        let (x0, y0) = ((fx * d).round(), (fy * d + top).round());
        let (x1, y1) = (
            ((fx + fw) * d).round().min(sw),
            ((fy + fh) * d + top).round().min(sh),
        );
        if x1 <= x0.max(0.0) || y1 <= y0.max(0.0) {
            continue;
        }
        let clip = (
            x0.max(0.0) as u32,
            y0.max(0.0) as u32,
            (x1 - x0.max(0.0)) as u32,
            (y1 - y0.max(0.0)) as u32,
        );
        let start = out.len() as u32;
        out.push(Inst {
            pos: [x0, y0],
            size: [x1 - x0, y1 - y0],
            glyph: SOLID,
            color: void,
        });
        let (ox, oy) = ((pl.cells[0] * d).round(), (pl.cells[1] * d + top).round());
        // Cell edges in whole device pixels, each worked out on its own,
        // so neighbours share an edge exactly (widths differ by at most a
        // pixel when cw is fractional) and nothing blends at a seam.
        let ex = |i: usize| edge(ox, i, cw);
        let ey = |i: usize| edge(oy, i, ch);
        let g = &p.grid;
        let (cx, cy, shape) = g.cursor;
        let shape = if cx < g.cols && cy < g.rows { shape } else { 0 };
        // The cursor row's glyphs, lines and pieces, to draw again under a
        // blended cursor.
        let mut under = 0..0;
        for y in 0..g.rows {
            let (ty, by) = (ey(y as usize), ey(y as usize + 1));
            if ty >= y1 || by <= y0 {
                continue;
            }
            let rh = by - ty;
            let row = g.row(y);
            // Backgrounds and the selection, as runs.
            let mut x = 0usize;
            while x < row.len() {
                let c = row[x];
                let mut e = x + 1;
                while e < row.len()
                    && row[e].bg == c.bg
                    && (row[e].attrs & A_SELECTED) == (c.attrs & A_SELECTED)
                {
                    e += 1;
                }
                let (rx, rw) = (ex(x), ex(e) - ex(x));
                if c.bg != DEFAULT_BG {
                    out.push(Inst {
                        pos: [rx, ty],
                        size: [rw, rh],
                        glyph: SOLID,
                        color: rgb(c.bg),
                    });
                }
                if c.attrs & A_SELECTED != 0 {
                    out.push(Inst {
                        pos: [rx, ty],
                        size: [rw, rh],
                        glyph: SOLID,
                        color: selection,
                    });
                }
                x = e;
            }
            // Glyphs, then underlines and strikes.
            let inked = out.len();
            for (x, c) in row.iter().enumerate() {
                if c.attrs & A_HIDDEN != 0 || c.cp == 0 {
                    continue;
                }
                // A space draws nothing, unless it bases a cluster (a space
                // and a combining mark).
                let cluster = g.cluster(x as u16, y);
                if c.cp == b' ' as u32 && cluster.is_none() {
                    continue;
                }
                let wide = row.get(x + 1).is_some_and(|n| n.cp == 0)
                    || cluster.is_some_and(|(w, _)| w == 2);
                // Box drawing, blocks and wedges: drawn into the cell, as
                // the page does, and across both cells of a wide one (a
                // cluster goes to the font).
                if cluster.is_none() && boxdraw::maybe(c.cp) {
                    let span = if wide { 2 } else { 1 };
                    let cell = boxdraw::Cell {
                        x: whole(ex(x)),
                        y: whole(ty),
                        w: whole(ex(x + span) - ex(x)),
                        h: whole(rh),
                    };
                    pieces.clear();
                    if boxdraw::draw(c.cp, cell, &weights, &mut pieces) {
                        let color = rgb(c.fg);
                        out.extend(pieces.iter().map(|p| Inst {
                            pos: [p.x as f32, p.y as f32],
                            size: [p.w as f32, p.h as f32],
                            glyph: if p.step == 0 {
                                SOLID
                            } else {
                                SHADE | p.step as u32
                            },
                            color,
                        }));
                        continue;
                    }
                }
                // A cluster draws whole (shaped by the system); a cell
                // without one draws its code point.
                let text = match cluster {
                    Some((_, s)) => Text::Cluster(s),
                    None => Text::Char(char::from_u32(c.cp).unwrap_or('\u{fffd}')),
                };
                let mut attrs = 0;
                if c.attrs & A_BOLD != 0 {
                    attrs |= fonts::BOLD;
                }
                if c.attrs & A_ITALIC != 0 {
                    attrs |= fonts::ITALIC;
                }
                let Some(slot) = glyphs.get(text, attrs, wide, device, queue) else {
                    missed += 1;
                    continue;
                };
                // Always the pair: a narrow glyph's overhang (an italic's
                // top, a second strike) draws on over the next cell, as on
                // the page. A narrow glyph sits pad pixels into its pair,
                // so what reaches left of its cell (an italic j's tail)
                // draws on over the cell before.
                out.push(Inst {
                    pos: [if wide { ex(x) } else { ex(x) - pad }, ty],
                    size: [slot_w * 2.0, slot_h],
                    glyph: slot | WIDE,
                    color: rgb(c.fg),
                });
            }
            for (x, c) in row.iter().enumerate() {
                if c.attrs & A_HIDDEN != 0 || c.attrs & (A_UNDERLINE | A_STRIKE) == 0 {
                    continue;
                }
                let ly = if c.attrs & A_UNDERLINE != 0 {
                    by - (2.0 * d).round()
                } else {
                    ty + (rh / 2.0).floor()
                };
                out.push(Inst {
                    pos: [ex(x), ly],
                    size: [ex(x + 1) - ex(x), line],
                    glyph: SOLID,
                    color: rgb(c.fg),
                });
            }
            if y == cy {
                under = inked..out.len();
            }
            if out.len() as u64 >= MAX_INSTANCES {
                break;
            }
        }
        out.truncate(MAX_INSTANCES as usize);
        let k = if pl.focused { CURSOR_ON } else { CURSOR_DIM };
        let (cx, cy) = (cx as usize, cy as usize);
        let (cl, cr, ct, cb) = (ex(cx), ex(cx + 1), ey(cy), ey(cy + 1));
        let room = |out: &Vec<Inst>, n: usize| out.len() + n <= MAX_INSTANCES as usize;
        // A hollow cursor is a plain 1px frame in the cursor colour, inside
        // the cell (the page's border, border-box).
        if shape == 4 && room(out, 4) {
            let [r, g_, b, a] = s.cursor;
            let color = rgba([r, g_, b, (a as f32 * k).round() as u8]);
            let (w, h) = (cr - cl, cb - ct);
            for (x, y, w, h) in [
                (cl, ct, w, line),
                (cl, cb - line, w, line),
                (cl, ct + line, line, h - 2.0 * line),
                (cr - line, ct + line, line, h - 2.0 * line),
            ] {
                if w > 0.0 && h > 0.0 {
                    out.push(Inst {
                        pos: [x, y],
                        size: [w, h],
                        glyph: SOLID,
                        color,
                    });
                }
            }
        }
        spans.push(Span {
            clip,
            range: start..out.len() as u32,
        });
        // The block, underline and beam are blended by difference on the
        // page. A blend can't read what is under it here, so what is under
        // it is drawn again, every colour as the blend shows it, clipped to
        // the cursor: the cell's background (with any selection washed in),
        // then the row's glyphs, pieces and lines (a neighbour's overhang
        // too). Antialiased glyph edges are mixed from the blended ends,
        // and a colour emoji under it is drawn as it is.
        if matches!(shape, 1..=3) && room(out, 1 + under.len()) {
            let (x, y, w, h) = match shape {
                2 => {
                    let t = (2.0 * d).round();
                    (cl, cb - t, cr - cl, t)
                }
                3 => (cl, ct, (2.0 * d).round(), cb - ct),
                _ => (cl, ct, cr - cl, cb - ct),
            };
            let cell = g.cell(cx as u16, cy as u16);
            let mut bg = if cell.bg == DEFAULT_BG {
                s.void
            } else {
                rgb(cell.bg).to_le_bytes()
            };
            bg[3] = 255;
            if cell.attrs & A_SELECTED != 0 {
                bg = over(bg, s.selection);
            }
            let first = out.len() as u32;
            out.push(Inst {
                pos: [x, y],
                size: [w, h],
                glyph: SOLID,
                color: difference(rgba(bg), s.cursor_fill, k),
            });
            for i in under.clone() {
                let mut v = out[i];
                if v.glyph & COLOR == 0 {
                    v.color = difference(v.color, s.cursor_fill, k);
                }
                out.push(v);
            }
            // The cursor's box in the pane's clip.
            let (l, t) = (x.max(clip.0 as f32), y.max(clip.1 as f32));
            let r = (x + w).min((clip.0 + clip.2) as f32);
            let b = (y + h).min((clip.1 + clip.3) as f32);
            if r > l && b > t {
                spans.push(Span {
                    clip: (l as u32, t as u32, (r - l) as u32, (b - t) as u32),
                    range: first..out.len() as u32,
                });
            } else {
                out.truncate(first as usize);
            }
        }
        // The pane's corners: the page rounds its border box, so the page
        // colour goes back over the square fill outside the curve (under
        // the border's stroke, half its width in, where the page's own
        // edge is drawn).
        let [px, py, pw, ph] = pl.frame;
        let r = (pl.radius * d).min(pw * d / 2.0).min(ph * d / 2.0);
        if pw > 0.0 && ph > 0.0 && r >= 1.0 && room(out, 4) {
            let first = out.len() as u32;
            let (l, t) = (px * d, py * d + top);
            let (rt, bt) = (l + pw * d, t + ph * d);
            let inset = ((pl.border * d / 2.0).clamp(0.0, r) * 16.0).round() as u32;
            for (which, x, y) in [
                (0, l, t),
                (1, rt - r, t),
                (2, l, bt - r),
                (3, rt - r, bt - r),
            ] {
                out.push(Inst {
                    pos: [x, y],
                    size: [r, r],
                    glyph: CORNER | (inset.min(0x3fff) << 2) | which,
                    color: rgba(s.page),
                });
            }
            spans.push(Span {
                clip,
                range: first..out.len() as u32,
            });
        }
    }
    missed
}

/// How getting a drawable failed, as far as the retry policy cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Acquire {
    Timeout,
    Outdated,
    Lost,
    OutOfMemory,
    Other,
}

impl From<wgpu::SurfaceError> for Acquire {
    fn from(e: wgpu::SurfaceError) -> Acquire {
        match e {
            wgpu::SurfaceError::Timeout => Acquire::Timeout,
            wgpu::SurfaceError::Outdated => Acquire::Outdated,
            wgpu::SurfaceError::Lost => Acquire::Lost,
            wgpu::SurfaceError::OutOfMemory => Acquire::OutOfMemory,
            wgpu::SurfaceError::Other => Acquire::Other,
        }
    }
}

/// What to do after a drawable was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Next {
    /// Try again after `after`: configure the surface again first if
    /// `reconfigure`, and report every waiting frame unpainted first if
    /// `release` (so no pane is held back while the display refuses).
    Retry {
        reconfigure: bool,
        release: bool,
        after: Duration,
    },
    /// Give up: the painter has failed.
    Fail(String),
}

/// Refusals in a row (not counting timeouts) before the painter gives up.
const MAX_STREAK: u32 = 8;

/// The retry policy for drawables, apart from wgpu so it can be tested.
///
/// - Outdated, Lost, Other: the surface needs configuring again. The first
///   is retried at once; later ones in a row also release waiting frames
///   and back off (4 ms, doubling, to 250 ms); past MAX_STREAK in a row the
///   painter fails.
/// - Timeout: no drawable came in time, which a covered or minimized
///   window does for as long as it stays so. Waiting frames are released
///   and it backs off, but it never fails the painter: a window that cannot
///   be seen is not a broken GPU.
/// - OutOfMemory: fails at once.
#[derive(Debug, Default)]
struct Retry {
    streak: u32,
    timeouts: u32,
}

fn backoff(n: u32) -> Duration {
    Duration::from_millis((4u64 << n.saturating_sub(1).min(6)).min(250))
}

impl Retry {
    fn ok(&mut self) {
        *self = Retry::default();
    }

    fn failed(&mut self, e: Acquire) -> Next {
        match e {
            Acquire::OutOfMemory => Next::Fail("no memory for the display's drawables".into()),
            Acquire::Timeout => {
                self.timeouts += 1;
                Next::Retry {
                    reconfigure: false,
                    release: true,
                    after: backoff(self.timeouts),
                }
            }
            Acquire::Outdated | Acquire::Lost | Acquire::Other => {
                self.streak += 1;
                if self.streak > MAX_STREAK {
                    return Next::Fail(format!(
                        "the display refused {} drawables in a row (last: {e:?})",
                        self.streak
                    ));
                }
                let first = self.streak == 1;
                Next::Retry {
                    reconfigure: true,
                    release: !first,
                    after: if first {
                        Duration::ZERO
                    } else {
                        backoff(self.streak - 1)
                    },
                }
            }
        }
    }
}

/// A pane's fill (CSS pixels) in surface pixels, clipped to the surface;
/// None when nothing of it is on the surface. As `build` places it.
fn fill_px(fill: [f32; 4], d: f32, top: f32, size: (u32, u32)) -> Option<(u32, u32, u32, u32)> {
    let [fx, fy, fw, fh] = fill;
    let (x0, y0) = ((fx * d).round().max(0.0), (fy * d + top).round().max(0.0));
    let x1 = ((fx + fw) * d).round().min(size.0 as f32);
    let y1 = ((fy + fh) * d + top).round().min(size.1 as f32);
    (x1 > x0 && y1 > y0).then_some((x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32))
}

/// A frame read back for a look at the window: its buffer, size and row
/// stride.
struct ReadBack {
    buf: wgpu::Buffer,
    size: (u32, u32),
    row: u32,
}

/// Copy the drawable into a buffer (before it is presented).
fn read_back(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    tex: &wgpu::Texture,
    size: (u32, u32),
) -> ReadBack {
    let row = (4 * size.0).div_ceil(256) * 256;
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("rsz-gpu look"),
        size: (row * size.1) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut enc = device.create_command_encoder(&Default::default());
    enc.copy_texture_to_buffer(
        tex.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(size.1),
            },
        },
        wgpu::Extent3d {
            width: size.0,
            height: size.1,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(enc.finish()));
    ReadBack { buf, size, row }
}

/// How long the system gets to compose a presented frame before the look.
const COMPOSE: Duration = Duration::from_millis(80);

/// Look at what the window shows (shown.rs), with frames answered at once
/// meanwhile (State::holding). Err when the painter has failed.
#[allow(clippy::too_many_arguments)]
fn look(
    sh: &Shared,
    device: &wgpu::Device,
    rb: ReadBack,
    format: wgpu::TextureFormat,
    looker: &platform::Looker,
    areas: &[(u32, u32, u32, u32)],
    watch: &mut Watch,
) -> Result<(), String> {
    let bgra = matches!(
        format,
        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
    );
    if !matches!(
        format,
        wgpu::TextureFormat::Bgra8Unorm
            | wgpu::TextureFormat::Bgra8UnormSrgb
            | wgpu::TextureFormat::Rgba8Unorm
            | wgpu::TextureFormat::Rgba8UnormSrgb
    ) {
        // Not 8 bits a channel: no look, ever.
        return watch.looked(Instant::now(), Look::Unknown).map(|_| ());
    }
    sh.st.lock().holding = true;
    let t0 = Instant::now();
    let slice = rb.buf.slice(..);
    slice.map_async(wgpu::MapMode::Read, |_| {});
    let mapped = device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(2)),
        })
        .is_ok();
    std::thread::sleep(COMPOSE.saturating_sub(t0.elapsed()));
    let found = if mapped {
        let data = slice.get_mapped_range();
        let drawn = Image {
            px: &data,
            w: rb.size.0,
            h: rb.size.1,
            stride: rb.row as usize,
            bgra,
        };
        looker.look(drawn, areas)
    } else {
        Look::Unknown
    };
    {
        let mut st = sh.st.lock();
        st.holding = false;
        // Whatever came meanwhile was answered, not drawn: draw it now.
        st.dirty = true;
    }
    let ms = t0.elapsed().as_millis();
    match found {
        Look::Shown => log::info!("gpu painter: its frames are on screen (looked in {ms} ms)"),
        Look::Missing(share) => log::warn!(
            "gpu painter: the window does not show its frames ({:.0}% of them; looked in {ms} ms)",
            share * 100.0
        ),
        Look::Covered => log::warn!(
            "gpu painter: solid black covers its frames in the window (looked in {ms} ms)"
        ),
        Look::Unknown => {
            if crate::tracing() {
                crate::trace(format_args!("{:.1} look: cannot tell", crate::now_ms()));
            }
        }
    }
    watch.looked(Instant::now(), found)
}

/// The surface size to configure for a view of `want` device pixels: no
/// side past the device's limit (a wider window draws its left part).
fn surface_size(want: (u32, u32), max_dim: u32) -> (u32, u32) {
    (want.0.min(max_dim), want.1.min(max_dim))
}

/// The first GPU error since the last look, from wgpu's error callbacks.
type Errors = Arc<Mutex<Option<String>>>;

fn check(errors: &Errors) -> Result<(), String> {
    match errors.lock().take() {
        Some(e) => Err(format!("GPU error: {e}")),
        None => Ok(()),
    }
}

pub(crate) fn spawn(sh: Arc<Shared>, target: Target, font: Vec<u8>) -> Result<(), String> {
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: platform::BACKENDS,
        backend_options: platform::backend_options(),
        ..Default::default()
    });
    let looker = target.looker();
    let target = target.surface_target();
    let surface = unsafe { instance.create_surface_unsafe(target) }.map_err(|e| e.to_string())?;
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: Some(&surface),
        force_fallback_adapter: false,
    }))
    .map_err(|e| e.to_string())?;
    // horton#1927: which chip, in the log, so a report says it.
    let chip = adapter.get_info();
    let chip = format!("{} ({:?}, {:?})", chip.name, chip.device_type, chip.backend);
    log::info!("gpu painter: drawing with {chip}");
    *sh.adapter.lock() = chip;
    // The adapter's own limits, not wgpu's portable defaults: a window
    // wider than 8192 device pixels is common on a big display, and Apple
    // GPUs take 16384.
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("rsz-gpu"),
        required_limits: adapter.limits(),
        ..Default::default()
    }))
    .map_err(|e| e.to_string())?;
    // wgpu's default for an error nobody captured is to panic. Note it
    // instead; the render thread looks after each step that can raise one
    // and fails the painter (the page paints again) rather than dying.
    let errors: Errors = Arc::new(Mutex::new(None));
    let e = Arc::clone(&errors);
    device.on_uncaptured_error(Arc::new(move |err: wgpu::Error| {
        e.lock().get_or_insert_with(|| err.to_string());
    }));
    let e = Arc::clone(&errors);
    device.set_device_lost_callback(move |why, msg| {
        e.lock()
            .get_or_insert_with(|| format!("the device was lost ({why:?}): {msg}"));
    });
    let caps = surface.get_capabilities(&adapter);
    // Not sRGB: colours blend as the canvas's do.
    let format = caps
        .formats
        .iter()
        .copied()
        .find(|f| !f.is_srgb())
        .or(caps.formats.first().copied())
        .ok_or("the surface offers no formats")?;
    // The look at the window (shown.rs) reads back the frame it drew.
    let copy_src = platform::LOOKS && caps.usages.contains(wgpu::TextureUsages::COPY_SRC);
    // The bundled face must load; the faces themselves are made on the
    // render thread (CoreText's and Direct2D's may not cross threads).
    ab_glyph::FontVec::try_from_vec(font.clone()).map_err(|e| format!("font: {e}"))?;
    let (fail, watch, life) = (Arc::clone(&sh), Arc::clone(&sh), Arc::clone(&sh));
    std::thread::Builder::new()
        .name("rsz-gpu".into())
        .spawn(move || {
            // The painter is what you look at while you type: at the default
            // priority macOS lets it stall for 100-300 ms while the app is in
            // the background, so it runs at an interactive priority.
            platform::boost_thread();
            // Frames taken from the state and not yet reported.
            let mut inflight = Vec::new();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(
                    &sh,
                    surface,
                    device,
                    queue,
                    format,
                    &font,
                    &errors,
                    &mut inflight,
                    (looker, copy_src),
                )
            }));
            // The surface went with run: the painter's view may go now.
            sh.render_ended();
            // However the thread ends short of a close, no pane may be left
            // waiting on an ack (those taken for the frame it was drawing
            // included), and the app must hear of it.
            crate::report(inflight);
            let why = match r {
                Ok(Ok(())) => return,
                Ok(Err(why)) => why,
                Err(p) => {
                    let msg = p
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| p.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "unknown".into());
                    format!("the render thread panicked: {msg}")
                }
            };
            fail.fail(why);
        })
        .map_err(|e| e.to_string())?;
    life.render_started();
    std::thread::Builder::new()
        .name("rsz-gpu-watch".into())
        .spawn(move || watch.watch())
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// The pipeline and its buffers: draws one frame's instances into any
/// texture view (the surface's drawable, or an offscreen texture in tests).
struct Pipe {
    pipe: wgpu::RenderPipeline,
    bgl: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    ubuf: wgpu::Buffer,
    ibuf: wgpu::Buffer,
    /// The bind group, and the atlas versions (coverage, colour) it was
    /// made for.
    bind: Option<((u64, u64), wgpu::BindGroup)>,
}

impl Pipe {
    fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Pipe {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rsz-gpu"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });
        let ubuf = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: std::mem::size_of::<Uni>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let ibuf = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: MAX_INSTANCES * std::mem::size_of::<Inst>() as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[&bgl],
            push_constant_ranges: &[],
        });
        let pipe = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rsz-gpu"),
            layout: Some(&pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Inst>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Uint32, 3 => Uint32],
                }],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview: None,
            cache: None,
        });

        Pipe {
            pipe,
            bgl,
            sampler,
            ubuf,
            ibuf,
            bind: None,
        }
    }

    /// Clear view to page, then draw each span's instances clipped to it.
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        view: &wgpu::TextureView,
        size: (u32, u32),
        page: [u8; 4],
        g: &Glyphs,
        insts: &[Inst],
        spans: &[Span],
    ) {
        let n = insts.len();
        queue.write_buffer(
            &self.ubuf,
            0,
            bytemuck::bytes_of(&Uni {
                screen: [size.0 as f32, size.1 as f32],
                slot: [g.mono.slot.0 as f32, g.mono.slot.1 as f32],
                atlas: g.mono.size(),
                catlas: g.color.size(),
                cols: g.mono.cols() as f32,
                _p: [0.0; 3],
            }),
        );
        let versions = (g.mono.version, g.color.version);
        if self.bind.as_ref().is_none_or(|(v, _)| *v != versions) {
            let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: self.ubuf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&g.mono.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::TextureView(&g.color.view),
                    },
                ],
            });
            self.bind = Some((versions, bg));
        }
        if n > 0 {
            queue.write_buffer(&self.ibuf, 0, bytemuck::cast_slice(insts));
        }
        let mut enc = device.create_command_encoder(&Default::default());
        {
            let c = |v: u8| v as f64 / 255.0;
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: c(page[0]),
                            g: c(page[1]),
                            b: c(page[2]),
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            rp.set_pipeline(&self.pipe);
            rp.set_bind_group(0, self.bind.as_ref().map(|(_, g)| g), &[]);
            rp.set_vertex_buffer(0, self.ibuf.slice(..));
            for s in spans {
                let (x, y, w, h) = s.clip;
                let w = w.min(size.0.saturating_sub(x));
                let h = h.min(size.1.saturating_sub(y));
                if w == 0 || h == 0 || s.range.is_empty() {
                    continue;
                }
                rp.set_scissor_rect(x, y, w, h);
                rp.draw(0..6, s.range.clone());
            }
        }
        queue.submit(Some(enc.finish()));
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    sh: &Shared,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    format: wgpu::TextureFormat,
    gohu: &[u8],
    errors: &Errors,
    inflight: &mut Vec<crate::Report>,
    (looker, copy_src): (platform::Looker, bool),
) -> Result<(), String> {
    let mut pipe = Pipe::new(&device, format);
    // horton#1927: whether its frames reach the screen (shown.rs).
    let mut watch = Watch::new(sh.st.lock().checks);
    // Debug builds: RSZ_GPU_MUTE=1 draws every frame and presents none, a
    // stand-in for a painter whose frames never reach the screen, to watch
    // the window fall back to the page by itself.
    let mute = cfg!(debug_assertions) && std::env::var_os("RSZ_GPU_MUTE").is_some_and(|v| v == "1");

    check(errors)?;
    let max_dim = device.limits().max_texture_dimension_2d;
    let mut configured = (0u32, 0u32);
    let mut retry = Retry::default();
    let mut snaps = Snaps::default();
    let mut glyphs: Option<Glyphs> = None;
    let mut insts: Vec<Inst> = Vec::new();
    let mut areas: Vec<(u32, u32, u32, u32)> = Vec::new();
    let mut spans: Vec<Span> = Vec::new();
    loop {
        // Wait for something to draw. The size read here is the one this
        // frame configures, builds and clips with.
        let (want, top) = {
            let mut st = sh.st.lock();
            loop {
                // The wait for a first frame runs only while there is
                // something to show (shown.rs); wake when it falls due.
                let now = Instant::now();
                watch.set_checks(st.checks);
                watch.wants(now, st.showing())?;
                // A look due with nothing new to draw: draw again for it.
                let look_at = watch
                    .next_look()
                    .filter(|_| copy_src && st.showing() && st.drawing());
                if look_at.is_some_and(|t| now >= t) {
                    st.dirty = true;
                }
                if st.closed || st.failed.is_some() || st.dirty && st.drawing() {
                    break;
                }
                match [watch.due(now), look_at].into_iter().flatten().min() {
                    Some(t) => {
                        sh.wake.wait_until(&mut st, t);
                    }
                    None => sh.wake.wait(&mut st),
                }
            }
            if st.closed || st.failed.is_some() {
                return Ok(());
            }
            // From here to the drawable (or its refusal) is the wait the
            // stall watcher keeps an eye on.
            st.acquiring = Some(Instant::now());
            if st.watch_idle {
                sh.stall.notify_one();
            }
            (st.size, st.top)
        };
        let size = surface_size(want, max_dim);
        if size != configured {
            surface.configure(
                &device,
                &wgpu::SurfaceConfiguration {
                    usage: if copy_src {
                        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC
                    } else {
                        wgpu::TextureUsages::RENDER_ATTACHMENT
                    },
                    format,
                    width: size.0,
                    height: size.1,
                    present_mode: wgpu::PresentMode::Fifo,
                    alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                    view_formats: vec![],
                    desired_maximum_frame_latency: 1,
                },
            );
            check(errors)?;
            configured = size;
        }
        // The drawable first, then the state: whatever arrived while this
        // waited for the display still makes this frame.
        let t0 = Instant::now();
        let frame = match surface.get_current_texture() {
            Ok(f) => {
                retry.ok();
                f
            }
            Err(e) => {
                let kind = Acquire::from(e);
                if crate::tracing() {
                    crate::trace(format_args!(
                        "{:.1} acquire failed {kind:?}",
                        crate::now_ms()
                    ));
                }
                match retry.failed(kind) {
                    Next::Fail(why) => return Err(why),
                    Next::Retry {
                        reconfigure,
                        release,
                        after,
                    } => {
                        if reconfigure {
                            configured = (0, 0);
                        }
                        // While it sleeps out a backoff, frames are
                        // answered at once (State::back_off), not held
                        // past their ack timeout.
                        let backing_off = !after.is_zero();
                        let done = sh.st.lock().back_off(release, backing_off);
                        crate::report(done);
                        // Frames keep waking the painter; wait out the
                        // whole backoff unless the window closes.
                        let until = Instant::now() + after;
                        let mut st = sh.st.lock();
                        while !(st.closed || st.failed.is_some()) && Instant::now() < until {
                            sh.wake.wait_until(&mut st, until);
                        }
                        st.backed_off();
                        continue;
                    }
                }
            }
        };
        let t1 = Instant::now();
        // Under the lock only copy: the changed grids, the frames to report
        // and the look. Fonts, glyphs and the GPU are all after it.
        let (style, generation, since) = {
            let mut st = sh.st.lock();
            st.acquiring = None;
            if st.closed || st.failed.is_some() {
                return Ok(());
            }
            let Some(style) = st.style.clone() else {
                continue;
            };
            // The placed panes' fills in surface pixels, for a look.
            areas.clear();
            if copy_src {
                areas.extend(
                    st.panes
                        .values()
                        .filter_map(|p| p.place)
                        .filter_map(|pl| fill_px(pl.fill, style.dpr, st.top, size)),
                );
            }
            snaps.take(&st);
            // A resize or move since the size and top above draws again
            // with the new ones.
            st.dirty = (st.size, st.top) != (want, top);
            *inflight = st.take_pending();
            (style, st.style_gen, st.since.take())
        };
        let t2 = Instant::now();
        if glyphs.as_ref().is_none_or(|g| g.generation != generation) {
            glyphs = Some(Glyphs::new(&device, &style, generation, max_dim, gohu)?);
        }
        let g = glyphs.as_mut().expect("glyphs made above");
        g.next_frame();
        let missed = build(
            &snaps, &style, size, top, g, &device, &queue, &mut insts, &mut spans,
        );
        let n = insts.len();
        let glyph_count = g.mono.slots.len() + g.color.slots.len();
        let view = frame.texture.create_view(&Default::default());
        pipe.draw(&device, &queue, &view, size, style.page, g, &insts, &spans);
        let suboptimal = frame.suboptimal;
        // A look at the window with this frame: read it back first.
        let readback = (copy_src && !mute && !areas.is_empty() && watch.look_due(Instant::now()))
            .then(|| read_back(&device, &queue, &frame.texture, size));
        if mute {
            // RSZ_GPU_MUTE: drawn, never shown.
            drop(frame);
        } else {
            frame.present();
        }
        check(errors)?;
        if !mute && let Some(took) = watch.presented(Instant::now()) {
            log::info!(
                "gpu painter: first frame on screen after {} ms",
                took.as_millis()
            );
        }
        if suboptimal {
            configured = (0, 0);
        }
        let t3 = Instant::now();
        let frames = inflight.len();
        crate::report(std::mem::take(inflight));
        if let Some(rb) = readback {
            look(sh, &device, rb, format, &looker, &areas, &mut watch)?;
        } else if copy_src && watch.look_due(Instant::now()) {
            // Nothing placed on the surface to look at: ask again later.
            watch.looked(Instant::now(), Look::Unknown)?;
        }
        if crate::tracing() {
            let ms = |a: Instant, b: Instant| (b - a).as_secs_f64() * 1000.0;
            crate::trace(format_args!(
                "{:.1} frame acquire={:.2} copy={:.2} build+present={:.2} report={:.2} insts={n} glyphs={glyph_count} missed={missed} frames={frames} age={:.2}",
                crate::now_ms(),
                ms(t0, t1),
                ms(t1, t2),
                ms(t2, t3),
                ms(t3, Instant::now()),
                since.map_or(-1.0, |s| ms(s, t3)),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(s: &mut Slots<u32>, keys: std::ops::Range<u32>) {
        for k in keys {
            assert!(matches!(s.get(k), Got::New(_)), "key {k}");
        }
    }

    #[test]
    fn slots_hit_what_they_hold() {
        let mut s = Slots::new(4);
        let Got::New(a) = s.get(10) else { panic!() };
        assert_eq!(s.get(10), Got::Hit(a));
        let Got::New(b) = s.get(11) else { panic!() };
        assert_ne!(a, b);
    }

    #[test]
    fn slots_evict_the_least_recently_used() {
        let mut s = Slots::new(8);
        fill(&mut s, 0..8);
        // Frame 2 uses keys 4..8 again; 0..4 are older.
        s.next_frame();
        for k in 4..8 {
            assert!(matches!(s.get(k), Got::Hit(_)));
        }
        s.next_frame();
        // Full: a quarter (2) of the oldest go, the newest stay.
        assert!(matches!(s.get(100), Got::New(_)));
        assert_eq!(s.len(), 7);
        for k in 4..8 {
            assert!(matches!(s.get(k), Got::Hit(_)), "key {k} was evicted");
        }
        let held = (0..4).filter(|k| s.map.contains_key(k)).count();
        assert_eq!(held, 2);
        // The freed slot is reused without another eviction.
        assert!(matches!(s.get(101), Got::New(_)));
        assert_eq!(s.len(), 8);
    }

    #[test]
    fn slots_never_evict_what_this_frame_uses() {
        let mut s = Slots::new(4);
        fill(&mut s, 0..4);
        assert_eq!(s.get(9), Got::Full);
        // Nothing was lost by the miss.
        for k in 0..4 {
            assert!(matches!(s.get(k), Got::Hit(_)));
        }
        // Grown, it goes on, and earlier slots keep their numbers.
        let before: Vec<u32> = (0..4).map(|k| s.map[&k]).collect();
        s.grow(8);
        fill(&mut s, 9..13);
        assert_eq!(s.get(13), Got::Full);
        let after: Vec<u32> = (0..4).map(|k| s.map[&k]).collect();
        assert_eq!(before, after);
    }

    #[test]
    fn slots_only_evict_slots_unused_this_frame() {
        let mut s = Slots::new(4);
        fill(&mut s, 0..4);
        s.next_frame();
        // This frame touches 0, 1 and 2; only 3 may go.
        for k in 0..3 {
            s.get(k);
        }
        assert!(matches!(s.get(50), Got::New(_)));
        assert!(!s.map.contains_key(&3));
        assert_eq!(s.get(51), Got::Full);
    }

    #[test]
    fn atlas_fits_the_device() {
        // A normal cell at 2x: the usual shape.
        let (slot, pairs, rows, max_rows) = atlas_shape((16, 34), 16384);
        assert_eq!((slot, pairs, rows), ((16, 34), PAIRS, START_ROWS));
        assert!(max_rows * 2 * pairs <= SOLID);
        assert!(max_rows * slot.1 <= 16384);
        // A huge font: fewer pairs and rows, never past the limit.
        let (slot, pairs, rows, max_rows) = atlas_shape((300, 600), 8192);
        assert!(2 * pairs * slot.0 <= 8192);
        assert!(rows * slot.1 <= 8192 && max_rows * slot.1 <= 8192);
        assert!(rows >= 1 && pairs >= 1);
        // A cell bigger than the limit is clamped, not refused.
        let (slot, pairs, _, max_rows) = atlas_shape((9000, 20000), 8192);
        assert!(2 * pairs * slot.0 <= 8192 && max_rows * slot.1 <= 8192);
        // Every index stays below SOLID at the most rows.
        let (_, pairs, _, max_rows) = atlas_shape((1, 1), 16384);
        let last = (max_rows - 1) * 2 * pairs + 2 * (pairs - 1);
        assert!(last + 1 < SOLID);
    }

    #[test]
    fn the_surface_never_passes_the_limit() {
        assert_eq!(surface_size((9000, 3000), 8192), (8192, 3000));
        assert_eq!(surface_size((20000, 20000), 16384), (16384, 16384));
        assert_eq!(surface_size((800, 600), 16384), (800, 600));
    }

    #[test]
    fn an_outdated_surface_is_reconfigured_at_once_then_backs_off() {
        let mut r = Retry::default();
        assert_eq!(
            r.failed(Acquire::Outdated),
            Next::Retry {
                reconfigure: true,
                release: false,
                after: Duration::ZERO
            }
        );
        assert_eq!(
            r.failed(Acquire::Lost),
            Next::Retry {
                reconfigure: true,
                release: true,
                after: Duration::from_millis(4)
            }
        );
        let Next::Retry { after, .. } = r.failed(Acquire::Other) else {
            panic!()
        };
        assert_eq!(after, Duration::from_millis(8));
        // Success starts over.
        r.ok();
        assert!(matches!(
            r.failed(Acquire::Outdated),
            Next::Retry { release: false, .. }
        ));
    }

    #[test]
    fn refusals_in_a_row_fail_the_painter() {
        let mut r = Retry::default();
        let mut total = Duration::ZERO;
        for _ in 0..MAX_STREAK {
            match r.failed(Acquire::Lost) {
                Next::Retry { after, .. } => total += after,
                Next::Fail(why) => panic!("failed early: {why}"),
            }
        }
        assert!(matches!(r.failed(Acquire::Lost), Next::Fail(_)));
        // Giving up takes well under a second of backoff.
        assert!(total < Duration::from_secs(1), "{total:?}");
    }

    #[test]
    fn timeouts_release_frames_and_never_fail() {
        let mut r = Retry::default();
        for i in 0..1000 {
            match r.failed(Acquire::Timeout) {
                Next::Retry {
                    reconfigure,
                    release,
                    after,
                } => {
                    assert!(!reconfigure && release, "timeout {i}");
                    assert!(after > Duration::ZERO && after <= Duration::from_millis(250));
                }
                Next::Fail(why) => panic!("timeout {i} failed: {why}"),
            }
        }
    }

    #[test]
    fn out_of_memory_fails_at_once() {
        assert!(matches!(
            Retry::default().failed(Acquire::OutOfMemory),
            Next::Fail(_)
        ));
    }

    // Headless pixel tests: the real build() and Pipe::draw into an
    // offscreen texture, read back. Metal and Direct3D 12 need no window; with no adapter
    // (a CI box without a GPU) they skip.
    mod pixels {
        use super::*;
        use rsz_term::frame as f;

        const VOID: [u8; 4] = [0x55, 0x10, 0x10, 255];
        const PAGE: [u8; 4] = [0x99, 0x10, 0x10, 255];
        /// Inks have red F0, cell backgrounds red 20: a pixel's red says
        /// which it is; anything else is a seam (void, page) or a blend.
        const FG_R: u32 = 0xF0;
        const BG_R: u32 = 0x20;

        fn gpu() -> Option<(wgpu::Device, wgpu::Queue)> {
            let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
                backends: platform::BACKENDS,
                ..Default::default()
            });
            let adapter =
                pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    compatible_surface: None,
                    force_fallback_adapter: false,
                }))
                .ok()?;
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("rsz-gpu test"),
                required_limits: adapter.limits(),
                ..Default::default()
            }))
            .ok()
        }

        fn gohu() -> Vec<u8> {
            std::fs::read(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../ui/view/fonts/GohuFontuni14NerdFontMono-Regular.ttf"
            ))
            .expect("bundled font")
        }

        fn style(cw: f32, ch: f32, dpr: f32) -> Style {
            Style {
                void: VOID,
                page: PAGE,
                selection: [0, 0, 255, 80],
                cursor_fill: [0x30, 0xc0, 0x90, 255],
                cursor: [0x30, 0xc0, 0x90, 255],
                px: 14.0,
                cw,
                ch,
                base: (ch * 0.75).round(),
                dpr,
                face: None,
            }
        }

        /// A cluster: row, column, width and code points.
        type Cluster = (u16, u16, u8, Vec<u32>);

        fn grid(rows: &[Vec<f::CellOut>], clusters: &[Cluster]) -> Grid {
            let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0) as u16;
            let mut b = Vec::new();
            f::encode_header(
                &mut b,
                &f::FrameHeader {
                    full: true,
                    cols,
                    rows: rows.len() as u16,
                    cursor_x: 0,
                    cursor_y: 0,
                    cursor_shape: 0,
                    modes: 0,
                    display_offset: 0,
                    history: 0,
                    seq: 1,
                    nrows: rows.len() as u16,
                },
            );
            for (y, r) in rows.iter().enumerate() {
                f::encode_row(&mut b, y as u16, 0, r);
            }
            let mut table = Vec::new();
            for (y, col, w, cps) in clusters {
                f::encode_cluster(&mut table, *y, *col, *w, cps);
            }
            f::finish_clusters(&mut b, 0, clusters.len() as u16, &table);
            let mut g = Grid::default();
            g.apply(&b).expect("test frame");
            g
        }

        fn ink(c: char, x: usize, y: usize, bg: bool) -> f::CellOut {
            let v = |i: usize| ((i * 37) % 200) as u32 + 20;
            f::CellOut {
                cp: c as u32,
                fg: (FG_R << 16) | (v(x) << 8) | v(y + 3),
                bg: if bg {
                    (BG_R << 16) | (v(x + 5) << 8) | v(y + 1)
                } else {
                    f::DEFAULT_BG
                },
                attrs: 0,
            }
        }

        /// Draw rows at cells (css) with the style; the pixels (RGBA rows)
        /// and the size, or None with no GPU.
        fn render(
            st: &Style,
            cells: [f32; 2],
            rows: &[Vec<f::CellOut>],
        ) -> Option<(Vec<u8>, u32, u32)> {
            render_with(st, cells, rows, &[])
        }

        fn render_with(
            st: &Style,
            cells: [f32; 2],
            rows: &[Vec<f::CellOut>],
            clusters: &[Cluster],
        ) -> Option<(Vec<u8>, u32, u32)> {
            render_scene(
                st,
                &Scene {
                    cells,
                    rows,
                    clusters,
                    ..Scene::default()
                },
            )
        }

        /// One pane to draw: its cells, the cursor (column, row, shape),
        /// whether it has the focus, its rounded frame (a CSS radius and
        /// border width; 0: square, the frame and fill the whole surface)
        /// and the glyphs' pad (None: the painter's own).
        #[derive(Default)]
        struct Scene<'a> {
            cells: [f32; 2],
            rows: &'a [Vec<f::CellOut>],
            clusters: &'a [Cluster],
            cursor: (u16, u16, u8),
            unfocused: bool,
            radius: f32,
            border: f32,
            pad: Option<u32>,
        }

        fn render_scene(st: &Style, sc: &Scene) -> Option<(Vec<u8>, u32, u32)> {
            let Some((device, queue)) = gpu() else {
                eprintln!("no GPU adapter: skipping the pixel test");
                return None;
            };
            let cells = sc.cells;
            let mut g = grid(sc.rows, sc.clusters);
            g.cursor = sc.cursor;
            let w = ((cells[0] + g.cols as f32 * st.cw) * st.dpr).ceil() as u32 + 8;
            let h = ((cells[1] + g.rows as f32 * st.ch) * st.dpr).ceil() as u32 + 8;
            let (cw, chh) = (w as f32 / st.dpr, h as f32 / st.dpr);
            let b = sc.border;
            let mut snaps = Snaps::default();
            snaps.by_id.insert(
                1,
                Snap {
                    place: Place {
                        id: 1,
                        // The body inside the border, as the page's is.
                        fill: [b, b, cw - 2.0 * b, chh - 2.0 * b],
                        cells,
                        frame: [0.0, 0.0, cw, chh],
                        radius: sc.radius,
                        border: b,
                        focused: !sc.unfocused,
                    },
                    ticket: 1,
                    grid: g,
                },
            );
            snaps.order.push(1);
            let format = wgpu::TextureFormat::Rgba8Unorm;
            let max_dim = device.limits().max_texture_dimension_2d;
            let mut glyphs = Glyphs::new(&device, st, 1, max_dim, &gohu()).unwrap();
            if let Some(pad) = sc.pad {
                glyphs.cell.pad = pad;
            }
            glyphs.next_frame();
            let (mut insts, mut spans) = (Vec::new(), Vec::new());
            let missed = build(
                &snaps,
                st,
                (w, h),
                0.0,
                &mut glyphs,
                &device,
                &queue,
                &mut insts,
                &mut spans,
            );
            assert_eq!(missed, 0);
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = tex.create_view(&Default::default());
            let mut pipe = Pipe::new(&device, format);
            pipe.draw(
                &device,
                &queue,
                &view,
                (w, h),
                st.page,
                &glyphs,
                &insts,
                &spans,
            );
            let row = (4 * w).div_ceil(256) * 256;
            let buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: (row * h) as u64,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut enc = device.create_command_encoder(&Default::default());
            enc.copy_texture_to_buffer(
                tex.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buf,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(row),
                        rows_per_image: Some(h),
                    },
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
            queue.submit(Some(enc.finish()));
            buf.slice(..)
                .map_async(wgpu::MapMode::Read, |r| r.expect("map"));
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                })
                .expect("poll");
            let data = buf.slice(..).get_mapped_range();
            let mut px = Vec::with_capacity((4 * w * h) as usize);
            for y in 0..h {
                let s = (y * row) as usize;
                px.extend_from_slice(&data[s..s + 4 * w as usize]);
            }
            Some((px, w, h))
        }

        fn red(px: &[u8], w: u32, x: u32, y: u32) -> u32 {
            px[((y * w + x) * 4) as usize] as u32
        }

        #[test]
        fn cells_join_without_seams() {
            let st = style(7.3, 15.3, 2.0);
            let cells = [3.0, 2.0];
            let cols = 20;
            let mut rows: Vec<Vec<f::CellOut>> = (0..4)
                .map(|y| (0..cols).map(|x| ink('▀', x, y, true)).collect())
                .collect();
            rows.push((0..cols).map(|x| ink('█', x, 4, false)).collect());
            rows.push((0..cols).map(|x| ink('─', x, 5, true)).collect());
            let Some((px, w, _)) = render(&st, cells, &rows) else {
                return;
            };
            let d = st.dpr;
            let (cw, ch) = (st.cw * d, st.ch * d);
            let (ox, oy) = ((cells[0] * d).round(), (cells[1] * d).round());
            let edge_x = |i: usize| (ox + i as f32 * cw).round() as u32;
            let edge_y = |i: usize| (oy + i as f32 * ch).round() as u32;
            let (x0, x1) = (edge_x(0), edge_x(cols));
            let mut bad = Vec::new();
            for y in 0..4 {
                let (t, b) = (edge_y(y), edge_y(y + 1));
                let mid = t + (b - t) / 2;
                for py in t..b {
                    let want = if py < mid { FG_R } else { BG_R };
                    for x in x0..x1 {
                        let r = red(&px, w, x, py);
                        if r != want {
                            bad.push(format!("▀ row {y}: ({x},{py}) red {r:#x} want {want:#x}"));
                        }
                    }
                }
            }
            for py in edge_y(4)..edge_y(5) {
                for x in x0..x1 {
                    let r = red(&px, w, x, py);
                    if r != FG_R {
                        bad.push(format!("█ row: ({x},{py}) red {r:#x}"));
                    }
                }
            }
            // ─: some pixel row is ink the whole width, and nothing is
            // void, page or a blend.
            let (t, b) = (edge_y(5), edge_y(6));
            let mut solid = false;
            for py in t..b {
                let rs: Vec<u32> = (x0..x1).map(|x| red(&px, w, x, py)).collect();
                solid |= rs.iter().all(|&r| r == FG_R);
                for (i, r) in rs.iter().enumerate() {
                    if *r != FG_R && *r != BG_R {
                        bad.push(format!("─ row: ({},{py}) red {r:#x}", x0 + i as u32));
                    }
                }
            }
            if !solid {
                bad.push("─ row: no pixel row is ink edge to edge".into());
            }
            let count = |k: &str| bad.iter().filter(|b| b.starts_with(k)).count();
            assert!(
                bad.is_empty(),
                "{} bad pixels (▀ {}, █ {}, ─ {}), first: {:#?}",
                bad.len(),
                count("▀"),
                count("█"),
                count("─"),
                &bad[..bad.len().min(12)]
            );
        }

        // Visual proofs: the sample sheet in each face. With RSZ_GPU_PROOF
        // naming a directory, each sheet is also written there as a PNG.

        const P_VOID: [u8; 4] = [0x1e, 0x1e, 0x24, 255];
        const P_FG: u32 = 0xc8c8c8;

        /// A row being built: its cells and its clusters.
        struct Row {
            y: u16,
            cells: Vec<f::CellOut>,
            clusters: Vec<Cluster>,
        }

        impl Row {
            fn new(y: u16) -> Row {
                Row {
                    y,
                    cells: Vec::new(),
                    clusters: Vec::new(),
                }
            }

            fn cell(cp: u32, attrs: u16) -> f::CellOut {
                f::CellOut {
                    cp,
                    fg: P_FG,
                    bg: f::DEFAULT_BG,
                    attrs,
                }
            }

            /// Narrow characters.
            fn text(mut self, s: &str, attrs: u16) -> Row {
                self.cells
                    .extend(s.chars().map(|c| Row::cell(c as u32, attrs)));
                self
            }

            /// Wide graphemes, a space after each: one code point is a wide
            /// cell, more is a cluster.
            fn wide(mut self, items: &[&str]) -> Row {
                for g in items {
                    let cps: Vec<u32> = g.chars().map(|c| c as u32).collect();
                    let col = self.cells.len() as u16;
                    if cps.len() > 1 {
                        self.clusters.push((self.y, col, 2, cps.clone()));
                    }
                    self.cells.push(Row::cell(cps[0], 0));
                    self.cells.push(Row::cell(0, 0));
                    self.cells.push(Row::cell(' ' as u32, 0));
                }
                self
            }

            /// Where each wide item's first cell is.
            fn wide_cols(start: usize, n: usize) -> Vec<usize> {
                (0..n).map(|i| start + 3 * i).collect()
            }
        }

        const EMOJI: &[&str] = &[
            "😀",
            "👍🏽",
            "👨\u{200d}👩\u{200d}👧",
            "🇯🇵",
            "❤\u{fe0f}",
            "1\u{fe0f}\u{20e3}",
            "🔥",
            "✅",
            "⚠\u{fe0f}",
        ];
        const SAMPLE: &str = "The quick brown fox 0123 {}[]<>=> fi";

        /// The page's cell for a face at 14 px (frame.js measureCell with
        /// Go's em ratios): cw, ch, base.
        fn page_cell(face: Option<&str>) -> (f32, f32, f32) {
            let px = 14.0f32;
            let (cw, em) = match face {
                None => {
                    use ab_glyph::Font;
                    let f = ab_glyph::FontVec::try_from_vec(gohu()).unwrap();
                    let upem = f.units_per_em().unwrap();
                    let adv = f.h_advance_unscaled(f.glyph_id('M')) * px / upem;
                    (adv.round(), (0.9448, 0.2109))
                }
                Some("Menlo") => (8.0, (0.9282, 0.2358)),
                Some("SF Mono") => (8.0, (0.9668, 0.2109)),
                Some("Consolas") => (8.0, (0.9199, 0.2510)),
                Some("Cascadia Mono") => (8.0, (0.9277, 0.2344)),
                Some(_) => (8.0, (0.8325, 0.3003)),
            };
            let asc = (em.0 * px).round();
            let desc = (em.1 * px).round();
            let ch = px.max(asc + desc + 1.0);
            (cw, ch, asc.min(ch - desc))
        }

        fn sheet_style(face: Option<&str>) -> Style {
            let (cw, ch, base) = page_cell(face);
            Style {
                void: P_VOID,
                page: P_VOID,
                selection: [0, 0, 255, 80],
                cursor_fill: [0xd0, 0xa0, 0x60, 255],
                cursor: [0xd0, 0xa0, 0x60, 255],
                px: 14.0,
                cw,
                ch,
                base,
                dpr: 2.0,
                face: face.map(Arc::from),
            }
        }

        /// Rows of the sheet: plain, bold, italic, bold italic, CJK, box
        /// drawing, emoji. The emoji row's index and its items' columns.
        fn sheet(label: &str) -> (Vec<Row>, usize, Vec<usize>) {
            use f::{A_BOLD as B, A_ITALIC as I};
            let rows = vec![
                // Every sample starts at column 10, so rows compare.
                Row::new(0).text(&format!("{:<9} {SAMPLE}", &label[..label.len().min(9)]), 0),
                Row::new(1).text(&format!("{:<9} {SAMPLE}", "bold"), B),
                Row::new(2).text(&format!("{:<9} {SAMPLE}", "italic"), I),
                Row::new(3).text(&format!("{:<9} {SAMPLE}", "bold ital"), B | I),
                Row::new(4)
                    .text("CJK       ", 0)
                    .wide(&["漢", "字", "か", "な", "한", "글"]),
                Row::new(5).text("box       ┌─┬─┐ ╭─╮ ░▒▓█ ▀▄ ├─┼─┤ ╰─╯ ━┃╋", 0),
                Row::new(6).text("emoji     ", 0).wide(EMOJI),
            ];
            (rows, 6, Row::wide_cols(10, EMOJI.len()))
        }

        fn proof_png(name: &str, px: &[u8], w: u32, h: u32) {
            let Some(dir) = std::env::var_os("RSZ_GPU_PROOF") else {
                return;
            };
            let dir = std::path::PathBuf::from(dir);
            std::fs::create_dir_all(&dir).expect("proof dir");
            let path = dir.join(format!("{name}.png"));
            let file = std::fs::File::create(&path).expect("proof file");
            let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header()
                .and_then(|mut wr| wr.write_image_data(px))
                .expect("png");
            eprintln!("proof: {}", path.display());
        }

        /// The pixels of cells [x0, x1) of row y, as RGB.
        fn cells_px(px: &[u8], w: u32, st: &Style, y: usize, x0: usize, x1: usize) -> Vec<[u8; 3]> {
            let d = st.dpr;
            let (cw, ch) = (st.cw * d, st.ch * d);
            let ex = |i: usize| (i as f32 * cw).round() as u32;
            let ey = |i: usize| (i as f32 * ch).round() as u32;
            let mut out = Vec::new();
            for py in ey(y)..ey(y + 1) {
                for x in ex(x0)..ex(x1) {
                    let i = ((py * w + x) * 4) as usize;
                    out.push([px[i], px[i + 1], px[i + 2]]);
                }
            }
            out
        }

        fn colourful(p: &[u8; 3]) -> bool {
            let (mx, mn) = (p.iter().max().unwrap(), p.iter().min().unwrap());
            mx - mn > 60
        }

        #[test]
        fn proof_sheets_in_each_face() {
            #[cfg(target_os = "macos")]
            let faces: &[(Option<&str>, &str)] = &[
                (None, "gohu"),
                (Some("Menlo"), "menlo"),
                (Some("SF Mono"), "sf-mono"),
                (Some("Courier New"), "courier-new"),
            ];
            #[cfg(windows)]
            let faces: &[(Option<&str>, &str)] = &[
                (None, "gohu"),
                (Some("Consolas"), "consolas"),
                (Some("Cascadia Mono"), "cascadia-mono"),
                (Some("Courier New"), "courier-new"),
            ];
            for (face, name) in faces {
                let st = sheet_style(*face);
                let (rows, emoji_row, emoji_cols) = sheet(name);
                let clusters: Vec<Cluster> = rows.iter().flat_map(|r| r.clusters.clone()).collect();
                let cells: Vec<Vec<f::CellOut>> = rows.into_iter().map(|r| r.cells).collect();
                let Some((px, w, h)) = render_with(&st, [0.0, 0.0], &cells, &clusters) else {
                    return;
                };
                proof_png(&format!("proof-{name}"), &px, w, h);
                let text0 = 10;
                let text1 = 10 + SAMPLE.chars().count();
                let plain = cells_px(&px, w, &st, 0, text0, text1);
                let bold = cells_px(&px, w, &st, 1, text0, text1);
                let italic = cells_px(&px, w, &st, 2, text0, text1);
                let lit = |v: &[[u8; 3]]| v.iter().filter(|p| p[0] > 0x80).count();
                assert!(lit(&plain) > 100, "{name}: the sample has no ink");
                assert_ne!(plain, italic, "{name}: italic is upright");
                assert!(lit(&bold) > lit(&plain), "{name}: bold is not heavier");
                // Text is grey: no colour anywhere off the emoji row.
                for (y, r) in cells.iter().enumerate().take(emoji_row) {
                    let row = cells_px(&px, w, &st, y, 0, r.len());
                    let c = row.iter().filter(|p| colourful(p)).count();
                    assert_eq!(c, 0, "{name}: row {y} has {c} colour pixels");
                }
                for (e, &col) in EMOJI.iter().zip(&emoji_cols) {
                    let cell = cells_px(&px, w, &st, emoji_row, col, col + 2);
                    // Windows has no flag glyphs: Segoe UI Emoji draws a
                    // flag's two letters, in grey, and so does the page in
                    // WebView2. They are drawn, and that is all to check.
                    if cfg!(windows) && *e == "🇯🇵" {
                        let ink = cell
                            .iter()
                            .filter(|p| p.iter().zip(P_VOID).any(|(&a, b)| a.abs_diff(b) > 30))
                            .count();
                        assert!(ink > 50, "{name}: {e} has {ink} inked pixels");
                        continue;
                    }
                    let colour: Vec<&[u8; 3]> = cell.iter().filter(|p| colourful(p)).collect();
                    // The family is mostly grey: ink, and some colour.
                    let ink = cell
                        .iter()
                        .filter(|p| p.iter().zip(P_VOID).any(|(&a, b)| a.abs_diff(b) > 30))
                        .count();
                    assert!(ink > 150, "{name}: {e} has {ink} inked pixels");
                    assert!(
                        colour.len() > 10,
                        "{name}: {e} has {} colour pixels",
                        colour.len()
                    );
                    let mean = |i: usize| {
                        colour.iter().map(|p| p[i] as u32).sum::<u32>() / colour.len() as u32
                    };
                    let (r, g, b) = (mean(0), mean(1), mean(2));
                    match *e {
                        // Red: the colour is right way round (not BGR).
                        "❤\u{fe0f}" | "🔥" => {
                            assert!(r > g + 40 && r > b + 40, "{name}: {e} mean {r},{g},{b}")
                        }
                        "✅" => assert!(g > r && g > b, "{name}: {e} mean {r},{g},{b}"),
                        "🇯🇵" => {
                            let white = cell.iter().filter(|p| p.iter().all(|&v| v > 220)).count();
                            assert!(white > 40, "{name}: {e} has {white} white pixels");
                            assert!(r > g + 40, "{name}: {e} mean {r},{g},{b}");
                        }
                        _ => {}
                    }
                }
            }
        }

        /// The pixel at (x, y), RGBA.
        fn at(px: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
            let i = ((y * w + x) * 4) as usize;
            [px[i], px[i + 1], px[i + 2], px[i + 3]]
        }

        fn near(a: [u8; 4], b: [u8; 4]) -> bool {
            (0..3).all(|i| a[i].abs_diff(b[i]) <= 1)
        }

        /// Pictures one above another on a dark strip, for a proof sheet.
        fn stack(parts: &[(Vec<u8>, u32, u32)]) -> (Vec<u8>, u32, u32) {
            let gap = 12;
            let w = parts.iter().map(|p| p.1).max().unwrap_or(1);
            let h = parts.iter().map(|p| p.2 + gap).sum::<u32>() + gap;
            let mut out = [0x10u8, 0x10, 0x14, 255].repeat((w * h) as usize);
            let mut y0 = gap;
            for (px, pw, ph) in parts {
                for y in 0..*ph {
                    let s = (y * pw * 4) as usize;
                    let d = (((y0 + y) * w) * 4) as usize;
                    out[d..d + (pw * 4) as usize].copy_from_slice(&px[s..s + (pw * 4) as usize]);
                }
                y0 += ph + gap;
            }
            (out, w, h)
        }

        /// A picture scaled up k times, pixel for pixel.
        fn zoom(px: &[u8], w: u32, h: u32, k: u32) -> (Vec<u8>, u32, u32) {
            let mut out = Vec::with_capacity((4 * w * h * k * k) as usize);
            for y in 0..h * k {
                for x in 0..w * k {
                    out.extend_from_slice(&at(px, w, x / k, y / k));
                }
            }
            (out, w * k, h * k)
        }

        /// What the page showed before over the native cells: its cursor
        /// drawn plain (--term-cursor at opacity .6, no blend), as the
        /// html.gpu rule did, over the rect x, y, w, h.
        fn plain_cursor(px: &mut [u8], w: u32, rect: (u32, u32, u32, u32), c: [u8; 4]) {
            let (x0, y0, rw, rh) = rect;
            for y in y0..y0 + rh {
                for x in x0..x0 + rw {
                    let i = ((y * w + x) * 4) as usize;
                    for k in 0..3 {
                        px[i + k] = (0.4 * px[i + k] as f32 + 0.6 * c[k] as f32).round() as u8;
                    }
                }
            }
        }

        /// A cell of the cursor rows: ch on bg (DEFAULT_BG: the void),
        /// maybe selected.
        fn cur_cell(ch: char, fg: u32, bg: u32, selected: bool) -> f::CellOut {
            f::CellOut {
                cp: ch as u32,
                fg,
                bg,
                attrs: if selected { f::A_SELECTED } else { 0 },
            }
        }

        #[test]
        fn the_cursor_is_blended_as_the_page_blends_it() {
            let st = style(8.0, 16.0, 2.0);
            let (fg, bg) = (0xF0_C0_30u32, 0x20_40_A0u32);
            // █ in fg; a blank on bg; a blank on the void; a selected blank.
            let rows = vec![vec![
                cur_cell('█', fg, f::DEFAULT_BG, false),
                cur_cell(' ', fg, bg, false),
                cur_cell(' ', fg, f::DEFAULT_BG, false),
                cur_cell(' ', fg, f::DEFAULT_BG, true),
                cur_cell(' ', fg, f::DEFAULT_BG, false),
            ]];
            let opaque = |v: u32| rgb(v).to_le_bytes();
            let mut void = st.void;
            void[3] = 255;
            let under = [opaque(fg), opaque(bg), void, over(void, st.selection)];
            let scene = |cursor, unfocused| Scene {
                rows: &rows,
                cursor,
                unfocused,
                ..Scene::default()
            };
            let Some((plain, w, _)) = render_scene(&st, &scene((0, 0, 0), false)) else {
                return;
            };
            let (cw, ch) = (16u32, 32u32);
            let mut bad = Vec::new();
            for (x, want_under) in under.iter().enumerate() {
                for (shape, unfocused) in [(1, false), (1, true), (2, false), (3, false)] {
                    let (px, _, _) =
                        render_scene(&st, &scene((x as u16, 0, shape), unfocused)).unwrap();
                    let k = if unfocused { CURSOR_DIM } else { CURSOR_ON };
                    let blended = difference(rgba(*want_under), st.cursor_fill, k).to_le_bytes();
                    for py in 0..ch {
                        for dx in 0..cw {
                            let px_x = x as u32 * cw + dx;
                            let inside = match shape {
                                2 => py >= ch - 4,
                                3 => dx < 4,
                                _ => true,
                            };
                            let got = at(&px, w, px_x, py);
                            let want = if inside {
                                blended
                            } else {
                                at(&plain, w, px_x, py)
                            };
                            if !near(got, want) {
                                bad.push(format!(
                                    "cell {x} shape {shape} unfocused {unfocused}: ({px_x},{py}) {got:?} want {want:?}"
                                ));
                            }
                        }
                    }
                    // Nothing outside the cursor's cell changes.
                    for px_x in (0..5 * cw).filter(|v| v / cw != x as u32) {
                        let (got, want) = (at(&px, w, px_x, ch / 2), at(&plain, w, px_x, ch / 2));
                        if got != want {
                            bad.push(format!("cell {x} shape {shape}: ({px_x}) outside changed"));
                        }
                    }
                }
                // Hollow: a 1px (2 device px) frame in the cursor colour at
                // .85 over the cell; the inside unchanged.
                let (px, _, _) = render_scene(&st, &scene((x as u16, 0, 4), false)).unwrap();
                let c = st.cursor;
                let framed = over(
                    *want_under,
                    [c[0], c[1], c[2], (255.0 * CURSOR_ON).round() as u8],
                );
                let x0 = x as u32 * cw;
                for (px_x, py, want) in [
                    (x0, ch / 2, framed),
                    (x0 + 1, ch / 2, framed),
                    (x0 + cw - 1, ch / 2, framed),
                    (x0 + cw / 2, 0, framed),
                    (x0 + cw / 2, ch - 1, framed),
                    (x0 + cw / 2, ch / 2, at(&plain, w, x0 + cw / 2, ch / 2)),
                ] {
                    let got = at(&px, w, px_x, py);
                    if !near(got, want) {
                        bad.push(format!(
                            "cell {x} hollow: ({px_x},{py}) {got:?} want {want:?}"
                        ));
                    }
                }
            }
            assert!(
                bad.is_empty(),
                "{} bad pixels, first: {:#?}",
                bad.len(),
                &bad[..bad.len().min(12)]
            );
        }

        #[test]
        fn a_glyph_under_the_cursor_is_inverted_with_its_cell() {
            // The page's difference blend inverts the letter with its cell:
            // its ink shows as |fill - fg|, not as the fill.
            let st = sheet_style(None);
            let rows = vec![Row::new(0).text("aHa", 0).cells];
            let Some((px, w, _)) = render_scene(
                &st,
                &Scene {
                    rows: &rows,
                    cursor: (1, 0, 1),
                    ..Scene::default()
                },
            ) else {
                return;
            };
            let fg = difference(rgb(P_FG), st.cursor_fill, CURSOR_ON).to_le_bytes();
            let bg = difference(rgba(P_VOID), st.cursor_fill, CURSOR_ON).to_le_bytes();
            let cell = cells_px(&px, w, &st, 0, 1, 2);
            let n = |c: [u8; 4]| {
                cell.iter()
                    .filter(|p| near([p[0], p[1], p[2], 255], c))
                    .count()
            };
            assert!(n(fg) > 30, "the H's ink is not inverted: {} pixels", n(fg));
            assert!(n(bg) > cell.len() / 2, "the cell is not inverted");
        }

        #[test]
        fn pane_corners_are_rounded_as_the_page_rounds_them() {
            let st = style(8.0, 16.0, 2.0);
            let rows = vec![vec![ink(' ', 0, 0, false); 8]; 3];
            let scene = |radius| Scene {
                rows: &rows,
                cells: [7.0, 5.0],
                radius,
                border: 1.0,
                ..Scene::default()
            };
            let Some((px, w, h)) = render_scene(&st, &scene(8.0)) else {
                return;
            };
            let void = VOID;
            // The body starts inside the 1px (2 device px) border; the
            // page's curve (radius 8, 16 device px) leaves its corner pixel
            // the page's colour, and the void starts on the curve.
            for (x, y) in [(2, 2), (w - 3, 2), (2, h - 3), (w - 3, h - 3)] {
                assert!(
                    near(at(&px, w, x, y), PAGE),
                    "corner ({x},{y}) is {:?}",
                    at(&px, w, x, y)
                );
            }
            for (x, y) in [
                (16, 16),
                (w - 17, 16),
                (16, h - 17),
                (w - 17, h - 17),
                (6, 30),
                (30, 6),
            ] {
                assert!(
                    near(at(&px, w, x, y), void),
                    "inside ({x},{y}) is {:?}",
                    at(&px, w, x, y)
                );
            }
            // Antialiased on the curve: some pixel there is between.
            let mixed = (0..16).any(|i| {
                let p = at(&px, w, i, i);
                p[0] != PAGE[0] && p[0] != void[0]
            });
            assert!(mixed, "the curve has no antialiased pixel");
            // Square (radius 0) as before: the void to the corner.
            let (sq, _, _) = render_scene(&st, &scene(0.0)).unwrap();
            assert!(near(at(&sq, w, 2, 2), void));
        }

        #[test]
        fn wide_box_characters_span_both_cells() {
            let st = style(8.0, 16.0, 2.0);
            let line = |c: char, x: usize, y: usize| ink(c, x, y, false);
            let fg = |c: &f::CellOut| c.fg;
            // ─ narrow, ─ wide (two cells), ─ narrow; │ and █ wide.
            let mut r0 = vec![
                line('─', 0, 0),
                line('─', 1, 0),
                line('\0', 2, 0),
                line('─', 3, 0),
            ];
            let colour = fg(&r0[0]);
            for c in &mut r0 {
                c.fg = colour;
            }
            let r1 = vec![
                line(' ', 0, 1),
                line('│', 1, 1),
                line('\0', 2, 1),
                line(' ', 3, 1),
            ];
            let r2 = vec![
                line(' ', 0, 2),
                line('█', 1, 2),
                line('\0', 2, 2),
                line(' ', 3, 2),
            ];
            let rows = vec![r0, r1, r2];
            let Some((px, w, _)) = render(&st, [0.0, 0.0], &rows) else {
                return;
            };
            let (cw, ch) = (16u32, 32u32);
            // ─: one ink row straight across all four cells, as thick in the
            // wide cell as in the narrow ones.
            let thick = |x: u32| (0..ch).filter(|&y| red(&px, w, x, y) == FG_R).count();
            assert!(
                (0..ch).any(|y| (0..4 * cw).all(|x| red(&px, w, x, y) == FG_R)),
                "─ is not one line across the wide cell"
            );
            let t = thick(cw / 2);
            for x in [cw + 1, 2 * cw - 1, 2 * cw + 1, 3 * cw - 1] {
                assert_eq!(thick(x), t, "─ at x {x} is not as thick as its neighbours");
            }
            // │: one stroke down the middle of the two cells (their shared
            // edge), top to bottom.
            let cols: Vec<u32> = (cw..3 * cw)
                .filter(|&x| (ch..2 * ch).all(|y| red(&px, w, x, y) == FG_R))
                .collect();
            assert!(!cols.is_empty(), "│ is not drawn top to bottom");
            let mid = cols.iter().sum::<u32>() as f32 / cols.len() as f32;
            assert!(
                (mid - 2.0 * cw as f32).abs() <= 1.0,
                "│ is centred at {mid}, not {}",
                2 * cw
            );
            // █: both cells, every pixel.
            for y in 2 * ch..3 * ch {
                for x in cw..3 * cw {
                    assert_eq!(red(&px, w, x, y), FG_R, "█ misses ({x},{y})");
                }
            }
        }

        /// The bearing sheet's style: the face at 20 px, where Menlo's
        /// (on Windows, Consolas's) italic tails reach past their cells'
        /// left edges.
        fn big_style(face: Option<&str>) -> Style {
            let mut st = sheet_style(face);
            let k = 20.0 / 14.0;
            st.px = 20.0;
            st.cw = (st.cw * k).round();
            st.ch = (st.ch * k).round();
            st.base = (st.base * k).round();
            st
        }

        /// A face whose italic tails reach left of their cells.
        const TAILS: &str = if cfg!(windows) { "Consolas" } else { "Menlo" };

        #[test]
        fn a_left_reaching_italic_is_not_cut() {
            use f::{A_BOLD as B, A_ITALIC as I};
            let st = big_style(Some(TAILS));
            // A blank, then the glyph: its ink in the blank cell is its tail.
            let cases = [('j', B | I), ('y', I), ('y', B | I), ('p', B | I)];
            let dw = |x: usize| (x as f32 * st.cw * st.dpr).round() as u32;
            for (c, attrs) in cases {
                let rows = vec![Row::new(0).text(&format!(" {c}"), attrs).cells];
                let scene = |pad| Scene {
                    rows: &rows,
                    pad,
                    ..Scene::default()
                };
                let Some((now, w, _)) = render_scene(&st, &scene(None)) else {
                    return;
                };
                let (before, _, _) = render_scene(&st, &scene(Some(0))).unwrap();
                let tail = inked(&now, w, &st, 0, 0, dw(1));
                assert!(tail > 0, "{c} ({attrs}): no ink left of its cell");
                assert_eq!(
                    inked(&before, w, &st, 0, 0, dw(1)),
                    0,
                    "{c} ({attrs}): drawn at pad 0 it is cut"
                );
                // The glyph itself is where it was: only the tail is new.
                assert_eq!(
                    cells_px(&now, w, &st, 0, 1, 2),
                    cells_px(&before, w, &st, 0, 1, 2),
                    "{c} ({attrs}): the glyph moved"
                );
            }
        }

        /// The look sheets (cursor, corners, wide box drawing, italic
        /// tails), each drawn as the painter draws it now and as it drew it
        /// before, written with RSZ_GPU_PROOF.
        #[test]
        fn proof_sheets_of_the_page_look() {
            use f::{A_BOLD as B, A_ITALIC as I};
            if gpu().is_none() {
                return;
            }
            // Cursor: every shape, on text, a coloured cell and a selection,
            // in a focused pane and another. Before: the page's plain cursor
            // over the native cells.
            let st = sheet_style(Some("Menlo"));
            let text = "$ echo \"Hello, world\"  ok  sel ";
            let mut cells = Row::new(0).text(text, 0).cells;
            for c in &mut cells[24..26] {
                c.bg = 0x2a6040;
            }
            for c in &mut cells[28..31] {
                c.attrs |= f::A_SELECTED;
            }
            let rows = vec![cells];
            let (cw, ch) = (
                (st.cw * st.dpr).round() as u32,
                (st.ch * st.dpr).round() as u32,
            );
            let cases: [(u16, u8, bool); 7] = [
                (8, 1, false),
                (8, 1, true),
                (8, 2, false),
                (8, 3, false),
                (8, 4, false),
                (24, 1, false),
                (29, 1, false),
            ];
            let (mut after, mut before) = (Vec::new(), Vec::new());
            for (x, shape, unfocused) in cases {
                let sc = Scene {
                    rows: &rows,
                    cursor: (x, 0, shape),
                    unfocused,
                    ..Scene::default()
                };
                after.push(render_scene(&st, &sc).unwrap());
                let (mut px, w, h) = render_scene(
                    &st,
                    &Scene {
                        cursor: (0, 0, 0),
                        ..sc
                    },
                )
                .unwrap();
                let x0 = x as u32 * cw;
                let rects: Vec<(u32, u32, u32, u32)> = match shape {
                    2 => vec![(x0, ch - 4, cw, 4)],
                    3 => vec![(x0, 0, 4, ch)],
                    4 => vec![
                        (x0, 0, cw, 2),
                        (x0, ch - 2, cw, 2),
                        (x0, 2, 2, ch - 4),
                        (x0 + cw - 2, 2, 2, ch - 4),
                    ],
                    _ => vec![(x0, 0, cw, ch)],
                };
                for r in rects {
                    plain_cursor(&mut px, w, r, st.cursor);
                }
                before.push((px, w, h));
            }
            let (px, w, h) = stack(&after);
            proof_png("look-cursor-after", &px, w, h);
            let (px, w, h) = stack(&before);
            proof_png("look-cursor-before", &px, w, h);

            // Corners: a pane rounded at 8 CSS px with a 1px border, its
            // four corners zoomed 6 times. Before: square.
            let rows = vec![vec![Row::cell(' ' as u32, 0); 12]; 3];
            for (name, radius) in [("after", 8.0), ("before", 0.0)] {
                let mut st = sheet_style(None);
                st.page = [0x3a, 0x3a, 0x48, 255];
                let (px, w, h) = render_scene(
                    &st,
                    &Scene {
                        rows: &rows,
                        cells: [7.0, 5.0],
                        radius,
                        border: 1.0,
                        ..Scene::default()
                    },
                )
                .unwrap();
                let n = 28;
                let mut parts = Vec::new();
                for (x0, y0) in [(0, 0), (w - n, 0), (0, h - n), (w - n, h - n)] {
                    let mut crop = Vec::new();
                    for y in y0..y0 + n {
                        for x in x0..x0 + n {
                            crop.extend_from_slice(&at(&px, w, x, y));
                        }
                    }
                    parts.push(zoom(&crop, n, n, 6));
                }
                let (px, w, h) = stack(&[(px, w, h), stack(&parts[..2]), stack(&parts[2..])]);
                proof_png(&format!("look-corners-{name}"), &px, w, h);
            }

            // Wide box drawing: wide cells between narrow ones (Gohu).
            let st = sheet_style(None);
            let narrow = |s: &str| Row::new(0).text(s, 0).cells;
            let wide = |c: char| vec![Row::cell(c as u32, 0), Row::cell(0, 0)];
            let mk = |parts: Vec<Vec<f::CellOut>>| parts.concat();
            let rows = vec![
                mk(vec![
                    narrow("wide ─  ──"),
                    wide('─'),
                    narrow("──"),
                    wide('━'),
                    narrow("──"),
                    wide('═'),
                    narrow("═"),
                ]),
                mk(vec![
                    narrow("wide │  "),
                    wide('│'),
                    narrow(" "),
                    wide('┃'),
                    narrow(" "),
                    wide('║'),
                    narrow(" "),
                    wide('┼'),
                    narrow(" "),
                    wide('╋'),
                ]),
                mk(vec![
                    narrow("corners "),
                    wide('╭'),
                    wide('─'),
                    wide('╮'),
                    narrow(" "),
                    wide('┌'),
                    wide('┐'),
                ]),
                mk(vec![
                    narrow("        "),
                    wide('╰'),
                    wide('─'),
                    wide('╯'),
                    narrow(" "),
                    wide('└'),
                    wide('┘'),
                ]),
                mk(vec![
                    narrow("blocks  "),
                    wide('█'),
                    wide('▀'),
                    wide('▄'),
                    wide('░'),
                    wide('▒'),
                    wide('▓'),
                ]),
                narrow("narrow  ╭─╮ ┌┐ █▀▄░▒▓"),
            ];
            let (px, w, h) = render(&st, [0.0, 0.0], &rows).unwrap();
            let (px, w, h) = zoom(&px, w, h, 2);
            proof_png("look-wide-box-after", &px, w, h);

            // Italic tails: Menlo at 20 px, each letter after a blank.
            let mut parts = (Vec::new(), Vec::new());
            for face in [Some("Menlo"), Some("Monaco"), None] {
                let st = big_style(face);
                let rows = vec![
                    Row::new(0).text(" j f y p g  j f y p g", I).cells,
                    Row::new(1).text(" j f y p g  j f y p g", B | I).cells,
                ];
                let sc = |pad| Scene {
                    rows: &rows,
                    pad,
                    ..Scene::default()
                };
                let (px, w, h) = render_scene(&st, &sc(None)).unwrap();
                parts.0.push(zoom(&px, w, h, 2));
                let (px, w, h) = render_scene(&st, &sc(Some(0))).unwrap();
                parts.1.push(zoom(&px, w, h, 2));
            }
            let (px, w, h) = stack(&parts.0);
            proof_png("look-italic-tails-after", &px, w, h);
            let (px, w, h) = stack(&parts.1);
            proof_png("look-italic-tails-before", &px, w, h);
        }

        #[test]
        fn the_pad_leaves_the_right_overhang_whole() {
            // The pad takes room from the right of a narrow glyph's pair:
            // what an italic's top or a bold strike draws over the next
            // cell must still be there (as drawn with no pad).
            use f::{A_BOLD as B, A_ITALIC as I};
            #[cfg(target_os = "macos")]
            let faces = [None, Some("Menlo"), Some("Monaco"), Some("SF Mono")];
            // Windows: Lucida Console has no italic face (made by
            // DirectWrite, as Monaco's is by shearing on the Mac).
            #[cfg(windows)]
            let faces = [
                None,
                Some("Consolas"),
                Some("Cascadia Mono"),
                Some("Lucida Console"),
                Some("Courier New"),
            ];
            for face in faces {
                for st in [sheet_style(face), big_style(face)] {
                    for attrs in [I, B | I, B] {
                        let rows = vec![Row::new(0).text("f W / @ M  ", attrs).cells];
                        let scene = |pad| Scene {
                            rows: &rows,
                            pad,
                            ..Scene::default()
                        };
                        let Some((now, w, _)) = render_scene(&st, &scene(None)) else {
                            return;
                        };
                        let (before, _, _) = render_scene(&st, &scene(Some(0))).unwrap();
                        // Every pixel the overhang inked with no pad is
                        // inked alike now (the next glyph's tail may add
                        // more: that is the pad's point).
                        for x in [1, 3, 5, 7, 9] {
                            let now = cells_px(&now, w, &st, 0, x, x + 1);
                            let before = cells_px(&before, w, &st, 0, x, x + 1);
                            let lost = now
                                .iter()
                                .zip(&before)
                                .filter(|(n, b)| b[..] != P_VOID[..3] && n != b)
                                .count();
                            let ink = before.iter().filter(|b| b[..] != P_VOID[..3]).count();
                            assert_eq!(
                                lost, 0,
                                "{face:?} {attrs} px {}: {lost} of {ink} overhang pixels in cell {x} changed",
                                st.px
                            );
                        }
                    }
                }
            }
        }

        /// Ink pixels of row y in device columns [x0, x1): not the void.
        fn inked(px: &[u8], w: u32, st: &Style, y: usize, x0: u32, x1: u32) -> usize {
            let ch = st.ch * st.dpr;
            let (t, b) = (
                (y as f32 * ch).round() as u32,
                ((y + 1) as f32 * ch).round() as u32,
            );
            let mut n = 0;
            for py in t..b {
                for x in x0..x1 {
                    let i = ((py * w + x) * 4) as usize;
                    if (0..3).any(|k| px[i + k].abs_diff(P_VOID[k]) > 8) {
                        n += 1;
                    }
                }
            }
            n
        }

        #[test]
        fn the_colour_atlas_grows_then_evicts() {
            let Some((device, queue)) = gpu() else {
                return;
            };
            let st = sheet_style(None);
            // A small device limit: 8 pairs a row, 7 rows at most; the
            // colour atlas starts with START_COLOR_ROWS of them.
            let mut g = Glyphs::new(&device, &st, 1, 256, &gohu()).unwrap();
            let cap = g.color.pairs * g.color.max_rows;
            assert_eq!(g.color.rows, START_COLOR_ROWS);
            let faces: Vec<String> = (0x1f600u32..0x1f650)
                .map(|c| char::from_u32(c).unwrap().to_string())
                .collect();
            let draw = |g: &mut Glyphs, set: &[String]| {
                g.next_frame();
                set.iter()
                    .map(|s| g.get(Text::Cluster(s), 0, true, &device, &queue))
                    .collect::<Vec<_>>()
            };
            // More than it starts with: it grows, every one in colour.
            let v0 = g.color.version;
            let got = draw(&mut g, &faces[..40]);
            assert!(got.iter().all(|i| i.is_some_and(|i| i & COLOR != 0)));
            assert!(g.color.rows > START_COLOR_ROWS && g.color.version != v0);
            // Another 40 next frame: past its most, so the first ones go.
            let got = draw(&mut g, &faces[40..80]);
            assert!(got.iter().all(|i| i.is_some()));
            assert!(g.color.slots.len() as u32 <= cap);
            // One frame needing more than it can ever hold misses some.
            let many: Vec<String> = (0..cap as usize + 1)
                .map(|i| faces[i % 80].clone() + "\u{fe0f}")
                .collect();
            let got = draw(&mut g, &many);
            assert!(got.iter().any(|i| i.is_none()));
            // Text never landed in the colour atlas.
            g.next_frame();
            let a = g.get(Text::Char('a'), 0, false, &device, &queue).unwrap();
            assert_eq!(a & COLOR, 0);
        }
    }
}
