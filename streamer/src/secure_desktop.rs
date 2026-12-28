//! 普通权限 streamer 与 SYSTEM 锁屏模式之间的桥（同一 EXE 的两种运行上下文）。
//! 这里只读共享帧和写本机会话管道，不执行任何高权限操作。

use crate::input::InputEvent;
use serde_json::json;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::Write;
#[cfg(target_os = "windows")]
use std::io::Read;
#[cfg(target_os = "windows")]
use std::os::windows::io::AsRawHandle;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const PROTOCOL_VERSION: u32 = 1;
const FRAME_MAGIC: u32 = 0x4F41_5246;
const FRAME_VERSION: u32 = 1;
const FRAME_HEADER_SIZE: usize = 4096;
const FRAME_SLOTS: usize = 3;
const FRAME_SLOT_SIZE: usize = 3840 * 2160 * 4;
const FRAME_META_SIZE: usize = 48;
const FRAME_SLOT_BASE: usize = FRAME_HEADER_SIZE + FRAME_SLOTS * FRAME_META_SIZE;
const FRAME_MAP_SIZE: usize = FRAME_SLOT_BASE + FRAME_SLOTS * FRAME_SLOT_SIZE;

#[cfg(target_os = "windows")]
#[link(name = "kernel32")]
extern "system" {
    fn ProcessIdToSessionId(pid: u32, session: *mut u32) -> i32;
    fn OpenFileMappingW(access: u32, inherit: i32, name: *const u16) -> *mut c_void;
    fn MapViewOfFile(
        mapping: *mut c_void,
        access: u32,
        off_high: u32,
        off_low: u32,
        bytes: usize,
    ) -> *mut c_void;
    fn UnmapViewOfFile(addr: *const c_void) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn PeekNamedPipe(
        pipe: *mut c_void,
        buffer: *mut c_void,
        buffer_size: u32,
        bytes_read: *mut u32,
        total_available: *mut u32,
        bytes_left: *mut u32,
    ) -> i32;
    fn SetNamedPipeHandleState(
        pipe: *mut c_void,
        mode: *const u32,
        max_collection_count: *const u32,
        collect_data_timeout: *const u32,
    ) -> i32;
    fn GetNamedPipeServerProcessId(pipe: *mut c_void, pid: *mut u32) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn QueryFullProcessImageNameW(
        process: *mut c_void,
        flags: u32,
        name: *mut u16,
        len: *mut u32,
    ) -> i32;
}
#[cfg(target_os = "windows")]
#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
    fn GetTokenInformation(
        token: *mut c_void,
        class: u32,
        info: *mut c_void,
        len: u32,
        needed: *mut u32,
    ) -> i32;
    fn IsWellKnownSid(sid: *mut c_void, sid_type: u32) -> i32;
}

#[derive(Default)]
struct State {
    connected: bool,
    secure: bool,
    generation: u32,
    protocol: u32,
    version: String,
    reason: String,
}

struct Mapping {
    base: *mut u8,
    mapping: *mut c_void,
}

unsafe impl Send for Mapping {}

impl Mapping {
    fn open(session: u32) -> Option<Self> {
        #[cfg(target_os = "windows")]
        unsafe {
            let name = format!("Local\\McpGatewaySecureFrames-{session}");
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let mapping = OpenFileMappingW(0x0004, 0, wide.as_ptr());
            if mapping.is_null() {
                return None;
            }
            let ptr = MapViewOfFile(mapping, 0x0004, 0, 0, FRAME_MAP_SIZE);
            if ptr.is_null() {
                CloseHandle(mapping);
                return None;
            }
            let base = ptr as *mut u8;
            let magic = ptr::read_volatile(base as *const u32);
            let ver = ptr::read_volatile(base.add(4) as *const u32);
            if magic != FRAME_MAGIC || ver != FRAME_VERSION {
                UnmapViewOfFile(ptr);
                CloseHandle(mapping);
                return None;
            }
            Some(Self {
                base,
                mapping,
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = session;
            None
        }
    }

    fn latest(&self, last_seq: &AtomicU64, generation: u32) -> Option<SecureFrame> {
        unsafe {
            let published = &*(self.base.add(16) as *const AtomicU64);
            let seq = published.load(Ordering::Acquire);
            if seq == 0 || seq <= last_seq.load(Ordering::Relaxed) {
                return None;
            }
            let slot = (seq as usize) % FRAME_SLOTS;
            let meta_addr = self.base.add(FRAME_HEADER_SIZE + slot * FRAME_META_SIZE);
            let state = &*(meta_addr as *const AtomicU64);
            if state.load(Ordering::Acquire) != seq {
                return None;
            }
            let meta_ptr = meta_addr as *const RawMeta;
            let meta = ptr::read_volatile(meta_ptr);
            if meta.seq != seq || meta.generation != generation {
                return None;
            }
            let w = meta.width as usize;
            let h = meta.height as usize;
            let stride = meta.stride as usize;
            if w == 0 || h == 0 || w > 3840 || h > 2160 || stride < w * 4 {
                return None;
            }
            if stride > FRAME_SLOT_SIZE / h
                || (h - 1).saturating_mul(stride) + w * 4 > FRAME_SLOT_SIZE
            {
                return None;
            }
            let mut data = vec![0u8; w * h * 4];
            let src = self.base.add(FRAME_SLOT_BASE + slot * FRAME_SLOT_SIZE);
            for y in 0..h {
                ptr::copy_nonoverlapping(src.add(y * stride), data.as_mut_ptr().add(y * w * 4), w * 4);
            }
            // 写端若已开始下一轮复用同一槽，会先把状态置为 WRITING
            // 或最终序号；两种情况都不再等于 seq，整帧作废。
            if state.load(Ordering::Acquire) != seq {
                return None;
            }
            last_seq.store(seq, Ordering::Relaxed);
            Some(SecureFrame {
                data,
                width: w,
                height: h,
                origin_x: meta.origin_x,
                origin_y: meta.origin_y,
                generation,
                pts_ms: meta.pts_ms,
            })
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        unsafe {
            UnmapViewOfFile(self.base as *const c_void);
            CloseHandle(self.mapping);
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawMeta {
    seq: u64,
    generation: u32,
    width: u32,
    height: u32,
    stride: u32,
    origin_x: i32,
    origin_y: i32,
    pts_ms: u64,
    reserved: u64,
}

pub struct SecureFrame {
    pub data: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub origin_x: i32,
    pub origin_y: i32,
    pub generation: u32,
    pub pts_ms: u64,
}

struct Inner {
    state: Mutex<State>,
    writer: Mutex<Option<File>>,
    mapping: Mutex<Option<Mapping>>,
    last_seq: AtomicU64,
    input_seq: AtomicU64,
}

#[derive(Clone)]
pub struct SecureBridge {
    inner: Arc<Inner>,
    available: bool,
}

impl SecureBridge {
    pub fn start() -> Self {
        let inner = Arc::new(Inner {
            state: Mutex::new(State::default()),
            writer: Mutex::new(None),
            mapping: Mutex::new(None),
            last_seq: AtomicU64::new(0),
            input_seq: AtomicU64::new(0),
        });
        #[cfg(target_os = "windows")]
        let available = true;
        #[cfg(not(target_os = "windows"))]
        let available = false;
        if available {
            let bg = inner.clone();
            thread::Builder::new()
                .name("secure-bridge".into())
                .spawn(move || client_loop(bg))
                .ok();
        }
        Self { inner, available }
    }

    pub fn protocol_available(&self) -> bool {
        self.available
    }

    pub fn is_secure(&self) -> bool {
        let st = self.inner.state.lock().unwrap();
        st.connected && st.secure && st.protocol == PROTOCOL_VERSION && st.generation > 0
    }

    pub fn is_connected(&self) -> bool {
        self.inner.state.lock().unwrap().connected
    }

    pub fn generation(&self) -> u32 {
        self.inner.state.lock().unwrap().generation
    }

    pub fn helper_version(&self) -> String {
        self.inner.state.lock().unwrap().version.clone()
    }

    pub fn reason(&self) -> String {
        self.inner.state.lock().unwrap().reason.clone()
    }

    pub fn latest_frame(&self) -> Option<SecureFrame> {
        let generation = self.generation();
        if generation == 0 || !self.is_secure() {
            return None;
        }
        let guard = self.inner.mapping.lock().unwrap();
        guard
            .as_ref()
            .and_then(|m| m.latest(&self.inner.last_seq, generation))
    }

    pub fn send_input(&self, events: &[InputEvent]) -> bool {
        if events.is_empty() || !self.is_secure() {
            return false;
        }
        let Ok(mut line) = serde_json::to_string(&json!({
            "type": "input",
            "seq": self.inner.input_seq.fetch_add(1, Ordering::Relaxed) + 1,
            "events": events,
        })) else {
            return false;
        };
        line.push('\n');
        let mut guard = self.inner.writer.lock().unwrap();
        let Some(file) = guard.as_mut() else {
            return false;
        };
        match file.write_all(line.as_bytes()) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("secure bridge write failed: {e}");
                false
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn client_loop(inner: Arc<Inner>) {
    let mut session = 0u32;
    unsafe {
        ProcessIdToSessionId(std::process::id(), &mut session);
    }
    if session == 0 {
        return;
    }
    let pipe_name = format!(r"\\.\pipe\mcp-gateway-secure-{session}");
    loop {
        match OpenOptions::new().read(true).write(true).open(&pipe_name) {
            Ok(mut file) => {
                if !verify_helper_server(file.as_raw_handle() as *mut c_void) {
                    thread::sleep(Duration::from_millis(300));
                    continue;
                }
                let mode = 1u32; // PIPE_NOWAIT
                unsafe {
                    SetNamedPipeHandleState(
                        file.as_raw_handle() as *mut c_void,
                        &mode,
                        ptr::null(),
                        ptr::null(),
                    );
                }
                let writer = file.try_clone().ok();
                *inner.writer.lock().unwrap() = writer;
                *inner.mapping.lock().unwrap() = Mapping::open(session);
                {
                    let mut st = inner.state.lock().unwrap();
                    st.connected = true;
                    st.secure = false;
                    st.generation = 0;
                    st.protocol = 0;
                    st.version.clear();
                    st.reason = "connected".into();
                }
                if let Some(w) = inner.writer.lock().unwrap().as_mut() {
                    let hello = json!({"type":"hello","protocol":PROTOCOL_VERSION});
                    let _ = w.write_all(format!("{hello}\n").as_bytes());
                }
                let mut pending = Vec::<u8>::new();
                let mut buf = [0u8; 4096];
                loop {
                    let mut avail = 0u32;
                    let ok = unsafe {
                        PeekNamedPipe(
                            file.as_raw_handle() as *mut c_void,
                            ptr::null_mut(),
                            0,
                            ptr::null_mut(),
                            &mut avail,
                            ptr::null_mut(),
                        )
                    };
                    if ok == 0 {
                        break;
                    }
                    if avail == 0 {
                        thread::sleep(Duration::from_millis(12));
                        continue;
                    }
                    let want = avail.min(buf.len() as u32) as usize;
                    let Ok(n) = file.read(&mut buf[..want]) else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    pending.extend_from_slice(&buf[..n]);
                    while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                        let line: Vec<u8> = pending.drain(..=pos).collect();
                        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line) else {
                            continue;
                        };
                        if v.get("type").and_then(|x| x.as_str()) == Some("state") {
                            let mut st = inner.state.lock().unwrap();
                            st.secure = v.get("secure").and_then(|x| x.as_bool()).unwrap_or(false);
                            st.generation = v.get("generation").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                            st.protocol = v.get("protocol").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                            st.version = v.get("version").and_then(|x| x.as_str()).unwrap_or("").to_string();
                            st.reason = v.get("reason").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        }
                    }
                }
                *inner.writer.lock().unwrap() = None;
                *inner.mapping.lock().unwrap() = None;
                inner.last_seq.store(0, Ordering::Relaxed);
                let mut st = inner.state.lock().unwrap();
                st.connected = false;
                st.secure = false;
                st.generation = 0;
                st.reason = "helper disconnected".into();
                drop(st);
                thread::sleep(Duration::from_millis(300));
            }
            Err(_) => thread::sleep(Duration::from_millis(500)),
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn client_loop(_inner: Arc<Inner>) {}

#[cfg(target_os = "windows")]
fn verify_helper_server(pipe: *mut c_void) -> bool {
    unsafe {
        let mut pid = 0u32;
        if GetNamedPipeServerProcessId(pipe, &mut pid) == 0 || pid == 0 {
            return false;
        }
        let proc = OpenProcess(0x1000, 0, pid); // PROCESS_QUERY_LIMITED_INFORMATION
        if proc.is_null() {
            return false;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let path_ok = QueryFullProcessImageNameW(proc, 0, buf.as_mut_ptr(), &mut len) != 0;
        let full = if path_ok {
            String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase()
        } else {
            String::new()
        };
        let mut token: *mut c_void = ptr::null_mut();
        let token_ok = OpenProcessToken(proc, 0x0008, &mut token) != 0;
        let mut system_ok = false;
        if token_ok {
            let mut needed = 0u32;
            GetTokenInformation(token, 1, ptr::null_mut(), 0, &mut needed);
            if needed > 0 {
                let mut data = vec![0u8; needed as usize];
                if GetTokenInformation(
                    token,
                    1,
                    data.as_mut_ptr() as *mut c_void,
                    needed,
                    &mut needed,
                ) != 0
                {
                    let sid = *(data.as_ptr() as *const *mut c_void);
                    system_ok = IsWellKnownSid(sid, 22) != 0; // WinLocalSystemSid
                }
            }
            CloseHandle(token);
        }
        CloseHandle(proc);
        let program_files = std::env::var("ProgramFiles")
            .unwrap_or_else(|_| r"C:\Program Files".to_string())
            .to_ascii_lowercase();
        let prefix = format!(
            "{}\\mcpgatewayagentsecure\\versions\\",
            program_files.trim_end_matches('\\')
        );
        // 合并后 SYSTEM 副本为 streamer.exe；迁移窗口内继续接受旧版文件名，
        // 两者都必须位于管理员保护目录的 versions 子目录中。
        path_ok
            && system_ok
            && full.starts_with(&prefix)
            && (full.ends_with("\\streamer.exe") || full.ends_with("\\secure-helper.exe"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_layout_matches_secure_helper_wire_contract() {
        assert_eq!(std::mem::size_of::<RawMeta>(), FRAME_META_SIZE);
        assert_eq!(std::mem::size_of::<RawMeta>(), 48);
        assert_eq!(FRAME_SLOT_BASE, 4096 + 3 * 48);
        assert_eq!(FRAME_MAP_SIZE, 4096 + 3 * 48 + 3 * 3840 * 2160 * 4);
    }
}
