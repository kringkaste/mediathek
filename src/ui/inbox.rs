//! Screen 3: new hits of the subscriptions, waiting for a decision.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::{Cell, Paragraph, Row, Table, Wrap};

use super::panel;
use super::search::{fmt_minutes, info_lines};
use super::widgets::{hints, selected_style};
use crate::app::{App, move_selection};
use crate::db::{Hit, HitStatus};
use crate::subs;

impl App {
    pub fn inbox_key(&mut self, key: KeyEvent) {
        let len = self.data.inbox.len();
        let state = &mut self.inbox_state;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => move_selection(state, len, -1),
            KeyCode::Down | KeyCode::Char('j') => move_selection(state, len, 1),
            KeyCode::PageUp => move_selection(state, len, -15),
            KeyCode::PageDown => move_selection(state, len, 15),
            KeyCode::Char(' ') => {
                if let Some(h) = state.selected().and_then(|i| self.data.inbox.get(i)) {
                    if !self.marked.remove(&h.id) {
                        self.marked.insert(h.id);
                    }
                    move_selection(state, len, 1);
                }
            }
            KeyCode::Char('a') if self.marked.len() == len => self.marked.clear(),
            KeyCode::Char('a') => self.marked = self.data.inbox.iter().map(|h| h.id).collect(),
            KeyCode::Enter => self.queue_hits(),
            KeyCode::Char('x' | 'd') | KeyCode::Delete => {
                let ids: Vec<i64> = self.chosen_hits().iter().map(|h| h.id).collect();
                let r = self.db.resolve_hits(&ids, HitStatus::Dismissed, &[]);
                if self.check(r).is_some() {
                    self.set_status(tr!("inbox.dismissed", count = ids.len()));
                }
                self.refresh();
            }
            _ => {}
        }
    }

    /// The marked hits, or the selected one.
    fn chosen_hits(&self) -> Vec<Hit> {
        let selected = self.inbox_state.selected();
        let chosen = |(i, h): &(usize, &Hit)| {
            if self.marked.is_empty() { selected == Some(*i) } else { self.marked.contains(&h.id) }
        };
        self.data.inbox.iter().enumerate().filter(chosen).map(|(_, h)| h.clone()).collect()
    }

    /// Queues hits with the target settings of their subscription.
    fn queue_hits(&mut self) {
        let hits = self.chosen_hits();
        let plan = |h: &Hit| {
            let sub = self.data.subs.iter().find(|s| s.id == h.sub_id)?;
            Some(subs::plan(sub, &self.cfg.naming, &h.video).map_err(|e| format!("{}: {e}", h.video.title)))
        };
        // oldest first, so that episodes are queued in order
        let items = match hits.iter().rev().filter_map(plan).collect::<Result<Vec<_>, _>>() {
            Ok(i) if i.is_empty() => return,
            Ok(i) => i,
            Err(e) => return self.message(&tr!("common.error"), e),
        };
        let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
        let r = self.db.resolve_hits(&ids, HitStatus::Queued, &items);
        if let Some(n) = self.check(r) {
            self.set_status(tr!("queue.added", count = n));
            if self.data.inbox.len() == ids.len() {
                self.open_queue();
            } else {
                // more to decide: stay here, but start downloading
                let screen = self.screen;
                self.open_queue();
                self.screen = screen;
            }
        }
    }
}

pub fn draw(f: &mut Frame, area: Rect, app: &mut App) -> Line<'static> {
    let [list, info] = Layout::vertical([Constraint::Min(5), Constraint::Length(10)]).areas(area);
    let rows = app.data.inbox.iter().map(|h| {
        Row::new([
            Cell::from(if app.marked.contains(&h.id) { "✔".green().bold() } else { "".into() }),
            Cell::from(h.sub_name.clone().magenta()),
            Cell::from(h.video.date().format("%d.%m.%y").to_string().dark_gray()),
            Cell::from(h.video.channel.clone().blue()),
            Cell::from(fmt_minutes(h.video.duration)),
            Cell::from(h.video.topic.clone().cyan()),
            Cell::from(h.video.title.clone()),
        ])
    });
    let widths = [
        Constraint::Length(1),
        Constraint::Percentage(15),
        Constraint::Length(8),
        Constraint::Length(9),
        Constraint::Length(7),
        Constraint::Percentage(20),
        Constraint::Fill(1),
    ];
    let title = if app.data.inbox.is_empty() {
        tr!("inbox.empty")
    } else {
        tr!("inbox.title", count = app.data.inbox.len(), marked = app.marked.len())
    };
    let table = Table::new(rows, widths).row_highlight_style(selected_style()).block(panel(title, true));
    f.render_stateful_widget(table, list, &mut app.inbox_state);

    let video = app.inbox_state.selected().and_then(|i| app.data.inbox.get(i)).map(|h| &h.video);
    f.render_widget(
        Paragraph::new(info_lines(video)).wrap(Wrap { trim: false }).block(panel(tr!("search.title_info"), false)),
        info,
    );
    hints(&[
        ("Space", &tr!("inbox.hint_mark")),
        ("a", &tr!("inbox.hint_all")),
        ("Enter", &tr!("inbox.hint_download")),
        ("x", &tr!("inbox.hint_dismiss")),
        ("F1–F4", &tr!("common.screens")),
        ("q", &tr!("common.quit")),
    ])
}
