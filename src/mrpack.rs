//! Parsing of Modrinth modpacks (`.mrpack`).
//!
//! Format: <https://support.modrinth.com/en/articles/8802351-modrinth-modpack-format-mrpack>
//! A zip with `modrinth.index.json`, plus `overrides/`, `server-overrides/`
//! and `client-overrides/` folders. Since pakumatic targets *servers*, files
//! with `env.server == "unsupported"` are skipped and `server-overrides/` is
//! layered on top of `overrides/` (client-overrides are ignored).

use crate::util::{Hashes, as_text, sanitize_rel_path};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{Read, Seek};

#[derive(Debug, Clone)]
pub struct Pack {
    pub name: String,
    pub version_id: String,
    /// `minecraft`, `fabric-loader`, `forge`, `neoforge`, `quilt-loader`
    pub dependencies: BTreeMap<String, String>,
    pub files: Vec<PackFile>,
    /// Final override layer for a server: relative path -> content.
    pub overrides: BTreeMap<String, Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackFile {
    pub path: String,
    /// sha512 may be empty (CurseForge only gives sha1).
    pub hashes: Hashes,
    /// Empty when the file can't be downloaded automatically (a CurseForge
    /// mod whose author disabled third-party distribution); see `page`.
    pub urls: Vec<String>,
    pub size: u64,
    /// Modrinth `env.server == "optional"`, CurseForge `required: false`.
    pub optional: bool,
    /// Explicit identity (e.g. `curseforge:<projectID>`); otherwise derived
    /// from the URLs / file name.
    pub id: Option<String>,
    /// Web page where the user can download the file by hand.
    pub page: Option<String>,
}

impl PackFile {
    /// Stable identity of the *thing* this file is, independent of version, so
    /// that `sodium-0.5.jar` -> `sodium-0.6.jar` is seen as an update of the
    /// same mod (and a user's decision to remove/disable it can carry over).
    pub fn identity(&self) -> String {
        match &self.id {
            Some(id) => id.clone(),
            None => identity_for(&self.path, &self.urls),
        }
    }

    /// Needs to be downloaded by hand (no download URL).
    pub fn is_blocked(&self) -> bool {
        self.urls.is_empty()
    }
}

/// Identities that name a project on a mod platform (as opposed to ones
/// guessed from the file name), and can be matched against API lookups.
pub fn is_project_identity(id: &str) -> bool {
    id.starts_with("modrinth:") || id.starts_with("curseforge:")
}

pub fn identity_for(path: &str, urls: &[String]) -> String {
    if let Some(p) = urls.iter().find_map(|u| modrinth_project_from_url(u)) {
        return format!("modrinth:{p}");
    }
    match name_stem(path) {
        Some(stem) => format!("name:{stem}"),
        None => format!("path:{path}"),
    }
}

/// Version-independent name of a jar for downloads that carry no project id
/// (GitHub, CurseForge CDN, ...): `mods/jei-1.20.1-fabric-15.2.0.jar` ->
/// `mods/jei-fabric`. Tokens that look like versions are dropped. Ambiguous
/// stems are resolved by the planner falling back to the plain path.
pub fn name_stem(path: &str) -> Option<String> {
    let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
    let base = file
        .strip_suffix(".jar")
        .or_else(|| file.strip_suffix(".zip"))?;
    let is_version = |t: &str| {
        let t = t.to_ascii_lowercase();
        let t = t
            .strip_prefix("mc")
            .or_else(|| t.strip_prefix('v'))
            .unwrap_or(&t);
        t.chars().next().is_some_and(|c| c.is_ascii_digit())
    };
    let tokens: Vec<String> = base
        .split(['-', '_', '+', ' '])
        .filter(|t| !t.is_empty() && !is_version(t))
        .map(str::to_ascii_lowercase)
        .collect();
    if tokens.is_empty() {
        return None;
    }
    Some(format!("{dir}/{}", tokens.join("-")))
}

/// `https://cdn.modrinth.com/data/<project>/versions/<version>/<file>`
pub fn modrinth_project_from_url(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://cdn.modrinth.com/data/")
        .or_else(|| url.strip_prefix("http://cdn.modrinth.com/data/"))?;
    let mut parts = rest.split('/');
    let project = parts.next()?;
    (parts.next()? == "versions" && !project.is_empty()).then(|| project.to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawIndex {
    format_version: u32,
    game: String,
    version_id: String,
    name: String,
    files: Vec<RawFile>,
    dependencies: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFile {
    path: String,
    hashes: BTreeMap<String, String>,
    env: Option<RawEnv>,
    downloads: Vec<String>,
    file_size: Option<u64>,
}

#[derive(Deserialize)]
struct RawEnv {
    server: Option<String>,
}

pub fn parse_index(json: &[u8]) -> Result<(RawMeta, Vec<PackFile>)> {
    let idx: RawIndex = serde_json::from_slice(json).context("invalid modrinth.index.json")?;
    if idx.format_version != 1 {
        bail!("unsupported mrpack formatVersion {}", idx.format_version);
    }
    if idx.game != "minecraft" {
        bail!("unsupported game {}", idx.game);
    }
    let mut files = Vec::new();
    for f in idx.files {
        let support = f
            .env
            .and_then(|e| e.server)
            .unwrap_or_else(|| "required".into());
        if support == "unsupported" {
            continue;
        }
        let path = sanitize_rel_path(&f.path)?;
        if is_reserved(&path) {
            continue;
        }
        let sha512 = f
            .hashes
            .get("sha512")
            .with_context(|| format!("{path}: missing sha512"))?
            .to_lowercase();
        let sha1 = f
            .hashes
            .get("sha1")
            .cloned()
            .unwrap_or_default()
            .to_lowercase();
        if f.downloads.is_empty() {
            bail!("{path}: no download URLs");
        }
        files.push(PackFile {
            path,
            hashes: Hashes { sha512, sha1 },
            urls: f.downloads,
            size: f.file_size.unwrap_or(0),
            optional: support == "optional",
            id: None,
            page: None,
        });
    }
    Ok((
        RawMeta {
            name: idx.name,
            version_id: idx.version_id,
            dependencies: idx.dependencies,
        },
        files,
    ))
}

pub struct RawMeta {
    pub name: String,
    pub version_id: String,
    pub dependencies: BTreeMap<String, String>,
}

pub fn read_pack<R: Read + Seek>(reader: R) -> Result<Pack> {
    let mut zip = zip::ZipArchive::new(reader).context("not a zip archive")?;
    let mut index = Vec::new();
    zip.by_name("modrinth.index.json")
        .context("modrinth.index.json not found - is this an .mrpack?")?
        .read_to_end(&mut index)?;
    let (meta, files) = parse_index(&index)?;

    let mut base = BTreeMap::new();
    let mut server = BTreeMap::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().replace('\\', "/");
        let (target, rel) = if let Some(r) = name.strip_prefix("overrides/") {
            (&mut base, r.to_string())
        } else if let Some(r) = name.strip_prefix("server-overrides/") {
            (&mut server, r.to_string())
        } else {
            continue;
        };
        let rel = sanitize_rel_path(&rel)?;
        if is_reserved(&rel) {
            continue;
        }
        let mut buf = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut buf)?;
        target.insert(rel, buf);
    }
    base.extend(server);

    Ok(Pack {
        name: meta.name,
        version_id: meta.version_id,
        dependencies: meta.dependencies,
        files,
        overrides: base,
    })
}

pub fn read_pack_bytes(bytes: &[u8]) -> Result<Pack> {
    read_pack(std::io::Cursor::new(bytes))
}

/// Paths a pack must never write to (our own bookkeeping directory).
pub fn is_reserved(path: &str) -> bool {
    path == crate::state::DIR || path.starts_with(&format!("{}/", crate::state::DIR))
}

/// Overrides that are worth keeping a pristine copy of for 3-way merging.
pub fn is_mergeable(data: &[u8]) -> bool {
    data.len() <= 1024 * 1024 && as_text(data).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modrinth_identity() {
        let u = "https://cdn.modrinth.com/data/AANobbMI/versions/abc/sodium.jar".to_string();
        assert_eq!(modrinth_project_from_url(&u).as_deref(), Some("AANobbMI"));
        assert_eq!(identity_for("mods/x.jar", &[u]), "modrinth:AANobbMI");
        assert_eq!(
            identity_for("mods/x-1.0.jar", &["https://example.com/x.jar".into()]),
            "name:mods/x"
        );
        assert_eq!(
            identity_for("config/a.txt", &["https://example.com/a".into()]),
            "path:config/a.txt"
        );
        assert_eq!(
            name_stem("mods/jei-1.20.1-fabric-15.2.0.27.jar").as_deref(),
            Some("mods/jei-fabric")
        );
        assert_eq!(
            name_stem("mods/sodium-fabric-0.5.13+mc1.20.1.jar").as_deref(),
            Some("mods/sodium-fabric")
        );
        assert_eq!(
            name_stem("mods/Xaeros_Minimap_24.0_Fabric_1.20.jar").as_deref(),
            Some("mods/xaeros-minimap-fabric")
        );
        assert_eq!(name_stem("mods/1.2.3.jar"), None);
    }
}
