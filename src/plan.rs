//! Update planning: a three-way comparison between
//!
//! * **base**   – what the pack installed last time (`.pakumatic/state.json`),
//! * **ours**   – what is on disk right now (the server owner's changes),
//! * **theirs** – what the new pack version ships.
//!
//! Every file the old or new pack knows about becomes an [`Item`] with a
//! default [`Choice`] that the TUI lets the user flip. Files the pack never
//! knew about (user-added mods, worlds, logs, ...) are never touched, except
//! when the new pack starts shipping a mod the user had added by hand, in
//! which case the user's duplicate jar is offered for replacement.

use crate::mrpack::{Pack, PackFile, is_mergeable, is_project_identity};
use crate::state::{self, IndexRecord, OverrideRecord, PackMeta, State};
use crate::util::{Hashes, as_text, join, sha512_hex};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Apply what the new pack ships.
    Pack,
    /// Leave the server's current file alone.
    Mine,
    /// Write the clean three-way merge of the user's edits and the pack's.
    Merge,
}

impl Choice {
    pub fn label(self) -> &'static str {
        match self {
            Choice::Pack => "use pack",
            Choice::Mine => "keep mine",
            Choice::Merge => "merge",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    /// Both sides changed and no clean resolution exists – needs a look.
    Conflict,
    /// A local change of the user is preserved by default (e.g. removed mod).
    Preserved,
    Add,
    Update,
    Remove,
    Unchanged,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Conflict => "CONFLICT",
            Status::Preserved => "KEPT",
            Status::Add => "ADD",
            Status::Update => "UPDATE",
            Status::Remove => "REMOVE",
            Status::Unchanged => "same",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Mod,
    File,
    Config,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Mod => "mod",
            Kind::File => "file",
            Kind::Config => "config",
        }
    }
}

/// State of an index file on disk. `Disabled` means only `<path>.disabled`
/// exists (the Prism/server-owner convention for switching a mod off).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disk {
    Missing,
    Present(Hashes),
    Disabled(Hashes),
}

impl Disk {
    pub fn hash(&self) -> Option<&Hashes> {
        match self {
            Disk::Missing => None,
            Disk::Present(h) | Disk::Disabled(h) => Some(h),
        }
    }
}

#[derive(Debug, Clone)]
pub struct OldIndex {
    pub path: String,
    pub hashes: Hashes,
}

#[derive(Debug, Clone)]
pub struct IndexDetail {
    pub old: Option<OldIndex>,
    pub new: Option<PackFile>,
    pub disk: Disk,
    /// Untracked jars (added by the user) that are the same project as `new`.
    pub replaces: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct OverrideDetail {
    pub base_hash: Option<String>,
    pub base: Option<Vec<u8>>,
    pub ours_hash: Option<String>,
    pub ours: Option<Vec<u8>>,
    pub theirs: Option<Vec<u8>>,
    pub merged: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Detail {
    Index(IndexDetail),
    Override(OverrideDetail),
}

#[derive(Debug, Clone)]
pub struct Item {
    pub kind: Kind,
    pub path: String,
    pub status: Status,
    pub note: String,
    pub choice: Choice,
    pub choices: Vec<Choice>,
    pub detail: Detail,
}

impl Item {
    pub fn cycle_choice(&mut self) {
        if self.choices.len() < 2 {
            return;
        }
        let i = self
            .choices
            .iter()
            .position(|c| *c == self.choice)
            .unwrap_or(0);
        self.choice = self.choices[(i + 1) % self.choices.len()];
    }

    pub fn is_actionable(&self) -> bool {
        self.status != Status::Unchanged
    }
}

#[derive(Debug, Clone)]
pub struct DepChange {
    pub name: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub old_meta: Option<PackMeta>,
    pub new_meta: PackMeta,
    pub new_dependencies: BTreeMap<String, String>,
    pub dep_changes: Vec<DepChange>,
    pub items: Vec<Item>,
    pub warnings: Vec<String>,
    /// Extra folders (e.g. ~/Downloads) searched for files that can't be
    /// downloaded automatically.
    pub blocked_dirs: Vec<PathBuf>,
}

impl Plan {
    pub fn count(&self, s: Status) -> usize {
        self.items.iter().filter(|i| i.status == s).count()
    }
}

pub fn disk_state(root: &Path, rel: &str) -> Disk {
    if let Ok(data) = fs::read(join(root, rel)) {
        return Disk::Present(Hashes::of(&data));
    }
    if let Ok(data) = fs::read(join(root, &format!("{rel}.disabled"))) {
        return Disk::Disabled(Hashes::of(&data));
    }
    Disk::Missing
}

/// Pair old index records with new pack files: first by identical path,
/// then by identity (Modrinth project, or version-less file name) when that
/// identity is unambiguous on both sides. Returns (old, new) pairs.
fn pair_index<'a>(
    old: &'a BTreeMap<String, IndexRecord>,
    new: &'a [PackFile],
) -> Vec<(Option<(&'a String, &'a IndexRecord)>, Option<&'a PackFile>)> {
    let mut out = Vec::new();
    let mut old_left: BTreeMap<&String, &IndexRecord> = old.iter().collect();
    let mut new_left = Vec::new();
    for n in new {
        match old.get_key_value(&n.path) {
            Some((p, r)) => {
                old_left.remove(p);
                out.push((Some((p, r)), Some(n)));
            }
            None => new_left.push(n),
        }
    }
    // Identities stored by older versions may be path based; recompute those.
    let old_id = |p: &String, r: &IndexRecord| {
        if is_project_identity(&r.identity) {
            r.identity.clone()
        } else {
            crate::mrpack::identity_for(p, &[])
        }
    };
    let mut old_ids: BTreeMap<String, Vec<&String>> = BTreeMap::new();
    for (p, r) in &old_left {
        old_ids.entry(old_id(p, r)).or_default().push(p);
    }
    let mut new_ids: BTreeMap<String, usize> = BTreeMap::new();
    for n in &new_left {
        *new_ids.entry(n.identity()).or_default() += 1;
    }
    for n in new_left {
        let id = n.identity();
        let candidate = match old_ids.get(&id) {
            Some(v) if v.len() == 1 && new_ids[&id] == 1 => Some(v[0]),
            _ => None,
        };
        match candidate.and_then(|p| old_left.remove_entry(p)) {
            Some((p, r)) => out.push((Some((p, r)), Some(n))),
            None => out.push((None, Some(n))),
        }
    }
    out.extend(old_left.into_iter().map(|(p, r)| (Some((p, r)), None)));
    out
}

fn kind_of(path: &str) -> Kind {
    if path.starts_with("mods/") {
        Kind::Mod
    } else {
        Kind::File
    }
}

/// Build the update plan.
///
/// `untracked_projects` maps untracked jars in `mods/` (path) to the project
/// identities they were recognised as (`modrinth:<id>`, `curseforge:<id>`),
/// used to spot mods the user added that the pack now ships.
pub fn build(
    root: &Path,
    old: Option<&State>,
    new: &Pack,
    new_meta: PackMeta,
    untracked_projects: &BTreeMap<String, Vec<String>>,
    bases: &dyn Fn(&str) -> Option<Vec<u8>>,
) -> Plan {
    let mut items = Vec::new();
    let mut warnings = Vec::new();
    let empty = State::default();
    let old_state = old.unwrap_or(&empty);

    if old.is_none() {
        warnings.push(
            "No previous install record: every existing file that differs from the pack is treated as a \
             conflict. Pass --base <installed-version.mrpack> for an exact merge."
                .into(),
        );
    }

    // ---- index files (mods, resource packs, ...) -------------------------
    for (o, n) in pair_index(&old_state.files, &new.files) {
        items.push(plan_index(root, o, n, untracked_projects));
    }
    // A file that can't be downloaded automatically, which the owner already
    // put into its folder by hand under another name: the install reuses it
    // (`apply::find_local`), so the loose copy goes, or there'd be two.
    let tracked: BTreeSet<String> = old_state
        .files
        .keys()
        .chain(new.files.iter().map(|f| &f.path))
        .flat_map(|p| [p.clone(), format!("{p}.disabled")])
        .collect();
    for item in &mut items {
        if let Detail::Index(d) = &mut item.detail
            && item.status != Status::Unchanged
            && let Some(n) = d.new.as_ref().filter(|n| n.is_blocked())
        {
            for p in hand_placed_copies(root, n, &tracked) {
                if !d.replaces.contains(&p) {
                    item.note = format!("uses your {p} (moved into place)");
                    d.replaces.push(p);
                }
            }
        }
    }

    // ---- overrides (configs, scripts, ...) -------------------------------
    let paths: BTreeSet<&String> = old_state
        .overrides
        .keys()
        .chain(new.overrides.keys())
        .collect();
    for path in paths {
        items.push(plan_override(
            root,
            path,
            old_state.overrides.get(path),
            new.overrides.get(path),
            bases,
        ));
    }

    items.sort_by(|a, b| (a.status, a.kind, &a.path).cmp(&(b.status, b.kind, &b.path)));

    let mut dep_changes = Vec::new();
    let dep_names: BTreeSet<&String> = old_state
        .dependencies
        .keys()
        .chain(new.dependencies.keys())
        .collect();
    for name in dep_names {
        let o = old_state.dependencies.get(name).cloned();
        let n = new.dependencies.get(name).cloned();
        if o != n {
            dep_changes.push(DepChange {
                name: name.clone(),
                old: o,
                new: n,
            });
        }
    }
    if old.is_none() {
        dep_changes.clear();
    }

    Plan {
        old_meta: old.map(|s| s.pack.clone()),
        new_meta,
        new_dependencies: new.dependencies.clone(),
        dep_changes,
        items,
        warnings,
        blocked_dirs: Vec::new(),
    }
}

/// Untracked files in `n`'s folder with the same content as `n`.
fn hand_placed_copies(root: &Path, n: &PackFile, tracked: &BTreeSet<String>) -> Vec<String> {
    let dir = n.path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let Ok(rd) = fs::read_dir(join(root, dir)) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let rel = if dir.is_empty() {
            name
        } else {
            format!("{dir}/{name}")
        };
        let size_ok = entry
            .metadata()
            .is_ok_and(|m| m.is_file() && (n.size == 0 || m.len() == n.size));
        if size_ok
            && !tracked.contains(&rel)
            && fs::read(entry.path()).is_ok_and(|d| n.hashes.verify(&d).is_ok())
        {
            out.push(rel);
        }
    }
    out.sort();
    out
}

fn plan_index(
    root: &Path,
    o: Option<(&String, &IndexRecord)>,
    n: Option<&PackFile>,
    untracked_projects: &BTreeMap<String, Vec<String>>,
) -> Item {
    use Choice::*;
    let path = n
        .map(|f| f.path.clone())
        .or_else(|| o.map(|(p, _)| p.clone()))
        .unwrap();
    let disk_path = o.map(|(p, _)| p.as_str()).unwrap_or(path.as_str());
    let disk = disk_state(root, disk_path);
    let mut replaces = Vec::new();

    let (status, note, choices): (Status, String, Vec<Choice>) = match (o, n) {
        (None, Some(n)) => {
            let id = n.identity();
            if is_project_identity(&id) {
                replaces = untracked_projects
                    .iter()
                    .filter(|(p, ids)| {
                        ids.contains(&id) && **p != n.path && **p != format!("{}.disabled", n.path)
                    })
                    .map(|(p, _)| p.clone())
                    .collect();
            }
            match disk.hash() {
                Some(h) if h.same(&n.hashes) => {
                    (Status::Unchanged, "already installed".into(), vec![Pack])
                }
                Some(_) => (
                    Status::Conflict,
                    "a different file already exists at this path".into(),
                    vec![Pack, Mine],
                ),
                None if !replaces.is_empty() => (
                    Status::Update,
                    format!("pack now ships this; replaces your {}", replaces.join(", ")),
                    vec![Pack, Mine],
                ),
                None if n.optional => (Status::Add, "optional".into(), vec![Pack, Mine]),
                None => (Status::Add, String::new(), vec![Pack, Mine]),
            }
        }
        (Some((op, or)), Some(n)) => {
            if or.hashes.same(&n.hashes) && *op == n.path {
                let note = match &disk {
                    Disk::Missing => "removed by you (kept removed)",
                    Disk::Disabled(_) => "disabled by you",
                    Disk::Present(h) if !h.same(&n.hashes) => "replaced by you",
                    _ => "",
                };
                (Status::Unchanged, note.into(), vec![Pack])
            } else {
                match &disk {
                    Disk::Present(h) if h.same(&or.hashes) => {
                        (Status::Update, String::new(), vec![Pack, Mine])
                    }
                    Disk::Disabled(h) if h.same(&or.hashes) => {
                        (Status::Update, "stays disabled".into(), vec![Pack, Mine])
                    }
                    Disk::Missing => (
                        Status::Preserved,
                        "you removed this mod; pack updated it - keeping it removed".into(),
                        vec![Mine, Pack],
                    ),
                    d if d.hash().is_some_and(|h| h.same(&n.hashes)) && *op == n.path => {
                        (Status::Unchanged, "already up to date".into(), vec![Pack])
                    }
                    _ => (
                        Status::Conflict,
                        "you replaced this file and the pack updated it".into(),
                        vec![Mine, Pack],
                    ),
                }
            }
        }
        (Some((_, or)), None) => match disk.hash() {
            None => (
                Status::Unchanged,
                "dropped by pack, already gone".into(),
                vec![Pack],
            ),
            Some(h) if h.same(&or.hashes) => {
                (Status::Remove, "dropped by pack".into(), vec![Pack, Mine])
            }
            Some(_) => (
                Status::Preserved,
                "dropped by pack, but you replaced it - keeping yours".into(),
                vec![Mine, Pack],
            ),
        },
        (None, None) => unreachable!(),
    };

    Item {
        kind: kind_of(&path),
        path,
        status,
        note,
        choice: choices[0],
        choices,
        detail: Detail::Index(IndexDetail {
            old: o.map(|(p, r)| OldIndex {
                path: p.clone(),
                hashes: r.hashes.clone(),
            }),
            new: n.cloned(),
            disk,
            replaces,
        }),
    }
}

fn plan_override(
    root: &Path,
    path: &str,
    base_rec: Option<&OverrideRecord>,
    theirs: Option<&Vec<u8>>,
    bases: &dyn Fn(&str) -> Option<Vec<u8>>,
) -> Item {
    use Choice::*;
    let ours = fs::read(join(root, path)).ok();
    let ours_hash = ours.as_deref().map(sha512_hex);
    let theirs_hash = theirs.map(|t| sha512_hex(t));
    let base_hash = base_rec.map(|r| r.sha512.clone());
    let base = base_rec.filter(|r| r.has_base).and_then(|_| bases(path));
    let mut merged = None;

    let (status, note, choices) = match (&base_hash, &theirs_hash) {
        (None, Some(t)) => match &ours_hash {
            None => (Status::Add, String::new(), vec![Pack, Mine]),
            Some(o) if o == t => (Status::Unchanged, String::new(), vec![Pack]),
            Some(_) => (
                Status::Conflict,
                "file exists and differs from the pack (no merge base)".into(),
                vec![Pack, Mine],
            ),
        },
        (Some(b), Some(t)) if b == t => {
            let note = match &ours_hash {
                None => "deleted by you (kept)",
                Some(o) if o != b => "edited by you (kept)",
                _ => "",
            };
            (Status::Unchanged, note.into(), vec![Pack])
        }
        (Some(b), Some(t)) => match &ours_hash {
            Some(o) if o == b => (Status::Update, String::new(), vec![Pack, Mine]),
            Some(o) if o == t => (Status::Unchanged, "already up to date".into(), vec![Pack]),
            None => (
                Status::Preserved,
                "you deleted this; pack changed it - keeping it deleted".into(),
                vec![Mine, Pack],
            ),
            Some(_) => {
                merged = three_way(
                    base.as_deref(),
                    ours.as_deref(),
                    theirs.map(|v| v.as_slice()),
                );
                if merged.is_some() {
                    (
                        Status::Update,
                        "your edits merged with the pack's changes".into(),
                        vec![Merge, Mine, Pack],
                    )
                } else {
                    (
                        Status::Conflict,
                        "both you and the pack changed this".into(),
                        vec![Mine, Pack],
                    )
                }
            }
        },
        (Some(b), None) => match &ours_hash {
            None => (
                Status::Unchanged,
                "dropped by pack, already gone".into(),
                vec![Pack],
            ),
            Some(o) if o == b => (Status::Remove, "dropped by pack".into(), vec![Pack, Mine]),
            Some(_) => (
                Status::Preserved,
                "dropped by pack, but you edited it - keeping yours".into(),
                vec![Mine, Pack],
            ),
        },
        (None, None) => unreachable!(),
    };

    Item {
        kind: Kind::Config,
        path: path.to_string(),
        status,
        note,
        choice: choices[0],
        choices,
        detail: Detail::Override(OverrideDetail {
            base_hash,
            base,
            ours_hash,
            ours,
            theirs: theirs.cloned(),
            merged,
        }),
    }
}

/// Line-based three-way merge; `None` unless it is clean.
fn three_way(base: Option<&[u8]>, ours: Option<&[u8]>, theirs: Option<&[u8]>) -> Option<String> {
    let base = as_text(base?)?;
    let ours = as_text(ours?)?;
    let theirs = as_text(theirs?)?;
    diffy::merge(base, ours, theirs).ok()
}

/// The state to persist after applying `plan`: always "what the pack shipped",
/// regardless of choices, so the next update has a correct merge base.
pub fn next_state(plan: &Plan) -> (State, BTreeMap<String, Vec<u8>>) {
    let mut st = State {
        format: state::FORMAT,
        pack: plan.new_meta.clone(),
        dependencies: plan.new_dependencies.clone(),
        updated_at: crate::util::now_unix(),
        ..Default::default()
    };
    let mut bases = BTreeMap::new();
    for item in &plan.items {
        match &item.detail {
            Detail::Index(d) => {
                if let Some(n) = &d.new {
                    st.files.insert(
                        n.path.clone(),
                        IndexRecord {
                            hashes: n.hashes.clone(),
                            identity: n.identity(),
                        },
                    );
                }
            }
            Detail::Override(d) => {
                if let Some(t) = &d.theirs {
                    let mergeable = is_mergeable(t);
                    st.overrides.insert(
                        item.path.clone(),
                        OverrideRecord {
                            sha512: sha512_hex(t),
                            has_base: mergeable,
                        },
                    );
                    if mergeable {
                        bases.insert(item.path.clone(), t.clone());
                    }
                }
            }
        }
    }
    (st, bases)
}
