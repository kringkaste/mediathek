//! Target directory and naming scheme with live preview.

use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::Span;
use ratatui::text::Line;
use ratatui::widgets::{Cell, Clear, List, ListItem, Paragraph, Row, Table};

use super::widgets::{TextInput, centered, hints, selected_style};
use super::{dialog_block, panel};
use crate::app::{Action, App, Dialog, InputAction, NameMode, Screen, TargetForm, move_selection};
use crate::db::NewDownload;
use crate::fsbrowser::FileBrowser;
use crate::joblist;
use crate::naming::{self, Conflict, NameContext, PlannedName};

impl App {
    pub fn target_key(&mut self, key: KeyEvent) {
        if self.target.picker.is_some() {
            if let Some(dir) = self.picker_key(key) {
                self.target.fields[0].set(dir.display().to_string());
                self.target.focus = 0;
                self.target.move_focus(1);
            }
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let len = joblist::videos(&self.job).count();
        let t = &mut self.target;
        match key.code {
            KeyCode::Esc => self.screen = Screen::Search,
            KeyCode::F(10) => self.request_start(),
            KeyCode::Char('g') if ctrl => self.request_start(),
            KeyCode::F(5) => t.set_mode(t.mode.next()),
            KeyCode::Char('f') if ctrl => t.set_mode(t.mode.next()),
            KeyCode::F(6) => t.quality = t.quality.next(),
            KeyCode::Char('o') if ctrl => t.quality = t.quality.next(),
            // List of titles
            KeyCode::Up if t.focus == 5 && t.preview.selected().unwrap_or(0) > 0 => move_selection(&mut t.preview, len, -1),
            KeyCode::Down if t.focus == 5 => move_selection(&mut t.preview, len, 1),
            KeyCode::PageUp if t.focus == 5 => move_selection(&mut t.preview, len, -10),
            KeyCode::PageDown if t.focus == 5 => move_selection(&mut t.preview, len, 10),
            KeyCode::Enter if t.focus == 5 => {
                let video = t.preview.selected().and_then(|i| joblist::videos(&self.job).nth(i));
                if let Some(v) = video {
                    let title = t.title(v);
                    self.dialog = Some(Dialog::Input {
                        title: tr!("target.title_for", video = v.title),
                        input: TextInput::new(title),
                        action: InputAction::Title(v.id.clone()),
                    });
                }
            }
            KeyCode::Up | KeyCode::BackTab => t.move_focus(-1),
            KeyCode::Down | KeyCode::Tab => t.move_focus(1),
            KeyCode::PageUp => scroll(&mut t.preview, len, -10),
            KeyCode::PageDown => scroll(&mut t.preview, len, 10),
            KeyCode::Enter if t.focus == 0 => {
                let dir = t.fields[0].value.clone();
                self.open_picker(&dir);
            }
            KeyCode::Enter => t.move_focus(1),
            _ => {
                if let Some(field) = t.fields.get_mut(t.focus) {
                    field.handle(&key);
                }
            }
        }
    }

    /// Keys of the directory picker. Returns the chosen directory.
    pub fn picker_key(&mut self, key: KeyEvent) -> Option<PathBuf> {
        let p = self.target.picker.as_mut()?;
        let mut chosen = None;
        match key.code {
            KeyCode::Esc => self.target.picker = None,
            KeyCode::Up | KeyCode::Char('k') => p.move_by(-1),
            KeyCode::Down | KeyCode::Char('j') => p.move_by(1),
            KeyCode::PageUp => p.move_by(-15),
            KeyCode::PageDown => p.move_by(15),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => p.enter(),
            KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h') => p.up(),
            KeyCode::Char('.') => {
                p.show_hidden = !p.show_hidden;
                p.reload();
            }
            KeyCode::Char(' ') => {
                chosen = Some(match p.selected() {
                    Some(e) if e.name != ".." => e.path.clone(),
                    _ => p.cwd.clone(),
                });
            }
            KeyCode::Char('s') => chosen = Some(p.cwd.clone()),
            KeyCode::Char('c') => {
                let parent = p.cwd.clone();
                self.dialog = Some(Dialog::Input {
                    title: tr!("target.new_dir_in", dir = parent.display()),
                    input: TextInput::default(),
                    action: InputAction::CreateDir(parent),
                });
            }
            _ => {}
        }
        if chosen.is_some() {
            self.target.picker = None;
        }
        chosen
    }

    /// Values for the templates in job order.
    fn name_contexts(&self) -> Result<Vec<NameContext>, String> {
        let t = &self.target;
        let numbers = if t.mode == NameMode::Numbered {
            let season = t.fields[2].value.trim().parse().map_err(|_| tr!("target.season_nan"))?;
            let start = t.fields[3].value.trim().parse().map_err(|_| tr!("target.episode_nan"))?;
            joblist::numbers(&self.job, season, start).into_iter().map(Some).collect()
        } else {
            vec![None; self.job.len()]
        };
        // The field is hidden for movies
        let series = if t.mode == NameMode::Movie { "" } else { t.fields[1].value.trim() };
        Ok(joblist::videos(&self.job)
            .zip(numbers)
            .map(|(v, number)| {
                let mut ctx = NameContext::new(v, number);
                if !series.is_empty() {
                    ctx.topic = series.into();
                }
                ctx.title = t.title(v);
                ctx
            })
            .collect())
    }

    fn plan(&self, dir: &Path) -> Result<Vec<PlannedName>, String> {
        let template = &self.target.fields[4].value;
        Ok(naming::plan(&self.name_contexts()?, dir, template, self.cfg.naming.windows_safe))
    }

    /// Validates the form and builds the queue entries.
    pub fn planned_downloads(&self) -> Result<Vec<NewDownload>, String> {
        let base = naming::target_dir(&self.target.fields[0].value)?;
        let mut out = Vec::new();
        for (v, p) in joblist::videos(&self.job).zip(self.plan(&base)?) {
            let dest = p.dest.map_err(|e| format!("{}: {e}", v.title))?;
            if p.conflict == Some(Conflict::Duplicate) {
                return Err(tr!("target.duplicate_name", name = naming::display_rel(&dest, &base)));
            }
            out.push(NewDownload { video: v.clone(), base: base.clone(), dest, quality: self.target.quality });
        }
        Ok(out)
    }

    fn request_start(&mut self) {
        let items = match self.planned_downloads() {
            Ok(x) => x,
            Err(e) => return self.message(&tr!("target.job_incomplete"), e),
        };
        let Some(dir) = items.first().map(|d| d.base.clone()) else { return };
        let mut text = tr!("target.confirm", count = items.len(), dir = dir.display());
        let size: u64 = items.iter().map(|d| d.video.size).sum();
        if size > 0 {
            // the index only knows the size of the normal quality
            text.push_str(&format!("\n{}", tr!("target.confirm_size", size = super::widgets::fmt_size(size))));
        }
        if !dir.exists() {
            text.push_str(&format!("\n{}", tr!("target.confirm_create")));
        }
        let exists = items.iter().filter(|d| d.dest.exists()).count();
        if exists > 0 {
            text.push_str(&format!("\n\n⚠ {}", tr!("target.confirm_exists", count = exists)));
        }
        self.confirm(&tr!("common.start"), text, Action::StartJob);
    }
}

fn scroll(state: &mut ratatui::widgets::TableState, len: usize, delta: isize) {
    *state.offset_mut() = state.offset().saturating_add_signed(delta).min(len.saturating_sub(1));
}

pub fn draw(f: &mut Frame, area: Rect, app: &mut App) -> Line<'static> {
    let [form, preview] = Layout::vertical([Constraint::Length(9), Constraint::Min(4)]).areas(area);

    // Form
    let title = match app.target.mode {
        NameMode::Numbered => tr!("target.title_numbered"),
        NameMode::Dated => tr!("target.title_dated"),
        NameMode::Movie => tr!("target.title_movie"),
    };
    let block = panel(title, app.target.focus != 5);
    let inner = block.inner(form);
    f.render_widget(block, form);
    let rows = Layout::vertical([Constraint::Length(1); 7]).split(inner);
    let visible = app.target.focus_order().iter().copied().filter(|i| *i < 5);
    let mut row = 0;
    for i in visible {
        let [l, v] = Layout::horizontal([Constraint::Length(18), Constraint::Min(10)]).areas(rows[row]);
        let focused = app.target.focus == i && app.target.picker.is_none() && app.dialog.is_none();
        let style = if focused { Style::default().fg(Color::Yellow).bold() } else { Style::default() };
        f.render_widget(Paragraph::new(Span::styled(format!("{}:", TargetForm::label(i)), style)), l);
        app.target.fields[i].render(f, v, focused);
        row += 1;
    }
    f.render_widget(Paragraph::new(format!("{:<18}{}", format!("{}:", tr!("target.label_quality")), app.target.quality.label())), rows[row]);
    let help = match app.target.mode {
        NameMode::Numbered => tr!("target.help_numbered"),
        NameMode::Dated | NameMode::Movie => tr!("target.help_dated"),
    };
    f.render_widget(Paragraph::new(help.dark_gray()), rows[6]);

    // Preview
    let dir = naming::target_dir(&app.target.fields[0].value);
    let base = dir.clone().unwrap_or_default();
    let (rows, widths, title) = match app.plan(&base) {
        Err(e) => (vec![Row::new([Cell::from(e.red().bold())])], vec![Constraint::Fill(1)], tr!("target.preview")),
        Ok(planned) => {
            let conflicts = planned.iter().filter(|p| p.conflict.is_some() || p.dest.is_err()).count();
            let rows = joblist::videos(&app.job).zip(&planned).enumerate().map(|(i, (v, p))| {
                let (dest, status) = match (&p.dest, &p.conflict) {
                    (Err(e), _) => (e.clone().red(), "".into()),
                    (Ok(d), None) => (naming::display_rel(d, &base).into(), tr!("target.new").green()),
                    (Ok(d), Some(Conflict::Exists)) => (naming::display_rel(d, &base).red(), tr!("target.exists").red()),
                    (Ok(d), Some(Conflict::Duplicate)) => {
                        (naming::display_rel(d, &base).red().bold(), tr!("target.duplicate").red().bold())
                    }
                };
                Row::new([
                    Cell::from((i + 1).to_string()),
                    Cell::from(v.title.clone()),
                    Cell::from("→"),
                    Cell::from(dest),
                    Cell::from(status),
                ])
            });
            let widths = vec![
                Constraint::Length(3),
                Constraint::Percentage(35),
                Constraint::Length(1),
                Constraint::Fill(1),
                Constraint::Length(28),
            ];
            let title = match &dir {
                Err(e) => format!("{} – {e}", tr!("target.preview")),
                Ok(_) if conflicts > 0 => tr!("target.preview_conflicts", count = conflicts),
                Ok(_) => tr!("target.preview"),
            };
            (rows.collect(), widths, title)
        }
    };
    let table =
        Table::new(rows, widths).row_highlight_style(selected_style()).block(panel(title, app.target.focus == 5));
    f.render_stateful_widget(table, preview, &mut app.target.preview);

    if let Some(p) = app.target.picker.as_mut() {
        return draw_picker(f, area, p);
    }
    let mode = match app.target.mode.next() {
        NameMode::Numbered => tr!("target.hint_numbered"),
        NameMode::Dated => tr!("target.hint_dated"),
        NameMode::Movie => tr!("target.hint_movie"),
    };
    let enter = match app.target.focus {
        0 => tr!("target.hint_choose_dir"),
        5 => tr!("target.hint_edit_title"),
        _ => tr!("target.hint_field"),
    };
    hints(&[
        ("↑↓/Tab", &tr!("target.hint_field")),
        ("Enter", &enter),
        ("F5", &mode),
        ("F6", &tr!("target.label_quality")),
        ("PgUp/Dn", &tr!("target.preview")),
        ("Esc", &tr!("common.back")),
        ("F10/Ctrl+G", &tr!("common.start")),
    ])
}

pub fn draw_picker(f: &mut Frame, area: Rect, p: &mut FileBrowser) -> Line<'static> {
    let r = centered(area, area.width.saturating_sub(10).max(60), area.height.saturating_sub(4).max(10));
    f.render_widget(Clear, r);
    let items: Vec<ListItem> = p.entries.iter().map(|e| ListItem::new(format!("{}/", e.name).blue().bold())).collect();
    let title = match &p.error {
        Some(e) => format!("{} – {e}", p.cwd.display()),
        None => tr!("target.picker_title", dir = p.cwd.display()),
    };
    let list = List::new(items).block(dialog_block(&title)).highlight_style(selected_style()).highlight_symbol("▌");
    f.render_stateful_widget(list, r, &mut p.state);
    hints(&[
        ("←→", &tr!("target.hint_navigate")),
        ("Space", &tr!("target.hint_pick_selected")),
        ("s", &tr!("target.hint_pick_current")),
        ("c", &tr!("target.hint_new_dir")),
        ("Esc", &tr!("common.cancel")),
    ])
}
