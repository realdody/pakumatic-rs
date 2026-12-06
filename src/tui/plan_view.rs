//! The plan review: version list, plan table, detail/diff popup, blocked
//! downloads, confirmation and the summary after applying.

use super::widgets::*;
use super::{App, Purpose, Screen};
use crate::apply::{self, Report};
use crate::mrpack::PackFile;
use crate::plan::{Choice, Detail, Disk, Item, Status};
use crate::session;
use crate::util::{as_text, human_size};
use ratatui::prelude::*;
use ratatui::widgets::*;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Filter {
    Actionable,
    Attention,
    All,
}

impl Filter {
    pub(super) fn label(self) -> &'static str {
        match self {
            Filter::Actionable => "changes",
            Filter::Attention => "needs attention",
            Filter::All => "everything",
        }
    }
    pub(super) fn next(self) -> Self {
        match self {
            Filter::Actionable => Filter::Attention,
            Filter::Attention => Filter::All,
            Filter::All => Filter::Actionable,
        }
    }
    pub(super) fn keep(self, i: &Item) -> bool {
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

impl App {
    pub(super) fn visible(&self) -> Vec<usize> {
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

    pub(super) fn selected_item(&mut self) -> Option<&mut Item> {
        let idx = *self.visible().get(self.table.selected()?)?;
        self.plan.as_mut()?.items.get_mut(idx)
    }

    /// Go to the confirmation, unless files still have to be downloaded by
    /// hand; then (re)show the list of those.
    pub(super) fn check_blocked(&mut self) {
        let Some(plan) = &self.plan else { return };
        let missing = apply::missing_blocked(&self.root, plan);
        self.screen = if missing.is_empty() {
            Screen::Confirm
        } else {
            Screen::Blocked(missing)
        };
    }

    /// Bulk-resolve every conflict / kept item.
    pub(super) fn set_all_attention(&mut self, c: Choice) {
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

    pub(super) fn draw_versions(&mut self, f: &mut Frame, area: Rect) {
        let installed = self.record().and_then(|r| r.pack.provider_version.clone());
        let Screen::Versions {
            versions,
            state,
            purpose,
        } = &mut self.screen
        else {
            return;
        };
        let title = match purpose {
            Purpose::Update => " Choose the version to update to ",
            Purpose::Adopt => " Which version is installed on the server now? ",
        };
        let [list_area, help] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(area);
        let items: Vec<ListItem> = versions
            .iter()
            .map(|v| {
                let mut spans = vec![
                    Span::styled(format!("{:<28}", v.label()), Style::new().bold()),
                    Span::raw(format!(" {:<12}", v.date())),
                    Span::styled(format!(" {:<8}", v.kind()), type_color(v.kind())),
                    Span::raw(format!(" {}", v.info())),
                ];
                if installed.as_deref() == Some(v.id().as_str()) {
                    spans.push(Span::styled("  ← installed", Style::new().fg(Color::Green)));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let list = List::new(items)
            .block(Block::bordered().title(title))
            .highlight_style(Style::new().bg(Color::DarkGray))
            .highlight_symbol("▶ ");
        f.render_stateful_widget(list, list_area, state);
        f.render_widget(
            help_line(&[("↑↓", "move"), ("enter", "select"), ("esc", "back")]),
            help,
        );
    }

    pub(super) fn draw_plan(&mut self, f: &mut Frame, area: Rect) {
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
                ("esc", "home"),
            ]),
            help,
        );
    }

    pub(super) fn draw_detail(&mut self, f: &mut Frame, area: Rect, scroll: u16) {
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

    pub(super) fn draw_blocked(&self, f: &mut Frame, area: Rect, missing: &[PackFile]) {
        let dirs = if self.opts.blocked_dirs.is_empty() {
            "(none; set a folder for manual downloads on the home screen)".to_string()
        } else {
            self.opts
                .blocked_dirs
                .iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut lines = vec![
            Line::from(format!(
                "{} file(s) can't be downloaded automatically: their authors disabled",
                missing.len()
            )),
            Line::from("third-party downloads. Download each one in a browser from the page below"),
            Line::from(format!("and save it to: {dirs}")),
            Line::from("(or put it in its folder on the server). Files are matched by hash."),
            Line::from(""),
        ];
        for m in missing {
            lines.push(Line::styled(m.path.clone(), Style::new().bold()));
            lines.push(Line::styled(
                format!(
                    "  {}",
                    m.page.as_deref().unwrap_or("(no download page known)")
                ),
                Style::new().fg(Color::LightBlue),
            ));
        }
        lines.push(Line::from(""));
        lines.push(Line::styled(
            "r: rescan   esc: back (nothing has been changed)",
            Style::new().bold(),
        ));
        let r = popup(
            area,
            area.width.saturating_sub(6),
            (lines.len() as u16 + 2).min(area.height.saturating_sub(2)),
        );
        f.render_widget(Clear, r);
        f.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                Block::bordered()
                    .title(" Manual downloads needed ")
                    .border_style(Style::new().fg(Color::Yellow)),
            ),
            r,
        );
    }

    pub(super) fn draw_confirm(&self, f: &mut Frame, area: Rect) {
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
            Line::from("and can be restored with \"Roll back\" on the home screen."),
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

    pub(super) fn summary(&self, report: &Report) -> Vec<Line<'static>> {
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
                "Undo with \"Roll back\" on the home screen, or: pakumatic rollback {}",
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
        v.push(Line::from("Press enter to return to the home screen."));
        v
    }
}

pub(super) fn detail_lines(item: &Item) -> Vec<Line<'static>> {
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
    match &item.detail {
        Detail::Index(d) => {
            if let Some(o) = &d.old {
                v.push(Line::from(format!(
                    "Previously installed: {}  {}",
                    o.path,
                    o.hashes.short()
                )));
            } else {
                v.push(Line::from(
                    "Previously installed: (not part of the old pack)",
                ));
            }
            v.push(Line::from(match &d.disk {
                Disk::Missing => "On server: missing".to_string(),
                Disk::Present(h) => format!("On server: present  {}", h.short()),
                Disk::Disabled(h) => {
                    format!("On server: disabled (.disabled)  {}", h.short())
                }
            }));
            if let Some(n) = &d.new {
                v.push(Line::from(format!(
                    "New pack: {}  {}  {}{}",
                    n.path,
                    human_size(n.size),
                    n.hashes.short(),
                    if n.optional { "  (optional)" } else { "" }
                )));
                v.push(Line::styled(
                    format!("  identity: {}", n.identity()),
                    Style::new().fg(Color::DarkGray),
                ));
                for u in &n.urls {
                    v.push(Line::styled(
                        format!("  {u}"),
                        Style::new().fg(Color::DarkGray),
                    ));
                }
                if n.is_blocked() {
                    v.push(Line::styled(
                        "  No automatic download (author disabled third-party downloads). Download it from:",
                        Style::new().fg(Color::Yellow),
                    ));
                }
                if let Some(p) = &n.page {
                    v.push(Line::styled(
                        format!("  {p}"),
                        Style::new().fg(Color::LightBlue),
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

pub(super) fn diff_lines(a: &str, b: &str) -> Vec<Line<'static>> {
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

pub(super) fn status_style(s: Status) -> Style {
    match s {
        Status::Conflict => Style::new().fg(Color::Red).bold(),
        Status::Preserved => Style::new().fg(Color::Magenta),
        Status::Add => Style::new().fg(Color::Green),
        Status::Update => Style::new().fg(Color::Cyan),
        Status::Remove => Style::new().fg(Color::Yellow),
        Status::Unchanged => Style::new().fg(Color::DarkGray),
    }
}

pub(super) fn type_color(t: &str) -> Style {
    match t {
        "release" => Style::new().fg(Color::Green),
        "beta" => Style::new().fg(Color::Yellow),
        _ => Style::new().fg(Color::Red),
    }
}

pub(super) fn count_span(n: usize, label: &str, color: Color) -> Span<'static> {
    let style = if n == 0 {
        Style::new().fg(Color::DarkGray)
    } else {
        Style::new().fg(color).bold()
    };
    Span::styled(format!("{n} {label}  "), style)
}
