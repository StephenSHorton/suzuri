//! The native window under the webview, on Windows: what `mac.rs` does with
//! an NSView under the WKWebView.
//!
//! Tauri (wry) hosts the WebView2 in a child window of the app's window
//! (its `WRY_WEBVIEW` container); WebView2's own windows sit in it. The
//! painter adds one more child window to that container, the same size as
//! the webview and at the bottom of the container's children, and draws
//! into it with Direct3D 12 (a flip-model swap chain). With the webview's
//! default background made transparent, the desktop compositor shows the
//! painter wherever the page leaves itself clear, as macOS does with a
//! see-through WKWebView. The painter's window never takes input: it is
//! disabled and transparent to hit tests, so every click lands on the page.
//!
//! Window calls are made on the thread that owns the windows (the app's
//! main thread); the render thread only ever touches the swap chain.

use parking_lot::Mutex;
use std::mem::ManuallyDrop;
use std::num::NonZeroIsize;
use std::sync::OnceLock;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, ICoreWebView2Controller, ICoreWebView2Controller2,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClassNameW, GetWindowThreadProcessId,
    HTTRANSPARENT, HWND_BOTTOM, IsWindow, PostMessageW, RegisterClassExW, SW_HIDE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, ShowWindow, WM_CLOSE,
    WM_ERASEBKGND, WM_NCHITTEST, WM_PAINT, WNDCLASSEXW, WS_CHILD, WS_CLIPSIBLINGS, WS_DISABLED,
    WS_EX_NOACTIVATE, WS_EX_TRANSPARENT, WS_VISIBLE,
};
use windows::core::{Interface, PCWSTR, w};

/// wgpu's backend here.
pub(crate) const BACKENDS: wgpu::Backends = wgpu::Backends::DX12;

/// The painter's window class.
const CLASS: PCWSTR = w!("RszGpuView");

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

/// Whether h is still one of the painter's windows (a handle can be
/// reused once its window is gone, as when the app's window closes first).
fn ours(h: HWND) -> bool {
    if !unsafe { IsWindow(Some(h)) }.as_bool() {
        return false;
    }
    let mut name = [0u16; 32];
    let n = unsafe { GetClassNameW(h, &mut name) } as usize;
    let want = unsafe { CLASS.as_wide() };
    name.get(..n) == Some(want)
}

/// The painter's window, which only its owner thread may destroy. Dropped
/// there it is destroyed at once; dropped on another thread (the render
/// thread, as it ends), it is asked to close, which its owner does.
pub(crate) struct MainOnly(Hwnd);

impl Drop for MainOnly {
    fn drop(&mut self) {
        let h = self.0.get();
        if !ours(h) {
            return; // gone with the app's window
        }
        unsafe {
            if owns(h) {
                let _ = DestroyWindow(h);
            } else {
                // DefWindowProc answers WM_CLOSE with DestroyWindow, on the
                // window's own thread.
                let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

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

/// The painter's window and the WebView2 it sits under. Both are held
/// until [`View::remove`], which lets go of them on the owner thread: the
/// webview is never called after it is gone. Every window call is on the
/// owner thread.
pub(crate) struct View {
    /// The painter's window; taken by remove, for the painter to destroy
    /// once the render thread no longer presents into it.
    view: Mutex<Option<MainOnly>>,
    ctl: Mutex<Option<Ctl>>,
    /// The webview's default background before see_through, to put back.
    drew: Mutex<Option<COREWEBVIEW2_COLOR>>,
    /// Where the painter's window was last put in its parent: x, y, w, h.
    placed: Mutex<(i32, i32, i32, i32)>,
}

/// What the renderer draws into: the painter's window, for wgpu.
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

/// The painter's window procedure: never painted by GDI, never hit.
unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        // Clicks fall through to the windows beneath (the page is above
        // it anyway, but a gap must never swallow one).
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        // The swap chain draws it: GDI never clears or paints it.
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let _ = unsafe { ValidateRect(Some(h), None) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(h, msg, wp, lp) },
    }
}

/// Register the painter's window class, once per process.
fn register() -> Result<(), String> {
    static DONE: OnceLock<Result<(), String>> = OnceLock::new();
    DONE.get_or_init(|| {
        let module = unsafe { GetModuleHandleW(PCWSTR::null()) }.map_err(|e| e.to_string())?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(proc),
            hInstance: module.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if unsafe { RegisterClassExW(&class) } == 0 {
            return Err(format!(
                "registering the painter's window: {}",
                windows::core::Error::from_thread()
            ));
        }
        Ok(())
    })
    .clone()
}

fn bounds(c: &ICoreWebView2Controller) -> Option<(i32, i32, i32, i32)> {
    let mut b = RECT::default();
    unsafe { c.Bounds(&mut b) }.ok()?;
    Some((b.left, b.top, b.right - b.left, b.bottom - b.top))
}

impl View {
    /// Put a window under the webview that `controller` hosts, the same
    /// size. The webview still paints its background until see_through.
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
        let (x, y, w, h) = bounds(&controller).ok_or("the webview's bounds")?;
        register()?;
        let module = unsafe { GetModuleHandleW(PCWSTR::null()) }.map_err(|e| e.to_string())?;
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
                CLASS,
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WS_DISABLED | WS_CLIPSIBLINGS,
                x,
                y,
                w.max(1),
                h.max(1),
                Some(host),
                None,
                Some(module.into()),
                None,
            )
        }
        .map_err(|e| format!("the painter's window: {e}"))?;
        // Under the webview's own windows.
        let view = MainOnly(Hwnd::new(hwnd));
        unsafe {
            SetWindowPos(
                hwnd,
                Some(HWND_BOTTOM),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        }
        .map_err(|e| format!("placing the painter's window: {e}"))?;
        Ok((
            View {
                view: Mutex::new(Some(view)),
                ctl: Mutex::new(Some(Ctl {
                    c: ManuallyDrop::new(controller),
                    owner: unsafe { GetCurrentThreadId() },
                })),
                drew: Mutex::new(None),
                placed: Mutex::new((x, y, w, h)),
            },
            Target(hwnd.0 as isize),
        ))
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
        unsafe { c2.SetDefaultBackgroundColor(clear) }.map_err(|e| e.to_string())
    }

    /// The surface's size in device pixels and the page's top in it, with
    /// the window kept on the webview's bounds. None off the owner thread,
    /// and once removed. The page always starts at the webview's top here
    /// (WebView2 has no title-bar inset), so `inner_height` is not needed.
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
        let b = bounds(c)?;
        let view = self.view.lock();
        let h = view.as_ref()?.0.get();
        let mut placed = self.placed.lock();
        if *placed != b {
            let (x, y, w, hh) = b;
            let moved = unsafe {
                SetWindowPos(
                    h,
                    None,
                    x,
                    y,
                    w.max(1),
                    hh.max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
            };
            if moved.is_ok() {
                *placed = b;
            }
        }
        Some(((b.2.max(0) as u32, b.3.max(0) as u32), 0.0))
    }

    /// The webview's pixel ratio (its window's DPI over 96), for tests and
    /// logs. None off the owner thread.
    #[allow(dead_code)]
    pub(crate) fn scale(&self) -> Option<f64> {
        let view = self.view.lock();
        let h = view.as_ref()?.0.get();
        owns(h).then(|| unsafe { GetDpiForWindow(h) } as f64 / 96.0)
    }

    /// Hide the painter's window, let the webview paint its background
    /// again and let go of the webview. Owner thread only; once (a later
    /// call does nothing). Returns the painter's window, hidden, for the
    /// caller to destroy once nothing presents into it.
    pub(crate) fn remove(&self) -> Option<MainOnly> {
        let ctl = {
            let mut ctl = self.ctl.lock();
            if ctl.as_ref().is_some_and(|c| c.get().is_none()) {
                return None; // not the owner thread
            }
            ctl.take()
        };
        let drew = self.drew.lock().take();
        if let Some(c) = ctl.as_ref().and_then(|c| c.get()) {
            if let (Some(drew), Ok(c2)) = (drew, c.cast::<ICoreWebView2Controller2>()) {
                let _ = unsafe { c2.SetDefaultBackgroundColor(drew) };
            }
        }
        drop(ctl);
        let view = self.view.lock().take()?;
        let h = view.0.get();
        if ours(h) && owns(h) {
            let _ = unsafe { ShowWindow(h, SW_HIDE) };
        }
        Some(view)
    }
}
