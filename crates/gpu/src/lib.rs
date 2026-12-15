//! rsz-gpu: paints rsz-term frames natively, under the page.
//!
//! The web page keeps everything it does today: keys, IME, the mouse,
//! selection, the input bar, images, menus and dialogs. Only the cells and
//! the cursor drawn on them move (the cursor is blended with the cells, as
//! the page's difference blend does, which the page can't do over cells it
//! doesn't see): a native view sits *under* a see-through webview and paints
//! every pane's cells with wgpu (Metal on macOS, Direct3D 12 on Windows), at
//! the display's refresh rate rather than the webview's
//! requestAnimationFrame (60 Hz in WKWebView, even on a 120 Hz screen).
//! Because the page is on top, nothing in it has to know the painter is
//! there beyond leaving the pane bodies unpainted.
//!
//! The view under the page is per system: an NSView under the WKWebView
//! (`mac.rs`), or a DirectComposition visual behind the WebView2's windows
//! (`win.rs`). So are the faces: CoreText (`fonts.rs`) or DirectWrite
//! (`dwrite.rs`), with the bundled Gohu drawn the same everywhere
//! (`ink.rs`).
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
//! A pane's reports reach its [`Painted`] in the order its frames were
//! applied, whichever thread sends them; one overtaken by a newer report is
//! dropped (an ack covers every seq before it, and a header supersedes the
//! last).
//!
//! If the painter breaks (the GPU reports an error, the display keeps
//! refusing drawables, the render thread panics) it stops for good: every
//! unreported frame is reported, later frames are answered at once as if
//! nothing were drawn, and the hook set with [`Gpu::on_failed`] runs, so the
//! app can hand painting back to the page.
//!
//! The `tauri` feature adds [`host`]: the Tauri side of all this (the
//! commands the page calls, each window's painter, frame routing), which
//! Suzuri registers and another Tauri app can too.
//!
//! macOS and Windows with the `native` feature (default; build.rs's
//! `painter` cfg); elsewhere [`Gpu::attach`]
//! says so and the app keeps painting in the page. The decoder ([`grid`])
//! builds everywhere.

#[cfg(any(painter, test))]
mod boxdraw;
#[cfg(painter)]
#[cfg_attr(windows, path = "dwrite.rs")]
mod fonts;
pub mod grid;
#[cfg(painter)]
mod ink;
#[cfg(all(painter, target_os = "macos"))]
mod mac;
#[cfg(painter)]
mod render;
#[cfg_attr(not(painter), allow(dead_code))]
mod shown;
#[cfg(all(painter, windows))]
mod win;

/// The system's view under the page.
#[cfg(all(painter, target_os = "macos"))]
use mac as platform;
#[cfg(all(painter, windows))]
use win as platform;

#[cfg(feature = "tauri")]
pub mod host;

use parking_lot::{Condvar, Mutex, ReentrantMutex};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use grid::{FrameError, Header};

/// Called once a pane's frame is on screen (or, while nothing is drawn, once
/// it is applied). Runs on the painter's thread, or the caller of
/// [`Gpu::frame`]; never under the painter's lock. Calls for one pane never
/// overlap and come in the order the frames were applied.
pub type Painted = Arc<dyn Fn(&Header) + Send + Sync>;

/// Told once, with the reason, when the painter has stopped for good; see
/// [`Gpu::on_failed`].
pub type Failed = Box<dyn FnOnce(String) + Send>;

/// A pane's way out: its [`Painted`], called in order.
pub(crate) struct Out {
    painted: Painted,
    /// The ticket of the last report delivered. Held across the call, so
    /// two threads reporting the same pane take turns; reentrant, so a
    /// Painted that feeds the painter again cannot deadlock itself.
    last: ReentrantMutex<Cell<u64>>,
}

impl Out {
    fn new(painted: Painted) -> Out {
        Out {
            painted,
            last: ReentrantMutex::new(Cell::new(0)),
        }
    }

    /// Report the frame applied as `ticket`, unless a later one has been
    /// reported already.
    pub(crate) fn deliver(&self, ticket: u64, h: &Header) {
        let last = self.last.lock();
        if ticket <= last.get() {
            return;
        }
        last.set(ticket);
        (self.painted)(h);
    }
}

/// A frame to report: where to, its ticket and header.
pub(crate) type Report = (Arc<Out>, u64, Header);

/// The page's look and cell size, in CSS pixels. Colours are RGBA.
#[derive(Debug, Clone, PartialEq)]
pub struct Style {
    /// The terminal background (the theme's void): pane fills and cells on
    /// the default background.
    pub void: [u8; 4],
    /// The page's own background, under everything the page leaves clear.
    pub page: [u8; 4],
    /// The selection wash over selected cells.
    pub selection: [u8; 4],
    /// The block cursor's fill, blended by difference as the page's is
    /// (--term-cursor-fill), and the cursor colour a hollow one is drawn
    /// in (--term-cursor).
    pub cursor_fill: [u8; 4],
    pub cursor: [u8; 4],
    /// The font size, and the cell the page measured with it (the page's
    /// pointer maps clicks with these, so the grid must match them).
    pub px: f32,
    pub cw: f32,
    pub ch: f32,
    /// The baseline, down from the cell's top.
    pub base: f32,
    /// devicePixelRatio.
    pub dpr: f32,
    /// The face picked in Settings (a family name, as "Menlo"), or None
    /// for the bundled Gohu. A family this Mac lacks draws as Gohu, as the
    /// page's font list does.
    pub face: Option<Arc<str>>,
}

/// Where a pane is on the page, in CSS pixels from the page's top left.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Place {
    pub id: u32,
    /// The pane's area to fill with the void colour, and to clip to: x, y,
    /// w, h.
    pub fill: [f32; 4],
    /// The top left of cell (0, 0).
    pub cells: [f32; 2],
    /// The pane's border box (x, y, w, h), its corner radius and border
    /// width: the page rounds the pane there, so the painter must not
    /// show its square fill past the curve. A zero box rounds nothing.
    pub frame: [f32; 4],
    pub radius: f32,
    pub border: f32,
    /// Whether it is the focused pane (an unfocused pane's cursor is dim).
    pub focused: bool,
}

pub(crate) struct PaneState {
    pub grid: grid::Grid,
    pub place: Option<Place>,
    pub out: Arc<Out>,
    /// The last frame applied and not yet reported, with its ticket.
    pub pending: Option<(u64, Header)>,
    /// The ticket of the last frame applied to grid (painter-wide and
    /// increasing, so the render thread can tell a changed grid, and a pane
    /// added again under the same id, from the copy it holds).
    pub ticket: u64,
}

pub(crate) struct State {
    pub panes: HashMap<u32, PaneState>,
    /// The page's last layout, whole: a pane added after it was sent takes
    /// its place from here ([`Gpu::add_pane`]). The page sends a layout only
    /// when it changes, so one that came first is never sent again.
    pub places: HashMap<u32, Place>,
    pub style: Option<Style>,
    /// Bumped on every style change that needs the glyphs drawn again.
    pub style_gen: u64,
    /// The surface in device pixels, and the page's top in it.
    pub size: (u32, u32),
    pub top: f32,
    pub visible: bool,
    pub dirty: bool,
    pub closed: bool,
    /// Why the painter stopped for good, once it has.
    pub failed: Option<String>,
    /// The last ticket handed out.
    pub tickets: u64,
    /// When the oldest frame not yet on screen arrived (for the trace).
    pub since: Option<std::time::Instant>,
    /// Since when the render thread has been waiting for a drawable, while
    /// it is. macOS can make that wait last as long as the window stays
    /// covered; past [`STALL`] frames are answered without it.
    pub acquiring: Option<Instant>,
    /// The render thread is sleeping out a backoff after the display
    /// refused a drawable: as with a long wait, frames are answered at once
    /// until it tries again (see [`State::back_off`]).
    pub backing_off: bool,
    /// The watcher is waiting with no deadline (wake it through
    /// Shared::stall when a wait for a drawable starts).
    #[cfg_attr(not(painter), allow(dead_code))]
    pub watch_idle: bool,
    /// The render thread is looking at what the window shows (shown.rs):
    /// as with a long wait, frames are answered at once until it is done.
    pub holding: bool,
    /// Whether the painter watches that its frames reach the screen, and
    /// fails when they don't (shown.rs). Off when native painting was
    /// forced ([`Gpu::set_checks`]).
    pub checks: bool,
}

/// How long the render thread may wait for a drawable before the frames
/// waiting on it are answered unpainted, and later frames at once, until
/// it gets one. A drawable normally comes within a refresh or two; a pane
/// would otherwise sit on its 250 ms ack timeout.
pub(crate) const STALL: Duration = Duration::from_millis(100);

impl State {
    /// The render thread has waited for a drawable for STALL or more, is
    /// backing off before it asks again, or is looking at the window.
    pub(crate) fn stalled(&self, now: Instant) -> bool {
        self.backing_off
            || self.holding
            || self
                .acquiring
                .is_some_and(|a| now.saturating_duration_since(a) >= STALL)
    }

    /// The display refused a drawable: the wait for it is over. With a
    /// backoff to sleep out (`backing_off`), every waiting frame is answered
    /// now and later ones at once until [`State::backed_off`] (the sleep can
    /// outlast a pane's ack timeout); `release` answers them even for an
    /// at-once retry. Returns the frames to report, outside the lock.
    #[cfg_attr(not(any(painter, test)), allow(dead_code))]
    pub(crate) fn back_off(&mut self, release: bool, backing_off: bool) -> Vec<Report> {
        self.acquiring = None;
        self.backing_off = backing_off;
        if release || backing_off {
            self.since = None;
            self.take_pending()
        } else {
            Vec::new()
        }
    }

    /// The backoff is over: frames wait on the next drawable again.
    #[cfg_attr(not(any(painter, test)), allow(dead_code))]
    pub(crate) fn backed_off(&mut self) {
        self.backing_off = false;
    }

    /// Someone should be seeing a pane: the window can be seen and at least
    /// one pane is placed (shown.rs counts the wait for a first frame only
    /// then). Not [`State::drawing`]: a look or a size that never came is a
    /// painter that shows nothing too.
    #[cfg_attr(not(painter), allow(dead_code))]
    pub(crate) fn showing(&self) -> bool {
        self.visible && self.panes.values().any(|p| p.place.is_some())
    }

    pub(crate) fn drawing(&self) -> bool {
        self.visible
            && self.size.0 > 0
            && self.size.1 > 0
            && self.style.is_some()
            && !self.closed
            && self.failed.is_none()
    }

    /// Every pane's unreported frame, to report outside the lock.
    pub(crate) fn take_pending(&mut self) -> Vec<Report> {
        self.panes
            .values_mut()
            .filter_map(|p| p.pending.take().map(|(t, h)| (Arc::clone(&p.out), t, h)))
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

/// The trace's line for a frame reaching the painter, and for a long wait
/// on its lock. Call after unlocking.
fn trace_in(id: u32, waited: f64, seq: Option<u32>, bytes: usize) {
    if !tracing() {
        return;
    }
    let now = now_ms();
    if waited > 2.0 {
        trace(format_args!("{now:.1} lockwait pane={id} {waited:.1}"));
    }
    if let Some(seq) = seq {
        trace(format_args!(
            "{now:.1} in pane={id} seq={seq} bytes={bytes}"
        ));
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
    /// Wakes the stall watcher (Shared::watch).
    pub stall: Condvar,
    /// The app's hook for a failure (taken when it runs). Locked before st
    /// when both are, never while a report runs.
    pub on_failed: Mutex<Option<Failed>>,
    /// The render thread's life, and the painter's view waiting on its end
    /// to be released (Shared::release_view).
    #[cfg(painter)]
    pub render: Mutex<RenderLife>,
    /// The graphics chip the painter draws with, once it has one.
    pub adapter: Mutex<String>,
}

/// Whether the render thread runs, for the painter's view: wgpu's surface
/// keeps an eye on the view's layer (on Windows, its swap chain draws into
/// the view's window), so the view is released only once the thread (and
/// its surface) is gone.
#[cfg(painter)]
#[derive(Default)]
pub(crate) struct RenderLife {
    pub started: bool,
    pub ended: bool,
    /// Out of the window, waiting for the thread to end.
    pub view: Option<platform::MainOnly>,
}

#[cfg(painter)]
impl Shared {
    /// The painter's view is out of the window: released now if the
    /// render thread never started or has ended, else when it ends (on the
    /// main thread either way, MainOnly).
    pub(crate) fn release_view(&self, view: platform::MainOnly) {
        let mut r = self.render.lock();
        if r.started && !r.ended {
            r.view = Some(view);
            return;
        }
        drop(r);
        // view goes here, after the lock.
    }

    /// The render thread has spawned.
    pub(crate) fn render_started(&self) {
        self.render.lock().started = true;
    }

    /// The render thread is done with its surface: a view waiting on it
    /// goes (its release sent to the main thread).
    pub(crate) fn render_ended(&self) {
        // Taken under the lock, let go after it, as this returns.
        let _view = {
            let mut r = self.render.lock();
            r.ended = true;
            r.view.take()
        };
    }
}

// Only the render thread (macOS, Windows) and the tests use these.
#[cfg_attr(not(painter), allow(dead_code))]
impl Shared {
    /// Stop painting for good: report every unreported frame (so no pane
    /// waits on its ack), answer later frames at once, and tell the app.
    /// Only the first failure counts. Any thread; takes the lock itself.
    pub(crate) fn fail(&self, why: String) {
        let done = {
            let mut st = self.st.lock();
            if st.failed.is_some() || st.closed {
                return;
            }
            st.failed = Some(why.clone());
            st.dirty = false;
            st.since = None;
            self.wake.notify_all();
            self.stall.notify_all();
            st.take_pending()
        };
        if tracing() {
            trace(format_args!("{:.1} failed {why}", now_ms()));
        }
        report(done);
        let hook = self.on_failed.lock().take();
        if let Some(f) = hook {
            f(why);
        }
    }
}

/// One window's painter. Cheap to clone; every clone is the same painter.
#[derive(Clone)]
pub struct Gpu {
    sh: Arc<Shared>,
    #[cfg(painter)]
    /// None only in tests, which run the painter's bookkeeping without a
    /// window.
    view: Option<Arc<platform::View>>,
}

// Only the render thread (macOS, Windows) and the tests use these.
#[cfg_attr(not(painter), allow(dead_code))]
impl Shared {
    /// The stall watcher, on its own thread until the painter closes or
    /// fails: once the render thread has waited STALL for one drawable,
    /// answer every frame waiting on it (Gpu::frame answers later ones at
    /// once until the wait ends). Without it a pane whose frame was taken
    /// just before a long wait would sit on its ack timeout, and its page
    /// would not hear of the frame. Asleep unless a wait is under way.
    pub(crate) fn watch(&self) {
        // The wait already answered for.
        let mut released: Option<Instant> = None;
        let mut st = self.st.lock();
        loop {
            if st.closed || st.failed.is_some() {
                return;
            }
            match st.acquiring {
                Some(a) if released != Some(a) => {
                    let due = a + STALL;
                    if Instant::now() < due {
                        self.stall.wait_until(&mut st, due);
                        continue;
                    }
                    released = Some(a);
                    st.since = None;
                    let done = st.take_pending();
                    if !done.is_empty() {
                        // The trace's writes too are outside the lock.
                        parking_lot::MutexGuard::unlocked(&mut st, || {
                            if tracing() {
                                trace(format_args!(
                                    "{:.1} stalled frames={}",
                                    now_ms(),
                                    done.len()
                                ));
                            }
                            report(done)
                        });
                    }
                }
                _ => {
                    st.watch_idle = true;
                    self.stall.wait(&mut st);
                    st.watch_idle = false;
                }
            }
        }
    }
}

pub(crate) fn report(done: Vec<Report>) {
    for (out, t, h) in done {
        out.deliver(t, &h);
    }
}

impl Gpu {
    // Only attach (macOS, Windows) and the tests build one.
    #[cfg_attr(not(any(painter, test)), allow(dead_code))]
    fn shared() -> Arc<Shared> {
        Arc::new(Shared {
            st: Mutex::new(State {
                panes: HashMap::new(),
                places: HashMap::new(),
                style: None,
                style_gen: 0,
                size: (0, 0),
                top: 0.0,
                visible: true,
                dirty: false,
                closed: false,
                failed: None,
                tickets: 0,
                since: None,
                acquiring: None,
                backing_off: false,
                watch_idle: false,
                holding: false,
                checks: true,
            }),
            wake: Condvar::new(),
            stall: Condvar::new(),
            on_failed: Mutex::new(None),
            #[cfg(painter)]
            render: Mutex::new(RenderLife::default()),
            adapter: Mutex::new(String::new()),
        })
    }

    /// Put a painter under `webview` (a WKWebView) and make the webview see
    /// through. `font` is the bundled face's file (TTF/OTF). Main thread only.
    /// All or nothing: on an error the painter's view is out of the window
    /// again and the webview paints its background as before.
    ///
    /// # Safety
    /// `webview` must point to a live WKWebView in a window.
    #[cfg(all(painter, target_os = "macos"))]
    pub unsafe fn attach(webview: *mut std::ffi::c_void, font: Vec<u8>) -> Result<Gpu, String> {
        let sh = Gpu::shared();
        let (view, target) = unsafe { mac::View::under(webview)? };
        if let Err(e) = render::spawn(Arc::clone(&sh), target, font) {
            // The render thread may have started before a later step
            // failed: stop it too.
            sh.st.lock().closed = true;
            sh.wake.notify_all();
            sh.stall.notify_all();
            if let Some(v) = view.remove() {
                sh.release_view(v);
            }
            return Err(e);
        }
        // Only now that the painter runs does the page go see-through.
        view.see_through();
        Ok(Gpu {
            sh,
            view: Some(Arc::new(view)),
        })
    }

    /// Put a painter under the WebView2 that `controller` hosts and make the
    /// webview see through (its default background transparent). `font` is
    /// the bundled face's file (TTF/OTF). On the thread that owns the
    /// webview's window (the app's main thread). All or nothing: on an
    /// error the painter's window is gone again and the webview paints its
    /// background as before.
    ///
    /// # Safety
    /// None beyond the controller being live, which holding it ensures; it
    /// is unsafe only to match the macOS attach.
    #[cfg(all(painter, windows))]
    pub unsafe fn attach(
        controller: webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Controller,
        font: Vec<u8>,
    ) -> Result<Gpu, String> {
        let sh = Gpu::shared();
        let (view, target) = win::View::under(controller)?;
        // Only once the painter runs does the page go see-through.
        let started =
            render::spawn(Arc::clone(&sh), target, font).and_then(|()| view.see_through());
        if let Err(e) = started {
            // The render thread may have started before a later step
            // failed: stop it too. remove puts the background back.
            sh.st.lock().closed = true;
            sh.wake.notify_all();
            sh.stall.notify_all();
            if let Some(v) = view.remove() {
                sh.release_view(v);
            }
            return Err(e);
        }
        Ok(Gpu {
            sh,
            view: Some(Arc::new(view)),
        })
    }

    /// # Safety
    /// None needed: there is no painter off macOS and Windows.
    #[cfg(not(painter))]
    pub unsafe fn attach(_webview: *mut std::ffi::c_void, _font: Vec<u8>) -> Result<Gpu, String> {
        Err("native painting is only on macOS and Windows".into())
    }

    /// A pane whose frames will come through [`Gpu::frame`]. The page may
    /// have said where it is already (a page that knows its panes' ids
    /// before they attach, or a pane attached again): it is drawn there.
    /// Without this such a pane was never drawn, and nothing failed: black
    /// terminals in Hearth's drawer (horton#1927).
    pub fn add_pane(&self, id: u32, painted: Painted) {
        let mut st = self.sh.st.lock();
        let place = st.places.get(&id).copied();
        st.panes.insert(
            id,
            PaneState {
                grid: grid::Grid::default(),
                place,
                out: Arc::new(Out::new(painted)),
                pending: None,
                ticket: 0,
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
        // Waiting on a drawable that is not coming: answer now (and
        // anything still waiting), and draw it when one comes.
        let stalled = st.stalled(t);
        let drawing = st.drawing() && !stalled;
        st.tickets += 1;
        let ticket = st.tickets;
        let Some(p) = st.panes.get_mut(&id) else {
            drop(st);
            trace_in(id, waited, None, bytes.len());
            return Ok(());
        };
        let h = match p.grid.apply(bytes) {
            Ok(h) => h,
            Err(e) => {
                // Part of the frame may have landed: draw what is there.
                p.ticket = ticket;
                st.dirty = true;
                self.sh.wake.notify_one();
                drop(st);
                trace_in(id, waited, None, bytes.len());
                return Err(e);
            }
        };
        p.ticket = ticket;
        let seq = h.seq;
        let mut now = Vec::new();
        if drawing {
            p.pending = Some((ticket, h));
            st.since.get_or_insert(t);
        } else {
            now.push((Arc::clone(&p.out), ticket, h));
            if stalled {
                now.extend(st.take_pending());
            }
        }
        st.dirty = true;
        self.sh.wake.notify_one();
        drop(st);
        // Traced after the lock, so the trace's own writes are not counted
        // as time the painter held it.
        trace_in(id, waited, Some(seq), bytes.len());
        report(now);
        Ok(())
    }

    /// The page's look and cells. A change of font, cell or pixel ratio
    /// draws every glyph again.
    pub fn style(&self, s: Style) {
        let mut st = self.sh.st.lock();
        let regen = st.style.as_ref().is_none_or(|o| {
            (o.px, o.cw, o.ch, o.base, o.dpr) != (s.px, s.cw, s.ch, s.base, s.dpr)
                || o.face != s.face
        });
        if st.style.as_ref() == Some(&s) {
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
        #[cfg(painter)]
        let geo = self.view.as_ref().and_then(|v| v.geometry(inner_height));
        #[cfg(not(painter))]
        let geo: Option<((u32, u32), f32)> = {
            let _ = inner_height;
            None
        };
        let mut st = self.sh.st.lock();
        if let Some((size, top)) = geo {
            st.size = size;
            st.top = top;
        }
        st.places = places.iter().map(|p| (p.id, *p)).collect();
        let State { panes, places, .. } = &mut *st;
        for (id, p) in panes.iter_mut() {
            p.place = places.get(id).copied();
        }
        st.dirty = true;
        self.sh.wake.notify_one();
    }

    /// Have `f` told, once, when the painter stops for good (a GPU error,
    /// a display that keeps refusing to draw, a panic on the render
    /// thread), with the reason. If it already has, `f` runs now, on this
    /// thread; otherwise it runs on the thread that hit the failure
    /// (usually the render thread), after every unreported frame has been
    /// reported and never under the painter's lock. From then on frames are
    /// answered at once, unpainted, so the app should paint panes in the
    /// page again and call [`Gpu::close`] on the main thread to take the
    /// painter's view out of the window. A later call replaces an earlier
    /// hook that has not run.
    ///
    /// True when the painter had failed already and `f` has run, here,
    /// before this returns: the caller that is still setting the painter up
    /// can give up on it rather than hand it to a page.
    #[must_use = "true: the painter had failed already and the hook has run"]
    pub fn on_failed(&self, f: Failed) -> bool {
        let mut hook = self.sh.on_failed.lock();
        let failed = self.sh.st.lock().failed.clone();
        match failed {
            Some(why) => {
                drop(hook);
                f(why);
                true
            }
            None => {
                *hook = Some(f);
                false
            }
        }
    }

    /// The window was resized or moved to a screen with another backing
    /// scale: take the surface's size and the page's top from the window
    /// again (the page's last innerHeight stands until its next layout).
    /// Main thread only; elsewhere it does nothing.
    pub fn refresh_geometry(&self) {
        #[cfg(painter)]
        if let Some((size, top)) = self.view.as_ref().and_then(|v| v.geometry_again()) {
            let mut st = self.sh.st.lock();
            if st.size != size || st.top != top {
                st.size = size;
                st.top = top;
                st.dirty = true;
                self.sh.wake.notify_one();
            }
        }
    }

    /// Stop the painter for good now, as a GPU error would (see
    /// [`Gpu::on_failed`]): for tests, and the app's debug-build
    /// RSZ_GPU_FAIL_MS. Any thread.
    #[doc(hidden)]
    pub fn fail_now(&self, why: &str) {
        self.sh.fail(why.into());
    }

    /// Whether the painter watches that its frames reach the screen, and
    /// fails (as a GPU error would, [`Gpu::on_failed`]) when it has had
    /// something to draw for a while without one frame on screen, or, where
    /// it can read its window back (Windows), when the window does not show
    /// what it drew. On by default; turn it off when native painting was
    /// forced, so it keeps painting whatever it sees.
    pub fn set_checks(&self, on: bool) {
        let mut st = self.sh.st.lock();
        st.checks = on;
        self.sh.wake.notify_one();
    }

    /// The graphics chip the painter draws with ("" before it has one).
    pub fn adapter(&self) -> String {
        self.sh.adapter.lock().clone()
    }

    /// Why the painter stopped for good, if it has (see [`Gpu::on_failed`]).
    pub fn failed(&self) -> Option<String> {
        self.sh.st.lock().failed.clone()
    }

    /// Stop painting and take the view out of the window (the window is
    /// closing). Unreported frames are reported. Main thread only.
    pub fn close(&self) {
        let mut st = self.sh.st.lock();
        st.closed = true;
        self.sh.stall.notify_all();
        let done = st.take_pending();
        self.sh.wake.notify_one();
        drop(st);
        report(done);
        #[cfg(painter)]
        if let Some(v) = self.view.as_ref().and_then(|v| v.remove()) {
            self.sh.release_view(v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn placed(g: &Gpu, id: u32) -> Option<[f32; 4]> {
        g.sh.st.lock().panes[&id].place.map(|p| p.fill)
    }

    /// horton#1927: Hearth's drawer sends the layout as its panes mount,
    /// and each attaches to its shell after that. The layout is not sent
    /// again (it has not changed), so the pane takes its place from it.
    #[test]
    fn a_pane_added_after_its_layout_is_placed() {
        let g = Gpu {
            sh: Gpu::shared(),
            #[cfg(painter)]
            view: None,
        };
        let at = |id, x| Place {
            id,
            fill: [x, 0.0, 100.0, 50.0],
            ..Default::default()
        };
        g.layout(&[at(1, 0.0), at(2, 100.0)], 50.0);
        for id in [1, 2, 4] {
            g.add_pane(id, Arc::new(|_| {}));
        }
        assert_eq!(placed(&g, 1), Some([0.0, 0.0, 100.0, 50.0]));
        assert_eq!(placed(&g, 2), Some([100.0, 0.0, 100.0, 50.0]));
        // On a tab behind: the page did not list it.
        assert_eq!(placed(&g, 4), None);
        // Attached again under the same id, the layout unchanged.
        g.remove_pane(1);
        g.add_pane(1, Arc::new(|_| {}));
        assert_eq!(placed(&g, 1), Some([0.0, 0.0, 100.0, 50.0]));
        // No longer listed (its tab went behind), then attached again.
        g.layout(&[at(4, 0.0)], 50.0);
        assert_eq!(placed(&g, 1), None);
        g.add_pane(1, Arc::new(|_| {}));
        assert_eq!(placed(&g, 1), None);
        assert!(placed(&g, 4).is_some());
    }

    /// A painter with no window: frames, reports and failure, no drawing.
    fn headless() -> Gpu {
        Gpu {
            sh: Gpu::shared(),
            #[cfg(painter)]
            view: None,
        }
    }

    /// A frame for a 2x1 pane with this seq (from rsz-term's encoder).
    fn frame(seq: u32) -> Vec<u8> {
        use rsz_term::frame as f;
        let mut b = Vec::new();
        f::encode_header(
            &mut b,
            &f::FrameHeader {
                full: true,
                cols: 2,
                rows: 1,
                cursor_x: 0,
                cursor_y: 0,
                cursor_shape: 0,
                modes: 0,
                display_offset: 0,
                history: 0,
                seq,
                nrows: 0,
            },
        );
        f::finish_clusters(&mut b, 0, 0, &[]);
        b
    }

    /// A pane whose reports land in the returned list.
    fn pane(g: &Gpu, id: u32) -> Arc<Mutex<Vec<u32>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = Arc::clone(&seen);
        g.add_pane(id, Arc::new(move |h: &Header| s.lock().push(h.seq)));
        seen
    }

    fn drawing(g: &Gpu) {
        let mut st = g.sh.st.lock();
        st.size = (100, 100);
        st.style = Some(Style {
            void: [0; 4],
            page: [0; 4],
            selection: [0; 4],
            cursor_fill: [0; 4],
            cursor: [0; 4],
            px: 12.0,
            cw: 7.0,
            ch: 14.0,
            base: 11.0,
            dpr: 2.0,
            face: None,
        });
        assert!(st.drawing());
    }

    #[test]
    fn a_new_face_draws_every_glyph_again_and_a_colour_does_not() {
        let g = headless();
        let look = |face: Option<&str>, page: u8| Style {
            void: [0; 4],
            page: [page, 0, 0, 255],
            selection: [0; 4],
            cursor_fill: [0; 4],
            cursor: [0; 4],
            px: 12.0,
            cw: 7.0,
            ch: 14.0,
            base: 11.0,
            dpr: 2.0,
            face: face.map(Into::into),
        };
        let generation = || g.sh.st.lock().style_gen;
        g.style(look(None, 0));
        let first = generation();
        g.style(look(None, 0));
        assert_eq!(generation(), first, "the same look keeps the glyphs");
        g.style(look(None, 9));
        assert_eq!(generation(), first, "a colour keeps the glyphs");
        g.style(look(Some("Menlo"), 9));
        assert_eq!(generation(), first + 1, "a face draws them again");
        g.style(look(Some("SF Mono"), 9));
        assert_eq!(generation(), first + 2);
        g.style(look(None, 9));
        assert_eq!(generation(), first + 3, "back to the bundled face");
    }

    #[test]
    fn a_stale_report_is_dropped() {
        let n = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&n);
        let out = Out::new(Arc::new(move |_h: &Header| {
            c.fetch_add(1, Ordering::SeqCst);
        }));
        let h = grid::decode_header(&frame(1)).unwrap();
        out.deliver(2, &h);
        out.deliver(1, &h);
        out.deliver(2, &h);
        assert_eq!(n.load(Ordering::SeqCst), 1);
        out.deliver(3, &h);
        assert_eq!(n.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn frames_are_answered_at_once_while_nothing_is_drawn() {
        let g = headless();
        let seen = pane(&g, 1);
        g.frame(1, &frame(5)).unwrap();
        assert_eq!(*seen.lock(), vec![5]);
    }

    #[test]
    fn a_report_overtaken_while_hidden_is_dropped() {
        // The render thread took seq 1 to present; the window was hidden
        // before it reported, and seq 2 was answered at once. Its late
        // report of seq 1 must not reach the page after seq 2.
        let g = headless();
        let seen = pane(&g, 1);
        drawing(&g);
        g.frame(1, &frame(1)).unwrap();
        let taken = g.sh.st.lock().take_pending();
        g.set_visible(false);
        g.frame(1, &frame(2)).unwrap();
        report(taken);
        assert_eq!(*seen.lock(), vec![2]);
    }

    #[test]
    fn frames_are_answered_at_once_while_a_drawable_is_late() {
        let g = headless();
        let seen = pane(&g, 1);
        drawing(&g);
        g.frame(1, &frame(1)).unwrap();
        // A wait that has just begun holds frames back as usual...
        g.sh.st.lock().acquiring = Some(Instant::now());
        g.frame(1, &frame(2)).unwrap();
        assert!(seen.lock().is_empty());
        // ...one past STALL answers them, and later ones, at once.
        g.sh.st.lock().acquiring = Some(Instant::now() - STALL * 2);
        let other = pane(&g, 2);
        g.frame(1, &frame(3)).unwrap();
        g.frame(2, &frame(9)).unwrap();
        assert_eq!(*seen.lock(), vec![3]);
        assert_eq!(*other.lock(), vec![9]);
        // The grid has the frame: it is drawn when a drawable comes.
        assert!(g.sh.st.lock().dirty);
    }

    #[test]
    fn frames_are_answered_at_once_while_the_painter_backs_off() {
        let g = headless();
        let seen = pane(&g, 1);
        drawing(&g);
        g.frame(1, &frame(1)).unwrap();
        assert!(seen.lock().is_empty());
        // A refused drawable with a backoff to sleep out: the waiting frame
        // is answered now...
        let done = g.sh.st.lock().back_off(false, true);
        report(done);
        assert_eq!(*seen.lock(), vec![1]);
        // ...and frames that come during the sleep at once.
        g.frame(1, &frame(2)).unwrap();
        assert_eq!(*seen.lock(), vec![1, 2]);
        // The sleep is over: frames wait on the next drawable again.
        g.sh.st.lock().backed_off();
        g.frame(1, &frame(3)).unwrap();
        assert_eq!(*seen.lock(), vec![1, 2]);
        // An at-once retry that keeps them waits on with them.
        assert!(g.sh.st.lock().back_off(false, false).is_empty());
        assert_eq!(*seen.lock(), vec![1, 2]);
    }

    #[test]
    fn the_watcher_answers_frames_taken_before_a_long_wait() {
        let g = headless();
        let seen = pane(&g, 1);
        drawing(&g);
        g.frame(1, &frame(4)).unwrap();
        let sh = Arc::clone(&g.sh);
        let watcher = std::thread::spawn(move || sh.watch());
        {
            let mut st = g.sh.st.lock();
            st.acquiring = Some(Instant::now());
            g.sh.stall.notify_all();
        }
        let until = Instant::now() + Duration::from_secs(5);
        while seen.lock().is_empty() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*seen.lock(), vec![4]);
        g.close();
        watcher.join().unwrap();
    }

    #[test]
    fn a_failure_reports_pending_frames_and_tells_the_app_once() {
        let g = headless();
        let seen = pane(&g, 1);
        drawing(&g);
        g.frame(1, &frame(7)).unwrap();
        assert!(seen.lock().is_empty());
        let told = Arc::new(Mutex::new(Vec::new()));
        let t = Arc::clone(&told);
        assert!(!g.on_failed(Box::new(move |why| t.lock().push(why))));
        g.sh.fail("gpu gone".into());
        g.sh.fail("again".into());
        assert_eq!(*seen.lock(), vec![7]);
        assert_eq!(*told.lock(), vec!["gpu gone".to_string()]);
        assert_eq!(g.failed().as_deref(), Some("gpu gone"));
        // Later frames are answered at once.
        g.frame(1, &frame(8)).unwrap();
        assert_eq!(*seen.lock(), vec![7, 8]);
        let late = Arc::new(AtomicUsize::new(0));
        let l = Arc::clone(&late);
        // A hook set after the failure runs at once, and says so.
        assert!(g.on_failed(Box::new(move |_| {
            l.fetch_add(1, Ordering::SeqCst);
        })));
        assert_eq!(late.load(Ordering::SeqCst), 1);
    }

    /// horton#1929: looks that find solid black over the painter end where
    /// any failure does, at the hook the host hands painting back from
    /// (host::painter_failed logs its reason), with no pane left waiting.
    #[test]
    fn a_covered_painter_tells_the_app_why() {
        use crate::shown::{Look, MISSING_LOOKS, Watch};
        let g = headless();
        let seen = pane(&g, 1);
        drawing(&g);
        g.frame(1, &frame(7)).unwrap();
        let told = Arc::new(Mutex::new(Vec::new()));
        let t = Arc::clone(&told);
        assert!(!g.on_failed(Box::new(move |why| t.lock().push(why))));
        let mut watch = Watch::new(true);
        for _ in 0..MISSING_LOOKS {
            assert!(told.lock().is_empty());
            // As the render thread does with a look's error.
            if let Err(why) = watch.looked(std::time::Instant::now(), Look::Covered) {
                g.sh.fail(why);
            }
        }
        assert_eq!(
            *told.lock(),
            vec!["its frames are drawn but not on screen (solid black covers them)".to_string()]
        );
        assert_eq!(*seen.lock(), vec![7]);
    }

    #[test]
    fn closing_a_healthy_painter_reports_its_frames() {
        // Native painting turned off (app gpu_stop): a painter that never
        // failed is closed while it holds a frame, and frames keep coming
        // until the page takes painting back. None may wait on an ack.
        let g = headless();
        let seen = pane(&g, 1);
        drawing(&g);
        g.frame(1, &frame(3)).unwrap();
        assert!(seen.lock().is_empty());
        g.close();
        assert_eq!(*seen.lock(), vec![3]);
        assert!(g.failed().is_none());
        g.frame(1, &frame(4)).unwrap();
        assert_eq!(*seen.lock(), vec![3, 4]);
    }
}
