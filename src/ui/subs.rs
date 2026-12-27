//! Screen 2: subscriptions (saved searches).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Cell, Clear, Paragraph, Row, Table};

use super::widgets::{TextInput, centered, hints, selected_style};
use super::{dialog_block, panel, target};
use crate::api::{Quality, Query, Video};
use crate::app::{Action, App, move_selection};
use crate::db::Subscription;
use crate::{naming, subs};

const DIR: usize = 2;
const MODE: usize = 4;
const QUALITY: usize = 5;
const VARIANTS: usize = 6;
const FIELDS: usize = 7;

/// Form for a new or existing subscription.
pub struct SubForm {
    /// Original values; `id` 0 = new.
    sub: Subscription,
    /// 0 name, 1 query, 2 directory, 3 template; then 4 mode, 5 quality, 6 variants
    focus: usize,
    inputs: [TextInput; 4],
    auto: bool,
    quality: Quality,
    variants: bool,
    /// Searching for the current hits.
    pub busy: bool,
}

impl SubForm {
    pub fn new(sub: Subscription) -> Self {
        Self {
            focus: 0,
            inputs: [&sub.name, &sub.query, &sub.dir, &sub.template].map(TextInput::new),
            auto: sub.auto,
            quality: sub.quality,
            variants: sub.variants,
            busy: false,
            sub,
        }
    }

    fn label(field: usize) -> String {
        match field {
            0 => tr!("subs.label_name"),
            1 => tr!("subs.label_query"),
            DIR => tr!("target.label_dir"),
            3 => tr!("target.label_template"),
            MODE => tr!("subs.label_mode"),
            QUALITY => tr!("target.label_quality"),
            _ => tr!("subs.label_variants"),
        }
    }

    fn toggle(&mut self) {
        match self.focus {
            MODE => self.auto = !self.auto,
            QUALITY => self.quality = self.quality.next(),
            VARIANTS => self.variants = !self.variants,
            _ => {}
        }
    }

    /// Checks the input.
    fn finish(&self) -> Result<Subscription, String> {
        let [name, query, dir, template] = [0, 1, 2, 3].map(|i| self.inputs[i].value.trim().to_string());
        if name.is_empty() {
            return Err(tr!("subs.missing_name"));
        }
        Query::parse(&query)?;
        // absolute, because the service runs as a different user
        let dir = naming::target_dir(&dir)?.display().to_string();
        if !template.is_empty() {
            naming::check_template(&template)?;
        }
        Ok(Subscription {
            name,
            query,
            dir,
            template,
            auto: self.auto,
            quality: self.quality,
            variants: self.variants,
            ..self.sub.clone()
        })
    }
}

impl App {
    pub fn subs_key(&mut self, key: KeyEvent) {
        if self.target.picker.is_some() {
            if let Some(dir) = self.picker_key(key)
                && let Some(form) = self.sub_form.as_mut()
            {
                form.inputs[DIR].set(dir.display().to_string());
            }
            return;
        }
        if self.sub_form.is_some() {
            return self.sub_form_key(key);
        }
        let len = self.data.subs.len();
        let selected = self.subs_state.selected().and_then(|i| self.data.subs.get(i)).cloned();
        match (key.code, selected) {
            (KeyCode::Char('n'), _) => {
                self.sub_form = Some(SubForm::new(Subscription {
                    dir: self.target.fields[0].value.clone(),
                    quality: self.cfg.download.quality,
                    active: true,
                    ..Subscription::default()
                }));
            }
            (KeyCode::Char('R'), _) => self.run_subs(None),
            (KeyCode::Up | KeyCode::Char('k'), _) => move_selection(&mut self.subs_state, len, -1),
            (KeyCode::Down | KeyCode::Char('j'), _) => move_selection(&mut self.subs_state, len, 1),
            (KeyCode::Char('r'), Some(s)) => self.run_subs(Some(s.id)),
            (KeyCode::Enter | KeyCode::Char('e'), Some(s)) => self.sub_form = Some(SubForm::new(s)),
            (KeyCode::Char(' ' | 'p'), Some(s)) => {
                let r = self.db.save_subscription(&Subscription { active: !s.active, ..s });
                self.check(r);
                self.refresh();
            }
            (KeyCode::Char('d') | KeyCode::Delete, Some(s)) => {
                self.confirm(&tr!("subs.delete"), tr!("subs.delete_text", name = s.name), Action::DeleteSub(s.id));
            }
            _ => {}
        }
    }

    fn sub_form_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(form) = self.sub_form.as_mut() else { return };
        match key.code {
            KeyCode::Esc => self.sub_form = None,
            _ if form.busy => {}
            KeyCode::F(10) => self.finish_sub(),
            KeyCode::Char('s') if ctrl => self.finish_sub(),
            KeyCode::Up | KeyCode::BackTab => form.focus = (form.focus + FIELDS - 1) % FIELDS,
            KeyCode::Down | KeyCode::Tab => form.focus = (form.focus + 1) % FIELDS,
            KeyCode::Enter if form.focus == DIR => {
                let dir = form.inputs[DIR].value.clone();
                self.open_picker(&dir);
            }
            KeyCode::Enter => form.focus = (form.focus + 1) % FIELDS,
            KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right if form.focus >= MODE => form.toggle(),
            _ => {
                if let Some(i) = form.inputs.get_mut(form.focus) {
                    i.handle(&key);
                }
            }
        }
    }

    fn finish_sub(&mut self) {
        let Some(form) = self.sub_form.as_mut() else { return };
        match form.finish() {
            Err(e) => self.message(&tr!("common.error"), e),
            // Different terms: ask what to do with the hits that exist already
            Ok(s) if s.id == 0 || (&s.query, s.variants) != (&form.sub.query, form.sub.variants) => {
                form.busy = true;
                self.preview_sub(s);
            }
            Ok(s) => self.save_sub(s, &[], true),
        }
    }

    /// Saves a subscription; `take` reports the current hits, otherwise only
    /// future ones count.
    pub fn save_sub(&mut self, mut sub: Subscription, videos: &[Video], take: bool) {
        let mut save = || {
            sub.id = self.db.save_subscription(&sub)?;
            if take {
                return Ok(subs::store(&self.db, &self.cfg.naming, &sub, videos)?.len());
            }
            subs::ignore(&self.db, sub.id, videos).map(|()| 0)
        };
        let r = save();
        if let Some(n) = self.check(r) {
            self.sub_form = None;
            self.set_status(tr!("subs.saved", name = sub.name, new = n));
        }
        self.refresh();
    }
}

pub fn draw(f: &mut Frame, area: Rect, app: &mut App) -> Line<'static> {
    let rows = app.data.subs.iter().map(|s| {
        let state = if s.active { "●".green() } else { "⏸".yellow() };
        let last = match s.last_run.and_then(|t| chrono::DateTime::from_timestamp(t, 0)) {
            Some(t) => t.with_timezone(&chrono::Local).format("%d.%m. %H:%M").to_string(),
            None => "–".into(),
        };
        let row = Row::new([
            Cell::from(state),
            Cell::from(s.name.clone()),
            Cell::from(s.query.clone().cyan()),
            Cell::from(mode_label(s.auto)),
            Cell::from(last),
            Cell::from(match &s.error {
                Some(e) => e.clone().red(),
                None => s.dir.clone().dark_gray(),
            }),
        ]);
        if s.active { row } else { row.style(Style::default().fg(Color::DarkGray)) }
    });
    let widths = [
        Constraint::Length(1),
        Constraint::Percentage(20),
        Constraint::Percentage(25),
        Constraint::Length(12),
        Constraint::Length(12),
        Constraint::Fill(1),
    ];
    let header = Row::new([
        String::new(),
        tr!("subs.label_name"),
        tr!("subs.label_query"),
        tr!("subs.label_mode"),
        tr!("subs.col_last"),
        tr!("target.label_dir"),
    ])
    .style(Style::default().fg(Color::Yellow).bold());
    let mut title = tr!("subs.title", count = app.data.subs.len());
    if app.subs_busy {
        title = format!("{title} – {}", tr!("search.busy"));
    }
    let table = Table::new(rows, widths)
        .header(header)
        .row_highlight_style(selected_style())
        .block(panel(title, app.sub_form.is_none()));
    f.render_stateful_widget(table, area, &mut app.subs_state);

    if let Some(form) = &app.sub_form {
        draw_form(f, area, form, app.dialog.is_none() && app.target.picker.is_none());
        if let Some(p) = app.target.picker.as_mut() {
            return target::draw_picker(f, area, p);
        }
        return hints(&[
            ("↑↓/Tab", &tr!("target.hint_field")),
            ("Enter", &if form.focus == DIR { tr!("target.hint_choose_dir") } else { tr!("target.hint_field") }),
            ("Space", &tr!("subs.hint_toggle")),
            ("F10/Ctrl+S", &tr!("subs.hint_save")),
            ("Esc", &tr!("common.cancel")),
        ]);
    }
    hints(&[
        ("n", &tr!("subs.hint_new")),
        ("Enter", &tr!("subs.hint_edit")),
        ("Space", &tr!("subs.hint_pause")),
        ("r", &tr!("subs.hint_run")),
        ("R", &tr!("subs.hint_run_all")),
        ("d", &tr!("common.remove")),
        ("q", &tr!("common.quit")),
    ])
}

fn mode_label(auto: bool) -> String {
    if auto { tr!("subs.mode_auto") } else { tr!("subs.mode_inbox") }
}

fn draw_form(f: &mut Frame, area: Rect, form: &SubForm, active: bool) {
    let r = centered(area, 120, 12);
    f.render_widget(Clear, r);
    let mut title = if form.sub.id == 0 { tr!("subs.title_new") } else { tr!("subs.title_edit") };
    if form.busy {
        title = format!("{title} – {}", tr!("search.busy"));
    }
    let block = dialog_block(&title);
    let inner = block.inner(r);
    f.render_widget(block, r);
    let rows = Layout::vertical([Constraint::Length(1); 10]).split(inner);
    for i in 0..FIELDS {
        let [l, v] = Layout::horizontal([Constraint::Length(18), Constraint::Min(10)]).areas(rows[i]);
        let focused = active && form.focus == i;
        let style = if focused { Style::default().fg(Color::Yellow).bold() } else { Style::default() };
        f.render_widget(Paragraph::new(format!("{}:", SubForm::label(i))).style(style), l);
        let value = match i {
            MODE => mode_label(form.auto),
            QUALITY => form.quality.label(),
            VARIANTS if form.variants => tr!("common.yes"),
            VARIANTS => tr!("common.no"),
            _ => {
                form.inputs[i].render(f, v, focused);
                continue;
            }
        };
        let style = if focused { Style::default().bg(Color::DarkGray) } else { Style::default() };
        f.render_widget(Paragraph::new(format!("‹ {value} ›")).style(style), v);
    }
    f.render_widget(Paragraph::new(tr!("search.help").dark_gray()), rows[8]);
    f.render_widget(Paragraph::new(tr!("subs.help").dark_gray()), rows[9]);
}
