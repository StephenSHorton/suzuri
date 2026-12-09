//! The render thread: waits for a change, takes the next drawable, draws
//! every placed pane from its grid in one pass (one instanced draw per pane,
//! clipped to it), presents, then reports the frames it showed.

use crate::grid::Grid;
use crate::grid::{A_HIDDEN, A_SELECTED, A_STRIKE, A_UNDERLINE, DEFAULT_BG};
use crate::mac::Target;
use crate::{Place, Shared, State, Style};
use ab_glyph::{Font, FontVec, PxScale, point};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The atlas's slot pairs per row, at most, and its rows to start with.
/// Every entry takes a pair of cell-sized slots side by side, so a wide
/// glyph fits wherever a narrow one did and eviction is one uniform pool.
const PAIRS: u32 = 32;
const START_ROWS: u32 = 64;
/// The glyph index of a solid fill; atlas indices stay below it.
const SOLID: u32 = 0xffff;
const WIDE: u32 = 1 << 30;
const MAX_INSTANCES: u64 = 400_000;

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
    atlas: [f32; 2],
    cols: f32,
    _p: f32,
}

fn rgba(c: [u8; 4]) -> u32 {
    u32::from_le_bytes(c)
}

/// A frame colour (0xRRGGBB), opaque.
fn rgb(v: u32) -> u32 {
    rgba([(v >> 16) as u8, (v >> 8) as u8, v as u8, 255])
}

/// Faces to fall back on for what the bundled face lacks, loaded on first
/// need: CJK, symbols, then the widest coverage macOS ships.
const FALLBACKS: &[&str] = &[
    "/System/Library/Fonts/Menlo.ttc",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/System/Library/Fonts/Apple Symbols.ttf",
    "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
];

/// The faces in use. ab_glyph reads a glyph's outline only when it is
/// drawn, so a large fallback costs about its file size, not a parse of
/// every glyph (fontdue's eager load took ~700 MB for these four).
struct Fonts {
    main: FontVec,
    /// One entry per FALLBACKS face: None until first needed, then the
    /// face, or None inside when it failed to load.
    fallback: Vec<Option<Option<FontVec>>>,
}

impl Fonts {
    fn new(bytes: &[u8]) -> Result<Fonts, String> {
        let main = FontVec::try_from_vec(bytes.to_vec()).map_err(|e| format!("font: {e}"))?;
        Ok(Fonts {
            main,
            fallback: FALLBACKS.iter().map(|_| None).collect(),
        })
    }

    /// The face that has c, else the main face (which draws its notdef).
    /// Fallback faces load one at a time, only when the ones before them
    /// lack c.
    fn for_char(&mut self, c: char) -> &FontVec {
        if self.main.glyph_id(c).0 != 0 {
            return &self.main;
        }
        let mut found = None;
        for (i, path) in FALLBACKS.iter().enumerate() {
            let face = self.fallback[i].get_or_insert_with(|| {
                std::fs::read(path)
                    .ok()
                    .and_then(|b| FontVec::try_from_vec_and_index(b, 0).ok())
            });
            if face.as_ref().is_some_and(|f| f.glyph_id(c).0 != 0) {
                found = Some(i);
                break;
            }
        }
        match found {
            Some(i) => self.fallback[i]
                .as_ref()
                .and_then(|f| f.as_ref())
                .unwrap_or(&self.main),
            None => &self.main,
        }
    }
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

    fn get(&mut self, k: K) -> Got {
        if let Some(&s) = self.map.get(&k) {
            self.used[s as usize] = self.frame;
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

    /// Room for more slots (the atlas grew).
    fn grow(&mut self, cap: u32) {
        self.cap = self.cap.max(cap);
    }

    fn len(&self) -> usize {
        self.map.len()
    }
}

/// The glyph atlas: one entry per (char, wide), drawn the first time it is
/// needed, in a pair of cell-sized slots. It starts small, grows (keeping
/// what it holds) when a single frame needs more than it has, up to the
/// device's texture limit, and otherwise evicts what has gone unused.
struct Atlas {
    tex: wgpu::Texture,
    view: wgpu::TextureView,
    slot: (u32, u32),
    px: f32,
    base: f32,
    slots: Slots<(char, bool)>,
    /// Pairs per row (the shader's columns are twice this), rows now, and
    /// the most rows the device and the 16-bit glyph index allow.
    pairs: u32,
    rows: u32,
    max_rows: u32,
    generation: u64,
    /// Bumped whenever the texture is replaced (the bind group must be).
    version: u64,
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

fn atlas_texture(device: &wgpu::Device, w: u32, h: u32) -> wgpu::Texture {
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
        format: wgpu::TextureFormat::R8Unorm,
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
        generation: u64,
        max_dim: u32,
        version: u64,
    ) -> Atlas {
        let want = (
            (st.cw * st.dpr).ceil().max(1.0) as u32,
            (st.ch * st.dpr).ceil().max(1.0) as u32,
        );
        let (slot, pairs, rows, max_rows) = atlas_shape(want, max_dim);
        let tex = atlas_texture(device, 2 * pairs * slot.0, rows * slot.1);
        let view = tex.create_view(&Default::default());
        Atlas {
            tex,
            view,
            slot,
            px: st.px * st.dpr,
            base: (st.base * st.dpr).round(),
            slots: Slots::new(pairs * rows),
            pairs,
            rows,
            max_rows,
            generation,
            version,
        }
    }

    /// The shader's columns of cell-sized slots.
    fn cols(&self) -> u32 {
        2 * self.pairs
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
        let tex = atlas_texture(device, w, rows * self.slot.1);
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
        self.version += 1;
        true
    }

    /// c's shader index, drawn into the atlas the first time. None only
    /// when one frame needs more glyphs than the largest atlas holds.
    fn get(
        &mut self,
        c: char,
        wide: bool,
        fonts: &mut Fonts,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Option<u32> {
        let e = loop {
            match self.slots.get((c, wide)) {
                Got::Hit(e) => return Some(self.index(e)),
                Got::New(e) => break e,
                Got::Full => {
                    if !self.grow(device, queue) {
                        return None;
                    }
                }
            }
        };
        let i = self.index(e);
        let (sw, sh) = self.slot;
        // Always the pair, so a narrow glyph clears what a wide one left.
        let w = 2 * sw;
        let draw_w = if wide { w } else { sw };
        let font = fonts.for_char(c);
        let mut out = vec![0u8; (w * sh) as usize];
        // px is the em size; ab_glyph scales by ascent - descent.
        let em = font.units_per_em().unwrap_or(1000.0);
        let scale = PxScale::from(self.px * font.height_unscaled() / em);
        let glyph = font
            .glyph_id(c)
            .with_scale_and_position(scale, point(0.0, 0.0));
        if let Some(g) = font.outline_glyph(glyph) {
            let b = g.px_bounds();
            // Baseline at the page's; a wide glyph from a fallback face is
            // centred in its two cells.
            let top = self.base as i32 + b.min.y.floor() as i32;
            let left = if wide {
                ((draw_w as f32 - b.width()) / 2.0).max(0.0) as i32
            } else {
                (b.min.x.floor() as i32).max(0)
            };
            g.draw(|x, y, v| {
                let (cx, cy) = (x as i32 + left, y as i32 + top);
                if cx < 0 || cy < 0 || cx >= draw_w as i32 || cy >= sh as i32 {
                    return;
                }
                out[(cy as u32 * w + cx as u32) as usize] = (v.clamp(0.0, 1.0) * 255.0) as u8;
            });
        }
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
            &out,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w),
                rows_per_image: Some(sh),
            },
            wgpu::Extent3d {
                width: w,
                height: sh,
                depth_or_array_layers: 1,
            },
        );
        Some(i)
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

/// Build every placed pane's instances for a surface of `size` with the
/// page's top at `top`. A glyph the atlas cannot hold is left out; the rest
/// of the frame still draws. Returns how many were left out.
#[allow(clippy::too_many_arguments)]
fn build(
    snaps: &Snaps,
    s: &Style,
    size: (u32, u32),
    top: f32,
    atlas: &mut Atlas,
    fonts: &mut Fonts,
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
    let (slot_w, slot_h) = (atlas.slot.0 as f32, atlas.slot.1 as f32);
    let line = d.round().max(1.0);
    let void = rgba(s.void);
    let selection = rgba(s.selection);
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
        let g = &p.grid;
        for y in 0..g.rows {
            let ty = oy + y as f32 * ch;
            if ty >= y1 || ty + ch <= y0 {
                continue;
            }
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
                let (rx, rw) = (ox + x as f32 * cw, (e - x) as f32 * cw);
                if c.bg != DEFAULT_BG {
                    out.push(Inst {
                        pos: [rx, ty],
                        size: [rw, ch],
                        glyph: SOLID,
                        color: rgb(c.bg),
                    });
                }
                if c.attrs & A_SELECTED != 0 {
                    out.push(Inst {
                        pos: [rx, ty],
                        size: [rw, ch],
                        glyph: SOLID,
                        color: selection,
                    });
                }
                x = e;
            }
            // Glyphs, then underlines and strikes.
            for (x, c) in row.iter().enumerate() {
                if c.attrs & A_HIDDEN != 0 || c.cp == 0 || c.cp == b' ' as u32 {
                    continue;
                }
                // A cluster draws its base codepoint for now (the cell has it).
                let ch_ = char::from_u32(c.cp).unwrap_or('\u{fffd}');
                let wide = row.get(x + 1).is_some_and(|n| n.cp == 0)
                    || g.cluster(x as u16, y).is_some_and(|(w, _)| w == 2);
                let Some(slot) = atlas.get(ch_, wide, fonts, device, queue) else {
                    missed += 1;
                    continue;
                };
                let span = if wide { 2.0 } else { 1.0 };
                out.push(Inst {
                    pos: [ox + x as f32 * cw, ty],
                    size: [slot_w * span, slot_h],
                    glyph: slot | if wide { WIDE } else { 0 },
                    color: rgb(c.fg),
                });
            }
            for (x, c) in row.iter().enumerate() {
                if c.attrs & A_HIDDEN != 0 || c.attrs & (A_UNDERLINE | A_STRIKE) == 0 {
                    continue;
                }
                let ly = if c.attrs & A_UNDERLINE != 0 {
                    ty + ch - 2.0 * d
                } else {
                    ty + (ch / 2.0).floor()
                };
                out.push(Inst {
                    pos: [ox + x as f32 * cw, ly],
                    size: [cw, line],
                    glyph: SOLID,
                    color: rgb(c.fg),
                });
            }
            if out.len() as u64 >= MAX_INSTANCES {
                break;
            }
        }
        out.truncate(MAX_INSTANCES as usize);
        spans.push(Span {
            clip,
            range: start..out.len() as u32,
        });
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
    use raw_window_handle::*;
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::METAL,
        ..Default::default()
    });
    let target = wgpu::SurfaceTargetUnsafe::RawHandle {
        raw_display_handle: RawDisplayHandle::AppKit(AppKitDisplayHandle::new()),
        raw_window_handle: RawWindowHandle::AppKit(AppKitWindowHandle::new(target.0)),
    };
    let surface = unsafe { instance.create_surface_unsafe(target) }.map_err(|e| e.to_string())?;
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: Some(&surface),
        force_fallback_adapter: false,
    }))
    .map_err(|e| e.to_string())?;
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
    let fonts = Fonts::new(&font)?;
    let (fail, watch, life) = (Arc::clone(&sh), Arc::clone(&sh), Arc::clone(&sh));
    std::thread::Builder::new()
        .name("rsz-gpu".into())
        .spawn(move || {
            // The painter is what you look at while you type: at the default
            // priority macOS lets it stall for 100-300 ms while the app is in
            // the background, so it runs as user-interactive.
            unsafe extern "C" {
                fn pthread_set_qos_class_self_np(qos: u32, rel: i32) -> i32;
            }
            unsafe { pthread_set_qos_class_self_np(0x21, 0) };
            // Frames taken from the state and not yet reported.
            let mut inflight = Vec::new();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(
                    &sh,
                    surface,
                    device,
                    queue,
                    format,
                    fonts,
                    &errors,
                    &mut inflight,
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

#[allow(clippy::too_many_arguments)]
fn run(
    sh: &Shared,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    format: wgpu::TextureFormat,
    mut fonts: Fonts,
    errors: &Errors,
    inflight: &mut Vec<crate::Report>,
) -> Result<(), String> {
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
            targets: &[Some(wgpu::ColorTargetState { format, blend: Some(wgpu::BlendState::ALPHA_BLENDING), write_mask: wgpu::ColorWrites::ALL })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview: None,
        cache: None,
    });

    check(errors)?;
    let max_dim = device.limits().max_texture_dimension_2d;
    let mut configured = (0u32, 0u32);
    let mut retry = Retry::default();
    let mut snaps = Snaps::default();
    let mut atlas: Option<Atlas> = None;
    let mut atlas_version = 0u64;
    let mut bind: Option<(u64, wgpu::BindGroup)> = None;
    let mut insts: Vec<Inst> = Vec::new();
    let mut spans: Vec<Span> = Vec::new();
    loop {
        // Wait for something to draw. The size read here is the one this
        // frame configures, builds and clips with.
        let (want, top) = {
            let mut st = sh.st.lock();
            while !(st.closed || st.failed.is_some() || st.dirty && st.drawing()) {
                sh.wake.wait(&mut st);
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
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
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
            let Some(style) = st.style else { continue };
            snaps.take(&st);
            // A resize or move since the size and top above draws again
            // with the new ones.
            st.dirty = (st.size, st.top) != (want, top);
            *inflight = st.take_pending();
            (style, st.style_gen, st.since.take())
        };
        let t2 = Instant::now();
        if atlas.as_ref().is_none_or(|a| a.generation != generation) {
            atlas_version += 1;
            atlas = Some(Atlas::new(
                &device,
                &style,
                generation,
                max_dim,
                atlas_version,
            ));
        }
        let a = atlas.as_mut().expect("atlas made above");
        a.slots.next_frame();
        let missed = build(
            &snaps, &style, size, top, a, &mut fonts, &device, &queue, &mut insts, &mut spans,
        );
        atlas_version = a.version;
        let n = insts.len();
        queue.write_buffer(
            &ubuf,
            0,
            bytemuck::bytes_of(&Uni {
                screen: [size.0 as f32, size.1 as f32],
                slot: [a.slot.0 as f32, a.slot.1 as f32],
                atlas: [(a.cols() * a.slot.0) as f32, (a.rows * a.slot.1) as f32],
                cols: a.cols() as f32,
                _p: 0.0,
            }),
        );
        if bind.as_ref().is_none_or(|(v, _)| *v != a.version) {
            let g = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: ubuf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&a.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&sampler),
                    },
                ],
            });
            bind = Some((a.version, g));
        }
        let glyphs = a.slots.len();
        if n > 0 {
            queue.write_buffer(&ibuf, 0, bytemuck::cast_slice(&insts[..n]));
        }
        let view = frame.texture.create_view(&Default::default());
        let mut enc = device.create_command_encoder(&Default::default());
        {
            let c = |v: u8| v as f64 / 255.0;
            let page = style.page;
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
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
            rp.set_pipeline(&pipe);
            rp.set_bind_group(0, bind.as_ref().map(|(_, g)| g), &[]);
            rp.set_vertex_buffer(0, ibuf.slice(..));
            for s in &spans {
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
        let suboptimal = frame.suboptimal;
        frame.present();
        check(errors)?;
        if suboptimal {
            configured = (0, 0);
        }
        let t3 = Instant::now();
        let frames = inflight.len();
        crate::report(std::mem::take(inflight));
        if crate::tracing() {
            let ms = |a: Instant, b: Instant| (b - a).as_secs_f64() * 1000.0;
            crate::trace(format_args!(
                "{:.1} frame acquire={:.2} copy={:.2} build+present={:.2} report={:.2} insts={n} glyphs={glyphs} missed={missed} frames={frames} age={:.2}",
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
}
