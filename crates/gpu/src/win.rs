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

// ---- the look at the window (shown.rs) ------------------------------------

/// The painter can read its window back here, to see that its frames reach
/// the screen (shown.rs).
pub(crate) const LOOKS: bool = true;

/// The webview's container, to look at what its window shows. Any thread:
/// the window calls it makes are answered by the window's own thread.
pub(crate) struct Looker(isize);

impl Target {
    pub(crate) fn looker(&self) -> Looker {
        Looker(self.0)
    }
}

/// A window read back: BGRA, top row first.
struct Shot {
    px: Vec<u8>,
    w: u32,
    h: u32,
}

/// Window `h` (`w` × `hh`) as DWM shows it (`full`: with every visual, the
/// painter's and the webview's, as PW_RENDERFULLCONTENT draws it) or as its
/// windows draw themselves without them.
fn print(h: HWND, w: i32, hh: i32, full: bool) -> Option<Shot> {
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDIBits, GetWindowDC, ReleaseDC, SelectObject,
    };
    use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
    /// PW_RENDERFULLCONTENT: what DWM composes, DirectComposition included.
    const PW_RENDERFULLCONTENT: u32 = 2;
    if w <= 0 || hh <= 0 {
        return None;
    }
    unsafe {
        let wdc = GetWindowDC(Some(h));
        if wdc.is_invalid() {
            return None;
        }
        let mdc = CreateCompatibleDC(Some(wdc));
        let bmp = CreateCompatibleBitmap(wdc, w, hh);
        let old = SelectObject(mdc, bmp.into());
        let flags = PRINT_WINDOW_FLAGS(if full { PW_RENDERFULLCONTENT } else { 0 });
        let ok = PrintWindow(h, mdc, flags).as_bool();
        SelectObject(mdc, old);
        let mut px = vec![0u8; w as usize * hh as usize * 4];
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = w;
        bi.bmiHeader.biHeight = -hh;
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        bi.bmiHeader.biCompression = BI_RGB.0;
        let rows = if ok {
            GetDIBits(
                mdc,
                bmp,
                0,
                hh as u32,
                Some(px.as_mut_ptr().cast()),
                &mut bi,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mdc);
        ReleaseDC(Some(h), wdc);
        (rows == hh).then_some(Shot {
            px,
            w: w as u32,
            h: hh as u32,
        })
    }
}

impl Looker {
    /// What the window shows where the painter drew `drawn` (its surface,
    /// in `areas`): its pixels, or what is under them (shown.rs, compare).
    pub(crate) fn look(
        &self,
        drawn: crate::shown::Image,
        areas: &[(u32, u32, u32, u32)],
    ) -> crate::shown::Look {
        use crate::shown::{Image, Look, compare};
        use windows::Win32::Foundation::POINT;
        use windows::Win32::Graphics::Gdi::ClientToScreen;
        use windows::Win32::UI::WindowsAndMessaging::{
            GA_ROOT, GetAncestor, GetWindowRect, IsIconic, IsWindowVisible,
        };
        let host = HWND(self.0 as *mut _);
        // Gone, or hidden (with its window, or by itself: a drawer).
        if !unsafe { IsWindow(Some(host)) }.as_bool() || !unsafe { IsWindowVisible(host) }.as_bool()
        {
            return Look::Unknown;
        }
        let root = unsafe { GetAncestor(host, GA_ROOT) };
        if root.is_invalid() || unsafe { IsIconic(root) }.as_bool() {
            return Look::Unknown;
        }
        let mut r = RECT::default();
        let mut o = POINT::default();
        if unsafe { GetWindowRect(root, &mut r) }.is_err()
            || !unsafe { ClientToScreen(host, &mut o) }.as_bool()
        {
            return Look::Unknown;
        }
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let (Some(shown), Some(under)) = (print(root, w, h, true), print(root, w, h, false)) else {
            return Look::Unknown;
        };
        fn img(s: &Shot) -> Image<'_> {
            Image {
                px: &s.px,
                w: s.w,
                h: s.h,
                stride: s.w as usize * 4,
                bgra: true,
            }
        }
        // Every other pixel is plenty, and keeps a big window quick.
        compare(
            drawn,
            img(&shown),
            img(&under),
            (o.x - r.left, o.y - r.top),
            areas,
            2,
        )
    }
}

#[cfg(test)]
mod tests {
    //! The look at the window on a real one (horton#1927): a stand-in
    //! painter that presents nothing, and one that presents. The window is
    //! off every screen and never takes the focus.
    //!
    //! They need a signed-in, unlocked desktop, and fail where the window
    //! cannot be read back: a skip there once passed for a pass
    //! (horton#1939). Where there is no desktop, set [`NO_DESKTOP`] to skip
    //! them.
    use super::*;
    use crate::shown::{Image, Look};
    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH, WHITE_BRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE,
        PeekMessageW, RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, WNDCLASSW,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
    };
    use windows::core::w;

    const W: u32 = 240;
    const H: u32 = 160;
    const RED: [u8; 4] = [255, 0, 0, 255];

    /// Set (to anything) where there is no desktop to show a window on.
    const NO_DESKTOP: &str = "RSZ_GPU_NO_DESKTOP";

    fn no_desktop() -> bool {
        let set = std::env::var_os(NO_DESKTOP).is_some();
        if set {
            eprintln!("{NO_DESKTOP} is set: skipping");
        }
        set
    }

    /// How long a look may go on finding nothing it can tell from.
    const TELL_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

    unsafe extern "system" fn proc_(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe { DefWindowProcW(h, m, w, l) }
    }

    fn pump(ms: u64) {
        let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        while std::time::Instant::now() < until {
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// A window off every screen, black or white, shown without the focus.
    fn window(white: bool) -> HWND {
        unsafe {
            let inst = GetModuleHandleW(None).expect("module");
            let (class, brush) = if white {
                (w!("rsz_gpu_look_test_white"), WHITE_BRUSH)
            } else {
                (w!("rsz_gpu_look_test"), BLACK_BRUSH)
            };
            let wc = WNDCLASSW {
                lpfnWndProc: Some(proc_),
                hInstance: inst.into(),
                lpszClassName: class,
                hbrBackground: HBRUSH(GetStockObject(brush).0),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let h = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                class,
                w!("rsz-gpu look test"),
                WS_POPUP,
                -32000 + 4000,
                -2000,
                W as i32,
                H as i32,
                None,
                None,
                Some(inst.into()),
                None,
            )
            .expect("window");
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
            pump(100);
            h
        }
    }

    /// What the painter drew: red all over, with the pane in the middle.
    fn drawn() -> Vec<u8> {
        RED.repeat((W * H) as usize)
    }

    /// What a look at window h finds, looking again while it cannot tell, as
    /// the painter does: the first read-back of a new window is often black
    /// all over (24 of 24 on one PC, horton#1949). Panics when no look can
    /// tell. `what` names the look in the output.
    fn look(what: &str, h: HWND, px: &[u8]) -> Look {
        let t0 = std::time::Instant::now();
        let mut looks = 0;
        loop {
            let found = look_once(h, px);
            looks += 1;
            if found != Look::Unknown {
                eprintln!("{what}: {found:?} at look {looks}");
                return found;
            }
            if t0.elapsed() >= TELL_WITHIN {
                break;
            }
            pump(100);
        }
        // What the last read-backs held, to tell a failed one from a black one.
        let held = |full| match print(h, W as i32, H as i32, full) {
            None => "failed".to_string(),
            Some(s) => {
                let lit = s.px.chunks(4).filter(|p| p[..3] != [0, 0, 0]).count();
                format!("{lit} of {} pixels not black", W * H)
            }
        };
        panic!(
            "{what}: the window could not be read back in {looks} looks \
             (as composed: {}; without its visuals: {}). Is the session locked? \
             With no desktop at all, set {NO_DESKTOP}=1 to skip.",
            held(true),
            held(false)
        );
    }

    fn look_once(h: HWND, px: &[u8]) -> Look {
        let drawn = Image {
            px,
            w: W,
            h: H,
            stride: W as usize * 4,
            bgra: false,
        };
        Looker(h.0 as isize).look(drawn, &[(20, 20, W - 40, H - 40)])
    }

    /// Present frames of one colour, `height` high, into a
    /// DirectComposition visual on window h, as the painter does. None when
    /// this computer has no Direct3D 12; anything else that fails, panics.
    fn present(
        h: HWND,
        color: wgpu::Color,
        height: u32,
    ) -> Option<(wgpu::Surface<'static>, wgpu::Device)> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: BACKENDS,
            backend_options: backend_options(),
            ..Default::default()
        });
        let target = Target(h.0 as isize);
        let surface =
            unsafe { instance.create_surface_unsafe(target.surface_target()) }.expect("surface");
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .ok()?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).expect("device");
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .expect("format");
        surface.configure(
            &device,
            &wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format,
                width: W,
                height,
                present_mode: wgpu::PresentMode::Fifo,
                alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                view_formats: vec![],
                desired_maximum_frame_latency: 1,
            },
        );
        for _ in 0..4 {
            let f = surface.get_current_texture().expect("frame");
            let view = f.texture.create_view(&Default::default());
            let mut enc = device.create_command_encoder(&Default::default());
            enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(color),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            queue.submit(Some(enc.finish()));
            f.present();
            pump(30);
        }
        pump(150);
        Some((surface, device))
    }

    #[test]
    fn a_stand_in_painter_that_presents_nothing_is_missing_and_one_that_presents_is_shown() {
        if no_desktop() {
            return;
        }
        let h = window(false);
        // It presents nothing: the window shows its own black.
        let none = look("presents nothing", h, &drawn());
        // It presents its red frames.
        let presented =
            present(h, wgpu::Color::RED, H).map(|kept| (look("presents", h, &drawn()), kept));
        unsafe {
            let _ = DestroyWindow(h);
        }
        assert_eq!(none, Look::Missing(0.0));
        let Some((shown, _kept)) = presented else {
            eprintln!("no Direct3D 12 here: skipping the presenting half");
            return;
        };
        assert_eq!(shown, Look::Shown);
    }

    /// horton#1929: solid black over a near-black terminal, in a light
    /// window. The black is a composited layer of its own, as a web view's
    /// opaque canvas is, over all but the window's last rows.
    #[test]
    fn solid_black_over_a_near_black_terminal_is_covered() {
        if no_desktop() {
            return;
        }
        let mut px = [12, 12, 16, 255].repeat((W * H) as usize);
        for y in 30..42 {
            for x in (30..110).filter(|x| x % 8 < 2) {
                let i = ((y * W + x) * 4) as usize;
                px[i..i + 3].copy_from_slice(&[200, 200, 208]);
            }
        }
        let h = window(true);
        let bare = look("bare", h, &px);
        let covered =
            present(h, wgpu::Color::BLACK, H - 20).map(|kept| (look("covered", h, &px), kept));
        unsafe {
            let _ = DestroyWindow(h);
        }
        assert_eq!(bare, Look::Missing(0.0));
        let Some((covered, _kept)) = covered else {
            eprintln!("no Direct3D 12 here: skipping the covered half");
            return;
        };
        assert_eq!(covered, Look::Covered);
    }
}
