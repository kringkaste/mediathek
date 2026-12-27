//! Notifications via a freely configurable shell command.
//!
//! The command from `[notify] command` runs via `sh -c` and receives the data
//! as `MEDIATHEK_*` environment variables (see [`Notification::env`]).

use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

use crate::config::Notify;
use crate::db::{Download, Status, Subscription};
use crate::subs::{FAILURE_HOURS, Outcome};
use crate::ui::widgets::fmt_duration;

/// Maximum runtime of the notification command.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Longest list of new hits in a message.
const MAX_LIST: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    /// `finished`, `item_failed`, `new_hits` or `search_failed`
    pub event: &'static str,
    /// `ok`, `errors` or `failed`
    pub status: &'static str,
    /// Short subject, guaranteed ASCII (for mail/HTTP headers).
    pub title: String,
    /// A single line.
    pub summary: String,
    /// Multi-line text including the summary.
    pub body: String,
    extra: Vec<(&'static str, String)>,
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".into())
}

fn ascii(s: String) -> String {
    s.chars().map(|c| if c.is_ascii() && !c.is_ascii_control() { c } else { '?' }).collect()
}

fn name(d: &Download) -> String {
    format!("{} – {}", d.video.topic, d.video.title)
}

impl Notification {
    /// Summary when the queue is done; `items` are the downloads since the last one.
    pub fn finished(items: &[Download], elapsed: Duration) -> Self {
        let count = |s: Status| items.iter().filter(|d| d.status == s).count();
        let (done, failed, skipped) = (count(Status::Done), count(Status::Failed), count(Status::Skipped));
        let host = hostname();
        let runtime = fmt_duration(elapsed.as_secs_f64());
        let summary =
            tr!("notify.summary", host = host, done = done, failed = failed, skipped = skipped, runtime = runtime);
        let mut body = format!("{summary}\n");
        for (status, heading) in [
            (Status::Failed, tr!("notify.heading_failed")),
            (Status::Skipped, tr!("notify.heading_skipped")),
            (Status::Done, tr!("notify.heading_done")),
        ] {
            if count(status) == 0 {
                continue;
            }
            body.push_str(&format!("\n{heading}:\n"));
            for d in items.iter().filter(|d| d.status == status) {
                let message = d.message.as_ref().map(|m| format!(": {m}")).unwrap_or_default();
                body.push_str(&format!("- {}{message}\n", name(d)));
            }
        }
        let title =
            if failed > 0 { tr!("notify.title_errors", failed = failed) } else { tr!("notify.title_ok", done = done) };
        Self {
            event: "finished",
            status: if failed > 0 { "errors" } else { "ok" },
            title: ascii(format!("mediathek@{host}: {title}")),
            summary,
            body,
            extra: vec![
                ("MEDIATHEK_TOTAL", items.len().to_string()),
                ("MEDIATHEK_DONE", done.to_string()),
                ("MEDIATHEK_FAILED", failed.to_string()),
                ("MEDIATHEK_SKIPPED", skipped.to_string()),
                ("MEDIATHEK_RUNTIME", runtime),
            ],
        }
    }

    /// Immediate message when a single download fails.
    pub fn item_failed(d: &Download) -> Self {
        let host = hostname();
        let message = d.message.clone().unwrap_or_default();
        let log = d.log.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        let summary = tr!("notify.item_summary", video = name(d), host = host, message = message);
        let body = format!(
            "{summary}\n{}\n{}\nLog: {log}\n",
            tr!("notify.source", path = d.video.url_website),
            tr!("notify.target", path = d.dest.display())
        );
        Self {
            event: "item_failed",
            status: "failed",
            title: ascii(format!("mediathek@{host}: {}", tr!("notify.title_item"))),
            summary,
            body,
            extra: vec![
                ("MEDIATHEK_VIDEO", name(d)),
                ("MEDIATHEK_DEST", d.dest.display().to_string()),
                ("MEDIATHEK_MESSAGE", message),
                ("MEDIATHEK_LOG", log),
            ],
        }
    }

    /// New videos in the inbox after a search run, `None` if there are none.
    pub fn new_hits(outcomes: &[Outcome]) -> Option<Self> {
        let hits: Vec<_> = outcomes
            .iter()
            .filter(|o| !o.auto)
            .filter_map(|o| o.result.as_ref().ok().filter(|v| !v.is_empty()).map(|v| (&o.name, v)))
            .collect();
        let count: usize = hits.iter().map(|(_, v)| v.len()).sum();
        if count == 0 {
            return None;
        }
        let host = hostname();
        let subs = hits.iter().map(|(name, v)| format!("{name} ({})", v.len())).collect::<Vec<_>>().join(", ");
        let summary = tr!("notify.hits_summary", host = host, count = count, subs = subs);
        let mut body = format!("{summary}\n");
        let mut left = MAX_LIST;
        for (name, videos) in &hits {
            if left == 0 {
                break;
            }
            body.push_str(&format!("\n{name}:\n"));
            for v in videos.iter().take(left) {
                body.push_str(&format!("- {} – {}\n", v.topic, v.title));
            }
            left = left.saturating_sub(videos.len());
        }
        if count > MAX_LIST {
            body.push_str(&format!("\n{}\n", tr!("notify.more", count = count - MAX_LIST)));
        }
        Some(Self {
            event: "new_hits",
            status: "ok",
            title: ascii(format!("mediathek@{host}: {}", tr!("notify.title_hits", count = count))),
            summary,
            body,
            extra: vec![
                ("MEDIATHEK_NEW", count.to_string()),
                ("MEDIATHEK_SUBSCRIPTIONS", hits.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")),
            ],
        })
    }

    /// One message for all subscriptions that have been failing for too long.
    pub fn search_failed(subs: &[Subscription]) -> Self {
        let host = hostname();
        let names = subs.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ");
        let summary = tr!("notify.search_summary", host = host, hours = FAILURE_HOURS, subs = names);
        let mut body = format!("{summary}\n\n");
        for s in subs {
            let since = chrono::DateTime::from_timestamp(s.failing_since.unwrap_or_default(), 0).unwrap_or_default();
            let since = since.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M");
            let error = s.error.as_deref().unwrap_or_default();
            body.push_str(&format!("- {}: {error} ({})\n", s.name, tr!("notify.since", time = since)));
        }
        Self {
            event: "search_failed",
            status: "failed",
            title: ascii(format!("mediathek@{host}: {}", tr!("notify.title_search"))),
            summary,
            body,
            extra: vec![("MEDIATHEK_SUBSCRIPTIONS", names)],
        }
    }

    /// Environment variables for the command.
    pub fn env(&self) -> Vec<(&'static str, String)> {
        let mut env = vec![
            ("MEDIATHEK_EVENT", self.event.to_string()),
            ("MEDIATHEK_STATUS", self.status.to_string()),
            ("MEDIATHEK_HOST", hostname()),
            ("MEDIATHEK_TITLE", self.title.clone()),
            ("MEDIATHEK_SUMMARY", self.summary.clone()),
            ("MEDIATHEK_BODY", self.body.clone()),
        ];
        env.extend(self.extra.iter().cloned());
        env
    }
}

/// Runs the configured command, if there is one.
pub async fn send(cfg: &Notify, n: &Notification) -> Result<(), String> {
    let command = cfg.command.trim();
    if command.is_empty() {
        return Ok(());
    }
    let child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .envs(n.env())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(TIMEOUT, child).await {
        Err(_) => return Err(tr!("notify.timeout", secs = TIMEOUT.as_secs())),
        Ok(Err(e)) => return Err(format!("{}: {e}", tr!("common.cannot_start", cmd = "sh"))),
        Ok(Ok(out)) => out,
    };
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let last = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    Err(format!("{} {last}", out.status).trim().to_string())
}

/// One sample per event for `--test-notify`.
pub fn samples() -> [Notification; 4] {
    let item = |n: u32, status, message: Option<String>| Download {
        id: n.into(),
        video: crate::api::Video {
            topic: "Test".into(),
            title: format!("Video {n}"),
            url_website: "https://example.org/".into(),
            ..Default::default()
        },
        base: "/target".into(),
        dest: format!("/target/Test/Video {n}.mkv").into(),
        quality: Default::default(),
        status,
        message,
        log: Some(format!("/logs/{n}.log").into()),
        progress: Default::default(),
    };
    let items = [
        item(1, Status::Done, None),
        item(2, Status::Failed, Some(tr!("cli.test_message"))),
        item(3, Status::Done, None),
    ];
    let videos = items.iter().map(|d| d.video.clone()).collect();
    let hits = [Outcome { name: "Test".into(), auto: false, result: Ok(videos) }];
    let failing = Subscription {
        name: "Test".into(),
        error: Some(tr!("cli.test_message")),
        failing_since: Some(crate::db::now() - FAILURE_HOURS * 3600),
        ..Default::default()
    };
    [
        Notification::item_failed(&items[1]),
        Notification::finished(&items, Duration::from_secs(3723)),
        Notification::new_hits(&hits).expect("has hits"),
        Notification::search_failed(&[failing]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contents() {
        let [failed, finished, hits, search] = samples();
        assert_eq!((finished.event, finished.status), ("finished", "errors"));
        assert!(finished.title.is_ascii() && finished.title.contains("1 error"), "{}", finished.title);
        assert!(!finished.summary.contains('\n') && finished.summary.contains("1:02:03"));
        assert!(finished.body.contains("Failed:\n- Test – Video 2: (test"), "{}", finished.body);
        assert!(finished.env().contains(&("MEDIATHEK_TOTAL", "3".into())));
        assert_eq!((failed.event, failed.status), ("item_failed", "failed"));
        assert!(failed.env().contains(&("MEDIATHEK_LOG", "/logs/2.log".into())));
        assert!(hits.summary.contains("Test (3)") && hits.body.contains("Test:\n- Test – Video 1\n"), "{}", hits.body);
        assert!(hits.env().contains(&("MEDIATHEK_NEW", "3".into())));
        assert_eq!((search.event, search.status), ("search_failed", "failed"));
        assert!(search.body.contains("- Test: (test") && search.body.contains("(since 2"), "{}", search.body);
    }

    #[test]
    fn long_hit_list() {
        let outcome = |n| Outcome { name: format!("S{n}"), auto: false, result: Ok(vec![Default::default(); n]) };
        let n = Notification::new_hits(&[outcome(40), outcome(30), outcome(5)]).unwrap();
        assert_eq!(n.body.lines().filter(|l| l.starts_with("- ")).count(), MAX_LIST);
        assert!(n.body.contains("25 more") && n.summary.contains("S5 (5)"), "{}", n.body);
    }

    #[tokio::test]
    async fn runs_command_with_env() {
        let out = std::env::temp_dir().join(format!("mediathek-notify-{}", std::process::id()));
        let [n, ..] = samples();
        let cfg = |command: String| Notify { command, ..Notify::default() };
        let cmd = format!("printf '%s|%s' \"$MEDIATHEK_EVENT\" \"$MEDIATHEK_VIDEO\" > '{}'", out.display());
        assert_eq!(send(&cfg(cmd), &n).await, Ok(()));
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "item_failed|Test – Video 2");
        std::fs::remove_file(&out).unwrap();
        assert_eq!(send(&cfg("  ".into()), &n).await, Ok(()));
        let err = send(&cfg("echo boom >&2; exit 3".into()), &n).await.unwrap_err();
        assert!(err.contains("boom") && err.contains('3'), "{err}");
    }
}
