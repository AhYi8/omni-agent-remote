//! Windows privacy screen overlay (WDA_EXCLUDEFROMCAPTURE, Win10 2004+).
//!
//! Creates a fullscreen topmost black layered window covering the entire
//! virtual desktop. On the physical monitor the user sees black; on WGC/DXGI
//! screen capture the OS excludes the window so the remote viewer still sees
//! the normal desktop. Dropping `PrivacyGuard` always destroys the window.

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;

    type HWND = isize;
    type HINSTANCE = isize;
    type HBRUSH = isize;
    type ATOM = u16;
    type LRESULT = isize;
    type WPARAM = usize;
    type LPARAM = isize;
    type UINT = u32;
    type DWORD = u32;
    type BOOL = i32;

    const WS_POPUP: DWORD = 0x8000_0000;
    const WS_VISIBLE: DWORD = 0x1000_0000;
    const WS_EX_TOPMOST: DWORD = 0x0000_0008;
    const WS_EX_TRANSPARENT: DWORD = 0x0000_0020;
    const WS_EX_TOOLWINDOW: DWORD = 0x0000_0080;
    const WS_EX_LAYERED: DWORD = 0x0008_0000;
    const LWA_ALPHA: DWORD = 0x0000_0002;
    const WDA_EXCLUDEFROMCAPTURE: DWORD = 0x0000_0011;
    const BLACK_BRUSH: i32 = 4;

    const SM_XVIRTUALSCREEN: i32 = 76;
    const SM_YVIRTUALSCREEN: i32 = 77;
    const SM_CXVIRTUALSCREEN: i32 = 78;
    const SM_CYVIRTUALSCREEN: i32 = 79;

    const WM_DESTROY: UINT = 0x0002;
    const WM_CLOSE: UINT = 0x0010;
    const PM_REMOVE: UINT = 0x0001;
    const SW_SHOWNOACTIVATE: i32 = 4;

    #[repr(C)]
    struct WNDCLASSW {
        style: UINT,
        lpfn_wnd_proc: Option<unsafe extern "system" fn(HWND, UINT, WPARAM, LPARAM) -> LRESULT>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: HINSTANCE,
        h_icon: isize,
        h_cursor: isize,
        hbr_background: HBRUSH,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[repr(C)]
    struct POINT {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct MSG {
        hwnd: HWND,
        message: UINT,
        w_param: WPARAM,
        l_param: LPARAM,
        time: DWORD,
        pt: POINT,
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassW(lp_wnd_class: *const WNDCLASSW) -> ATOM;
        fn CreateWindowExW(
            dw_ex_style: DWORD,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: DWORD,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: HWND,
            h_menu: isize,
            h_instance: HINSTANCE,
            lp_param: *mut c_void,
        ) -> HWND;
        fn DefWindowProcW(hwnd: HWND, msg: UINT, w_param: WPARAM, l_param: LPARAM) -> LRESULT;
        fn DestroyWindow(hwnd: HWND) -> BOOL;
        fn PostMessageW(hwnd: HWND, msg: UINT, w_param: WPARAM, l_param: LPARAM) -> BOOL;
        fn PostQuitMessage(n_exit_code: i32);
        fn PeekMessageW(lp_msg: *mut MSG, hwnd: HWND, min: UINT, max: UINT, remove: UINT) -> BOOL;
        fn TranslateMessage(lp_msg: *const MSG) -> BOOL;
        fn DispatchMessageW(lp_msg: *const MSG) -> LRESULT;
        fn ShowWindow(hwnd: HWND, cmd_show: i32) -> BOOL;
        fn SetLayeredWindowAttributes(hwnd: HWND, cr_key: DWORD, b_alpha: u8, flags: DWORD) -> BOOL;
        fn SetWindowDisplayAffinity(hwnd: HWND, dw_affinity: DWORD) -> BOOL;
        fn GetSystemMetrics(index: i32) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn GetStockObject(i: i32) -> HBRUSH;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> HINSTANCE;
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: UINT,
        w_param: WPARAM,
        l_param: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, w_param, l_param),
        }
    }

    fn wide_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct PrivacyScreen {
        active: Arc<AtomicBool>,
        hwnd: Arc<AtomicIsize>,
        handle: Option<JoinHandle<()>>,
    }

    impl PrivacyScreen {
        pub fn new() -> Self {
            Self {
                active: Arc::new(AtomicBool::new(false)),
                hwnd: Arc::new(AtomicIsize::new(0)),
                handle: None,
            }
        }

        pub fn is_enabled(&self) -> bool {
            self.active.load(Ordering::Relaxed)
        }

        pub fn set_enabled(&mut self, enable: bool) {
            if enable {
                if self.handle.is_some() {
                    return;
                }
                let active = Arc::clone(&self.active);
                let hwnd_slot = Arc::clone(&self.hwnd);
                active.store(true, Ordering::Relaxed);
                let handle = std::thread::Builder::new()
                    .name("privacy-screen".into())
                    .spawn(move || unsafe {
                        let class_name = wide_z("WinAgentPrivacyOverlay");
                        let title = wide_z("Privacy");
                        let hinst = GetModuleHandleW(std::ptr::null());
                        let wc = WNDCLASSW {
                            style: 0,
                            lpfn_wnd_proc: Some(wnd_proc),
                            cb_cls_extra: 0,
                            cb_wnd_extra: 0,
                            h_instance: hinst,
                            h_icon: 0,
                            h_cursor: 0,
                            hbr_background: GetStockObject(BLACK_BRUSH),
                            lpsz_menu_name: std::ptr::null(),
                            lpsz_class_name: class_name.as_ptr(),
                        };
                        let _ = RegisterClassW(&wc);

                        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
                        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

                        let hwnd = CreateWindowExW(
                            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED,
                            class_name.as_ptr(),
                            title.as_ptr(),
                            WS_POPUP | WS_VISIBLE,
                            vx,
                            vy,
                            vw,
                            vh,
                            0,
                            0,
                            hinst,
                            std::ptr::null_mut(),
                        );
                        if hwnd == 0 {
                            eprintln!("privacy: CreateWindowExW failed");
                            active.store(false, Ordering::Relaxed);
                            return;
                        }
                        let _ = SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
                        // Exclude overlay from WGC/DXGI screen capture (Win10 2004+).
                        let ok = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                        if ok == 0 {
                            eprintln!("privacy: SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed; aborting overlay");
                            let _ = DestroyWindow(hwnd);
                            active.store(false, Ordering::Relaxed);
                            return;
                        }
                        hwnd_slot.store(hwnd, Ordering::Relaxed);
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        eprintln!("privacy: overlay enabled ({vw}x{vh} at {vx},{vy})");

                        let mut msg = MSG {
                            hwnd: 0,
                            message: 0,
                            w_param: 0,
                            l_param: 0,
                            time: 0,
                            pt: POINT { x: 0, y: 0 },
                        };
                        while active.load(Ordering::Relaxed) {
                            while PeekMessageW(&mut msg, 0, 0, 0, PM_REMOVE) != 0 {
                                if msg.message == 0x0012 /* WM_QUIT */ {
                                    active.store(false, Ordering::Relaxed);
                                    break;
                                }
                                let _ = TranslateMessage(&msg);
                                let _ = DispatchMessageW(&msg);
                            }
                            if !active.load(Ordering::Relaxed) {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(25));
                        }
                        let h = hwnd_slot.swap(0, Ordering::Relaxed);
                        if h != 0 {
                            let _ = DestroyWindow(h);
                        }
                        eprintln!("privacy: overlay disabled");
                    })
                    .ok();
                self.handle = handle;
            } else {
                self.disable();
            }
        }

        pub fn disable(&mut self) {
            self.active.store(false, Ordering::Relaxed);
            let h = self.hwnd.load(Ordering::Relaxed);
            if h != 0 {
                unsafe {
                    let _ = PostMessageW(h, WM_CLOSE, 0, 0);
                }
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            self.hwnd.store(0, Ordering::Relaxed);
        }
    }

    impl Drop for PrivacyScreen {
        fn drop(&mut self) {
            self.disable();
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::PrivacyScreen;

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
pub struct PrivacyScreen;

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
impl PrivacyScreen {
    pub fn new() -> Self {
        Self
    }
    pub fn is_enabled(&self) -> bool {
        false
    }
    pub fn set_enabled(&mut self, _enable: bool) {}
    pub fn disable(&mut self) {}
}
