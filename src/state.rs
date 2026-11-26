//! Persistent record of what the pack last installed into a server directory.
//!
//! Layout inside the server root:
//! ```text
//! .pakumatic/state.json        what the pack shipped last time (the merge base)
//! .pakumatic/base/<path>       pristine copies of text overrides (for 3-way merge)
//! .pakumatic/backups/<ts>/     files replaced/removed by each update (rollback)
//! .pakumatic/staging/          downloads in progress
//! ```
//! This is the equivalent of Prism Launcher keeping `mrpack/modrinth.index.json`
//! and `mrpack/overrides.txt` in the instance, but it additionally keeps the
//! hash (and content) of every override so user edits can be detected.

use crate::mrpack::Pack;
use crate::util::{join, sanitize_rel_path};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const DIR: &str = ".pakumatic";
pub const FORMAT: u32 = 1;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct State {
    pub format: u32,
    pub pack: PackMeta,
    pub dependencies: BTreeMap<String, String>,
    /// Files from the pack index, keyed by pack path (without `.disabled`).
    pub files: BTreeMap<String, IndexRecord>,
    /// Files from `overrides/` (+ `server-overrides/`), keyed by path.
    pub overrides: BTreeMap<String, OverrideRecord>,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PackMeta {
    pub name: String,
    pub version_id: String,
    /// Modrinth project id/slug, when known, so updates can be listed.
    #[serde(default)]
    pub project: Option<String>,
    /// Modrinth version id of the installed pack, when known.
    #[serde(default)]
    pub modrinth_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IndexRecord {
    pub sha512: String,
    pub identity: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OverrideRecord {
    pub sha512: String,
    /// Whether a pristine copy lives in `.pakumatic/base/`.
    pub has_base: bool,
}

pub fn meta_dir(root: &Path) -> PathBuf {
    root.join(DIR)
}

pub fn state_path(root: &Path) -> PathBuf {
    meta_dir(root).join("state.json")
}

pub fn base_dir(root: &Path) -> PathBuf {
    meta_dir(root).join("base")
}

pub fn load(root: &Path) -> Result<Option<State>> {
    let p = state_path(root);
    if !p.exists() {
        return Ok(None);
    }
    let data = fs::read(&p).with_context(|| format!("reading {}", p.display()))?;
    Ok(Some(
        serde_json::from_slice(&data).context("corrupt .pakumatic/state.json")?,
    ))
}

pub fn save(root: &Path, state: &State) -> Result<()> {
    let p = state_path(root);
    fs::create_dir_all(p.parent().unwrap())?;
    let tmp = p.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(state)?)?;
    fs::rename(tmp, p)?;
    Ok(())
}

/// Pristine content of an override as the pack shipped it last time.
pub fn read_base(root: &Path, rel: &str) -> Option<Vec<u8>> {
    let rel = sanitize_rel_path(rel).ok()?;
    fs::read(join(&base_dir(root), &rel)).ok()
}

/// Build the state that corresponds to `pack` having been installed cleanly.
/// Used for adoption (`--base old.mrpack`) where we know the installed version.
pub fn from_pack(pack: &Pack) -> (State, BTreeMap<String, Vec<u8>>) {
    let mut st = State {
        format: FORMAT,
        pack: PackMeta {
            name: pack.name.clone(),
            version_id: pack.version_id.clone(),
            ..Default::default()
        },
        dependencies: pack.dependencies.clone(),
        updated_at: crate::util::now_unix(),
        ..Default::default()
    };
    for f in &pack.files {
        st.files.insert(
            f.path.clone(),
            IndexRecord {
                sha512: f.sha512.clone(),
                identity: f.identity(),
            },
        );
    }
    let mut bases = BTreeMap::new();
    for (p, data) in &pack.overrides {
        let mergeable = crate::mrpack::is_mergeable(data);
        st.overrides.insert(
            p.clone(),
            OverrideRecord {
                sha512: crate::util::sha512_hex(data),
                has_base: mergeable,
            },
        );
        if mergeable {
            bases.insert(p.clone(), data.clone());
        }
    }
    (st, bases)
}

/// Replace the contents of `.pakumatic/base/` with `bases`.
pub fn write_bases(root: &Path, bases: &BTreeMap<String, Vec<u8>>) -> Result<()> {
    let dir = base_dir(root);
    let tmp = meta_dir(root).join("base.new");
    if tmp.exists() {
        fs::remove_dir_all(&tmp)?;
    }
    for (rel, data) in bases {
        let p = join(&tmp, rel);
        fs::create_dir_all(p.parent().unwrap())?;
        fs::write(p, data)?;
    }
    fs::create_dir_all(&tmp)?;
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    fs::rename(tmp, dir)?;
    Ok(())
}
