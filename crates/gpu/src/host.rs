//! The host half of native painting, for a Tauri app (the `tauri`
//! feature): each window's painter under its page, the `gpu_*` commands
//! the page calls, and the hook that routes a pane's frames to the painter
//! instead of to the page. Suzuri registers exactly these; another app
//! (Hearth) does the same. NATIVE_PAINT.md in suzuri-view (ui/view) is the
//! whole contract, page side included.
//!
//! What the app does:
//! - `.manage(Painters::new(policy))`: [`Policy`] says whether a window may
//!   start a painter (the app's own setting) and whether a value the page
//!   saved turns it off. Nothing here reads a config file.
//! - registers [`gpu_start`], [`gpu_stop`], [`gpu_style`], [`gpu_layout`],
//!   [`gpu_visible`], [`gpu_painted_seen`] and [`gpu_released`] in its
//!   `generate_handler!`, by these paths;
//! - when a pane opens, [`Painters::pane`] with the pane's Channel and an
//!   ack hook; each frame then goes to [`PanePaint::frame`] first, and to
//!   the page only when that answers [`Routed::Page`]. A pane that ends:
//!   [`PanePaint::remove`] or [`Painters::forget_pane`].
//! - a webview that is not a window of its own (a child webview, such as a
//!   drawer) closing: [`closed`]. A window's painter closes by itself.
//!
//! The page leaves its pane bodies clear while its painter runs, and keeps
//! measuring cells and handling every key, pointer and IME event; frames
//! never reach it. Once a frame is on screen the painter acks it to the
//! pane (the app's hook) and sends the page a `painted` message with its
//! header, paced by the page's `gpu_painted_seen`.
//!
//! The page reports its look ([`gpu_style`]), where each pane is
//! ([`gpu_layout`]: only the panes it lists are drawn, so page-painted
//! panes can share the window) and whether it can be seen
//! ([`gpu_visible`]).
//!
//! If the painter fails after it started ([`painter_failed`]) the window
//! goes back to page painting: the view comes out, the webview paints its
//! background again, and the page gets a `gpu-failed` event
//! (`{ label, reason, off }`), remounts its views to paint themselves and
//! calls [`gpu_released`], then asks every pane for a full frame. A value
//! that turns painting off ([`gpu_stop`]) takes the same way out.
//!
//! Without a painter (Linux, or without the `native` feature) the commands
//! stay registered and do nothing: [`gpu_start`] answers an error, so the
//! page paints as usual, and [`Painters::pane`] answers None.

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(painter)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{State, Webview};

/// This build has the native painter: macOS or Windows, with the `native`
/// feature.
pub const AVAILABLE: bool = cfg!(painter);

/// What the app decides; the painter never reads a setting itself.
pub struct Policy {
    /// [`gpu_start`] asks it before it puts a painter under a window: Ok to
    /// go ahead, or Err with why not (the page then paints as usual).
    pub start: Box<dyn Fn() -> Result<(), String> + Send + Sync>,
    /// [`gpu_stop`] asks it with the value the page just saved: true when
    /// the window's painter steps aside for it.
    pub steps_aside: Box<dyn Fn(&str) -> bool + Send + Sync>,
}

impl Default for Policy {
    /// Every window may start a painter; any value but "native" (or
    /// "gpu", native forced by hand) turns it off.
    fn default() -> Self {
        Policy {
            start: Box::new(|| Ok(())),
            steps_aside: Box::new(|paint| !matches!(paint, "native" | "gpu")),
        }
    }
}

impl Painters {
    pub fn new(policy: Policy) -> Self {
        Painters {
            policy,
            ..Default::default()
        }
    }

    /// Whether a painter that starts watches that its frames reach the
    /// screen, and hands painting back to the page when they don't (no
    /// frame on screen in time, or, on Windows, a window that does not
    /// show what it drew: `Gpu::set_checks`). Asked at each start; on
    /// without this. Answer false when native painting was forced by hand,
    /// so a painter that seems to show nothing keeps painting.
    pub fn with_checks(mut self, checks: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.checks = Some(Box::new(checks));
        self
    }
}

/// Hands a pane's ack (a frame's seq) to the pane. In Suzuri,
/// Panes::ack_or_hold: an ack that comes before the pane is in the app's
/// map is held, not lost; another app must do the same.
pub type Ack = Arc<dyn Fn(u32) + Send + Sync>;

// ---- painted messages, paced by the page --------------------------------

/// How long a `painted` message may go unconfirmed before the next one is
/// sent anyway (a page that missed one must not freeze its cursor).
#[cfg_attr(not(painter), allow(dead_code))]
const PAINTED_STALE: Duration = Duration::from_secs(1);

/// One pane's `painted` messages to the page: one in flight at a time, the
/// latest held behind it. The painter acks the pane itself, so frames never
/// wait on the page; only the page's own cursor and scroll state does, and
/// it needs just the newest header. Without this, a busy page would find a
/// queue of stale headers in its Channel.
#[derive(Debug)]
pub struct Pacer<H> {
    /// When the message in flight went out; None when none is.
    sent: Option<Instant>,
    held: Option<H>,
}

impl<H> Default for Pacer<H> {
    fn default() -> Self {
        Pacer {
            sent: None,
            held: None,
        }
    }
}

#[cfg_attr(not(painter), allow(dead_code))]
impl<H> Pacer<H> {
    /// A new header: Some to send now, None when it waits (replacing any
    /// header that waited before it).
    pub fn offer(&mut self, h: H, now: Instant) -> Option<H> {
        match self.sent {
            Some(t) if now.saturating_duration_since(t) < PAINTED_STALE => {
                self.held = Some(h);
                None
            }
            _ => {
                self.sent = Some(now);
                self.held = None;
                Some(h)
            }
        }
    }

    /// The page took the message in flight: Some header to send next.
    pub fn seen(&mut self, now: Instant) -> Option<H> {
        let next = self.held.take();
        self.sent = next.as_ref().map(|_| now);
        next
    }
}

/// The `painted` message: the pane's id (the page confirms by it, even
/// before pane_open has answered) and the page's decodeHeader fields. The
/// pane is acked already.
#[derive(Serialize, Debug, Clone, Copy, PartialEq)]
#[serde(tag = "t", rename = "painted")]
pub struct PaintedMsg {
    pub id: u32,
    pub seq: u32,
    pub cols: u16,
    pub rows: u16,
    pub cx: u16,
    pub cy: u16,
    pub shape: u8,
    pub modes: u32,
    pub offset: u32,
    pub history: u32,
}

/// One pane's Channel and pacer.
struct Slot {
    ch: Channel<InvokeResponseBody>,
    pacer: Mutex<Pacer<PaintedMsg>>,
}

impl Slot {
    fn send(&self, m: &PaintedMsg) {
        let body = serde_json::to_string(m).unwrap_or_default();
        let _ = self.ch.send(InvokeResponseBody::Json(body));
    }

    #[cfg_attr(not(painter), allow(dead_code))]
    fn offer(&self, m: PaintedMsg) {
        let out = self.pacer.lock().offer(m, Instant::now());
        if let Some(m) = out {
            self.send(&m);
        }
    }

    fn seen(&self) {
        let out = self.pacer.lock().seen(Instant::now());
        if let Some(m) = out {
            self.send(&m);
        }
    }
}

// ---- state ---------------------------------------------------------------

/// Each window's painter, by its webview's label, and each painted pane's
/// slot, by pane id. The app manages one (`.manage(Painters::new(..))`).
#[derive(Default)]
pub struct Painters {
    policy: Policy,
    #[cfg(painter)]
    windows: Mutex<HashMap<String, native::Painter>>,
    /// Painters that failed, until their page has gone back to painting
    /// (gpu_released).
    #[cfg(painter)]
    failed: Mutex<HashMap<String, native::Painter>>,
    /// The start in flight, by webview label, so `closed` can cancel it
    /// before it puts in a painter for a webview that is gone. Where it is
    /// locked with `windows`, `windows` is locked first.
    #[cfg(painter)]
    starting: Mutex<HashMap<String, Starting>>,
    #[cfg(painter)]
    next_start_id: AtomicU64,
    slots: Mutex<HashMap<u32, Arc<Slot>>>,
    /// See [`Painters::with_checks`]; None: always on.
    #[cfg_attr(not(painter), allow(dead_code))]
    checks: Option<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl Painters {
    /// A pane opening in window `label`: its painter hook, when the window
    /// has a painter. Call before the pane's shell starts (its first frame
    /// may come before the shell is in the map; `ack` holds it).
    #[cfg_attr(not(painter), allow(unused_variables))]
    pub fn pane(
        &self,
        label: &str,
        id: u32,
        ch: &Channel<InvokeResponseBody>,
        ack: Ack,
    ) -> Option<PanePaint> {
        #[cfg(painter)]
        {
            let painter = self.windows.lock().get(label).cloned()?;
            let slot = Arc::new(Slot {
                ch: ch.clone(),
                pacer: Mutex::new(Pacer::default()),
            });
            self.slots.lock().insert(id, Arc::clone(&slot));
            painter.gpu.add_pane(
                id,
                Arc::new(move |h: &crate::Header| {
                    ack(h.seq);
                    slot.offer(PaintedMsg {
                        id,
                        seq: h.seq,
                        cols: h.cols,
                        rows: h.rows,
                        cx: h.cx,
                        cy: h.cy,
                        shape: h.shape,
                        modes: h.modes,
                        offset: h.offset,
                        history: h.history,
                    });
                }),
            );
            Some(PanePaint { painter, id })
        }
        #[cfg(not(painter))]
        None
    }

    /// Pane `id` is gone (exited, or a borrowed pane closed): out of every
    /// painter.
    pub fn forget_pane(&self, id: u32) {
        self.slots.lock().remove(&id);
        #[cfg(painter)]
        {
            let all: Vec<native::Painter> = self
                .windows
                .lock()
                .values()
                .chain(self.failed.lock().values())
                .cloned()
                .collect();
            for p in all {
                p.gpu.remove_pane(id);
            }
        }
    }
}

/// What a pane's sink holds when its window has a painter. Uninhabited
/// without the `gpu-paint` feature, so `Option<PanePaint>` is always None.
#[cfg(painter)]
pub struct PanePaint {
    painter: native::Painter,
    id: u32,
}
#[cfg(not(painter))]
pub enum PanePaint {}

/// What became of a frame handed to [`PanePaint::frame`].
#[cfg_attr(not(painter), allow(dead_code))]
pub enum Routed {
    /// The painter took it.
    Painter,
    /// The painter refused it (it did not decode): ask for a full redraw.
    Refused(String),
    /// The painter is gone (it failed): the frame is the page's.
    Page,
}

impl PanePaint {
    pub fn frame(&self, bytes: &[u8]) -> Routed {
        #[cfg(painter)]
        {
            if !self.painter.routed() {
                return Routed::Page;
            }
            match self.painter.gpu.frame(self.id, bytes) {
                Ok(()) => Routed::Painter,
                Err(e) => Routed::Refused(e.to_string()),
            }
        }
        #[cfg(not(painter))]
        {
            let _ = bytes;
            match *self {}
        }
    }

    /// The pane's shell did not start, or it exited.
    pub fn remove(&self, painters: &Painters) {
        #[cfg(painter)]
        {
            painters.slots.lock().remove(&self.id);
            self.painter.gpu.remove_pane(self.id);
        }
        #[cfg(not(painter))]
        {
            let _ = painters;
            match *self {}
        }
    }
}

// ---- commands -------------------------------------------------------------

/// Put a painter under this window's page. The page awaits it before it
/// opens a pane; on an error it paints on its canvases as usual. A painter
/// that failed before this answers is an error too (the page listens for
/// gpu-failed before it calls this, for one that fails just after).
#[tauri::command]
pub async fn gpu_start(
    app: tauri::AppHandle,
    webview: Webview,
    painters: State<'_, Painters>,
    font: String,
) -> Result<(), String> {
    (painters.policy.start)()?;
    #[cfg(painter)]
    {
        let label = webview.label().to_string();
        let r = native::start(app, webview, painters.inner(), font).await;
        match &r {
            // No page is left to fall back to.
            Err(why) if why == CANCELLED => log::debug!("gpu painter in {label}: {why}"),
            Err(why) => log::warn!("paint: page (fallback: {why}) in {label}"),
            Ok(()) => {}
        }
        r
    }
    #[cfg(not(painter))]
    {
        let _ = (app, webview, painters, font);
        Err("this build has no native painter".into())
    }
}

/// Native painting was turned off (a setting, here or in another window
/// or program; `paint` is the value the page was just given, judged by
/// [`Policy::steps_aside`]): this window's painter steps aside and the page
/// paints again, through the same hand-back as a failure (gpu-failed with
/// `off`, then gpu_released). True when it did; false when painting is
/// still native (RSZ_PAINT=gpu wins over the setting) or there was no
/// painter. Turning it back on takes a new window: each open pane holds
/// its painter from when it opened.
#[tauri::command]
pub fn gpu_stop(
    app: tauri::AppHandle,
    webview: Webview,
    painters: State<'_, Painters>,
    paint: String,
) -> bool {
    if !(painters.policy.steps_aside)(&paint) {
        return false;
    }
    #[cfg(painter)]
    {
        hand_back(&app, webview.label(), "turned off in Settings", true)
    }
    #[cfg(not(painter))]
    {
        let _ = (app, webview);
        false
    }
}

#[derive(Deserialize)]
#[cfg_attr(not(painter), allow(dead_code))]
pub struct StyleIn {
    void: [u8; 4],
    page: [u8; 4],
    selection: [u8; 4],
    /// The block cursor's blended fill and the cursor colour (the page's
    /// --term-cursor-fill and --term-cursor, ui/app.js gpuStyle).
    #[serde(rename = "cursorFill")]
    cursor_fill: [u8; 4],
    cursor: [u8; 4],
    px: f32,
    cw: f32,
    ch: f32,
    base: f32,
    dpr: f32,
    /// The face picked in Settings, and whether it is the bundled one.
    #[serde(default)]
    face: String,
    #[serde(default)]
    bundled: bool,
}

#[tauri::command]
pub fn gpu_style(webview: Webview, painters: State<'_, Painters>, style: StyleIn) {
    #[cfg(painter)]
    if let Some(p) = painters.windows.lock().get(webview.label()).cloned() {
        let s = style;
        p.gpu.style(crate::Style {
            void: s.void,
            page: s.page,
            selection: s.selection,
            cursor_fill: s.cursor_fill,
            cursor: s.cursor,
            px: s.px,
            cw: s.cw,
            ch: s.ch,
            base: s.base,
            dpr: s.dpr,
            face: (!s.bundled && !s.face.is_empty()).then(|| s.face.as_str().into()),
        });
    }
    #[cfg(not(painter))]
    let _ = (webview, painters, style);
}

#[derive(Deserialize)]
#[cfg_attr(not(painter), allow(dead_code))]
pub struct PlaceIn {
    id: u32,
    fill: [f32; 4],
    cells: [f32; 2],
    /// The pane's border box, corner radius and border width, and whether
    /// it has the focus.
    #[serde(default)]
    frame: [f32; 4],
    #[serde(default)]
    radius: f32,
    #[serde(default)]
    border: f32,
    #[serde(default)]
    focused: bool,
}

/// Where every shown pane is. A sync command, so it runs on the main
/// thread, where the painter reads the window's geometry.
#[tauri::command]
pub fn gpu_layout(
    webview: Webview,
    painters: State<'_, Painters>,
    panes: Vec<PlaceIn>,
    inner_height: f32,
) {
    #[cfg(painter)]
    if let Some(p) = painters.windows.lock().get(webview.label()).cloned() {
        let places: Vec<crate::Place> = panes
            .iter()
            .map(|p| crate::Place {
                id: p.id,
                fill: p.fill,
                cells: p.cells,
                frame: p.frame,
                radius: p.radius,
                border: p.border,
                focused: p.focused,
            })
            .collect();
        p.gpu.layout(&places, inner_height);
    }
    #[cfg(not(painter))]
    let _ = (webview, painters, panes, inner_height);
}

#[tauri::command]
pub fn gpu_visible(webview: Webview, painters: State<'_, Painters>, on: bool) {
    #[cfg(painter)]
    if let Some(p) = painters.windows.lock().get(webview.label()).cloned() {
        p.gpu.set_visible(on);
    }
    #[cfg(not(painter))]
    let _ = (webview, painters, on);
}

/// The page took pane `id`'s last `painted` message: send the one held
/// behind it, if any (Pacer).
#[tauri::command]
pub fn gpu_painted_seen(painters: State<'_, Painters>, id: u32) {
    let slot = painters.slots.lock().get(&id).cloned();
    if let Some(s) = slot {
        s.seen();
    }
}

/// After a `gpu-failed` event: the page paints its panes again, so their
/// frames go to it from now on. The page asks each pane for a full frame
/// once this answers.
#[tauri::command]
pub fn gpu_released(webview: Webview, painters: State<'_, Painters>) {
    #[cfg(painter)]
    if let Some(p) = painters.failed.lock().remove(webview.label()) {
        p.release();
    }
    #[cfg(not(painter))]
    let _ = (webview, painters);
}

// ---- the painter (gpu-paint) ----------------------------------------------

/// The painter in window `label` failed after it started (its render thread
/// gave up, the device was lost): the window goes back to page painting.
/// Any thread. The webview paints its background again and the painter's
/// view comes out of the window (Gpu::close, on the main thread; frames not
/// yet reported are reported then, so no pane waits on an ack). Until the
/// page answers with gpu_released, frames still go to the closed painter,
/// which reports each at once (acked, `painted` to the page), so the page's
/// views, still in external mode, never get a frame they can't take. The
/// page then removes html.gpu, remounts its views to paint themselves and
/// asks every pane for a full frame.
#[cfg(painter)]
pub fn painter_failed(app: &tauri::AppHandle, label: &str, reason: &str) {
    hand_back(app, label, reason, false);
}

/// Webview `label` is gone, or going: its painter comes out for good, with
/// no `gpu-failed` (there is no page to tell) and no warning. Any thread
/// (the view comes out on the main thread). A painter that had failed and
/// was waiting for its page's gpu_released is dropped too, so a webview
/// opened again under the same label starts a painter of its own.
///
/// A window's painter closes by itself when the window is destroyed. A
/// webview that is not a window of its own (a child webview in a window
/// that stays, such as a drawer) has no such event: the app calls this when
/// it closes that webview. A start still in flight is cancelled: gpu_start
/// answers an error and its painter comes out again. False when the webview
/// had no painter, running or starting. Without a painter in the build it
/// does nothing.
pub fn closed(app: &tauri::AppHandle, label: &str) -> bool {
    #[cfg(painter)]
    {
        use tauri::Manager;
        let painters = app.state::<Painters>();
        let (p, cancelled_start) = take_and_cancel(
            &painters.windows,
            &painters.failed,
            &painters.starting,
            label,
        );
        let Some(p) = p else {
            return cancelled_start;
        };
        log::debug!("gpu painter in {label} closed with its webview");
        let gpu = p.gpu;
        if app.run_on_main_thread(move || gpu.close()).is_err() {
            log::debug!("gpu painter in {label}: the app is closing, its view goes with it");
        }
        true
    }
    #[cfg(not(painter))]
    {
        let _ = (app, label);
        false
    }
}

/// Webview `label`'s painter out of both maps, running or failed.
#[cfg(painter)]
fn take(painters: &Painters, label: &str) -> Option<native::Painter> {
    take_from(&painters.windows, &painters.failed, label)
}

#[cfg_attr(not(painter), allow(dead_code))]
fn take_from<V>(
    running: &Mutex<HashMap<String, V>>,
    failed: &Mutex<HashMap<String, V>>,
    label: &str,
) -> Option<V> {
    let r = running.lock().remove(label);
    let f = failed.lock().remove(label);
    r.or(f)
}

/// A start in flight.
#[cfg(painter)]
struct Starting {
    id: u64,
    /// Dropped with this, when the start ends or is cancelled: that wakes
    /// the starts that wait for it. Nothing is ever sent.
    waiting: Vec<tauri::async_runtime::Sender<()>>,
}

/// What a start finds at its label.
#[cfg(painter)]
enum Begin {
    /// A painter runs there already.
    Running,
    /// Another start is in flight: wait until this closes, then look again.
    Wait(tauri::async_runtime::Receiver<()>),
    /// This is the start, with its id.
    Go(u64),
}

/// The error of a start whose webview closed meanwhile.
#[cfg(painter)]
const CANCELLED: &str = "the webview closed while its painter was starting";

/// One start at a time per label. Two painters attached to one webview
/// would each save its background to put back, and the one closed last
/// could put an opaque background over the other.
#[cfg(painter)]
fn begin_start<V>(
    running: &Mutex<HashMap<String, V>>,
    starting: &Mutex<HashMap<String, Starting>>,
    next_id: &AtomicU64,
    label: &str,
) -> Begin {
    let running = running.lock();
    let mut starting = starting.lock();
    if running.contains_key(label) {
        return Begin::Running;
    }
    if let Some(s) = starting.get_mut(label) {
        let (tx, rx) = tauri::async_runtime::channel(1);
        s.waiting.push(tx);
        return Begin::Wait(rx);
    }
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    let waiting = Vec::new();
    starting.insert(label.to_string(), Starting { id, waiting });
    Begin::Go(id)
}

/// Start `id` has its painter: running now, or given back to be closed when
/// the start was cancelled.
#[cfg(painter)]
fn finish_start<V>(
    running: &Mutex<HashMap<String, V>>,
    starting: &Mutex<HashMap<String, Starting>>,
    label: &str,
    id: u64,
    painter: V,
) -> Result<(), V> {
    let mut running = running.lock();
    let mut starting = starting.lock();
    if starting.get(label).is_none_or(|s| s.id != id) {
        return Err(painter);
    }
    starting.remove(label);
    running.insert(label.to_string(), painter);
    Ok(())
}

/// Webview `label`'s painter out of both maps, and its start in flight
/// cancelled (true). `running` and `starting` are held together, as in
/// finish_start, so a start ending now is either before this (its painter
/// is taken here) or after it (refused).
#[cfg(painter)]
fn take_and_cancel<V>(
    running: &Mutex<HashMap<String, V>>,
    failed: &Mutex<HashMap<String, V>>,
    starting: &Mutex<HashMap<String, Starting>>,
    label: &str,
) -> (Option<V>, bool) {
    let (r, s) = {
        let mut running = running.lock();
        let mut starting = starting.lock();
        (running.remove(label), starting.remove(label).is_some())
    };
    let f = failed.lock().remove(label);
    (r.or(f), s)
}

/// Window `label`'s painter out, the page painting again: a failure
/// ([`painter_failed`]) or native painting turned off (`off`, gpu_stop).
/// False when the window had no running painter.
#[cfg(painter)]
fn hand_back(app: &tauri::AppHandle, label: &str, reason: &str, off: bool) -> bool {
    use tauri::{Emitter, Manager};
    let painters = app.state::<Painters>();
    let Some(p) = painters.windows.lock().remove(label) else {
        return false; // gone already (closed, failed or turned off before)
    };
    if off {
        log::info!("gpu painter in {label} {reason}, the page paints");
    } else {
        // The one line a report of blank terminals needs, in any app.
        log::warn!("paint: page (fallback: {reason}) in {label}");
    }
    painters.failed.lock().insert(label.to_string(), p.clone());
    let gpu = p.gpu.clone();
    if app.run_on_main_thread(move || gpu.close()).is_err() {
        log::warn!("gpu painter in {label}: could not reach the main thread to close it");
    }
    // The label too: a page listening to every target checks it is its own.
    let _ = app.emit_to(
        tauri::EventTarget::webview(label),
        "gpu-failed",
        serde_json::json!({ "label": label, "reason": reason, "off": off }),
    );
    true
}

#[cfg(painter)]
mod native {
    use super::Painters;
    use crate::Gpu;
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tauri::{Manager, Webview};

    /// How long a start may take to answer before the page paints instead
    /// (not when native painting was forced). Pages wait for it before they
    /// show a pane, so one that never answered left them with none.
    const START: Duration = Duration::from_secs(20);

    /// The start's answer, waited for at most `limit`. `gave_up` is set when
    /// nobody waits any more; the sender sends with it held, so an answer is
    /// either taken here or the sender undoes it, never lost in between.
    pub(super) fn answer<T>(
        rx: &std::sync::mpsc::Receiver<Result<T, String>>,
        limit: Option<Duration>,
        gave_up: &Mutex<bool>,
    ) -> Result<T, String> {
        use std::sync::mpsc::RecvTimeoutError::*;
        let Some(limit) = limit else {
            return rx.recv().map_err(|e| e.to_string())?;
        };
        match rx.recv_timeout(limit) {
            Ok(r) => r,
            Err(Timeout) => {
                let mut gone = gave_up.lock();
                // It may have answered just now.
                rx.try_recv().unwrap_or_else(|_| {
                    *gone = true;
                    Err(format!("its start did not answer in {} s", limit.as_secs()))
                })
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// One window's painter, and whether its panes' frames still go to it
    /// (false once the page has taken painting back after a failure).
    #[derive(Clone)]
    pub(super) struct Painter {
        pub(super) gpu: Gpu,
        routed: Arc<AtomicBool>,
    }

    impl Painter {
        pub(super) fn routed(&self) -> bool {
            self.routed.load(Ordering::Acquire)
        }

        pub(super) fn release(&self) {
            self.routed.store(false, Ordering::Release);
        }
    }

    /// The bundled face, by its built path in the page's assets (Vite names
    /// the file with a hash, so the page says which).
    fn font(app: &tauri::AppHandle, path: &str) -> Result<Vec<u8>, String> {
        if !path.ends_with(".ttf") {
            return Err(format!("{path} is not a font file"));
        }
        app.asset_resolver()
            .get(path.to_string())
            .map(|a| a.bytes)
            .ok_or_else(|| format!("the font {path} is not in the app's assets"))
    }

    /// The end of a start: Err when the painter had failed already (its
    /// hook ran in on_failed, moving it from `windows` to `failed`), with
    /// it taken out of `failed` too for the caller to release; the page is
    /// told the start failed and never paints with it, so no gpu_released
    /// will come.
    pub(super) fn settle_start<V>(
        failed: &Mutex<HashMap<String, V>>,
        label: &str,
        failed_already: bool,
    ) -> Result<(), Option<V>> {
        if failed_already {
            Err(failed.lock().remove(label))
        } else {
            Ok(())
        }
    }

    /// Ends a start that did not finish (an error on the way).
    struct StartGuard<'a> {
        starting: &'a Mutex<HashMap<String, super::Starting>>,
        label: String,
        id: u64,
    }

    impl Drop for StartGuard<'_> {
        fn drop(&mut self) {
            let mut starting = self.starting.lock();
            if starting.get(&self.label).is_some_and(|s| s.id == self.id) {
                starting.remove(&self.label);
            }
        }
    }

    pub(super) async fn start(
        app: tauri::AppHandle,
        webview: Webview,
        painters: &Painters,
        font: String,
    ) -> Result<(), String> {
        let label = webview.label().to_string();
        let start_id = loop {
            match super::begin_start(
                &painters.windows,
                &painters.starting,
                &painters.next_start_id,
                &label,
            ) {
                super::Begin::Running => return Ok(()),
                super::Begin::Wait(mut ended) => {
                    ended.recv().await;
                }
                super::Begin::Go(id) => break id,
            }
        };
        let _guard = StartGuard {
            starting: &painters.starting,
            label: label.clone(),
            id: start_id,
        };
        let font = self::font(&app, &font)?;
        let (tx, rx) = std::sync::mpsc::channel::<Result<Gpu, String>>();
        let gave_up = Arc::new(Mutex::new(false));
        let gave_up2 = Arc::clone(&gave_up);
        webview
            .with_webview(move |pw| {
                // On the main thread, with the WKWebView (macOS) or the
                // WebView2's controller (Windows). Gpu::attach is all or
                // nothing: on an error the window is as it was.
                #[cfg(target_os = "macos")]
                let r = unsafe { Gpu::attach(pw.inner(), font) };
                #[cfg(windows)]
                let r = unsafe { Gpu::attach(pw.controller(), font) };
                #[cfg(not(any(target_os = "macos", windows)))]
                let r: Result<Gpu, String> = {
                    let _ = (pw, font);
                    Err("no native painter on this system".into())
                };
                // Nobody waits any more (the page went away, or the start
                // took too long): undo it.
                let gone = gave_up2.lock();
                let late = if *gone {
                    Some(r)
                } else {
                    tx.send(r).err().map(|e| e.0)
                };
                drop(gone);
                if let Some(Ok(g)) = late {
                    g.close();
                }
            })
            .map_err(|e| e.to_string())?;
        // horton#1927: it watches that its frames reach the screen, and that
        // its start answers, unless native painting was forced. A start that
        // answers too late finds nobody waiting and is undone (above).
        let checks = painters.checks.as_ref().is_none_or(|c| c());
        let gpu = tauri::async_runtime::spawn_blocking(move || {
            answer(&rx, checks.then_some(START), &gave_up)
        })
        .await
        .map_err(|e| e.to_string())??;
        gpu.set_checks(checks);
        log::info!(
            "gpu painter in {label}: started on {}{}",
            gpu.adapter(),
            if checks {
                ""
            } else {
                " (forced: no fallback to the page)"
            }
        );
        let painter = Painter {
            gpu: gpu.clone(),
            routed: Arc::new(AtomicBool::new(true)),
        };
        if let Err(stale) = super::finish_start(
            &painters.windows,
            &painters.starting,
            &label,
            start_id,
            painter,
        ) {
            let gpu = stale.gpu;
            if app.run_on_main_thread(move || gpu.close()).is_err() {
                log::debug!("gpu painter in {label}: the app is closing, its view goes with it");
            }
            return Err(super::CANCELLED.into());
        }
        // The painter stopping for good (a GPU error or lost device, a
        // display that keeps refusing drawables, a panic on its thread)
        // hands painting back to the page. Runs once, on the thread that
        // hit the failure, after every waiting frame has been reported;
        // at once, here, if the painter already failed.
        let app2 = app.clone();
        let label2 = label.clone();
        let failed_already = gpu.on_failed(Box::new(move |reason| {
            super::painter_failed(&app2, &label2, &reason)
        }));
        // It failed before it ever painted (the render thread gave up while
        // it set up): painter_failed has run, here, and its gpu-failed may
        // come before the page listens. Not a start: the page keeps painting
        // on its canvases, and the frames stay its own.
        if let Err(p) = settle_start(&painters.failed, &label, failed_already) {
            if let Some(p) = p {
                p.release();
            }
            return Err("the native painter failed as it started".into());
        }
        // Debug builds: RSZ_GPU_FAIL_MS=<ms> fails the painter that long
        // after it starts, as a lost GPU would, to watch the window hand
        // painting back to the page.
        #[cfg(debug_assertions)]
        if let Some(ms) = std::env::var("RSZ_GPU_FAIL_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            let g = gpu.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(ms));
                g.fail_now("forced by RSZ_GPU_FAIL_MS");
            });
        }
        // The window: going away takes its painter with it (a child
        // webview's host calls super::closed itself); a resize or a
        // move to a screen with another backing scale gives the painter
        // its new surface size at once (the page's layout key covers the
        // scale too, but only once it runs).
        let app2 = app.clone();
        if let Some(w) = app.get_webview_window(&label) {
            w.on_window_event(move |ev| match ev {
                tauri::WindowEvent::Destroyed => {
                    // On the main thread already: close it here, not later.
                    if let Some(p) = super::take(&app2.state::<Painters>(), &label) {
                        p.gpu.close();
                    }
                }
                tauri::WindowEvent::Resized(_) | tauri::WindowEvent::ScaleFactorChanged { .. } => {
                    let p = app2.state::<Painters>().windows.lock().get(&label).cloned();
                    if let Some(p) = p {
                        // Window events come on the main thread; hop there
                        // anyway, as the geometry is read only there.
                        let _ = app2.run_on_main_thread(move || p.gpu.refresh_geometry());
                    }
                }
                _ => {}
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    /// The keys Suzuri's page (ui/app.js gpuStyle and gpuPanes) sends, as it
    /// sends them.
    #[test]
    fn the_page_s_style_and_places_are_read_whole() {
        let s: super::StyleIn = serde_json::from_str(
            r#"{"void":[1,2,3,255],"page":[4,5,6,255],"selection":[7,8,9,80],
                "cursorFill":[200,100,50,255],"cursor":[10,20,30,255],"px":14,
                "cw":8,"ch":17,"base":13,"dpr":2,"face":"Menlo","bundled":false}"#,
        )
        .expect("style");
        assert_eq!(s.cursor_fill, [200, 100, 50, 255]);
        assert_eq!(s.cursor, [10, 20, 30, 255]);
        let p: super::PlaceIn = serde_json::from_str(
            r#"{"id":3,"fill":[1,2,3,4],"cells":[5,6],"frame":[0,1,10,20],
                "radius":8,"border":1,"focused":true}"#,
        )
        .expect("place");
        assert_eq!(
            (p.frame, p.radius, p.border, p.focused),
            ([0.0, 1.0, 10.0, 20.0], 8.0, 1.0, true)
        );
    }

    use super::*;

    #[test]
    fn the_default_policy_starts_and_steps_aside_for_anything_but_native() {
        let p = Policy::default();
        assert!((p.start)().is_ok());
        assert!((p.steps_aside)("page"));
        assert!(!(p.steps_aside)("native"));
        assert!(!(p.steps_aside)("gpu"));
    }

    #[test]
    fn the_painter_is_in_mac_and_windows_native_builds_only() {
        assert_eq!(
            AVAILABLE,
            cfg!(all(any(target_os = "macos", windows), feature = "native"))
        );
    }

    #[test]
    fn pacer_sends_the_first_at_once() {
        let mut p = Pacer::default();
        let t = Instant::now();
        assert_eq!(p.offer(1, t), Some(1));
    }

    #[test]
    fn pacer_holds_only_the_latest_while_one_is_out() {
        let mut p = Pacer::default();
        let t = Instant::now();
        assert_eq!(p.offer(1, t), Some(1));
        assert_eq!(p.offer(2, t), None);
        assert_eq!(p.offer(3, t), None);
        // The page took 1: the latest (3) goes, 2 never does.
        assert_eq!(p.seen(t), Some(3));
        // 3 is out now: nothing to send when it is seen.
        assert_eq!(p.seen(t), None);
        // Nothing out: the next goes at once.
        assert_eq!(p.offer(4, t), Some(4));
    }

    #[test]
    fn pacer_resends_after_an_unconfirmed_second() {
        let mut p = Pacer::default();
        let t = Instant::now();
        assert_eq!(p.offer(1, t), Some(1));
        assert_eq!(p.offer(2, t + Duration::from_millis(500)), None);
        // The page never confirmed 1: after PAINTED_STALE the next goes.
        assert_eq!(p.offer(3, t + PAINTED_STALE), Some(3));
        // And replaced what was held.
        assert_eq!(p.seen(t + PAINTED_STALE), None);
    }

    #[test]
    fn pacer_seen_with_nothing_out_is_harmless() {
        let mut p: Pacer<u32> = Pacer::default();
        let t = Instant::now();
        assert_eq!(p.seen(t), None);
        assert_eq!(p.offer(7, t), Some(7));
    }

    #[test]
    fn painted_message_has_the_page_fields() {
        let m = PaintedMsg {
            id: 3,
            seq: 9,
            cols: 80,
            rows: 24,
            cx: 1,
            cy: 2,
            shape: 3,
            modes: 4,
            offset: 5,
            history: 6,
        };
        let v: serde_json::Value = serde_json::to_value(m).unwrap();
        assert_eq!(v["t"], "painted");
        assert_eq!(v["id"], 3);
        assert_eq!(v["seq"], 9);
        assert_eq!(v["history"], 6);
    }

    /// A stand-in painter whose start never answers: the page is told, and
    /// the late painter finds nobody waiting (its view is taken out).
    #[cfg(painter)]
    #[test]
    fn a_start_that_never_answers_is_given_up_on() {
        use super::native::answer;
        let (tx, rx) = std::sync::mpsc::channel::<Result<u8, String>>();
        let gone = Mutex::new(false);
        let why = answer(&rx, Some(Duration::from_millis(20)), &gone).unwrap_err();
        assert!(why.contains("did not answer"), "{why}");
        assert!(*gone.lock(), "a late painter is undone by its sender");
        let gone = Mutex::new(false);
        drop(rx);
        assert!(tx.send(Ok(1)).is_err());
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Ok(7)).unwrap();
        assert_eq!(answer(&rx, Some(Duration::from_secs(1)), &gone), Ok(7));
        tx.send(Err::<u8, _>("no GPU".to_string())).unwrap();
        assert_eq!(answer(&rx, None, &gone), Err("no GPU".into()));
    }

    #[cfg(painter)]
    #[test]
    fn a_painter_that_failed_as_it_started_is_not_started() {
        use super::native::settle_start;
        let failed = Mutex::new(HashMap::from([("main".to_string(), "painter")]));
        // Not failed: started, and nothing taken.
        assert_eq!(settle_start(&failed, "main", false), Ok(()));
        assert_eq!(failed.lock().len(), 1);
        // Failed already (its hook moved it to `failed`): Err, and taken
        // back out, for gpu_start to release it.
        assert_eq!(settle_start(&failed, "main", true), Err(Some("painter")));
        assert!(failed.lock().is_empty());
        // Failed already, wherever it went: still Err.
        assert_eq!(settle_start(&failed, "main", true), Err(None));
    }

    /// host::closed takes a webview's painter out whether it was running or
    /// had failed (waiting for a gpu_released that will never come), and
    /// leaves every other webview's alone.
    #[test]
    fn a_closed_webview_leaves_neither_map_holding_its_painter() {
        let running = Mutex::new(HashMap::from([
            ("drawer-term".to_string(), "drawer"),
            ("main".to_string(), "main"),
        ]));
        let failed = Mutex::new(HashMap::new());
        assert_eq!(take_from(&running, &failed, "drawer-term"), Some("drawer"));
        assert_eq!(take_from(&running, &failed, "drawer-term"), None);
        failed
            .lock()
            .insert("drawer-term".to_string(), "failed drawer");
        assert_eq!(
            take_from(&running, &failed, "drawer-term"),
            Some("failed drawer")
        );
        assert!(failed.lock().is_empty());
        assert_eq!(running.lock().get("main"), Some(&"main"));
    }

    /// A start that is the one to go on, with its id.
    #[cfg(painter)]
    fn begun(
        running: &Mutex<HashMap<String, &'static str>>,
        starting: &Mutex<HashMap<String, Starting>>,
        next_id: &AtomicU64,
    ) -> u64 {
        match begin_start(running, starting, next_id, "drawer-term") {
            Begin::Go(id) => id,
            Begin::Running => panic!("a painter was left running"),
            Begin::Wait(_) => panic!("a start was left in flight"),
        }
    }

    #[cfg(painter)]
    #[test]
    fn closing_while_start_is_in_flight_leaves_no_stale_painter_on_reopen() {
        let running = Arc::new(Mutex::new(HashMap::<String, &'static str>::new()));
        let failed = Arc::new(Mutex::new(HashMap::<String, &'static str>::new()));
        let starting = Arc::new(Mutex::new(HashMap::new()));
        let next_id = Arc::new(AtomicU64::new(0));

        // 1. First open starts, then blocks in flight.
        let id1 = begun(&running, &starting, &next_id);
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let r1 = Arc::clone(&running);
        let s1 = Arc::clone(&starting);
        let t1 = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            hold_rx.recv().unwrap();
            finish_start(&r1, &s1, "drawer-term", id1, "stale-painter")
        });
        started_rx.recv().unwrap();

        // 2. Drawer closes while start #1 is still held open.
        let (taken, cancelled) = take_and_cancel(&running, &failed, &starting, "drawer-term");
        assert_eq!(taken, None);
        assert!(cancelled, "in-flight start should be cancelled on close");

        // 3. Drawer reopens immediately before start #1 finishes: must start a fresh painter.
        let id2 = begun(&running, &starting, &next_id);

        // 4. Start #1 finally finishes: must be rejected and not inserted.
        hold_tx.send(()).unwrap();
        assert_eq!(t1.join().unwrap(), Err("stale-painter"));
        assert_eq!(running.lock().get("drawer-term"), None);

        // 5. Start #2 finishes: inserts the fresh painter.
        assert_eq!(
            finish_start(&running, &starting, "drawer-term", id2, "fresh-painter"),
            Ok(())
        );
        assert_eq!(running.lock().get("drawer-term"), Some(&"fresh-painter"));
    }

    /// A close and the end of a start at the same time: either the start is
    /// refused (and its painter closed by the start) or the closer gets the
    /// painter. Never left running with no webview.
    #[cfg(painter)]
    fn closed_as_it_finished(hold_failed: bool) {
        let running = Mutex::new(HashMap::<String, &'static str>::new());
        let failed = Mutex::new(HashMap::<String, &'static str>::new());
        let starting = Mutex::new(HashMap::new());
        let next_id = AtomicU64::new(0);
        let id = begun(&running, &starting, &next_id);
        let both = std::sync::Barrier::new(2);
        let held = hold_failed.then(|| failed.lock());
        let (taken, finished) = std::thread::scope(|s| {
            let closer = s.spawn(|| {
                both.wait();
                take_and_cancel(&running, &failed, &starting, "drawer-term").0
            });
            both.wait();
            if hold_failed {
                // The closer is now as far as it gets without `failed`.
                std::thread::sleep(Duration::from_millis(50));
            }
            let finished = finish_start(&running, &starting, "drawer-term", id, "painter");
            drop(held);
            (closer.join().unwrap(), finished)
        });
        assert!(running.lock().is_empty(), "a stale painter was left behind");
        assert!(
            taken.is_some() != finished.is_err(),
            "exactly one side has the painter to close: {taken:?} {finished:?}"
        );
        assert!(starting.lock().is_empty());
    }

    #[cfg(painter)]
    #[test]
    fn a_start_that_finishes_midway_through_a_close_leaves_no_painter() {
        closed_as_it_finished(true);
    }

    #[cfg(painter)]
    #[test]
    fn a_close_and_the_end_of_a_start_at_once_leave_no_painter() {
        for _ in 0..5000 {
            closed_as_it_finished(false);
        }
    }

    /// A page that loads again while its painter starts asks a second time:
    /// that start waits for the first and uses its painter, so one webview
    /// never has two attached.
    #[cfg(painter)]
    #[test]
    fn a_second_start_waits_for_the_first_and_never_attaches_its_own() {
        let running = Mutex::new(HashMap::new());
        let failed = Mutex::new(HashMap::new());
        let starting = Mutex::new(HashMap::new());
        let next_id = AtomicU64::new(0);
        let again = || begin_start(&running, &starting, &next_id, "drawer-term");
        let wait = || match again() {
            Begin::Wait(rx) => rx,
            _ => panic!("the second start went on beside the first"),
        };

        // The first ends well: the second wakes and finds it running.
        let first = begun(&running, &starting, &next_id);
        let mut second = wait();
        assert!(
            second
                .try_recv()
                .is_err_and(|e| !format!("{e:?}").contains("Disconnected"))
        );
        finish_start(&running, &starting, "drawer-term", first, "painter").unwrap();
        assert_eq!(second.blocking_recv(), None);
        assert!(matches!(again(), Begin::Running));

        // The webview closes under both: the second wakes at once, and a
        // webview opened again starts its own.
        take_and_cancel(&running, &failed, &starting, "drawer-term");
        begun(&running, &starting, &next_id);
        let mut second = wait();
        assert_eq!(
            take_and_cancel(&running, &failed, &starting, "drawer-term"),
            (None, true)
        );
        assert_eq!(second.blocking_recv(), None);
        begun(&running, &starting, &next_id);
    }
}
