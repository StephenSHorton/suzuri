//! RSZ_PAINT=gpu: each window's panes are painted natively by rsz-gpu, under
//! a see-through page, instead of on the page's canvases (macOS only; off by
//! default). The page keeps its views in "external" paint mode, as with the
//! paint worker: it measures cells, places the cursor and handles every
//! key, pointer and IME event, while frames go to the painter here and
//! never to the page. Once a frame is on screen the painter acks it to the
//! pane and sends the page a `painted` message with its header (main.rs
//! pane_sink).
//!
//! The page reports its look (gpu_style), where each pane is (gpu_layout)
//! and whether it can be seen (gpu_visible).

use parking_lot::Mutex;
use rsz_gpu::{Gpu, Place, Style};
use serde::Deserialize;
use std::collections::HashMap;
use tauri::{Manager, State, Webview};

/// Each window's painter, by its webview's label.
#[derive(Default)]
pub(crate) struct Painters(Mutex<HashMap<String, Gpu>>);

impl Painters {
    pub(crate) fn get(&self, label: &str) -> Option<Gpu> {
        self.0.lock().get(label).cloned()
    }
}

/// RSZ_PAINT=gpu, on a system that has the painter.
pub(crate) fn wanted() -> bool {
    cfg!(target_os = "macos") && std::env::var("RSZ_PAINT").is_ok_and(|v| v == "gpu")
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

/// Put a painter under this window's page. The page awaits it before it
/// opens a pane; on an error it paints on its canvases as usual.
#[tauri::command]
pub(crate) async fn gpu_start(
    app: tauri::AppHandle,
    webview: Webview,
    painters: State<'_, Painters>,
    font: String,
) -> Result<(), String> {
    if !wanted() {
        return Err("RSZ_PAINT is not gpu, or this system has no native painter".into());
    }
    let label = webview.label().to_string();
    if painters.get(&label).is_some() {
        return Ok(());
    }
    let font = self::font(&app, &font)?;
    let (tx, rx) = std::sync::mpsc::channel();
    webview
        .with_webview(move |pw| {
            // On the main thread, with the WKWebView.
            #[cfg(target_os = "macos")]
            let r = unsafe { Gpu::attach(pw.inner(), font) };
            #[cfg(not(target_os = "macos"))]
            let r: Result<Gpu, String> = {
                let _ = (pw, font);
                Err("no native painter on this system".into())
            };
            let _ = tx.send(r);
        })
        .map_err(|e| e.to_string())?;
    let gpu = tauri::async_runtime::spawn_blocking(move || rx.recv())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())??;
    painters.0.lock().insert(label.clone(), gpu);
    // The window going away takes its painter with it.
    let app2 = app.clone();
    if let Some(w) = app.get_webview_window(&label) {
        w.on_window_event(move |ev| {
            if let tauri::WindowEvent::Destroyed = ev
                && let Some(g) = app2.state::<Painters>().0.lock().remove(&label)
            {
                g.close();
            }
        });
    }
    Ok(())
}

#[derive(Deserialize)]
pub(crate) struct StyleIn {
    void: [u8; 4],
    page: [u8; 4],
    selection: [u8; 4],
    px: f32,
    cw: f32,
    ch: f32,
    base: f32,
    dpr: f32,
}

#[tauri::command]
pub(crate) fn gpu_style(webview: Webview, painters: State<'_, Painters>, style: StyleIn) {
    if let Some(g) = painters.get(webview.label()) {
        let s = style;
        g.style(Style {
            void: s.void,
            page: s.page,
            selection: s.selection,
            px: s.px,
            cw: s.cw,
            ch: s.ch,
            base: s.base,
            dpr: s.dpr,
        });
    }
}

#[derive(Deserialize)]
pub(crate) struct PlaceIn {
    id: u32,
    fill: [f32; 4],
    cells: [f32; 2],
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
    if let Some(g) = painters.get(webview.label()) {
        let places: Vec<Place> = panes
            .iter()
            .map(|p| Place {
                id: p.id,
                fill: p.fill,
                cells: p.cells,
            })
            .collect();
        g.layout(&places, inner_height);
    }
}

#[tauri::command]
pub(crate) fn gpu_visible(webview: Webview, painters: State<'_, Painters>, on: bool) {
    if let Some(g) = painters.get(webview.label()) {
        g.set_visible(on);
    }
}
