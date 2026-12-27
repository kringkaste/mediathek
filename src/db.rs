//! Shared SQLite database: subscriptions, hits, download queue.
//!
//! The TUI and the services each open their own connection. Everything they
//! have to tell each other goes through these tables.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use crate::api::{Quality, Video};

const VERSION: i64 = 2;
const SCHEMA: &str = "
CREATE TABLE subscriptions (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    query TEXT NOT NULL,
    variants INTEGER NOT NULL,
    auto INTEGER NOT NULL,
    dir TEXT NOT NULL,
    template TEXT NOT NULL,
    quality TEXT NOT NULL,
    active INTEGER NOT NULL,
    last_run INTEGER,
    error TEXT
);
CREATE TABLE hits (
    id INTEGER PRIMARY KEY,
    sub_id INTEGER NOT NULL REFERENCES subscriptions(id) ON DELETE CASCADE,
    video_id TEXT NOT NULL,
    url TEXT NOT NULL,
    video TEXT NOT NULL,
    status TEXT NOT NULL,
    found INTEGER NOT NULL,
    UNIQUE (sub_id, video_id)
);
CREATE INDEX hits_url ON hits (sub_id, url);
CREATE INDEX hits_status ON hits (status);
CREATE TABLE downloads (
    id INTEGER PRIMARY KEY,
    position INTEGER NOT NULL,
    video TEXT NOT NULL,
    base TEXT NOT NULL,
    dest TEXT NOT NULL,
    quality TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    cancel INTEGER NOT NULL DEFAULT 0,
    message TEXT,
    log TEXT,
    seconds REAL NOT NULL DEFAULT 0,
    total REAL NOT NULL DEFAULT 0,
    bytes INTEGER NOT NULL DEFAULT 0,
    speed REAL NOT NULL DEFAULT 0
);
CREATE INDEX downloads_status ON downloads (status, position);
-- never two open downloads with the same target
CREATE UNIQUE INDEX downloads_open ON downloads (dest) WHERE status IN ('pending', 'running');
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";
/// Version 1 to 2: since when a subscription fails, and whether that was reported.
const FAILURES: &str = "
ALTER TABLE subscriptions ADD COLUMN failing_since INTEGER;
ALTER TABLE subscriptions ADD COLUMN failure_reported INTEGER NOT NULL DEFAULT 0;
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pending,
    Running,
    Done,
    Skipped,
    Failed,
}

impl Status {
    const ALL: [Status; 5] = [Status::Pending, Status::Running, Status::Done, Status::Skipped, Status::Failed];

    fn key(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Running => "running",
            Status::Done => "done",
            Status::Skipped => "skipped",
            Status::Failed => "failed",
        }
    }

    pub fn is_open(self) -> bool {
        matches!(self, Status::Pending | Status::Running)
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Status::Pending => "·",
            Status::Running => "▶",
            Status::Done => "✔",
            Status::Skipped => "↷",
            Status::Failed => "✘",
        }
    }

    pub fn label(self) -> String {
        match self {
            Status::Pending => tr!("status.pending"),
            Status::Running => tr!("status.running"),
            Status::Done => tr!("status.done"),
            Status::Skipped => tr!("status.skipped"),
            Status::Failed => tr!("status.failed"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Download {
    pub id: i64,
    pub video: Video,
    /// Target directory, `dest` is below it.
    pub base: PathBuf,
    pub dest: PathBuf,
    pub quality: Quality,
    pub status: Status,
    pub message: Option<String>,
    pub log: Option<PathBuf>,
    pub progress: Progress,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Progress {
    /// Finished playing time in seconds.
    pub seconds: f64,
    /// Total playing time in seconds, 0 = unknown.
    pub total: f64,
    /// Bytes received over the network.
    pub bytes: u64,
    /// Bytes per second.
    pub speed: f64,
}

#[derive(Debug, Clone)]
pub struct NewDownload {
    pub video: Video,
    pub base: PathBuf,
    pub dest: PathBuf,
    pub quality: Quality,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Subscription {
    /// 0 = not saved yet.
    pub id: i64,
    pub name: String,
    /// Search terms, see `api::Query`.
    pub query: String,
    /// Include audio description, sign language, trailers …
    pub variants: bool,
    /// Queue hits immediately instead of collecting them in the inbox.
    pub auto: bool,
    pub dir: String,
    /// Empty = templates from the config.
    pub template: String,
    pub quality: Quality,
    pub active: bool,
    pub last_run: Option<i64>,
    pub error: Option<String>,
    /// First error since the last successful search.
    pub failing_since: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitStatus {
    New,
    Queued,
    Dismissed,
}

impl HitStatus {
    fn key(self) -> &'static str {
        match self {
            HitStatus::New => "new",
            HitStatus::Queued => "queued",
            HitStatus::Dismissed => "dismissed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub id: i64,
    pub sub_id: i64,
    pub sub_name: String,
    pub video: Video,
}

fn quality_key(q: Quality) -> &'static str {
    match q {
        Quality::Hd => "hd",
        Quality::Normal => "normal",
        Quality::Low => "low",
    }
}

fn quality(s: &str) -> Quality {
    match s {
        "low" => Quality::Low,
        "normal" => Quality::Normal,
        _ => Quality::Hd,
    }
}

/// Paths are stored as text; the names come from the TUI and are UTF-8.
fn text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn video(row: &Row, col: &str) -> rusqlite::Result<Video> {
    Ok(serde_json::from_str(&row.get::<_, String>(col)?).unwrap_or_default())
}

fn download(row: &Row) -> rusqlite::Result<Download> {
    let status: String = row.get("status")?;
    Ok(Download {
        id: row.get("id")?,
        video: video(row, "video")?,
        base: PathBuf::from(row.get::<_, String>("base")?),
        dest: PathBuf::from(row.get::<_, String>("dest")?),
        quality: quality(&row.get::<_, String>("quality")?),
        status: Status::ALL.into_iter().find(|s| s.key() == status).unwrap_or(Status::Failed),
        message: row.get("message")?,
        log: row.get::<_, Option<String>>("log")?.map(PathBuf::from),
        progress: Progress {
            seconds: row.get("seconds")?,
            total: row.get("total")?,
            bytes: row.get::<_, i64>("bytes")? as u64,
            speed: row.get("speed")?,
        },
    })
}

fn subscription(row: &Row) -> rusqlite::Result<Subscription> {
    Ok(Subscription {
        id: row.get("id")?,
        name: row.get("name")?,
        query: row.get("query")?,
        variants: row.get("variants")?,
        auto: row.get("auto")?,
        dir: row.get("dir")?,
        template: row.get("template")?,
        quality: quality(&row.get::<_, String>("quality")?),
        active: row.get("active")?,
        last_run: row.get("last_run")?,
        error: row.get("error")?,
        failing_since: row.get("failing_since")?,
    })
}

fn insert_download(c: &Connection, d: &NewDownload) -> rusqlite::Result<bool> {
    let n = c.execute(
        "INSERT OR IGNORE INTO downloads (position, video, base, dest, quality)
         VALUES ((SELECT COALESCE(MAX(position), 0) + 1 FROM downloads), ?1, ?2, ?3, ?4)",
        params![json(&d.video), text(&d.base), text(&d.dest), quality_key(d.quality)],
    )?;
    Ok(n > 0)
}

fn json(v: &Video) -> String {
    serde_json::to_string(v).expect("plain struct")
}

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let context = || tr!("db.open", path = path.display());
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(context)?;
            share_with_group(dir, path).with_context(context)?;
        }
        Self::init(Connection::open(path).with_context(context)?).with_context(context)
    }

    fn init(mut c: Connection) -> Result<Self> {
        c.busy_timeout(Duration::from_secs(10))?;
        c.pragma_update(None, "journal_mode", "WAL")?;
        c.pragma_update(None, "synchronous", "NORMAL")?;
        c.pragma_update(None, "foreign_keys", true)?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = tx.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?;
        if !(0..=VERSION).contains(&version) {
            bail!("{}", tr!("db.version", version = version));
        }
        for step in [SCHEMA, FAILURES].iter().skip(version as usize) {
            tx.execute_batch(step)?;
        }
        tx.pragma_update(None, "user_version", VERSION)?;
        tx.commit()?;
        Ok(Self(Arc::new(Mutex::new(c))))
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---------- Queue ----------

    /// Appends downloads. Returns how many were new (same target = already queued).
    pub fn enqueue(&self, items: &[NewDownload]) -> Result<usize> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut n = 0;
        for d in items {
            n += usize::from(insert_download(&tx, d)?);
        }
        tx.commit()?;
        Ok(n)
    }

    pub fn downloads(&self) -> Result<Vec<Download>> {
        let c = self.conn();
        let mut st = c.prepare_cached("SELECT * FROM downloads ORDER BY position, id")?;
        Ok(st.query_map([], download)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get(&self, id: i64) -> Result<Option<Download>> {
        Ok(self.conn().query_row("SELECT * FROM downloads WHERE id = ?1", [id], download).optional()?)
    }

    /// Marks the next pending download as running and returns it.
    pub fn claim_next(&self) -> Result<Option<Download>> {
        Ok(self
            .conn()
            .query_row(
                "UPDATE downloads SET status = 'running', cancel = 0, message = NULL, log = NULL,
                    seconds = 0, total = 0, bytes = 0, speed = 0
                 WHERE id = (SELECT id FROM downloads WHERE status = 'pending' ORDER BY position, id LIMIT 1)
                 RETURNING *",
                [],
                download,
            )
            .optional()?)
    }

    pub fn set_log(&self, id: i64, log: &Path) -> Result<()> {
        self.conn().execute("UPDATE downloads SET log = ?2 WHERE id = ?1", params![id, text(log)])?;
        Ok(())
    }

    /// Saves the progress. Returns true if the user wants to cancel.
    pub fn progress(&self, id: i64, p: &Progress) -> Result<bool> {
        Ok(self
            .conn()
            .query_row(
                "UPDATE downloads SET seconds = ?2, total = ?3, bytes = ?4, speed = ?5 WHERE id = ?1 RETURNING cancel",
                params![id, p.seconds, p.total, p.bytes as i64, p.speed],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(true))
    }

    pub fn set_status(&self, id: i64, status: Status, message: Option<&str>) -> Result<()> {
        self.conn().execute(
            "UPDATE downloads SET status = ?2, message = ?3, cancel = 0, speed = 0 WHERE id = ?1",
            params![id, status.key(), message],
        )?;
        Ok(())
    }

    /// Downloads that were running when the worker died start over.
    pub fn reset_running(&self) -> Result<()> {
        self.conn().execute(
            "UPDATE downloads SET status = 'pending', cancel = 0, speed = 0, message = ?1 WHERE status = 'running'",
            [tr!("message.interrupted")],
        )?;
        Ok(())
    }

    /// Asks the worker to stop a running download, or skips a pending one.
    pub fn cancel(&self, id: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE downloads SET cancel = status = 'running',
                message = CASE status WHEN 'pending' THEN ?2 ELSE message END,
                status = CASE status WHEN 'pending' THEN 'skipped' ELSE status END
             WHERE id = ?1 AND status IN ('pending', 'running')",
            params![id, tr!("message.skipped_by_user")],
        )?;
        Ok(())
    }

    /// Puts a finished download back at the end. False if the target is queued already.
    pub fn retry(&self, id: i64) -> Result<bool> {
        let n = self.conn().execute(
            "UPDATE OR IGNORE downloads SET status = 'pending', message = NULL,
                position = (SELECT MAX(position) + 1 FROM downloads)
             WHERE id = ?1 AND status IN ('failed', 'skipped', 'done')",
            [id],
        )?;
        Ok(n > 0)
    }

    /// Swaps the positions of two downloads.
    pub fn swap(&self, a: i64, b: i64) -> Result<()> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pos = |id: i64| {
            tx.query_row("SELECT position FROM downloads WHERE id = ?1", [id], |r| r.get::<_, i64>(0)).optional()
        };
        if let (Some(pa), Some(pb)) = (pos(a)?, pos(b)?) {
            for (id, p) in [(a, pb), (b, pa)] {
                tx.execute("UPDATE downloads SET position = ?2 WHERE id = ?1", [id, p])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn remove(&self, id: i64) -> Result<()> {
        self.conn().execute("DELETE FROM downloads WHERE id = ?1 AND status NOT IN ('pending', 'running')", [id])?;
        Ok(())
    }

    pub fn clear_finished(&self) -> Result<usize> {
        Ok(self.conn().execute("DELETE FROM downloads WHERE status NOT IN ('pending', 'running')", [])?)
    }

    // ---------- Meta ----------

    fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self.conn().query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional()?)
    }

    fn set_meta(&self, key: &str, value: Option<String>) -> Result<()> {
        let c = self.conn();
        match value {
            Some(v) => c.execute("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)", params![key, v])?,
            None => c.execute("DELETE FROM meta WHERE key = ?1", [key])?,
        };
        Ok(())
    }

    pub fn paused(&self) -> Result<bool> {
        Ok(self.meta("paused")?.is_some())
    }

    pub fn set_paused(&self, paused: bool) -> Result<()> {
        self.set_meta("paused", paused.then(|| "1".into()))
    }

    /// Bandwidth limit set in the TUI (Mbit/s), overrides the config.
    pub fn limit(&self) -> Result<Option<f64>> {
        Ok(self.meta("limit_mbit")?.and_then(|v| v.parse().ok()))
    }

    pub fn set_limit(&self, limit: Option<f64>) -> Result<()> {
        self.set_meta("limit_mbit", limit.map(|l| l.to_string()))
    }

    pub fn beat(&self) -> Result<()> {
        self.set_meta("heartbeat", Some(now().to_string()))
    }

    /// Whether a worker has reported within the last seconds.
    pub fn worker_alive(&self) -> Result<bool> {
        let last: i64 = self.meta("heartbeat")?.and_then(|v| v.parse().ok()).unwrap_or(0);
        Ok(now() - last <= 10)
    }

    // ---------- Subscriptions ----------

    pub fn subscriptions(&self) -> Result<Vec<Subscription>> {
        let c = self.conn();
        let mut st = c.prepare_cached("SELECT * FROM subscriptions ORDER BY name COLLATE NOCASE, id")?;
        Ok(st.query_map([], subscription)?.collect::<rusqlite::Result<_>>()?)
    }

    /// Inserts (id 0) or updates; returns the id. Changes restart the failure period.
    pub fn save_subscription(&self, s: &Subscription) -> Result<i64> {
        let c = self.conn();
        c.execute(
            "INSERT INTO subscriptions (id, name, query, variants, auto, dir, template, quality, active)
             VALUES (NULLIF(?1, 0), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (id) DO UPDATE SET name = ?2, query = ?3, variants = ?4, auto = ?5, dir = ?6,
                template = ?7, quality = ?8, active = ?9, failing_since = NULL, failure_reported = 0",
            params![s.id, s.name, s.query, s.variants, s.auto, s.dir, s.template, quality_key(s.quality), s.active],
        )?;
        Ok(if s.id == 0 { c.last_insert_rowid() } else { s.id })
    }

    pub fn delete_subscription(&self, id: i64) -> Result<()> {
        self.conn().execute("DELETE FROM subscriptions WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn subscription_ran(&self, id: i64, error: Option<&str>) -> Result<()> {
        self.conn().execute(
            "UPDATE subscriptions SET last_run = ?2, error = ?3,
                failing_since = CASE WHEN ?3 IS NULL THEN NULL ELSE COALESCE(failing_since, ?2) END,
                failure_reported = failure_reported AND ?3 IS NOT NULL
             WHERE id = ?1",
            params![id, now(), error],
        )?;
        Ok(())
    }

    /// Active subscriptions failing since `before` or longer, unless reported already.
    pub fn unreported_failures(&self, before: i64) -> Result<Vec<Subscription>> {
        let c = self.conn();
        let mut st = c.prepare_cached(
            "SELECT * FROM subscriptions WHERE active AND NOT failure_reported AND failing_since <= ?1
             ORDER BY name COLLATE NOCASE, id",
        )?;
        Ok(st.query_map([before], subscription)?.collect::<rusqlite::Result<_>>()?)
    }

    /// Stays silent about these until they have worked again.
    pub fn failures_reported(&self, subs: &[Subscription]) -> Result<()> {
        let c = self.conn();
        for s in subs {
            c.execute("UPDATE subscriptions SET failure_reported = 1 WHERE id = ?1", [s.id])?;
        }
        Ok(())
    }

    /// Stores a hit unless ID or URL are known for this subscription. With a
    /// download, the hit is queued in the same transaction.
    pub fn add_hit(&self, sub_id: i64, v: &Video, status: HitStatus, dl: Option<&NewDownload>) -> Result<bool> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "INSERT OR IGNORE INTO hits (sub_id, video_id, url, video, status, found)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6
             WHERE EXISTS (SELECT 1 FROM subscriptions WHERE id = ?1)
               AND NOT EXISTS (SELECT 1 FROM hits WHERE sub_id = ?1 AND url = ?3)",
            params![sub_id, v.id, v.url_video, json(v), status.key(), now()],
        )?;
        if n > 0
            && let Some(d) = dl
        {
            insert_download(&tx, d)?;
        }
        tx.commit()?;
        Ok(n > 0)
    }

    /// New hits of all subscriptions, newest broadcast first within each one.
    pub fn inbox(&self) -> Result<Vec<Hit>> {
        let c = self.conn();
        let mut st = c.prepare_cached(
            "SELECT h.id, h.sub_id, s.name, h.video FROM hits h JOIN subscriptions s ON s.id = h.sub_id
             WHERE h.status = 'new'
             ORDER BY s.name COLLATE NOCASE, s.id, json_extract(h.video, '$.timestamp') DESC",
        )?;
        let hits = st.query_map([], |r| {
            Ok(Hit { id: r.get("id")?, sub_id: r.get("sub_id")?, sub_name: r.get("name")?, video: video(r, "video")? })
        })?;
        Ok(hits.collect::<rusqlite::Result<_>>()?)
    }

    /// Dismisses hits, or queues them together with their downloads.
    pub fn resolve_hits(&self, ids: &[i64], status: HitStatus, dls: &[NewDownload]) -> Result<usize> {
        let mut c = self.conn();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for id in ids {
            tx.execute("UPDATE hits SET status = ?2 WHERE id = ?1", params![id, status.key()])?;
        }
        let mut n = 0;
        for d in dls {
            n += usize::from(insert_download(&tx, d)?);
        }
        tx.commit()?;
        Ok(n)
    }
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// In a setgid directory (system service) the group must be able to write to
/// the database, no matter who creates it. SQLite copies the mode to its WAL.
fn share_with_group(dir: &Path, db: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if db.exists() || std::fs::metadata(dir)?.mode() & 0o2000 == 0 {
        return Ok(());
    }
    let f = std::fs::File::options().create(true).append(true).open(db)?;
    f.set_permissions(std::fs::Permissions::from_mode(0o660))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn memory() -> Db {
        Db::init(Connection::open_in_memory().unwrap()).unwrap()
    }

    pub fn item(name: &str) -> NewDownload {
        NewDownload {
            video: Video { id: name.into(), title: name.into(), url_video: format!("https://x/{name}"), ..Video::default() },
            base: "/out".into(),
            dest: format!("/out/{name}.mkv").into(),
            quality: Quality::Hd,
        }
    }

    impl Db {
        pub fn set_failing_since(&self, id: i64, t: i64) {
            self.conn().execute("UPDATE subscriptions SET failing_since = ?2 WHERE id = ?1", [id, t]).unwrap();
        }
    }

    #[test]
    fn queue_order_and_status() {
        let db = memory();
        assert_eq!(db.enqueue(&[item("a"), item("b"), item("c"), item("a")]).unwrap(), 3);
        let ids: Vec<i64> = db.downloads().unwrap().iter().map(|d| d.id).collect();
        db.swap(ids[0], ids[1]).unwrap();
        let first = db.claim_next().unwrap().unwrap();
        assert_eq!((first.video.title.as_str(), first.status), ("b", Status::Running));

        db.cancel(first.id).unwrap();
        assert!(db.progress(first.id, &Progress { seconds: 1.0, ..Progress::default() }).unwrap());
        db.set_status(first.id, Status::Skipped, Some("x")).unwrap();
        db.cancel(ids[0]).unwrap();
        assert_eq!(db.get(ids[0]).unwrap().unwrap().status, Status::Skipped);
        assert_eq!(db.claim_next().unwrap().unwrap().video.title, "c");
        assert!(db.claim_next().unwrap().is_none());

        db.reset_running().unwrap();
        assert!(db.retry(ids[0]).unwrap());
        assert_eq!(db.claim_next().unwrap().unwrap().video.title, "c");
        assert_eq!(db.clear_finished().unwrap(), 1);
        assert_eq!(db.downloads().unwrap().len(), 2);
    }

    #[test]
    fn retry_with_queued_target() {
        let db = memory();
        db.enqueue(&[item("a")]).unwrap();
        let id = db.claim_next().unwrap().unwrap().id;
        db.set_status(id, Status::Failed, None).unwrap();
        db.enqueue(&[item("a")]).unwrap();
        assert!(!db.retry(id).unwrap());
    }

    #[test]
    fn hits_are_reported_once() {
        let db = memory();
        let sub = Subscription { name: "S".into(), query: "x".into(), active: true, ..Subscription::default() };
        let id = db.save_subscription(&sub).unwrap();
        let mut v = item("a").video;
        assert!(db.add_hit(id, &v, HitStatus::New, None).unwrap());
        assert!(!db.add_hit(id, &v, HitStatus::New, None).unwrap());
        // same video under a new ID
        v.id = "other".into();
        assert!(!db.add_hit(id, &v, HitStatus::New, None).unwrap());
        assert!(db.add_hit(id, &item("b").video, HitStatus::Queued, Some(&item("b"))).unwrap());
        assert_eq!(db.downloads().unwrap().len(), 1);

        let inbox = db.inbox().unwrap();
        assert_eq!((inbox.len(), inbox[0].sub_name.as_str()), (1, "S"));
        db.resolve_hits(&[inbox[0].id], HitStatus::Dismissed, &[]).unwrap();
        assert!(db.inbox().unwrap().is_empty());
        assert!(!db.add_hit(id, &item("a").video, HitStatus::New, None).unwrap());

        // editing keeps the hits, deleting removes them
        db.save_subscription(&Subscription { id, name: "T".into(), ..sub }).unwrap();
        assert!(!db.add_hit(id, &item("a").video, HitStatus::New, None).unwrap());
        db.delete_subscription(id).unwrap();
        assert!(!db.add_hit(id, &item("c").video, HitStatus::New, None).unwrap());
    }

    #[test]
    fn failures_are_reported_once() {
        let db = memory();
        let mut sub = Subscription { name: "S".into(), query: "x".into(), active: true, ..Subscription::default() };
        sub.id = db.save_subscription(&sub).unwrap();
        let due = |before| db.unreported_failures(before).unwrap();
        let fail = || db.subscription_ran(sub.id, Some("e")).unwrap();
        assert!(due(now()).is_empty());
        fail();
        assert!(due(now() - 60).is_empty());
        // later errors do not restart the period
        db.set_failing_since(sub.id, 100);
        fail();
        assert_eq!(due(100)[0].failing_since, Some(100));
        db.failures_reported(&due(100)).unwrap();
        fail();
        assert!(due(now()).is_empty());
        // success, and then it counts again
        db.subscription_ran(sub.id, None).unwrap();
        assert!(due(now()).is_empty());
        fail();
        assert_eq!(due(now()).len(), 1);
        // paused ones are not reported, saving starts over
        db.save_subscription(&Subscription { active: false, ..sub.clone() }).unwrap();
        fail();
        assert!(due(now()).is_empty());
        db.save_subscription(&sub).unwrap();
        assert!(due(now()).is_empty());
    }

    #[test]
    fn migrates_version_1() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        c.execute_batch(
            "INSERT INTO subscriptions (name, query, variants, auto, dir, template, quality, active, error)
             VALUES ('S', 'x', 0, 0, '', '', 'hd', 1, 'old'); PRAGMA user_version = 1;",
        )
        .unwrap();
        let db = Db::init(c).unwrap();
        let s = db.subscriptions().unwrap().remove(0);
        assert_eq!((s.name.as_str(), s.error.as_deref(), s.failing_since), ("S", Some("old"), None));

        let c = Connection::open_in_memory().unwrap();
        c.pragma_update(None, "user_version", VERSION + 1).unwrap();
        assert!(Db::init(c).is_err());
    }

    #[test]
    fn meta_values() {
        let db = memory();
        assert_eq!((db.paused().unwrap(), db.limit().unwrap(), db.worker_alive().unwrap()), (false, None, false));
        db.set_paused(true).unwrap();
        db.set_limit(Some(2.5)).unwrap();
        db.beat().unwrap();
        assert_eq!((db.paused().unwrap(), db.limit().unwrap(), db.worker_alive().unwrap()), (true, Some(2.5), true));
        db.set_limit(None).unwrap();
        assert_eq!(db.limit().unwrap(), None);
    }

    #[test]
    fn shared_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mediathek-db-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        if std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o2770)).is_err() {
            // The Nix sandbox forbids setgid; test.nix covers this case
            return std::fs::remove_dir_all(&dir).unwrap();
        }
        let path = dir.join("m.db");
        let (a, b) = (Db::open(&path).unwrap(), Db::open(&path).unwrap());
        a.enqueue(&[item("a")]).unwrap();
        assert_eq!(b.downloads().unwrap().len(), 1);
        for f in ["m.db", "m.db-wal", "m.db-shm"] {
            assert_eq!(std::fs::metadata(dir.join(f)).unwrap().permissions().mode() & 0o777, 0o660, "{f}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
