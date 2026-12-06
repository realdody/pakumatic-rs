//! pakumatic – update Minecraft modpack servers without losing your changes.

mod apply;
mod curseforge;
mod flame_key;
mod mrpack;
mod net;
mod plan;
mod serverpack;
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
    about = "Update Minecraft modpack servers while keeping your mod and config changes",
    long_about = "Update Minecraft modpack servers while keeping your mod and config changes.\n\n\
                  Run `pakumatic [DIR]` without a command for the interactive TUI, which does \
                  everything the commands below do.",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Server directory to open in the interactive TUI
    #[arg(default_value = ".")]
    dir: PathBuf,
    /// Don't ask Modrinth/CurseForge which project manually added jars belong to
    #[arg(long)]
    no_lookup: bool,
    /// Folder to search for files whose authors disabled third-party
    /// downloads (repeatable). Default: your Downloads folder.
    #[arg(long = "blocked-dir", value_name = "DIR")]
    blocked_dirs: Vec<PathBuf>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Update a server directory to a new modpack version (opens the TUI
    /// unless --yes/--dry-run)
    Update {
        /// Server directory
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// New pack: path/URL to an .mrpack or CurseForge .zip,
        /// `modrinth:<project>[@<version>]` or `curseforge:<projectID|slug>[@<fileID>]`.
        /// Defaults to the project recorded for this server.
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
        /// Don't ask Modrinth/CurseForge which project manually added jars belong to
        #[arg(long)]
        no_lookup: bool,
        /// Folder to search for CurseForge files whose authors disabled
        /// third-party downloads (download them there in a browser).
        /// Repeatable. Default: your Downloads folder.
        #[arg(long = "blocked-dir", value_name = "DIR")]
        blocked_dirs: Vec<PathBuf>,
    },
    /// Record the current server as an install of a pack without changing files
    Adopt {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// The pack version that is installed
        /// (path/URL/modrinth:<project>@<version>/curseforge:<project>@<fileID>)
        #[arg(short, long)]
        pack: String,
        /// Folder to search if the CurseForge pack zip itself is blocked
        #[arg(long = "blocked-dir", value_name = "DIR")]
        blocked_dirs: Vec<PathBuf>,
        /// Replace an existing install record (e.g. adopted from the wrong pack)
        #[arg(long)]
        force: bool,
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
    let Some(cmd) = cli.cmd else {
        let opts = session::Options {
            lookup: !cli.no_lookup,
            blocked_dirs: blocked_dirs_or_default(cli.blocked_dirs),
        };
        return tui::run(cli.dir, tui::Start::Home, None, opts);
    };
    match cmd {
        Cmd::Update {
            dir,
            pack,
            base,
            yes,
            dry_run,
            no_lookup,
            blocked_dirs,
        } => {
            ensure_dir(&dir)?;
            let fetcher = net::Http::new()?;
            let st = state::load(&dir)?;
            let opts = session::Options {
                lookup: !no_lookup,
                blocked_dirs: blocked_dirs_or_default(blocked_dirs),
            };
            let recorded = st
                .as_ref()
                .and_then(|s| s.pack.project.clone().map(|p| (s.pack.provider, p)));
            let source = match (pack, recorded) {
                (Some(p), _) => Some(session::Source::parse(&p)),
                (None, Some((provider, project))) => {
                    Some(session::Source::for_project(provider, project))
                }
                (None, None) => None,
            };
            let base_pack = match (&st, base) {
                (None, Some(b)) => Some(
                    session::load(&fetcher, &session::Source::parse(&b), &opts.blocked_dirs)?.pack,
                ),
                (Some(_), Some(_)) => {
                    eprintln!("note: --base ignored, server already has an install record");
                    None
                }
                _ => None,
            };
            match source {
                Some(s) if yes || dry_run => {
                    run_headless(&dir, &fetcher, &s, base_pack, &opts, dry_run)
                }
                None if yes || dry_run => bail!(
                    "no pack given and this server has no recorded project; use --pack <file|url|modrinth:project|curseforge:project>"
                ),
                // Without a pack, the home screen lets the user pick one.
                Some(s) => tui::run(dir, tui::Start::Update(s), base_pack, opts),
                None => tui::run(dir, tui::Start::Home, base_pack, opts),
            }
        }
        Cmd::Adopt {
            dir,
            pack,
            blocked_dirs,
            force,
        } => {
            ensure_dir(&dir)?;
            if !force && state::load(&dir)?.is_some() {
                bail!(
                    "{} already has an install record (use --force to replace it)",
                    dir.display()
                );
            }
            let fetcher = net::Http::new()?;
            let loaded = session::load(
                &fetcher,
                &session::Source::parse(&pack),
                &blocked_dirs_or_default(blocked_dirs),
            )?;
            for w in &loaded.warnings {
                eprintln!("warning: {w}");
            }
            println!("{}", session::adopt(&dir, loaded, force)?);
            Ok(())
        }
        Cmd::Status { dir } => {
            match state::load(&dir)? {
                None => println!("No pakumatic install record in {}", dir.display()),
                Some(s) => {
                    println!("{} {}", s.pack.name, s.pack.version_id);
                    if let Some(p) = &s.pack.project {
                        println!("{} project: {p}", s.pack.provider.label());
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

fn blocked_dirs_or_default(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    if dirs.is_empty() {
        session::default_blocked_dirs()
    } else {
        dirs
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
    opts: &session::Options,
    dry_run: bool,
) -> Result<()> {
    let loaded = session::load(fetcher, source, &opts.blocked_dirs).context("loading pack")?;
    let plan = &session::prepare(dir, fetcher, loaded, base, opts)?;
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
    let missing = apply::missing_blocked(dir, plan);
    if !missing.is_empty() {
        println!("\n{}", apply::blocked_message(&missing));
    }
    if dry_run {
        println!("\n(dry run, nothing changed)");
        return Ok(());
    }
    if !missing.is_empty() {
        bail!(
            "nothing changed: {} file(s) must be downloaded by hand first",
            missing.len()
        );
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
