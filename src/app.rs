//! Central app state, background events and dialogs.
//! Per-screen key handling and drawing live in `ui::*`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::{ListState, TableState};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::api::{Client, Page, Quality, Query, Video};
use crate::config::{Config, Dirs, Mode, expand_tilde};
use crate::db::{Db, Download, Hit, Subscription};
use crate::download;
use crate::episode;
use crate::fsbrowser::FileBrowser;
use crate::joblist::{self, JobEntry};
use crate::subs;
use crate::ui::subs::SubForm;
use crate::ui::widgets::TextInput;

/// Results per search request in the TUI.
pub const PAGE: usize = 200;
/// Standalone: subscriptions older than this run when the TUI starts.
const SUBS_MAX_AGE: i64 = 3600;

pub enum AppEvent {
    /// Search number, start of the page, result
    Search(u64, usize, Result<Page, String>),
    SubPreview(Box<Subscription>, Result<Vec<Video>, String>),
    SubsDone(Result<Vec<subs::Outcome>, String>),
    WorkerMessage(String),
    WorkerEnded(Result<(), String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Search,
    Target,
    Subs,
    Inbox,
    Queue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Input,
    Results,
    Job,
}

#[derive(Debug, Clone)]
pub enum Action {
    Quit,
    StartJob,
    CancelDownload(i64),
    DeleteSub(i64),
}

#[derive(Debug, Clone)]
pub enum InputAction {
    CreateDir(PathBuf),
    /// Title of a video in the job (by ID)
    Title(String),
    Limit,
}

pub enum Dialog {
    Confirm { title: String, text: String, action: Action },
    Input { title: String, input: TextInput, action: InputAction },
    Message { title: String, text: String },
    /// Open downloads from an earlier start (standalone).
    Resume { open: usize },
    /// What to do with the current hits of a new subscription.
    NewSub { sub: Box<Subscription>, videos: Vec<Video> },
}

/// Who works through the queue.
pub enum Worker {
    /// Runs in this process.
    Own { stop: watch::Sender<bool>, task: JoinHandle<()> },
    /// The service, or another TUI.
    External,
    /// Not started yet, or ended with an error.
    None,
}

#[derive(Default)]
pub struct SearchView {
    pub input: TextInput,
    pub results: Vec<Video>,
    pub total: usize,
    /// Loaded, but removed by the local filters.
    pub hidden: usize,
    /// Offset of the next page.
    pub next: usize,
    /// Terms of the shown results.
    pub query: Option<Query>,
    pub variants: bool,
    /// Ignore the default filter from the config.
    pub unfiltered: bool,
    pub busy: bool,
    pub error: Option<String>,
    pub table: TableState,
    /// Counts searches, so that late answers are ignored.
    seq: u64,
}

/// How the target names are built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameMode {
    /// Season and episode
    Numbered,
    /// Date and title
    Dated,
    /// Only a title for each video
    Movie,
}

impl NameMode {
    pub fn next(self) -> Self {
        match self {
            NameMode::Numbered => NameMode::Dated,
            NameMode::Dated => NameMode::Movie,
            NameMode::Movie => NameMode::Numbered,
        }
    }
}

pub struct TargetForm {
    /// 0 directory, 1 series, 2 season, 3 first episode, 4 template, 5 list
    pub focus: usize,
    pub fields: [TextInput; 5],
    pub picker: Option<FileBrowser>,
    pub preview: TableState,
    pub mode: NameMode,
    /// Templates of all modes; the active one is in `fields`.
    templates: [TextInput; 3],
    /// Titles set by hand, by video ID.
    pub titles: HashMap<String, String>,
    pub quality: Quality,
}

impl TargetForm {
    fn new(cfg: &Config) -> Self {
        let dir = cfg.paths.target.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        Self {
            focus: 0,
            fields: [
                TextInput::new(dir),
                TextInput::default(),
                TextInput::new("1"),
                TextInput::new("1"),
                TextInput::new(&cfg.naming.template),
            ],
            picker: None,
            preview: TableState::default(),
            mode: NameMode::Numbered,
            templates: [&cfg.naming.template, &cfg.naming.dated_template, &cfg.naming.movie_template]
                .map(TextInput::new),
            titles: HashMap::new(),
            quality: cfg.download.quality,
        }
    }

    /// Label of a form field, see `focus`.
    pub fn label(field: usize) -> String {
        match field {
            0 => tr!("target.label_dir"),
            1 => tr!("target.label_series"),
            2 => tr!("target.label_season"),
            3 => tr!("target.label_episode"),
            _ => tr!("target.label_template"),
        }
    }

    pub fn set_mode(&mut self, mode: NameMode) {
        if self.mode == mode {
            return;
        }
        self.templates[self.mode as usize] = std::mem::take(&mut self.fields[4]);
        self.fields[4] = std::mem::take(&mut self.templates[mode as usize]);
        self.mode = mode;
        // Movies: go on with the titles as soon as there is a directory
        if mode == NameMode::Movie && !self.fields[0].value.trim().is_empty() {
            self.focus = 5;
        } else if !self.focus_order().contains(&self.focus) {
            self.focus = 0;
        }
        self.sync_selection();
    }

    /// Title of a video for the templates.
    pub fn title(&self, v: &Video) -> String {
        match self.titles.get(&v.id) {
            Some(t) => t.clone(),
            None if self.mode == NameMode::Movie => episode::movie_title(&v.title),
            None => episode::clean(&v.title),
        }
    }

    /// Field order in the current mode.
    pub fn focus_order(&self) -> &'static [usize] {
        match self.mode {
            NameMode::Numbered => &[0, 1, 2, 3, 4],
            NameMode::Dated => &[0, 1, 4, 5],
            NameMode::Movie => &[0, 4, 5],
        }
    }

    pub fn move_focus(&mut self, delta: isize) {
        let order = self.focus_order();
        let pos = order.iter().position(|f| *f == self.focus).unwrap_or(0) as isize;
        self.focus = order[(pos + delta).rem_euclid(order.len() as isize) as usize];
        self.sync_selection();
    }

    /// Show the selection in the list only while it has the focus.
    fn sync_selection(&mut self) {
        let sel = (self.focus == 5).then(|| self.preview.selected().unwrap_or(0));
        self.preview.select(sel);
    }
}

/// Snapshot of the database for drawing, refreshed every second.
#[derive(Default)]
pub struct Snapshot {
    pub subs: Vec<Subscription>,
    pub inbox: Vec<Hit>,
    pub downloads: Vec<Download>,
    pub paused: bool,
    pub limit: Option<f64>,
    pub alive: bool,
    /// Last lines of the selected log
    pub log: Vec<String>,
}

impl Snapshot {
    pub fn open(&self) -> usize {
        self.downloads.iter().filter(|d| d.status.is_open()).count()
    }
}

pub struct App {
    pub cfg: Config,
    pub dirs: Dirs,
    pub db: Db,
    pub client: Client,
    tx: UnboundedSender<AppEvent>,
    pub screen: Screen,
    pub dialog: Option<Dialog>,
    pub status: Option<(String, Instant)>,
    pub should_quit: bool,
    pub worker: Worker,
    pub data: Snapshot,
    refreshed: Instant,

    pub focus: Focus,
    pub search: SearchView,
    pub job: Vec<JobEntry>,
    pub job_state: ListState,
    pub target: TargetForm,

    pub subs_state: TableState,
    pub sub_form: Option<SubForm>,
    /// Subscriptions are being searched.
    pub subs_busy: bool,

    pub inbox_state: TableState,
    pub marked: HashSet<i64>,
    pub queue_state: TableState,
}

impl App {
    pub fn new(cfg: Config, dirs: Dirs, db: Db, client: Client, tx: UnboundedSender<AppEvent>) -> Self {
        let mut app = Self {
            target: TargetForm::new(&cfg),
            cfg,
            dirs,
            db,
            client,
            tx,
            screen: Screen::Search,
            dialog: None,
            status: None,
            should_quit: false,
            worker: Worker::None,
            data: Snapshot::default(),
            refreshed: Instant::now(),
            focus: Focus::Input,
            search: SearchView::default(),
            job: Vec::new(),
            job_state: ListState::default(),
            subs_state: TableState::default().with_selected(0),
            sub_form: None,
            subs_busy: false,
            inbox_state: TableState::default().with_selected(0),
            marked: HashSet::new(),
            queue_state: TableState::default().with_selected(0),
        };
        app.refresh();
        if app.cfg.download.mode == Mode::Service {
            app.worker = Worker::External;
            return app;
        }
        if app.data.open() > 0 && !app.data.paused && !app.data.alive {
            app.dialog = Some(Dialog::Resume { open: app.data.open() });
        } else {
            app.start_worker();
        }
        let due = crate::db::now() - SUBS_MAX_AGE;
        if app.data.subs.iter().any(|s| s.active && s.last_run.is_none_or(|t| t < due)) {
            app.run_subs(None);
        }
        app
    }

    // ---------- Helpers ----------

    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), Instant::now()));
    }

    pub fn message(&mut self, title: &str, text: impl Into<String>) {
        self.dialog = Some(Dialog::Message { title: title.into(), text: text.into() });
    }

    pub fn confirm(&mut self, title: &str, text: impl Into<String>, action: Action) {
        self.dialog = Some(Dialog::Confirm { title: title.into(), text: text.into(), action });
    }

    /// Shows a database error; None in that case.
    pub fn check<T>(&mut self, r: Result<T>) -> Option<T> {
        r.map_err(|e| self.message(&tr!("common.error"), format!("{e:#}"))).ok()
    }

    pub fn has_job(&self) -> bool {
        joblist::videos(&self.job).next().is_some()
    }

    /// First season from the target form (fallback 1).
    pub fn start_season(&self) -> u32 {
        self.target.fields[2].value.trim().parse().unwrap_or(1)
    }

    /// Reads everything from the database that can be seen.
    pub fn refresh(&mut self) {
        self.refreshed = Instant::now();
        let load = || -> Result<Snapshot> {
            Ok(Snapshot {
                subs: self.db.subscriptions()?,
                inbox: self.db.inbox()?,
                downloads: self.db.downloads()?,
                paused: self.db.paused()?,
                limit: self.db.limit()?,
                alive: self.db.worker_alive()?,
                log: Vec::new(),
            })
        };
        let mut data = match load() {
            Ok(d) => d,
            Err(e) => return self.set_status(format!("{e:#}")),
        };
        if self.data.open() > 0 && data.open() == 0 && self.cfg.notify.bell {
            ring_bell();
        }
        for (state, len) in [
            (&mut self.subs_state, data.subs.len()),
            (&mut self.inbox_state, data.inbox.len()),
            (&mut self.queue_state, data.downloads.len()),
        ] {
            clamp(state, len);
        }
        self.marked.retain(|id| data.inbox.iter().any(|h| h.id == *id));
        if self.screen == Screen::Queue
            && let Some(log) = self.queue_state.selected().and_then(|i| data.downloads.get(i)?.log.clone())
        {
            data.log = tail(&log);
        }
        self.data = data;
    }

    pub fn on_tick(&mut self) {
        if self.refreshed.elapsed() > Duration::from_secs(1) {
            self.refresh();
        }
        if self.status.as_ref().is_some_and(|(_, t)| t.elapsed() > Duration::from_secs(5)) {
            self.status = None;
        }
    }

    // ---------- Worker (standalone) ----------

    pub fn start_worker(&mut self) {
        let lock = match download::lock(&self.dirs) {
            Ok(Some(l)) => l,
            Ok(None) => {
                self.worker = Worker::External;
                return self.set_status(tr!("app.other_worker"));
            }
            Err(e) => return self.message(&tr!("common.error"), format!("{e:#}")),
        };
        let (stop, stopped) = watch::channel(false);
        let tx = self.tx.clone();
        let report: download::Report = Arc::new(move |m| {
            let _ = tx.send(AppEvent::WorkerMessage(m));
        });
        let tx = self.tx.clone();
        let (db, cfg, dirs, client) = (self.db.clone(), self.cfg.clone(), self.dirs.clone(), self.client.clone());
        let task = tokio::spawn(async move {
            let r = download::run(lock, db, cfg, dirs, client, report, stopped).await;
            let _ = tx.send(AppEvent::WorkerEnded(r.map_err(|e| format!("{e:#}"))));
        });
        self.worker = Worker::Own { stop, task };
    }

    /// Stops the own worker and waits until ffmpeg is gone.
    pub async fn shutdown(&mut self) {
        if let Worker::Own { stop, task } = std::mem::replace(&mut self.worker, Worker::None) {
            let _ = stop.send(true);
            let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
        }
    }

    // ---------- Background tasks ----------

    /// Starts a search; `more` loads the next page of the current one.
    pub fn start_search(&mut self, more: bool) {
        let s = &mut self.search;
        let query = if more {
            let Some(q) = s.query.clone().filter(|_| !s.busy) else { return };
            if s.next >= s.total {
                let text = tr!("search.all_loaded", hidden = s.hidden);
                return self.set_status(text);
            }
            q
        } else {
            match Query::parse(&s.input.value) {
                Ok(q) if s.unfiltered => q,
                Ok(q) => q.with_filter(&self.cfg.search.query()),
                Err(e) => return self.set_status(e),
            }
        };
        let offset = if more { s.next } else { 0 };
        s.query = Some(query.clone());
        s.busy = true;
        s.error = None;
        s.seq += 1;
        let (seq, variants, client, tx) = (s.seq, s.variants, self.client.clone(), self.tx.clone());
        tokio::spawn(async move {
            let r = client.search(&query, variants, offset, PAGE).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(AppEvent::Search(seq, offset, r));
        });
    }

    pub fn run_subs(&mut self, only: Option<i64>) {
        if self.subs_busy {
            return;
        }
        self.subs_busy = true;
        let (db, client, cfg, tx) = (self.db.clone(), self.client.clone(), self.cfg.clone(), self.tx.clone());
        tokio::spawn(async move {
            let r = subs::run(&db, &client, &cfg, only).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(AppEvent::SubsDone(r));
        });
    }

    pub fn preview_sub(&mut self, sub: Subscription) {
        let (client, cfg, tx) = (self.client.clone(), self.cfg.clone(), self.tx.clone());
        tokio::spawn(async move {
            let r = subs::search(&client, &cfg, &sub).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(AppEvent::SubPreview(Box::new(sub), r));
        });
    }

    pub fn on_app_event(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Search(seq, offset, r) => {
                let s = &mut self.search;
                if seq != s.seq {
                    return;
                }
                s.busy = false;
                match r {
                    Ok(page) => {
                        if offset == 0 {
                            s.results.clear();
                            s.hidden = 0;
                            s.table = TableState::default().with_selected(0);
                            if !page.videos.is_empty() && self.focus == Focus::Input {
                                self.focus = Focus::Results;
                            }
                        }
                        s.hidden += page.fetched - page.videos.len();
                        s.results.extend(page.videos);
                        s.total = page.total;
                        // an empty page means the end, whatever the total says
                        s.next = if page.fetched == 0 { page.total } else { offset + page.fetched };
                    }
                    Err(e) => s.error = Some(e),
                }
            }
            AppEvent::SubPreview(sub, r) => {
                // closed in the meantime
                let Some(form) = self.sub_form.as_mut() else { return };
                form.busy = false;
                match r {
                    Ok(videos) => self.dialog = Some(Dialog::NewSub { sub, videos }),
                    Err(e) => self.message(&tr!("common.error"), e),
                }
            }
            AppEvent::SubsDone(r) => {
                self.subs_busy = false;
                match r {
                    Ok(out) => {
                        let new: usize = out.iter().filter_map(|o| o.result.as_ref().ok()).map(Vec::len).sum();
                        let failed = out.iter().filter(|o| o.result.is_err()).count();
                        self.set_status(if failed > 0 {
                            tr!("subs.done_errors", new = new, failed = failed)
                        } else {
                            tr!("subs.done", new = new)
                        });
                    }
                    Err(e) => self.message(&tr!("common.error"), e),
                }
                self.refresh();
            }
            AppEvent::WorkerMessage(m) => self.set_status(m),
            AppEvent::WorkerEnded(r) => {
                self.worker = Worker::None;
                if let Err(e) = r {
                    self.message(&tr!("app.worker_failed"), e);
                }
            }
        }
    }

    // ---------- Keys ----------

    /// Whether letters go into a text field.
    fn typing(&self) -> bool {
        match self.screen {
            Screen::Search => self.focus == Focus::Input,
            Screen::Target => true,
            Screen::Subs => self.sub_form.is_some(),
            _ => false,
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if self.dialog.is_some() {
            return self.on_dialog_key(key);
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.request_quit();
        }
        if self.sub_form.is_none() && self.target.picker.is_none() {
            let screen = match key.code {
                KeyCode::F(1) => Some(Screen::Search),
                KeyCode::F(2) => Some(Screen::Subs),
                KeyCode::F(3) => Some(Screen::Inbox),
                KeyCode::F(4) => Some(Screen::Queue),
                KeyCode::Char('1') if !self.typing() => Some(Screen::Search),
                KeyCode::Char('2') if !self.typing() => Some(Screen::Subs),
                KeyCode::Char('3') if !self.typing() => Some(Screen::Inbox),
                KeyCode::Char('4') if !self.typing() => Some(Screen::Queue),
                KeyCode::Char('q') if !self.typing() => return self.request_quit(),
                _ => None,
            };
            if let Some(s) = screen {
                self.screen = s;
                return self.refresh();
            }
        }
        match self.screen {
            Screen::Search => self.search_key(key),
            Screen::Target => self.target_key(key),
            Screen::Subs => self.subs_key(key),
            Screen::Inbox => self.inbox_key(key),
            Screen::Queue => self.queue_key(key),
        }
    }

    pub fn request_quit(&mut self) {
        self.refresh();
        let own = matches!(self.worker, Worker::Own { .. });
        let running = self.data.downloads.iter().any(|d| d.status == crate::db::Status::Running);
        if own && running {
            self.confirm(&tr!("dialog.quit"), tr!("dialog.quit_running"), Action::Quit);
        } else if self.has_job() {
            self.confirm(&tr!("dialog.quit"), tr!("dialog.quit_unstarted"), Action::Quit);
        } else {
            self.should_quit = true;
        }
    }

    fn on_dialog_key(&mut self, key: KeyEvent) {
        let Some(dialog) = self.dialog.take() else { return };
        let yes = matches!(key.code, KeyCode::Char('j' | 'J' | 'y' | 'Y') | KeyCode::Enter);
        let no = matches!(key.code, KeyCode::Char('n' | 'N'));
        let esc = key.code == KeyCode::Esc;
        match dialog {
            Dialog::Message { .. } if yes || esc || matches!(key.code, KeyCode::Char(' ' | 'q')) => {}
            Dialog::Confirm { action, .. } if yes => self.do_action(action),
            Dialog::Confirm { .. } if no || esc => {}
            Dialog::Input { title, mut input, action } => match key.code {
                KeyCode::Enter => self.do_input(action, &input.value),
                KeyCode::Esc => {}
                _ => {
                    input.handle(&key);
                    self.dialog = Some(Dialog::Input { title, input, action });
                }
            },
            Dialog::Resume { .. } if yes => self.start_worker(),
            // Later: the queue stays paused until the user resumes it
            Dialog::Resume { .. } if no || esc => {
                let r = self.db.set_paused(true);
                self.check(r);
                self.start_worker();
                self.refresh();
            }
            Dialog::NewSub { sub, videos } if key.code != KeyCode::Enter && (yes || no) => {
                self.save_sub(*sub, &videos, yes);
            }
            Dialog::NewSub { .. } if esc => {}
            other => self.dialog = Some(other),
        }
    }

    fn do_action(&mut self, action: Action) {
        let r = match action {
            Action::Quit => {
                self.should_quit = true;
                return;
            }
            Action::StartJob => return self.start_job(),
            Action::CancelDownload(id) => self.db.cancel(id),
            Action::DeleteSub(id) => self.db.delete_subscription(id),
        };
        self.check(r);
        self.refresh();
    }

    fn do_input(&mut self, action: InputAction, value: &str) {
        let value = value.trim();
        match action {
            InputAction::CreateDir(parent) => {
                if value.is_empty() || value.contains('/') || crate::naming::find_placeholder(value).is_some() {
                    return self.message(&tr!("common.error"), tr!("dialog.bad_dir_name"));
                }
                let dir = parent.join(value);
                match std::fs::create_dir_all(&dir) {
                    Ok(()) => {
                        if let Some(p) = self.target.picker.as_mut() {
                            p.cd(dir);
                        }
                    }
                    Err(e) => self.message(&tr!("common.error"), format!("{}: {e}", dir.display())),
                }
            }
            InputAction::Title(id) => {
                // empty: back to the original
                if value.is_empty() {
                    self.target.titles.remove(&id);
                } else {
                    self.target.titles.insert(id, value.to_string());
                }
                let len = joblist::videos(&self.job).count();
                move_selection(&mut self.target.preview, len, 1);
            }
            InputAction::Limit => {
                let limit = if value.is_empty() {
                    None
                } else {
                    match value.replace(',', ".").parse::<f64>() {
                        Ok(l) if l.is_finite() && l >= 0.0 => Some(l),
                        _ => return self.message(&tr!("common.error"), tr!("config.bad_limit")),
                    }
                };
                let r = self.db.set_limit(limit);
                self.check(r);
                self.refresh();
            }
        }
    }

    /// Opens the directory picker at `current`, or the nearest existing parent.
    pub fn open_picker(&mut self, current: &str) {
        let start = expand_tilde(current.trim());
        let dir = start.ancestors().find(|p| p.is_absolute() && p.is_dir()).map(PathBuf::from);
        let home = || directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf());
        self.target.picker = Some(FileBrowser::new(dir.or_else(home).unwrap_or_else(|| "/".into())));
    }

    // ---------- Start job ----------

    pub fn start_job(&mut self) {
        let items = match self.planned_downloads() {
            Ok(x) => x,
            Err(e) => return self.message(&tr!("target.job_incomplete"), e),
        };
        let r = self.db.enqueue(&items);
        let Some(n) = self.check(r) else { return };
        self.set_status(tr!("queue.added", count = n));
        self.job.clear();
        self.job_state.select(None);
        self.target.titles.clear();
        self.target.preview = TableState::default();
        self.target.set_mode(NameMode::Numbered);
        self.target.focus = 0;
        self.open_queue();
    }

    /// Shows the queue after something was added; standalone starts right away.
    pub fn open_queue(&mut self) {
        if self.cfg.download.mode == Mode::Standalone {
            let r = self.db.set_paused(false);
            self.check(r);
            if matches!(self.worker, Worker::None) {
                self.start_worker();
            }
        }
        self.screen = Screen::Queue;
        self.refresh();
        let first_open = self.data.downloads.iter().position(|d| d.status.is_open());
        self.queue_state.select(first_open.or(self.queue_state.selected()));
    }
}

/// Moves the selection of a table within its limits.
pub fn move_selection(state: &mut TableState, len: usize, delta: isize) {
    if len > 0 {
        let cur = state.selected().unwrap_or(0) as isize;
        state.select(Some(cur.saturating_add(delta).clamp(0, len as isize - 1) as usize));
    }
}

fn clamp(state: &mut TableState, len: usize) {
    state.select((len > 0).then(|| state.selected().unwrap_or(0).min(len - 1)));
}

/// Last lines of a log file.
fn tail(path: &std::path::Path) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let read = || -> std::io::Result<Vec<u8>> {
        let mut f = std::fs::File::open(path)?;
        let len = f.metadata()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(8192)))?;
        let mut buf = Vec::new();
        f.take(8192).read_to_end(&mut buf)?;
        Ok(buf)
    };
    let text = read().unwrap_or_default();
    let lines: Vec<String> =
        String::from_utf8_lossy(&text).lines().filter(|l| !l.trim().is_empty()).map(String::from).collect();
    lines[lines.len().saturating_sub(20)..].to_vec()
}

/// Terminal bell (BEL): tmux flags the window, many terminals report it.
fn ring_bell() {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x07");
    let _ = out.flush();
}
