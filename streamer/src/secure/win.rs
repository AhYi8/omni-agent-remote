//! 仅声明本项目实际用到的 Win32 API，避免为高权限进程引入额外运行时依赖。

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

pub type Handle = *mut c_void;
pub const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;

#[link(name = "user32")]
extern "system" {
    pub fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> Handle;
    pub fn SetThreadDesktop(desktop: Handle) -> i32;
    pub fn CloseDesktop(desktop: Handle) -> i32;
    pub fn GetUserObjectInformationW(
        obj: Handle,
        index: i32,
        info: *mut c_void,
        len: u32,
        needed: *mut u32,
    ) -> i32;
    pub fn GetSystemMetrics(index: i32) -> i32;
    pub fn SetProcessDPIAware() -> i32;
    pub fn SendInput(count: u32, inputs: *const Input, size: i32) -> u32;
    pub fn VkKeyScanW(ch: u16) -> i16;
}

#[link(name = "kernel32")]
extern "system" {
    pub fn GetCurrentProcess() -> Handle;
    pub fn GetLastError() -> u32;
    pub fn SetLastError(code: u32);
    pub fn CloseHandle(handle: Handle) -> i32;
    pub fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
    pub fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
    pub fn TerminateProcess(handle: Handle, code: u32) -> i32;
    pub fn CreateFileMappingW(
        file: Handle,
        attrs: *mut SecurityAttributes,
        protect: u32,
        max_high: u32,
        max_low: u32,
        name: *const u16,
    ) -> Handle;
    #[allow(dead_code)]
    pub fn OpenFileMappingW(access: u32, inherit: i32, name: *const u16) -> Handle;
    pub fn MapViewOfFile(
        mapping: Handle,
        access: u32,
        off_high: u32,
        off_low: u32,
        bytes: usize,
    ) -> *mut c_void;
    pub fn UnmapViewOfFile(addr: *const c_void) -> i32;
    pub fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        max_instances: u32,
        out_size: u32,
        in_size: u32,
        timeout: u32,
        attrs: *mut SecurityAttributes,
    ) -> Handle;
    pub fn ConnectNamedPipe(handle: Handle, overlapped: *mut c_void) -> i32;
    pub fn DisconnectNamedPipe(handle: Handle) -> i32;
    pub fn ReadFile(
        handle: Handle,
        buf: *mut c_void,
        len: u32,
        read: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    pub fn WriteFile(
        handle: Handle,
        buf: *const c_void,
        len: u32,
        written: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    pub fn GetNamedPipeClientProcessId(pipe: Handle, pid: *mut u32) -> i32;
    pub fn PeekNamedPipe(
        pipe: Handle,
        buffer: *mut c_void,
        buffer_size: u32,
        bytes_read: *mut u32,
        total_available: *mut u32,
        bytes_left: *mut u32,
    ) -> i32;
    pub fn SetNamedPipeHandleState(
        pipe: Handle,
        mode: *const u32,
        max_collection_count: *const u32,
        collect_data_timeout: *const u32,
    ) -> i32;
    pub fn LocalFree(mem: *mut c_void) -> *mut c_void;
    pub fn QueryFullProcessImageNameW(
        process: Handle,
        flags: u32,
        name: *mut u16,
        len: *mut u32,
    ) -> i32;
    pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
}

#[link(name = "advapi32")]
extern "system" {
    pub fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl: *const u16,
        revision: u32,
        sd: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
    pub fn ConvertSidToStringSidW(sid: *mut c_void, string: *mut *mut u16) -> i32;
    pub fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    pub fn GetTokenInformation(
        token: Handle,
        class: u32,
        info: *mut c_void,
        len: u32,
        needed: *mut u32,
    ) -> i32;
    pub fn DuplicateTokenEx(
        token: Handle,
        access: u32,
        attrs: *mut c_void,
        level: u32,
        token_type: u32,
        out: *mut Handle,
    ) -> i32;
    pub fn SetTokenInformation(
        token: Handle,
        class: u32,
        info: *mut c_void,
        len: u32,
    ) -> i32;
    pub fn LookupPrivilegeValueW(
        system: *const u16,
        name: *const u16,
        luid: *mut Luid,
    ) -> i32;
    pub fn AdjustTokenPrivileges(
        token: Handle,
        disable_all: i32,
        new_state: *const TokenPrivileges,
        len: u32,
        previous: *mut c_void,
        return_len: *mut u32,
    ) -> i32;
    pub fn CreateProcessAsUserW(
        token: Handle,
        app: *const u16,
        cmd: *mut u16,
        proc_attrs: *mut c_void,
        thread_attrs: *mut c_void,
        inherit: i32,
        flags: u32,
        env: *mut c_void,
        cwd: *const u16,
        startup: *mut StartupInfoW,
        info: *mut ProcessInformation,
    ) -> i32;
}

#[link(name = "wtsapi32")]
extern "system" {
    pub fn WTSQueryUserToken(session: u32, token: *mut Handle) -> i32;
    pub fn WTSQuerySessionInformationW(
        server: Handle,
        session: u32,
        info_class: u32,
        buffer: *mut *mut u16,
        bytes: *mut u32,
    ) -> i32;
    pub fn WTSFreeMemory(memory: *mut c_void);
}

#[link(name = "userenv")]
extern "system" {
    pub fn CreateEnvironmentBlock(
        env: *mut *mut c_void,
        token: Handle,
        inherit: i32,
    ) -> i32;
    pub fn DestroyEnvironmentBlock(env: *mut c_void) -> i32;
}

#[repr(C)]
pub struct SecurityAttributes {
    pub length: u32,
    pub descriptor: *mut c_void,
    pub inherit: i32,
}

#[repr(C)]
pub struct StartupInfoW {
    pub cb: u32,
    pub reserved: *mut u16,
    pub desktop: *mut u16,
    pub title: *mut u16,
    pub x: u32,
    pub y: u32,
    pub x_size: u32,
    pub y_size: u32,
    pub x_chars: u32,
    pub y_chars: u32,
    pub fill: u32,
    pub flags: u32,
    pub show: u16,
    pub cb_reserved2: u16,
    pub reserved2: *mut u8,
    pub stdin: Handle,
    pub stdout: Handle,
    pub stderr: Handle,
}

#[repr(C)]
pub struct ProcessInformation {
    pub process: Handle,
    pub thread: Handle,
    pub pid: u32,
    pub tid: u32,
}

#[repr(C)]
pub struct Luid {
    pub low: u32,
    pub high: i32,
}

#[repr(C)]
pub struct TokenPrivileges {
    pub count: u32,
    pub luid: Luid,
    pub attributes: u32,
}

/// 启用当前进程令牌中的指定特权（broker 由 SYSTEM 启动时使用）。
pub fn enable_privilege(name: &str) {
    unsafe {
        let mut luid = Luid { low: 0, high: 0 };
        if LookupPrivilegeValueW(std::ptr::null(), wide(name).as_ptr(), &mut luid) == 0 {
            return;
        }
        let mut token: Handle = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), 0x0028, &mut token) == 0 {
            return;
        }
        let tp = TokenPrivileges {
            count: 1,
            luid,
            attributes: 2, // SE_PRIVILEGE_ENABLED
        };
        AdjustTokenPrivileges(token, 0, &tp, 0, std::ptr::null_mut(), std::ptr::null_mut());
        CloseHandle(token);
    }
}

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn desktop_name(handle: Handle) -> String {
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    unsafe {
        if GetUserObjectInformationW(
            handle,
            2,
            buf.as_mut_ptr() as *mut c_void,
            (buf.len() * 2) as u32,
            &mut needed,
        ) == 0
        {
            return String::new();
        }
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

pub fn check_input_desktop() -> (bool, String) {
    unsafe {
        let desk = OpenInputDesktop(0, 0, 0x0001);
        if desk.is_null() {
            return (false, format!("OpenInputDesktop failed err={}", GetLastError()));
        }
        let name = desktop_name(desk);
        CloseDesktop(desk);
        let secure = !name.is_empty() && name != "Default";
        (secure, name)
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MouseInput {
    pub dx: i32,
    pub dy: i32,
    pub mouse_data: u32,
    pub flags: u32,
    pub time: u32,
    pub extra: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct KeybdInput {
    pub vk: u16,
    pub scan: u16,
    pub flags: u32,
    pub time: u32,
    pub extra: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union InputUnion {
    pub mi: MouseInput,
    pub ki: KeybdInput,
    pub _pad: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Input {
    pub input_type: u32,
    pub data: InputUnion,
}

pub const INPUT_MOUSE: u32 = 0;
pub const INPUT_KEYBOARD: u32 = 1;
pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
pub const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
pub const KEYEVENTF_KEYUP: u32 = 0x0002;
pub const KEYEVENTF_UNICODE: u32 = 0x0004;

pub fn mouse_input(dx: i32, dy: i32, data: u32, flags: u32) -> Input {
    Input {
        input_type: INPUT_MOUSE,
        data: InputUnion {
            mi: MouseInput {
                dx,
                dy,
                mouse_data: data,
                flags,
                time: 0,
                extra: 0,
            },
        },
    }
}

pub fn key_input(vk: u16, scan: u16, flags: u32) -> Input {
    Input {
        input_type: INPUT_KEYBOARD,
        data: InputUnion {
            ki: KeybdInput {
                vk,
                scan,
                flags,
                time: 0,
                extra: 0,
            },
        },
    }
}

pub fn send_inputs(items: &[Input]) -> Result<u32, u32> {
    let sent = unsafe {
        SendInput(
            items.len() as u32,
            items.as_ptr(),
            std::mem::size_of::<Input>() as i32,
        )
    };
    if sent == items.len() as u32 {
        Ok(sent)
    } else {
        Err(unsafe { GetLastError() })
    }
}

pub fn make_security_attributes(sddl: &str) -> Result<(SecurityAttributes, *mut c_void), u32> {
    let mut sd: *mut c_void = std::ptr::null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(sddl).as_ptr(),
            1,
            &mut sd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || sd.is_null() {
        return Err(unsafe { GetLastError() });
    }
    Ok((
        SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as u32,
            descriptor: sd,
            inherit: 0,
        },
        sd,
    ))
}

pub fn free_security_descriptor(sd: *mut c_void) {
    if !sd.is_null() {
        unsafe {
            LocalFree(sd);
        }
    }
}

pub fn user_sid_for_session(session: u32) -> Option<String> {
    unsafe {
        let mut token: Handle = std::ptr::null_mut();
        if WTSQueryUserToken(session, &mut token) == 0 {
            return None;
        }
        let mut needed = 0u32;
        GetTokenInformation(token, 1, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            CloseHandle(token);
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            1,
            buf.as_mut_ptr() as *mut c_void,
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            return None;
        }
        let sid = *(buf.as_ptr() as *const *mut c_void);
        let mut sid_str: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut sid_str) == 0 {
            return None;
        }
        let mut len = 0usize;
        while *sid_str.add(len) != 0 {
            len += 1;
        }
        let result = String::from_utf16_lossy(std::slice::from_raw_parts(sid_str, len));
        LocalFree(sid_str as *mut c_void);
        Some(result)
    }
}

pub fn current_session() -> u32 {
    unsafe {
        let mut session = 0u32;
        ProcessIdToSessionId(std::process::id(), &mut session);
        session
    }
}

/// 返回 Windows 的“会话是否已锁”标志；旧系统或结构不符时返回 None，
/// 调用方仍会结合 Winlogon 桌面名判断，不会据此放宽到 Default 桌面。
pub fn session_locked(session: u32) -> Option<bool> {
    unsafe {
        let mut ptr: *mut u16 = std::ptr::null_mut();
        let mut bytes = 0u32;
        if WTSQuerySessionInformationW(
            std::ptr::null_mut(),
            session,
            25, // WTSSessionInfoEx
            &mut ptr,
            &mut bytes,
        ) == 0
            || ptr.is_null()
            || bytes < 20
        {
            return None;
        }
        // WTSINFOEXW 的 union 含 LARGE_INTEGER，按 8 字节对齐：
        // Level(0) + 4 字节填充 + SessionId(8) + SessionState(12) + SessionFlags(16)。
        let raw = ptr as *const u8;
        let level = *(raw as *const u32);
        if level != 1 {
            WTSFreeMemory(ptr as *mut c_void);
            return None;
        }
        let flags = *(raw.add(16) as *const i32);
        WTSFreeMemory(ptr as *mut c_void);
        // WTS_SESSIONSTATE_LOCK = 0, WTS_SESSIONSTATE_UNLOCKED = 1
        Some(flags == 0)
    }
}

/// 复制 broker 的 SYSTEM 令牌并修改会话号，再在目标交互会话里启动 worker。
pub fn launch_worker_in_session(exe: &Path, session: u32, sid: &str) -> Result<Handle, String> {
    unsafe {
        let mut base_token: Handle = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), 0x000F01FF, &mut base_token) == 0 {
            return Err(format!("OpenProcessToken failed err={}", GetLastError()));
        }
        let mut dup: Handle = std::ptr::null_mut();
        let dup_ok = DuplicateTokenEx(base_token, 0x02000000, std::ptr::null_mut(), 2, 1, &mut dup);
        CloseHandle(base_token);
        if dup_ok == 0 {
            return Err(format!("DuplicateTokenEx failed err={}", GetLastError()));
        }
        let mut sess = session;
        let set_ok = SetTokenInformation(
            dup,
            12,
            &mut sess as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        );
        if set_ok == 0 {
            let err = GetLastError();
            CloseHandle(dup);
            return Err(format!("SetTokenInformation(TokenSessionId) failed err={err}"));
        }

        let mut env: *mut c_void = std::ptr::null_mut();
        let has_env = CreateEnvironmentBlock(&mut env, dup, 0) != 0;
        let mut cmd: Vec<u16> = format!(
            "\"{}\" --worker --session {} --sid {} --parent {}",
            exe.display(),
            session,
            sid,
            std::process::id()
        )
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
        let app = wide_path(exe);
        let desktop = wide("winsta0\\default");
        let mut si: StartupInfoW = std::mem::zeroed();
        si.cb = std::mem::size_of::<StartupInfoW>() as u32;
        si.desktop = desktop.as_ptr() as *mut u16;
        let mut pi: ProcessInformation = std::mem::zeroed();
        let flags = 0x08000000 | 0x00000400; // CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT
        let ok = CreateProcessAsUserW(
            dup,
            app.as_ptr(),
            cmd.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
            flags,
            if has_env { env } else { std::ptr::null_mut() },
            std::ptr::null(),
            &mut si,
            &mut pi,
        );
        let err = GetLastError();
        CloseHandle(dup);
        if has_env {
            DestroyEnvironmentBlock(env);
        }
        if ok == 0 {
            return Err(format!("CreateProcessAsUserW failed err={err}"));
        }
        if !pi.thread.is_null() {
            CloseHandle(pi.thread);
        }
        Ok(pi.process)
    }
}

pub fn process_exited(handle: Handle) -> bool {
    if handle.is_null() {
        return true;
    }
    unsafe { WaitForSingleObject(handle, 0) == 0 }
}

pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    unsafe {
        let handle = OpenProcess(0x0010_0000, 0, pid); // SYNCHRONIZE
        if handle.is_null() {
            return false;
        }
        let alive = WaitForSingleObject(handle, 0) != 0;
        CloseHandle(handle);
        alive
    }
}

pub fn kill_process(handle: Handle) {
    if !handle.is_null() {
        unsafe {
            TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

pub fn append_log(file: &Path, message: &str) {
    use std::io::Write;
    if let Some(parent) = file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "{now} {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_sddl_is_rejected() {
        assert!(make_security_attributes("not a valid sddl").is_err());
    }
}
