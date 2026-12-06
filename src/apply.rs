//! Executing a plan safely.
//!
//! 1. Download every new file into `.pakumatic/staging/` and verify hashes.
//!    Files that can't be downloaded automatically (CurseForge "blocked"
//!    mods) are looked up by hash on the server and in `--blocked-dir`s.
//!    If anything fails, the server directory has not been touched yet.
//! 2. Back up every file that will be overwritten or deleted (plus the old
//!    state) into `.pakumatic/backups/<timestamp>/`.
//! 3. Delete, then place downloads and write configs.
//! 4. Persist the new state / merge bases.

use crate::mrpack::PackFile;
use crate::net::Fetcher;
use crate::plan::{Choice, Detail, Disk, Plan, Status, next_state};
use crate::state::{self, meta_dir};
use crate::util::{Hashes, join};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, Clone)]
pub enum Op {
    Download { file: PackFile, dest: String },
    Write { dest: String, data: Vec<u8> },
    Delete { path: String },
}

#[derive(Debug, Clone)]
pub enum Progress {
    Step(String),
    Download {
        done: usize,
        total: usize,
        name: String,
    },
}

#[derive(Debug, Default, Clone)]
pub struct Report {
    pub downloaded: usize,
    pub written: usize,
    pub removed: usize,
    pub backup: Option<PathBuf>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct BackupManifest {
    from_version: Option<String>,
    to_version: String,
    created_at: u64,
    /// Paths that did not exist before the update (deleted on rollback).
    created: Vec<String>,
    /// Paths copied into `files/` (restored on rollback).
    saved: Vec<String>,
    had_state: bool,
}

/// Turn the plan + choices into concrete filesystem operations.
pub fn ops(plan: &Plan) -> Vec<Op> {
    let mut deletes = Vec::new();
    let mut writes = Vec::new();
    for item in plan.items.iter().filter(|i| i.status != Status::Unchanged) {
        match (&item.detail, item.choice) {
            (_, Choice::Mine) => {}
            (Detail::Index(d), _) => {
                let unchanged_target = matches!((&d.old, &d.new), (Some(o), Some(n)) if o.path == n.path && o.hashes.same(&n.hashes));
                if let Some(o) = &d.old
                    && !unchanged_target
                {
                    deletes.push(o.path.clone());
                    deletes.push(format!("{}.disabled", o.path));
                }
                for r in &d.replaces {
                    deletes.push(r.clone());
                }
                if let Some(n) = &d.new {
                    let disabled = matches!(d.disk, Disk::Disabled(_));
                    let dest = if disabled {
                        format!("{}.disabled", n.path)
                    } else {
                        n.path.clone()
                    };
                    writes.push(Op::Download {
                        file: n.clone(),
                        dest,
                    });
                }
            }
            (Detail::Override(d), Choice::Merge) => {
                if let Some(m) = &d.merged {
                    writes.push(Op::Write {
                        dest: item.path.clone(),
                        data: m.clone().into_bytes(),
                    });
                }
            }
            (Detail::Override(d), _) => match &d.theirs {
                Some(t) => writes.push(Op::Write {
                    dest: item.path.clone(),
                    data: t.clone(),
                }),
                None => deletes.push(item.path.clone()),
            },
        }
    }
    let mut out: Vec<Op> = deletes
        .into_iter()
        .map(|path| Op::Delete { path })
        .collect();
    out.extend(writes);
    out
}

fn verify(file: &PackFile, data: &[u8]) -> Result<()> {
    file.hashes.verify(data)
}

fn staging_dir(root: &Path) -> PathBuf {
    meta_dir(root).join("staging")
}

/// Search the top level of `dirs` for a file with these hashes. `size` (when
/// non-zero) is used to skip hashing files that can't match.
pub fn find_local(dirs: &[PathBuf], hashes: &Hashes, size: u64) -> Option<(PathBuf, Vec<u8>)> {
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else { continue };
        for entry in rd.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() || (size > 0 && meta.len() != size) {
                continue;
            }
            if let Ok(data) = fs::read(entry.path())
                && hashes.verify(&data).is_ok()
            {
                return Some((entry.path(), data));
            }
        }
    }
    None
}

/// Where a blocked file may already be: the folder it goes to on the server
/// (e.g. the user dropped it into `mods/` by hand), then the `--blocked-dir`s.
fn local_dirs(root: &Path, file: &PackFile, extra: &[PathBuf]) -> Vec<PathBuf> {
    let parent = file.path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let mut dirs = vec![join(root, parent)];
    dirs.extend(extra.iter().cloned());
    dirs
}

fn is_staged(root: &Path, file: &PackFile) -> bool {
    fs::read(staging_dir(root).join(file.hashes.key()))
        .map(|d| verify(file, &d).is_ok())
        .unwrap_or(false)
}

/// Files the plan would install that can't be downloaded automatically and
/// weren't found on the server or in the plan's `blocked_dirs`.
pub fn missing_blocked(root: &Path, plan: &Plan) -> Vec<PackFile> {
    let mut seen = BTreeSet::new();
    ops(plan)
        .into_iter()
        .filter_map(|o| match o {
            Op::Download { file, .. } if file.is_blocked() => Some(file),
            _ => None,
        })
        .filter(|f| seen.insert(f.hashes.key().to_string()))
        .filter(|f| {
            !is_staged(root, f)
                && find_local(&local_dirs(root, f, &plan.blocked_dirs), &f.hashes, f.size).is_none()
        })
        .collect()
}

pub fn blocked_message(files: &[PackFile]) -> String {
    let mut s = format!(
        "{} file(s) can't be downloaded automatically (their authors disabled third-party \
         downloads).\nDownload them in a browser, then run again with --blocked-dir <folder> \
         (default: your Downloads folder):",
        files.len()
    );
    for f in files {
        s.push_str(&format!(
            "\n  {}  {}",
            f.path,
            f.page.as_deref().unwrap_or("(no download page known)")
        ));
    }
    s
}

/// Download (or reuse) all files, verifying hashes. Runs in parallel.
fn download_all(
    root: &Path,
    files: &[&PackFile],
    blocked_dirs: &[PathBuf],
    fetcher: &dyn Fetcher,
    progress: &(dyn Fn(Progress) + Sync),
) -> Result<()> {
    let dir = staging_dir(root);
    fs::create_dir_all(&dir)?;
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let errors = Mutex::new(Vec::new());
    let blocked = Mutex::new(Vec::new());
    let total = files.len();
    let threads = 8.min(total.max(1));
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(file) = files.get(i) else { break };
                    let target = dir.join(file.hashes.key());
                    let ok = is_staged(root, file);
                    if !ok && file.is_blocked() {
                        let dirs = local_dirs(root, file, blocked_dirs);
                        match find_local(&dirs, &file.hashes, file.size) {
                            Some((_, d)) => {
                                if let Err(e) = fs::write(&target, d) {
                                    errors.lock().unwrap().push(format!("{}: {e}", file.path));
                                }
                            }
                            None => blocked.lock().unwrap().push((*file).clone()),
                        }
                    } else if !ok {
                        let mut last = anyhow!("no download URLs");
                        let mut success = false;
                        for url in &file.urls {
                            let got = match crate::serverpack::read_zip_url(url) {
                                Some(r) => r,
                                None => fetcher.get(url),
                            };
                            match got.and_then(|d| verify(file, &d).map(|_| d)) {
                                Ok(d) => match fs::write(&target, d) {
                                    Ok(()) => {
                                        success = true;
                                        break;
                                    }
                                    Err(e) => last = e.into(),
                                },
                                Err(e) => last = e.context(url.clone()),
                            }
                        }
                        if !success {
                            errors
                                .lock()
                                .unwrap()
                                .push(format!("{}: {:#}", file.path, last));
                        }
                    }
                    let d = done.fetch_add(1, Ordering::SeqCst) + 1;
                    progress(Progress::Download {
                        done: d,
                        total,
                        name: file.path.clone(),
                    });
                }
            });
        }
    });
    let blocked = blocked.into_inner().unwrap();
    if !blocked.is_empty() {
        bail!("{}", blocked_message(&blocked));
    }
    let errors = errors.into_inner().unwrap();
    if !errors.is_empty() {
        bail!(
            "{} download(s) failed:\n{}",
            errors.len(),
            errors.join("\n")
        );
    }
    Ok(())
}

fn copy_into(src: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest.parent().unwrap())?;
    fs::copy(src, dest).with_context(|| format!("copying {}", src.display()))?;
    Ok(())
}

fn remove_empty_parents(root: &Path, rel: &str) {
    let mut p = join(root, rel);
    while p.pop() && p != root {
        if fs::remove_dir(&p).is_err() {
            break;
        }
    }
}

pub fn apply(
    root: &Path,
    plan: &Plan,
    fetcher: &dyn Fetcher,
    progress: &(dyn Fn(Progress) + Sync),
) -> Result<Report> {
    let ops = ops(plan);
    let mut report = Report::default();

    // 1. downloads
    let mut seen = BTreeSet::new();
    let downloads: Vec<&PackFile> = ops
        .iter()
        .filter_map(|o| match o {
            Op::Download { file, .. } if seen.insert(file.hashes.key().to_string()) => Some(file),
            _ => None,
        })
        .collect();
    progress(Progress::Step(format!(
        "Downloading {} file(s)",
        downloads.len()
    )));
    download_all(root, &downloads, &plan.blocked_dirs, fetcher, progress)?;

    // 2. backup
    progress(Progress::Step("Backing up files".into()));
    let ts = crate::util::now_unix();
    let mut backup = meta_dir(root).join("backups").join(ts.to_string());
    let mut n = 1;
    while backup.exists() {
        backup = meta_dir(root).join("backups").join(format!("{ts}-{n}"));
        n += 1;
    }
    fs::create_dir_all(&backup)?;
    let mut manifest = BackupManifest {
        from_version: plan.old_meta.as_ref().map(|m| m.version_id.clone()),
        to_version: plan.new_meta.version_id.clone(),
        created_at: ts,
        ..Default::default()
    };
    let mut touched = BTreeSet::new();
    for op in &ops {
        let p = match op {
            Op::Delete { path } => path,
            Op::Download { dest, .. } | Op::Write { dest, .. } => dest,
        };
        if !touched.insert(p.clone()) {
            continue;
        }
        let abs = join(root, p);
        if abs.is_file() {
            copy_into(&abs, &join(&backup.join("files"), p))?;
            manifest.saved.push(p.clone());
        } else if !matches!(op, Op::Delete { .. }) {
            manifest.created.push(p.clone());
        }
    }
    let state_file = state::state_path(root);
    if state_file.exists() {
        fs::copy(&state_file, backup.join("state.json"))?;
        manifest.had_state = true;
        let base = state::base_dir(root);
        if base.exists() {
            copy_dir(&base, &backup.join("base"))?;
        }
    }
    fs::write(
        backup.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    report.backup = Some(backup);

    // 3. mutate the server directory
    progress(Progress::Step("Applying changes".into()));
    for op in &ops {
        match op {
            Op::Delete { path } => {
                let abs = join(root, path);
                if abs.is_file() {
                    fs::remove_file(&abs).with_context(|| format!("removing {path}"))?;
                    remove_empty_parents(root, path);
                    report.removed += 1;
                }
            }
            Op::Download { file, dest } => {
                let abs = join(root, dest);
                fs::create_dir_all(abs.parent().unwrap())?;
                let staged = staging_dir(root).join(file.hashes.key());
                fs::copy(&staged, &abs).with_context(|| format!("installing {dest}"))?;
                report.downloaded += 1;
            }
            Op::Write { dest, data } => {
                let abs = join(root, dest);
                fs::create_dir_all(abs.parent().unwrap())?;
                fs::write(&abs, data).with_context(|| format!("writing {dest}"))?;
                report.written += 1;
            }
        }
    }

    // 4. state
    progress(Progress::Step("Saving state".into()));
    let (st, bases) = next_state(plan);
    state::write_bases(root, &bases)?;
    state::save(root, &st)?;
    let _ = fs::remove_dir_all(staging_dir(root));
    Ok(report)
}

fn copy_dir(src: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let to = dest.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

pub fn list_backups(root: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(meta_dir(root).join("backups"))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.join("manifest.json").exists())
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|p| {
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        let (a, b) = name.split_once('-').unwrap_or((&name, "0"));
        (a.parse::<u64>().unwrap_or(0), b.parse::<u64>().unwrap_or(0))
    });
    v
}

/// What `rollback` would undo, e.g. `2 -> 1`.
pub fn latest_backup_summary(root: &Path) -> Option<String> {
    let backup = list_backups(root).pop()?;
    let m: BackupManifest =
        serde_json::from_slice(&fs::read(backup.join("manifest.json")).ok()?).ok()?;
    Some(format!(
        "{} -> {}  ({} file(s) restored, {} removed)",
        m.to_version,
        m.from_version.as_deref().unwrap_or("(untracked)"),
        m.saved.len(),
        m.created.len()
    ))
}

/// Undo the most recent update. Returns a human readable summary.
pub fn rollback(root: &Path) -> Result<String> {
    let backup = list_backups(root)
        .pop()
        .context("no backups found in .pakumatic/backups")?;
    let manifest: BackupManifest =
        serde_json::from_slice(&fs::read(backup.join("manifest.json"))?)?;
    for p in &manifest.created {
        let abs = join(root, p);
        if abs.is_file() {
            fs::remove_file(&abs)?;
            remove_empty_parents(root, p);
        }
    }
    for p in &manifest.saved {
        copy_into(&join(&backup.join("files"), p), &join(root, p))?;
    }
    let base = state::base_dir(root);
    if base.exists() {
        fs::remove_dir_all(&base)?;
    }
    if manifest.had_state {
        fs::copy(backup.join("state.json"), state::state_path(root))?;
        if backup.join("base").exists() {
            copy_dir(&backup.join("base"), &base)?;
        }
    } else {
        let _ = fs::remove_file(state::state_path(root));
    }
    fs::remove_dir_all(&backup)?;
    Ok(format!(
        "Rolled back {} -> {}: removed {} file(s), restored {} file(s).",
        manifest.to_version,
        manifest.from_version.as_deref().unwrap_or("(untracked)"),
        manifest.created.len(),
        manifest.saved.len()
    ))
}
