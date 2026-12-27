//! Screen 4: watch and control the download queue.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Gauge, Paragraph, Row, Table};

use super::panel;
use super::widgets::{TextInput, fmt_duration, fmt_size, fmt_speed, hints, selected_style};
use crate::app::{Action, App, Dialog, InputAction, move_selection};
use crate::db::{Download, Progress, Status};
use crate::naming;

impl App {
    pub fn queue_key(&mut self, key: KeyEvent) {
        let len = self.data.downloads.len();
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let state = &mut self.queue_state;
        let selected = state.selected().and_then(|i| self.data.downloads.get(i)).cloned();
        match (key.code, selected) {
            (KeyCode::Up, _) if shift => self.move_download(-1),
            (KeyCode::Down, _) if shift => self.move_download(1),
            (KeyCode::Char('K'), _) => self.move_download(-1),
            (KeyCode::Char('J'), _) => self.move_download(1),
            (KeyCode::Up | KeyCode::Char('k'), _) => move_selection(state, len, -1),
            (KeyCode::Down | KeyCode::Char('j'), _) => move_selection(state, len, 1),
            (KeyCode::PageUp, _) => move_selection(state, len, -15),
            (KeyCode::PageDown, _) => move_selection(state, len, 15),
            (KeyCode::Char('p'), _) => {
                let r = self.db.set_paused(!self.data.paused);
                self.check(r);
            }
            (KeyCode::Char('b'), _) => {
                let current = self.data.limit.map(|l| l.to_string()).unwrap_or_default();
                self.dialog = Some(Dialog::Input {
                    title: tr!("queue.limit_title", default = fmt_limit(self.cfg.network.limit_mbit)),
                    input: TextInput::new(current),
                    action: InputAction::Limit,
                });
            }
            (KeyCode::Char('c'), _) => {
                let r = self.db.clear_finished();
                self.check(r);
            }
            (KeyCode::Char('r'), Some(d)) if !d.status.is_open() => {
                let r = self.db.retry(d.id);
                if self.check(r) == Some(false) {
                    self.set_status(tr!("queue.already_queued"));
                }
            }
            (KeyCode::Char('d') | KeyCode::Delete, Some(d)) => match d.status {
                Status::Running => {
                    let text = tr!("queue.cancel_text", video = d.video.title);
                    self.confirm(&tr!("queue.cancel"), text, Action::CancelDownload(d.id));
                }
                Status::Pending => {
                    let r = self.db.cancel(d.id);
                    self.check(r);
                }
                _ => {
                    let r = self.db.remove(d.id);
                    self.check(r);
                }
            },
            _ => return,
        }
        self.refresh();
    }

    fn move_download(&mut self, delta: isize) {
        let Some(cur) = self.queue_state.selected() else { return };
        let Some(new) = cur.checked_add_signed(delta) else { return };
        if let (Some(a), Some(b)) = (self.data.downloads.get(cur), self.data.downloads.get(new)) {
            let r = self.db.swap(a.id, b.id);
            if self.check(r).is_some() {
                self.queue_state.select(Some(new));
            }
        }
    }
}

fn fmt_limit(mbit: f64) -> String {
    if mbit > 0.0 { format!("{mbit} Mbit/s") } else { tr!("queue.unlimited") }
}

fn ratio(p: &Progress) -> f64 {
    if p.total > 0.0 { (p.seconds / p.total).clamp(0.0, 1.0) } else { 0.0 }
}

/// Remaining seconds, estimated from the average bitrate so far.
fn eta(p: &Progress) -> Option<f64> {
    let remaining = (p.total - p.seconds).max(0.0) * p.bytes as f64 / p.seconds;
    Some(remaining / p.speed).filter(|e| e.is_finite() && *e < 360_000.0)
}

fn status_color(s: Status) -> Color {
    match s {
        Status::Done => Color::Green,
        Status::Running => Color::Cyan,
        Status::Failed => Color::Red,
        Status::Skipped => Color::Yellow,
        Status::Pending => Color::Gray,
    }
}

pub fn draw(f: &mut Frame, area: Rect, app: &mut App) -> Line<'static> {
    let running: Vec<&Download> = app.data.downloads.iter().filter(|d| d.status == Status::Running).collect();
    let bars = running.len().clamp(1, 3) as u16;
    let [summary, current, list, log] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(bars + 2),
        Constraint::Min(5),
        Constraint::Length(9),
    ])
    .areas(area);

    let count = |s: Status| app.data.downloads.iter().filter(|d| d.status == s).count();
    let speed: f64 = running.iter().fold(0.0, |sum, d| sum + d.progress.speed);
    let limit = fmt_limit(app.data.limit.unwrap_or(app.cfg.network.limit_mbit));
    f.render_widget(
        Paragraph::new(tr!(
            "queue.counts",
            pending = count(Status::Pending),
            done = count(Status::Done),
            skipped = count(Status::Skipped),
            failed = count(Status::Failed),
            speed = fmt_speed(speed),
            limit = limit
        )),
        summary,
    );

    let block = panel(tr!("queue.running"), false);
    let inner = block.inner(current);
    f.render_widget(block, current);
    let lines = Layout::vertical(vec![Constraint::Length(1); bars as usize]).split(inner);
    for (d, area) in running.iter().zip(lines.iter()) {
        let [name, bar] = Layout::horizontal([Constraint::Percentage(35), Constraint::Fill(1)]).areas(*area);
        let p = &d.progress;
        f.render_widget(Paragraph::new(d.video.title.clone()), name);
        let eta = eta(p).map(fmt_duration).unwrap_or_else(|| "–".into());
        let label = format!(
            "{:.1}%  ·  {} / {}  ·  {}  ·  {}  ·  {}",
            ratio(p) * 100.0,
            fmt_duration(p.seconds),
            fmt_duration(p.total),
            fmt_size(p.bytes),
            fmt_speed(p.speed),
            tr!("queue.eta", eta = eta)
        );
        f.render_widget(Gauge::default().gauge_style(Style::default().fg(Color::Blue)).ratio(ratio(p)).label(label), bar);
    }

    let rows = app.data.downloads.iter().enumerate().map(|(i, d)| {
        let status = if d.status == Status::Running {
            format!("{} {:.0}%", d.status.symbol(), ratio(&d.progress) * 100.0)
        } else {
            format!("{} {}", d.status.symbol(), d.status.label())
        };
        Row::new([
            Cell::from((i + 1).to_string()),
            Cell::from(Span::styled(status, Style::default().fg(status_color(d.status)))),
            Cell::from(Line::from(vec![d.video.topic.clone().cyan(), format!("  {}", d.video.title).into()])),
            Cell::from(naming::display_rel(&d.dest, &d.base)),
            Cell::from(if d.progress.bytes > 0 { fmt_size(d.progress.bytes) } else { String::new() }),
            Cell::from(d.message.clone().unwrap_or_default()),
        ])
    });
    let widths = [
        Constraint::Length(3),
        Constraint::Length(15),
        Constraint::Percentage(30),
        Constraint::Percentage(30),
        Constraint::Length(9),
        Constraint::Fill(1),
    ];
    let header = Row::new([
        "#".to_string(),
        "Status".into(),
        tr!("queue.col_video"),
        tr!("queue.col_target"),
        tr!("queue.col_size"),
        tr!("queue.col_message"),
    ])
    .style(Style::default().fg(Color::Yellow).bold());
    let table = Table::new(rows, widths)
        .header(header)
        .row_highlight_style(selected_style())
        .block(panel(tr!("queue.title", count = app.data.downloads.len()), true));
    f.render_stateful_widget(table, list, &mut app.queue_state);

    let selected = app.queue_state.selected().and_then(|i| app.data.downloads.get(i));
    let title = match selected.and_then(|d| d.log.as_ref()) {
        Some(p) => format!("Log – {}", p.display()),
        None => "Log".into(),
    };
    let height = log.height.saturating_sub(2) as usize;
    let skip = app.data.log.len().saturating_sub(height);
    let lines: Vec<Line> = app.data.log.iter().skip(skip).map(|l| Line::from(l.clone().dark_gray())).collect();
    f.render_widget(Paragraph::new(lines).block(panel(title, false)), log);

    let pause = if app.data.paused { tr!("queue.hint_resume") } else { tr!("queue.hint_pause") };
    hints(&[
        ("K/J ⇧↑↓", &tr!("common.move")),
        ("d", &tr!("queue.hint_cancel")),
        ("r", &tr!("queue.hint_retry")),
        ("p", &pause),
        ("b", &tr!("queue.hint_limit")),
        ("c", &tr!("queue.hint_clear")),
        ("F1–F4", &tr!("common.screens")),
        ("q", &tr!("common.quit")),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remaining_time() {
        let p = Progress { seconds: 60.0, total: 240.0, bytes: 30_000_000, speed: 1_000_000.0 };
        assert_eq!((ratio(&p), eta(&p)), (0.25, Some(90.0)));
        assert_eq!(eta(&Progress::default()), None);
    }
}
