//! Session 0 SYSTEM broker：拉起目标会话 worker，并从 OAR 固定源安全更新 streamer。

use super::protocol::CTL_PIPE;
use super::win::{self, Handle};
use anyhow::{anyhow, Context};
use base64::Engine;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::cmp::Ordering as VersionOrdering;
use std::ffi::c_void;
use std::io::Read;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[link(name = "wtsapi32")]
extern "system" {
    fn WTSGetActiveConsoleSessionId() -> u32;
}

#[link(name = "kernel32")]
extern "system" {
    fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
}

#[link(name = "winhttp")]
extern "system" {
    fn WinHttpOpen(
        agent: *const u16,
        access: u32,
        proxy: *const u16,
        bypass: *const u16,
        flags: u32,
    ) -> Handle;
    fn WinHttpConnect(session: Handle, host: *const u16, port: u16, reserved: u32) -> Handle;
    fn WinHttpOpenRequest(
        connect: Handle,
        verb: *const u16,
        object: *const u16,
        version: *const u16,
        referrer: *const u16,
        accept: *const u16,
        flags: u32,
    ) -> Handle;
    fn WinHttpSendRequest(
        request: Handle,
        headers: *const u16,
        headers_len: u32,
        optional: *mut c_void,
        optional_len: u32,
        total_len: u32,
        context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(request: Handle, reserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(
        request: Handle,
        info: u32,
        name: *const u16,
        buffer: *mut c_void,
        len: *mut u32,
        index: *mut u32,
    ) -> i32;
    fn WinHttpReadData(
        request: Handle,
        buffer: *mut c_void,
        to_read: u32,
        read: *mut u32,
    ) -> i32;
    fn WinHttpCloseHandle(handle: Handle) -> i32;
    fn WinHttpSetTimeouts(
        session: Handle,
        resolve: i32,
        connect: i32,
        send: i32,
        receive: i32,
    ) -> i32;
}

/// 更新验签公钥固定使用内置发布公钥。
/// serde 默认忽略未知字段，历史 config.json 中的 `update_public_key` /
/// `require_signature` 仍可解析，但不再参与任何信任决策。
#[derive(Deserialize)]
struct Config {
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    update_enabled: bool,
}

/// 内置发布公钥；config.json 不允许覆盖，避免本地配置成为新的信任锚。
const BUILTIN_UPDATE_PUBLIC_KEY: &str = "z98zfAaGh/ZBJDuQenwr1G87hIdiGynuR4h7/40GpE8=";
/// 更新元数据签名格式版本，独立于本机安全桌面管道协议版本。
const UPDATE_SIGNATURE_VERSION: u32 = 1;
/// 升级比较基准固定为当前运行的二进制版本。
const RUNNING_VERSION: &str = env!("CARGO_PKG_VERSION");
const VERSION_SMOKE_TIMEOUT: Duration = Duration::from_secs(5);

struct WorkerProc {
    handle: Handle,
    session: u32,
}

pub fn run() -> anyhow::Result<()> {
    let root = install_root();
    let log = root.join("secure.log");
    win::append_log(&log, &format!("broker starting pid={}", std::process::id()));
    win::enable_privilege("SeAssignPrimaryTokenPrivilege");
    win::enable_privilege("SeIncreaseQuotaPrivilege");
    let ctl_flag = Arc::new(AtomicBool::new(false));
    let flag = ctl_flag.clone();
    thread::spawn(move || ctl_server(flag));
    let mut worker: Option<WorkerProc> = None;
    let mut last_update = Instant::now() - Duration::from_secs(600);
    let interval = std::env::var("OAR_SECURE_UPDATE_INTERVAL")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(300);
    let exe = std::env::current_exe().context("current_exe")?;
    let own_sha = sha256_file(&exe).unwrap_or_default();

    loop {
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        let need_launch = match &worker {
            Some(w) => w.session != session || win::process_exited(w.handle),
            None => true,
        };
        if need_launch {
            if let Some(old) = worker.take() {
                win::kill_process(old.handle);
            }
            if session != 0 && session != u32::MAX {
                if let Some(sid) = win::user_sid_for_session(session) {
                    match win::launch_worker_in_session(&exe, session, &sid) {
                        Ok(handle) => {
                            win::append_log(
                                &log,
                                &format!("worker launched session={session} pid_handle={handle:p}"),
                            );
                            worker = Some(WorkerProc { handle, session });
                        }
                        Err(e) => win::append_log(&log, &format!("worker launch failed: {e}")),
                    }
                }
            }
        }

        let elapsed = last_update.elapsed();
        let manual = ctl_flag.load(Ordering::Acquire) && elapsed >= Duration::from_secs(5);
        let periodic = elapsed >= Duration::from_secs(interval);
        if manual || periodic {
            if manual {
                ctl_flag.store(false, Ordering::Release);
            }
            last_update = Instant::now();
            match check_update(&root, &own_sha, &log) {
                Ok(true) => {
                    if let Some(w) = worker.take() {
                        win::kill_process(w.handle);
                    }
                    win::append_log(&log, "updated streamer staged; requesting launcher restart");
                    return Ok(());
                }
                Ok(false) => {}
                Err(e) => win::append_log(&log, &format!("update check failed: {e:#}")),
            }
        }
        thread::sleep(Duration::from_millis(500));
    }
}

fn install_root() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("streamer.exe"));
    // ProgramFiles\McpGatewayAgentSecure\versions\<sha>\streamer.exe
    exe.parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| exe.parent().unwrap_or(Path::new(".")).to_path_buf())
}

fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let data = std::fs::read(path)?;
    Ok(hex::encode(Sha256::digest(&data)))
}

fn load_config(root: &Path) -> anyhow::Result<Config> {
    let text = std::fs::read_to_string(root.join("config.json"))?;
    Ok(serde_json::from_str(&text)?)
}

fn check_update(root: &Path, own_sha: &str, log: &Path) -> anyhow::Result<bool> {
    let cfg = load_config(root).unwrap_or(Config {
        base_url: String::new(),
        update_enabled: false,
    });
    if !cfg.update_enabled || cfg.base_url.trim().is_empty() {
        return Ok(false);
    }
    let (host, port, prefix) = parse_base(&cfg.base_url)?;
    let manifest_bytes = http_get(&host, port, &format!("{prefix}/downloads/manifest.json"), 1 << 20)?;
    let manifest: serde_json::Value = serde_json::from_slice(&manifest_bytes)?;
    let sha = manifest
        .get("streamer_sha256")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let version = manifest
        .get("streamer_version")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) || version.is_empty() {
        return Ok(false);
    }
    if sha == own_sha {
        return Ok(false);
    }
    if let Ok(bad) = std::fs::read_to_string(root.join("bad.sha")) {
        if bad.trim().eq_ignore_ascii_case(&sha) {
            win::append_log(log, &format!("skip known-bad streamer version {version} ({sha})"));
            return Ok(false);
        }
    }
    // 更新必须严格高于当前运行版本，避免重放旧签名版本形成降级。
    if version_is_newer(version, RUNNING_VERSION) != Some(true) {
        win::append_log(
            log,
            &format!("skip streamer version {version:?}: not strictly newer than running {RUNNING_VERSION}"),
        );
        return Ok(false);
    }
    let sig = manifest
        .get("streamer_signature")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    verify_update_signature(version, &sha, sig)?;

    let staging = root.join("staging");
    std::fs::create_dir_all(&staging)?;
    let tmp = staging.join(format!("{sha}.tmp"));
    let bytes = http_get(&host, port, &format!("{prefix}/downloads/streamer.exe"), 128 << 20)?;
    let got = hex::encode(Sha256::digest(&bytes));
    if got != sha {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow!("streamer sha256 mismatch: got {got}, want {sha}"));
    }
    std::fs::write(&tmp, &bytes)?;
    let ver_dir = root.join("versions").join(&sha);
    std::fs::create_dir_all(&ver_dir)?;
    let target = ver_dir.join("streamer.exe");
    let existing_ok = target.exists()
        && sha256_file(&target).map(|h| h == sha).unwrap_or(false);
    if existing_ok {
        let _ = std::fs::remove_file(&tmp);
    } else {
        if target.exists() {
            let _ = std::fs::remove_file(&target);
        }
        std::fs::rename(&tmp, &target)?;
    }
    // 激活前执行最小冒烟，避免把立即崩溃或挂死的版本写进 current.json。
    smoke_test_version(&target, version)?;
    let cur = serde_json::json!({
        "version": version,
        "sha256": sha,
        "file": format!("versions\\{sha}\\streamer.exe")
    });
    let cur_tmp = root.join("current.json.tmp");
    std::fs::write(&cur_tmp, serde_json::to_vec_pretty(&cur)?)?;
    let current_path = root.join("current.json");
    // 仅当正在运行的版本就是 current.json 指向的版本时，才把上一版原子保存为
    // 回滚指针；launcher 已回退到 previous.json 运行时不得覆盖最后一个好版本。
    persist_previous_if_current(root, &current_path, own_sha)?;
    move_replace(&cur_tmp, &current_path)?;
    win::append_log(log, &format!("streamer secure mode {version} ({sha}) activated"));
    Ok(true)
}

fn verify_signature(
    version: &str,
    sha: &str,
    protocol: u32,
    sig_b64: &str,
    pub_b64: &str,
) -> anyhow::Result<()> {
    if pub_b64.is_empty() {
        return Err(anyhow!("update_public_key missing while verification required"));
    }
    let key_bytes = base64::engine::general_purpose::STANDARD
        .decode(pub_b64.trim())
        .context("decode update public key")?;
    let key_arr: [u8; 32] = key_bytes
        .try_into()
        .map_err(|_| anyhow!("update public key must be 32 bytes"))?;
    let key = VerifyingKey::from_bytes(&key_arr)?;
    let sig_bytes = base64::engine::general_purpose::STANDARD
        .decode(sig_b64.trim())
        .context("decode update signature")?;
    let sig = Signature::from_slice(&sig_bytes).map_err(|_| anyhow!("bad signature length"))?;
    let message = format!("v1|{version}|{sha}|{protocol}");
    key.verify_strict(message.as_bytes(), &sig)?;
    Ok(())
}

fn verify_update_signature(version: &str, sha: &str, sig_b64: &str) -> anyhow::Result<()> {
    verify_signature(
        version,
        sha,
        UPDATE_SIGNATURE_VERSION,
        sig_b64,
        BUILTIN_UPDATE_PUBLIC_KEY,
    )
}

fn parse_numeric_version(version: &str) -> Option<Vec<u64>> {
    if version.is_empty() {
        return None;
    }
    version
        .split('.')
        .map(|part| {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse::<u64>().ok()
        })
        .collect()
}

/// 仅接受数字点分版本，缺失的段按 0 处理；格式不合法或非严格更高都返回 None/Some(false)。
fn version_is_newer(candidate: &str, current: &str) -> Option<bool> {
    let candidate = parse_numeric_version(candidate)?;
    let current = parse_numeric_version(current)?;
    let segments = candidate.len().max(current.len());
    for index in 0..segments {
        let left = candidate.get(index).copied().unwrap_or(0);
        let right = current.get(index).copied().unwrap_or(0);
        match left.cmp(&right) {
            VersionOrdering::Greater => return Some(true),
            VersionOrdering::Less => return Some(false),
            VersionOrdering::Equal => {}
        }
    }
    Some(false)
}

fn current_sha_matches_running(pointer_bytes: &[u8], own_sha: &str) -> bool {
    let Ok(pointer) = serde_json::from_slice::<serde_json::Value>(pointer_bytes) else {
        return false;
    };
    pointer
        .get("sha256")
        .and_then(|value| value.as_str())
        .map(|sha| sha.eq_ignore_ascii_case(own_sha))
        .unwrap_or(false)
}

fn persist_previous_if_current(root: &Path, current_path: &Path, own_sha: &str) -> anyhow::Result<()> {
    let current_bytes = match std::fs::read(current_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context("read current.json before update"),
    };
    if !current_sha_matches_running(&current_bytes, own_sha) {
        return Ok(());
    }
    let previous_tmp = root.join("previous.json.tmp");
    let previous_path = root.join("previous.json");
    std::fs::write(&previous_tmp, &current_bytes)?;
    move_replace(&previous_tmp, &previous_path)
}

fn move_replace(tmp: &Path, destination: &Path) -> anyhow::Result<()> {
    let from = wide_path(tmp);
    let to = wide_path(destination);
    let ok = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0x1 | 0x8) };
    if ok == 0 {
        let err = unsafe { win::GetLastError() };
        return Err(anyhow!(
            "replace {} failed err={err}",
            destination.display()
        ));
    }
    Ok(())
}

fn has_version_line(stdout: &[u8], version: &str) -> bool {
    let expected = format!("streamer {version}");
    String::from_utf8_lossy(stdout)
        .lines()
        .any(|line| line == expected)
}

fn smoke_test_version(path: &Path, version: &str) -> anyhow::Result<()> {
    let mut child = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("spawn staged streamer {}", path.display()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("staged streamer stdout unavailable"))?;
    let reader = thread::spawn(move || {
        let mut stdout = stdout.take(64 * 1024);
        let mut buf = Vec::new();
        let result = stdout.read_to_end(&mut buf);
        (result, buf)
    });
    let deadline = Instant::now() + VERSION_SMOKE_TIMEOUT;
    let exit = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                // 超时后不等待读线程，确保冒烟检查本身不会再次无限阻塞。
                drop(reader);
                return Err(anyhow!(
                    "staged streamer --version timed out after {}s",
                    VERSION_SMOKE_TIMEOUT.as_secs()
                ));
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(reader);
                return Err(e).context("wait for staged streamer --version");
            }
        }
    };
    let (read_result, stdout) = reader
        .join()
        .map_err(|_| anyhow!("staged streamer stdout reader panicked"))?;
    read_result.context("read staged streamer --version stdout")?;
    if !exit.success() {
        return Err(anyhow!("staged streamer failed --version smoke: {exit}"));
    }
    if !has_version_line(&stdout, version) {
        return Err(anyhow!(
            "staged streamer --version output missing exact line `streamer {version}`"
        ));
    }
    Ok(())
}

fn parse_base(base: &str) -> anyhow::Result<(String, u16, String)> {
    let rest = base
        .trim()
        .strip_prefix("https://")
        .ok_or_else(|| anyhow!("secure update base_url must be https://"))?;
    let (host_port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].trim_end_matches('/').to_string()),
        None => (rest, String::new()),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().context("port")?),
        None => (host_port.to_string(), 443),
    };
    if host.is_empty() {
        return Err(anyhow!("empty update host"));
    }
    Ok((host, port, path))
}

fn wstr(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn http_get(host: &str, port: u16, path: &str, max: usize) -> anyhow::Result<Vec<u8>> {
    unsafe {
        let session = WinHttpOpen(
            wstr("OAR-Secure-Helper/1").as_ptr(),
            0,
            ptr::null(),
            ptr::null(),
            0,
        );
        if session.is_null() {
            return Err(anyhow!("WinHttpOpen failed"));
        }
        WinHttpSetTimeouts(session, 10000, 10000, 15000, 20000);
        let connect = WinHttpConnect(session, wstr(host).as_ptr(), port, 0);
        if connect.is_null() {
            WinHttpCloseHandle(session);
            return Err(anyhow!("WinHttpConnect failed"));
        }
        // parse_base 只接受 https://，自定义端口同样必须走 TLS。
        let secure_flag = 0x0080_0000;
        let req = WinHttpOpenRequest(
            connect,
            wstr("GET").as_ptr(),
            wstr(path).as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            secure_flag,
        );
        if req.is_null() {
            WinHttpCloseHandle(connect);
            WinHttpCloseHandle(session);
            return Err(anyhow!("WinHttpOpenRequest failed"));
        }
        let send_ok = WinHttpSendRequest(req, ptr::null(), 0, ptr::null_mut(), 0, 0, 0) != 0
            && WinHttpReceiveResponse(req, ptr::null_mut()) != 0;
        if !send_ok {
            WinHttpCloseHandle(req);
            WinHttpCloseHandle(connect);
            WinHttpCloseHandle(session);
            return Err(anyhow!("WinHTTP request failed"));
        }
        let mut status = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        let status_ok = WinHttpQueryHeaders(
            req,
            0x2000_0013,
            ptr::null(),
            &mut status as *mut u32 as *mut c_void,
            &mut len,
            ptr::null_mut(),
        ) != 0;
        if !status_ok || status != 200 {
            WinHttpCloseHandle(req);
            WinHttpCloseHandle(connect);
            WinHttpCloseHandle(session);
            return Err(anyhow!("HTTP status {status}"));
        }
        let mut out = Vec::new();
        let mut buf = [0u8; 16384];
        loop {
            let mut read = 0u32;
            if WinHttpReadData(req, buf.as_mut_ptr() as *mut c_void, buf.len() as u32, &mut read) == 0 {
                let err = win::GetLastError();
                WinHttpCloseHandle(req);
                WinHttpCloseHandle(connect);
                WinHttpCloseHandle(session);
                return Err(anyhow!("WinHttpReadData failed err={err}"));
            }
            // WinHTTP 用 read==0 表示响应结束；API 返回失败时不能当作正常 EOF。
            if read == 0 {
                break;
            }
            out.extend_from_slice(&buf[..read as usize]);
            if out.len() > max {
                WinHttpCloseHandle(req);
                WinHttpCloseHandle(connect);
                WinHttpCloseHandle(session);
                return Err(anyhow!("response exceeds limit"));
            }
        }
        WinHttpCloseHandle(req);
        WinHttpCloseHandle(connect);
        WinHttpCloseHandle(session);
        Ok(out)
    }
}

fn ctl_server(flag: Arc<AtomicBool>) {
    let name = wstr(CTL_PIPE);
    let sddl = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)";
    loop {
        let Ok((mut sa, sd)) = win::make_security_attributes(sddl) else {
            thread::sleep(Duration::from_secs(1));
            continue;
        };
        let handle = unsafe {
            win::CreateNamedPipeW(
                name.as_ptr(),
                0x3 | 0x0008_0000,
                0x8,
                1,
                4096,
                4096,
                0,
                &mut sa,
            )
        };
        win::free_security_descriptor(sd);
        if handle.is_null() || handle == win::INVALID_HANDLE_VALUE {
            thread::sleep(Duration::from_secs(1));
            continue;
        }
        let ok = unsafe { win::ConnectNamedPipe(handle, ptr::null_mut()) };
        let err = unsafe { win::GetLastError() };
        if ok != 0 || err == 535 {
            let mode = 1u32; // PIPE_NOWAIT，恶意客户端不发送数据也不会卡住更新线程
            unsafe {
                win::SetNamedPipeHandleState(handle, &mode, ptr::null(), ptr::null());
            }
            let mut buf = [0u8; 128];
            let mut read = 0u32;
            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline {
                let mut avail = 0u32;
                let peek = unsafe {
                    win::PeekNamedPipe(
                        handle,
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
                if avail > 0 {
                    unsafe {
                        win::ReadFile(
                            handle,
                            buf.as_mut_ptr() as *mut c_void,
                            buf.len().min(avail as usize) as u32,
                            &mut read,
                            ptr::null_mut(),
                        );
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let text = String::from_utf8_lossy(&buf[..read as usize]);
            if text.contains("check_now") {
                flag.store(true, Ordering::Release);
            }
            unsafe {
                win::DisconnectNamedPipe(handle);
            }
        }
        unsafe {
            win::CloseHandle(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn update_signature_roundtrip_and_tamper_rejection() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let pub_b64 = base64::engine::general_purpose::STANDARD
            .encode(key.verifying_key().to_bytes());
        let version = "0.1.0";
        let sha = "a".repeat(64);
        let message = format!("v1|{version}|{sha}|1");
        let sig = key.sign(message.as_bytes());
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode(sig.to_bytes());
        assert!(verify_signature(version, &sha, 1, &sig_b64, &pub_b64).is_ok());
        assert!(verify_signature("0.1.1", &sha, 1, &sig_b64, &pub_b64).is_err());
        assert!(verify_signature(version, &sha, 1, "", &pub_b64).is_err());
        let other_pub = base64::engine::general_purpose::STANDARD
            .encode(SigningKey::from_bytes(&[8u8; 32]).verifying_key().to_bytes());
        assert!(verify_signature(version, &sha, 1, &sig_b64, &other_pub).is_err());
    }

    #[test]
    fn update_signature_matches_signing_tool_vector() {
        // 固定向量由 packaging/sign_streamer.py 对应算法生成，校验
        // Python 工具与 Rust broker 的消息格式、原始字节布局一致。
        let pub_b64 = "6kpsY+KcUgq+9VB7Ey7F+ZVHdq6+vnuSQh7qaRRG0iw=";
        let sig_b64 = "XFs5Ia1qNEM3uo4J7fd51uAiSv040RRqU2X3TC5NMrFuMu/5Si1vWwsSxaXYlwaXJqt6VV+fZLPggrgsBmkDAg==";
        let sha = "a".repeat(64);
        assert!(verify_signature("0.1.0", &sha, 1, sig_b64, pub_b64).is_ok());
        assert!(verify_signature("0.1.0", &sha, 2, sig_b64, pub_b64).is_err());
        assert!(verify_signature("0.1.1", &sha, 1, sig_b64, pub_b64).is_err());
    }

    #[test]
    fn legacy_config_update_key_cannot_override_builtin_trust_anchor() {
        let attacker = SigningKey::from_bytes(&[9u8; 32]);
        let attacker_pub = base64::engine::general_purpose::STANDARD
            .encode(attacker.verifying_key().to_bytes());
        let version = "9.9.9";
        let sha = "b".repeat(64);
        let message = format!("v1|{version}|{sha}|1");
        let sig_b64 = base64::engine::general_purpose::STANDARD
            .encode(attacker.sign(message.as_bytes()).to_bytes());
        let cfg: Config = serde_json::from_str(&format!(
            r#"{{"base_url":"https://example.com","update_enabled":true,"update_public_key":"{attacker_pub}","require_signature":false}}"#
        ))
        .unwrap();
        assert_eq!(cfg.base_url, "https://example.com");
        assert!(cfg.update_enabled);
        // 配置中残留的 update_public_key 可以解析，但不能替换内置验签公钥。
        assert!(verify_signature(version, &sha, 1, &sig_b64, &attacker_pub).is_ok());
        assert!(verify_update_signature(version, &sha, &sig_b64).is_err());
        assert!(verify_update_signature(version, &sha, "").is_err());
    }

    #[test]
    fn numeric_version_gate_rejects_equal_older_and_malformed() {
        assert_eq!(version_is_newer("0.2.3", "0.2.2"), Some(true));
        assert_eq!(version_is_newer("0.3", "0.2.9"), Some(true));
        assert_eq!(version_is_newer("1.0.0", "0.2.2"), Some(true));
        assert_eq!(version_is_newer("0.10.0", "0.9.9"), Some(true));
        assert_eq!(version_is_newer("0.2.2.1", "0.2.2"), Some(true));
        assert_eq!(version_is_newer("0.2.2", "0.2.2"), Some(false));
        assert_eq!(version_is_newer("0.2.2.0", "0.2.2"), Some(false));
        assert_eq!(version_is_newer("0.1.99", "0.2.2"), Some(false));
        assert_eq!(version_is_newer("0.2.2-beta", "0.2.2"), None);
        assert_eq!(version_is_newer("0.2..3", "0.2.2"), None);
        assert_eq!(version_is_newer("", "0.2.2"), None);
        assert_eq!(version_is_newer("0.2.2", "0.2.2"), Some(false));
        assert_eq!(version_is_newer(RUNNING_VERSION, RUNNING_VERSION), Some(false));
    }

    #[test]
    fn previous_pointer_requires_current_to_match_running_sha() {
        let own_sha = "a".repeat(64);
        let same = format!(
            r#"{{"version":"0.2.2","sha256":"{}","file":"versions\\{}\\streamer.exe"}}"#,
            own_sha.to_ascii_uppercase(),
            own_sha
        );
        assert!(current_sha_matches_running(same.as_bytes(), &own_sha));
        let fallback = format!(
            r#"{{"version":"0.2.3","sha256":"{}","file":"versions\\{}\\streamer.exe"}}"#,
            "b".repeat(64),
            "b".repeat(64)
        );
        assert!(!current_sha_matches_running(fallback.as_bytes(), &own_sha));
        assert!(!current_sha_matches_running(b"{}", &own_sha));
        assert!(!current_sha_matches_running(b"not json", &own_sha));
    }

    #[test]
    fn version_smoke_requires_exact_stdout_line() {
        assert!(has_version_line(b"streamer 0.2.2\n", "0.2.2"));
        assert!(has_version_line(b"noise\r\nstreamer 0.2.2\r\n", "0.2.2"));
        assert!(!has_version_line(b"streamer 0.2.20\n", "0.2.2"));
        assert!(!has_version_line(b"prefix streamer 0.2.2\n", "0.2.2"));
        assert!(!has_version_line(b"", "0.2.2"));
    }

    #[test]
    fn base_url_requires_https_and_parses_port() {
        assert!(parse_base("http://example.com").is_err());
        let (host, port, prefix) = parse_base("https://example.com:8443/base/").unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(port, 8443);
        assert_eq!(prefix, "/base");
    }
}
