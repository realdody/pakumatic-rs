//! Obtaining the official CurseForge (Flame) core API key.
//!
//! CurseForge does not hand out API keys that may be used to resolve modpack
//! file downloads, but its own desktop app ships one. This is a Rust
//! reimplementation of FjordLauncher's `FetchFlameAPIKey` (GPL-3.0-only;
//! originally PolyMC, © 2022 Lenny McLennington): we range-request the single
//! SquashFS block inside the CurseForge AppImage that holds the key, inflate
//! just that block, and read `cfCoreApiKey` out of it. Only the technique is
//! shared; none of the C++/Qt code is copied.
//!
//! The CurseForge app is a Linux AppImage, i.e. an ELF stub followed by a
//! SquashFS image. With gzip compression each SquashFS data block is an
//! independent zlib stream, so one block can be fetched and inflated on its
//! own without downloading the ~130 MiB app. The block offset/size are found
//! with <https://github.com/unmojang/appimage-token-finder> and are specific
//! to one build of the app, so they go stale when CurseForge ships a new
//! version — hence [`Offsets`] is overridable from the environment and CLI.
//!
//! Terms of use: this pulls a key out of a third party's application. It
//! exists so a server owner can update their *own* CurseForge packs; respect
//! CurseForge's terms and don't redistribute the key.

use crate::net::Fetcher;
use anyhow::{Context, Result, bail};
use flate2::read::ZlibDecoder;
use std::io::Read;

/// Location of the key-bearing zlib block within a specific AppImage build.
#[derive(Debug, Clone)]
pub struct Offsets {
    /// Direct URL to the (unzipped) AppImage.
    pub url: String,
    /// Byte offset of the zlib block inside the AppImage.
    pub block_start: u64,
    /// Compressed size of that block.
    pub block_size: u64,
    /// Uncompressed SquashFS block size (an upper bound used to cap inflation).
    pub out_size: usize,
}

impl Default for Offsets {
    fn default() -> Self {
        // Values for CurseForge-0.198.1-21.AppImage, matching the upstream
        // reimplementation. Override via `with_env` when the app updates.
        Offsets {
            url: "https://curseforge.overwolf.com/electron/linux/CurseForge-0.198.1-21.AppImage"
                .into(),
            block_start: 82_926_761,
            block_size: 84_196,
            out_size: 131_072,
        }
    }
}

impl Offsets {
    /// Apply `PAKUMATIC_FLAME_APPIMAGE_URL`, `PAKUMATIC_FLAME_BLOCK_START`,
    /// `PAKUMATIC_FLAME_BLOCK_SIZE` and `PAKUMATIC_FLAME_OUT_SIZE` if set, so a
    /// stale build can be pointed at a fresh AppImage without recompiling.
    pub fn with_env(mut self) -> Result<Self> {
        if let Ok(u) = std::env::var("PAKUMATIC_FLAME_APPIMAGE_URL") {
            self.url = u;
        }
        parse_env("PAKUMATIC_FLAME_BLOCK_START", &mut self.block_start)?;
        parse_env("PAKUMATIC_FLAME_BLOCK_SIZE", &mut self.block_size)?;
        let mut out = self.out_size as u64;
        parse_env("PAKUMATIC_FLAME_OUT_SIZE", &mut out)?;
        self.out_size = out as usize;
        Ok(self)
    }
}

fn parse_env<T: std::str::FromStr>(name: &str, slot: &mut T) -> Result<()> {
    if let Ok(v) = std::env::var(name) {
        *slot = v
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("{name}: not a valid number ({v:?})"))?;
    }
    Ok(())
}

/// Download the key-bearing block and extract the CurseForge core API key.
pub fn fetch(f: &dyn Fetcher, off: &Offsets) -> Result<String> {
    // The upstream `Range` header is `bytes=START-(START+SIZE)`, an inclusive
    // range of SIZE+1 bytes; mirror that exactly.
    let end = off.block_start + off.block_size;
    let block = f
        .get_range(&off.url, off.block_start, end)
        .context("fetching the CurseForge app block (the offsets may be stale)")?;
    let inflated = inflate_block(&block, off.out_size)?;
    extract_key(&inflated)
}

/// Inflate a single zlib stream, capped at `max` bytes.
///
/// Qt's `qUncompress` prepends a 4-byte big-endian length header before
/// inflating; that header is a Qt convention, not part of the data, so in Rust
/// we inflate the raw zlib stream directly. A SquashFS block decodes to a whole
/// number of bytes, but if the fetched slice is a hair short the decoder hits
/// EOF mid-stream — we accept that as long as we got some output, since the key
/// generally sits well inside the block.
fn inflate_block(data: &[u8], max: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(max.min(1 << 20));
    let mut decoder = ZlibDecoder::new(data).take(max as u64);
    match decoder.read_to_end(&mut out) {
        Ok(_) => {}
        Err(e) if out.is_empty() => {
            return Err(e).context("could not decompress the CurseForge app block");
        }
        Err(_) => { /* truncated tail; keep what inflated */ }
    }
    if out.is_empty() {
        bail!("CurseForge app block decompressed to nothing");
    }
    Ok(out)
}

const PREFIX: &[u8] = b"\"cfCoreApiKey\":\"";

/// Find `"cfCoreApiKey":"<key>"` in an inflated block and return `<key>`.
fn extract_key(block: &[u8]) -> Result<String> {
    let start = find(block, PREFIX)
        .map(|i| i + PREFIX.len())
        .context("'cfCoreApiKey' not found in the CurseForge app block (offsets likely stale)")?;
    let rest = &block[start..];
    let len = rest
        .iter()
        .position(|&b| b == b'"')
        .context("unterminated cfCoreApiKey value in the CurseForge app block")?;
    let key = std::str::from_utf8(&rest[..len]).context("cfCoreApiKey is not valid UTF-8")?;
    if key.is_empty() {
        bail!("cfCoreApiKey was empty");
    }
    Ok(key.to_string())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Where the fetched key is cached: `$PAKUMATIC_FLAME_KEY_FILE`, else
/// `%APPDATA%\pakumatic\flame_api_key` on Windows (whichever shell, so
/// PowerShell and Git Bash agree), else
/// `$XDG_CONFIG_HOME`/`~/.config/pakumatic/flame_api_key`.
pub fn cache_path() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    if let Some(p) = var("PAKUMATIC_FLAME_KEY_FILE") {
        return Some(p.into());
    }
    let base = if cfg!(windows) {
        var("APPDATA").map(PathBuf::from).or_else(|| {
            var("USERPROFILE").map(|h| PathBuf::from(h).join("AppData").join("Roaming"))
        })
    } else {
        None
    };
    let base = base
        .or_else(|| var("XDG_CONFIG_HOME").map(PathBuf::from))
        .or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("pakumatic").join("flame_api_key"))
}

/// The key to use, in priority order: `$PAKUMATIC_FLAME_API_KEY`, then the
/// cache file. `None` means it must still be fetched.
pub fn cached() -> Result<Option<String>> {
    if let Ok(k) = std::env::var("PAKUMATIC_FLAME_API_KEY") {
        let k = k.trim().to_string();
        if !k.is_empty() {
            return Ok(Some(k));
        }
    }
    let Some(path) = cache_path() else {
        return Ok(None);
    };
    match std::fs::read_to_string(&path) {
        Ok(s) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
        _ => Ok(None),
    }
}

/// Persist a fetched key, returning where it was written.
pub fn store(key: &str) -> Result<std::path::PathBuf> {
    let path = cache_path().context(
        "no APPDATA/HOME/XDG_CONFIG_HOME to cache the key in; set PAKUMATIC_FLAME_KEY_FILE",
    )?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, key).with_context(|| format!("writing {}", path.display()))?;
    // The key is a secret; keep it readable only by the owner where possible.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    fn zlib(data: &[u8]) -> Vec<u8> {
        let mut e = ZlibEncoder::new(Vec::new(), Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn extracts_key_from_inflated_json() {
        let block = br#"...{"something":1,"cfCoreApiKey":"$2a$10$abcDEF.key_value","next":2}..."#;
        assert_eq!(extract_key(block).unwrap(), "$2a$10$abcDEF.key_value");
    }

    #[test]
    fn errors_without_the_key() {
        assert!(extract_key(b"no key here").is_err());
        assert!(extract_key(br#"{"cfCoreApiKey":"unterminated"#.as_slice()).is_err());
        assert!(extract_key(br#"{"cfCoreApiKey":""}"#).is_err());
    }

    #[test]
    fn inflate_then_extract_roundtrip() {
        let payload = br#"junk...{"cfCoreApiKey":"KEY-12345"} more junk"#;
        let compressed = zlib(payload);
        let inflated = inflate_block(&compressed, 131_072).unwrap();
        assert_eq!(extract_key(&inflated).unwrap(), "KEY-12345");
    }

    #[test]
    fn end_to_end_against_a_fake_appimage() {
        use crate::net::Fetcher;
        use std::sync::Mutex;

        // A pretend AppImage: random head, the key block, random tail.
        let key_json = br#"xx{"cfCoreApiKey":"deadbeefKEY"}xx"#;
        let block = zlib(key_json);
        let mut image = vec![0u8; 500];
        let start = image.len() as u64;
        image.extend_from_slice(&block);
        image.extend_from_slice(&[9u8; 300]);

        struct FakeAppImage {
            image: Vec<u8>,
            last_range: Mutex<Option<(u64, u64)>>,
        }
        impl Fetcher for FakeAppImage {
            fn get(&self, _: &str) -> Result<Vec<u8>> {
                unreachable!()
            }
            fn post_json(&self, _: &str, _: &serde_json::Value) -> Result<serde_json::Value> {
                unreachable!()
            }
            fn get_range(&self, _: &str, s: u64, e: u64) -> Result<Vec<u8>> {
                *self.last_range.lock().unwrap() = Some((s, e));
                Ok(self.image[s as usize..=(e as usize).min(self.image.len() - 1)].to_vec())
            }
        }

        let fake = FakeAppImage {
            image,
            last_range: Mutex::new(None),
        };
        let off = Offsets {
            url: "https://example/app.AppImage".into(),
            block_start: start,
            block_size: block.len() as u64 - 1,
            out_size: 131_072,
        };
        assert_eq!(fetch(&fake, &off).unwrap(), "deadbeefKEY");
        // The inclusive end mirrors upstream: start + size.
        assert_eq!(
            *fake.last_range.lock().unwrap(),
            Some((start, start + block.len() as u64 - 1))
        );
    }
}
