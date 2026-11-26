//! pakumatic – update Minecraft modpack servers without losing your changes.

mod apply;
mod flame_key;
mod mrpack;
mod net;
mod plan;
mod session;
mod state;
mod tui;
mod util;

#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    version,
    about = "Update Minecraft modpack servers while keeping your mod and config changes"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Update a server directory to a new modpack version (interactive TUI)
    Update {
        /// Server directory
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// New pack: path/URL to an .mrpack, or `modrinth:<project>[@<version>]`.
        /// Defaults to the Modrinth project recorded for this server.
        #[arg(short, long)]
        pack: Option<String>,
        /// First run only: the pack version currently installed on the server
        /// (same formats as --pack). Enables exact detection of your changes.
        #[arg(short, long)]
        base: Option<String>,
        /// Non-interactive: apply the default choice for everything
        #[arg(short, long)]
        yes: bool,
        /// Print the plan and exit without changing anything
        #[arg(long)]
        dry_run: bool,
        /// Don't ask Modrinth which project manually added jars belong to
        #[arg(long)]
        no_lookup: bool,
    },
    /// Record the current server as an install of a pack without changing files
    Adopt {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// The pack version that is installed (path/URL/modrinth:<project>@<version>)
        #[arg(short, long)]
        pack: String,
    },
    /// Show what pack version is installed
    Status {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
    /// Undo the most recent update using its backup
    Rollback {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
    /// Fetch the official CurseForge (Flame) API key from the CurseForge app
    /// and cache it, so CurseForge packs can be resolved. See `flame_key.rs`.
    FlameKey {
        /// Fetch again even if a key is already cached
        #[arg(long)]
        refresh: bool,
        /// Print the key to stdout (otherwise only its length is shown)
        #[arg(long)]
        show: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Update {
            dir,
            pack,
            base,
            yes,
            dry_run,
            no_lookup,
        } => {
            ensure_dir(&dir)?;
            let fetcher = net::Http::new()?;
            let st = state::load(&dir)?;
            let source = match (pack, st.as_ref().and_then(|s| s.pack.project.clone())) {
                (Some(p), _) => session::Source::parse(&p),
                (None, Some(project)) => session::Source::Modrinth {
                    project,
                    version: None,
                },
                (None, None) => bail!(
                    "no pack given and this server has no recorded Modrinth project; use --pack <file|url|modrinth:project>"
                ),
            };
            let base_pack = match (&st, base) {
                (None, Some(b)) => Some(session::load(&fetcher, &session::Source::parse(&b))?.pack),
                (Some(_), Some(_)) => {
                    eprintln!("note: --base ignored, server already has an install record");
                    None
                }
                _ => None,
            };
            if yes || dry_run {
                run_headless(&dir, &fetcher, &source, base_pack, !no_lookup, dry_run)
            } else {
                tui::run(dir, source, base_pack, !no_lookup)
            }
        }
        Cmd::Adopt { dir, pack } => {
            ensure_dir(&dir)?;
            if state::load(&dir)?.is_some() {
                bail!("{} already has an install record", dir.display());
            }
            let fetcher = net::Http::new()?;
            let loaded = session::load(&fetcher, &session::Source::parse(&pack))?;
            let (mut st, bases) = state::from_pack(&loaded.pack);
            st.pack = loaded.meta;
            state::write_bases(&dir, &bases)?;
            state::save(&dir, &st)?;
            println!(
                "Recorded {} {} as installed in {}",
                st.pack.name,
                st.pack.version_id,
                dir.display()
            );
            Ok(())
        }
        Cmd::Status { dir } => {
            match state::load(&dir)? {
                None => println!("No pakumatic install record in {}", dir.display()),
                Some(s) => {
                    println!("{} {}", s.pack.name, s.pack.version_id);
                    if let Some(p) = &s.pack.project {
                        println!("Modrinth project: {p}");
                    }
                    for (k, v) in &s.dependencies {
                        println!("  {k}: {v}");
                    }
                    println!(
                        "{} pack files, {} overrides tracked",
                        s.files.len(),
                        s.overrides.len()
                    );
                    println!("{} backup(s) available", apply::list_backups(&dir).len());
                }
            }
            Ok(())
        }
        Cmd::Rollback { dir } => {
            println!("{}", apply::rollback(&dir)?);
            Ok(())
        }
        Cmd::FlameKey { refresh, show } => {
            if let Some(key) = flame_key::cached()?.filter(|_| !refresh) {
                report_key(&key, show, "already cached");
                return Ok(());
            }
            let fetcher = net::Http::new()?;
            let offsets = flame_key::Offsets::default().with_env()?;
            println!(
                "Fetching CurseForge core API key (downloads ~{} KiB)...",
                offsets.block_size / 1024
            );
            let key = flame_key::fetch(&fetcher, &offsets)?;
            let path = flame_key::store(&key)?;
            report_key(&key, show, &format!("cached to {}", path.display()));
            Ok(())
        }
    }
}

fn report_key(key: &str, show: bool, note: &str) {
    if show {
        println!("{key}");
    } else {
        println!(
            "Got CurseForge API key ({} chars, {note}). Pass --show to print it.",
            key.len()
        );
    }
}

fn ensure_dir(dir: &std::path::Path) -> Result<()> {
    if !dir.is_dir() {
        bail!("{} is not a directory", dir.display());
    }
    Ok(())
}

fn run_headless(
    dir: &std::path::Path,
    fetcher: &net::Http,
    source: &session::Source,
    base: Option<mrpack::Pack>,
    lookup: bool,
    dry_run: bool,
) -> Result<()> {
    let loaded = session::load(fetcher, source).context("loading pack")?;
    let plan = &session::prepare(dir, fetcher, loaded, base, lookup)?;
    let from = plan
        .old_meta
        .as_ref()
        .map(|m| m.version_id.as_str())
        .unwrap_or("(untracked)");
    println!(
        "{}: {} -> {}",
        plan.new_meta.name, from, plan.new_meta.version_id
    );
    for w in &plan.warnings {
        println!("warning: {w}");
    }
    for item in plan.items.iter().filter(|i| i.is_actionable()) {
        let note = if item.note.is_empty() {
            String::new()
        } else {
            format!("  ({})", item.note)
        };
        println!(
            "{:<8} {:<6} {:<50} -> {}{}",
            item.status.label(),
            item.kind.label(),
            item.path,
            item.choice.label(),
            note
        );
    }
    let hints = session::loader_hints(plan);
    if !hints.is_empty() {
        println!("\nVersion changes:");
        for h in &hints {
            println!("{h}");
        }
    }
    if dry_run {
        println!("\n(dry run, nothing changed)");
        return Ok(());
    }
    let report = apply::apply(dir, plan, fetcher, &|p| {
        if let apply::Progress::Step(s) = p {
            println!("{s}...");
        }
    })?;
    println!(
        "Done: {} installed, {} written, {} removed. Backup: {}",
        report.downloaded,
        report.written,
        report.removed,
        report
            .backup
            .map(|b| b.display().to_string())
            .unwrap_or_default()
    );
    Ok(())
}
