//! Interactive terminal UI.
//!
//! Screens: version picker -> plan review (per-file choices, diffs) ->
//! confirm -> apply progress -> summary. Slow work (network, hashing,
//! applying) runs on a background thread and reports back over a channel.

use crate::apply::{self, Progress, Report};
use crate::mrpack::Pack;
use crate::net::{self, Http, Version};
use crate::plan::{Choice, Detail, Disk, Item, Plan, Status};
use crate::session::{self, Source};
use crate::state;
use crate::util::{as_text, human_size};
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::*;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

enum Msg {
    Versions(Result<Vec<Version>>),
    Prepared(Result<Plan>),
    Progress(Progress),
    Applied(Result<Report>),
}

#[derive(Clone, Copy, PartialEq)]
enum Filter {
    Actionable,
    Attention,
    All,
}

impl Filter {
    fn label(self) -> &'static str {
        match self {
            Filter::Actionable => "changes",
            Filter::Attention => "needs attention",
            Filter::All => "everything",
        }
    }
    fn next(self) -> Self {
        match self {
            Filter::Actionable => Filter::Attention,
            Filter::Attention => Filter::All,
            Filter::All => Filter::Actionable,
        }
    }
    fn keep(self, i: &Item) -> bool {
        match self {
            Filter::Actionable => i.is_actionable(),
            Filter::Attention => {
                matches!(i.status, Status::Conflict | Status::Preserved)
                    || i.choice == Choice::Merge
            }
            Filter::All => true,
        }
    }
}

enum Screen {
    Loading(String),
    Versions {
        versions: Vec<Version>,
        state: ListState,
    },
    Plan,
    Detail {
        scroll: u16,
    },
    Confirm,
    Applying {
        step: String,
        done: usize,
        total: usize,
        current: String,
    },
    Done(Vec<Line<'static>>),
    Error(String),
}

struct App {
    root: PathBuf,
    fetcher: Arc<Http>,
    base: Option<Pack>,
    lookup: bool,
    installed_version: Option<String>,
    screen: Screen,
    plan: Option<Plan>,
    table: TableState,
    filter: Filter,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    quit: bool,
}

pub fn run(root: PathBuf, source: Source, base: Option<Pack>, lookup: bool) -> Result<()> {
    let (tx, rx) = channel();
    let installed_version = state::load(&root)?.and_then(|s| s.pack.modrinth_version);
    let mut app = App {
        root,
        fetcher: Arc::new(Http::new()?),
        base,
        lookup,
        installed_version,
        screen: Screen::Loading(String::new()),
        plan: None,
        table: TableState::default(),
        filter: Filter::Actionable,
        tx,
        rx,
        quit: false,
    };
    match source {
        Source::Modrinth {
            project,
            version: None,
        } => app.fetch_versions(project),
        other => app.prepare(move |f| session::load(f, &other)),
    }

    let mut terminal = ratatui::init();
    let res = (|| -> Result<()> {
        while !app.quit {
            terminal.draw(|f| app.draw(f))?;
            while let Ok(msg) = app.rx.try_recv() {
                app.on_msg(msg);
            }
            if event::poll(Duration::from_millis(80))?
                && let Event::Key(k) = event::read()?
                && k.kind == KeyEventKind::Press
            {
                app.on_key(k);
            }
        }
        Ok(())
    })();
    ratatui::restore();
    res
}

impl App {
    fn fetch_versions(&mut self, project: String) {
        self.screen = Screen::Loading(format!("Fetching versions of {project} from Modrinth..."));
        let (f, tx) = (self.fetcher.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Versions(net::project_versions(f.as_ref(), &project)));
        });
    }

    fn prepare(&mut self, load: impl FnOnce(&Http) -> Result<session::Loaded> + Send + 'static) {
        self.screen = Screen::Loading("Downloading pack and comparing with the server...".into());
        let (f, tx, root, base, lookup) = (
            self.fetcher.clone(),
            self.tx.clone(),
            self.root.clone(),
            self.base.clone(),
            self.lookup,
        );
        std::thread::spawn(move || {
            let res = load(f.as_ref())
                .and_then(|loaded| session::prepare(&root, f.as_ref(), loaded, base, lookup));
            let _ = tx.send(Msg::Prepared(res));
        });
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

    fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Versions(Ok(versions)) if versions.is_empty() => {
                self.screen = Screen::Error("This project has no .mrpack versions.".into())
            }
            Msg::Versions(Ok(versions)) => {
                let mut state = ListState::default();
                state.select(Some(0));
                self.screen = Screen::Versions { versions, state };
            }
            Msg::Prepared(Ok(plan)) => {
                self.plan = Some(plan);
                self.table.select(Some(0));
                self.screen = Screen::Plan;
            }
            Msg::Versions(Err(e)) | Msg::Prepared(Err(e)) | Msg::Applied(Err(e)) => {
                self.screen = Screen::Error(format!("{e:#}"))
            }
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
            Msg::Applied(Ok(report)) => self.screen = Screen::Done(self.summary(&report)),
        }
    }

    fn visible(&self) -> Vec<usize> {
        let Some(plan) = &self.plan else {
            return vec![];
        };
        plan.items
            .iter()
            .enumerate()
            .filter(|(_, i)| self.filter.keep(i))
            .map(|(n, _)| n)
            .collect()
    }

    fn selected_item(&mut self) -> Option<&mut Item> {
        let idx = *self.visible().get(self.table.selected()?)?;
        self.plan.as_mut()?.items.get_mut(idx)
    }

    fn on_key(&mut self, k: KeyEvent) {
        if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
            if !matches!(self.screen, Screen::Applying { .. }) {
                self.quit = true;
            }
            return;
        }
        match &mut self.screen {
            Screen::Loading(_) | Screen::Applying { .. } => {}
            Screen::Error(_) | Screen::Done(_) => {
                if matches!(k.code, KeyCode::Char('q') | KeyCode::Esc | KeyCode::Enter) {
                    self.quit = true;
                }
            }
            Screen::Versions { versions, state } => match k.code {
                KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
                KeyCode::Down | KeyCode::Char('j') => move_list(state, versions.len(), 1),
                KeyCode::Up | KeyCode::Char('k') => move_list(state, versions.len(), -1),
                KeyCode::PageDown => move_list(state, versions.len(), 10),
                KeyCode::PageUp => move_list(state, versions.len(), -10),
                KeyCode::Enter => {
                    if let Some(v) = state.selected().and_then(|i| versions.get(i)).cloned() {
                        self.prepare(move |f| session::load_modrinth_version(f, &v));
                    }
                }
                _ => {}
            },
            Screen::Plan => {
                let n = self.visible().len();
                match k.code {
                    KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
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
                    KeyCode::Char('u') | KeyCode::Char('a') => self.screen = Screen::Confirm,
                    _ => {}
                }
            }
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
        }
    }

    /// Bulk-resolve every conflict / kept item.
    fn set_all_attention(&mut self, c: Choice) {
        if let Some(plan) = &mut self.plan {
            for i in plan.items.iter_mut() {
                if matches!(i.status, Status::Conflict | Status::Preserved)
                    && i.choices.contains(&c)
                {
                    i.choice = c;
                }
            }
        }
    }

    // ------------------------------------------------------------------ draw

    fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        match &self.screen {
            Screen::Loading(msg) => {
                let spin = ["|", "/", "-", "\\"][(crate::util::now_unix() % 4) as usize];
                center_msg(f, area, "pakumatic", &format!("{spin} {msg}"), Color::Cyan);
            }
            Screen::Error(e) => center_msg(
                f,
                area,
                "Error",
                &format!("{e}\n\nPress q to exit."),
                Color::Red,
            ),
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

    fn draw_versions(&mut self, f: &mut Frame, area: Rect) {
        let installed = self.installed_version.clone();
        let Screen::Versions { versions, state } = &mut self.screen else {
            return;
        };
        let [list_area, help] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(area);
        let items: Vec<ListItem> = versions
            .iter()
            .map(|v| {
                let mut spans = vec![
                    Span::styled(format!("{:<28}", v.version_number), Style::new().bold()),
                    Span::raw(format!(" {:<12}", v.date_published.get(..10).unwrap_or(""))),
                    Span::styled(
                        format!(" {:<8}", v.version_type),
                        type_color(&v.version_type),
                    ),
                    Span::raw(format!(
                        " {} ({})",
                        v.game_versions.join(","),
                        v.loaders.join(",")
                    )),
                ];
                if installed.as_deref() == Some(v.id.as_str()) {
                    spans.push(Span::styled("  ← installed", Style::new().fg(Color::Green)));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let list = List::new(items)
            .block(Block::bordered().title(" Choose the version to update to "))
            .highlight_style(Style::new().bg(Color::DarkGray))
            .highlight_symbol("▶ ");
        f.render_stateful_widget(list, list_area, state);
        f.render_widget(
            help_line(&[("↑↓", "move"), ("enter", "select"), ("q", "quit")]),
            help,
        );
    }

    fn draw_plan(&mut self, f: &mut Frame, area: Rect) {
        let visible = self.visible();
        let Some(plan) = &self.plan else { return };
        let hints = session::loader_hints(plan);
        let header_h = 3 + plan.warnings.len().min(3) as u16 + hints.len().min(6) as u16;
        let [head, body, help] = Layout::vertical([
            Constraint::Length(header_h),
            Constraint::Min(5),
            Constraint::Length(1),
        ])
        .areas(area);

        // header
        let from = plan
            .old_meta
            .as_ref()
            .map(|m| m.version_id.clone())
            .unwrap_or_else(|| "untracked".into());
        let mut lines = vec![
            Line::from(vec![
                Span::styled(plan.new_meta.name.clone(), Style::new().bold()),
                Span::raw(format!("  {from} → ")),
                Span::styled(
                    plan.new_meta.version_id.clone(),
                    Style::new().fg(Color::Green).bold(),
                ),
                Span::raw(format!("   {}", self.root.display())),
            ]),
            Line::from(vec![
                count_span(plan.count(Status::Conflict), "conflicts", Color::Red),
                count_span(plan.count(Status::Preserved), "kept", Color::Magenta),
                count_span(plan.count(Status::Add), "add", Color::Green),
                count_span(plan.count(Status::Update), "update", Color::Cyan),
                count_span(plan.count(Status::Remove), "remove", Color::Yellow),
                count_span(plan.count(Status::Unchanged), "unchanged", Color::DarkGray),
                Span::styled(
                    format!("   view: {}", self.filter.label()),
                    Style::new().italic(),
                ),
            ]),
        ];
        for w in plan.warnings.iter().take(3) {
            lines.push(Line::styled(
                format!("⚠ {w}"),
                Style::new().fg(Color::Yellow),
            ));
        }
        for h in hints.iter().take(6) {
            lines.push(Line::styled(h.clone(), Style::new().fg(Color::LightBlue)));
        }
        f.render_widget(
            Paragraph::new(lines).block(Block::new().borders(Borders::BOTTOM)),
            head,
        );

        // table
        let rows: Vec<Row> = visible
            .iter()
            .map(|&n| {
                let i = &plan.items[n];
                let choice_style = match i.choice {
                    Choice::Pack => Style::new().fg(Color::Green),
                    Choice::Mine => Style::new().fg(Color::Magenta),
                    Choice::Merge => Style::new().fg(Color::Cyan),
                };
                let choice = if i.choices.len() > 1 {
                    format!("‹{}›", i.choice.label())
                } else {
                    String::new()
                };
                Row::new(vec![
                    Cell::from(Span::styled(i.status.label(), status_style(i.status))),
                    Cell::from(i.kind.label()),
                    Cell::from(i.path.clone()),
                    Cell::from(Span::styled(choice, choice_style)),
                    Cell::from(Span::styled(i.note.clone(), Style::new().fg(Color::Gray))),
                ])
            })
            .collect();
        let empty = rows.is_empty();
        let table = Table::new(
            rows,
            [
                Constraint::Length(8),
                Constraint::Length(6),
                Constraint::Percentage(45),
                Constraint::Length(12),
                Constraint::Fill(1),
            ],
        )
        .header(
            Row::new(["STATUS", "TYPE", "PATH", "ACTION", "NOTE"])
                .style(Style::new().bold().underlined()),
        )
        .row_highlight_style(Style::new().bg(Color::DarkGray))
        .highlight_symbol("▶ ");
        f.render_stateful_widget(table, body, &mut self.table);
        if empty {
            let msg = if self.filter == Filter::All {
                "Nothing in this pack."
            } else {
                "Nothing to do here. Press f to change the view."
            };
            f.render_widget(
                Paragraph::new(msg).alignment(Alignment::Center),
                popup(body, 60, 1),
            );
        }

        f.render_widget(
            help_line(&[
                ("↑↓", "move"),
                ("space", "toggle action"),
                ("enter", "details/diff"),
                ("f", "filter"),
                ("p/m", "all conflicts: pack/mine"),
                ("u", "apply update"),
                ("q", "quit"),
            ]),
            help,
        );
    }

    fn draw_detail(&mut self, f: &mut Frame, area: Rect, scroll: u16) {
        let Some(item) = self.selected_item().cloned() else {
            return;
        };
        let r = popup(
            area,
            area.width.saturating_sub(6),
            area.height.saturating_sub(4),
        );
        f.render_widget(Clear, r);
        let lines = detail_lines(&item);
        let title = format!(
            " {} — {} (space: change action, esc: back) ",
            item.path,
            item.choice.label()
        );
        let p = Paragraph::new(lines)
            .scroll((scroll, 0))
            .block(Block::bordered().title(title));
        f.render_widget(p, r);
    }

    fn draw_confirm(&self, f: &mut Frame, area: Rect) {
        let Some(plan) = &self.plan else { return };
        let ops = apply::ops(plan);
        let (mut dl, mut wr, mut del) = (0, 0, 0);
        let mut bytes = 0u64;
        for o in &ops {
            match o {
                apply::Op::Download { file, .. } => {
                    dl += 1;
                    bytes += file.size;
                }
                apply::Op::Write { .. } => wr += 1,
                apply::Op::Delete { path } if crate::util::join(&self.root, path).exists() => {
                    del += 1
                }
                apply::Op::Delete { .. } => {}
            }
        }
        let text = vec![
            Line::from(format!(
                "Download {dl} file(s) ({}), write {wr} config(s), delete {del} file(s).",
                human_size(bytes)
            )),
            Line::from(""),
            Line::from("Everything replaced or deleted is backed up to .pakumatic/backups/"),
            Line::from("and can be restored with `pakumatic rollback`."),
            Line::styled(
                "Stop the server before applying!",
                Style::new().fg(Color::Yellow).bold(),
            ),
            Line::from(""),
            Line::styled("Apply now? [y/N]", Style::new().bold()),
        ];
        let r = popup(area, 74, 9);
        f.render_widget(Clear, r);
        f.render_widget(
            Paragraph::new(text).block(Block::bordered().title(" Confirm ")),
            r,
        );
    }

    fn summary(&self, report: &Report) -> Vec<Line<'static>> {
        let mut v = vec![
            Line::styled(
                format!(
                    "Installed {} file(s), wrote {} config(s), removed {} file(s).",
                    report.downloaded, report.written, report.removed
                ),
                Style::new().bold(),
            ),
            Line::from(""),
        ];
        if let Some(b) = &report.backup {
            v.push(Line::from(format!("Backup: {}", b.display())));
            v.push(Line::from(format!(
                "Undo with: pakumatic rollback {}",
                self.root.display()
            )));
        }
        if let Some(plan) = &self.plan {
            let hints = session::loader_hints(plan);
            if !hints.is_empty() {
                v.push(Line::from(""));
                v.push(Line::styled(
                    "Minecraft / loader version changed — update the server launcher:",
                    Style::new().fg(Color::Yellow).bold(),
                ));
                v.extend(hints.into_iter().map(Line::from));
            }
            let kept: Vec<_> = plan
                .items
                .iter()
                .filter(|i| i.choice == Choice::Mine && i.is_actionable())
                .collect();
            if !kept.is_empty() {
                v.push(Line::from(""));
                v.push(Line::styled(
                    format!("Kept your version of {} file(s):", kept.len()),
                    Style::new().fg(Color::Magenta),
                ));
                v.extend(
                    kept.iter()
                        .take(20)
                        .map(|i| Line::from(format!("  {}", i.path))),
                );
            }
        }
        v.push(Line::from(""));
        v.push(Line::from("Press q to exit."));
        v
    }
}

fn detail_lines(item: &Item) -> Vec<Line<'static>> {
    let mut v = vec![
        Line::from(vec![
            Span::styled(item.status.label(), status_style(item.status)),
            Span::raw(format!("  {}", item.note)),
        ]),
        Line::from(format!(
            "Options: {}",
            item.choices
                .iter()
                .map(|c| c.label())
                .collect::<Vec<_>>()
                .join(" / ")
        )),
        Line::from(""),
    ];
    let short = |h: &str| h.get(..16).unwrap_or(h).to_string();
    match &item.detail {
        Detail::Index(d) => {
            if let Some(o) = &d.old {
                v.push(Line::from(format!(
                    "Previously installed: {}  sha512 {}…",
                    o.path,
                    short(&o.sha512)
                )));
            } else {
                v.push(Line::from(
                    "Previously installed: (not part of the old pack)",
                ));
            }
            v.push(Line::from(match &d.disk {
                Disk::Missing => "On server: missing".to_string(),
                Disk::Present(h) => format!("On server: present  sha512 {}…", short(h)),
                Disk::Disabled(h) => {
                    format!("On server: disabled (.disabled)  sha512 {}…", short(h))
                }
            }));
            if let Some(n) = &d.new {
                v.push(Line::from(format!(
                    "New pack: {}  {}  sha512 {}…{}",
                    n.path,
                    human_size(n.size),
                    short(&n.sha512),
                    if n.optional { "  (optional)" } else { "" }
                )));
                for u in &n.urls {
                    v.push(Line::styled(
                        format!("  {u}"),
                        Style::new().fg(Color::DarkGray),
                    ));
                }
            } else {
                v.push(Line::from("New pack: (removed)"));
            }
            for r in &d.replaces {
                v.push(Line::styled(
                    format!("Will remove your duplicate: {r}"),
                    Style::new().fg(Color::Yellow),
                ));
            }
        }
        Detail::Override(d) => {
            let text = |b: &Option<Vec<u8>>| b.as_deref().and_then(as_text).map(str::to_string);
            let ours = text(&d.ours);
            let theirs = text(&d.theirs);
            v.push(Line::from(format!(
                "Merge base: {}   yours: {}   pack: {}",
                if d.base_hash.is_none() {
                    "none"
                } else if d.base.is_some() {
                    "stored"
                } else {
                    "hash only"
                },
                if d.ours_hash.is_some() {
                    "present"
                } else {
                    "missing"
                },
                if d.theirs.is_some() {
                    "present"
                } else {
                    "removed"
                },
            )));
            v.push(Line::from(""));
            let base = text(&d.base);
            if let (Some(b), Some(t)) = (&base, &theirs) {
                v.push(Line::styled(
                    "── What the pack changed (old pack → new pack)",
                    Style::new().bold(),
                ));
                v.extend(diff_lines(b, t));
                v.push(Line::from(""));
            }
            if let (Some(b), Some(o)) = (&base, &ours) {
                v.push(Line::styled(
                    "── What you changed (old pack → your file)",
                    Style::new().bold(),
                ));
                v.extend(diff_lines(b, o));
                v.push(Line::from(""));
            }
            if let (Some(o), Some(m)) = (&ours, &d.merged) {
                v.push(Line::styled(
                    "── 'merge' will change your file like this",
                    Style::new().bold(),
                ));
                v.extend(diff_lines(o, m));
                v.push(Line::from(""));
            }
            match (&ours, &theirs) {
                (Some(o), Some(t)) => {
                    v.push(Line::styled(
                        "── 'use pack' will change your file like this",
                        Style::new().bold(),
                    ));
                    v.extend(diff_lines(o, t));
                }
                (None, Some(t)) => {
                    v.push(Line::styled("── Pack version", Style::new().bold()));
                    v.extend(t.lines().map(|l| Line::from(l.to_string())));
                }
                _ if d.theirs.is_some() || d.ours.is_some() => {
                    v.push(Line::from("(binary file, no diff)"))
                }
                _ => {}
            }
        }
    }
    v
}

fn diff_lines(a: &str, b: &str) -> Vec<Line<'static>> {
    if a == b {
        return vec![Line::styled(
            "  (identical)",
            Style::new().fg(Color::DarkGray),
        )];
    }
    let patch = diffy::create_patch(a, b).to_string();
    patch
        .lines()
        .skip(2) // --- / +++ header
        .map(|l| {
            let style = if l.starts_with('+') {
                Style::new().fg(Color::Green)
            } else if l.starts_with('-') {
                Style::new().fg(Color::Red)
            } else if l.starts_with("@@") {
                Style::new().fg(Color::Cyan)
            } else {
                Style::new()
            };
            Line::styled(l.to_string(), style)
        })
        .collect()
}

fn status_style(s: Status) -> Style {
    match s {
        Status::Conflict => Style::new().fg(Color::Red).bold(),
        Status::Preserved => Style::new().fg(Color::Magenta),
        Status::Add => Style::new().fg(Color::Green),
        Status::Update => Style::new().fg(Color::Cyan),
        Status::Remove => Style::new().fg(Color::Yellow),
        Status::Unchanged => Style::new().fg(Color::DarkGray),
    }
}

fn type_color(t: &str) -> Style {
    match t {
        "release" => Style::new().fg(Color::Green),
        "beta" => Style::new().fg(Color::Yellow),
        _ => Style::new().fg(Color::Red),
    }
}

fn count_span(n: usize, label: &str, color: Color) -> Span<'static> {
    let style = if n == 0 {
        Style::new().fg(Color::DarkGray)
    } else {
        Style::new().fg(color).bold()
    };
    Span::styled(format!("{n} {label}  "), style)
}

fn help_line(keys: &[(&str, &str)]) -> Paragraph<'static> {
    let mut spans = Vec::new();
    for (k, d) in keys {
        spans.push(Span::styled(
            format!(" {k} "),
            Style::new().bg(Color::DarkGray).fg(Color::White),
        ));
        spans.push(Span::raw(format!(" {d}  ")));
    }
    Paragraph::new(Line::from(spans))
}

fn center_msg(f: &mut Frame, area: Rect, title: &str, msg: &str, color: Color) {
    let r = popup(
        area,
        80.min(area.width),
        (msg.lines().count() as u16 + 4).min(area.height),
    );
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(msg.to_string())
            .wrap(Wrap { trim: false })
            .block(
                Block::bordered()
                    .title(format!(" {title} "))
                    .border_style(Style::new().fg(color)),
            ),
        r,
    );
}

fn popup(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

fn move_list(state: &mut ListState, len: usize, d: isize) {
    if len == 0 {
        return;
    }
    let i = state.selected().unwrap_or(0) as isize + d;
    state.select(Some(i.clamp(0, len as isize - 1) as usize));
}

fn move_table(state: &mut TableState, len: usize, d: isize) {
    if len == 0 {
        return;
    }
    let i = state.selected().unwrap_or(0) as isize + d;
    state.select(Some(i.clamp(0, len as isize - 1) as usize));
}
