//! Server packs: plain zips of a ready-to-run server directory (mods,
//! configs, start scripts, loader installer). CurseForge modpacks attach one
//! to each version (`serverPackFileId`), and it's what a server should be
//! updated from: the client pack also contains client-only mods, shaders
//! and assets that a server doesn't have.
//!
//! The zip can be hundreds of MB, so it stays on disk. Small text files
//! become overrides (kept in memory, three-way merged); everything else
//! becomes an index file whose "download URL" is a `zip:` reference to the
//! entry, read at apply time by [`read_zip_url`].

use crate::mrpack::{Pack, PackFile, is_mergeable, is_reserved};
use crate::net::Fetcher;
use crate::util::{Hashes, curseforge_fingerprint, sanitize_rel_path};
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

/// Name/version/Minecraft version for a server pack; the zip itself
/// doesn't say.
#[derive(Debug, Clone, Default)]
pub struct Meta {
    pub name: String,
    pub version: String,
    pub minecraft: Option<String>,
}

impl Meta {
    /// From a file name like `ServerFiles-0.15.0-beta.zip`.
    pub fn from_file_name(path: &Path) -> Meta {
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        Meta {
            name: stem.clone(),
            version: version_from_name(&stem),
            minecraft: None,
        }
    }
}

/// `All the Mods 11-0.15.0-beta` -> `0.15.0-beta`: everything from the first
/// `-`-separated part that starts with a digit. The whole name otherwise.
pub fn version_from_name(name: &str) -> String {
    let name = name.strip_suffix(".zip").unwrap_or(name);
    let parts: Vec<&str> = name.split('-').collect();
    match parts.iter().skip(1).position(|p| {
        p.trim_start_matches(['v', 'V'])
            .starts_with(|c: char| c.is_ascii_digit())
    }) {
        Some(i) => parts[i + 1..].join("-"),
        None => name.to_string(),
    }
}

/// `zip:<entry index>:<zip path>`
fn zip_url(index: usize, zip: &Path) -> String {
    format!("zip:{index}:{}", zip.display())
}

/// Read a `zip:` URL produced by this module. `None` for other URLs.
pub fn read_zip_url(url: &str) -> Option<Result<Vec<u8>>> {
    let rest = url.strip_prefix("zip:")?;
    Some((|| {
        let (index, path) = rest.split_once(':').context("malformed zip: URL")?;
        let index: usize = index.parse().context("malformed zip: URL")?;
        let file = File::open(path).with_context(|| format!("opening {path}"))?;
        let mut zip = zip::ZipArchive::new(BufReader::new(file))?;
        let mut entry = zip.by_index(index)?;
        let mut buf = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut buf)?;
        Ok(buf)
    })())
}

/// The prefix to strip when everything sits in one top-level folder
/// (`ServerFiles-0.15.0-beta/mods/...`).
fn common_root(names: &[String]) -> Option<String> {
    let first = names.first()?.split('/').next()?.to_string();
    let all_nested = names.iter().all(|n| n.starts_with(&format!("{first}/")));
    let known = [
        "mods",
        "config",
        "kubejs",
        "defaultconfigs",
        "world",
        "libraries",
    ];
    (all_nested && !known.contains(&first.as_str())).then(|| format!("{first}/"))
}

/// Loader versions from the installer jar name and start-script variables.
fn detect_loader(root_files: &[(String, Option<String>)], deps: &mut BTreeMap<String, String>) {
    for (name, text) in root_files {
        let lower = name.to_ascii_lowercase();
        if let Some(v) = lower
            .strip_prefix("neoforge-")
            .and_then(|r| r.strip_suffix("-installer.jar"))
        {
            deps.insert("neoforge".into(), v.into());
        } else if let Some(v) = lower
            .strip_prefix("forge-")
            .and_then(|r| r.strip_suffix("-installer.jar"))
        {
            // forge-<mc>-<version>-installer.jar
            let v = v.split_once('-').map(|(_, v)| v).unwrap_or(v);
            deps.insert("forge".into(), v.into());
        }
        let Some(text) = text else { continue };
        for line in text.lines() {
            let line = line
                .trim()
                .trim_start_matches("set ")
                .trim_start_matches("export ");
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim().trim_matches(['"', '\'']);
            if v.is_empty() || v.contains(['$', '%']) {
                continue;
            }
            let key = match k.trim().to_ascii_uppercase().as_str() {
                "NEOFORGE_VERSION" => "neoforge",
                "FORGE_VERSION" => "forge",
                "FABRIC_LOADER_VERSION" | "FABRIC_VERSION" => "fabric-loader",
                "QUILT_LOADER_VERSION" | "QUILT_VERSION" => "quilt-loader",
                "MINECRAFT_VERSION" | "MC_VERSION" => "minecraft",
                _ => continue,
            };
            deps.entry(key.into()).or_insert_with(|| v.to_string());
        }
    }
}

/// Read a server pack zip. Mods get `curseforge:<id>` identities when the
/// CurseForge fingerprint lookup works (best effort), else name-based ones.
pub fn read(f: &dyn Fetcher, zip_path: &Path, meta: Meta) -> Result<Pack> {
    let zip_path = std::path::absolute(zip_path)?;
    let file = File::open(&zip_path).with_context(|| format!("opening {}", zip_path.display()))?;
    let mut zip = zip::ZipArchive::new(BufReader::new(file)).context("not a zip archive")?;
    let names: Vec<String> = (0..zip.len())
        .filter_map(|i| {
            let e = zip.by_index(i).ok()?;
            (!e.is_dir()).then(|| e.name().replace('\\', "/"))
        })
        .collect();
    if names.is_empty() {
        bail!("{} is empty", zip_path.display());
    }
    let strip = common_root(&names).unwrap_or_default();

    let mut files = Vec::new();
    let mut overrides = BTreeMap::new();
    let mut root_files = Vec::new();
    let mut fingerprints: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().replace('\\', "/");
        let Some(rel) = name.strip_prefix(&strip) else {
            continue;
        };
        let rel = sanitize_rel_path(rel)?;
        if is_reserved(&rel) {
            continue;
        }
        let mut data = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut data)?;
        if !rel.contains('/') {
            let text = (data.len() < 64 * 1024)
                .then(|| crate::util::as_text(&data).map(str::to_string))
                .flatten();
            root_files.push((rel.clone(), text));
        }
        if is_mergeable(&data) && !rel.ends_with(".jar") {
            overrides.insert(rel, data);
            continue;
        }
        if rel.starts_with("mods/") && rel.ends_with(".jar") {
            fingerprints
                .entry(curseforge_fingerprint(&data))
                .or_default()
                .push(files.len());
        }
        files.push(PackFile {
            path: rel,
            hashes: Hashes::of(&data),
            urls: vec![zip_url(i, &zip_path)],
            size: data.len() as u64,
            optional: false,
            id: None,
            page: None,
        });
    }

    if f.has_cf_key() && !fingerprints.is_empty() {
        let fps: Vec<u32> = fingerprints.keys().copied().collect();
        if let Ok(found) = crate::curseforge::projects_by_fingerprint(f, &fps) {
            for (fp, id) in found {
                for &i in fingerprints.get(&fp).into_iter().flatten() {
                    files[i].id = Some(format!("curseforge:{id}"));
                }
            }
        }
    }

    let mut dependencies = BTreeMap::new();
    if let Some(mc) = meta.minecraft {
        dependencies.insert("minecraft".to_string(), mc);
    }
    detect_loader(&root_files, &mut dependencies);

    Ok(Pack {
        name: meta.name,
        version_id: meta.version,
        dependencies,
        files,
        overrides,
    })
}

/// Where downloaded server packs are kept between runs (so a `--dry-run`
/// followed by the real update downloads once).
pub fn cache_dir() -> PathBuf {
    std::env::var_os("PAKUMATIC_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("pakumatic-cache"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_names() {
        assert_eq!(
            version_from_name("All the Mods 11-0.15.0-beta"),
            "0.15.0-beta"
        );
        assert_eq!(
            version_from_name("ServerFiles-0.15.0-beta.zip"),
            "0.15.0-beta"
        );
        assert_eq!(version_from_name("MyPack-v2.1"), "v2.1");
        assert_eq!(version_from_name("server"), "server");
    }

    #[test]
    fn loader_detection() {
        let mut d = BTreeMap::new();
        detect_loader(
            &[
                ("neoforge-26.1.2.106-installer.jar".into(), None),
                (
                    "startserver.sh".into(),
                    Some("#!/bin/sh\nMINECRAFT_VERSION=26.1.2\nNEOFORGE_VERSION=$1\n".into()),
                ),
            ],
            &mut d,
        );
        assert_eq!(d["neoforge"], "26.1.2.106");
        assert_eq!(d["minecraft"], "26.1.2");
        let mut d = BTreeMap::new();
        detect_loader(
            &[("forge-1.20.1-47.2.0-installer.jar".into(), None)],
            &mut d,
        );
        assert_eq!(d["forge"], "47.2.0");
    }

    #[test]
    fn strips_single_top_level_folder() {
        let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            common_root(&n(&["Server-1/mods/a.jar", "Server-1/config/b.toml"])).as_deref(),
            Some("Server-1/")
        );
        assert_eq!(common_root(&n(&["mods/a.jar", "mods/b.jar"])), None);
        assert_eq!(common_root(&n(&["a/x", "b/y"])), None);
    }
}
