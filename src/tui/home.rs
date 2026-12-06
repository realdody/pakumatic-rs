//! The home screen: what's installed in the server directory, and a menu of
//! everything pakumatic can do. Also the "where does the pack come from"
//! menu, project search results and the text inputs they lead to.

use super::input::expand_path;
use super::widgets::*;
use super::{App, Ask, Purpose, Screen};
use crate::apply;
use crate::session::Source;
use crate::state::{self, Provider, State};
use crate::util::now_unix;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::prelude::*;
use ratatui::widgets::*;

/// What the home screen shows about the server directory.
pub(super) struct Home {
    /// The install record; `Err` if it can't be read.
    pub record: Result<Option<State>, String>,
    pub dir_ok: bool,
    pub backups: usize,
    pub rollback: Option<String>,
    pub has_key: bool,
    pub menu: ListState,
    /// The entry last chosen, to put the cursor back on it.
    last: Option<Item>,
}

impl Default for Home {
    fn default() -> Self {
        Home {
            record: Ok(None),
            dir_ok: false,
            backups: 0,
            rollback: None,
            has_key: false,
            menu: ListState::default().with_selected(Some(0)),
            last: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Item {
    UpdateRecorded,
    UpdateFrom,
    Adopt,
    Rollback,
    ServerDir,
    Lookup,
    BlockedDir,
    FlameKey,
    Quit,
}

const SOURCES: [&str; 3] = [
    "Search Modrinth",
    "Search CurseForge",
    "Enter a project ID, file path or URL",
];

impl App {
    /// Re-read the server directory's state.
    pub(super) fn refresh(&mut self) {
        let h = &mut self.home;
        h.dir_ok = self.root.is_dir();
        h.record = state::load(&self.root).map_err(|e| format!("{e:#}"));
        h.backups = apply::list_backups(&self.root).len();
        h.rollback = apply::latest_backup_summary(&self.root);
        h.has_key = crate::net::Fetcher::has_cf_key(self.fetcher.as_ref());
    }

    pub(super) fn go_home(&mut self) {
        // Keep the cursor on the same entry if it's still there (the menu
        // changes, e.g. "Adopt" goes away once adopted), else go to the top.
        let before = self.home.last;
        self.plan = None;
        self.refresh();
        self.screen = Screen::Home;
        let at = before
            .filter(|b| !matches!(b, Item::Adopt | Item::UpdateFrom | Item::Rollback))
            .and_then(|b| self.home_items().iter().position(|i| *i == b))
            .unwrap_or(0);
        self.home.menu.select(Some(at));
    }

    fn home_items(&self) -> Vec<Item> {
        let mut v = Vec::new();
        if self.home.dir_ok {
            let rec = self.record();
            if rec.is_some_and(|r| r.pack.project.is_some()) {
                v.push(Item::UpdateRecorded);
            }
            v.push(Item::UpdateFrom);
            if rec.is_none() {
                v.push(Item::Adopt);
            }
            if self.home.backups > 0 {
                v.push(Item::Rollback);
            }
            if rec.is_some() {
                // Re-adopting fixes a record made from the wrong pack/version.
                v.push(Item::Adopt);
            }
        }
        v.extend([
            Item::ServerDir,
            Item::Lookup,
            Item::BlockedDir,
            Item::FlameKey,
            Item::Quit,
        ]);
        v
    }

    fn item_text(&self, item: Item) -> (String, String) {
        let rec = self.record();
        match item {
            Item::UpdateRecorded => {
                let p = &rec.unwrap().pack;
                (
                    format!("Update {}", p.name),
                    format!("pick a newer version from {}", p.provider.label()),
                )
            }
            Item::UpdateFrom if rec.is_some() => (
                "Update from another pack…".into(),
                "search Modrinth/CurseForge, or a file/URL".into(),
            ),
            Item::UpdateFrom => (
                "Install / update from a pack…".into(),
                "without a record, every difference is a conflict - adopt first".into(),
            ),
            Item::Adopt if rec.is_some() => (
                "Re-adopt…".into(),
                "replace the install record, e.g. if it came from the wrong pack".into(),
            ),
            Item::Adopt => (
                "Adopt the installed pack…".into(),
                "record which version is installed, changing no files".into(),
            ),
            Item::Rollback => (
                "Roll back the last update".into(),
                self.home.rollback.clone().unwrap_or_default(),
            ),
            Item::ServerDir => ("Server directory".into(), self.root.display().to_string()),
            Item::Lookup => (
                format!(
                    "Duplicate-mod lookup: {}",
                    if self.opts.lookup { "on" } else { "off" }
                ),
                "ask Modrinth/CurseForge which project hand-added jars are".into(),
            ),
            Item::BlockedDir => (
                "Folder for manual downloads".into(),
                if self.opts.blocked_dirs.is_empty() {
                    "(none)".into()
                } else {
                    self.opts
                        .blocked_dirs
                        .iter()
                        .map(|d| d.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                },
            ),
            Item::FlameKey => (
                if self.home.has_key {
                    "Re-fetch CurseForge API key".into()
                } else {
                    "Fetch CurseForge API key".into()
                },
                if self.home.has_key {
                    "key present".into()
                } else {
                    "needed for CurseForge packs".into()
                },
            ),
            Item::Quit => ("Quit".into(), String::new()),
        }
    }

    #[cfg(test)]
    pub(super) fn home_items_for_test(&self) -> Vec<String> {
        self.home_items()
            .into_iter()
            .map(|i| self.item_text(i).0)
            .collect()
    }

    pub(super) fn on_home_key(&mut self, k: KeyEvent) {
        let items = self.home_items();
        let n = items.len();
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
            KeyCode::Down | KeyCode::Char('j') => move_list(&mut self.home.menu, n, 1),
            KeyCode::Up | KeyCode::Char('k') => move_list(&mut self.home.menu, n, -1),
            KeyCode::Home => self.home.menu.select(Some(0)),
            KeyCode::End => self.home.menu.select(Some(n - 1)),
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(&item) = self.home.menu.selected().and_then(|i| items.get(i)) {
                    self.activate(item);
                }
            }
            _ => {}
        }
    }

    fn activate(&mut self, item: Item) {
        self.home.last = Some(item);
        match item {
            Item::UpdateRecorded => {
                if let Some(r) = self.record() {
                    let (provider, project) = (r.pack.provider, r.pack.project.clone().unwrap());
                    self.fetch_versions(provider, project, Purpose::Update);
                }
            }
            Item::UpdateFrom => self.open_source_menu(Purpose::Update),
            Item::Adopt => self.open_source_menu(Purpose::Adopt),
            Item::Rollback => {
                self.screen =
                    Screen::ConfirmRollback(self.home.rollback.clone().unwrap_or_default())
            }
            Item::ServerDir => {
                let cur = self.root.display().to_string();
                self.input(
                    "Server directory",
                    "The Minecraft server folder (the one with mods/ and config/).",
                    &cur,
                    true,
                    Ask::ServerDir,
                )
            }
            Item::Lookup => self.opts.lookup = !self.opts.lookup,
            Item::BlockedDir => {
                let cur = self
                    .opts
                    .blocked_dirs
                    .first()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default();
                self.input(
                    "Folder for manual downloads",
                    "Where you save mods that can't be downloaded automatically. Empty = none.",
                    &cur,
                    true,
                    Ask::BlockedDir,
                )
            }
            Item::FlameKey => self.fetch_key(),
            Item::Quit => self.quit = true,
        }
    }

    pub(super) fn open_source_menu(&mut self, purpose: Purpose) {
        self.screen = Screen::SourceMenu {
            purpose,
            state: ListState::default().with_selected(Some(0)),
        };
    }

    pub(super) fn source_menu_select(&mut self, sel: usize, purpose: Purpose) {
        let what = match purpose {
            Purpose::Update => "to update to",
            Purpose::Adopt => "that is installed",
        };
        match sel {
            0 | 1 => {
                let provider = if sel == 0 {
                    Provider::Modrinth
                } else {
                    Provider::CurseForge
                };
                if provider == Provider::CurseForge && !self.home.has_key {
                    self.message(
                        "CurseForge API key needed",
                        "Searching CurseForge needs its API key. Choose \"Fetch CurseForge API key\" on the home screen first.",
                        true,
                    );
                    return;
                }
                self.input(
                    &format!("Search {}", provider.label()),
                    &format!("Name of the modpack {what}."),
                    "",
                    false,
                    Ask::Search(provider, purpose),
                )
            }
            _ => self.input(
                "Pack",
                &format!(
                    "The pack {what}: modrinth:<project>[@version], curseforge:<id|slug>[@fileID], \
                     a .mrpack/.zip path or a URL."
                ),
                "",
                true,
                Ask::Source(purpose),
            ),
        }
    }

    /// Enter pressed in a text input.
    pub(super) fn submit_input(&mut self) {
        let Screen::Input(input) = &mut self.screen else {
            return;
        };
        let value = input.value.trim().to_string();
        match input.kind {
            Ask::ServerDir => {
                let p = expand_path(&value);
                if !p.is_dir() {
                    input.error(format!("{} is not a directory", p.display()));
                    return;
                }
                self.root = p;
                self.base = None;
                self.go_home();
            }
            Ask::BlockedDir => {
                if value.is_empty() {
                    self.opts.blocked_dirs.clear();
                } else {
                    let p = expand_path(&value);
                    if !p.is_dir() {
                        input.error(format!("{} is not a directory", p.display()));
                        return;
                    }
                    self.opts.blocked_dirs = vec![p];
                }
                self.go_home();
            }
            Ask::Search(provider, purpose) => {
                if value.is_empty() {
                    input.error("type a name to search for");
                    return;
                }
                self.search(provider, value, purpose);
            }
            Ask::Source(purpose) => {
                if value.is_empty() {
                    input.error("enter a project, path or URL");
                    return;
                }
                let source = match Source::parse(&value) {
                    Source::File(p) => {
                        let path = expand_path(&p);
                        if !path.is_file() {
                            input.error(format!("{} is not a file", path.display()));
                            return;
                        }
                        Source::File(path.display().to_string())
                    }
                    other => other,
                };
                self.open_source(source, purpose);
            }
        }
    }

    // ------------------------------------------------------------------ draw

    pub(super) fn draw_home(&mut self, f: &mut Frame, area: Rect) {
        let [head, body, help] = Layout::vertical([
            Constraint::Length(8),
            Constraint::Min(5),
            Constraint::Length(1),
        ])
        .areas(area);

        let dim = Style::new().fg(Color::DarkGray);
        let mut lines = vec![Line::from(vec![
            Span::styled("pakumatic ", Style::new().fg(Color::Cyan).bold()),
            Span::styled(env!("CARGO_PKG_VERSION"), dim),
            Span::raw("   "),
            Span::styled(self.root.display().to_string(), Style::new().bold()),
        ])];
        if !self.home.dir_ok {
            lines.push(Line::styled(
                "This directory doesn't exist. Choose the server directory below.",
                Style::new().fg(Color::Red),
            ));
        } else {
            match &self.home.record {
                Err(e) => lines.push(Line::styled(
                    format!("Can't read the install record: {e}"),
                    Style::new().fg(Color::Red),
                )),
                Ok(None) => {
                    lines.push(Line::styled(
                        "No install record yet.",
                        Style::new().fg(Color::Yellow),
                    ));
                    lines.push(Line::from(
                        "If a pack is already installed here, adopt it first so pakumatic can tell your changes from the pack's.",
                    ));
                }
                Ok(Some(s)) => {
                    let mut l = vec![
                        Span::raw("Installed: "),
                        Span::styled(
                            format!("{} {}", s.pack.name, s.pack.version_id),
                            Style::new().fg(Color::Green).bold(),
                        ),
                    ];
                    if let Some(p) = &s.pack.project {
                        l.push(Span::styled(
                            format!("   {} project {p}", s.pack.provider.label()),
                            dim,
                        ));
                    }
                    lines.push(Line::from(l));
                    let deps: Vec<String> = s
                        .dependencies
                        .iter()
                        .map(|(k, v)| format!("{k} {v}"))
                        .collect();
                    lines.push(Line::from(deps.join(", ")));
                    let age = now_unix().saturating_sub(s.updated_at);
                    lines.push(Line::styled(
                        format!(
                            "{} pack files, {} overrides tracked · {} backup(s) · updated {}",
                            s.files.len(),
                            s.overrides.len(),
                            self.home.backups,
                            ago(age)
                        ),
                        dim,
                    ));
                }
            }
        }
        lines.push(Line::from(vec![
            Span::raw("CurseForge API key: "),
            if self.home.has_key {
                Span::styled("present", Style::new().fg(Color::Green))
            } else {
                Span::styled("missing", Style::new().fg(Color::Yellow))
            },
        ]));
        f.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(Block::new().borders(Borders::BOTTOM)),
            head,
        );

        let items = self.home_items();
        let width = body.width.saturating_sub(4) as usize;
        let rows: Vec<ListItem> = items
            .iter()
            .map(|&it| {
                let (label, desc) = self.item_text(it);
                let pad = 36usize.saturating_sub(label.chars().count());
                let desc_w = width.saturating_sub(38);
                let desc: String = desc.chars().take(desc_w).collect();
                let style = match it {
                    Item::UpdateRecorded => Style::new().fg(Color::Green).bold(),
                    Item::Rollback => Style::new().fg(Color::Yellow),
                    _ => Style::new(),
                };
                ListItem::new(Line::from(vec![
                    Span::styled(label, style),
                    Span::raw(" ".repeat(pad)),
                    Span::styled(desc, dim),
                ]))
            })
            .collect();
        let list = List::new(rows)
            .block(Block::new().padding(Padding::horizontal(1)))
            .highlight_style(Style::new().bg(Color::DarkGray))
            .highlight_symbol("▶ ");
        f.render_stateful_widget(list, body, &mut self.home.menu);
        f.render_widget(
            help_line(&[
                ("↑↓", "move"),
                ("enter", "select"),
                ("r", "refresh"),
                ("q", "quit"),
            ]),
            help,
        );
    }

    pub(super) fn draw_source_menu(&mut self, f: &mut Frame, area: Rect) {
        let Screen::SourceMenu { purpose, state } = &mut self.screen else {
            return;
        };
        let title = match purpose {
            Purpose::Update => " Which pack do you want to update to? ",
            Purpose::Adopt => " Which pack is installed? ",
        };
        let r = popup(area, 60, 7);
        f.render_widget(Clear, r);
        let list = List::new(SOURCES.iter().map(|s| ListItem::new(*s)))
            .block(
                Block::bordered()
                    .title(title)
                    .title_bottom(" enter: select  esc: back ")
                    .border_style(Style::new().fg(Color::Cyan))
                    .padding(Padding::uniform(1)),
            )
            .highlight_style(Style::new().bg(Color::DarkGray))
            .highlight_symbol("▶ ");
        f.render_stateful_widget(list, r, state);
    }

    pub(super) fn draw_search(&mut self, f: &mut Frame, area: Rect) {
        let Screen::Search { hits, state, .. } = &mut self.screen else {
            return;
        };
        let [list_area, help] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(area);
        let dim = Style::new().fg(Color::DarkGray);
        let width = list_area.width.saturating_sub(8) as usize;
        let items: Vec<ListItem> = hits
            .iter()
            .map(|h| {
                let summary: String = h.summary.chars().take(width).collect();
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(h.title.clone(), Style::new().bold()),
                        Span::styled(
                            if h.author.is_empty() {
                                String::new()
                            } else {
                                format!("  by {}", h.author)
                            },
                            dim,
                        ),
                        Span::styled(
                            format!("  ⬇ {}", short_count(h.downloads)),
                            Style::new().fg(Color::Cyan),
                        ),
                    ]),
                    Line::styled(format!("  {summary}"), dim),
                ])
            })
            .collect();
        let provider = hits.first().map(|h| h.provider.label()).unwrap_or("");
        let list = List::new(items)
            .block(Block::bordered().title(format!(" {provider} modpacks ")))
            .highlight_style(Style::new().bg(Color::DarkGray))
            .highlight_symbol("▶ ");
        f.render_stateful_widget(list, list_area, state);
        f.render_widget(
            help_line(&[("↑↓", "move"), ("enter", "versions"), ("esc", "back")]),
            help,
        );
    }
}

fn short_count(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

fn ago(secs: u64) -> String {
    match secs {
        0..120 => "just now".into(),
        120..7_200 => format!("{} min ago", secs / 60),
        7_200..172_800 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86_400),
    }
}
