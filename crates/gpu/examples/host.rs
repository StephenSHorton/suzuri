//! The least a Tauri app other than Suzuri does to host the native painter
//! (`--features tauri`): manage the painters with its own policy, and
//! register the page's commands by their paths here. Frames are routed in
//! the app's pane code (see `pane` below). Built by `cargo build -p rsz-gpu
//! --example host --features tauri`, as the check that an outside crate
//! can; it never opens a window.

use rsz_gpu::host::{self, Painters, Policy, Routed};
use std::sync::Arc;
use tauri::ipc::{Channel, InvokeResponseBody};

/// The app's setting, as the app keeps it ("native" or "page").
fn paint_setting() -> String {
    "native".into()
}

/// A pane opening in window `label`: frames go to the painter when the
/// window has one, else to the page.
#[allow(dead_code)]
fn pane(painters: &Painters, label: &str, id: u32, ch: &Channel<InvokeResponseBody>) {
    let ack: host::Ack = Arc::new(move |seq| {
        // The app tells its pane that frames up to `seq` are painted.
        let _ = (id, seq);
    });
    let paint = painters.pane(label, id, ch, ack);
    let frame = vec![0u8; 0];
    match paint.as_ref().map(|p| p.frame(&frame)) {
        Some(Routed::Painter) => {}
        Some(Routed::Refused(_)) => { /* ask the pane for a full frame */ }
        Some(Routed::Page) | None => { /* send the frame to the page */ }
    }
    if let Some(p) = paint {
        p.remove(painters);
    }
}

/// A child webview (one that is not a window of its own, like a drawer)
/// closing: its painter comes out with it, quietly. A window's painter
/// closes by itself when the window goes.
#[allow(dead_code)]
fn child_webview_closed(app: &tauri::AppHandle, label: &str) {
    host::closed(app, label);
}

fn main() {
    let policy = Policy {
        start: Box::new(|| {
            if paint_setting() == "native" {
                Ok(())
            } else {
                Err("native painting is off".into())
            }
        }),
        steps_aside: Box::new(|paint| paint != "native"),
    };
    let _builder = tauri::Builder::<tauri::Wry>::default()
        .manage(Painters::new(policy))
        .invoke_handler(tauri::generate_handler![
            host::gpu_start,
            host::gpu_stop,
            host::gpu_style,
            host::gpu_layout,
            host::gpu_visible,
            host::gpu_painted_seen,
            host::gpu_released,
        ]);
    println!("painter in this build: {}", host::AVAILABLE);
}
