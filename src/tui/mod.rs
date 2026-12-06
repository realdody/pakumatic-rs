//! Interactive terminal UI (meant to be used over SSH, so no GUI).
//!
//! `pakumatic` with no command opens the home screen: the server's install
//! record, and everything the CLI can do: update (from the recorded
//! project, a search on Modrinth/CurseForge, a file or URL), adopt,
//! rollback, fetching the CurseForge key, and settings. An update goes
//! version picker -> plan review (per-file choices, diffs) -> [blocked
//! downloads] -> confirm -> apply progress -> summary -> back home.
//!
//! Slow work (network, hashing, applying) runs on a background thread and
//! reports back over a channel.

mod home;
mod input;
mod plan_view;
#[cfg(test)]
mod tests;
mod widgets;

use crate::apply::{self, Progress, Report};
use crate::mrpack::{Pack, PackFile};
use crate::net::Http;
use crate::plan::{Choice, Plan};
use crate::session::{self, Loaded, Options, PackVersion, SearchHit, Source};
use crate::state::{Provider, State};
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use home::Home;
use input::{InputResult, TextInput};
use plan_view::Filter;
use ratatui::prelude::*;
use ratatui::widgets::*;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;
use widgets::*;

/// What the chosen pack version is for.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Purpose {
    /// Update the server to it.
    Update,
    /// Record it as what's installed now, without changing files.
    Adopt,
}

enum Msg {
    Versions(Result<Vec<PackVersion>>, Purpose),
    Search(Result<Vec<SearchHit>>, Purpose),
    Prepared(Result<Box<Plan>>),
    Progress(Progress),
    Applied(Result<Report>),
    Adopted(Result<String>),
    Key(Result<(String, PathBuf)>),
}

/// What a text input is asking for.
enum Ask {
    ServerDir,
    BlockedDir,
    Search(Provider, Purpose),
    Source(Purpose),
}

enum Screen {
    Home,
    /// Where should the pack come from?
    SourceMenu {
        purpose: Purpose,
        state: ListState,
    },
    Input(TextInput<Ask>),
    Search {
        hits: Vec<SearchHit>,
        state: ListState,
        purpose: Purpose,
    },
    Loading(String),
    Versions {
        versions: Vec<PackVersion>,
        state: ListState,
        purpose: Purpose,
    },
    Plan,
    /// Files that must be downloaded by hand before applying.
    Blocked(Vec<PackFile>),
    Detail {
        scroll: u16,
    },
    Confirm,
    ConfirmRollback(String),
    Applying {
        step: String,
        done: usize,
        total: usize,
        current: String,
    },
    Done(Vec<Line<'static>>),
    Message {
        title: String,
        text: String,
        error: bool,
    },
}

struct App {
    root: PathBuf,
    fetcher: Arc<Http>,
    /// `--base`: the installed version, for a first update without a record.
    base: Option<Pack>,
    opts: Options,
    home: Home,
    screen: Screen,
    plan: Option<Plan>,
    table: TableState,
    filter: Filter,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    quit: bool,
}

/// Where the TUI starts.
pub enum Start {
    Home,
    /// `pakumatic update`: go straight to this pack (version picker if no
    /// version is given).
    Update(Source),
}

impl App {
    fn new(root: PathBuf, base: Option<Pack>, opts: Options) -> Result<App> {
        let (tx, rx) = channel();
        let mut app = App {
            root,
            fetcher: Arc::new(Http::new()?),
            base,
            opts,
            home: Home::default(),
            screen: Screen::Home,
            plan: None,
            table: TableState::default(),
            filter: Filter::Actionable,
            tx,
            rx,
            quit: false,
        };
        app.go_home();
        Ok(app)
    }
}

pub fn run(root: PathBuf, start: Start, base: Option<Pack>, opts: Options) -> Result<()> {
    let mut app = App::new(root, base, opts)?;
    if let Start::Update(source) = start {
        app.open_source(source, Purpose::Update);
    }

    let mut terminal = ratatui::init();
    // Pasted paths/URLs arrive as one event instead of a burst of keys.
    let _ = crossterm::execute!(std::io::stdout(), event::EnableBracketedPaste);
    let res = (|| -> Result<()> {
        while !app.quit {
            terminal.draw(|f| app.draw(f))?;
            while let Ok(msg) = app.rx.try_recv() {
                app.on_msg(msg);
            }
            if event::poll(Duration::from_millis(80))? {
                match event::read()? {
                    Event::Key(k) if k.kind == KeyEventKind::Press => app.on_key(k),
                    Event::Paste(s) => {
                        if let Screen::Input(i) = &mut app.screen {
                            i.insert_str(&s);
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    })();
    let _ = crossterm::execute!(std::io::stdout(), event::DisableBracketedPaste);
    ratatui::restore();
    res
}

impl App {
    fn record(&self) -> Option<&State> {
        self.home.record.as_ref().ok().and_then(|r| r.as_ref())
    }

    fn message(&mut self, title: &str, text: impl Into<String>, error: bool) {
        self.screen = Screen::Message {
            title: title.into(),
            text: text.into(),
            error,
        };
    }

    fn input(&mut self, title: &str, hint: &str, value: &str, paths: bool, ask: Ask) {
        self.screen = Screen::Input(TextInput::new(title, hint, value, paths, ask));
    }

    /// Continue with a pack source: list its versions when none is given,
    /// else load it.
    fn open_source(&mut self, source: Source, purpose: Purpose) {
        match source {
            Source::Modrinth {
                project,
                version: None,
            } => self.fetch_versions(Provider::Modrinth, project, purpose),
            Source::CurseForge {
                project,
                file: None,
            } => self.fetch_versions(Provider::CurseForge, project, purpose),
            other => {
                let dirs = self.opts.blocked_dirs.clone();
                self.use_pack(purpose, move |f| session::load(f, &other, &dirs));
            }
        }
    }

    fn fetch_versions(&mut self, provider: Provider, project: String, purpose: Purpose) {
        self.screen = Screen::Loading(format!(
            "Fetching versions of {project} from {}...",
            provider.label()
        ));
        let (f, tx) = (self.fetcher.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let res = session::list_versions(f.as_ref(), provider, &project);
            let _ = tx.send(Msg::Versions(res, purpose));
        });
    }

    fn search(&mut self, provider: Provider, query: String, purpose: Purpose) {
        self.screen = Screen::Loading(format!("Searching {} for \"{query}\"...", provider.label()));
        let (f, tx) = (self.fetcher.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let res = session::search(f.as_ref(), provider, &query);
            let _ = tx.send(Msg::Search(res, purpose));
        });
    }

    /// Load a pack, then plan an update to it or adopt it.
    fn use_pack(
        &mut self,
        purpose: Purpose,
        load: impl FnOnce(&Http) -> Result<Loaded> + Send + 'static,
    ) {
        let (f, tx, root, base, opts) = (
            self.fetcher.clone(),
            self.tx.clone(),
            self.root.clone(),
            self.base.clone(),
            self.opts.clone(),
        );
        match purpose {
            Purpose::Update => {
                self.screen =
                    Screen::Loading("Downloading pack and comparing with the server...".into());
                std::thread::spawn(move || {
                    let res = load(f.as_ref()).and_then(|loaded| {
                        session::prepare(&root, f.as_ref(), loaded, base, &opts)
                    });
                    let _ = tx.send(Msg::Prepared(res.map(Box::new)));
                });
            }
            Purpose::Adopt => {
                self.screen = Screen::Loading("Downloading pack and recording it...".into());
                std::thread::spawn(move || {
                    let res = load(f.as_ref()).and_then(|loaded| {
                        let warnings: Vec<String> = loaded
                            .warnings
                            .iter()
                            .map(|w| {
                                format!(
                                    "
⚠ {w}"
                                )
                            })
                            .collect();
                        // Chosen from the menu, so replacing a record is intended.
                        session::adopt(&root, loaded, true).map(|s| s + &warnings.concat())
                    });
                    let _ = tx.send(Msg::Adopted(res));
                });
            }
        }
    }

    fn start_apply(&mut self) {
        let Some(plan) = self.plan.clone() else {
            return;
        };
        self.screen = Screen::Applying {
            step: "Starting".into(),
            done: 0,
            total: 0,
            current: String::new(),
        };
        let (f, tx, root) = (self.fetcher.clone(), self.tx.clone(), self.root.clone());
        std::thread::spawn(move || {
            let ptx = std::sync::Mutex::new(tx.clone());
            let res = apply::apply(&root, &plan, f.as_ref(), &|p| {
                let _ = ptx.lock().unwrap().send(Msg::Progress(p));
            });
            let _ = tx.send(Msg::Applied(res));
        });
    }

    fn fetch_key(&mut self) {
        self.screen = Screen::Loading("Fetching the CurseForge API key (~82 KiB)...".into());
        let (f, tx) = (self.fetcher.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let res = (|| {
                let off = crate::flame_key::Offsets::default().with_env()?;
                let key = crate::flame_key::fetch(f.as_ref(), &off)?;
                let path = crate::flame_key::store(&key)?;
                Ok((key, path))
            })();
            let _ = tx.send(Msg::Key(res));
        });
    }

    fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Versions(Ok(versions), _) if versions.is_empty() => {
                self.message("No versions", "This project has no modpack versions.", true)
            }
            Msg::Versions(Ok(versions), purpose) => {
                let installed = self.record().and_then(|r| r.pack.provider_version.clone());
                let mut state = ListState::default();
                let at = installed
                    .and_then(|id| versions.iter().position(|v| v.id() == id))
                    .filter(|_| purpose == Purpose::Adopt)
                    .unwrap_or(0);
                state.select(Some(at));
                self.screen = Screen::Versions {
                    versions,
                    state,
                    purpose,
                };
            }
            Msg::Search(Ok(hits), _) if hits.is_empty() => {
                self.message("Search", "No modpacks found.", true)
            }
            Msg::Search(Ok(hits), purpose) => {
                let mut state = ListState::default();
                state.select(Some(0));
                self.screen = Screen::Search {
                    hits,
                    state,
                    purpose,
                };
            }
            Msg::Prepared(Ok(plan)) => {
                self.plan = Some(*plan);
                self.table.select(Some(0));
                self.filter = Filter::Actionable;
                self.screen = Screen::Plan;
            }
            Msg::Adopted(Ok(s)) => {
                self.refresh();
                self.message("Adopted", s, false)
            }
            Msg::Key(Ok((key, path))) => {
                self.fetcher.set_cf_key(key.clone());
                self.refresh();
                self.message(
                    "CurseForge API key",
                    format!(
                        "Got the key ({} characters), cached to\n{}",
                        key.len(),
                        path.display()
                    ),
                    false,
                )
            }
            Msg::Versions(Err(e), _)
            | Msg::Search(Err(e), _)
            | Msg::Prepared(Err(e))
            | Msg::Applied(Err(e))
            | Msg::Adopted(Err(e)) => self.message("Error", format!("{e:#}"), true),
            Msg::Key(Err(e)) => self.message(
                "Error",
                format!(
                    "{e:#}\n\nThe key offsets go stale when the CurseForge app updates; \
                     see the README section \"CurseForge API key\"."
                ),
                true,
            ),
            Msg::Progress(p) => {
                if let Screen::Applying {
                    step,
                    done,
                    total,
                    current,
                } = &mut self.screen
                {
                    match p {
                        Progress::Step(s) => *step = s,
                        Progress::Download {
                            done: d,
                            total: t,
                            name,
                        } => {
                            *done = d;
                            *current = name;
                            *total = t;
                        }
                    }
                }
            }
            Msg::Applied(Ok(report)) => {
                self.screen = Screen::Done(self.summary(&report));
                self.refresh();
            }
        }
    }

    fn on_key(&mut self, k: KeyEvent) {
        if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
            if !matches!(self.screen, Screen::Applying { .. }) {
                self.quit = true;
            }
            return;
        }
        let back = matches!(k.code, KeyCode::Esc | KeyCode::Char('q'));
        match &mut self.screen {
            Screen::Loading(_) | Screen::Applying { .. } => {}
            Screen::Home => self.on_home_key(k),
            Screen::SourceMenu { purpose, state } => {
                let purpose = *purpose;
                match k.code {
                    _ if back => self.go_home(),
                    KeyCode::Down | KeyCode::Char('j') => move_list(state, 3, 1),
                    KeyCode::Up | KeyCode::Char('k') => move_list(state, 3, -1),
                    KeyCode::Enter => {
                        let sel = state.selected().unwrap_or(0);
                        self.source_menu_select(sel, purpose)
                    }
                    _ => {}
                }
            }
            Screen::Input(i) => match i.on_key(k) {
                InputResult::None => {}
                InputResult::Cancel => self.go_home(),
                InputResult::Submit => self.submit_input(),
            },
            Screen::Search {
                hits,
                state,
                purpose,
            } => match k.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    let purpose = *purpose;
                    self.open_source_menu(purpose)
                }
                KeyCode::Down | KeyCode::Char('j') => move_list(state, hits.len(), 1),
                KeyCode::Up | KeyCode::Char('k') => move_list(state, hits.len(), -1),
                KeyCode::PageDown => move_list(state, hits.len(), 10),
                KeyCode::PageUp => move_list(state, hits.len(), -10),
                KeyCode::Enter => {
                    if let Some(h) = state.selected().and_then(|i| hits.get(i)).cloned() {
                        let purpose = *purpose;
                        self.fetch_versions(h.provider, h.id, purpose);
                    }
                }
                _ => {}
            },
            Screen::Message { .. } | Screen::Done(_) => {
                if back || k.code == KeyCode::Enter {
                    self.go_home();
                }
            }
            Screen::Versions {
                versions,
                state,
                purpose,
            } => match k.code {
                _ if back => self.go_home(),
                KeyCode::Down | KeyCode::Char('j') => move_list(state, versions.len(), 1),
                KeyCode::Up | KeyCode::Char('k') => move_list(state, versions.len(), -1),
                KeyCode::PageDown => move_list(state, versions.len(), 10),
                KeyCode::PageUp => move_list(state, versions.len(), -10),
                KeyCode::Enter => {
                    if let Some(v) = state.selected().and_then(|i| versions.get(i)).cloned() {
                        let purpose = *purpose;
                        let dirs = self.opts.blocked_dirs.clone();
                        self.use_pack(purpose, move |f| session::load_version(f, &v, &dirs));
                    }
                }
                _ => {}
            },
            Screen::Plan => {
                let n = self.visible().len();
                match k.code {
                    _ if back => self.go_home(),
                    KeyCode::Down | KeyCode::Char('j') => move_table(&mut self.table, n, 1),
                    KeyCode::Up | KeyCode::Char('k') => move_table(&mut self.table, n, -1),
                    KeyCode::PageDown => move_table(&mut self.table, n, 15),
                    KeyCode::PageUp => move_table(&mut self.table, n, -15),
                    KeyCode::Home | KeyCode::Char('g') => self.table.select(Some(0)),
                    KeyCode::End | KeyCode::Char('G') => {
                        self.table.select(Some(n.saturating_sub(1)))
                    }
                    KeyCode::Char(' ') | KeyCode::Tab | KeyCode::Right | KeyCode::Left => {
                        if let Some(i) = self.selected_item() {
                            i.cycle_choice();
                        }
                    }
                    KeyCode::Char('p') => self.set_all_attention(Choice::Pack),
                    KeyCode::Char('m') => self.set_all_attention(Choice::Mine),
                    KeyCode::Char('f') => {
                        self.filter = self.filter.next();
                        self.table.select(Some(0));
                    }
                    KeyCode::Enter | KeyCode::Char('d') if n > 0 => {
                        self.screen = Screen::Detail { scroll: 0 }
                    }
                    KeyCode::Char('u') | KeyCode::Char('a') => self.check_blocked(),
                    _ => {}
                }
            }
            Screen::Blocked(_) => match k.code {
                KeyCode::Char('r') | KeyCode::Enter => self.check_blocked(),
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Backspace => {
                    self.screen = Screen::Plan
                }
                _ => {}
            },
            Screen::Detail { scroll } => match k.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter | KeyCode::Backspace => {
                    self.screen = Screen::Plan
                }
                KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_add(1),
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::PageDown => *scroll = scroll.saturating_add(20),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(20),
                KeyCode::Char(' ') | KeyCode::Tab | KeyCode::Right | KeyCode::Left => {
                    if let Some(i) = self.selected_item() {
                        i.cycle_choice();
                    }
                }
                _ => {}
            },
            Screen::Confirm => match k.code {
                KeyCode::Char('y') | KeyCode::Enter => self.start_apply(),
                _ => self.screen = Screen::Plan,
            },
            Screen::ConfirmRollback(_) => match k.code {
                KeyCode::Char('y') => {
                    let res = apply::rollback(&self.root);
                    self.refresh();
                    match res {
                        Ok(s) => self.message("Rolled back", s, false),
                        Err(e) => self.message("Error", format!("{e:#}"), true),
                    }
                }
                _ => self.go_home(),
            },
        }
    }

    // ------------------------------------------------------------------ draw

    fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        match &self.screen {
            Screen::Home => self.draw_home(f, area),
            Screen::SourceMenu { .. } => {
                self.draw_home(f, area);
                self.draw_source_menu(f, area);
            }
            Screen::Input(_) => {
                self.draw_home(f, area);
                if let Screen::Input(i) = &self.screen {
                    i.draw(f, area);
                }
            }
            Screen::Search { .. } => self.draw_search(f, area),
            Screen::Loading(msg) => {
                let spin = ["|", "/", "-", "\\"][(crate::util::now_unix() % 4) as usize];
                center_msg(f, area, "pakumatic", &format!("{spin} {msg}"), Color::Cyan);
            }
            Screen::Message { title, text, error } => {
                let color = if *error { Color::Red } else { Color::Green };
                let (title, text) = (title.clone(), text.clone());
                self.draw_home(f, area);
                center_msg(
                    f,
                    area,
                    &title,
                    &format!("{text}\n\nPress enter to continue."),
                    color,
                );
            }
            Screen::ConfirmRollback(summary) => {
                let summary = summary.clone();
                self.draw_home(f, area);
                center_msg(
                    f,
                    area,
                    "Roll back",
                    &format!(
                        "Undo the most recent update?\n\n{summary}\n\n\
                         Files are restored from .pakumatic/backups/. Stop the server first.\n\n\
                         Roll back now? [y/N]"
                    ),
                    Color::Yellow,
                );
            }
            Screen::Versions { .. } => self.draw_versions(f, area),
            Screen::Plan => self.draw_plan(f, area),
            Screen::Detail { scroll } => {
                let scroll = *scroll;
                self.draw_plan(f, area);
                self.draw_detail(f, area, scroll);
            }
            Screen::Confirm => {
                self.draw_plan(f, area);
                self.draw_confirm(f, area);
            }
            Screen::Blocked(missing) => {
                let missing = missing.clone();
                self.draw_plan(f, area);
                self.draw_blocked(f, area, &missing);
            }
            Screen::Applying {
                step,
                done,
                total,
                current,
            } => {
                let block = Block::bordered().title(" Updating server ");
                let inner = popup(area, 70, 7);
                f.render_widget(Clear, inner);
                let ratio = if *total == 0 {
                    0.0
                } else {
                    *done as f64 / *total as f64
                };
                let rows = Layout::vertical([
                    Constraint::Length(1),
                    Constraint::Length(1),
                    Constraint::Length(1),
                ])
                .margin(1)
                .split(block.inner(inner));
                f.render_widget(block, inner);
                f.render_widget(Paragraph::new(step.as_str()), rows[0]);
                f.render_widget(
                    Paragraph::new(current.as_str()).style(Style::new().fg(Color::DarkGray)),
                    rows[1],
                );
                f.render_widget(
                    Gauge::default()
                        .gauge_style(Style::new().fg(Color::Green))
                        .ratio(ratio.min(1.0))
                        .label(format!("{done}/{total} files")),
                    rows[2],
                );
            }
            Screen::Done(lines) => {
                let p = Paragraph::new(lines.clone())
                    .wrap(Wrap { trim: false })
                    .block(
                        Block::bordered()
                            .title(" Update complete ")
                            .border_style(Style::new().fg(Color::Green)),
                    );
                f.render_widget(p, area);
            }
        }
    }
}
