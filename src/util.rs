//! Small helpers: hashing, path validation, text detection.

use anyhow::{Result, bail};
use sha1::Sha1;
use sha2::{Digest, Sha512};
use std::path::{Component, Path, PathBuf};

pub fn sha512_hex(data: &[u8]) -> String {
    hex::encode(Sha512::digest(data))
}

pub fn sha1_hex(data: &[u8]) -> String {
    hex::encode(Sha1::digest(data))
}

/// Normalise a pack-relative path (`\` -> `/`) and reject anything that could
/// escape the server directory (absolute paths, `..`, drive prefixes).
pub fn sanitize_rel_path(raw: &str) -> Result<String> {
    let p = raw.replace('\\', "/");
    let p = p.trim_start_matches("./");
    if p.is_empty() {
        bail!("empty path");
    }
    let path = Path::new(p);
    for comp in path.components() {
        match comp {
            Component::Normal(_) => {}
            _ => bail!("unsafe path in pack: {raw}"),
        }
    }
    if p.contains(':') {
        bail!("unsafe path in pack: {raw}");
    }
    Ok(p.trim_end_matches('/').to_string())
}

/// Join a sanitized relative path onto the server root.
pub fn join(root: &Path, rel: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for part in rel.split('/') {
        out.push(part);
    }
    out
}

/// Heuristic: treat as text if valid UTF-8 without NUL bytes.
pub fn as_text(data: &[u8]) -> Option<&str> {
    if data.contains(&0) {
        return None;
    }
    std::str::from_utf8(data).ok()
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_escapes() {
        assert!(sanitize_rel_path("../x").is_err());
        assert!(sanitize_rel_path("/etc/passwd").is_err());
        assert!(sanitize_rel_path("mods/../../x").is_err());
        assert!(sanitize_rel_path("C:/x").is_err());
        assert_eq!(sanitize_rel_path("mods\\a.jar").unwrap(), "mods/a.jar");
        assert_eq!(
            sanitize_rel_path("./config/a.toml").unwrap(),
            "config/a.toml"
        );
    }
}
