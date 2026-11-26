//! Glue between the CLI/TUI and the core: resolving pack sources, scanning
//! the server directory and building a plan.

use crate::mrpack::{self, Pack};
use crate::net::{self, Fetcher, Version};
use crate::plan::{self, Plan};
use crate::state::{self, PackMeta, State};
use crate::util::sha1_hex;
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    File(String),
    Url(String),
    /// `modrinth:<project>[@<version id or number>]`
    Modrinth {
        project: String,
        version: Option<String>,
    },
}

impl Source {
    pub fn parse(s: &str) -> Source {
        if let Some(rest) = s.strip_prefix("modrinth:") {
            let (project, version) = match rest.split_once('@') {
                Some((p, v)) => (p.to_string(), Some(v.to_string())),
                None => (rest.to_string(), None),
            };
            Source::Modrinth { project, version }
        } else if s.starts_with("http://") || s.starts_with("https://") {
            Source::Url(s.to_string())
        } else {
            Source::File(s.to_string())
        }
    }
}

/// A downloaded/parsed pack plus where it came from.
pub struct Loaded {
    pub pack: Pack,
    pub meta: PackMeta,
}

fn meta_for(pack: &Pack, project: Option<String>, version: Option<String>) -> PackMeta {
    PackMeta {
        name: pack.name.clone(),
        version_id: pack.version_id.clone(),
        project,
        modrinth_version: version,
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
    let meta = meta_for(&pack, Some(v.project_id.clone()), Some(v.id.clone()));
    Ok(Loaded { pack, meta })
}

/// Load a pack from a non-interactive source. For `modrinth:` without a
/// version, returns the newest version.
pub fn load(f: &dyn Fetcher, src: &Source) -> Result<Loaded> {
    match src {
        Source::File(p) => {
            let bytes = fs::read(p).with_context(|| format!("reading {p}"))?;
            let pack = mrpack::read_pack_bytes(&bytes)?;
            let meta = meta_for(&pack, None, None);
            Ok(Loaded { pack, meta })
        }
        Source::Url(u) => {
            let pack = mrpack::read_pack_bytes(&f.get(u)?)?;
            let meta = meta_for(&pack, None, None);
            Ok(Loaded { pack, meta })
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

/// Untracked jars in `mods/` mapped to their Modrinth project (best effort).
pub fn scan_untracked(
    root: &Path,
    state: Option<&State>,
    f: &dyn Fetcher,
) -> Result<BTreeMap<String, String>> {
    let tracked: BTreeSet<String> = state
        .map(|s| {
            s.files
                .keys()
                .flat_map(|p| [p.clone(), format!("{p}.disabled")])
                .collect()
        })
        .unwrap_or_default();
    let mut by_sha1 = BTreeMap::new();
    let Ok(rd) = fs::read_dir(root.join("mods")) else {
        return Ok(BTreeMap::new());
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
        by_sha1.insert(sha1_hex(&data), rel);
    }
    let hashes: Vec<String> = by_sha1.keys().cloned().collect();
    let projects = net::projects_by_sha1(f, &hashes)?;
    Ok(projects
        .into_iter()
        .filter_map(|(h, p)| by_sha1.get(&h).map(|path| (path.clone(), p)))
        .collect())
}

/// Build a plan for updating `root` to `new`.
/// `base` is the currently installed pack version, used only when the server
/// has no `.pakumatic/state.json` yet (first run / adoption).
pub fn prepare(
    root: &Path,
    f: &dyn Fetcher,
    new: Loaded,
    base: Option<Pack>,
    lookup: bool,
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
    if let Some(o) = &old
        && meta.project.is_none()
    {
        meta.project = o.pack.project.clone();
    }

    let (untracked, lookup_error): (_, Option<String>) = if lookup {
        match scan_untracked(root, old.as_ref(), f) {
            Ok(m) => (m, None),
            Err(e) => (
                BTreeMap::new(),
                Some(format!("duplicate-mod detection skipped: {e:#}")),
            ),
        }
    } else {
        (BTreeMap::new(), None)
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
    if let Some(e) = &lookup_error {
        plan.warnings.push(e.clone());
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
