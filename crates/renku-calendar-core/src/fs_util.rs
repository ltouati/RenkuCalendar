// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Hardened filesystem utilities: kernel-level `O_NOFOLLOW | O_NONBLOCK` bounded reads,
//! atomic `0o600`/`0o700` writes with FD-level permissions, collision-free hash IDs,
//! and control/BiDi text sanitization.

use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

#[cfg(unix)]
const O_NOFOLLOW_NONBLOCK: i32 = libc::O_NOFOLLOW | libc::O_NONBLOCK;

/// Rejects symlinks, `..` traversal, and creates private `0o700` directories.
pub fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if dir.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("refusing parent traversal in {}", dir.display()));
    }
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing symlink directory {}", dir.display()));
        }
        if !meta.is_dir() {
            return Err(format!("{} is not a directory", dir.display()));
        }
    } else {
        fs::create_dir_all(dir)
            .map_err(|e| format!("failed to create directory {}: {e}", dir.display()))?;
    }
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("failed hardening permissions on {}: {e}", dir.display()))?;
    Ok(())
}

/// Checks that a path is a regular non-symlink file.
pub fn is_regular_file_nofollow(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

/// Validates an absolute CLI path has no `..` traversal components.
pub fn validate_abs_path(raw: &str, flag_name: &str) -> Result<PathBuf, String> {
    let p = PathBuf::from(raw);
    if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!(
            "{flag_name} must be an absolute path without '..'"
        ));
    }
    Ok(p)
}

/// Reads a regular non-symlink file up to `max_bytes` using `O_NOFOLLOW | O_NONBLOCK`
/// and verifying the opened file descriptor is a regular file (eliminating FIFO & TOCTOU races).
pub fn read_regular_bytes_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("refusing symlink {}", path.display()));
    }
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(O_NOFOLLOW_NONBLOCK);
    let mut f = opts
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let fd_meta = f
        .metadata()
        .map_err(|e| format!("cannot fstat {}: {e}", path.display()))?;
    if !fd_meta.is_file() {
        return Err(format!("opened fd is not a regular file: {}", path.display()));
    }
    let mut buf = Vec::new();
    let cap = (max_bytes as u64).saturating_add(1);
    std::io::Read::by_ref(&mut f)
        .take(cap)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "file {} exceeds maximum size ({max_bytes} bytes)",
            path.display()
        ));
    }
    Ok(buf)
}

/// Reads UTF-8 text from a regular non-symlink file up to `max_bytes`.
pub fn read_regular_text_bounded(path: &Path, max_bytes: usize) -> Result<String, String> {
    let bytes = read_regular_bytes_bounded(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|e| format!("invalid UTF-8 in {}: {e}", path.display()))
}

/// Atomically writes `data` to `path` via a unique sibling `.tmp` file (`O_CREAT|O_EXCL|O_NOFOLLOW`,
/// FD-level `mode` permissions) followed by `sync_all` and `rename`.
///
/// Set `create_private_parents = true` only for private app directories (never for shared
/// directories like `/tmp` or user Desktop folders).
pub fn atomic_write_file(
    path: &Path,
    data: &[u8],
    mode: u32,
    create_private_parents: bool,
) -> Result<(), String> {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("refusing parent traversal in {}", path.display()));
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(format!("refusing to overwrite symlink {}", path.display()));
    }
    let parent = path
        .parent()
        .ok_or_else(|| format!("missing parent directory for {}", path.display()))?;
    if create_private_parents {
        ensure_private_dir(parent)?;
    } else if !parent.is_dir() {
        return Err(format!(
            "parent directory does not exist: {}",
            parent.display()
        ));
    }

    let mut rand_bytes = [0u8; 8];
    getrandom::fill(&mut rand_bytes).map_err(|e| format!("CSPRNG failed: {e}"))?;
    let mut hex = String::with_capacity(16);
    for b in rand_bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("data");
    let tmp_path = parent.join(format!(".{file_name}.{hex}.tmp"));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(mode);
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut f: File = opts
        .open(&tmp_path)
        .map_err(|e| format!("failed creating temp file {}: {e}", tmp_path.display()))?;
    #[cfg(unix)]
    if let Err(e) = f.set_permissions(fs::Permissions::from_mode(mode)) {
        drop(f);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed setting permissions on {}: {e}", tmp_path.display()));
    }
    if let Err(e) = f.write_all(data).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed writing {}: {e}", tmp_path.display()));
    }
    drop(f);
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed renaming {} -> {}: {e}",
            tmp_path.display(),
            path.display()
        ));
    }
    Ok(())
}

/// Strips ASCII control chars (except `\n` when `allow_newlines`) and Unicode BiDi /
/// line-separator spoofing characters (`U+061C`, `U+200E..=200F`, `U+2028..=202E`, `U+2066..=2069`).
pub fn sanitize_display_text(input: &str, allow_newlines: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        let is_spoof = matches!(
            ch,
            '\u{061C}'
                | '\u{200E}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
        );
        if is_spoof {
            continue;
        }
        if ch.is_control() {
            if allow_newlines && ch == '\n' {
                out.push('\n');
            } else if ch == '\t' {
                out.push(' ');
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// Deterministic 16-hex-char SHA-256 prefix for collision-resistant IDs and filenames.
pub fn stable_hash_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Collision-resistant sanitized filename stem (`<prefix>-<16hex>`).
pub fn sanitize_id_filename(raw: &str) -> String {
    let mut prefix: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect();
    if prefix.is_empty() {
        prefix.push_str("item");
    }
    format!("{prefix}-{}", stable_hash_hex(raw))
}

/// Acquires a per-data-dir private advisory lockfile (`.renku-calendar.lock`, `0o600`,
/// `O_CREAT|O_EXCL|O_NOFOLLOW`) with stale-lock recovery (45s) to serialize multi-process
/// read-modify-write operations between `Calendar`, `Tasks`, and `renku-remindersd`.
pub struct DataDirLock {
    path: PathBuf,
}

impl Drop for DataDirLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub fn acquire_data_dir_lock(data_dir: &Path) -> Result<DataDirLock, String> {
    ensure_private_dir(data_dir)?;
    let lock_path = data_dir.join(".renku-calendar.lock");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            opts.mode(0o600);
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        match opts.open(&lock_path) {
            Ok(mut f) => {
                let _ = write!(f, "{}", std::process::id());
                return Ok(DataDirLock { path: lock_path });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Recover stale lockfiles left by crashed processes (>45s old)
                if let Ok(meta) = fs::symlink_metadata(&lock_path)
                    && !meta.file_type().is_symlink()
                    && let Ok(modified) = meta.modified()
                    && modified
                        .elapsed()
                        .is_ok_and(|age| age > std::time::Duration::from_secs(45))
                {
                    let _ = fs::remove_file(&lock_path);
                    continue;
                }
                if std::time::Instant::now() >= deadline {
                    return Err(format!("timed out waiting for lock {}", lock_path.display()));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => {
                return Err(format!(
                    "failed acquiring lock {}: {e}",
                    lock_path.display()
                ));
            }
        }
    }
}

/// Reads an HTTP response body from `reqwest::Response` enforcing a strict upper bound
/// (`max_bytes`) on both declared `Content-Length` and streamed chunks to prevent OOM DoS.
pub async fn read_reqwest_bytes_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(format!(
            "HTTP response exceeds maximum allowed size ({max_bytes} bytes)"
        ));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("failed reading HTTP response body: {}", e.without_url()))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!(
                "HTTP response exceeds maximum allowed size ({max_bytes} bytes)"
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_and_bounded_read_reject_symlinks_and_oversize() {
        let dir = std::env::temp_dir().join("renku_cal_fs_util_test");
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("sample.txt");

        atomic_write_file(&file, b"hello calendar", 0o600, true).unwrap();
        assert_eq!(read_regular_text_bounded(&file, 64).unwrap(), "hello calendar");
        assert!(read_regular_text_bounded(&file, 4).is_err());

        #[cfg(unix)]
        {
            let link = dir.join("link.txt");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(read_regular_text_bounded(&link, 64).is_err());
            assert!(atomic_write_file(&link, b"nope", 0o600, false).is_err());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_display_text_strips_bidi_alm_lrm_and_controls() {
        let evil = "Meet\u{202E}\u{061C}\u{200E}\u{2028}ing\x07\x1b[31m\nNotes";
        assert_eq!(sanitize_display_text(evil, false), "Meeting[31mNotes");
        assert_eq!(sanitize_display_text(evil, true), "Meeting[31m\nNotes");
    }

    #[test]
    fn sanitize_id_filename_disambiguates_long_common_prefixes() {
        let a = sanitize_id_filename("/remote.php/dav/calendars/alex@renkuos.org/personal/");
        let b = sanitize_id_filename("/remote.php/dav/calendars/alex@renkuos.org/work/");
        assert_ne!(a, b);
    }
}
