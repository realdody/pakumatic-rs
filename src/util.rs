//! Small helpers: hashing, path validation, text detection.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha512};
use std::path::{Component, Path, PathBuf};

pub fn sha512_hex(data: &[u8]) -> String {
    hex::encode(Sha512::digest(data))
}

pub fn sha1_hex(data: &[u8]) -> String {
    hex::encode(Sha1::digest(data))
}

/// Content hashes of a file. Modrinth gives sha512 (+ sha1); CurseForge gives
/// only sha1, so `sha512` may be empty. Files on disk always have both.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hashes {
    #[serde(default)]
    pub sha512: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha1: String,
}

impl Hashes {
    pub fn of(data: &[u8]) -> Self {
        Hashes {
            sha512: sha512_hex(data),
            sha1: sha1_hex(data),
        }
    }

    /// Same content? Compares sha512 when both sides have it, else sha1.
    pub fn same(&self, other: &Hashes) -> bool {
        if !self.sha512.is_empty() && !other.sha512.is_empty() {
            return self.sha512 == other.sha512;
        }
        !self.sha1.is_empty() && self.sha1 == other.sha1
    }

    /// The strongest hash available, for use as a cache key.
    pub fn key(&self) -> &str {
        if self.sha512.is_empty() {
            &self.sha1
        } else {
            &self.sha512
        }
    }

    /// Check `data` against every hash we have; at least one must be present.
    pub fn verify(&self, data: &[u8]) -> Result<()> {
        if self.sha512.is_empty() && self.sha1.is_empty() {
            bail!("no hash to verify against");
        }
        if !self.sha512.is_empty() && sha512_hex(data) != self.sha512 {
            bail!("sha512 mismatch");
        }
        if !self.sha1.is_empty() && sha1_hex(data) != self.sha1 {
            bail!("sha1 mismatch");
        }
        Ok(())
    }

    /// Short label for display, e.g. `sha512 0123abcd…`.
    pub fn short(&self) -> String {
        let (name, h) = if self.sha512.is_empty() {
            ("sha1", &self.sha1)
        } else {
            ("sha512", &self.sha512)
        };
        format!("{name} {}…", h.get(..16).unwrap_or(h))
    }
}

/// CurseForge file fingerprint: 32-bit MurmurHash2 (seed 1) of the file with
/// the whitespace bytes 9, 10, 13 and 32 removed. Same as Prism's
/// `HashUtils.cpp`.
pub fn curseforge_fingerprint(data: &[u8]) -> u32 {
    let bytes: Vec<u8> = data
        .iter()
        .copied()
        .filter(|b| !matches!(b, 9 | 10 | 13 | 32))
        .collect();
    murmur2(&bytes, 1)
}

fn murmur2(data: &[u8], seed: u32) -> u32 {
    const M: u32 = 0x5bd1_e995;
    const R: u32 = 24;
    let mut h = seed ^ data.len() as u32;
    let (chunks, tail) = data.as_chunks::<4>();
    for c in chunks {
        let mut k = u32::from_le_bytes(*c);
        k = k.wrapping_mul(M);
        k ^= k >> R;
        k = k.wrapping_mul(M);
        h = h.wrapping_mul(M);
        h ^= k;
    }
    if tail.len() >= 3 {
        h ^= (tail[2] as u32) << 16;
    }
    if tail.len() >= 2 {
        h ^= (tail[1] as u32) << 8;
    }
    if !tail.is_empty() {
        h ^= tail[0] as u32;
        h = h.wrapping_mul(M);
    }
    h ^= h >> 13;
    h = h.wrapping_mul(M);
    h ^= h >> 15;
    h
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
    fn murmur2_reference_values() {
        // Reference MurmurHash2 (Austin Appleby), 32-bit.
        assert_eq!(murmur2(b"", 0), 0);
        assert_eq!(murmur2(b"", 1), 0x5bd1_5e36);
        // Whitespace is ignored by the fingerprint.
        assert_eq!(
            curseforge_fingerprint(b"a b\r\nc\td"),
            curseforge_fingerprint(b"abcd")
        );
        assert_ne!(
            curseforge_fingerprint(b"abcd"),
            curseforge_fingerprint(b"abce")
        );
    }

    #[test]
    fn hashes_compare_by_best_common_algorithm() {
        let full = Hashes::of(b"x");
        let sha1_only = Hashes {
            sha512: String::new(),
            sha1: full.sha1.clone(),
        };
        assert!(full.same(&sha1_only) && sha1_only.same(&full));
        assert!(!full.same(&Hashes::of(b"y")));
        assert!(!Hashes::default().same(&Hashes::default()));
        assert!(sha1_only.verify(b"x").is_ok() && sha1_only.verify(b"y").is_err());
        assert!(Hashes::default().verify(b"x").is_err());
    }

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
