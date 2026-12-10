//! The painter under the webview, on Windows: what `mac.rs` does with an
//! NSView under the WKWebView.
//!
//! Tauri (wry) hosts the WebView2 in a child window of the app's window
//! (its `WRY_WEBVIEW` container). In it sit WebView2's host window (in this
//! process) and, in that, Chromium's own window (in the browser process).
//! The painter draws with Direct3D 12 into a DirectComposition visual that
//! the container shows behind its children (wgpu's `DxgiFromVisual` swap
//! chain, made on the container). With the webview's default background
//! made transparent, the compositor shows the painter wherever the page
//! leaves itself clear, as macOS does with a see-through WKWebView.
//!
//! The catch: Windows shows a window's behind-the-children visual only where
//! no child window covers it, and the WebView2 host covers all of it; the
//! window's own (GDI) surface shows through the page instead. A child marked
//! `WS_EX_TRANSPARENT` does not cut the visual out, so the painter marks the
//! container's children so while it draws, and puts their style back when
//! it is removed. Hit-testing does not change: clicks still reach the page.
//! A child window of the painter's own would not do: one under the webview
//! is cut out the same way.
//!
//! Window calls are made on the thread that owns the windows (the app's
//! main thread); the render thread only ever touches the swap chain.

use parking_lot::Mutex;
use std::mem::ManuallyDrop;
use std::num::NonZeroIsize;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, ICoreWebView2Controller, ICoreWebView2Controller2,
};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    GW_CHILD, GW_HWNDNEXT, GWL_EXSTYLE, GetWindow, GetWindowLongPtrW, GetWindowThreadProcessId,
    IsWindow, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SetWindowLongPtrW, SetWindowPos, WS_EX_TRANSPARENT,
};
use windows::core::Interface;

/// wgpu's backend here.
pub(crate) const BACKENDS: wgpu::Backends = wgpu::Backends::DX12;

/// wgpu's options here: swap chains made from a DirectComposition visual on
/// the window (behind its children), not from the window itself.
pub(crate) fn backend_options() -> wgpu::BackendOptions {
    wgpu::BackendOptions {
        dx12: wgpu::Dx12BackendOptions {
            presentation_system: wgpu::wgt::Dx12SwapchainKind::DxgiFromVisual,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Run the calling (render) thread above normal priority: the painter is
/// what you look at while you type.
pub(crate) fn boost_thread() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
}

/// A window handle as a number, so it can cross threads (an HWND is valid
/// on any thread; only some calls must be made on the thread that owns it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hwnd(isize);

impl Hwnd {
    fn new(h: HWND) -> Hwnd {
        Hwnd(h.0 as isize)
    }

    fn get(self) -> HWND {
        HWND(self.0 as *mut _)
    }
}

/// Whether the calling thread owns window h.
fn owns(h: HWND) -> bool {
    unsafe { GetWindowThreadProcessId(h, None) == GetCurrentThreadId() }
}

/// What the owner thread is left to let go of once the render thread stops
/// presenting. On Windows nothing: the composition visual goes with the
/// render thread's surface, and remove has already put the windows back.
pub(crate) struct MainOnly;

/// The WebView2 controller, a single-threaded COM object: used and released
/// only on its owner thread. Dropped anywhere else its reference is kept
/// rather than released on the wrong thread (View::remove, on the owner
/// thread, normally lets go of it first).
struct Ctl {
    c: ManuallyDrop<ICoreWebView2Controller>,
    owner: u32,
}

// Only used on its owner thread (View checks), and released there (Drop).
unsafe impl Send for Ctl {}

impl Ctl {
    fn get(&self) -> Option<&ICoreWebView2Controller> {
        (unsafe { GetCurrentThreadId() } == self.owner).then_some(&self.c)
    }
}

impl Drop for Ctl {
    fn drop(&mut self) {
        if unsafe { GetCurrentThreadId() } == self.owner {
            unsafe { ManuallyDrop::drop(&mut self.c) };
        }
    }
}

/// The webview the painter sits under, and what it changed there to show
/// through: held until [`View::remove`], which puts it all back on the
/// owner thread. The webview is never called after it is gone.
pub(crate) struct View {
    /// The webview's container: the painter's visual is behind its children.
    host: Hwnd,
    ctl: Mutex<Option<Ctl>>,
    /// The webview's default background before see_through, to put back.
    drew: Mutex<Option<COREWEBVIEW2_COLOR>>,
    /// The container's children marked WS_EX_TRANSPARENT, each with whether
    /// it already was (then it is left so).
    marked: Mutex<Vec<(Hwnd, bool)>>,
}

/// What the renderer draws into: the webview's container, for wgpu (which
/// makes the composition visual on it).
pub(crate) struct Target(isize);

impl Target {
    /// The window, for wgpu's surface.
    pub(crate) fn surface_target(&self) -> wgpu::SurfaceTargetUnsafe {
        use raw_window_handle::*;
        let hwnd = NonZeroIsize::new(self.0).expect("a window handle is never 0");
        wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: RawDisplayHandle::Windows(WindowsDisplayHandle::new()),
            raw_window_handle: RawWindowHandle::Win32(Win32WindowHandle::new(hwnd)),
        }
    }
}

fn bounds(c: &ICoreWebView2Controller) -> Option<(i32, i32, i32, i32)> {
    let mut b = RECT::default();
    unsafe { c.Bounds(&mut b) }.ok()?;
    Some((b.left, b.top, b.right - b.left, b.bottom - b.top))
}

/// The direct children of window h.
fn children(h: HWND) -> Vec<HWND> {
    let mut out = Vec::new();
    let mut next = unsafe { GetWindow(h, GW_CHILD) }.ok();
    while let Some(c) = next.filter(|c| !c.is_invalid()) {
        out.push(c);
        next = unsafe { GetWindow(c, GW_HWNDNEXT) }.ok();
    }
    out
}

/// Set or clear WS_EX_TRANSPARENT on window h.
fn set_transparent(h: HWND, on: bool) {
    let ex = unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) };
    let flag = WS_EX_TRANSPARENT.0 as isize;
    let want = if on { ex | flag } else { ex & !flag };
    if want != ex {
        unsafe {
            SetWindowLongPtrW(h, GWL_EXSTYLE, want);
            let _ = SetWindowPos(
                h,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

impl View {
    /// The painter's place under the webview that `controller` hosts. The
    /// webview still paints its background until see_through.
    pub(crate) fn under(controller: ICoreWebView2Controller) -> Result<(View, Target), String> {
        let mut host = HWND::default();
        unsafe { controller.ParentWindow(&mut host) }
            .map_err(|e| format!("the webview's window: {e}"))?;
        if host.is_invalid() {
            return Err("the webview has no window".into());
        }
        if !owns(host) {
            return Err("the painter must be attached on the webview's thread".into());
        }
        bounds(&controller).ok_or("the webview's bounds")?;
        let view = View {
            host: Hwnd::new(host),
            ctl: Mutex::new(Some(Ctl {
                c: ManuallyDrop::new(controller),
                owner: unsafe { GetCurrentThreadId() },
            })),
            drew: Mutex::new(None),
            marked: Mutex::new(Vec::new()),
        };
        view.mark();
        Ok((view, Target(host.0 as isize)))
    }

    /// Mark every child of the container WS_EX_TRANSPARENT, so none cuts
    /// the painter's visual out (one WebView2 makes later included).
    /// Owner thread only.
    fn mark(&self) {
        let mut marked = self.marked.lock();
        for c in children(self.host.get()) {
            let h = Hwnd::new(c);
            if marked.iter().any(|(m, _)| *m == h) {
                continue;
            }
            let ex = unsafe { GetWindowLongPtrW(c, GWL_EXSTYLE) };
            marked.push((h, ex & WS_EX_TRANSPARENT.0 as isize != 0));
            set_transparent(c, true);
        }
    }

    /// WebView2's default background (Tauri's backgroundColor) would cover
    /// the painter: make it transparent, so the page shows the painter
    /// wherever it leaves the page clear. remove puts it back.
    pub(crate) fn see_through(&self) -> Result<(), String> {
        let ctl = self.ctl.lock();
        let c = ctl
            .as_ref()
            .and_then(|c| c.get())
            .ok_or("the webview is gone, or this is not its thread")?;
        let c2: ICoreWebView2Controller2 = c
            .cast()
            .map_err(|e| format!("this WebView2 has no background colour: {e}"))?;
        let mut drew = self.drew.lock();
        if drew.is_none() {
            let mut was = COREWEBVIEW2_COLOR {
                A: 255,
                R: 0,
                G: 0,
                B: 0,
            };
            unsafe { c2.DefaultBackgroundColor(&mut was) }.map_err(|e| e.to_string())?;
            *drew = Some(was);
        }
        let clear = COREWEBVIEW2_COLOR {
            A: 0,
            R: 0,
            G: 0,
            B: 0,
        };
        unsafe { c2.SetDefaultBackgroundColor(clear) }.map_err(|e| e.to_string())?;
        let mut now = COREWEBVIEW2_COLOR::default();
        let _ = unsafe { c2.DefaultBackgroundColor(&mut now) };
        crate::trace(format_args!(
            "see-through: webview background alpha {}",
            now.A
        ));
        Ok(())
    }

    /// The surface's size in device pixels and the page's top in it. None
    /// off the owner thread, and once removed. The visual sits at the
    /// container's origin, where wry puts the webview; the page always
    /// starts at the webview's top here (WebView2 has no title-bar inset),
    /// so `inner_height` is not needed.
    pub(crate) fn geometry(&self, _inner_height: f32) -> Option<((u32, u32), f32)> {
        self.measure()
    }

    /// geometry, after a resize or a move to a screen with another scale.
    pub(crate) fn geometry_again(&self) -> Option<((u32, u32), f32)> {
        self.measure()
    }

    fn measure(&self) -> Option<((u32, u32), f32)> {
        let ctl = self.ctl.lock();
        let c = ctl.as_ref()?.get()?;
        let (_, _, w, h) = bounds(c)?;
        self.mark();
        Some(((w.max(0) as u32, h.max(0) as u32), 0.0))
    }

    /// The webview's pixel ratio (its window's DPI over 96), for tests and
    /// logs. None off the owner thread.
    #[allow(dead_code)]
    pub(crate) fn scale(&self) -> Option<f64> {
        let h = self.host.get();
        owns(h).then(|| unsafe { GetDpiForWindow(h) } as f64 / 96.0)
    }

    /// Let the webview paint its background again, put its windows' styles
    /// back (which hides the painter's visual at once) and let go of the
    /// webview. Owner thread only; once (a later call does nothing).
    pub(crate) fn remove(&self) -> Option<MainOnly> {
        let ctl = {
            let mut ctl = self.ctl.lock();
            ctl.as_ref()?.get()?; // None: removed, or not the owner thread
            ctl.take()
        };
        let drew = self.drew.lock().take();
        if let (Some(c), Some(drew)) = (ctl.as_ref().and_then(|c| c.get()), drew)
            && let Ok(c2) = c.cast::<ICoreWebView2Controller2>()
        {
            let _ = unsafe { c2.SetDefaultBackgroundColor(drew) };
        }
        drop(ctl);
        for (h, had) in self.marked.lock().drain(..) {
            let h = h.get();
            if !had && unsafe { IsWindow(Some(h)) }.as_bool() {
                set_transparent(h, false);
            }
        }
        Some(MainOnly)
    }
}
