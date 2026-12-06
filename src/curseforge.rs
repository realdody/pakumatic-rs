//! CurseForge modpacks.
//!
//! A CurseForge pack is a zip with `manifest.json` (Minecraft + loader
//! versions and a list of `projectID`/`fileID` pairs) and an overrides folder
//! (named by the manifest, usually `overrides/`). The manifest carries no
//! file names, hashes or URLs, so every file is resolved through the
//! CurseForge API (<https://docs.curseforge.com/rest-api/>), which needs the
//! key from `pakumatic flame-key`.
//!
//! Differences from Modrinth that the rest of pakumatic has to cope with:
//! * hashes are sha1 only (no sha512), see [`crate::util::Hashes`];
//! * the target folder comes from the *project's* class (mod, resource pack,
//!   shader pack), not from the file;
//! * authors can disable third-party downloads, in which case `downloadUrl`
//!   is null and the user has to fetch the file in a browser ("blocked"
//!   files, handled by `apply::download_all` and the TUI).

use crate::mrpack::{Pack, PackFile, is_reserved};
use crate::net::{Fetcher, NO_CF_KEY};
use crate::util::{Hashes, sanitize_rel_path};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::PathBuf;

pub const GAME_MINECRAFT: u64 = 432;
pub const CLASS_MODPACK: u64 = 4471;

pub fn api_base() -> String {
    std::env::var("PAKUMATIC_CURSEFORGE_API")
        .unwrap_or_else(|_| "https://api.curseforge.com".into())
}

// ------------------------------------------------------------------ manifest

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub minecraft: Minecraft,
    pub manifest_type: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub files: Vec<ManifestFile>,
    #[serde(default)]
    pub overrides: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Minecraft {
    pub version: String,
    #[serde(default)]
    pub mod_loaders: Vec<ModLoader>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModLoader {
    pub id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestFile {
    #[serde(rename = "projectID")]
    pub project_id: u64,
    #[serde(rename = "fileID")]
    pub file_id: u64,
    #[serde(default = "yes")]
    pub required: bool,
}

fn yes() -> bool {
    true
}

/// A CurseForge pack as read from its zip, before API resolution.
#[derive(Debug, Clone)]
pub struct RawPack {
    pub manifest: Manifest,
    pub overrides: BTreeMap<String, Vec<u8>>,
}

pub fn parse_manifest(json: &[u8]) -> Result<Manifest> {
    let m: Manifest = serde_json::from_slice(json).context("invalid CurseForge manifest.json")?;
    if m.manifest_type != "minecraftModpack" {
        bail!("unsupported CurseForge manifestType {:?}", m.manifest_type);
    }
    Ok(m)
}

pub fn read_zip(bytes: &[u8]) -> Result<RawPack> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).context("not a zip archive")?;
    let mut json = Vec::new();
    zip.by_name("manifest.json")
        .context("manifest.json not found - is this a CurseForge pack?")?
        .read_to_end(&mut json)?;
    let manifest = parse_manifest(&json)?;
    let folder = manifest
        .overrides
        .as_deref()
        .unwrap_or("overrides")
        .replace('\\', "/");
    let folder = folder.trim_matches('/');
    let prefix = format!("{folder}/");

    let mut overrides = BTreeMap::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().replace('\\', "/");
        let Some(rel) = name.strip_prefix(&prefix) else {
            continue; // manifest.json, modlist.html, ...
        };
        let rel = sanitize_rel_path(rel)?;
        if is_reserved(&rel) {
            continue;
        }
        let mut buf = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut buf)?;
        overrides.insert(rel, buf);
    }
    Ok(RawPack {
        manifest,
        overrides,
    })
}

/// `minecraft` + loader versions under the keys the mrpack reader uses, so
/// `session::loader_hints` works unchanged. `forge-47.2.0` -> `forge: 47.2.0`.
pub fn dependencies(mc: &Minecraft) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    out.insert("minecraft".to_string(), mc.version.clone());
    for l in &mc.mod_loaders {
        let Some((loader, version)) = l.id.split_once('-') else {
            continue;
        };
        let key = match loader {
            "forge" => "forge",
            "neoforge" => "neoforge",
            "fabric" => "fabric-loader",
            "quilt" => "quilt-loader",
            _ => continue,
        };
        // NeoForge 1.20.1 packs say `neoforge-1.20.1-47.1.x`; keep the version only.
        let version = version
            .strip_prefix(&format!("{}-", mc.version))
            .unwrap_or(version);
        out.insert(key.to_string(), version.to_string());
    }
    out
}

// ------------------------------------------------------------------ API types

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CfFile {
    pub id: u64,
    pub mod_id: u64,
    #[serde(default)]
    pub display_name: String,
    pub file_name: String,
    #[serde(default)]
    pub file_length: u64,
    #[serde(default)]
    pub download_url: Option<String>,
    #[serde(default)]
    pub hashes: Vec<CfHash>,
    #[serde(default)]
    pub file_date: String,
    /// 1 = release, 2 = beta, 3 = alpha
    #[serde(default)]
    pub release_type: u8,
    #[serde(default)]
    pub game_versions: Vec<String>,
    #[serde(default)]
    pub is_server_pack: Option<bool>,
    /// The server pack attached to this (client) pack file, if any.
    #[serde(default)]
    pub server_pack_file_id: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CfHash {
    pub value: String,
    /// 1 = sha1, 2 = md5
    pub algo: u8,
}

impl CfFile {
    pub fn sha1(&self) -> Option<String> {
        self.hashes
            .iter()
            .find(|h| h.algo == 1 && !h.value.is_empty())
            .map(|h| h.value.to_ascii_lowercase())
    }

    pub fn url(&self) -> Option<&str> {
        self.download_url.as_deref().filter(|u| !u.is_empty())
    }

    /// The Minecraft version among `gameVersions` (which also lists loaders).
    pub fn minecraft_version(&self) -> Option<String> {
        self.game_versions
            .iter()
            .find(|v| v.starts_with(|c: char| c.is_ascii_digit()))
            .cloned()
    }

    pub fn release_label(&self) -> &'static str {
        match self.release_type {
            1 => "release",
            2 => "beta",
            3 => "alpha",
            _ => "",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CfMod {
    pub id: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub download_count: f64,
    #[serde(default)]
    pub authors: Vec<CfAuthor>,
    #[serde(default)]
    pub class_id: Option<u64>,
    #[serde(default)]
    pub links: Option<CfLinks>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CfAuthor {
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CfLinks {
    #[serde(default)]
    pub website_url: Option<String>,
}

impl CfMod {
    /// `https://www.curseforge.com/minecraft/mc-mods/<slug>`
    pub fn page(&self) -> String {
        self.links
            .as_ref()
            .and_then(|l| l.website_url.clone())
            .filter(|u| u.starts_with("https://"))
            .map(|u| u.trim_end_matches('/').to_string())
            .unwrap_or_else(|| format!("https://www.curseforge.com/projects/{}", self.id))
    }

    pub fn file_page(&self, file_id: u64) -> String {
        format!("{}/files/{file_id}", self.page())
    }
}

/// Folder a project's files go to, by its class. IDs as used by Prism
/// (`FlameInstanceCreationTask.cpp`); anything unknown is treated as a mod.
pub fn folder_for_class(class: Option<u64>) -> &'static str {
    match class {
        Some(12) => "resourcepacks",
        Some(6552) => "shaderpacks",
        Some(17) => "saves",
        _ => "mods",
    }
}

fn data<T: DeserializeOwned>(mut v: Value) -> Result<T> {
    serde_json::from_value(v["data"].take()).context("unexpected CurseForge API response")
}

fn require_key(f: &dyn Fetcher) -> Result<()> {
    if !f.has_cf_key() {
        bail!("{NO_CF_KEY}");
    }
    Ok(())
}

// ------------------------------------------------------------------ API calls

/// `POST /v1/mods/files`: file details by file ID.
pub fn files_by_id(f: &dyn Fetcher, ids: &[u64]) -> Result<BTreeMap<u64, CfFile>> {
    let mut out = BTreeMap::new();
    for chunk in ids.chunks(500) {
        let resp = f.cf_post(
            &format!("{}/v1/mods/files", api_base()),
            &json!({ "fileIds": chunk }),
        )?;
        let files: Vec<CfFile> = data(resp)?;
        out.extend(files.into_iter().map(|x| (x.id, x)));
    }
    Ok(out)
}

/// `POST /v1/mods`: project details by project ID.
pub fn mods_by_id(f: &dyn Fetcher, ids: &[u64]) -> Result<BTreeMap<u64, CfMod>> {
    let mut out = BTreeMap::new();
    for chunk in ids.chunks(500) {
        let resp = f.cf_post(
            &format!("{}/v1/mods", api_base()),
            &json!({ "modIds": chunk }),
        )?;
        let mods: Vec<CfMod> = data(resp)?;
        out.extend(mods.into_iter().map(|m| (m.id, m)));
    }
    Ok(out)
}

pub fn get_mod(f: &dyn Fetcher, id: u64) -> Result<CfMod> {
    data(f.cf_get(&format!("{}/v1/mods/{id}", api_base()))?)
}

/// A modpack's project ID from its numeric ID or slug.
pub fn resolve_project(f: &dyn Fetcher, project: &str) -> Result<u64> {
    if let Ok(id) = project.parse() {
        return Ok(id);
    }
    require_key(f)?;
    let slug: String = project
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let url = format!(
        "{}/v1/mods/search?gameId={GAME_MINECRAFT}&classId={CLASS_MODPACK}&slug={slug}",
        api_base()
    );
    let mods: Vec<CfMod> = data(f.cf_get(&url)?)?;
    mods.into_iter()
        .find(|m| m.slug == slug)
        .map(|m| m.id)
        .with_context(|| format!("no CurseForge modpack with slug {project:?}"))
}

/// Search CurseForge modpacks by name, most downloaded first.
pub fn search_modpacks(f: &dyn Fetcher, query: &str) -> Result<Vec<CfMod>> {
    require_key(f)?;
    let url = reqwest::Url::parse_with_params(
        &format!("{}/v1/mods/search", api_base()),
        &[
            ("gameId", GAME_MINECRAFT.to_string()),
            ("classId", CLASS_MODPACK.to_string()),
            ("searchFilter", query.to_string()),
            ("sortField", "2".to_string()), // popularity
            ("sortOrder", "desc".to_string()),
            ("pageSize", "30".to_string()),
        ],
    )?;
    data(f.cf_get(url.as_str())?)
}

/// All pack files of a project, newest first (server packs excluded: they
/// have no manifest).
pub fn project_files(f: &dyn Fetcher, mod_id: u64) -> Result<Vec<CfFile>> {
    require_key(f)?;
    const PAGE: u64 = 50;
    let mut out: Vec<CfFile> = Vec::new();
    let mut index = 0u64;
    loop {
        let url = format!(
            "{}/v1/mods/{mod_id}/files?index={index}&pageSize={PAGE}",
            api_base()
        );
        let mut resp = f.cf_get(&url)?;
        let total = resp["pagination"]["totalCount"].as_u64();
        let page: Vec<CfFile> = data(resp.take())?;
        let n = page.len() as u64;
        out.extend(page);
        index += n;
        // The API caps index + pageSize at 10 000.
        let done = n == 0 || total.is_none_or(|t| index >= t) || index + PAGE > 10_000;
        if done {
            break;
        }
    }
    out.retain(|x| x.is_server_pack != Some(true) && x.file_name.ends_with(".zip"));
    out.sort_by(|a, b| b.file_date.cmp(&a.file_date));
    Ok(out)
}

/// Download a pack zip. Packs can be blocked from third-party download like
/// mods; then look for it (by sha1) in `blocked_dirs`.
pub fn download_pack(f: &dyn Fetcher, file: &CfFile, blocked_dirs: &[PathBuf]) -> Result<Vec<u8>> {
    let hashes = Hashes {
        sha512: String::new(),
        sha1: file.sha1().unwrap_or_default(),
    };
    if let Some(url) = file.url() {
        let bytes = f.get(url)?;
        if !hashes.sha1.is_empty() {
            hashes
                .verify(&bytes)
                .context("downloaded modpack failed verification")?;
        }
        return Ok(bytes);
    }
    if !hashes.sha1.is_empty()
        && let Some((_, bytes)) = crate::apply::find_local(blocked_dirs, &hashes, file.file_length)
    {
        return Ok(bytes);
    }
    let page = get_mod(f, file.mod_id)
        .map(|m| m.file_page(file.id))
        .unwrap_or_else(|_| format!("https://www.curseforge.com/projects/{}", file.mod_id));
    bail!(
        "the author of this modpack disabled third-party downloads.\n\
         Download {} from\n  {page}\n\
         then run again with --blocked-dir <folder containing it> (default: your Downloads folder)",
        file.file_name
    )
}

/// Download a pack file (e.g. a server pack) into the cache directory, or
/// reuse an earlier download. Older downloads of the same project are
/// removed. Blocked files are looked for in `blocked_dirs`.
pub fn download_to_cache(
    f: &dyn Fetcher,
    file: &CfFile,
    blocked_dirs: &[PathBuf],
) -> Result<PathBuf> {
    let dir = crate::serverpack::cache_dir();
    std::fs::create_dir_all(&dir)?;
    if file.file_name.contains(['/', '\\']) {
        bail!("unsafe file name from CurseForge: {:?}", file.file_name);
    }
    let prefix = format!("cf-{}-", file.mod_id);
    let path = dir.join(format!("{prefix}{}-{}", file.id, file.file_name));
    let sha1 = file.sha1().unwrap_or_default();
    let cached_ok =
        !sha1.is_empty() && std::fs::read(&path).is_ok_and(|d| crate::util::sha1_hex(&d) == sha1);
    if !cached_ok {
        let bytes = download_pack(f, file, blocked_dirs)?;
        let tmp = path.with_extension("part");
        std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &path)?;
    }
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with(&prefix) && e.path() != path {
            let _ = std::fs::remove_file(e.path());
        }
    }
    Ok(path)
}

/// Resolve every manifest entry to a [`PackFile`] through the API.
pub fn resolve(f: &dyn Fetcher, raw: RawPack) -> Result<Pack> {
    require_key(f)?;
    let m = &raw.manifest;
    let file_ids: Vec<u64> = m.files.iter().map(|x| x.file_id).collect();
    let project_ids: Vec<u64> = m
        .files
        .iter()
        .map(|x| x.project_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let files = files_by_id(f, &file_ids).context("resolving pack files on CurseForge")?;
    let mods = mods_by_id(f, &project_ids).context("resolving pack projects on CurseForge")?;

    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for entry in &m.files {
        let file = files.get(&entry.file_id).with_context(|| {
            format!(
                "file {} of project {} not found on CurseForge",
                entry.file_id, entry.project_id
            )
        })?;
        let project = mods.get(&entry.project_id);
        let folder = folder_for_class(project.and_then(|p| p.class_id));
        if file.file_name.contains(['/', '\\']) {
            bail!("unsafe file name from CurseForge: {:?}", file.file_name);
        }
        let path = sanitize_rel_path(&format!("{folder}/{}", file.file_name))?;
        if is_reserved(&path) || !seen.insert(path.clone()) {
            continue;
        }
        let sha1 = file
            .sha1()
            .with_context(|| format!("{path}: CurseForge lists no sha1 for this file"))?;
        let page = match project {
            Some(p) => p.file_page(file.id),
            None => format!(
                "https://www.curseforge.com/projects/{}/files/{}",
                entry.project_id, file.id
            ),
        };
        out.push(PackFile {
            path,
            hashes: Hashes {
                sha512: String::new(),
                sha1,
            },
            urls: file.url().map(str::to_string).into_iter().collect(),
            size: file.file_length,
            optional: !entry.required,
            id: Some(format!("curseforge:{}", entry.project_id)),
            page: Some(page),
        });
    }

    Ok(Pack {
        name: m.name.clone(),
        version_id: if m.version.is_empty() {
            "unknown".into()
        } else {
            m.version.clone()
        },
        dependencies: dependencies(&m.minecraft),
        files: out,
        overrides: raw.overrides,
    })
}

pub fn read_pack(f: &dyn Fetcher, bytes: &[u8]) -> Result<Pack> {
    resolve(f, read_zip(bytes)?)
}

/// Map CurseForge fingerprint -> project ID for the given files.
pub fn projects_by_fingerprint(f: &dyn Fetcher, fps: &[u32]) -> Result<BTreeMap<u32, u64>> {
    if fps.is_empty() {
        return Ok(BTreeMap::new());
    }
    require_key(f)?;
    let resp = f.cf_post(
        &format!("{}/v1/fingerprints", api_base()),
        &json!({ "fingerprints": fps }),
    )?;
    let mut out = BTreeMap::new();
    for m in resp["data"]["exactMatches"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let (Some(id), Some(fp)) = (m["id"].as_u64(), m["file"]["fileFingerprint"].as_u64()) else {
            continue;
        };
        out.insert(fp as u32, id);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loader_ids_become_mrpack_dependency_keys() {
        let mc = |v: &str, ids: &[&str]| Minecraft {
            version: v.into(),
            mod_loaders: ids
                .iter()
                .map(|i| ModLoader { id: i.to_string() })
                .collect(),
        };
        let d = dependencies(&mc("1.20.1", &["forge-47.2.0"]));
        assert_eq!(d["minecraft"], "1.20.1");
        assert_eq!(d["forge"], "47.2.0");
        assert_eq!(
            dependencies(&mc("1.21.1", &["neoforge-21.1.77"]))["neoforge"],
            "21.1.77"
        );
        assert_eq!(
            dependencies(&mc("1.20.1", &["neoforge-1.20.1-47.1.84"]))["neoforge"],
            "47.1.84"
        );
        assert_eq!(
            dependencies(&mc("1.21", &["fabric-0.16.5"]))["fabric-loader"],
            "0.16.5"
        );
        assert_eq!(
            dependencies(&mc("1.21", &["quilt-0.26.0"]))["quilt-loader"],
            "0.26.0"
        );
    }

    #[test]
    fn manifest_requires_modpack_type() {
        let ok = br#"{"minecraft":{"version":"1.20.1","modLoaders":[]},"manifestType":"minecraftModpack",
            "manifestVersion":1,"name":"P","version":"1","files":[{"projectID":1,"fileID":2}]}"#;
        let m = parse_manifest(ok).unwrap();
        assert!(m.files[0].required, "required defaults to true");
        let bad = br#"{"minecraft":{"version":"1.20.1"},"manifestType":"other"}"#;
        assert!(parse_manifest(bad).is_err());
    }
}
