//! 文件传输的接收、原子落盘与清理逻辑。
//!
//! 上传先写入目标目录内的 `.part` 临时文件，核对声明大小与可选 SHA-256 后，
//! 再以不覆盖已有文件的方式原子发布为最终文件；取消、断线、超时或失败均由
//! `ActiveUpload` 的析构逻辑清理临时文件。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use sha2::{Digest, Sha256};

pub const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
pub const CHUNK_RAW_BYTES: usize = 16 * 1024;
/// 上传期间超过该时长没有新的分片，即判定为超时并清理临时文件。
pub const UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// 启动时只回收超过该时长的遗留临时文件，避免误删其他并发上传中的文件。
pub const STALE_PARTIAL_AGE: Duration = Duration::from_secs(24 * 60 * 60);
pub const PARTIAL_PREFIX: &str = ".omni-upload-";
pub const PARTIAL_SUFFIX: &str = ".part";
const MAX_NAME_CONFLICTS: u32 = 10_000;

static NEXT_PARTIAL_SEQ: AtomicU64 = AtomicU64::new(1);

fn is_partial_file_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with(PARTIAL_PREFIX) && lower.ends_with(PARTIAL_SUFFIX)
}

/// 严格净化单个文件名组件，拒绝路径穿越、非法字符、Windows 保留名和内部临时名。
pub fn sanitize_filename(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.contains("..") {
        return None;
    }
    let base = trimmed.replace('\\', "/");
    let name = base.rsplit('/').next()?.trim();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    let cleaned: String = name
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
                )
        })
        .take(180)
        .collect();
    let cleaned = cleaned
        .trim()
        .trim_end_matches(|c| c == '.' || c == ' ')
        .to_string();
    if cleaned.is_empty() || is_partial_file_name(&cleaned) {
        return None;
    }
    let upper_stem = cleaned
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(|c| c == ' ' || c == '.')
        .to_ascii_uppercase();
    if matches!(
        upper_stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
            | "CONIN$" | "CONOUT$"
    ) {
        return None;
    }
    Some(cleaned)
}

pub fn resolve_safe_dir(kind: &str) -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)?;
    let sub = match kind {
        "desktop" => "Desktop",
        _ => "Downloads",
    };
    let p = home.join(sub);
    if p.is_dir() {
        Some(p)
    } else {
        Some(home)
    }
}

fn fallback_write_dir() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)?;
    let p = home.join("Public");
    p.is_dir().then_some(p)
}

fn candidate_file_name(filename: &str, index: u32) -> String {
    if index == 0 {
        return filename.to_string();
    }
    let path = Path::new(filename);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(filename);
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    if ext.is_empty() {
        format!("{stem} ({index})")
    } else {
        format!("{stem} ({index}).{ext}")
    }
}

fn parse_sha256(raw: &str) -> Result<[u8; 32], String> {
    let bytes = raw.as_bytes();
    if bytes.len() != 64 {
        return Err("哈希格式不正确（应为 64 位十六进制）".to_string());
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = match bytes[i * 2] {
            b'0'..=b'9' => bytes[i * 2] - b'0',
            b'a'..=b'f' => bytes[i * 2] - b'a' + 10,
            b'A'..=b'F' => bytes[i * 2] - b'A' + 10,
            _ => return Err("哈希格式不正确（应为 64 位十六进制）".to_string()),
        };
        let lo = match bytes[i * 2 + 1] {
            b'0'..=b'9' => bytes[i * 2 + 1] - b'0',
            b'a'..=b'f' => bytes[i * 2 + 1] - b'a' + 10,
            b'A'..=b'F' => bytes[i * 2 + 1] - b'A' + 10,
            _ => return Err("哈希格式不正确（应为 64 位十六进制）".to_string()),
        };
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn prepare_upload(
    raw_name: &str,
    expected_size: u64,
    sha256: Option<&str>,
) -> Result<(String, Option<[u8; 32]>), String> {
    if expected_size > MAX_FILE_BYTES {
        return Err(format!(
            "文件过大（上限 {} MB）",
            MAX_FILE_BYTES / 1024 / 1024
        ));
    }
    let name = sanitize_filename(raw_name).ok_or_else(|| "非法文件名".to_string())?;
    let expected_sha = match sha256 {
        Some(hash) => Some(parse_sha256(hash)?),
        None => None,
    };
    Ok((name, expected_sha))
}

fn create_partial_file(dir: &Path, id: u32) -> io::Result<(File, PathBuf)> {
    for _ in 0..32 {
        let seq = NEXT_PARTIAL_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let name = format!(
            "{PARTIAL_PREFIX}{}-{}-{}-{}{PARTIAL_SUFFIX}",
            std::process::id(),
            id,
            seq,
            nanos
        );
        let path = dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "无法创建唯一的临时文件",
    ))
}

fn is_disk_full(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::StorageFull
        || matches!(e.raw_os_error(), Some(39) | Some(112))
        || (cfg!(unix) && matches!(e.raw_os_error(), Some(28) | Some(69)))
}

fn io_error_message(action: &str, e: io::Error) -> String {
    if is_disk_full(&e) {
        "磁盘空间不足，文件未保存".to_string()
    } else if e.kind() == io::ErrorKind::PermissionDenied {
        format!("{action}失败：没有权限（{e}）")
    } else {
        format!("{action}失败：{e}")
    }
}

fn is_conflict_error(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::AlreadyExists || matches!(e.raw_os_error(), Some(80) | Some(183))
}

#[cfg(target_os = "windows")]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};

    let from_wide: Vec<u16> = from
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let to_wide: Vec<u16> = to
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // 不带 MOVEFILE_REPLACE_EXISTING：目标已存在时由系统原子拒绝，绝不覆盖同名文件。
    let result = unsafe {
        MoveFileExW(
            PCWSTR(from_wide.as_ptr()),
            PCWSTR(to_wide.as_ptr()),
            MOVEFILE_WRITE_THROUGH,
        )
    };
    result.map_err(|err| {
        let code = err.code().0 as u32;
        let win32 = if code & 0xFFFF_0000 == 0x8007_0000 {
            code & 0xFFFF
        } else {
            code
        };
        io::Error::from_raw_os_error(win32 as i32)
    })
}

#[cfg(not(target_os = "windows"))]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    // 非 Windows 平台用同目录硬链接原子占用最终名，再移除临时名，避免 rename 覆盖同名文件。
    fs::hard_link(from, to)?;
    let _ = fs::remove_file(from);
    Ok(())
}

fn commit_partial(temp: &Path, dir: &Path, base_name: &str) -> Result<(PathBuf, String), String> {
    for i in 0..MAX_NAME_CONFLICTS {
        let name = candidate_file_name(base_name, i);
        let candidate = dir.join(&name);
        match rename_no_replace(temp, &candidate) {
            Ok(()) => return Ok((candidate, name)),
            Err(e) if is_conflict_error(&e) => continue,
            Err(e) => return Err(io_error_message("保存文件", e)),
        }
    }
    Err("同名文件过多，无法保存".to_string())
}

pub struct ActiveUpload {
    pub id: u32,
    base_name: String,
    dest_dir: PathBuf,
    temp_path: PathBuf,
    file: Option<File>,
    written: u64,
    expected: u64,
    expected_sha256: Option<[u8; 32]>,
    hasher: Option<Sha256>,
    last_activity: Instant,
    committed: bool,
    #[cfg(test)]
    test_write_failure: Option<(usize, i32)>,
}

impl ActiveUpload {
    pub fn start(
        id: u32,
        raw_name: &str,
        expected_size: u64,
        sha256: Option<&str>,
    ) -> Result<Self, String> {
        let (base_name, expected_sha) = prepare_upload(raw_name, expected_size, sha256)?;
        let primary =
            resolve_safe_dir("downloads").ok_or_else(|| "找不到 Downloads 目录".to_string())?;
        match Self::create_in_dir(id, base_name, expected_size, expected_sha, &primary) {
            Ok(up) => Ok(up),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                // macOS 的 ~/Downloads 受 TCC 保护，被拒时回退到 ~/Public。
                if let Some(fallback) = fallback_write_dir().filter(|p| p != &primary) {
                    let (name, expected) = prepare_upload(raw_name, expected_size, sha256)?;
                    Self::create_in_dir(id, name, expected_size, expected, &fallback)
                        .map_err(|fe| io_error_message("创建临时文件", fe))
                } else {
                    Err(io_error_message("创建临时文件", e))
                }
            }
            Err(e) => Err(io_error_message("创建临时文件", e)),
        }
    }

    pub fn start_in(
        dir: &Path,
        id: u32,
        raw_name: &str,
        expected_size: u64,
        sha256: Option<&str>,
    ) -> Result<Self, String> {
        let (base_name, expected_sha) = prepare_upload(raw_name, expected_size, sha256)?;
        Self::create_in_dir(id, base_name, expected_size, expected_sha, dir)
            .map_err(|e| io_error_message("创建临时文件", e))
    }

    fn create_in_dir(
        id: u32,
        base_name: String,
        expected_size: u64,
        expected_sha: Option<[u8; 32]>,
        dir: &Path,
    ) -> io::Result<Self> {
        let (file, temp_path) = create_partial_file(dir, id)?;
        Ok(Self {
            id,
            base_name,
            dest_dir: dir.to_path_buf(),
            temp_path,
            file: Some(file),
            written: 0,
            expected: expected_size,
            expected_sha256: expected_sha,
            hasher: expected_sha.map(|_| Sha256::new()),
            last_activity: Instant::now(),
            committed: false,
            #[cfg(test)]
            test_write_failure: None,
        })
    }

    pub fn idle_for(&self) -> Duration {
        self.last_activity.elapsed()
    }

    pub fn write_b64(&mut self, b64: &str) -> Result<u64, String> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("base64 解码失败：{e}"))?;
        let next_written = self.written.saturating_add(bytes.len() as u64);
        if next_written > MAX_FILE_BYTES {
            return Err("超出文件大小限制".to_string());
        }
        if next_written > self.expected {
            return Err("上传内容超过声明大小".to_string());
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| "上传文件已关闭".to_string())?;
        #[cfg(test)]
        if let Some((partial_bytes, error_code)) = self.test_write_failure.take() {
            // 模拟已写入部分分片后磁盘写满：真实路径会由 write_all 返回同样错误并保留半成品待清理。
            let partial = partial_bytes.min(bytes.len());
            if partial > 0 {
                file.write_all(&bytes[..partial])
                    .map_err(|e| io_error_message("写入文件", e))?;
            }
            return Err(io_error_message(
                "写入文件",
                io::Error::from_raw_os_error(error_code),
            ));
        }
        file.write_all(&bytes)
            .map_err(|e| io_error_message("写入文件", e))?;
        self.written = next_written;
        if let Some(hasher) = self.hasher.as_mut() {
            hasher.update(&bytes);
        }
        self.last_activity = Instant::now();
        Ok(self.written)
    }

    pub fn finish(mut self) -> Result<(String, String, u64), String> {
        let mut file = self
            .file
            .take()
            .ok_or_else(|| "上传文件已关闭".to_string())?;
        file.flush()
            .map_err(|e| io_error_message("刷新文件", e))?;
        file.sync_all()
            .map_err(|e| io_error_message("刷新文件", e))?;
        // Windows 上必须先关闭句柄，后续改名才不会因占用失败。
        drop(file);

        let meta = fs::metadata(&self.temp_path).map_err(|e| io_error_message("校验文件", e))?;
        if self.written != self.expected || meta.len() != self.expected {
            return Err(format!(
                "文件大小不一致（应为 {} 字节，实际 {} 字节）",
                self.expected,
                meta.len()
            ));
        }
        if let Some(expected) = self.expected_sha256 {
            let hasher = self
                .hasher
                .take()
                .ok_or_else(|| "缺少 SHA-256 校验状态".to_string())?;
            let actual = hasher.finalize();
            if actual.as_slice() != expected.as_slice() {
                return Err("SHA-256 校验失败，文件未保存".to_string());
            }
        }

        let (path, name) = commit_partial(&self.temp_path, &self.dest_dir, &self.base_name)?;
        self.committed = true;
        Ok((name, path.to_string_lossy().into_owned(), self.written))
    }
}

impl Drop for ActiveUpload {
    fn drop(&mut self) {
        // 先关闭句柄，否则 Windows 无法移除仍被占用的临时文件。
        self.file.take();
        if !self.committed {
            let _ = fs::remove_file(&self.temp_path);
        }
    }
}

/// 清理指定目录下超过 `max_age` 的遗留 `.part` 文件，只处理普通文件且不跟随符号链接。
pub fn cleanup_expired_uploads(dir: &Path, now: SystemTime, max_age: Duration) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !is_partial_file_name(&name) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() || file_type.is_symlink() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age < max_age {
            continue;
        }
        if fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// streamer 启动时扫描上传可能落到的目录，回收过期遗留的临时文件。
pub fn cleanup_expired_uploads_default() -> usize {
    let now = SystemTime::now();
    let mut dirs = Vec::new();
    if let Some(downloads) = resolve_safe_dir("downloads") {
        dirs.push(downloads);
    }
    if let Some(public) = fallback_write_dir() {
        if !dirs.contains(&public) {
            dirs.push(public);
        }
    }
    dirs.iter()
        .map(|dir| cleanup_expired_uploads(dir, now, STALE_PARTIAL_AGE))
        .sum()
}

pub fn list_dir_entries_checked(kind: &str) -> Result<Vec<serde_json::Value>, String> {
    let dir = resolve_safe_dir(kind).ok_or_else(|| "找不到目标目录".to_string())?;
    let rd = fs::read_dir(&dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            format!(
                "没有权限读取 {}（请在系统设置 → 隐私与安全性 → 文件与文件夹 中允许本程序）",
                dir.display()
            )
        } else {
            format!("读取目录失败: {e}")
        }
    })?;
    let mut rows: Vec<(u64, String, u64)> = Vec::new();
    for entry in rd.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        rows.push((mtime, name, meta.len()));
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(rows
        .into_iter()
        .take(40)
        .map(|(mtime, name, size)| {
            serde_json::json!({
                "name": name,
                "size": size,
                "mtime": mtime,
            })
        })
        .collect())
}

#[allow(dead_code)]
pub fn list_dir_entries(kind: &str) -> Vec<serde_json::Value> {
    list_dir_entries_checked(kind).unwrap_or_default()
}

pub fn read_file_chunks(kind: &str, raw_name: &str) -> Result<(String, u64, Vec<String>), String> {
    let name = sanitize_filename(raw_name).ok_or_else(|| "非法文件名".to_string())?;
    let dir = resolve_safe_dir(kind).ok_or_else(|| "找不到目录".to_string())?;
    let path = dir.join(&name);
    let meta = fs::metadata(&path).map_err(|e| format!("读取失败: {e}"))?;
    if !meta.is_file() {
        return Err("不是普通文件".to_string());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "文件过大（上限 {} MB）",
            MAX_FILE_BYTES / 1024 / 1024
        ));
    }
    let mut f = File::open(&path).map_err(|e| format!("打开失败: {e}"))?;
    let mut buf = vec![0u8; CHUNK_RAW_BYTES];
    let mut chunks = Vec::new();
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取失败: {e}"))?;
        if n == 0 {
            break;
        }
        chunks.push(base64::engine::general_purpose::STANDARD.encode(&buf[..n]));
    }
    Ok((name, meta.len(), chunks))
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn test_dir(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "omni_ft_test_{tag}_{}_{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn sha_hex(bytes: &[u8]) -> String {
        let digest = Sha256::digest(bytes);
        let mut out = String::with_capacity(64);
        for b in digest {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn sanitize_blocks_traversal_reserved_and_internal_temps() {
        assert_eq!(sanitize_filename("../../evil.exe"), None);
        assert_eq!(sanitize_filename("C:\\Windows\\cmd.exe").as_deref(), Some("cmd.exe"));
        assert_eq!(sanitize_filename("CON.txt"), None);
        assert_eq!(sanitize_filename("CON .txt"), None);
        assert_eq!(sanitize_filename("CONIN$"), None);
        assert_eq!(sanitize_filename(".omni-upload-1.part"), None);
        assert_eq!(sanitize_filename(".OMNI-UPLOAD-1.PART"), None);
        assert_eq!(sanitize_filename("a\tb.pdf").as_deref(), Some("ab.pdf"));
        assert_eq!(sanitize_filename("hello world.pdf").as_deref(), Some("hello world.pdf"));
        assert_eq!(sanitize_filename("a/b/c.png").as_deref(), Some("c.png"));
        assert_eq!(sanitize_filename("   "), None);
    }

    #[test]
    fn upload_writes_part_verifies_size_and_sha_then_commits() {
        let dir = test_dir("commit");
        let payload: Vec<u8> = (0..(CHUNK_RAW_BYTES * 2 + 123))
            .map(|i| (i % 251) as u8)
            .collect();
        let digest = sha_hex(&payload);
        let mut up = ActiveUpload::start_in(
            &dir,
            7,
            "demo.bin",
            payload.len() as u64,
            Some(&digest),
        )
        .unwrap();
        let temp_path = up.temp_path.clone();
        assert_eq!(temp_path.parent(), Some(dir.as_path()));
        assert!(temp_path.file_name().unwrap().to_string_lossy().ends_with(".part"));
        assert!(!dir.join("demo.bin").exists());

        for chunk in payload.chunks(CHUNK_RAW_BYTES) {
            up.write_b64(&b64(chunk)).unwrap();
        }
        let (name, saved_path, written) = up.finish().unwrap();
        assert_eq!(name, "demo.bin");
        assert_eq!(saved_path, dir.join("demo.bin").to_string_lossy());
        assert_eq!(written, payload.len() as u64);
        assert_eq!(fs::read(dir.join("demo.bin")).unwrap(), payload);
        assert!(!temp_path.exists());
        assert_eq!(file_names(&dir), vec!["demo.bin"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_name_conflict_never_overwrites_existing_or_racing_file() {
        let dir = test_dir("conflict");
        fs::write(dir.join("demo.bin"), b"first").unwrap();

        let mut up = ActiveUpload::start_in(&dir, 1, "demo.bin", 6, None).unwrap();
        up.write_b64(&b64(b"second")).unwrap();
        let (name, _, _) = up.finish().unwrap();
        assert_eq!(name, "demo (1).bin");
        assert_eq!(fs::read(dir.join("demo.bin")).unwrap(), b"first");
        assert_eq!(fs::read(dir.join("demo (1).bin")).unwrap(), b"second");

        // 模拟开始上传后，目标名被其他程序抢先占用：提交时仍应顺延而不覆盖。
        let mut racing = ActiveUpload::start_in(&dir, 2, "race.bin", 6, None).unwrap();
        racing.write_b64(&b64(b"winner")).unwrap();
        fs::write(dir.join("race.bin"), b"other").unwrap();
        let (race_name, _, _) = racing.finish().unwrap();
        assert_eq!(race_name, "race (1).bin");
        assert_eq!(fs::read(dir.join("race.bin")).unwrap(), b"other");
        assert_eq!(fs::read(dir.join("race (1).bin")).unwrap(), b"winner");
        assert!(file_names(&dir).iter().all(|n| !n.ends_with(".part")));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn size_and_hash_failures_clean_partial_file() {
        let dir = test_dir("verify");

        let err = match ActiveUpload::start_in(&dir, 0, "too-large.bin", MAX_FILE_BYTES + 1, None) {
            Err(e) => e,
            Ok(up) => {
                drop(up);
                panic!("超过上限的文件不应启动上传");
            }
        };
        assert!(err.contains("文件过大"), "{err}");
        assert!(file_names(&dir).is_empty());

        let mut short = ActiveUpload::start_in(&dir, 1, "short.bin", 4, None).unwrap();
        short.write_b64(&b64(b"abc")).unwrap();
        let err = short.finish().unwrap_err();
        assert!(err.contains("大小不一致"), "{err}");
        assert!(file_names(&dir).is_empty());

        let mut long = ActiveUpload::start_in(&dir, 2, "long.bin", 4, None).unwrap();
        let err = long.write_b64(&b64(b"abcde")).unwrap_err();
        assert!(err.contains("声明大小"), "{err}");
        drop(long);
        assert!(file_names(&dir).is_empty());

        let wrong_hash = sha_hex(b"another");
        let mut bad_hash =
            ActiveUpload::start_in(&dir, 3, "bad-hash.bin", 3, Some(&wrong_hash)).unwrap();
        bad_hash.write_b64(&b64(b"abc")).unwrap();
        let err = bad_hash.finish().unwrap_err();
        assert!(err.contains("SHA-256 校验失败"), "{err}");
        assert!(file_names(&dir).is_empty());

        let err = match ActiveUpload::start_in(&dir, 4, "bad-format.bin", 3, Some("not-a-sha")) {
            Err(e) => e,
            Ok(up) => {
                drop(up);
                panic!("非法哈希格式不应启动上传");
            }
        };
        assert!(err.contains("哈希格式不正确"), "{err}");
        assert!(file_names(&dir).is_empty());

        let invalid_hex = "g".repeat(64);
        let err =
            match ActiveUpload::start_in(&dir, 4, "bad-hex.bin", 3, Some(&invalid_hex)) {
                Err(e) => e,
                Ok(up) => {
                    drop(up);
                    panic!("非法十六进制哈希不应启动上传");
                }
            };
        assert!(err.contains("哈希格式不正确"), "{err}");
        assert!(file_names(&dir).is_empty());

        // 没有哈希的旧客户端仍只校验大小并正常提交。
        let mut legacy = ActiveUpload::start_in(&dir, 5, "legacy.txt", 3, None).unwrap();
        legacy.write_b64(&b64(b"abc")).unwrap();
        legacy.finish().unwrap();
        assert_eq!(fs::read(dir.join("legacy.txt")).unwrap(), b"abc");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_or_drop_removes_partial_file() {
        let dir = test_dir("cancel");
        let mut up = ActiveUpload::start_in(&dir, 9, "cancelled.bin", 8, None).unwrap();
        up.write_b64(&b64(b"half")).unwrap();
        let temp = up.temp_path.clone();
        drop(up);
        assert!(!temp.exists());
        assert!(file_names(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn path_traversal_is_rejected_before_creating_files() {
        let dir = test_dir("path");
        assert!(ActiveUpload::start_in(&dir, 1, "../../escape.bin", 3, None).is_err());
        // 含路径分隔符的输入只会保留最后一段文件名，文件仍落在指定目录内。
        let mut nested = ActiveUpload::start_in(&dir, 2, "sub/dir/escape.bin", 3, None).unwrap();
        nested.write_b64(&b64(b"abc")).unwrap();
        let (name, saved, _) = nested.finish().unwrap();
        assert_eq!(name, "escape.bin");
        assert_eq!(saved, dir.join("escape.bin").to_string_lossy());
        assert!(ActiveUpload::start_in(&dir, 3, ".omni-upload-forged.part", 3, None).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_removes_only_expired_internal_partials() {
        let dir = test_dir("cleanup");
        let old_time = SystemTime::now() - Duration::from_secs(48 * 60 * 60);
        let old_partial = dir.join(".omni-upload-old.part");
        let recent_partial = dir.join(".omni-upload-recent.part");
        let unrelated_old = dir.join("old-normal.part");
        let old_dir = dir.join(".omni-upload-dir.part");
        for path in [&old_partial, &recent_partial, &unrelated_old] {
            File::create(path).unwrap();
        }
        fs::create_dir(&old_dir).unwrap();
        for path in [&old_partial, &unrelated_old] {
            let f = OpenOptions::new().write(true).open(path).unwrap();
            f.set_modified(old_time).unwrap();
        }

        let removed = cleanup_expired_uploads(
            &dir,
            SystemTime::now(),
            Duration::from_secs(24 * 60 * 60),
        );
        assert_eq!(removed, 1);
        assert!(!old_partial.exists());
        assert!(recent_partial.exists());
        assert!(unrelated_old.exists());
        assert!(old_dir.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_full_and_conflict_errors_are_classified() {
        let disk_full = io::Error::from_raw_os_error(112);
        let msg = io_error_message("写入文件", disk_full);
        assert!(msg.contains("磁盘空间不足"), "{msg}");
        assert!(!msg.contains("112"), "{msg}");
        assert!(is_conflict_error(&io::Error::from_raw_os_error(80)));
        assert!(is_conflict_error(&io::Error::from_raw_os_error(183)));
        assert!(!is_conflict_error(&io::Error::from_raw_os_error(112)));
    }

    #[test]
    fn disk_full_after_partial_write_cleans_temp_file_and_keeps_final_absent() {
        let dir = test_dir("disk_full");
        let mut up = ActiveUpload::start_in(&dir, 6, "full.bin", 8, None).unwrap();
        let temp = up.temp_path.clone();
        // 模拟底层已落盘 3 字节后返回 Windows ERROR_DISK_FULL(112)。
        up.test_write_failure = Some((3, 112));
        let err = up.write_b64(&b64(b"abcdefgh")).unwrap_err();
        assert!(err.contains("磁盘空间不足"), "{err}");
        assert!(temp.exists(), "失败瞬间临时文件应仍存在，由析构负责清理");
        drop(up);
        assert!(!temp.exists(), "磁盘写满失败后应清理临时文件");
        assert!(!dir.join("full.bin").exists());
        assert!(file_names(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
