//! Screen 1: search and add videos to the job in order.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, List, ListItem, Paragraph, Row, Table, Wrap};

use super::panel;
use super::subs::SubForm;
use super::widgets::{fmt_duration, fmt_size, hints, selected_style};
use crate::api::{Quality, Video};
use crate::app::{App, Focus, NameMode, Screen, move_selection};
use crate::db::Subscription;
use crate::episode;
use crate::joblist::{self, JobEntry};

impl App {
    pub fn search_key(&mut self, key: KeyEvent) {
        if self.focus == Focus::Input {
            return self.input_key(key);
        }
        match key.code {
            KeyCode::Char('/') => self.focus = Focus::Input,
            KeyCode::Tab => self.set_focus(if self.focus == Focus::Results { Focus::Job } else { Focus::Input }),
            KeyCode::BackTab => self.set_focus(if self.focus == Focus::Results { Focus::Input } else { Focus::Results }),
            KeyCode::Char('n') => self.goto_target(),
            KeyCode::Char('s') => self.insert_season_break(),
            KeyCode::Char('S') => self.subscribe(),
            KeyCode::Char('v') => {
                self.search.variants = !self.search.variants;
                if self.search.query.is_some() {
                    self.start_search(false);
                }
            }
            KeyCode::Char('f') if self.cfg.search.filter.trim().is_empty() => self.set_status(tr!("search.no_filter")),
            KeyCode::Char('f') => {
                self.search.unfiltered = !self.search.unfiltered;
                if self.search.query.is_some() {
                    self.start_search(false);
                }
            }
            _ if self.focus == Focus::Results => self.results_key(key),
            _ => self.joblist_key(key),
        }
    }

    fn set_focus(&mut self, focus: Focus) {
        self.focus = focus;
        if focus == Focus::Job && self.job_state.selected().is_none() && !self.job.is_empty() {
            self.job_state.select(Some(0));
        }
    }

    fn input_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => self.start_search(false),
            KeyCode::Tab | KeyCode::Down | KeyCode::Esc => self.focus = Focus::Results,
            KeyCode::BackTab => self.set_focus(Focus::Job),
            _ => {
                self.search.input.handle(&key);
            }
        }
    }

    fn results_key(&mut self, key: KeyEvent) {
        let len = self.search.results.len();
        let table = &mut self.search.table;
        match key.code {
            KeyCode::Up if table.selected().unwrap_or(0) == 0 => self.focus = Focus::Input,
            KeyCode::Up | KeyCode::Char('k') => move_selection(table, len, -1),
            KeyCode::Down | KeyCode::Char('j') => move_selection(table, len, 1),
            KeyCode::PageUp => move_selection(table, len, -15),
            KeyCode::PageDown => move_selection(table, len, 15),
            KeyCode::Home => move_selection(table, len, isize::MIN / 2),
            KeyCode::End => move_selection(table, len, isize::MAX / 2),
            KeyCode::Char(' ') | KeyCode::Enter => {
                if let Some(v) = table.selected().and_then(|i| self.search.results.get(i)).cloned() {
                    match self.job_position(&v) {
                        // again: remove it
                        Some(i) => {
                            self.job.remove(i);
                        }
                        None => self.job.push(JobEntry::Video(Box::new(v))),
                    }
                    move_selection(&mut self.search.table, len, 1);
                }
            }
            KeyCode::Char('a') => {
                // oldest first, the usual order of episodes
                let new: Vec<_> =
                    self.search.results.iter().rev().filter(|v| self.job_position(v).is_none()).cloned().collect();
                self.set_status(tr!("search.added", count = new.len()));
                self.job.extend(new.into_iter().map(|v| JobEntry::Video(Box::new(v))));
            }
            KeyCode::Char('m') => self.start_search(true),
            _ => {}
        }
    }

    fn job_position(&self, v: &Video) -> Option<usize> {
        self.job.iter().position(|e| e.video().is_some_and(|j| j.id == v.id))
    }

    /// Inserts a season break: after the selected entry in the job list,
    /// otherwise at the end.
    fn insert_season_break(&mut self) {
        if self.job.is_empty() {
            return self.set_status(tr!("search.break_needs_videos"));
        }
        let pos = match (self.focus, self.job_state.selected()) {
            (Focus::Job, Some(i)) => (i + 1).min(self.job.len()),
            _ => self.job.len(),
        };
        self.job.insert(pos, JobEntry::SeasonBreak);
        if self.focus == Focus::Job {
            self.job_state.select(Some(pos));
        }
        let season = joblist::season_after_break(&self.job, pos, self.start_season());
        self.set_status(tr!("search.break_added", season = season));
    }

    fn joblist_key(&mut self, key: KeyEvent) {
        let len = self.job.len();
        if len == 0 {
            return;
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let cur = self.job_state.selected().unwrap_or(0).min(len - 1);
        match key.code {
            KeyCode::Up if shift => self.move_job(cur, -1),
            KeyCode::Down if shift => self.move_job(cur, 1),
            KeyCode::Char('K') => self.move_job(cur, -1),
            KeyCode::Char('J') => self.move_job(cur, 1),
            KeyCode::Up | KeyCode::Char('k') => self.job_state.select(Some(cur.saturating_sub(1))),
            KeyCode::Down | KeyCode::Char('j') => self.job_state.select(Some((cur + 1).min(len - 1))),
            KeyCode::Home => self.job_state.select(Some(0)),
            KeyCode::End => self.job_state.select(Some(len - 1)),
            KeyCode::Char('d') | KeyCode::Delete | KeyCode::Backspace => {
                self.job.remove(cur);
                let len = self.job.len();
                self.job_state.select((len > 0).then(|| cur.min(len - 1)));
            }
            KeyCode::Char('D') => {
                self.job.clear();
                self.job_state.select(None);
            }
            _ => {}
        }
    }

    fn move_job(&mut self, cur: usize, delta: isize) {
        if let Some(new) = cur.checked_add_signed(delta).filter(|n| *n < self.job.len()) {
            self.job.swap(cur, new);
            self.job_state.select(Some(new));
        }
    }

    fn goto_target(&mut self) {
        if !self.has_job() {
            return self.set_status(tr!("search.job_empty"));
        }
        // Numbers in the titles suggest a series
        let numbered = joblist::videos(&self.job).any(|v| episode::number(&v.title).is_some())
            || self.job.contains(&JobEntry::SeasonBreak);
        // Movie mode is chosen by hand and stays until the job starts
        if self.target.mode != NameMode::Movie {
            self.target.set_mode(if numbered { NameMode::Numbered } else { NameMode::Dated });
        }
        self.screen = Screen::Target;
    }

    /// New subscription from the current search terms.
    fn subscribe(&mut self) {
        let query = self.search.input.value.trim().to_string();
        let sub = Subscription {
            name: query.replace(['#', '+', '!', '*', '"'], ""),
            query,
            variants: self.search.variants,
            dir: self.target.fields[0].value.clone(),
            quality: self.cfg.download.quality,
            active: true,
            ..Subscription::default()
        };
        self.sub_form = Some(SubForm::new(sub));
        self.screen = Screen::Subs;
    }
}

pub fn draw(f: &mut Frame, area: Rect, app: &mut App) -> Line<'static> {
    let [top, main] = Layout::vertical([Constraint::Length(4), Constraint::Min(5)]).areas(area);
    let [left, right] = Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)]).areas(main);
    let [joblist, info] = Layout::vertical([Constraint::Min(5), Constraint::Length(13)]).areas(right);

    // Input
    let block = panel(tr!("search.title"), app.focus == Focus::Input);
    let inner = block.inner(top);
    f.render_widget(block, top);
    let [field, help] = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(inner);
    app.search.input.render(f, field, app.focus == Focus::Input && app.dialog.is_none());
    f.render_widget(Paragraph::new(tr!("search.help").dark_gray()), help);

    // Results
    let s = &mut app.search;
    let rows = s.results.iter().map(|v| {
        let pos = joblist::videos(&app.job).position(|j| j.id == v.id);
        Row::new(vec![
            Cell::from(pos.map(|i| format!("{:>3}", i + 1)).unwrap_or_default().green().bold()),
            Cell::from(v.date().format("%d.%m.%y").to_string().dark_gray()),
            Cell::from(v.channel.clone().blue()),
            Cell::from(fmt_minutes(v.duration)),
            Cell::from(Line::from(vec![Span::raw(v.topic.clone()).cyan(), Span::raw(format!("  {}", v.title))])),
        ])
    });
    let mut title = match (&s.query, &s.error) {
        (_, Some(e)) => format!("{}: {e}", tr!("common.error")),
        (None, _) => tr!("search.results"),
        _ => {
            let mut t = tr!("search.results_count", shown = s.results.len());
            if s.hidden > 0 {
                t.push_str(&format!(", {}", tr!("search.hidden", count = s.hidden)));
            }
            if s.next < s.total {
                t.push_str(&format!(", {}", tr!("search.not_loaded", count = s.total - s.next)));
            }
            t
        }
    };
    if s.busy {
        title = format!("{title} – {}", tr!("search.busy"));
    }
    let filter = app.cfg.search.filter.trim();
    if !filter.is_empty() {
        let state = if s.unfiltered { tr!("search.filter_off") } else { tr!("search.filter_on", filter = filter) };
        title = format!("{title} – {state}");
    }
    if s.variants {
        title = format!("{title} – {}", tr!("search.with_variants"));
    }
    let widths =
        [Constraint::Length(3), Constraint::Length(8), Constraint::Length(9), Constraint::Length(7), Constraint::Fill(1)];
    let table = Table::new(rows, widths)
        .row_highlight_style(selected_style())
        .block(panel(title, app.focus == Focus::Results));
    f.render_stateful_widget(table, left, &mut s.table);

    // Job
    let start_season = app.start_season();
    let start_index = app.target.fields[3].value.trim().parse().unwrap_or(1);
    let numbers = joblist::numbers(&app.job, start_season, start_index);
    let mut season = start_season;
    let mut numbers = numbers.iter();
    let items: Vec<ListItem> = app
        .job
        .iter()
        .map(|e| match e {
            JobEntry::Video(v) => {
                let (s, i) = numbers.next().copied().unwrap_or_default();
                // numbers from the title in green, counted ones in gray
                let color = if episode::number(&v.title).is_some() { Color::Green } else { Color::DarkGray };
                ListItem::new(Line::from(vec![
                    Span::styled(format!("S{s:02}E{i:02} "), Style::default().fg(color)),
                    Span::raw(episode::clean(&v.title)),
                    Span::styled(format!("  {}", v.topic), Style::default().fg(Color::DarkGray)),
                ]))
            }
            JobEntry::SeasonBreak => {
                season = season.saturating_add(1);
                ListItem::new(Line::from(format!("──────── {} ────────", tr!("common.season", n = season)).magenta().bold()))
            }
        })
        .collect();
    let title = tr!("search.title_job", count = joblist::videos(&app.job).count());
    let list = List::new(items)
        .block(panel(title, app.focus == Focus::Job))
        .highlight_style(selected_style())
        .highlight_symbol("▌");
    f.render_stateful_widget(list, joblist, &mut app.job_state);

    // Info about the selected video
    let video = match app.focus {
        Focus::Job => app.job_state.selected().and_then(|i| app.job.get(i)).and_then(JobEntry::video),
        _ => app.search.table.selected().and_then(|i| app.search.results.get(i)),
    };
    f.render_widget(
        Paragraph::new(info_lines(video)).wrap(Wrap { trim: false }).block(panel(tr!("search.title_info"), false)),
        info,
    );

    match app.focus {
        Focus::Input => hints(&[
            ("Enter", &tr!("search.hint_search")),
            ("Tab", &tr!("search.hint_results")),
            ("F1–F4", &tr!("common.screens")),
            ("Ctrl+C", &tr!("common.quit")),
        ]),
        Focus::Results => hints(&[
            ("Space", &tr!("search.hint_add")),
            ("a", &tr!("search.hint_all")),
            ("m", &tr!("search.hint_more")),
            ("v", &tr!("search.hint_variants")),
            ("f", &tr!("search.hint_filter")),
            ("s", &tr!("search.hint_break")),
            ("S", &tr!("search.hint_subscribe")),
            ("/", &tr!("search.hint_search")),
            ("Tab", &tr!("search.hint_job")),
            ("n", &tr!("common.next")),
            ("q", &tr!("common.quit")),
        ]),
        Focus::Job => hints(&[
            ("K/J ⇧↑↓", &tr!("common.move")),
            ("d", &tr!("common.remove")),
            ("s", &tr!("search.hint_break")),
            ("D", &tr!("search.hint_clear")),
            ("Tab", &tr!("search.hint_search")),
            ("n", &tr!("common.next")),
            ("q", &tr!("common.quit")),
        ]),
    }
}

pub fn fmt_minutes(secs: u64) -> String {
    if secs == 0 { "–".into() } else { format!("{} min", secs.div_ceil(60)) }
}

pub fn info_lines(video: Option<&Video>) -> Vec<Line<'static>> {
    let Some(v) = video else {
        return vec![Line::from(tr!("info.none").dark_gray())];
    };
    let line = |label: String, value: String| Line::from(format!("{label:<12}{value}"));
    let mut available: Vec<String> = Vec::new();
    for (q, url) in [(Quality::Hd, &v.url_video_hd), (Quality::Normal, &v.url_video), (Quality::Low, &v.url_video_low)] {
        if !url.is_empty() {
            available.push(q.label());
        }
    }
    let size = if v.size > 0 { fmt_size(v.size) } else { "?".into() };
    vec![
        Line::from(v.title.clone().bold()),
        Line::from(format!("{} · {}", v.channel, v.topic).cyan()),
        line(tr!("info.date"), v.date().format("%d.%m.%Y %H:%M").to_string()),
        line(tr!("info.duration"), format!("{}   {size}", fmt_duration(v.duration as f64))),
        line(tr!("info.quality"), available.join(", ")),
        line(tr!("info.subtitles"), if v.url_subtitle.is_empty() { tr!("common.no") } else { tr!("common.yes") }),
        Line::from(v.description.replace('\n', " ").dark_gray()),
    ]
}
