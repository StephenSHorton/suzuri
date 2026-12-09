//! The native view under the webview. AppKit calls here are main thread
//! only; the render thread only ever touches the wgpu surface.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly, msg_send};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSView, NSWindowOrderingMode};
use std::ffi::c_void;
use std::ptr::NonNull;

/// The painter's NSView. Held as a raw pointer so the painter can be shared
/// across threads; it is only dereferenced on the main thread.
pub(crate) struct View {
    view: NonNull<NSView>,
    webview: NonNull<NSView>,
}

// Only used on the main thread (checked with MainThreadMarker at each use).
unsafe impl Send for View {}
unsafe impl Sync for View {}

/// What the renderer draws into: the view's handle for wgpu.
pub(crate) struct Target(pub NonNull<c_void>);
unsafe impl Send for Target {}

impl View {
    /// Put a plain layer-backed NSView under `webview`, the same size, and
    /// make the webview stop painting its own background, so the page shows
    /// the painter wherever it leaves the page clear.
    ///
    /// # Safety
    /// `webview` must be a live WKWebView with a superview.
    pub(crate) unsafe fn under(webview: *mut c_void) -> Result<(View, Target), String> {
        let mtm =
            MainThreadMarker::new().ok_or("the painter must be attached on the main thread")?;
        let web = NonNull::new(webview as *mut NSView).ok_or("no webview")?;
        let wv: &NSView = unsafe { web.as_ref() };
        let parent = unsafe { wv.superview() }.ok_or("the webview has no superview")?;
        let view = NSView::initWithFrame(NSView::alloc(mtm), wv.frame());
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        view.setWantsLayer(true);
        parent.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Below, Some(wv));
        // WKWebView's own background (Tauri's backgroundColor) would cover
        // the painter: KVC drawsBackground, the switch Tauri's transparent
        // windows use (macOSPrivateApi).
        unsafe {
            let no = objc2_foundation::NSNumber::new_bool(false);
            let key = objc2_foundation::NSString::from_str("drawsBackground");
            let _: () =
                msg_send![wv as *const NSView as *mut AnyObject, setValue: &*no, forKey: &*key];
        }
        let raw = Retained::into_raw(view);
        let ptr = NonNull::new(raw).ok_or("no view")?;
        Ok((
            View {
                view: ptr,
                webview: web,
            },
            Target(ptr.cast()),
        ))
    }

    /// The surface's size in device pixels and the page's top in it, with
    /// the view kept on the webview's frame. None off the main thread.
    pub(crate) fn geometry(&self, inner_height: f32) -> Option<((u32, u32), f32)> {
        MainThreadMarker::new()?;
        let (v, w) = unsafe { (self.view.as_ref(), self.webview.as_ref()) };
        if v.frame() != w.frame() {
            v.setFrame(w.frame());
        }
        let b = w.bounds();
        let scale = w
            .window()
            .map(|win| win.backingScaleFactor())
            .unwrap_or(2.0);
        // A webview under the title bar is taller than its page: the page
        // starts that much lower (Tauri's overlay title bar has none).
        let inset = if inner_height > 0.0 {
            (b.size.height - inner_height as f64).max(0.0)
        } else {
            0.0
        };
        let size = (
            (b.size.width * scale).round() as u32,
            (b.size.height * scale).round() as u32,
        );
        Some((size, (inset * scale) as f32))
    }

    pub(crate) fn remove(&self) {
        if MainThreadMarker::new().is_none() {
            return;
        }
        unsafe { self.view.as_ref() }.removeFromSuperview();
    }
}
