//! Safe bidirectional file transfer over WebRTC DataChannel (Downloads/Desktop).
//! Zero extra dependencies; streams uploads directly to disk to keep RAM flat.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use base64::Engine;

pub const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
pub const CHUNK_RAW_BYTES: usize = 16 * 1024;

/// Strictly sanitize a single filename component (no path traversal or invalid chars).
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
        .filter(|&c| !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        .take(180)
        .collect();
    let cleaned = cleaned.trim().trim_end_matches('.').to_string();
    if cleaned.is_empty() {
        return None;
    }
    let upper_stem = cleaned
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    if matches!(
        upper_stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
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

pub fn unique_dest_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(filename);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(filename);
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    for i in 1..1000 {
        let next = if ext.is_empty() {
            format!("{stem} ({i})")
        } else {
            format!("{stem} ({i}).{ext}")
        };
        let p = dir.join(next);
        if !p.exists() {
            return p;
        }
    }
    candidate
}

pub struct ActiveUpload {
    pub id: u32,
    pub name: String,
    pub path: PathBuf,
    pub file: File,
    pub written: u64,
    pub expected: u64,
}

impl ActiveUpload {
    pub fn start(id: u32, raw_name: &str, expected_size: u64) -> Result<Self, String> {
        if expected_size > MAX_FILE_BYTES {
            return Err(format!("文件过大（上限 {} MB）", MAX_FILE_BYTES / 1024 / 1024));
        }
        let name = sanitize_filename(raw_name).ok_or_else(|| "非法文件名".to_string())?;
        let dir = resolve_safe_dir("downloads").ok_or_else(|| "找不到 Downloads 目录".to_string())?;
        let mut path = unique_dest_path(&dir, &name);
        let file = match File::create(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                // On macOS, ~/Downloads is TCC-protected; fall back to ~/Public when denied.
                let fallback = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|h| h.join("Public"))
                    .filter(|p| p.is_dir());
                if let Some(pub_dir) = fallback {
                    path = unique_dest_path(&pub_dir, &name);
                    File::create(&path).map_err(|fe| format!("创建文件失败: {fe}"))?
                } else {
                    return Err(format!("没有权限写入 Downloads 目录: {e}"));
                }
            }
            Err(e) => return Err(format!("创建文件失败: {e}")),
        };
        let final_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&name)
            .to_string();
        Ok(Self {
            id,
            name: final_name,
            path,
            file,
            written: 0,
            expected: expected_size,
        })
    }

    pub fn write_b64(&mut self, b64: &str) -> Result<u64, String> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| format!("base64 解码失败: {e}"))?;
        if self.written + bytes.len() as u64 > MAX_FILE_BYTES {
            return Err("超出文件大小限制".to_string());
        }
        self.file
            .write_all(&bytes)
            .map_err(|e| format!("写入失败: {e}"))?;
        self.written += bytes.len() as u64;
        Ok(self.written)
    }

    pub fn finish(mut self) -> Result<(String, String, u64), String> {
        self.file.flush().map_err(|e| format!("刷新失败: {e}"))?;
        Ok((
            self.name,
            self.path.to_string_lossy().into_owned(),
            self.written,
        ))
    }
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
        return Err(format!("文件过大（上限 {} MB）", MAX_FILE_BYTES / 1024 / 1024));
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

    #[test]
    fn sanitize_blocks_traversal_and_reserved() {
        assert_eq!(sanitize_filename("../../evil.exe"), None);
        assert_eq!(sanitize_filename("C:\\Windows\\cmd.exe").as_deref(), Some("cmd.exe"));
        assert_eq!(sanitize_filename("CON.txt"), None);
        assert_eq!(sanitize_filename("hello world.pdf").as_deref(), Some("hello world.pdf"));
        assert_eq!(sanitize_filename("a/b/c.png").as_deref(), Some("c.png"));
        assert_eq!(sanitize_filename("   "), None);
    }

    #[test]
    fn unique_dest_avoids_overwrite_and_chunks_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("omni_ft_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);
        let p1 = unique_dest_path(&tmp, "demo.bin");
        assert_eq!(p1.file_name().unwrap(), "demo.bin");
        fs::write(&p1, b"first").unwrap();
        let p2 = unique_dest_path(&tmp, "demo.bin");
        assert_eq!(p2.file_name().unwrap(), "demo (1).bin");

        // Multi-chunk write/read test (> CHUNK_RAW_BYTES)
        let payload: Vec<u8> = (0..(CHUNK_RAW_BYTES * 2 + 123))
            .map(|i| (i % 251) as u8)
            .collect();
        let f = File::create(&p2).unwrap();
        let mut up = ActiveUpload {
            id: 7,
            name: "demo (1).bin".into(),
            path: p2.clone(),
            file: f,
            written: 0,
            expected: payload.len() as u64,
        };
        for c in payload.chunks(CHUNK_RAW_BYTES) {
            let b64 = base64::engine::general_purpose::STANDARD.encode(c);
            up.write_b64(&b64).unwrap();
        }
        let (_, saved_path, written) = up.finish().unwrap();
        assert_eq!(written, payload.len() as u64);
        assert_eq!(fs::read(&saved_path).unwrap(), payload);

        let _ = fs::remove_dir_all(&tmp);
    }
}
