//! Glue between the CLI/TUI and the core: resolving pack sources, scanning
//! the server directory and building a plan.

use crate::curseforge::{self, CfFile};
use crate::mrpack::{self, Pack, is_project_identity};
use crate::net::{self, Fetcher, Version};
use crate::plan::{self, Plan};
use crate::serverpack;
use crate::state::{self, PackMeta, Provider, State};
use crate::util::{curseforge_fingerprint, sha1_hex};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// Local `.mrpack` or CurseForge `.zip`.
    File(String),
    Url(String),
    /// `modrinth:<project>[@<version id or number>]`
    Modrinth {
        project: String,
        version: Option<String>,
    },
    /// `curseforge:<projectID|slug>[@<fileID>]`
    CurseForge {
        project: String,
        file: Option<String>,
    },
}

impl Source {
    pub fn parse(s: &str) -> Source {
        let split = |rest: &str| match rest.split_once('@') {
            Some((p, v)) => (p.to_string(), Some(v.to_string())),
            None => (rest.to_string(), None),
        };
        if let Some(rest) = s.strip_prefix("modrinth:") {
            let (project, version) = split(rest);
            Source::Modrinth { project, version }
        } else if let Some(rest) = s.strip_prefix("curseforge:") {
            let (project, file) = split(rest);
            Source::CurseForge { project, file }
        } else if s.starts_with("http://") || s.starts_with("https://") {
            Source::Url(s.to_string())
        } else {
            Source::File(s.to_string())
        }
    }

    /// The source for listing versions of a recorded project.
    pub fn for_project(provider: Provider, project: String) -> Source {
        match provider {
            Provider::Modrinth => Source::Modrinth {
                project,
                version: None,
            },
            Provider::CurseForge => Source::CurseForge {
                project,
                file: None,
            },
        }
    }
}

/// Options that apply to loading packs and planning.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Ask Modrinth / CurseForge which project untracked jars belong to.
    pub lookup: bool,
    /// Folders searched for files that can't be downloaded automatically.
    pub blocked_dirs: Vec<PathBuf>,
}

/// The user's Downloads folder, where a browser puts blocked files.
pub fn default_blocked_dirs() -> Vec<PathBuf> {
    ["USERPROFILE", "HOME"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|h| PathBuf::from(h).join("Downloads"))
        .find(|p| p.is_dir())
        .into_iter()
        .collect()
}

/// A downloaded/parsed pack plus where it came from.
pub struct Loaded {
    pub pack: Pack,
    pub meta: PackMeta,
    /// Shown with the plan (e.g. "this is the client pack").
    pub warnings: Vec<String>,
}

impl Loaded {
    fn new(pack: Pack, provider: Provider) -> Loaded {
        let meta = meta_for(&pack, provider, None, None);
        Loaded {
            pack,
            meta,
            warnings: Vec::new(),
        }
    }
}

pub const CLIENT_PACK_WARNING: &str = "This is the CurseForge client pack. It can contain client-only mods, \
     shaders and assets; update servers from the pack's server files if it has them.";

fn meta_for(
    pack: &Pack,
    provider: Provider,
    project: Option<String>,
    version: Option<String>,
) -> PackMeta {
    PackMeta {
        name: pack.name.clone(),
        version_id: pack.version_id.clone(),
        provider,
        project,
        provider_version: version,
    }
}

/// Read a pack zip of either format: `.mrpack` (`modrinth.index.json`) or
/// CurseForge (`manifest.json`, resolved through the API).
pub fn read_any(f: &dyn Fetcher, bytes: &[u8]) -> Result<Loaded> {
    match zip_kind(zip::ZipArchive::new(Cursor::new(bytes)).context("not a zip archive")?) {
        ZipKind::Mrpack => Ok(Loaded::new(
            mrpack::read_pack_bytes(bytes)?,
            Provider::Modrinth,
        )),
        ZipKind::CurseForge => {
            let mut l = Loaded::new(curseforge::read_pack(f, bytes)?, Provider::CurseForge);
            l.warnings.push(CLIENT_PACK_WARNING.into());
            Ok(l)
        }
        ZipKind::ServerFiles => {
            // Server packs are read from disk; park the download in the cache.
            let dir = serverpack::cache_dir();
            fs::create_dir_all(&dir)?;
            let path = dir.join(format!("url-{}.zip", &sha1_hex(bytes)[..16]));
            fs::write(&path, bytes)?;
            read_server_files(f, &path, serverpack::Meta::from_file_name(&path))
        }
    }
}

/// Like [`read_any`] for a file on disk, without loading big server packs
/// into memory.
pub fn read_path(f: &dyn Fetcher, path: &Path) -> Result<Loaded> {
    let file = fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let zip = zip::ZipArchive::new(std::io::BufReader::new(file))
        .with_context(|| format!("{}: not a zip archive", path.display()))?;
    match zip_kind(zip) {
        ZipKind::ServerFiles => read_server_files(f, path, serverpack::Meta::from_file_name(path)),
        _ => read_any(f, &fs::read(path)?),
    }
}

enum ZipKind {
    Mrpack,
    CurseForge,
    ServerFiles,
}

fn zip_kind<R: std::io::Read + std::io::Seek>(zip: zip::ZipArchive<R>) -> ZipKind {
    let has = |name: &str| zip.file_names().any(|n| n == name);
    if has("modrinth.index.json") {
        ZipKind::Mrpack
    } else if has("manifest.json") {
        ZipKind::CurseForge
    } else {
        ZipKind::ServerFiles
    }
}

/// A plain server-files zip. These are a CurseForge convention, so a local
/// one is treated as coming from CurseForge (keeping a recorded CurseForge
/// project).
fn read_server_files(f: &dyn Fetcher, path: &Path, meta: serverpack::Meta) -> Result<Loaded> {
    let pack = serverpack::read(f, path, meta)?;
    if pack.files.is_empty() && pack.overrides.is_empty() {
        bail!("{}: empty zip, not a modpack", path.display());
    }
    Ok(Loaded::new(pack, Provider::CurseForge))
}

/// A modpack found by searching either platform.
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub provider: Provider,
    /// Project id to list versions of.
    pub id: String,
    pub title: String,
    pub author: String,
    pub downloads: u64,
    pub summary: String,
}

pub fn search(f: &dyn Fetcher, provider: Provider, query: &str) -> Result<Vec<SearchHit>> {
    Ok(match provider {
        Provider::Modrinth => net::search_modpacks(f, query)?
            .into_iter()
            .map(|h| SearchHit {
                provider,
                id: h.project_id,
                title: if h.title.is_empty() { h.slug } else { h.title },
                author: h.author,
                downloads: h.downloads,
                summary: h.description,
            })
            .collect(),
        Provider::CurseForge => curseforge::search_modpacks(f, query)?
            .into_iter()
            .map(|m| SearchHit {
                provider,
                id: m.id.to_string(),
                title: if m.name.is_empty() { m.slug } else { m.name },
                author: m
                    .authors
                    .first()
                    .map(|a| a.name.clone())
                    .unwrap_or_default(),
                downloads: m.download_count as u64,
                summary: m.summary,
            })
            .collect(),
    })
}

/// Record `loaded` as the pack installed in `root` without changing any
/// files (`pakumatic adopt`). Returns a summary line. `replace` overwrites
/// an existing record (e.g. one adopted from the wrong pack).
pub fn adopt(root: &Path, loaded: Loaded, replace: bool) -> Result<String> {
    if !replace && state::load(root)?.is_some() {
        bail!(
            "{} already has an install record (use --force to replace it)",
            root.display()
        );
    }
    let (mut st, bases) = state::from_pack(&loaded.pack);
    st.pack = loaded.meta;
    state::write_bases(root, &bases)?;
    state::save(root, &st)?;
    Ok(format!(
        "Recorded {} {} as installed in {}",
        st.pack.name,
        st.pack.version_id,
        root.display()
    ))
}

/// One entry of a project's version list, from either platform.
#[derive(Debug, Clone)]
pub enum PackVersion {
    Modrinth(Version),
    CurseForge(CfFile),
}

impl PackVersion {
    /// Id stored as `PackMeta::provider_version`.
    pub fn id(&self) -> String {
        match self {
            PackVersion::Modrinth(v) => v.id.clone(),
            PackVersion::CurseForge(c) => c.id.to_string(),
        }
    }
    pub fn label(&self) -> &str {
        match self {
            PackVersion::Modrinth(v) => &v.version_number,
            PackVersion::CurseForge(c) => &c.display_name,
        }
    }
    pub fn date(&self) -> &str {
        let d = match self {
            PackVersion::Modrinth(v) => &v.date_published,
            PackVersion::CurseForge(c) => &c.file_date,
        };
        d.get(..10).unwrap_or("")
    }
    /// release / beta / alpha
    pub fn kind(&self) -> &str {
        match self {
            PackVersion::Modrinth(v) => &v.version_type,
            PackVersion::CurseForge(c) => c.release_label(),
        }
    }
    /// Game versions and loaders.
    pub fn info(&self) -> String {
        match self {
            PackVersion::Modrinth(v) => {
                format!("{} ({})", v.game_versions.join(","), v.loaders.join(","))
            }
            PackVersion::CurseForge(c) => format!(
                "{}{}",
                c.game_versions.join(","),
                if c.server_pack_file_id.is_some() {
                    "  · server files"
                } else {
                    "  · no server files"
                }
            ),
        }
    }
}

/// All versions of a modpack project, newest first.
pub fn list_versions(
    f: &dyn Fetcher,
    provider: Provider,
    project: &str,
) -> Result<Vec<PackVersion>> {
    Ok(match provider {
        Provider::Modrinth => net::project_versions(f, project)?
            .into_iter()
            .map(PackVersion::Modrinth)
            .collect(),
        Provider::CurseForge => {
            let id = curseforge::resolve_project(f, project)?;
            curseforge::project_files(f, id)?
                .into_iter()
                .map(PackVersion::CurseForge)
                .collect()
        }
    })
}

pub fn load_version(f: &dyn Fetcher, v: &PackVersion, blocked_dirs: &[PathBuf]) -> Result<Loaded> {
    match v {
        PackVersion::Modrinth(v) => load_modrinth_version(f, v),
        PackVersion::CurseForge(c) => {
            let mut loaded = match c.server_pack_file_id {
                // Servers are updated from the server pack attached to the version.
                Some(sid) => {
                    let server = curseforge::files_by_id(f, &[sid])?
                        .remove(&sid)
                        .with_context(|| format!("server pack file {sid} not found"))?;
                    let zip = curseforge::download_to_cache(f, &server, blocked_dirs)?;
                    let name = curseforge::get_mod(f, c.mod_id)
                        .map(|m| m.name)
                        .ok()
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| c.display_name.clone());
                    let meta = serverpack::Meta {
                        name,
                        version: serverpack::version_from_name(&c.display_name),
                        minecraft: c.minecraft_version(),
                    };
                    read_server_files(f, &zip, meta)?
                }
                None => {
                    let bytes = curseforge::download_pack(f, c, blocked_dirs)?;
                    let mut l =
                        Loaded::new(curseforge::read_pack(f, &bytes)?, Provider::CurseForge);
                    l.warnings.push(format!(
                        "{} has no server files on CurseForge; using the client pack, which can contain client-only mods.",
                        c.display_name
                    ));
                    l
                }
            };
            loaded.meta.project = Some(c.mod_id.to_string());
            loaded.meta.provider_version = Some(c.id.to_string());
            Ok(loaded)
        }
    }
}

pub fn load_modrinth_version(f: &dyn Fetcher, v: &Version) -> Result<Loaded> {
    let file = v.pack_file().context("version has no .mrpack file")?;
    let bytes = f.get(&file.url)?;
    if let Some(h) = file.hashes.get("sha1")
        && sha1_hex(&bytes) != *h
    {
        bail!("downloaded modpack failed sha1 verification");
    }
    let pack = mrpack::read_pack_bytes(&bytes)?;
    let meta = meta_for(
        &pack,
        Provider::Modrinth,
        Some(v.project_id.clone()),
        Some(v.id.clone()),
    );
    Ok(Loaded {
        pack,
        meta,
        warnings: Vec::new(),
    })
}

/// Load a pack from a non-interactive source. For `modrinth:` / `curseforge:`
/// without a version, returns the newest version.
pub fn load(f: &dyn Fetcher, src: &Source, blocked_dirs: &[PathBuf]) -> Result<Loaded> {
    match src {
        Source::File(p) => read_path(f, Path::new(p)),
        Source::Url(u) => read_any(f, &f.get(u)?),
        Source::CurseForge { project, file } => {
            let id = curseforge::resolve_project(f, project)?;
            let files = curseforge::project_files(f, id)?;
            let c = match file {
                Some(want) => files
                    .into_iter()
                    .find(|c| {
                        c.id.to_string() == *want
                            || c.server_pack_file_id
                                .is_some_and(|s| s.to_string() == *want)
                            || c.display_name == *want
                    })
                    .with_context(|| {
                        format!("file {want} not found for CurseForge project {project}")
                    })?,
                None => files
                    .into_iter()
                    .next()
                    .context("project has no modpack files")?,
            };
            load_version(f, &PackVersion::CurseForge(c), blocked_dirs)
        }
        Source::Modrinth { project, version } => {
            let versions = net::project_versions(f, project)?;
            let v = match version {
                Some(want) => versions
                    .iter()
                    .find(|v| v.id == *want || v.version_number == *want || v.name == *want)
                    .with_context(|| format!("version {want} not found for {project}"))?,
                None => versions
                    .first()
                    .context("project has no modpack versions")?,
            };
            load_modrinth_version(f, v)
        }
    }
}

/// Untracked jar path -> project identities it was recognised as.
pub type Untracked = BTreeMap<String, Vec<String>>;

/// Which platforms to ask in [`scan_untracked`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Lookup {
    pub modrinth: bool,
    pub curseforge: bool,
}

impl Lookup {
    /// Only ask the platforms the pack's files come from.
    pub fn for_pack(pack: &Pack) -> Self {
        let ids: Vec<String> = pack.files.iter().map(|f| f.identity()).collect();
        Lookup {
            modrinth: ids.iter().any(|i| i.starts_with("modrinth:")),
            curseforge: ids.iter().any(|i| i.starts_with("curseforge:")),
        }
    }
}

/// Untracked jars in `mods/` mapped to the project identities they are
/// (`modrinth:<id>`, `curseforge:<id>`), best effort. Lookup errors are
/// returned alongside whatever the other platform found.
pub fn scan_untracked(
    root: &Path,
    state: Option<&State>,
    f: &dyn Fetcher,
    lookup: Lookup,
) -> Result<(Untracked, Vec<String>)> {
    let tracked: BTreeSet<String> = state
        .map(|s| {
            s.files
                .keys()
                .flat_map(|p| [p.clone(), format!("{p}.disabled")])
                .collect()
        })
        .unwrap_or_default();
    let mut by_sha1 = BTreeMap::new();
    let mut by_fp: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut errors = Vec::new();
    let Ok(rd) = fs::read_dir(root.join("mods")) else {
        return Ok((out, errors));
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !(name.ends_with(".jar") || name.ends_with(".jar.disabled")) || !entry.path().is_file() {
            continue;
        }
        let rel = format!("mods/{name}");
        if tracked.contains(&rel) {
            continue;
        }
        let data = fs::read(entry.path())?;
        if lookup.modrinth {
            by_sha1.insert(sha1_hex(&data), rel.clone());
        }
        if lookup.curseforge {
            by_fp
                .entry(curseforge_fingerprint(&data))
                .or_default()
                .push(rel);
        }
    }
    if !by_sha1.is_empty() {
        let hashes: Vec<String> = by_sha1.keys().cloned().collect();
        match net::projects_by_sha1(f, &hashes) {
            Ok(projects) => {
                for (h, p) in projects {
                    if let Some(path) = by_sha1.get(&h) {
                        out.entry(path.clone())
                            .or_default()
                            .push(format!("modrinth:{p}"));
                    }
                }
            }
            Err(e) => errors.push(format!("Modrinth: {e:#}")),
        }
    }
    if !by_fp.is_empty() {
        let fps: Vec<u32> = by_fp.keys().copied().collect();
        match curseforge::projects_by_fingerprint(f, &fps) {
            Ok(projects) => {
                for (fp, id) in projects {
                    for path in by_fp.get(&fp).into_iter().flatten() {
                        out.entry(path.clone())
                            .or_default()
                            .push(format!("curseforge:{id}"));
                    }
                }
            }
            Err(e) => errors.push(format!("CurseForge: {e:#}")),
        }
    }
    out.values_mut()
        .for_each(|v| v.retain(|i| is_project_identity(i)));
    Ok((out, errors))
}

/// Build a plan for updating `root` to `new`.
/// `base` is the currently installed pack version, used only when the server
/// has no `.pakumatic/state.json` yet (first run / adoption).
pub fn prepare(
    root: &Path,
    f: &dyn Fetcher,
    new: Loaded,
    base: Option<Pack>,
    opts: &Options,
) -> Result<Plan> {
    let existing = state::load(root)?;
    let (old, mem_bases) = match (existing, base) {
        (Some(st), _) => (Some(st), None),
        (None, Some(b)) => {
            let (st, bases) = state::from_pack(&b);
            (Some(st), Some(bases))
        }
        (None, None) => (None, None),
    };
    let adopted = mem_bases.is_some();

    let mut meta = new.meta;
    let load_warnings = new.warnings;
    // A local file / URL of the same pack keeps the recorded project, as long
    // as it's from the same platform.
    if let Some(o) = &old
        && meta.project.is_none()
        && o.pack.provider == meta.provider
    {
        meta.project = o.pack.project.clone();
    }

    let (untracked, lookup_errors) = if opts.lookup {
        match scan_untracked(root, old.as_ref(), f, Lookup::for_pack(&new.pack)) {
            Ok(r) => r,
            Err(e) => (BTreeMap::new(), vec![format!("{e:#}")]),
        }
    } else {
        (BTreeMap::new(), Vec::new())
    };

    let root_owned = root.to_path_buf();
    let bases = move |p: &str| match &mem_bases {
        Some(m) => m.get(p).cloned(),
        None => state::read_base(&root_owned, p),
    };
    let mut plan = plan::build(root, old.as_ref(), &new.pack, meta, &untracked, &bases);
    if adopted {
        plan.warnings
            .retain(|w| !w.starts_with("No previous install record"));
        plan.warnings
            .push("Adopting server: using --base pack as the installed version.".into());
    }
    for e in lookup_errors {
        plan.warnings
            .push(format!("duplicate-mod detection incomplete: {e}"));
    }
    plan.warnings.extend(load_warnings);
    plan.blocked_dirs = opts.blocked_dirs.clone();
    let missing = crate::apply::missing_blocked(root, &plan).len();
    if missing > 0 {
        plan.warnings.push(format!(
            "{missing} file(s) must be downloaded by hand (authors disabled third-party downloads); they are listed before applying"
        ));
    }
    Ok(plan)
}

/// Commands a server owner needs to run when Minecraft / loader versions change.
pub fn loader_hints(plan: &Plan) -> Vec<String> {
    let deps = &plan.new_dependencies;
    let mc = deps.get("minecraft").cloned().unwrap_or_default();
    let mut out = Vec::new();
    for c in &plan.dep_changes {
        let from = c.old.as_deref().unwrap_or("none");
        let to = c.new.as_deref().unwrap_or("none");
        out.push(format!("{}: {} -> {}", c.name, from, to));
        let Some(v) = &c.new else { continue };
        match c.name.as_str() {
            "fabric-loader" => out.push(format!(
                "  Fabric server launcher: https://meta.fabricmc.net/v2/versions/loader/{mc}/{v}/<installer-version>/server/jar"
            )),
            "quilt-loader" => out.push(format!(
                "  java -jar quilt-installer.jar install server {mc} {v} --download-server"
            )),
            "forge" => out.push(format!(
                "  https://maven.minecraftforge.net/net/minecraftforge/forge/{mc}-{v}/forge-{mc}-{v}-installer.jar  (java -jar <installer> --installServer)"
            )),
            "neoforge" => out.push(format!(
                "  https://maven.neoforged.net/releases/net/neoforged/neoforge/{v}/neoforge-{v}-installer.jar  (java -jar <installer> --installServer)"
            )),
            "minecraft" if !deps.keys().any(|k| k != "minecraft") => {
                out.push(format!("  Update the vanilla server jar to {v}"))
            }
            _ => {}
        }
    }
    out
}
