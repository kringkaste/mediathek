//! Model of a simple directory browser (one directory, selection via ListState).

use std::path::{Path, PathBuf};

use ratatui::widgets::ListState;

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
}

pub struct FileBrowser {
    pub cwd: PathBuf,
    pub entries: Vec<Entry>,
    pub state: ListState,
    pub show_hidden: bool,
    pub error: Option<String>,
}

impl FileBrowser {
    pub fn new(cwd: PathBuf) -> Self {
        let mut b = Self { cwd, entries: Vec::new(), state: ListState::default(), show_hidden: false, error: None };
        b.reload();
        b
    }

    pub fn reload(&mut self) {
        let prev = self.selected().map(|e| e.name.clone());
        self.entries.clear();
        self.error = None;
        if let Some(parent) = self.cwd.parent() {
            self.entries.push(Entry { name: "..".into(), path: parent.to_path_buf() });
        }
        let mut items: Vec<Entry> = match std::fs::read_dir(&self.cwd) {
            Ok(rd) => rd
                .flatten()
                .map(|e| Entry { name: e.file_name().to_string_lossy().into_owned(), path: e.path() })
                // is_dir resolves symlinks
                .filter(|e| (self.show_hidden || !e.name.starts_with('.')) && e.path.is_dir())
                .collect(),
            Err(e) => {
                self.error = Some(e.to_string());
                Vec::new()
            }
        };
        items.sort_by(|a, b| natord::compare_ignore_case(&a.name, &b.name));
        self.entries.extend(items);
        let idx = prev
            .and_then(|n| self.entries.iter().position(|e| e.name == n))
            // without a previous selection, pick the first real entry instead of ".."
            .unwrap_or(usize::from(self.entries.len() > 1 && self.entries[0].name == ".."));
        self.state.select((!self.entries.is_empty()).then_some(idx));
    }

    pub fn selected(&self) -> Option<&Entry> {
        self.state.selected().and_then(|i| self.entries.get(i))
    }

    pub fn move_by(&mut self, delta: isize) {
        if self.entries.is_empty() {
            return;
        }
        let max = self.entries.len() as isize - 1;
        let cur = self.state.selected().unwrap_or(0) as isize;
        self.state.select(Some((cur + delta).clamp(0, max) as usize));
    }

    pub fn cd(&mut self, dir: PathBuf) {
        self.cwd = dir;
        self.state.select(None);
        self.reload();
    }

    /// Enters the selected directory.
    pub fn enter(&mut self) {
        match self.selected().cloned() {
            Some(e) if e.name == ".." => self.up(),
            Some(e) => self.cd(e.path),
            None => {}
        }
    }

    pub fn up(&mut self) {
        let Some(parent) = self.cwd.parent().map(Path::to_path_buf) else {
            return;
        };
        let came_from = self.cwd.file_name().map(|n| n.to_string_lossy().into_owned());
        self.cd(parent);
        if let Some(n) = came_from {
            self.select_name(&n);
        }
    }

    pub fn select_name(&mut self, name: &str) {
        if let Some(i) = self.entries.iter().position(|e| e.name == name) {
            self.state.select(Some(i));
        }
    }
}
