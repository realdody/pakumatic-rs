//! Small drawing helpers shared by the screens.

use ratatui::prelude::*;
use ratatui::widgets::*;

pub(super) fn help_line(keys: &[(&str, &str)]) -> Paragraph<'static> {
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

pub(super) fn center_msg(f: &mut Frame, area: Rect, title: &str, msg: &str, color: Color) {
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

pub(super) fn popup(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

pub(super) fn move_list(state: &mut ListState, len: usize, d: isize) {
    if len == 0 {
        return;
    }
    let i = state.selected().unwrap_or(0) as isize + d;
    state.select(Some(i.clamp(0, len as isize - 1) as usize));
}

pub(super) fn move_table(state: &mut TableState, len: usize, d: isize) {
    if len == 0 {
        return;
    }
    let i = state.selected().unwrap_or(0) as isize + d;
    state.select(Some(i.clamp(0, len as isize - 1) as usize));
}
