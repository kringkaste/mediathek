//! Works through the queue. Runs either inside the TUI (standalone) or as a
//! service; both only share the database.

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::api::{Client, Video};
use crate::config::{Config, Dirs};
use crate::db::{Db, Download, Progress, Status};
use crate::ffmpeg::{self, LogInfo, Net, ProgressParser, SubtitleInput};
use crate::hls::{self, GeoBlocked, Source};
use crate::notify::{self, Notification};
use crate::subtitle;
use crate::throttle::Proxy;

const TICK: Duration = Duration::from_secs(1);
/// Pause before the second attempt, tripled for each further one.
const RETRY_DELAY: Duration = if cfg!(test) { Duration::from_millis(10) } else { Duration::from_secs(5) };

/// Exclusive right to work through the queue. Released when dropped.
pub struct WorkerLock(#[allow(dead_code)] File);

/// None if another process already downloads.
pub fn lock(dirs: &Dirs) -> Result<Option<WorkerLock>> {
    std::fs::create_dir_all(&dirs.state)?;
    let path = dirs.lock();
    let f = File::options()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| tr!("file.unwritable", path = path.display()))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(WorkerLock(f))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Reports messages: stderr for the service, status line for the TUI.
pub type Report = Arc<dyn Fn(String) + Send + Sync>;

struct Shared {
    db: Db,
    cfg: Config,
    dirs: Dirs,
    client: Client,
    proxy: Proxy,
    report: Report,
    stop: watch::Receiver<bool>,
}

/// Runs until `stop` becomes true. Interrupted downloads stay in the queue.
pub async fn run(
    _lock: WorkerLock,
    db: Db,
    cfg: Config,
    dirs: Dirs,
    client: Client,
    report: Report,
    mut stop: watch::Receiver<bool>,
) -> Result<()> {
    db.reset_running()?;
    let _ = remove_old_logs(&db, &dirs.logs());
    let proxy = Proxy::start(client.dns.clone()).await?;
    let s = Arc::new(Shared { db, cfg, dirs, client, proxy, report, stop: stop.clone() });
    let mut tasks = JoinSet::new();
    let mut notifications = JoinSet::new();
    // Downloads since the queue was last empty
    let mut batch: Vec<i64> = Vec::new();
    let mut started = Instant::now();
    while !*stop.borrow() {
        // A locked or full disk must not end the service
        match tick(&s, &mut tasks, &mut batch, &mut started) {
            Ok(None) => {}
            Ok(Some(n)) => {
                notifications.spawn(send(s.clone(), n));
            }
            Err(e) => (s.report)(format!("{e:#}")),
        }
        while notifications.try_join_next().is_some() {}
        tokio::select! {
            _ = tokio::time::sleep(TICK) => {}
            Some(_) = tasks.join_next() => {}
            _ = stop.changed() => {}
        }
    }
    while tasks.join_next().await.is_some() {}
    while notifications.join_next().await.is_some() {}
    Ok(())
}

/// One round: apply settings, start downloads. Returns a notification when
/// the queue is done.
fn tick(
    s: &Arc<Shared>,
    tasks: &mut JoinSet<()>,
    batch: &mut Vec<i64>,
    started: &mut Instant,
) -> Result<Option<Notification>> {
    s.db.beat()?;
    s.proxy.set_limit(s.db.limit()?.unwrap_or(s.cfg.network.limit_mbit));
    if s.db.paused()? {
        return Ok(None);
    }
    while tasks.len() < s.cfg.download.parallel.max(1) {
        let Some(d) = s.db.claim_next()? else { break };
        if batch.is_empty() {
            *started = Instant::now();
        }
        batch.push(d.id);
        tasks.spawn(run_item(s.clone(), d));
    }
    if !tasks.is_empty() || batch.is_empty() {
        return Ok(None);
    }
    // The user may have removed some of them already
    let items: Vec<Download> = batch.drain(..).filter_map(|id| s.db.get(id).ok().flatten()).collect();
    Ok((!items.is_empty()).then(|| Notification::finished(&items, started.elapsed())))
}

async fn send(s: Arc<Shared>, n: Notification) {
    if let Err(e) = notify::send(&s.cfg.notify, &n).await {
        (s.report)(tr!("notify.failed", event = n.event, error = e));
    }
}

/// Logs are named after the download; remove those that left the queue.
fn remove_old_logs(db: &Db, dir: &Path) -> Result<()> {
    let known: Vec<PathBuf> = db.downloads()?.into_iter().filter_map(|d| d.log).collect();
    for e in std::fs::read_dir(dir)?.flatten() {
        let p = e.path();
        if !known.contains(&p) {
            let _ = std::fs::remove_file(p);
        }
    }
    Ok(())
}

enum Outcome {
    /// With an optional hint, e.g. about missing subtitles.
    Done(Option<String>),
    Skipped(String),
    Failed(String),
    Interrupted,
}

type Live = Arc<Mutex<Progress>>;

async fn run_item(s: Arc<Shared>, d: Download) {
    let (proxy, bytes) = s.proxy.register(d.id);
    let live: Live = Arc::default();
    let log = s.dirs.logs().join(format!("{}-{}.log", d.id, chrono::Local::now().format("%Y%m%d-%H%M%S")));

    // Saves the progress every second, returns when the user cancels
    let control = async {
        let mut last = (Instant::now(), 0);
        let mut speed = 0.0;
        loop {
            tokio::time::sleep(TICK).await;
            let total = bytes.load(Ordering::Relaxed);
            let now = (total - last.1) as f64 / last.0.elapsed().as_secs_f64();
            speed = if speed == 0.0 { now } else { speed * 0.7 + now * 0.3 };
            last = (Instant::now(), total);
            let p = {
                let mut p = live.lock().unwrap_or_else(|e| e.into_inner());
                (p.bytes, p.speed) = (total, speed);
                *p
            };
            if s.db.progress(d.id, &p).unwrap_or(false) {
                return Outcome::Skipped(tr!("message.skipped_by_user"));
            }
        }
    };
    let mut stop = s.stop.clone();
    let part = part_path(&d.dest);
    let net = Net { proxy, user_agent: s.cfg.network.agent() };
    // Dropping the download kills ffmpeg
    let outcome = tokio::select! {
        o = download(&s, &d, &net, &part, &log, &live) => o,
        o = control => o,
        _ = stop.wait_for(|v| *v) => Outcome::Interrupted,
    };
    s.proxy.unregister(d.id);
    let _ = tokio::fs::remove_file(subtitle_path(&log)).await;
    if !matches!(outcome, Outcome::Done(_)) {
        let _ = tokio::fs::remove_file(&part).await;
    }

    let mut p = *live.lock().unwrap_or_else(|e| e.into_inner());
    p.bytes = bytes.load(Ordering::Relaxed);
    let _ = s.db.progress(d.id, &p);
    let (status, message) = match outcome {
        Outcome::Done(m) => (Status::Done, m),
        Outcome::Skipped(m) => (Status::Skipped, Some(m)),
        Outcome::Failed(m) => (Status::Failed, Some(m)),
        Outcome::Interrupted => (Status::Pending, Some(tr!("message.interrupted"))),
    };
    if let Err(e) = s.db.set_status(d.id, status, message.as_deref()) {
        (s.report)(format!("{e:#}"));
    }
    if status == Status::Failed && s.cfg.notify.on_failure {
        send(s, Notification::item_failed(&Download { status, message, log: Some(log), ..d })).await;
    }
}

fn part_path(dest: &Path) -> PathBuf {
    let mut s: OsString = dest.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

fn subtitle_path(log: &Path) -> PathBuf {
    log.with_extension("sub")
}

async fn download(s: &Shared, d: &Download, net: &Net, part: &Path, log: &Path, live: &Live) -> Outcome {
    if d.dest.exists() {
        return Outcome::Skipped(tr!("message.target_exists"));
    }
    if let Some(dir) = d.dest.parent()
        && let Err(e) = tokio::fs::create_dir_all(dir).await
    {
        return Outcome::Failed(tr!("message.target_dir", error = e));
    }
    let _ = tokio::fs::create_dir_all(s.dirs.logs()).await;
    let mut log_file = match tokio::fs::File::create(log).await {
        Ok(f) => f,
        Err(e) => return Outcome::Failed(tr!("message.log_file", path = log.display(), error = e)),
    };
    let _ = s.db.set_log(d.id, log);

    let mut notes = Vec::new();
    let mut sub_lang = None;
    if s.cfg.download.subtitles && !d.video.url_subtitle.is_empty() {
        match fetch_subtitle(&s.client, &d.video, &subtitle_path(log)).await {
            Ok(lang) => sub_lang = Some(lang),
            Err(e) => {
                let _ = log_file.write_all(format!("# {}: {e:#}\n", d.video.url_subtitle).as_bytes()).await;
                notes.push(tr!("message.no_subtitles"));
            }
        }
    }

    let mut last = tr!("message.no_url");
    let urls = d.video.urls(d.quality);
    'urls: for (i, url) in urls.iter().enumerate() {
        if i > 0 {
            notes.push(tr!("message.other_quality"));
            notes.dedup();
        }
        for attempt in 1..=s.cfg.download.attempts.max(1) {
            if attempt > 1 {
                tokio::time::sleep(RETRY_DELAY * 3u32.pow(attempt.min(5) - 2)).await;
            }
            let a = Attempt { s, d, url, net, sub_lang: sub_lang.as_deref(), part, log };
            let (e, info) = match a.run(&mut log_file, live).await {
                Ok(()) => return finish(d, part, notes).await,
                Err(e) => e,
            };
            last = e;
            if info.disk_full {
                break 'urls;
            }
            if info.http_error {
                continue 'urls;
            }
        }
        // The server works but keeps failing: other qualities will not help
        break;
    }
    Outcome::Failed(last)
}

async fn finish(d: &Download, part: &Path, notes: Vec<String>) -> Outcome {
    if d.dest.exists() {
        return Outcome::Failed(tr!("message.target_appeared"));
    }
    match tokio::fs::rename(part, &d.dest).await {
        Ok(()) => Outcome::Done((!notes.is_empty()).then(|| notes.join(", "))),
        Err(e) => Outcome::Failed(tr!("message.rename_failed", error = e)),
    }
}

/// Saves the subtitles in a format ffmpeg can read, returns the language.
async fn fetch_subtitle(client: &Client, v: &Video, path: &Path) -> Result<String> {
    let sub = subtitle::convert(&client.fetch(&v.url_subtitle).await?.1)?;
    tokio::fs::write(path, &sub.text).await?;
    let lang = sub.lang.or_else(|| v.channel.strip_prefix("ARTE.").map(str::to_lowercase));
    Ok(match lang.as_deref() {
        Some("en") => "eng",
        Some("fr") => "fre",
        Some("es") => "spa",
        Some("it") => "ita",
        Some("pl") => "pol",
        _ => "ger",
    }
    .into())
}

struct Attempt<'a> {
    s: &'a Shared,
    d: &'a Download,
    url: &'a str,
    net: &'a Net,
    sub_lang: Option<&'a str>,
    part: &'a Path,
    log: &'a Path,
}

impl Attempt<'_> {
    /// One ffmpeg run including the check of the result.
    async fn run(&self, log: &mut tokio::fs::File, live: &Live) -> Result<(), (String, LogInfo)> {
        let tools = &self.s.cfg.tools;
        let mut info = LogInfo::default();
        let source = if hls::is_playlist(self.url) {
            match hls::resolve(&self.s.client, self.url, self.d.quality).await {
                Ok(s) => s,
                Err(e) => {
                    let status = e.downcast_ref::<reqwest::Error>().and_then(|e| e.status());
                    info.http_error = status.is_some_and(|s| s.is_client_error()) || e.is::<GeoBlocked>();
                    let e = format!("{e:#}");
                    let _ = log.write_all(format!("# {}\n# {e}\n", self.url).as_bytes()).await;
                    return Err((e, info));
                }
            }
        } else {
            Source { url: self.url.into(), ..Source::default() }
        };
        let sub_path = subtitle_path(self.log);
        let args = ffmpeg::args(&ffmpeg::Job {
            source: &source,
            net: self.net,
            subtitle: self.sub_lang.map(|lang| SubtitleInput { path: &sub_path, lang }),
            title: &self.d.video.title,
            website: &self.d.video.url_website,
            out: self.part,
        });
        let line = self.s.proxy.redact(&ffmpeg::shell_line(&tools.ffmpeg, &args));
        let _ = log.write_all(format!("# {line}\n\n").as_bytes()).await;

        let child = Command::new(&tools.ffmpeg)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(c) => c,
            Err(e) => return Err((format!("{}: {e}", tr!("common.cannot_start", cmd = tools.ffmpeg)), info)),
        };
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");
        let known = if source.duration > 0.0 { source.duration } else { self.d.video.duration as f64 };
        let shared_info = Mutex::new(&mut info);
        let (_, last, status) = tokio::join!(
            async {
                let mut parser = ProgressParser::default();
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let (fps, duration) = {
                        let i = shared_info.lock().unwrap_or_else(|e| e.into_inner());
                        (i.fps, i.duration)
                    };
                    if let Some(seconds) = parser.feed(&l, fps) {
                        let mut p = live.lock().unwrap_or_else(|e| e.into_inner());
                        p.total = if duration > 0.0 { duration } else { known };
                        p.seconds = seconds;
                    }
                }
            },
            read_log(stderr, log, &shared_info),
            child.wait(),
        );
        match status {
            Ok(st) if st.success() => {}
            Ok(st) => return Err((format!("ffmpeg {st}: {}", self.s.proxy.redact(&last)), info)),
            Err(e) => return Err((format!("ffmpeg: {e}"), info)),
        }
        // ffmpeg also reports success for incomplete files
        if info.lost_segments {
            return Err((tr!("message.lost_segments"), info));
        }
        let expected = if source.duration == 0.0 && info.duration > 0.0 { info.duration } else { known };
        // A placeholder clip is complete, but much shorter than announced
        let expected = if expected * 2.0 < self.d.video.duration as f64 { self.d.video.duration as f64 } else { expected };
        match ffmpeg::track_duration(&tools.ffprobe, self.part).await {
            Ok(got) if got + (expected * 0.01).max(3.0) < expected => {
                let (got, expected) = (crate::ui::widgets::fmt_duration(got), crate::ui::widgets::fmt_duration(expected));
                Err((tr!("message.incomplete", got = got, expected = expected), info))
            }
            Ok(_) => Ok(()),
            Err(e) => Err((format!("{e:#}"), info)),
        }
    }
}

/// Copies stderr to the log file, returns the last line.
async fn read_log(stderr: impl AsyncRead + Unpin, log: &mut tokio::fs::File, info: &Mutex<&mut LogInfo>) -> String {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    let mut last = String::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let _ = log.write_all(&buf).await;
                let line = String::from_utf8_lossy(&buf).trim().to_string();
                info.lock().unwrap_or_else(|e| e.into_inner()).feed(&line);
                if !line.is_empty() {
                    last = line;
                }
            }
        }
    }
    let _ = log.flush().await;
    last
}

#[cfg(test)]
mod tests;
