//! The native view under the webview. AppKit calls here are main thread
//! only; the render thread only ever touches the wgpu surface.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly, msg_send};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSView, NSWindowOrderingMode};
use parking_lot::Mutex;
use std::ffi::c_void;
use std::ptr::NonNull;

/// The painter's NSView. Held as a raw pointer so the painter can be shared
/// across threads; it is only dereferenced on the main thread.
pub(crate) struct View {
    view: NonNull<NSView>,
    webview: NonNull<NSView>,
    /// The webview's drawsBackground before see_through, to put back.
    drew: Mutex<Option<bool>>,
    /// How far the page starts below the webview's top, in points (a
    /// webview under the title bar), from the page's last layout: a resize
    /// or scale change measures again with it.
    inset: Mutex<f64>,
}

// Only used on the main thread (checked with MainThreadMarker at each use).
unsafe impl Send for View {}
unsafe impl Sync for View {}

/// What the renderer draws into: the view's handle for wgpu.
pub(crate) struct Target(pub NonNull<c_void>);
unsafe impl Send for Target {}

impl View {
    /// Put a plain layer-backed NSView under `webview`, the same size. The
    /// webview still paints its background until see_through.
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
        let raw = Retained::into_raw(view);
        // Never null (into_raw of a Retained); nothing can fail past here.
        let ptr = unsafe { NonNull::new_unchecked(raw) };
        Ok((
            View {
                view: ptr,
                webview: web,
                drew: Mutex::new(None),
                inset: Mutex::new(0.0),
            },
            Target(ptr.cast()),
        ))
    }

    /// WKWebView's own background (Tauri's backgroundColor) would cover the
    /// painter: turn it off (KVC drawsBackground, the switch Tauri's
    /// transparent windows use, macOSPrivateApi), so the page shows the
    /// painter wherever it leaves the page clear. remove puts it back.
    pub(crate) fn see_through(&self) {
        if MainThreadMarker::new().is_none() {
            return;
        }
        let mut drew = self.drew.lock();
        if drew.is_none() {
            *drew = Some(self.draws_background().unwrap_or(true));
        }
        self.set_draws_background(false);
    }

    fn key() -> Retained<objc2_foundation::NSString> {
        objc2_foundation::NSString::from_str("drawsBackground")
    }

    fn draws_background(&self) -> Option<bool> {
        let wv = self.webview.as_ptr() as *mut AnyObject;
        let v: Option<Retained<AnyObject>> = unsafe { msg_send![wv, valueForKey: &*Self::key()] };
        let v = v?;
        Some(unsafe { msg_send![&*v, boolValue] })
    }

    fn set_draws_background(&self, on: bool) {
        let wv = self.webview.as_ptr() as *mut AnyObject;
        let n = objc2_foundation::NSNumber::new_bool(on);
        unsafe {
            let _: () = msg_send![wv, setValue: &*n, forKey: &*Self::key()];
        }
    }

    /// The surface's size in device pixels and the page's top in it, with
    /// the view kept on the webview's frame. None off the main thread.
    pub(crate) fn geometry(&self, inner_height: f32) -> Option<((u32, u32), f32)> {
        MainThreadMarker::new()?;
        let b = unsafe { self.webview.as_ref() }.bounds();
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

    fn measure(&self, inset: f64) -> Option<((u32, u32), f32)> {
        let (v, w) = unsafe { (self.view.as_ref(), self.webview.as_ref()) };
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

    /// Take the view out of the window and let the webview paint its
    /// background again. Main thread only.
    pub(crate) fn remove(&self) {
        if MainThreadMarker::new().is_none() {
            return;
        }
        if let Some(drew) = self.drew.lock().take() {
            self.set_draws_background(drew);
        }
        unsafe { self.view.as_ref() }.removeFromSuperview();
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
