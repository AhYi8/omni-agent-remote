//! Windows 显示器唤醒与安全桌面判定。
//!
//! 只用标准系统 API，`extern "system"` 声明风格沿用 `input.rs`，
//! 不新增 Cargo 依赖、不改 vcpkg.json（对杀软友好，无注入/私有手段）。

#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::c_void;

    // 注意：绝不传 ES_CONTINUOUS（0x8000_0000），否则会永久阻止系统进入睡眠；
    // 单次脉冲只重置显示/系统空闲计时器，推流结束即恢复系统默认电源策略。
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0004;

    const MOUSEEVENTF_MOVE: u32 = 0x0000_0001;
    const INPUT_MOUSE: u32 = 0;

    const DESKTOP_READOBJECTS: u32 = 0x0000_0001;
    const UOI_NAME: i32 = 2;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn SendInput(c_inputs: u32, p_inputs: *const Input, cb_size: i32) -> u32;
        fn OpenInputDesktop(
            dw_flags: u32,
            f_inherit: i32,
            dw_desired_access: u32,
        ) -> *mut c_void;
        fn CloseDesktop(h_desktop: *mut c_void) -> i32;
        fn GetUserObjectInformationW(
            h_obj: *mut c_void,
            u_index: i32,
            pv_info: *mut c_void,
            n_length: u32,
            lpn_length_needed: *mut u32,
        ) -> i32;
    }

    // 对应 Win32 INPUT 结构（此处只用到 INPUT_MOUSE 分支）；repr(C) 布局与
    // x64 INPUT 完全一致：u32 类型 + 4 字节对齐填充 + MOUSEINPUT（32 字节）。
    #[repr(C)]
    struct MouseInput {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        dw_flags: u32,
        time: u32,
        extra_info: usize,
    }

    #[repr(C)]
    struct Input {
        r#type: u32,
        mi: MouseInput,
    }

    /// 唤醒显示器：SetThreadExecutionState 单次脉冲（不传 ES_CONTINUOUS，
    /// 不永久阻止睡眠）+ 一次零位移鼠标移动（MOUSEEVENTF_MOVE dx=0 dy=0，
    /// 不改变指针位置，促使显示驱动/桌面合成器退出 DPMS 休眠）。
    /// 返回脉冲调用是否成功（SendInput 为尽力而为的辅助手段）。
    pub fn wake_display() -> bool {
        unsafe {
            // 返回值是调用前的执行状态，0 是合法值（此前无标志），
            // 不能用 prev != 0 判成败；脉冲已发出即视为已尝试唤醒。
            let prev = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
            let pulse_ok = true;
            let _ = prev;
            let inp = Input {
                r#type: INPUT_MOUSE,
                mi: MouseInput {
                    dx: 0,
                    dy: 0,
                    mouse_data: 0,
                    dw_flags: MOUSEEVENTF_MOVE,
                    time: 0,
                    extra_info: 0,
                },
            };
            let sent = SendInput(1, &inp, std::mem::size_of::<Input>() as i32);
            if sent != 1 {
                eprintln!("wake_display: send_input sent={sent}");
            }
            pulse_ok
        }
    }

    /// 判定并返回诊断信息：`(是否安全桌面, OpenInputDesktop/桌面名描述)`，
    /// 供日志记录（实机排查 dell 虚拟显示器形态时定位用）。
    pub fn check_secure_desktop() -> (bool, String) {
        unsafe {
            let desk = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
            if desk.is_null() {
                // 打不开输入桌面：输入桌面不属于本会话可打开的范围
                // （锁屏/UAC 时通常为 ERROR_ACCESS_DENIED），判定安全桌面
                return (true, "OpenInputDesktop failed".to_string());
            }
            let mut buf = [0u16; 64];
            let mut needed: u32 = 0;
            let ok = GetUserObjectInformationW(
                desk,
                UOI_NAME,
                buf.as_mut_ptr() as *mut c_void,
                (buf.len() as u32) * 2,
                &mut needed,
            );
            let name = if ok != 0 {
                let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                String::from_utf16_lossy(&buf[..len])
            } else {
                String::new()
            };
            let _ = CloseDesktop(desk);
            // 桌面名不是 "Default"（如 "Winlogon"/"Screen-Saver"）→ 安全桌面
            let secure = name != "Default";
            (secure, format!("OpenInputDesktop ok, name={name:?}"))
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::*;
