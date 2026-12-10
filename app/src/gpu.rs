//! Native painting: each window's panes are painted natively by rsz-gpu,
//! under a see-through page, instead of on the page's canvases (macOS and
//! Windows; on
//! by default, Settings › Look › Native painting turns it off, RSZ_PAINT
//! overrides that, see [`mode`]). The page keeps its views in "external"
//! paint mode, as with the paint worker: it measures cells, places its
//! (unseen) cursor for the IME and handles every key, pointer and IME
//! event, while frames go to the painter here and never to the page; the
//! painter draws the cursor itself, blended with the cells as the page's is. Once a frame is on screen the painter acks it to the
//! pane and sends the page a `painted` message with its header.
//!
//! The page reports its look (gpu_style), where each pane is (gpu_layout)
//! and whether it can be seen (gpu_visible).
//!
//! The painter is built with the `gpu-paint` cargo feature (default), on a
//! macOS or Windows target only (build.rs's `gpu_paint` cfg), so Linux and
//! a `--no-default-features` build link no wgpu. On macOS it sits under the
//! WKWebView, on Windows under the WebView2 (rsz-gpu's mac.rs and win.rs). There RSZ_PAINT=gpu is logged
//! once and the page paints as usual; the commands below stay registered
//! and do nothing.
//!
//! If the painter fails after it started ([`painter_failed`]) the window
//! goes back to page painting: the view comes out, the webview paints its
//! background again, and the page remounts its views and asks every pane
//! for a full frame (`gpu-failed` event, then gpu_released).

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{State, Webview};

/// This build has the native painter: the gpu-paint feature (default) on
/// macOS or Windows (build.rs sets the `gpu_paint` cfg).
pub(crate) const AVAILABLE: bool = cfg!(gpu_paint);

/// How a window's panes are painted, as the page's boot.paint: "gpu" (the
/// native painter), "worker" (paint-worker.js) or "main" (the page, in
/// requestAnimationFrame). `env` is RSZ_PAINT, which overrides `setting`
/// (the `paint` key: "native" or "page") for benches: gpu, worker, or page
/// (also main). Without a painter in the build, "gpu" is "main".
pub(crate) fn mode(env: Option<&str>, setting: &str, available: bool) -> &'static str {
    let native = match env {
        Some("gpu") => true,
        Some("worker") => return "worker",
        Some("page" | "main") => false,
        _ => setting == "native",
    };
    if native && available { "gpu" } else { "main" }
}

/// RSZ_PAINT, when set.
fn env_paint() -> Option<String> {
    std::env::var("RSZ_PAINT").ok()
}

/// This process's painting now: RSZ_PAINT, else the settings file.
pub(crate) fn current_mode() -> &'static str {
    let env = env_paint();
    if env.is_none() && !AVAILABLE {
        return "main";
    }
    let cfg = crate::config::load();
    let setting = cfg
        .get("paint")
        .and_then(|v| v.as_str())
        .unwrap_or("native");
    if env.as_deref() == Some("gpu") && !AVAILABLE {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            log::warn!(
                "RSZ_PAINT=gpu: this build has no native painter (macOS or Windows, with the gpu-paint feature); the page paints"
            )
        });
    }
    mode(env.as_deref(), setting, AVAILABLE)
}

/// Whether a window's painter steps aside for `paint`, the setting the page
/// just saved ("native" or "page"): when painting is then not native.
/// RSZ_PAINT (`env`) still wins, as in [`mode`]. Decided from the saved
/// value, never by re-reading the settings file, so a file that cannot be
/// read (its default is native) cannot keep the painter on.
pub(crate) fn steps_aside(env: Option<&str>, paint: &str, available: bool) -> bool {
    mode(env, paint, available) != "gpu"
}

/// The native painter, now (see [`current_mode`]).
pub(crate) fn wanted() -> bool {
    current_mode() == "gpu"
}

/// Hands a pane's ack to the pane (main.rs Panes::ack_or_hold: an ack that
/// comes before the pane is in the map is held, not lost).
pub(crate) type Ack = Arc<dyn Fn(u32) + Send + Sync>;

// ---- painted messages, paced by the page --------------------------------

/// How long a `painted` message may go unconfirmed before the next one is
/// sent anyway (a page that missed one must not freeze its cursor).
#[cfg_attr(not(gpu_paint), allow(dead_code))]
const PAINTED_STALE: Duration = Duration::from_secs(1);

/// One pane's `painted` messages to the page: one in flight at a time, the
/// latest held behind it. The painter acks the pane itself, so frames never
/// wait on the page; only the page's own cursor and scroll state does, and
/// it needs just the newest header. Without this, a busy page would find a
/// queue of stale headers in its Channel.
#[derive(Debug)]
pub(crate) struct Pacer<H> {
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

#[cfg_attr(not(gpu_paint), allow(dead_code))]
impl<H> Pacer<H> {
    /// A new header: Some to send now, None when it waits (replacing any
    /// header that waited before it).
    pub(crate) fn offer(&mut self, h: H, now: Instant) -> Option<H> {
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
    pub(crate) fn seen(&mut self, now: Instant) -> Option<H> {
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
pub(crate) struct PaintedMsg {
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

    #[cfg_attr(not(gpu_paint), allow(dead_code))]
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
/// slot, by pane id.
#[derive(Default)]
pub(crate) struct Painters {
    #[cfg(gpu_paint)]
    windows: Mutex<HashMap<String, native::Painter>>,
    /// Painters that failed, until their page has gone back to painting
    /// (gpu_released).
    #[cfg(gpu_paint)]
    failed: Mutex<HashMap<String, native::Painter>>,
    slots: Mutex<HashMap<u32, Arc<Slot>>>,
}

impl Painters {
    /// A pane opening in window `label`: its painter hook, when the window
    /// has a painter. Call before the pane's shell starts (its first frame
    /// may come before the shell is in the map; `ack` holds it).
    #[cfg_attr(not(gpu_paint), allow(unused_variables))]
    pub(crate) fn pane(
        &self,
        label: &str,
        id: u32,
        ch: &Channel<InvokeResponseBody>,
        ack: Ack,
    ) -> Option<PanePaint> {
        #[cfg(gpu_paint)]
        {
            let painter = self.windows.lock().get(label).cloned()?;
            let slot = Arc::new(Slot {
                ch: ch.clone(),
                pacer: Mutex::new(Pacer::default()),
            });
            self.slots.lock().insert(id, Arc::clone(&slot));
            painter.gpu.add_pane(
                id,
                Arc::new(move |h: &rsz_gpu::Header| {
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
        #[cfg(not(gpu_paint))]
        None
    }

    /// Pane `id` is gone (exited, or a borrowed pane closed): out of every
    /// painter.
    pub(crate) fn forget_pane(&self, id: u32) {
        self.slots.lock().remove(&id);
        #[cfg(gpu_paint)]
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
#[cfg(gpu_paint)]
pub(crate) struct PanePaint {
    painter: native::Painter,
    id: u32,
}
#[cfg(not(gpu_paint))]
pub(crate) enum PanePaint {}

/// What became of a frame handed to [`PanePaint::frame`].
#[cfg_attr(not(gpu_paint), allow(dead_code))]
pub(crate) enum Routed {
    /// The painter took it.
    Painter,
    /// The painter refused it (it did not decode): ask for a full redraw.
    Refused(String),
    /// The painter is gone (it failed): the frame is the page's.
    Page,
}

impl PanePaint {
    pub(crate) fn frame(&self, bytes: &[u8]) -> Routed {
        #[cfg(gpu_paint)]
        {
            if !self.painter.routed() {
                return Routed::Page;
            }
            match self.painter.gpu.frame(self.id, bytes) {
                Ok(()) => Routed::Painter,
                Err(e) => Routed::Refused(e.to_string()),
            }
        }
        #[cfg(not(gpu_paint))]
        {
            let _ = bytes;
            match *self {}
        }
    }

    /// The pane's shell did not start, or it exited.
    pub(crate) fn remove(&self, painters: &Painters) {
        #[cfg(gpu_paint)]
        {
            painters.slots.lock().remove(&self.id);
            self.painter.gpu.remove_pane(self.id);
        }
        #[cfg(not(gpu_paint))]
        {
            let _ = painters;
            match *self {}
        }
    }
}

// ---- RSZ_GPU_TRACE --------------------------------------------------------

/// RSZ_GPU_TRACE: a frame left pane `id`'s core.
pub(crate) fn trace_out(id: u32) {
    #[cfg(gpu_paint)]
    if rsz_gpu::tracing() {
        rsz_gpu::trace(format_args!("{:.1} out pane={id}", rsz_gpu::now_ms()));
    }
    #[cfg(not(gpu_paint))]
    let _ = id;
}

/// RSZ_GPU_TRACE: the page wrote `len` bytes to pane `id`.
pub(crate) fn trace_write(id: u32, len: usize) {
    #[cfg(gpu_paint)]
    if rsz_gpu::tracing() {
        rsz_gpu::trace(format_args!(
            "{:.1} write pane={id} len={len}",
            rsz_gpu::now_ms()
        ));
    }
    #[cfg(not(gpu_paint))]
    let _ = (id, len);
}

// ---- commands -------------------------------------------------------------

/// Put a painter under this window's page. The page awaits it before it
/// opens a pane; on an error it paints on its canvases as usual. A painter
/// that failed before this answers is an error too (the page listens for
/// gpu-failed before it calls this, for one that fails just after).
#[tauri::command]
pub(crate) async fn gpu_start(
    app: tauri::AppHandle,
    webview: Webview,
    painters: State<'_, Painters>,
    font: String,
) -> Result<(), String> {
    if !wanted() {
        return Err(
            "native painting is off (Settings › Look, or RSZ_PAINT), or this build has no native painter"
                .into(),
        );
    }
    #[cfg(gpu_paint)]
    {
        native::start(app, webview, painters.inner(), font).await
    }
    #[cfg(not(gpu_paint))]
    {
        let _ = (app, webview, painters, font);
        Err("this build has no native painter".into())
    }
}

/// Native painting was turned off (Settings › Look, here or in another
/// window or program; `paint` is the value the page was just given, see
/// [`steps_aside`]): this window's painter steps aside and the page
/// paints again, through the same hand-back as a failure (gpu-failed with
/// `off`, then gpu_released). True when it did; false when painting is
/// still native (RSZ_PAINT=gpu wins over the setting) or there was no
/// painter. Turning it back on takes a new window: each open pane holds
/// its painter from when it opened.
#[tauri::command]
pub(crate) fn gpu_stop(app: tauri::AppHandle, webview: Webview, paint: String) -> bool {
    if !steps_aside(env_paint().as_deref(), &paint, AVAILABLE) {
        return false;
    }
    #[cfg(gpu_paint)]
    {
        hand_back(&app, webview.label(), "turned off in Settings", true)
    }
    #[cfg(not(gpu_paint))]
    {
        let _ = (app, webview);
        false
    }
}

#[derive(Deserialize)]
#[cfg_attr(not(gpu_paint), allow(dead_code))]
pub(crate) struct StyleIn {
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
pub(crate) fn gpu_style(webview: Webview, painters: State<'_, Painters>, style: StyleIn) {
    #[cfg(gpu_paint)]
    if let Some(p) = painters.windows.lock().get(webview.label()).cloned() {
        let s = style;
        p.gpu.style(rsz_gpu::Style {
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
    #[cfg(not(gpu_paint))]
    let _ = (webview, painters, style);
}

#[derive(Deserialize)]
#[cfg_attr(not(gpu_paint), allow(dead_code))]
pub(crate) struct PlaceIn {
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
pub(crate) fn gpu_layout(
    webview: Webview,
    painters: State<'_, Painters>,
    panes: Vec<PlaceIn>,
    inner_height: f32,
) {
    #[cfg(gpu_paint)]
    if let Some(p) = painters.windows.lock().get(webview.label()).cloned() {
        let places: Vec<rsz_gpu::Place> = panes
            .iter()
            .map(|p| rsz_gpu::Place {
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
    #[cfg(not(gpu_paint))]
    let _ = (webview, painters, panes, inner_height);
}

#[tauri::command]
pub(crate) fn gpu_visible(webview: Webview, painters: State<'_, Painters>, on: bool) {
    #[cfg(gpu_paint)]
    if let Some(p) = painters.windows.lock().get(webview.label()).cloned() {
        p.gpu.set_visible(on);
    }
    #[cfg(not(gpu_paint))]
    let _ = (webview, painters, on);
}

/// The page took pane `id`'s last `painted` message: send the one held
/// behind it, if any (Pacer).
#[tauri::command]
pub(crate) fn gpu_painted_seen(painters: State<'_, Painters>, id: u32) {
    let slot = painters.slots.lock().get(&id).cloned();
    if let Some(s) = slot {
        s.seen();
    }
}

/// After a `gpu-failed` event: the page paints its panes again, so their
/// frames go to it from now on. The page asks each pane for a full frame
/// once this answers.
#[tauri::command]
pub(crate) fn gpu_released(webview: Webview, painters: State<'_, Painters>) {
    #[cfg(gpu_paint)]
    if let Some(p) = painters.failed.lock().remove(webview.label()) {
        p.release();
    }
    #[cfg(not(gpu_paint))]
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
#[cfg(gpu_paint)]
pub(crate) fn painter_failed(app: &tauri::AppHandle, label: &str, reason: &str) {
    hand_back(app, label, reason, false);
}

/// Window `label`'s painter out, the page painting again: a failure
/// ([`painter_failed`]) or native painting turned off (`off`, gpu_stop).
/// False when the window had no running painter.
#[cfg(gpu_paint)]
fn hand_back(app: &tauri::AppHandle, label: &str, reason: &str, off: bool) -> bool {
    use tauri::{Emitter, Manager};
    let painters = app.state::<Painters>();
    let Some(p) = painters.windows.lock().remove(label) else {
        return false; // gone already (closed, failed or turned off before)
    };
    if off {
        log::info!("gpu painter in {label} {reason}, the page paints");
    } else {
        log::warn!("gpu painter in {label} failed, the page paints again: {reason}");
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

#[cfg(gpu_paint)]
mod native {
    use super::Painters;
    use parking_lot::Mutex;
    use rsz_gpu::Gpu;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tauri::{Manager, Webview};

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

    pub(super) async fn start(
        app: tauri::AppHandle,
        webview: Webview,
        painters: &Painters,
        font: String,
    ) -> Result<(), String> {
        let label = webview.label().to_string();
        if painters.windows.lock().contains_key(&label) {
            return Ok(());
        }
        let font = self::font(&app, &font)?;
        let (tx, rx) = std::sync::mpsc::channel::<Result<Gpu, String>>();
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
                // Nobody waits any more (the page went away): undo it.
                if let Err(std::sync::mpsc::SendError(Ok(g))) = tx.send(r) {
                    g.close();
                }
            })
            .map_err(|e| e.to_string())?;
        let gpu = tauri::async_runtime::spawn_blocking(move || rx.recv())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())??;
        let painter = Painter {
            gpu: gpu.clone(),
            routed: Arc::new(AtomicBool::new(true)),
        };
        painters.windows.lock().insert(label.clone(), painter);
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
        // The window: going away takes its painter with it; a resize or a
        // move to a screen with another backing scale gives the painter
        // its new surface size at once (the page's layout key covers the
        // scale too, but only once it runs).
        let app2 = app.clone();
        if let Some(w) = app.get_webview_window(&label) {
            w.on_window_event(move |ev| match ev {
                tauri::WindowEvent::Destroyed => {
                    let ps = app2.state::<Painters>();
                    let gone = ps.windows.lock().remove(&label);
                    let failed = ps.failed.lock().remove(&label);
                    if let Some(p) = gone.or(failed) {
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
    /// The keys ui/app.js gpuStyle and gpuPanes send, as they send them.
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

    #[cfg(gpu_paint)]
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

    #[test]
    fn native_by_default_where_there_is_a_painter() {
        assert_eq!(mode(None, "native", true), "gpu");
        assert_eq!(mode(None, "page", true), "main");
        // No painter in the build (Linux, --no-default-features).
        assert_eq!(mode(None, "native", false), "main");
        assert_eq!(mode(Some("gpu"), "page", false), "main");
    }

    #[test]
    fn turned_off_steps_aside_by_the_saved_value() {
        // The page's saved value decides, whatever the file says now.
        assert!(steps_aside(None, "page", true));
        assert!(!steps_aside(None, "native", true));
        // RSZ_PAINT=gpu still wins over the setting.
        assert!(!steps_aside(Some("gpu"), "page", true));
        assert!(steps_aside(Some("page"), "native", true));
        // No painter in the build: nothing to keep.
        assert!(steps_aside(None, "native", false));
    }

    #[test]
    fn rsz_paint_overrides_the_setting() {
        assert_eq!(mode(Some("gpu"), "page", true), "gpu");
        assert_eq!(mode(Some("page"), "native", true), "main");
        assert_eq!(mode(Some("main"), "native", true), "main");
        assert_eq!(mode(Some("worker"), "native", true), "worker");
        assert_eq!(mode(Some("worker"), "native", false), "worker");
        // Anything else: the setting decides.
        assert_eq!(mode(Some(""), "native", true), "gpu");
        assert_eq!(mode(Some("bogus"), "page", true), "main");
    }

    #[test]
    fn the_painter_is_in_mac_and_windows_builds_only() {
        assert_eq!(
            AVAILABLE,
            cfg!(all(
                any(target_os = "macos", windows),
                feature = "gpu-paint"
            ))
        );
    }
}
