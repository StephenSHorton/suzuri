//! The native view under the webview. AppKit calls here are main thread
//! only; the render thread only ever touches the wgpu surface.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly, msg_send};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSView, NSWindowOrderingMode};
use parking_lot::Mutex;
use std::ffi::c_void;
use std::ptr::NonNull;

/// A strong reference to an AppKit view that the painter, shared across
/// threads, holds. The view is only touched on the main thread ([`get`]
/// asks for the marker), and its last release happens there too: dropped
/// on another thread, the release is sent to the main queue.
///
/// [`get`]: MainOnly::get
pub(crate) struct MainOnly(Option<Retained<NSView>>);

// Only touched on the main thread (get takes a MainThreadMarker), and
// released there (Drop).
unsafe impl Send for MainOnly {}

impl MainOnly {
    pub(crate) fn get(&self, _mtm: MainThreadMarker) -> &NSView {
        self.0.as_deref().expect("only Drop takes the view")
    }
}

impl Drop for MainOnly {
    fn drop(&mut self) {
        if MainThreadMarker::new().is_some() {
            return; // released here, as the field drops
        }
        // Held only to be dropped.
        struct Release(#[allow(dead_code)] Retained<NSView>);
        // Sent to the main queue only to be released there.
        unsafe impl Send for Release {}
        if let Some(v) = self.0.take() {
            let r = Release(v);
            dispatch2::DispatchQueue::main().exec_async(move || drop(r));
        }
    }
}

/// The painter's NSView, and the WKWebView it sits under. Both are held
/// (retained) until [`View::remove`], which lets go of them on the main
/// thread: the webview is never messaged after it is gone, and the view
/// does not leak. Every AppKit call is on the main thread.
pub(crate) struct View {
    /// The painter's view; taken by remove, for the painter to release
    /// once the render thread no longer draws into its layer.
    view: Mutex<Option<MainOnly>>,
    webview: Mutex<Option<MainOnly>>,
    /// The webview's drawsBackground before see_through, to put back.
    drew: Mutex<Option<bool>>,
    /// How far the page starts below the webview's top, in points (a
    /// webview under the title bar), from the page's last layout: a resize
    /// or scale change measures again with it.
    inset: Mutex<f64>,
}

/// What the renderer draws into: the view's handle for wgpu.
pub(crate) struct Target(pub NonNull<c_void>);
unsafe impl Send for Target {}

impl Target {
    /// The view, for wgpu's surface.
    pub(crate) fn surface_target(&self) -> wgpu::SurfaceTargetUnsafe {
        use raw_window_handle::*;
        wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: RawDisplayHandle::AppKit(AppKitDisplayHandle::new()),
            raw_window_handle: RawWindowHandle::AppKit(AppKitWindowHandle::new(self.0)),
        }
    }

    pub(crate) fn looker(&self) -> Looker {
        Looker
    }
}

/// The painter cannot read its window back here without the screen
/// recording permission, so it never looks (shown.rs): only the wait for a
/// first frame is watched.
pub(crate) const LOOKS: bool = false;

/// No look at the window on macOS (see [`LOOKS`]).
pub(crate) struct Looker;

impl Looker {
    pub(crate) fn look(
        &self,
        _drawn: crate::shown::Image,
        _areas: &[(u32, u32, u32, u32)],
    ) -> crate::shown::Look {
        crate::shown::Look::Unknown
    }
}

/// wgpu's backend here.
pub(crate) const BACKENDS: wgpu::Backends = wgpu::Backends::METAL;

/// wgpu's options here: the defaults.
pub(crate) fn backend_options() -> wgpu::BackendOptions {
    wgpu::BackendOptions::default()
}

/// Run the calling (render) thread as user-interactive: at the default
/// priority macOS lets it stall for 100-300 ms while the app is in the
/// background.
pub(crate) fn boost_thread() {
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos: u32, rel: i32) -> i32;
    }
    unsafe { pthread_set_qos_class_self_np(0x21, 0) };
}

impl View {
    /// Put a plain layer-backed NSView under `webview`, the same size. The
    /// webview still paints its background until see_through.
    ///
    /// # Safety
    /// `webview` must be a live WKWebView with a superview.
    pub(crate) unsafe fn under(webview: *mut c_void) -> Result<(View, Target), String> {
        let mtm =
            MainThreadMarker::new().ok_or("the painter must be attached on the main thread")?;
        // Held for as long as the painter is in the window (remove).
        let wv = unsafe { Retained::retain(webview as *mut NSView) }.ok_or("no webview")?;
        let parent = unsafe { wv.superview() }.ok_or("the webview has no superview")?;
        let view = NSView::initWithFrame(NSView::alloc(mtm), wv.frame());
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        view.setWantsLayer(true);
        parent.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Below, Some(&wv));
        // Valid while the View holds `view`: until remove, and the surface
        // is made from it on this thread, in attach, before then.
        let target = Target(NonNull::from(&*view).cast());
        Ok((
            View {
                view: Mutex::new(Some(MainOnly(Some(view)))),
                webview: Mutex::new(Some(MainOnly(Some(wv)))),
                drew: Mutex::new(None),
                inset: Mutex::new(0.0),
            },
            target,
        ))
    }

    /// WKWebView's own background (Tauri's backgroundColor) would cover the
    /// painter: turn it off (KVC drawsBackground, the switch Tauri's
    /// transparent windows use, macOSPrivateApi), so the page shows the
    /// painter wherever it leaves the page clear. remove puts it back.
    pub(crate) fn see_through(&self) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let web = self.webview.lock();
        let Some(wv) = web.as_ref().map(|w| w.get(mtm)) else {
            return; // removed
        };
        let mut drew = self.drew.lock();
        if drew.is_none() {
            *drew = Some(draws_background(wv).unwrap_or(true));
        }
        set_draws_background(wv, false);
    }

    /// The surface's size in device pixels and the page's top in it, with
    /// the view kept on the webview's frame. None off the main thread.
    pub(crate) fn geometry(&self, inner_height: f32) -> Option<((u32, u32), f32)> {
        let mtm = MainThreadMarker::new()?;
        let b = self.webview.lock().as_ref()?.get(mtm).bounds();
        // A webview under the title bar is taller than its page: the page
        // starts that much lower (Tauri's overlay title bar has none).
        let inset = if inner_height > 0.0 {
            (b.size.height - inner_height as f64).max(0.0)
        } else {
            0.0
        };
        *self.inset.lock() = inset;
        self.measure(inset)
    }

    /// geometry with the inset the page's last layout gave (a resize or a
    /// move to another screen, before the page reports again).
    pub(crate) fn geometry_again(&self) -> Option<((u32, u32), f32)> {
        MainThreadMarker::new()?;
        let inset = *self.inset.lock();
        self.measure(inset)
    }

    /// None off the main thread, and once removed.
    fn measure(&self, inset: f64) -> Option<((u32, u32), f32)> {
        let mtm = MainThreadMarker::new()?;
        let (view, web) = (self.view.lock(), self.webview.lock());
        let (v, w) = (view.as_ref()?.get(mtm), web.as_ref()?.get(mtm));
        if v.frame() != w.frame() {
            v.setFrame(w.frame());
        }
        let b = w.bounds();
        let scale = w
            .window()
            .map(|win| win.backingScaleFactor())
            .unwrap_or(2.0);
        Some(device_geometry(b.size.width, b.size.height, inset, scale))
    }

    /// Take the view out of the window, let the webview paint its
    /// background again and let go of the webview. Main thread only; once
    /// (a later call does nothing). Returns the painter's view, out of the
    /// window, for the caller to release once nothing draws into its layer
    /// (wgpu's surface watches the view's layer: it must outlive it).
    pub(crate) fn remove(&self) -> Option<MainOnly> {
        let mtm = MainThreadMarker::new()?;
        // Take both out first, so no lock is held across the WebKit call.
        let web = self.webview.lock().take();
        let drew = self.drew.lock().take();
        if let (Some(web), Some(drew)) = (web, drew) {
            set_draws_background(web.get(mtm), drew);
        }
        let view = self.view.lock().take()?;
        view.get(mtm).removeFromSuperview();
        Some(view)
    }
}

fn key() -> Retained<objc2_foundation::NSString> {
    objc2_foundation::NSString::from_str("drawsBackground")
}

fn draws_background(wv: &NSView) -> Option<bool> {
    let wv = wv as *const NSView as *mut AnyObject;
    let v: Option<Retained<AnyObject>> = unsafe { msg_send![wv, valueForKey: &*key()] };
    let v = v?;
    Some(unsafe { msg_send![&*v, boolValue] })
}

fn set_draws_background(wv: &NSView, on: bool) {
    let wv = wv as *const NSView as *mut AnyObject;
    let n = objc2_foundation::NSNumber::new_bool(on);
    unsafe {
        let _: () = msg_send![wv, setValue: &*n, forKey: &*key()];
    }
}

/// A webview `w` x `h` points whose page starts `inset` points down, at
/// backing `scale`: the surface in device pixels and the page's top in it.
pub(crate) fn device_geometry(w: f64, h: f64, inset: f64, scale: f64) -> ((u32, u32), f32) {
    let size = ((w * scale).round() as u32, (h * scale).round() as u32);
    (size, (inset * scale) as f32)
}

#[cfg(test)]
mod tests {
    use super::device_geometry;

    #[test]
    fn a_scale_change_changes_the_surface() {
        let retina = device_geometry(800.0, 600.0, 28.0, 2.0);
        let plain = device_geometry(800.0, 600.0, 28.0, 1.0);
        assert_eq!(retina, ((1600, 1200), 56.0));
        assert_eq!(plain, ((800, 600), 28.0));
        assert_ne!(retina, plain);
    }
}
