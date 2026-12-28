//! 以 SYSTEM 运行在目标交互会话中的锁屏工作者。
//! 只暴露本机会话管道，不打开网络端口。

use super::capture::{self, FrameSink};
use super::protocol::{
    InputEvent, StateMessage, PIPE_PREFIX, PROTOCOL_VERSION,
};
use super::win::{self, Handle};
use anyhow::{bail, Context};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::ffi::c_void;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");

struct InputBatch {
    events: Vec<InputEvent>,
    respond: mpsc::SyncSender<Result<usize, String>>,
}

struct State {
    secure: bool,
    generation: u32,
    reason: String,
}

struct Shared {
    session: u32,
    _sink: Arc<FrameSink>,
    state: Mutex<State>,
    writer: Mutex<Option<usize>>,
    input_tx: Mutex<Option<Sender<InputBatch>>>,
}

/// 非阻塞管道上的 WriteFile 可能只写入一部分，按实际写入长度循环直到整行写完。
fn write_all_pipe(handle: Handle, bytes: &[u8]) -> bool {
    let mut offset = 0usize;
    while offset < bytes.len() {
        let remaining = bytes.len() - offset;
        let chunk = remaining.min(u32::MAX as usize) as u32;
        let mut written = 0u32;
        let ok = unsafe {
            win::WriteFile(
                handle,
                bytes[offset..].as_ptr() as *const c_void,
                chunk,
                &mut written,
                ptr::null_mut(),
            )
        };
        if ok == 0 || written == 0 || written as usize > remaining {
            return false;
        }
        offset += written as usize;
    }
    true
}

impl Shared {
    fn send_json(&self, value: Value) {
        let Ok(mut line) = serde_json::to_string(&value) else {
            return;
        };
        line.push('\n');
        let guard = self.writer.lock().unwrap();
        let Some(raw) = *guard else {
            return;
        };
        let handle = raw as Handle;
        let _ = write_all_pipe(handle, line.as_bytes());
    }

    fn send_state(&self) {
        let (secure, generation, reason) = {
            let st = self.state.lock().unwrap();
            (st.secure, st.generation, st.reason.clone())
        };
        self.send_json(
            serde_json::to_value(StateMessage {
                kind: "state",
                protocol: PROTOCOL_VERSION,
                version: VERSION,
                secure,
                generation,
                reason,
            })
            .unwrap(),
        );
    }

    fn send_ack(&self, seq: Option<u64>, ok: bool, applied: usize, error: &str) {
        let mut v = json!({"type":"ack","ok":ok,"applied":applied});
        if let Some(s) = seq {
            v["seq"] = json!(s);
        }
        if !error.is_empty() {
            v["error"] = json!(error.chars().take(200).collect::<String>());
        }
        self.send_json(v);
    }
}

pub fn dump_state() -> anyhow::Result<()> {
    let session = win::current_session();
    let (secure, name) = win::check_input_desktop();
    println!(
        "session={session} input_desktop={name:?} secure={secure} locked={:?}",
        win::session_locked(session)
    );
    Ok(())
}

pub fn run(session: u32, sid: &str, parent_pid: u32) -> anyhow::Result<()> {
    if session == 0 || sid.is_empty() {
        bail!("worker needs --session and --sid");
    }
    unsafe {
        win::SetProcessDPIAware();
    }
    let log = log_path();
    win::append_log(
        &log,
        &format!("worker starting pid={} session={session} sid={sid}", std::process::id()),
    );
    let sink = Arc::new(FrameSink::create(session, sid).context("创建共享帧区")?);
    let shared = Arc::new(Shared {
        session,
        _sink: sink.clone(),
        state: Mutex::new(State {
            secure: false,
            generation: 0,
            reason: "starting".to_string(),
        }),
        writer: Mutex::new(None),
        input_tx: Mutex::new(None),
    });

    let pipe_shared = shared.clone();
    let sid_owned = sid.to_string();
    thread::Builder::new()
        .name("secure-pipe".into())
        .spawn(move || pipe_server(pipe_shared, &sid_owned))
        .context("启动管道线程")?;

    let mut active = false;
    let mut generation = 0u32;
    let mut stop: Option<Arc<AtomicBool>> = None;
    let mut capture_handle: Option<thread::JoinHandle<()>> = None;
    let mut input_handle: Option<thread::JoinHandle<()>> = None;
    let mut capture_retry_after = Instant::now();

    loop {
        if !win::process_alive(parent_pid) {
            win::append_log(&log, "parent broker exited; worker stopping");
            // 与正常解锁走同一收尾顺序：先阻止新输入并断开通道，再等待
            // input_thread 执行 release_all，避免 worker 退出时遗留卡住的键鼠。
            if let Some(s) = stop.take() {
                s.store(true, Ordering::Release);
            }
            *shared.input_tx.lock().unwrap() = None;
            if let Some(h) = input_handle.take() {
                let _ = h.join();
            }
            if let Some(h) = capture_handle.take() {
                let _ = h.join();
            }
            return Ok(());
        }
        let mut secure = session_is_lock_screen(session);
        if active
            && capture_handle
                .as_ref()
                .map(|h| h.is_finished())
                .unwrap_or(true)
        {
            if let Some(h) = capture_handle.take() {
                let _ = h.join();
            }
            win::append_log(&log, "secure capture thread exited unexpectedly; closing input");
            capture_retry_after = Instant::now() + Duration::from_secs(2);
            secure = false;
        }
        if Instant::now() < capture_retry_after {
            secure = false;
        }
        if secure != active {
            if secure {
                generation = generation.wrapping_add(1).max(1);
                let stop_flag = Arc::new(AtomicBool::new(false));
                let rx = {
                    let (tx, rx) = mpsc::channel::<InputBatch>();
                    *shared.input_tx.lock().unwrap() = Some(tx);
                    rx
                };
                let cap_sink = sink.clone();
                let cap_stop = stop_flag.clone();
                let cap_gen = generation;
                let cap_log = log.clone();
                capture_handle = Some(
                    thread::Builder::new()
                        .name("secure-capture".into())
                        .spawn(move || {
                            if let Err(e) = capture::capture_loop(cap_sink, cap_stop, cap_gen) {
                                win::append_log(&cap_log, &format!("secure capture stopped: {e:#}"));
                            }
                        })
                        .context("启动采集线程")?,
                );
                let in_stop = stop_flag.clone();
                let in_log = log.clone();
                input_handle = Some(
                    thread::Builder::new()
                        .name("secure-input".into())
                        .spawn(move || input_thread(rx, in_stop, in_log))
                        .context("启动输入线程")?,
                );
                stop = Some(stop_flag);
                active = true;
                win::append_log(&log, &format!("secure desktop active generation={generation}"));
                {
                    let mut st = shared.state.lock().unwrap();
                    st.secure = true;
                    st.generation = generation;
                    st.reason = "Winlogon lock screen".into();
                }
                shared.send_state();
            } else {
                // 先置停止标志，阻止输入线程再取新事件；随后发布状态并回收线程。
                if let Some(s) = stop.take() {
                    s.store(true, Ordering::Release);
                }
                {
                    let mut st = shared.state.lock().unwrap();
                    st.secure = false;
                    st.generation = generation;
                    st.reason = "Default desktop".into();
                }
                shared.send_state();
                *shared.input_tx.lock().unwrap() = None;
                if let Some(h) = input_handle.take() {
                    let _ = h.join();
                }
                if let Some(h) = capture_handle.take() {
                    let _ = h.join();
                }
                active = false;
                win::append_log(&log, "secure desktop inactive");
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn log_path() -> std::path::PathBuf {
    let base = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    std::path::PathBuf::from(base)
        .join("McpGatewayAgentSecure")
        .join("secure.log")
}

fn session_is_lock_screen(session: u32) -> bool {
    let (secure, name) = win::check_input_desktop();
    if !secure || name != "Winlogon" {
        return false;
    }
    // UAC 也使用 Winlogon，但会话未锁；只开放锁屏，不扩大为 UAC 自动授权。
    // WTS 查询失败时 fail-closed，不能把 UAC 的 Winlogon 桌面误当锁屏。
    win::session_locked(session) == Some(true)
}

fn pipe_server(shared: Arc<Shared>, sid: &str) {
    let name = format!("{PIPE_PREFIX}{}", shared.session);
    let name_w = win::wide(&name);
    let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;{sid})");
    let log = log_path();
    loop {
        let Ok((mut sa, sd)) = win::make_security_attributes(&sddl) else {
            win::append_log(&log, "invalid pipe SDDL; refusing to create pipe");
            thread::sleep(Duration::from_millis(500));
            continue;
        };
        let handle = unsafe {
            win::CreateNamedPipeW(
                name_w.as_ptr(),
                0x0000_0003 | 0x0008_0000, // DUPLEX | FIRST_PIPE_INSTANCE
                0x0000_0000 | 0x0000_0008, // BYTE | REJECT_REMOTE_CLIENTS
                1,
                65536,
                65536,
                0,
                &mut sa,
            )
        };
        win::free_security_descriptor(sd);
        if handle.is_null() || handle == win::INVALID_HANDLE_VALUE {
            win::append_log(
                &log,
                &format!("CreateNamedPipe failed err={}", unsafe { win::GetLastError() }),
            );
            thread::sleep(Duration::from_millis(500));
            continue;
        }
        let connected = unsafe { win::ConnectNamedPipe(handle, ptr::null_mut()) };
        let err = unsafe { win::GetLastError() };
        // ERROR_PIPE_CONNECTED(535) 也表示客户端已经连上。
        if connected == 0 && err != 535 {
            unsafe { win::CloseHandle(handle) };
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        if !validate_client(handle, shared.session) {
            win::append_log(&log, "rejected pipe client from another session/image");
            unsafe {
                win::DisconnectNamedPipe(handle);
                win::CloseHandle(handle);
            }
            continue;
        }
        let mode = 1u32; // PIPE_NOWAIT：客户端不读时写入不得卡死状态机
        unsafe {
            win::SetNamedPipeHandleState(
                handle,
                &mode,
                ptr::null(),
                ptr::null(),
            );
        }
        *shared.writer.lock().unwrap() = Some(handle as usize);
        win::append_log(&log, "streamer connected");
        shared.send_state();
        read_client(&shared);
        *shared.writer.lock().unwrap() = None;
        unsafe {
            win::DisconnectNamedPipe(handle);
            win::CloseHandle(handle);
        }
        win::append_log(&log, "streamer disconnected");
    }
}

fn validate_client(pipe: Handle, session: u32) -> bool {
    unsafe {
        let mut pid = 0u32;
        if win::GetNamedPipeClientProcessId(pipe, &mut pid) == 0 || pid == 0 {
            return false;
        }
        let mut client_session = 0u32;
        if win::ProcessIdToSessionId(pid, &mut client_session) == 0 || client_session != session {
            return false;
        }
        let proc = win::OpenProcess(0x1000, 0, pid);
        if proc.is_null() {
            return false;
        }
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = win::QueryFullProcessImageNameW(proc, 0, buf.as_mut_ptr(), &mut len);
        win::CloseHandle(proc);
        if ok == 0 {
            return false;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        #[cfg(debug_assertions)]
        if std::env::var_os("OAR_SECURE_TEST_ALLOW_ANY_CLIENT").is_some() {
            return true;
        }
        let expected = std::path::PathBuf::from(
            std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into()),
        )
        .join("McpGatewayAgent")
        .join("streamer.exe");
        Path::new(&full)
            .to_string_lossy()
            .eq_ignore_ascii_case(&expected.to_string_lossy())
    }
}

fn read_client(shared: &Arc<Shared>) {
    let raw = {
        let g = shared.writer.lock().unwrap();
        match *g {
            Some(v) => v as Handle,
            None => return,
        }
    };
    let mut pending = Vec::<u8>::new();
    let mut buf = [0u8; 8192];
    loop {
        // 使用 Peek + 按需 Read，避免同步命名管道挂起读时阻塞
        // 主线程向同一句柄写入锁屏状态。
        let mut avail = 0u32;
        let peek = unsafe {
            win::PeekNamedPipe(
                raw,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &mut avail,
                ptr::null_mut(),
            )
        };
        if peek == 0 {
            break;
        }
        if avail == 0 {
            thread::sleep(Duration::from_millis(15));
            continue;
        }
        let mut read = 0u32;
        let want = avail.min(buf.len() as u32);
        let ok = unsafe {
            win::ReadFile(
                raw,
                buf.as_mut_ptr() as *mut c_void,
                want,
                &mut read,
                ptr::null_mut(),
            )
        };
        if ok == 0 || read == 0 {
            break;
        }
        pending.extend_from_slice(&buf[..read as usize]);
        if pending.len() > 256 * 1024 {
            win::append_log(&log_path(), "pipe input too large; closing client");
            break;
        }
        while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = pending.drain(..=pos).collect();
            if let Ok(text) = std::str::from_utf8(&line) {
                handle_client_line(shared, text.trim());
            }
        }
    }
}

fn handle_client_line(shared: &Arc<Shared>, line: &str) {
    if line.is_empty() {
        return;
    }
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => {
            shared.send_ack(None, false, 0, "bad json");
            return;
        }
    };
    let seq = msg.get("seq").and_then(|v| v.as_u64());
    match msg.get("type").and_then(|v| v.as_str()) {
        Some("hello") => {
            let proto = msg.get("protocol").and_then(|v| v.as_u64()).unwrap_or(0);
            if proto != PROTOCOL_VERSION as u64 {
                shared.send_ack(seq, false, 0, "protocol mismatch");
            }
            shared.send_state();
            shared.send_ack(seq, proto == PROTOCOL_VERSION as u64, 0, "");
        }
        Some("input") => {
            let events: Vec<InputEvent> = match msg.get("events") {
                Some(v) => match serde_json::from_value(v.clone()) {
                    Ok(e) => e,
                    Err(_) => {
                        shared.send_ack(seq, false, 0, "bad events");
                        return;
                    }
                },
                None => {
                    shared.send_ack(seq, false, 0, "missing events");
                    return;
                }
            };
            if events.len() > 512 {
                shared.send_ack(seq, false, 0, "too many events");
                return;
            }
            let st = shared.state.lock().unwrap();
            let secure = st.secure;
            let tx = shared.input_tx.lock().unwrap().clone();
            drop(st);
            if !secure || tx.is_none() {
                shared.send_ack(seq, false, 0, "secure desktop not active");
                return;
            }
            let (rtx, rrx) = mpsc::sync_channel(1);
            if tx.unwrap().send(InputBatch { events, respond: rtx }).is_err() {
                shared.send_ack(seq, false, 0, "input worker unavailable");
                return;
            }
            match rrx.recv_timeout(Duration::from_millis(1200)) {
                Ok(Ok(n)) => shared.send_ack(seq, true, n, ""),
                Ok(Err(e)) => shared.send_ack(seq, false, 0, &e),
                Err(_) => shared.send_ack(seq, false, 0, "input timeout"),
            }
        }
        Some("ping") => shared.send_json(json!({"type":"pong"})),
        _ => shared.send_ack(seq, false, 0, "unknown message"),
    }
}

fn input_thread(rx: Receiver<InputBatch>, stop: Arc<AtomicBool>, log: std::path::PathBuf) {
    let _desktop = match capture::bind_current_input_desktop() {
        Ok(desktop) => desktop,
        Err(e) => {
            win::append_log(&log, &format!("input bind desktop failed: {e:#}"));
            for batch in rx {
                let _ = batch.respond.send(Err(format!("bind desktop failed: {e}")));
            }
            return;
        }
    };
    let mut pressed_keys = HashSet::<u16>::new();
    let mut pressed_mouse = HashSet::<u32>::new();
    let mut batches = 0u64;
    let mut applied_total = 0u64;
    let mut last_err_log: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let batch = match rx.recv_timeout(Duration::from_millis(80)) {
            Ok(b) => b,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        batches += 1;
        if batches == 1 {
            let kinds: Vec<&str> = batch.events.iter().take(4).map(|e| e.kind.as_str()).collect();
            win::append_log(
                &log,
                &format!("first input batch events={} kinds={kinds:?}", batch.events.len()),
            );
        }
        let mut applied = 0usize;
        let mut err = String::new();
        for ev in &batch.events {
            if stop.load(Ordering::Acquire) {
                err = "secure desktop ended".into();
                break;
            }
            match apply_event(ev, &mut pressed_keys, &mut pressed_mouse) {
                Ok(n) => applied += n,
                Err(e) => {
                    err = e;
                    break;
                }
            }
        }
        if !err.is_empty() {
            if last_err_log.map(|t| t.elapsed() >= Duration::from_secs(1)).unwrap_or(true) {
                last_err_log = Some(Instant::now());
                win::append_log(
                    &log,
                    &format!("input batch failed after {applied} events: {err} (batches={batches})"),
                );
            }
        } else {
            applied_total += applied as u64;
            if batches % 200 == 0 {
                win::append_log(
                    &log,
                    &format!("input applied batches={batches} applied={applied_total}"),
                );
            }
        }
        let _ = batch.respond.send(if err.is_empty() {
            Ok(applied)
        } else {
            Err(err)
        });
    }
    release_all(&pressed_keys, &pressed_mouse);
}

fn release_all(keys: &HashSet<u16>, mouse: &HashSet<u32>) {
    let mut items = Vec::new();
    for &vk in keys {
        items.push(win::key_input(vk, 0, win::KEYEVENTF_KEYUP));
    }
    for &flag in mouse {
        items.push(win::mouse_input(0, 0, 0, flag));
    }
    if !items.is_empty() {
        let _ = win::send_inputs(&items);
    }
}

fn apply_event(
    ev: &InputEvent,
    keys: &mut HashSet<u16>,
    mouse: &mut HashSet<u32>,
) -> Result<usize, String> {
    match ev.kind.as_str() {
        "move" => {
            if let (Some(x), Some(y)) = (ev.x, ev.y) {
                move_to(x, y)?;
                return Ok(1);
            }
        }
        "down" | "up" => {
            if let (Some(x), Some(y)) = (ev.x, ev.y) {
                move_to(x, y)?;
            }
            let (down_flag, up_flag) = match ev.button.as_deref() {
                Some("right") => (0x0008, 0x0010),
                Some("middle") => (0x0020, 0x0040),
                _ => (0x0002, 0x0004),
            };
            let flag = if ev.kind == "down" { down_flag } else { up_flag };
            win::send_inputs(&[win::mouse_input(0, 0, 0, flag)])
                .map_err(|e| format!("SendInput mouse err={e}"))?;
            if ev.kind == "down" {
                mouse.insert(up_flag);
            } else {
                mouse.remove(&up_flag);
            }
            return Ok(1);
        }
        "wheel" => {
            if let (Some(x), Some(y)) = (ev.x, ev.y) {
                move_to(x, y)?;
            }
            let dy = ev.delta_y.unwrap_or(0);
            let dx = ev.delta_x.unwrap_or(0);
            let mut count = 0;
            if dy != 0 {
                win::send_inputs(&[win::mouse_input(0, 0, dy as u32, win::MOUSEEVENTF_WHEEL)])
                    .map_err(|e| format!("SendInput wheel err={e}"))?;
                count += 1;
            }
            if dx != 0 {
                win::send_inputs(&[win::mouse_input(0, 0, dx as u32, win::MOUSEEVENTF_HWHEEL)])
                    .map_err(|e| format!("SendInput hwheel err={e}"))?;
                count += 1;
            }
            return Ok(count);
        }
        "key_down" | "key_up" => {
            let Some(name) = ev.key.as_deref() else {
                return Ok(0);
            };
            let Some(vk) = map_key(name) else {
                return Ok(0);
            };
            let flags = if ev.kind == "key_up" { win::KEYEVENTF_KEYUP } else { 0 };
            win::send_inputs(&[win::key_input(vk, 0, flags)])
                .map_err(|e| format!("SendInput key err={e}"))?;
            if ev.kind == "key_down" {
                keys.insert(vk);
            } else {
                keys.remove(&vk);
            }
            return Ok(1);
        }
        "text" => {
            let Some(text) = ev.text.as_deref() else {
                return Ok(0);
            };
            let filtered: String = text.chars().filter(|&c| c != '\r').collect();
            let mut count = 0;
            for part in filtered.split('\n').enumerate() {
                if part.0 > 0 {
                    win::send_inputs(&[
                        win::key_input(0x0D, 0, 0),
                        win::key_input(0x0D, 0, win::KEYEVENTF_KEYUP),
                    ])
                    .map_err(|e| format!("SendInput enter err={e}"))?;
                    count += 1;
                }
                let mut items = Vec::with_capacity(part.1.len() * 2);
                for unit in part.1.encode_utf16() {
                    items.push(win::key_input(0, unit, win::KEYEVENTF_UNICODE));
                    items.push(win::key_input(
                        0,
                        unit,
                        win::KEYEVENTF_UNICODE | win::KEYEVENTF_KEYUP,
                    ));
                }
                if !items.is_empty() {
                    win::send_inputs(&items)
                        .map_err(|e| format!("SendInput text err={e}"))?;
                    count += 1;
                }
            }
            return Ok(count);
        }
        _ => {}
    }
    Ok(0)
}

fn move_to(x: i32, y: i32) -> Result<(), String> {
    let w = unsafe { win::GetSystemMetrics(0) }.max(1);
    let h = unsafe { win::GetSystemMetrics(1) }.max(1);
    let nx = ((x.clamp(0, w - 1) as i64) * 65535 / (w - 1).max(1) as i64) as i32;
    let ny = ((y.clamp(0, h - 1) as i64) * 65535 / (h - 1).max(1) as i64) as i32;
    win::send_inputs(&[win::mouse_input(
        nx,
        ny,
        0,
        win::MOUSEEVENTF_MOVE | win::MOUSEEVENTF_ABSOLUTE,
    )])
    .map_err(|e| format!("SendInput move err={e}"))?;
    Ok(())
}

fn map_key(name: &str) -> Option<u16> {
    let fixed: Option<u16> = match name {
        "Escape" => Some(0x1B),
        "Tab" => Some(0x09),
        "Enter" => Some(0x0D),
        "Backspace" => Some(0x08),
        "Delete" => Some(0x2E),
        "Insert" => Some(0x2D),
        "Home" => Some(0x24),
        "End" => Some(0x23),
        "PageUp" => Some(0x21),
        "PageDown" => Some(0x22),
        "ArrowUp" => Some(0x26),
        "ArrowDown" => Some(0x28),
        "ArrowLeft" => Some(0x25),
        "ArrowRight" => Some(0x27),
        "Shift" => Some(0x10),
        "Control" => Some(0x11),
        "Alt" => Some(0x12),
        "Meta" => Some(0x5B),
        "CapsLock" => Some(0x14),
        " " | "Space" => Some(0x20),
        "F1" => Some(0x70),
        "F2" => Some(0x71),
        "F3" => Some(0x72),
        "F4" => Some(0x73),
        "F5" => Some(0x74),
        "F6" => Some(0x75),
        "F7" => Some(0x76),
        "F8" => Some(0x77),
        "F9" => Some(0x78),
        "F10" => Some(0x79),
        "F11" => Some(0x7A),
        "F12" => Some(0x7B),
        _ => None,
    };
    if fixed.is_some() {
        return fixed;
    }
    let mut chars = name.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let scan = unsafe { win::VkKeyScanW(ch as u16) };
    if scan == -1 {
        None
    } else {
        Some((scan & 0xFF) as u16)
    }
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn check<T: Send + Sync>() {}
    check::<Shared>();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_mapping_covers_lock_screen_essentials() {
        assert_eq!(map_key("Enter"), Some(0x0D));
        assert_eq!(map_key("Backspace"), Some(0x08));
        assert_eq!(map_key("Shift"), Some(0x10));
        assert_eq!(map_key("not-a-key"), None);
    }

    #[test]
    fn empty_event_is_ignored_not_injected() {
        let mut keys = HashSet::new();
        let mut mouse = HashSet::new();
        let ev = InputEvent {
            kind: "unknown".into(),
            x: None,
            y: None,
            button: None,
            delta_x: None,
            delta_y: None,
            key: None,
            text: None,
        };
        assert_eq!(apply_event(&ev, &mut keys, &mut mouse).unwrap(), 0);
        assert!(keys.is_empty());
        assert!(mouse.is_empty());
    }
}
