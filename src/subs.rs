//! Runs subscriptions: saved searches that report every video once.

use anyhow::Result;

use crate::api::{Client, MAX_PAGE, Query, Video};
use crate::config::{Config, Naming, Notify};
use crate::db::{Db, HitStatus, NewDownload, Subscription, now};
use crate::naming;
use crate::notify::{self, Notification};

/// The newest videos; more than that is hardly a useful subscription.
const MAX_HITS: usize = 2 * MAX_PAGE;

/// Shorter outages are not worth a notification, the next run catches up.
pub const FAILURE_HOURS: i64 = 24;

/// All current hits of a subscription, newest first.
pub async fn search(client: &Client, cfg: &Config, sub: &Subscription) -> Result<Vec<Video>> {
    fetch(client, cfg, sub, MAX_HITS).await
}

/// `cap` applies if the server has more than `MAX_HITS`.
async fn fetch(client: &Client, cfg: &Config, sub: &Subscription, cap: usize) -> Result<Vec<Video>> {
    let query = Query::parse(&sub.query).map_err(anyhow::Error::msg)?.with_filter(&cfg.search.query());
    let mut videos = Vec::new();
    let mut offset = 0;
    loop {
        let page = client.search(&query, sub.variants, offset, MAX_PAGE).await?;
        videos.extend(page.videos);
        offset += page.fetched;
        let end = if page.total > MAX_HITS { cap } else { page.total };
        if page.fetched == 0 || offset >= end {
            return Ok(videos);
        }
    }
}

/// Queue entry with the target settings of a subscription.
pub fn plan(sub: &Subscription, naming: &Naming, v: &Video) -> Result<NewDownload, String> {
    let base = naming::target_dir(&sub.dir)?;
    let dest = naming::auto_dest(&base, &sub.template, naming, v)?;
    Ok(NewDownload { video: v.clone(), base, dest, quality: sub.quality })
}

/// Stores unknown videos in the inbox or the queue and returns them.
pub fn store(db: &Db, naming: &Naming, sub: &Subscription, videos: &[Video]) -> Result<Vec<Video>> {
    let mut new = Vec::new();
    // oldest first, so that episodes are queued in order
    for v in videos.iter().rev() {
        let (status, dl) = if sub.auto {
            (HitStatus::Queued, Some(plan(sub, naming, v).map_err(anyhow::Error::msg)?))
        } else {
            (HitStatus::New, None)
        };
        if db.add_hit(sub.id, v, status, dl.as_ref())? {
            new.push(v.clone());
        }
    }
    Ok(new)
}

/// Remembers videos without reporting them.
pub fn ignore(db: &Db, sub_id: i64, videos: &[Video]) -> Result<()> {
    for v in videos {
        db.add_hit(sub_id, v, HitStatus::Dismissed, None)?;
    }
    Ok(())
}

pub struct Outcome {
    pub name: String,
    /// Hits go to the queue instead of the inbox.
    pub auto: bool,
    /// The new hits.
    pub result: Result<Vec<Video>, String>,
}

/// Runs one subscription (or all active ones). An error does not stop the others.
pub async fn run(db: &Db, client: &Client, cfg: &Config, only: Option<i64>) -> Result<Vec<Outcome>> {
    let mut out = Vec::new();
    for sub in db.subscriptions()? {
        if only.map_or(!sub.active, |id| id != sub.id) {
            continue;
        }
        // Saving has recorded MAX_HITS videos. Looking at fewer now keeps old ones
        // from moving up as "new" when others disappear from the index.
        let result = match fetch(client, cfg, &sub, MAX_PAGE).await {
            Ok(videos) => store(db, &cfg.naming, &sub, &videos),
            Err(e) => Err(e),
        }
        .map_err(|e| format!("{e:#}"));
        db.subscription_ran(sub.id, result.as_ref().err().map(String::as_str))?;
        out.push(Outcome { name: sub.name, auto: sub.auto, result });
    }
    Ok(out)
}

/// Reports new inbox hits and lasting failures after an unattended run.
/// Returns the notifications that could not be sent.
pub async fn report(db: &Db, cfg: &Notify, outcomes: &[Outcome]) -> Result<Vec<String>> {
    let mut errors = Vec::new();
    if cfg.command.trim().is_empty() {
        return Ok(errors);
    }
    let mut failed = |n: &Notification, e: String| errors.push(tr!("notify.failed", event = n.event, error = e));
    if cfg.on_new_hits
        && let Some(n) = Notification::new_hits(outcomes)
        && let Err(e) = notify::send(cfg, &n).await
    {
        failed(&n, e);
    }
    if cfg.on_search_failure {
        let subs = db.unreported_failures(now() - FAILURE_HOURS * 3600)?;
        if !subs.is_empty() {
            let n = Notification::search_failed(&subs);
            match notify::send(cfg, &n).await {
                Ok(()) => db.failures_reported(&subs)?,
                // e.g. no network at all: try again after the next run
                Err(e) => failed(&n, e),
            }
        }
    }
    Ok(errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::memory;

    fn video(id: &str, title: &str) -> Video {
        Video { id: id.into(), topic: "T".into(), title: title.into(), url_video: format!("https://x/{id}"), ..Video::default() }
    }

    #[test]
    fn inbox_or_queue() {
        let db = memory();
        let videos = [video("b", "B (S01/E02)"), video("a", "A (S01/E01)")];
        let naming = Naming::default();
        let mut sub = Subscription { name: "S".into(), dir: "/out".into(), active: true, ..Subscription::default() };
        sub.id = db.save_subscription(&sub).unwrap();
        assert_eq!(store(&db, &naming, &sub, &videos).unwrap().len(), 2);
        assert_eq!(store(&db, &naming, &sub, &videos).unwrap().len(), 0);
        assert_eq!((db.inbox().unwrap().len(), db.downloads().unwrap().len()), (2, 0));

        let mut auto = Subscription { id: 0, auto: true, ..sub };
        auto.id = db.save_subscription(&auto).unwrap();
        ignore(&db, auto.id, &videos[..1]).unwrap();
        assert_eq!(store(&db, &naming, &auto, &videos).unwrap(), [videos[1].clone()]);
        assert_eq!(db.downloads().unwrap()[0].dest.display().to_string(), "/out/T/Season 01/T - S01E01.mkv");
    }

    #[tokio::test]
    async fn reports() {
        let out = std::env::temp_dir().join(format!("mediathek-report-{}", std::process::id()));
        let cmd = |end: &str| Notify {
            command: format!("echo \"$MEDIATHEK_EVENT $MEDIATHEK_SUBSCRIPTIONS\" >> '{}'; {end}", out.display()),
            ..Notify::default()
        };
        let sent = || {
            let s = std::fs::read_to_string(&out).unwrap_or_default();
            let _ = std::fs::remove_file(&out);
            s
        };
        let db = memory();
        let outcome = |name: &str, auto, result| Outcome { name: name.into(), auto, result };
        let hits = [
            outcome("A", false, Ok(vec![video("a", "A")])),
            outcome("Auto", true, Ok(vec![video("b", "B")])),
            outcome("None", false, Ok(vec![])),
            outcome("Bad", false, Err("e".into())),
        ];
        assert!(report(&db, &cmd("true"), &hits).await.unwrap().is_empty());
        assert_eq!(sent(), "new_hits A\n");
        let off = Notify { on_new_hits: false, ..cmd("true") };
        report(&db, &off, &hits).await.unwrap();
        report(&db, &cmd("true"), &hits[1..]).await.unwrap();
        assert_eq!(sent(), "");

        let sub = Subscription { name: "S".into(), active: true, ..Subscription::default() };
        let id = db.save_subscription(&sub).unwrap();
        db.subscription_ran(id, Some("e")).unwrap();
        report(&db, &cmd("true"), &[]).await.unwrap();
        assert_eq!(sent(), "");
        db.set_failing_since(id, now() - FAILURE_HOURS * 3600);
        // an unsent notification is repeated, a sent one is not
        assert_eq!(report(&db, &cmd("false"), &[]).await.unwrap().len(), 1);
        report(&db, &cmd("true"), &[]).await.unwrap();
        report(&db, &cmd("true"), &[]).await.unwrap();
        assert_eq!(sent(), "search_failed S\nsearch_failed S\n");
    }
}
