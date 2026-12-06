//! A one-line text field with path completion (Tab), for use over SSH where
//! there's no file picker.

use super::widgets::{help_line, popup};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::*;
use std::path::PathBuf;

pub(super) enum InputResult {
    None,
    Submit,
    Cancel,
}

pub(super) struct TextInput<K> {
    pub title: String,
    pub hint: String,
    pub value: String,
    /// Byte offset into `value`.
    cursor: usize,
    /// Offer file-name completion on Tab.
    pub paths: bool,
    /// Message under the field: (text, is_error).
    pub note: Option<(String, bool)>,
    /// What the input is for.
    pub kind: K,
}

impl<K> TextInput<K> {
    pub fn new(title: &str, hint: &str, value: &str, paths: bool, kind: K) -> Self {
        TextInput {
            title: title.into(),
            hint: hint.into(),
            value: value.into(),
            cursor: value.len(),
            paths,
            note: None,
            kind,
        }
    }

    pub fn error(&mut self, msg: impl Into<String>) {
        self.note = Some((msg.into(), true));
    }

    pub fn insert_str(&mut self, s: &str) {
        let s: String = s.chars().filter(|c| !c.is_control()).collect();
        self.value.insert_str(self.cursor, &s);
        self.cursor += s.len();
    }

    fn prev_boundary(&self) -> usize {
        self.value[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0)
    }

    fn next_boundary(&self) -> usize {
        self.value[self.cursor..]
            .chars()
            .next()
            .map(|c| self.cursor + c.len_utf8())
            .unwrap_or(self.cursor)
    }

    pub fn on_key(&mut self, k: KeyEvent) -> InputResult {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Enter => return InputResult::Submit,
            KeyCode::Esc => return InputResult::Cancel,
            KeyCode::Char('u') if ctrl => {
                self.value.clear();
                self.cursor = 0;
            }
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.value.len(),
            KeyCode::Char('w') if ctrl => {
                let before = self.value[..self.cursor].trim_end_matches(['/', '\\', ' ']);
                let start = before.rfind(['/', '\\', ' ']).map(|i| i + 1).unwrap_or(0);
                self.value.replace_range(start..self.cursor, "");
                self.cursor = start;
            }
            KeyCode::Char(c) if !ctrl => {
                let mut b = [0; 4];
                self.insert_str(c.encode_utf8(&mut b));
            }
            KeyCode::Backspace if self.cursor > 0 => {
                let p = self.prev_boundary();
                self.value.replace_range(p..self.cursor, "");
                self.cursor = p;
            }
            KeyCode::Delete if self.cursor < self.value.len() => {
                let n = self.next_boundary();
                self.value.replace_range(self.cursor..n, "");
            }
            KeyCode::Left => self.cursor = self.prev_boundary(),
            KeyCode::Right => self.cursor = self.next_boundary(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.value.len(),
            KeyCode::Tab if self.paths => self.complete(),
            _ => return InputResult::None,
        }
        if k.code != KeyCode::Tab {
            self.note = None;
        }
        InputResult::None
    }

    /// Complete the file name at the end of the value, shell style: a unique
    /// match is filled in, several matches fill in their common prefix and
    /// are listed.
    fn complete(&mut self) {
        let v = &self.value;
        if ["modrinth:", "curseforge:", "http://", "https://"]
            .iter()
            .any(|p| v.starts_with(p))
        {
            return;
        }
        let split = v.rfind(['/', '\\']).map(|i| i + 1).unwrap_or(0);
        let (dir_part, prefix) = v.split_at(split);
        let dir = if dir_part.is_empty() {
            PathBuf::from(".")
        } else {
            expand_path(dir_part)
        };
        let Ok(rd) = std::fs::read_dir(&dir) else {
            self.note = Some((format!("can't read {}", dir.display()), true));
            return;
        };
        let lower = prefix.to_lowercase();
        let mut matches: Vec<(String, bool)> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                let visible = !name.starts_with('.') || prefix.starts_with('.');
                (visible && name.to_lowercase().starts_with(&lower))
                    .then(|| (name, e.path().is_dir()))
            })
            .collect();
        matches.sort();
        let sep = if dir_part.contains('\\') && !dir_part.contains('/') {
            '\\'
        } else {
            '/'
        };
        let completed = match matches.as_slice() {
            [] => {
                self.note = Some(("no matches".into(), true));
                return;
            }
            [(name, is_dir)] => {
                self.note = None;
                format!(
                    "{dir_part}{name}{}",
                    if *is_dir {
                        sep.to_string()
                    } else {
                        String::new()
                    }
                )
            }
            many => {
                let first: Vec<char> = many[0].0.chars().collect();
                let mut len = first.len();
                for (name, _) in &many[1..] {
                    len = len.min(
                        name.chars()
                            .zip(&first)
                            .take_while(|(a, b)| a.to_lowercase().eq(b.to_lowercase()))
                            .count(),
                    );
                }
                let shown: Vec<String> = many
                    .iter()
                    .take(12)
                    .map(|(n, d)| if *d { format!("{n}{sep}") } else { n.clone() })
                    .collect();
                let more = if many.len() > 12 {
                    format!("  (+{} more)", many.len() - 12)
                } else {
                    String::new()
                };
                self.note = Some((format!("{}{more}", shown.join("  ")), false));
                let common: String = first[..len].iter().collect();
                if common.chars().count() >= prefix.chars().count() {
                    format!("{dir_part}{common}")
                } else {
                    v.clone()
                }
            }
        };
        self.value = completed;
        self.cursor = self.value.len();
    }

    pub fn draw(&self, f: &mut Frame, area: Rect) {
        let w = area.width.saturating_sub(4).clamp(20, 100);
        let lines_for = |s: &str| s.chars().count() as u16 / w.saturating_sub(4).max(1) + 1;
        let note_lines = self.note.as_ref().map(|(n, _)| lines_for(n)).unwrap_or(0);
        let hint_lines = lines_for(&self.hint);
        let r = popup(area, w, 6 + hint_lines + note_lines);
        f.render_widget(Clear, r);
        let block = Block::bordered()
            .title(format!(" {} ", self.title))
            .border_style(Style::new().fg(Color::Cyan));
        let inner = block.inner(r);
        f.render_widget(block, r);
        let [hint, field, note, _, help] = Layout::vertical([
            Constraint::Length(hint_lines),
            Constraint::Length(1),
            Constraint::Length(note_lines),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .horizontal_margin(1)
        .areas(inner);
        f.render_widget(
            Paragraph::new(self.hint.as_str())
                .wrap(Wrap { trim: false })
                .style(Style::new().fg(Color::DarkGray)),
            hint,
        );

        // Scroll so the cursor stays visible.
        let width = field.width.saturating_sub(3) as usize;
        let before: Vec<char> = self.value[..self.cursor].chars().collect();
        let skip = before.len().saturating_sub(width);
        let shown: String = self.value.chars().skip(skip).take(width + 1).collect();
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("> ", Style::new().fg(Color::Cyan)),
                Span::raw(shown),
            ])),
            field,
        );
        f.set_cursor_position(Position::new(
            field.x + 2 + (before.len() - skip) as u16,
            field.y,
        ));

        if let Some((n, err)) = &self.note {
            let color = if *err { Color::Red } else { Color::Gray };
            f.render_widget(
                Paragraph::new(n.as_str())
                    .wrap(Wrap { trim: false })
                    .style(Style::new().fg(color)),
                note,
            );
        }
        let mut keys = vec![("enter", "ok")];
        if self.paths {
            keys.push(("tab", "complete"));
        }
        keys.extend([("ctrl+u", "clear"), ("esc", "back")]);
        f.render_widget(help_line(&keys), help);
    }
}

/// `~` / `~/x` -> home directory (USERPROFILE on Windows, else HOME).
pub(super) fn expand_path(s: &str) -> PathBuf {
    let s = s.trim();
    let home = || {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
    };
    if s == "~" {
        return home().unwrap_or_else(|| PathBuf::from(s));
    }
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\"))
        && let Some(h) = home()
    {
        return h.join(rest);
    }
    PathBuf::from(s)
}
