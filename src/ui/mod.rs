//! Drawing: frame (header/footer), screens, dialogs.

pub mod inbox;
pub mod queue;
pub mod search;
pub mod subs;
pub mod target;
pub mod widgets;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};

use crate::app::{App, Dialog, Screen, Worker};
use widgets::centered;

pub fn draw(f: &mut Frame, app: &mut App) {
    let [header, body, footer] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(5), Constraint::Length(1)]).areas(f.area());

    draw_header(f, header, app);
    let hints = match app.screen {
        Screen::Search => search::draw(f, body, app),
        Screen::Target => target::draw(f, body, app),
        Screen::Subs => subs::draw(f, body, app),
        Screen::Inbox => inbox::draw(f, body, app),
        Screen::Queue => queue::draw(f, body, app),
    };
    let footer_line = match &app.status {
        Some((msg, _)) => Line::from(Span::styled(msg.clone(), Style::default().fg(Color::Cyan).bold())),
        None => hints,
    };
    f.render_widget(Paragraph::new(footer_line), footer);
    draw_dialog(f, app);
}

fn draw_header(f: &mut Frame, area: Rect, app: &App) {
    let count = |label: String, n: usize| if n > 0 { format!("{label} ({n})") } else { label };
    let tabs = [
        (Screen::Search, tr!("header.search")),
        (Screen::Subs, tr!("header.subs")),
        (Screen::Inbox, count(tr!("header.inbox"), app.data.inbox.len())),
        (Screen::Queue, count(tr!("header.queue"), app.data.open())),
    ];
    let mut spans =
        vec![Span::styled(" mediathek ", Style::default().bg(Color::Magenta).fg(Color::Black).bold()), Span::raw("  ")];
    for (i, (s, label)) in tabs.into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
        }
        let active = app.screen == s || (app.screen == Screen::Target && s == Screen::Search);
        let style = if active {
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        spans.push(Span::styled(label, style));
        if app.screen == Screen::Target && s == Screen::Search {
            spans.push(Span::styled(format!(" › {}", tr!("header.target")), style));
        }
    }
    let (text, color) = if matches!(app.worker, Worker::External) && !app.data.alive {
        (format!("  ⚠ {}", tr!("header.no_service")), Color::Red)
    } else if app.data.paused {
        (format!("  ⏸ {}", tr!("header.paused")), Color::Yellow)
    } else if app.data.open() > 0 && app.data.alive {
        (format!("  ● {}", tr!("header.running")), Color::Green)
    } else {
        (String::new(), Color::Gray)
    };
    spans.push(Span::styled(text, Style::default().fg(color)));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Bordered panel, highlighted when it has the focus.
pub fn panel(title: impl std::fmt::Display, focused: bool) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused { Color::Cyan } else { Color::DarkGray }))
        .title(format!(" {title} "))
}

pub fn dialog_block(title: &str) -> Block<'static> {
    panel(title, true).border_style(Style::default().fg(Color::Yellow))
}

fn draw_dialog(f: &mut Frame, app: &App) {
    let Some(d) = &app.dialog else { return };
    let mut text_dialog = |title: &str, text: String| {
        let r = centered(f.area(), 90, dialog_height(&text, 88));
        f.render_widget(Clear, r);
        f.render_widget(Paragraph::new(Text::from(text)).wrap(Wrap { trim: false }).block(dialog_block(title)), r);
    };
    match d {
        Dialog::Message { title, text } => text_dialog(title, format!("{text}\n\n[Enter] OK")),
        Dialog::Confirm { title, text, .. } => text_dialog(title, format!("{text}\n\n{}", tr!("dialog.confirm"))),
        Dialog::Resume { open } => text_dialog(&tr!("dialog.resume"), tr!("dialog.resume_text", open = open)),
        Dialog::NewSub { sub, videos } => {
            let mut text = tr!("subs.preview", count = videos.len(), name = sub.name);
            text.push('\n');
            for v in videos.iter().take(8) {
                text.push_str(&format!("\n  {}  {} – {}", v.date().format("%Y-%m-%d"), v.topic, v.title));
            }
            if videos.len() > 8 {
                text.push_str("\n  …");
            }
            let choice = if sub.auto { tr!("subs.choice_auto") } else { tr!("subs.choice_inbox") };
            text_dialog(&tr!("subs.save"), format!("{text}\n\n{choice}"));
        }
        Dialog::Input { title, input, .. } => {
            let r = centered(f.area(), 80, 5);
            f.render_widget(Clear, r);
            let block = dialog_block(title);
            let inner = block.inner(r);
            f.render_widget(block, r);
            let [field, _, help] =
                Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Length(1)]).areas(inner);
            input.render(f, field, true);
            f.render_widget(Paragraph::new(tr!("dialog.input").dark_gray()), help);
        }
    }
}

/// Dialog height including line wraps and border.
fn dialog_height(text: &str, width: usize) -> u16 {
    let lines: usize = text.lines().map(|l| wrapped_lines(l, width)).sum();
    lines as u16 + 2
}

/// Lines after wrapping at words; longer words are split.
fn wrapped_lines(line: &str, width: usize) -> usize {
    let (mut lines, mut used) = (1, 0);
    for word in line.split(' ') {
        let len = word.chars().count();
        if used > 0 && used + 1 + len <= width {
            used += 1 + len;
            continue;
        }
        if used > 0 {
            lines += 1;
        }
        let extra = len.saturating_sub(1) / width;
        lines += extra;
        used = len - extra * width;
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialog_heights() {
        assert_eq!(dialog_height("a b\n\nc", 10), 5);
        assert_eq!(wrapped_lines("aaaa bbbb cccc", 9), 2);
        // a long path starts on its own line
        assert_eq!(wrapped_lines(&format!("to {} ok", "x".repeat(25)), 10), 4);
    }
}
