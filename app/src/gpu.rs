//! Native painting: each window's panes are painted natively by rsz-gpu,
//! under a see-through page, instead of on the page's canvases (macOS and
//! Windows; on by default, Settings › Look › Native painting turns it off,
//! RSZ_PAINT overrides that, see [`mode`]). The page keeps its views in
//! "external" paint mode, as with the paint worker: it measures cells,
//! places its (unseen) cursor for the IME and handles every key, pointer
//! and IME event, while frames go to the painter and never to the page.
//!
//! The host half (each window's painter, the gpu_* commands, frame
//! routing, the hand-back to the page when a painter fails) is rsz-gpu's
//! `host` module, the same one another Tauri app (Hearth) uses; main.rs
//! registers its commands. What is Suzuri's own is here: when to paint
//! natively ([`policy`]: the `paint` setting and RSZ_PAINT) and the
//! RSZ_GPU_TRACE lines.
//!
//! The painter is built with the `gpu-paint` cargo feature (default: it
//! turns on rsz-gpu's `native`), on a macOS or Windows target only, so
//! Linux and a `--no-default-features` build link no wgpu. There
//! RSZ_PAINT=gpu is logged once and the page paints as usual; the commands
//! stay registered and do nothing.

pub(crate) use rsz_gpu::host::{Painters, PanePaint, Policy, Routed};

/// This build has the native painter: the gpu-paint feature (default) on
/// macOS or Windows.
pub(crate) const AVAILABLE: bool = rsz_gpu::host::AVAILABLE;

/// How a window's panes are painted, as the page's boot.paint: "gpu" (the
/// native painter), "worker" (paint-worker.js) or "main" (the page, in
/// requestAnimationFrame). `env` is RSZ_PAINT, which overrides `setting`
/// (the `paint` key) for benches: gpu, worker, or page (also main). The
/// setting: "native" (the default, Settings' switch on), "gpu" (native,
/// forced by hand: see [`forced`]) or "page". Without a painter in the
/// build, "gpu" is "main".
pub(crate) fn mode(env: Option<&str>, setting: &str, available: bool) -> &'static str {
    let native = match env {
        Some("gpu") => true,
        Some("worker") => return "worker",
        Some("page" | "main") => false,
        _ => matches!(setting, "native" | "gpu"),
    };
    if native && available { "gpu" } else { "main" }
}

/// Native painting forced by hand: `"paint": "gpu"` in the settings file,
/// or RSZ_PAINT=gpu. Then a painter that seems to show nothing keeps
/// painting (horton#1927): no watch for frames that never reach the
/// screen, and no hand-back to the page for it. With "native" (the
/// default) it falls back to the page by itself.
pub(crate) fn forced(env: Option<&str>, setting: &str) -> bool {
    match env {
        Some("gpu") => true,
        Some("worker" | "page" | "main") => false,
        _ => setting == "gpu",
    }
}

/// The `paint` setting in the settings file now ("native" when unset).
fn setting() -> String {
    crate::config::load()
        .get("paint")
        .and_then(|v| v.as_str())
        .unwrap_or("native")
        .to_string()
}

/// Whether a painter starting now watches that its frames reach the
/// screen and falls back to the page when they don't: unless forced.
pub(crate) fn checks() -> bool {
    !forced(env_paint().as_deref(), &setting())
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
    let setting = setting();
    if env.as_deref() == Some("gpu") && !AVAILABLE {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            log::warn!(
                "RSZ_PAINT=gpu: this build has no native painter (macOS or Windows, with the gpu-paint feature); the page paints"
            )
        });
    }
    mode(env.as_deref(), &setting, AVAILABLE)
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

/// Suzuri's say over the painter (rsz-gpu's host): a window starts one
/// when [`wanted`], and steps aside by the value the page just saved
/// ([`steps_aside`]).
pub(crate) fn policy() -> Policy {
    Policy {
        start: Box::new(|| {
            if wanted() {
                Ok(())
            } else {
                Err("native painting is off (Settings › Look, or RSZ_PAINT), or this build has no native painter".into())
            }
        }),
        steps_aside: Box::new(|paint| steps_aside(env_paint().as_deref(), paint, AVAILABLE)),
    }
}

// ---- RSZ_GPU_TRACE --------------------------------------------------------

/// RSZ_GPU_TRACE: a frame left pane `id`'s core.
pub(crate) fn trace_out(id: u32) {
    if rsz_gpu::tracing() {
        rsz_gpu::trace(format_args!("{:.1} out pane={id}", rsz_gpu::now_ms()));
    }
}

/// RSZ_GPU_TRACE: the page wrote `len` bytes to pane `id`.
pub(crate) fn trace_write(id: u32, len: usize) {
    if rsz_gpu::tracing() {
        rsz_gpu::trace(format_args!(
            "{:.1} write pane={id} len={len}",
            rsz_gpu::now_ms()
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn gpu_by_hand_forces_native_painting_and_page_forces_the_page() {
        // horton#1927: "gpu" in the file is native painting with no
        // fallback; "native" (the default) falls back; "page" is the page.
        assert_eq!(mode(None, "gpu", true), "gpu");
        assert!(forced(None, "gpu"));
        assert!(!steps_aside(None, "gpu", true));
        assert_eq!(mode(None, "native", true), "gpu");
        assert!(!forced(None, "native"));
        assert_eq!(mode(None, "page", true), "main");
        assert!(!forced(None, "page"));
        assert!(steps_aside(None, "page", true));
        // RSZ_PAINT wins either way.
        assert!(forced(Some("gpu"), "native"));
        assert!(!forced(Some("page"), "gpu"));
        assert_eq!(mode(Some("page"), "gpu", true), "main");
        // No painter in the build: "gpu" by hand is the page too.
        assert_eq!(mode(None, "gpu", false), "main");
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
