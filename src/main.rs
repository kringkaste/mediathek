rust_i18n::i18n!("locales", fallback = "en");

/// Translated text as `String`. The keys live in `locales/*.toml`.
macro_rules! tr {
    ($($args:tt)*) => {
        rust_i18n::t!($($args)*).into_owned()
    };
}

mod api;
mod app;
mod config;
mod db;
mod download;
mod episode;
mod ffmpeg;
mod fsbrowser;
mod hls;
mod i18n;
mod joblist;
mod naming;
mod notify;
mod subs;
mod subtitle;
mod throttle;
mod ui;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use crossterm::event::{Event, EventStream};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};

use api::Client;
use app::{App, AppEvent};
use config::{Config, Dirs, Mode};
use db::Db;

#[derive(PartialEq)]
enum Command {
    Tui,
    Search,
    Download,
    TestNotify,
}

/// Checks whether a tool can be run.
fn check_tool(cmd: &str) -> Result<()> {
    let ok = std::process::Command::new(cmd)
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        bail!("{}", tr!("cli.tool_missing", cmd = cmd));
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    // System language first, so errors before the config is loaded are translated too
    i18n::init(i18n::Language::Auto);
    let mut command = Command::Tui;
    let mut standalone = false;
    let mut config: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{}", tr!("cli.usage"));
                return Ok(());
            }
            "-V" | "--version" => {
                println!("mediathek {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--config" => match args.next() {
                Some(p) => config = Some(p.into()),
                None => bail!("{}", tr!("cli.missing_value", arg = arg)),
            },
            "--standalone" => standalone = true,
            "--test-notify" => command = Command::TestNotify,
            "search" if command == Command::Tui => command = Command::Search,
            "download" if command == Command::Tui => command = Command::Download,
            _ => bail!("{}\n\n{}", tr!("cli.unknown_option", arg = arg), tr!("cli.usage")),
        }
    }

    let path = Dirs::config_path(config)?;
    let mut cfg = Config::load_or_create(&path)?;
    i18n::init(cfg.language);
    if standalone {
        cfg.download.mode = Mode::Standalone;
    }
    let dirs = Dirs::new(path, &cfg)?;
    if command == Command::TestNotify {
        return test_notify(&cfg, &dirs).await;
    }
    if command == Command::Download || (command == Command::Tui && cfg.download.mode == Mode::Standalone) {
        check_tool(&cfg.tools.ffprobe)?;
        check_tool(&cfg.tools.ffmpeg)?;
    }
    let db = Db::open(&dirs.db())?;
    let client = Client::new(&cfg.network.agent())?;
    match command {
        Command::Search => search(&cfg, &db, &client).await,
        Command::Download => serve(cfg, dirs, db, client).await,
        _ => tui(cfg, dirs, db, client).await,
    }
}

async fn tui(cfg: Config, dirs: Dirs, db: Db, client: Client) -> Result<()> {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut app = App::new(cfg, dirs, db, client, tx);
    let mut terminal = ratatui::init();
    let result = run(&mut terminal, &mut app, rx).await;
    ratatui::restore();
    app.shutdown().await;
    result
}

/// `mediathek search`: runs all active subscriptions once.
async fn search(cfg: &Config, db: &Db, client: &Client) -> Result<()> {
    let mut failed = false;
    let outcomes = subs::run(db, client, cfg, None).await?;
    for o in &outcomes {
        match &o.result {
            Ok(new) => println!("{}: {}", o.name, tr!("subs.done", new = new.len())),
            Err(e) => {
                failed = true;
                eprintln!("{}: {}", o.name, tr!("cli.error", error = e));
            }
        }
    }
    for e in subs::report(db, &cfg.notify, &outcomes).await? {
        eprintln!("{e}");
    }
    if failed {
        bail!("{}", tr!("cli.search_failed"));
    }
    Ok(())
}

/// `mediathek download`: works through the queue until SIGTERM or Ctrl+C.
async fn serve(cfg: Config, dirs: Dirs, db: Db, client: Client) -> Result<()> {
    let Some(lock) = download::lock(&dirs)? else { bail!("{}", tr!("app.other_worker")) };
    let (stop, stopped) = watch::channel(false);
    let mut term = signal(SignalKind::terminate())?;
    tokio::spawn(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        let _ = stop.send(true);
    });
    download::run(lock, db, cfg, dirs, client, Arc::new(|m| eprintln!("{m}")), stopped).await
}

/// Sends one sample notification per event.
async fn test_notify(cfg: &Config, dirs: &Dirs) -> Result<()> {
    if cfg.notify.command.trim().is_empty() {
        bail!("{}", tr!("cli.no_command", path = dirs.config.display()));
    }
    println!("{}\n", tr!("cli.command", cmd = cfg.notify.command.trim()));
    let mut failed = false;
    for n in notify::samples() {
        println!("[{}] {}", n.event, n.title);
        match notify::send(&cfg.notify, &n).await {
            Ok(()) => println!("  -> {}", tr!("cli.sent")),
            Err(e) => {
                failed = true;
                println!("  -> {}", tr!("cli.error", error = e));
            }
        }
    }
    if failed {
        bail!("{}", tr!("cli.notify_failed"));
    }
    Ok(())
}

async fn run(terminal: &mut DefaultTerminal, app: &mut App, mut rx: mpsc::UnboundedReceiver<AppEvent>) -> Result<()> {
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(200));
    let mut term = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    loop {
        terminal.draw(|f| ui::draw(f, app))?;
        if app.should_quit {
            return Ok(());
        }
        tokio::select! {
            ev = events.next() => match ev {
                Some(Ok(Event::Key(key))) => app.on_key(key),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.into()),
                None => return Ok(()),
            },
            Some(ev) = rx.recv() => app.on_app_event(ev),
            _ = tick.tick() => app.on_tick(),
            // Closed terminal: stop downloads properly
            _ = term.recv() => return Ok(()),
            _ = hangup.recv() => return Ok(()),
        }
    }
}
