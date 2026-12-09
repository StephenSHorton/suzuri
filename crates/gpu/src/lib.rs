//! rsz-gpu: paints rsz-term frames natively, under the page.
//!
//! The web page keeps everything it does today: keys, IME, the mouse,
//! selection, the cursor, the input bar, images, menus and dialogs. Only the
//! cells move: a native view sits *under* a see-through webview and paints
//! every pane's cells with wgpu (Metal), at the display's refresh rate rather
//! than the webview's requestAnimationFrame (60 Hz in WKWebView, even on a
//! 120 Hz screen). Because the page is on top, nothing in it has to know
//! the painter is there beyond leaving the pane bodies unpainted.
//!
//! Flow, per pane:
//! 1. the app hands each frame to [`Gpu::frame`] (instead of to the page);
//! 2. the painter keeps the pane's [`grid::Grid`] and draws it on the next
//!    display refresh, in the place the page last reported ([`Place`]);
//! 3. once that frame is on screen it calls the pane's [`Painted`] with the
//!    frame's [`grid::Header`]: the app acks the seq to the pane and tells
//!    the page (cursor, modes, scroll state), as the paint worker does.
//!
//! While nothing can be drawn (the window is hidden or covered, or the page
//! has not reported a style or size yet) frames are still applied and
//! answered at once, so a pane never waits on a window nobody sees.
//!
//! macOS only for now; elsewhere [`Gpu::attach`] says so and the app keeps
//! painting in the page. The decoder ([`grid`]) builds everywhere.

pub mod grid;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
mod render;

use parking_lot::{Condvar, Mutex};
use std::collections::HashMap;
use std::sync::Arc;

pub use grid::{FrameError, Header};

/// Called once a pane's frame is on screen (or, while nothing is drawn, once
/// it is applied). Runs on the painter's thread, or the caller of
/// [`Gpu::frame`]; never under the painter's lock.
pub type Painted = Arc<dyn Fn(&Header) + Send + Sync>;

/// The page's look and cell size, in CSS pixels. Colours are RGBA.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Style {
    /// The terminal background (the theme's void): pane fills and cells on
    /// the default background.
    pub void: [u8; 4],
    /// The page's own background, under everything the page leaves clear.
    pub page: [u8; 4],
    /// The selection wash over selected cells.
    pub selection: [u8; 4],
    /// The font size, and the cell the page measured with it (the page's
    /// pointer maps clicks with these, so the grid must match them).
    pub px: f32,
    pub cw: f32,
    pub ch: f32,
    /// The baseline, down from the cell's top.
    pub base: f32,
    /// devicePixelRatio.
    pub dpr: f32,
}

/// Where a pane is on the page, in CSS pixels from the page's top left.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Place {
    pub id: u32,
    /// The pane's area to fill with the void colour, and to clip to: x, y,
    /// w, h.
    pub fill: [f32; 4],
    /// The top left of cell (0, 0).
    pub cells: [f32; 2],
}

pub(crate) struct PaneState {
    pub grid: grid::Grid,
    pub place: Option<Place>,
    pub painted: Painted,
    /// The last frame applied and not yet reported.
    pub pending: Option<Header>,
}

pub(crate) struct State {
    pub panes: HashMap<u32, PaneState>,
    pub style: Option<Style>,
    /// Bumped on every style change that needs the glyphs drawn again.
    pub style_gen: u64,
    /// The surface in device pixels, and the page's top in it.
    pub size: (u32, u32),
    pub top: f32,
    pub visible: bool,
    pub dirty: bool,
    pub closed: bool,
    /// When the oldest frame not yet on screen arrived (for the trace).
    pub since: Option<std::time::Instant>,
}

impl State {
    pub(crate) fn drawing(&self) -> bool {
        self.visible && self.size.0 > 0 && self.size.1 > 0 && self.style.is_some() && !self.closed
    }

    /// Every pane's unreported frame, to report outside the lock.
    pub(crate) fn take_pending(&mut self) -> Vec<(Painted, Header)> {
        self.panes
            .values_mut()
            .filter_map(|p| p.pending.take().map(|h| (Arc::clone(&p.painted), h)))
            .collect()
    }
}

/// RSZ_GPU_TRACE=<file>: one line per painted frame and per slow lock,
/// for finding where a slow key press went. Off when unset.
#[doc(hidden)]
pub fn trace(line: std::fmt::Arguments) {
    use std::io::Write;
    static OUT: std::sync::OnceLock<Option<Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    let out = OUT.get_or_init(|| {
        let p = std::env::var_os("RSZ_GPU_TRACE")?;
        std::fs::File::create(p).ok().map(Mutex::new)
    });
    if let Some(f) = out {
        let _ = writeln!(f.lock(), "{line}");
    }
}

#[doc(hidden)]
pub fn tracing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RSZ_GPU_TRACE").is_some())
}

/// Wall-clock milliseconds, to line the trace up with outside probes.
#[doc(hidden)]
pub fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

pub(crate) struct Shared {
    pub st: Mutex<State>,
    pub wake: Condvar,
    /// Gpu::on_failed's callback (see there).
    pub on_failed: Mutex<Option<FailedFn>>,
}

/// Called once if the painter gives up after it started.
pub(crate) type FailedFn = Box<dyn Fn(String) + Send>;

/// One window's painter. Cheap to clone; every clone is the same painter.
#[derive(Clone)]
pub struct Gpu {
    sh: Arc<Shared>,
    #[cfg(target_os = "macos")]
    view: Arc<mac::View>,
}

fn report(done: Vec<(Painted, Header)>) {
    for (cb, h) in done {
        cb(&h);
    }
}

impl Gpu {
    // Only attach (macOS) builds one today.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn shared() -> Arc<Shared> {
        Arc::new(Shared {
            st: Mutex::new(State {
                panes: HashMap::new(),
                style: None,
                style_gen: 0,
                size: (0, 0),
                top: 0.0,
                visible: true,
                dirty: false,
                closed: false,
                since: None,
            }),
            wake: Condvar::new(),
            on_failed: Mutex::new(None),
        })
    }

    /// Put a painter under `webview` (a WKWebView) and make the webview see
    /// through. `font` is the bundled face's file (TTF/OTF). Main thread only.
    /// All or nothing: on an error the painter's view is out of the window
    /// again and the webview paints its background as before.
    ///
    /// # Safety
    /// `webview` must point to a live WKWebView in a window.
    #[cfg(target_os = "macos")]
    pub unsafe fn attach(webview: *mut std::ffi::c_void, font: Vec<u8>) -> Result<Gpu, String> {
        let sh = Gpu::shared();
        let (view, target) = unsafe { mac::View::under(webview)? };
        if let Err(e) = render::spawn(Arc::clone(&sh), target, font) {
            view.remove();
            return Err(e);
        }
        // Only now that the painter runs does the page go see-through.
        view.see_through();
        Ok(Gpu {
            sh,
            view: Arc::new(view),
        })
    }

    /// # Safety
    /// None needed: there is no painter off macOS.
    #[cfg(not(target_os = "macos"))]
    pub unsafe fn attach(_webview: *mut std::ffi::c_void, _font: Vec<u8>) -> Result<Gpu, String> {
        Err("native painting is only on macOS for now".into())
    }

    /// A pane whose frames will come through [`Gpu::frame`].
    pub fn add_pane(&self, id: u32, painted: Painted) {
        self.sh.st.lock().panes.insert(
            id,
            PaneState {
                grid: grid::Grid::default(),
                place: None,
                painted,
                pending: None,
            },
        );
    }

    pub fn remove_pane(&self, id: u32) {
        let mut st = self.sh.st.lock();
        if st.panes.remove(&id).is_some() {
            st.dirty = true;
            self.sh.wake.notify_one();
        }
    }

    pub fn has_pane(&self, id: u32) -> bool {
        self.sh.st.lock().panes.contains_key(&id)
    }

    /// Apply one of pane `id`'s frames. It is reported (its [`Painted`]
    /// called) once it is on screen, or at once while nothing is drawn. A
    /// frame that does not decode is refused and not reported: the caller
    /// should log it and ask the pane for a full redraw.
    pub fn frame(&self, id: u32, bytes: &[u8]) -> Result<(), FrameError> {
        let t = std::time::Instant::now();
        let mut st = self.sh.st.lock();
        let waited = t.elapsed().as_secs_f64() * 1000.0;
        if waited > 2.0 {
            trace(format_args!(
                "{:.1} lockwait pane={id} {waited:.1}",
                now_ms()
            ));
        }
        let drawing = st.drawing();
        let Some(p) = st.panes.get_mut(&id) else {
            return Ok(());
        };
        let h = p.grid.apply(bytes)?;
        if tracing() {
            trace(format_args!(
                "{:.1} in pane={id} seq={} bytes={}",
                now_ms(),
                h.seq,
                bytes.len()
            ));
        }
        if drawing {
            p.pending = Some(h);
            st.since.get_or_insert(t);
            st.dirty = true;
            self.sh.wake.notify_one();
            return Ok(());
        }
        let cb = Arc::clone(&p.painted);
        st.dirty = true;
        drop(st);
        cb(&h);
        Ok(())
    }

    /// The page's look and cells. A change of font, cell or pixel ratio
    /// draws every glyph again.
    pub fn style(&self, s: Style) {
        let mut st = self.sh.st.lock();
        let regen = st
            .style
            .is_none_or(|o| (o.px, o.cw, o.ch, o.base, o.dpr) != (s.px, s.cw, s.ch, s.base, s.dpr));
        if st.style == Some(s) {
            return;
        }
        st.style = Some(s);
        if regen {
            st.style_gen += 1;
        }
        st.dirty = true;
        self.sh.wake.notify_one();
    }

    /// Whether the window can be seen. While it can't, nothing is drawn
    /// (macOS hands out no drawables to a covered window and would stall the
    /// painter) and frames are reported as they come.
    pub fn set_visible(&self, on: bool) {
        let mut st = self.sh.st.lock();
        if st.visible == on {
            return;
        }
        st.visible = on;
        st.dirty = true;
        let done = if on { Vec::new() } else { st.take_pending() };
        self.sh.wake.notify_one();
        drop(st);
        report(done);
    }

    /// Where every shown pane is. A pane not listed is not drawn (another
    /// tab, or closed), though its frames are still applied and reported.
    /// `inner_height` is the page's (window.innerHeight): a webview that
    /// starts under the title bar is taller than its page. Main thread only.
    pub fn layout(&self, places: &[Place], inner_height: f32) {
        #[cfg(target_os = "macos")]
        let geo = self.view.geometry(inner_height);
        #[cfg(not(target_os = "macos"))]
        let geo: Option<((u32, u32), f32)> = {
            let _ = inner_height;
            None
        };
        let mut st = self.sh.st.lock();
        if let Some((size, top)) = geo {
            st.size = size;
            st.top = top;
        }
        let by_id: HashMap<u32, Place> = places.iter().map(|p| (p.id, *p)).collect();
        for (id, p) in st.panes.iter_mut() {
            p.place = by_id.get(id).copied();
        }
        st.dirty = true;
        self.sh.wake.notify_one();
    }

    /// Stop painting and take the view out of the window (the window is
    /// closing). Unreported frames are reported. Main thread only.
    pub fn close(&self) {
        let mut st = self.sh.st.lock();
        st.closed = true;
        let done = st.take_pending();
        self.sh.wake.notify_one();
        drop(st);
        report(done);
        #[cfg(target_os = "macos")]
        self.view.remove();
    }
}

// App integration: geometry from the window, and the failure hook. Kept
// apart from the painter's own methods above.
impl Gpu {
    /// The window was resized or moved to a screen with another backing
    /// scale: take the surface's size and the page's top from the window
    /// again (the page's last innerHeight stands until its next layout).
    /// Main thread only; elsewhere it does nothing.
    pub fn refresh_geometry(&self) {
        #[cfg(target_os = "macos")]
        if let Some((size, top)) = self.view.geometry_again() {
            let mut st = self.sh.st.lock();
            if st.size != size || st.top != top {
                st.size = size;
                st.top = top;
                st.dirty = true;
                self.sh.wake.notify_one();
            }
        }
    }

    /// Call `f` (once, with the reason) if the painter gives up after it
    /// started, so the app can hand painting back to the page.
    ///
    /// Stub: nothing calls it yet. The render thread must call
    /// [`painter_failed`] wherever it stops for good.
    pub fn on_failed(&self, f: impl Fn(String) + Send + 'static) {
        *self.sh.on_failed.lock() = Some(Box::new(f));
    }
}

/// The painter stopped for good: tell the app (Gpu::on_failed), once.
#[allow(dead_code)]
pub(crate) fn painter_failed(sh: &Shared, reason: String) {
    let f = sh.on_failed.lock().take();
    if let Some(f) = f {
        f(reason);
    }
}
