//! Configuration: TOML file, by default ~/.config/mediathek/config.toml.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::api::{Quality, Query};
use crate::i18n::Language;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tools {
    pub ffmpeg: String,
    pub ffprobe: String,
}

impl Default for Tools {
    fn default() -> Self {
        Self { ffmpeg: "ffmpeg".into(), ffprobe: "ffprobe".into() }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Paths {
    /// Default target directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<PathBuf>,
    /// Database, logs and lock file. Must be the same for the TUI and the services.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Search {
    /// Applies to every search and subscription, see `Query::parse_filter`.
    pub filter: String,
}

impl Search {
    /// Checked when the config is loaded.
    pub fn query(&self) -> Query {
        Query::parse_filter(&self.filter).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// The TUI downloads by itself.
    #[default]
    Standalone,
    /// `mediathek download` runs as a service, the TUI only gives orders.
    Service,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Download {
    pub mode: Mode,
    /// Number of simultaneous downloads.
    pub parallel: usize,
    pub quality: Quality,
    /// Embed subtitles as an SRT track.
    pub subtitles: bool,
    /// Attempts per download on network errors.
    pub attempts: u32,
}

impl Default for Download {
    fn default() -> Self {
        Self { mode: Mode::Standalone, parallel: 1, quality: Quality::Hd, subtitles: true, attempts: 3 }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Network {
    /// Bandwidth limit for all downloads together in Mbit/s, 0 = unlimited.
    pub limit_mbit: f64,
    /// Empty = `mediathek/<version>`.
    pub user_agent: String,
}

impl Network {
    pub fn agent(&self) -> String {
        match self.user_agent.trim() {
            "" => concat!("mediathek/", env!("CARGO_PKG_VERSION")).into(),
            ua => ua.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Naming {
    /// Template for numbered episodes.
    pub template: String,
    /// Template for everything without season and episode.
    pub dated_template: String,
    /// Template for movies, where every video has its own title.
    pub movie_template: String,
    /// Replace characters that are not allowed on Windows/SMB.
    pub windows_safe: bool,
}

impl Default for Naming {
    fn default() -> Self {
        Self {
            template: "{topic}/Season {season:02}/{topic} - S{season:02}E{episode:02}".into(),
            dated_template: "{topic}/{topic} - {date} - {title}".into(),
            movie_template: "{title}/{title}".into(),
            windows_safe: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Notify {
    /// Shell command (via `sh -c`), empty = off. Data is passed as
    /// `MEDIATHEK_*` environment variables.
    pub command: String,
    /// Also run the command immediately when a download fails.
    pub on_failure: bool,
    /// Report new inbox hits after `mediathek search`.
    pub on_new_hits: bool,
    /// Report subscriptions without a successful search for a day.
    pub on_search_failure: bool,
    /// Terminal bell in the TUI when the queue is done (tmux flags the window).
    pub bell: bool,
}

impl Default for Notify {
    fn default() -> Self {
        Self { command: String::new(), on_failure: true, on_new_hits: true, on_search_failure: true, bell: true }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    // plain values must come before the tables
    pub language: Language,
    pub tools: Tools,
    pub paths: Paths,
    pub search: Search,
    pub download: Download,
    pub network: Network,
    pub naming: Naming,
    pub notify: Notify,
}

impl Config {
    pub fn from_toml(s: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(s)?;
        if !cfg.network.limit_mbit.is_finite() || cfg.network.limit_mbit < 0.0 {
            anyhow::bail!("{}", tr!("config.bad_limit"));
        }
        if reqwest::header::HeaderValue::from_str(&cfg.network.agent()).is_err() {
            anyhow::bail!("{}", tr!("config.bad_user_agent"));
        }
        if let Err(e) = Query::parse_filter(&cfg.search.filter) {
            anyhow::bail!("[search] filter: {e}");
        }
        Ok(cfg)
    }

    /// Loads the config, or creates it with defaults if it does not exist.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if path.exists() {
            let s = std::fs::read_to_string(path).with_context(|| tr!("file.unreadable", path = path.display()))?;
            return Self::from_toml(&s).with_context(|| tr!("file.invalid", path = path.display()));
        }
        let cfg = Self::default();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, toml::to_string_pretty(&cfg)?)
            .with_context(|| tr!("file.unwritable", path = path.display()))?;
        Ok(cfg)
    }
}

/// Resolved file locations.
#[derive(Debug, Clone)]
pub struct Dirs {
    pub config: PathBuf,
    pub state: PathBuf,
}

impl Dirs {
    /// Order for the config: `--config`, `$MEDIATHEK_CONFIG`, XDG directory.
    pub fn config_path(arg: Option<PathBuf>) -> Result<PathBuf> {
        let env = std::env::var_os("MEDIATHEK_CONFIG").filter(|v| !v.is_empty()).map(PathBuf::from);
        match arg.or(env) {
            Some(p) => Ok(p),
            None => Ok(project_dirs()?.config_dir().join("config.toml")),
        }
    }

    pub fn new(config: PathBuf, cfg: &Config) -> Result<Self> {
        let state = match &cfg.paths.state {
            Some(p) => p.clone(),
            None => {
                let pd = project_dirs()?;
                pd.state_dir().unwrap_or(pd.data_local_dir()).to_path_buf()
            }
        };
        Ok(Self { config, state })
    }

    pub fn db(&self) -> PathBuf {
        self.state.join("mediathek.db")
    }

    pub fn logs(&self) -> PathBuf {
        self.state.join("logs")
    }

    pub fn lock(&self) -> PathBuf {
        self.state.join("download.lock")
    }
}

fn project_dirs() -> Result<directories::ProjectDirs> {
    directories::ProjectDirs::from("", "", "mediathek").ok_or_else(|| anyhow::anyhow!("{}", tr!("cli.no_home")))
}

pub fn expand_tilde(s: &str) -> PathBuf {
    if let Some(rest) = s.strip_prefix('~')
        && (rest.is_empty() || rest.starts_with('/'))
        && let Some(home) = directories::BaseDirs::new()
    {
        return home.home_dir().join(rest.trim_start_matches('/'));
    }
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_roundtrip() {
        let cfg = Config::default();
        assert_eq!(Config::from_toml(&toml::to_string_pretty(&cfg).unwrap()).unwrap(), cfg);
        assert_eq!(Config::from_toml("").unwrap(), cfg);
    }

    #[test]
    fn example_config_matches_defaults() {
        assert_eq!(Config::from_toml(include_str!("../config.example.toml")).unwrap(), Config::default());
    }

    #[test]
    fn values_and_errors() {
        let cfg = Config::from_toml("language = \"de\"\n[download]\nmode = \"service\"\n[network]\nlimit_mbit = 12.5").unwrap();
        assert_eq!((cfg.language, cfg.download.mode, cfg.network.limit_mbit), (Language::De, Mode::Service, 12.5));
        assert!(Config::from_toml("language = \"fr\"").is_err());
        assert!(Config::from_toml("[network]\nlimit_mbit = -1").is_err());
        assert!(Config::from_toml("[search]\nfilter = \"-!ORF >5\"").is_ok());
        assert!(Config::from_toml("[search]\nfilter = \">abc\"").is_err());
        assert!(Config::from_toml("[network]\nuser_agent = \"a\\nb\"").is_err());
    }

    #[test]
    fn user_agent() {
        assert!(Network::default().agent().starts_with("mediathek/"));
        assert_eq!(Network { user_agent: "x/1".into(), ..Network::default() }.agent(), "x/1");
    }
}
