//! Real downloads with ffmpeg from a local web server.

use std::collections::HashMap;
use std::sync::OnceLock;

use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::api::Quality;
use crate::db::NewDownload;

const TTML: &str = r#"<tt:tt xmlns:tt="http://www.w3.org/ns/ttml" xml:lang="de"><tt:body><tt:p begin="10:00:01.000" end="10:00:02.000">Hallo</tt:p></tt:body></tt:tt>"#;

const MASTER: &str = r#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=160x90,AUDIO="a"
none.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2,RESOLUTION=320x180,AUDIO="a"
one_v.m3u8
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",LANGUAGE="de",URI="one_a.m3u8"
"#;

fn ffmpeg(args: &[&str]) {
    let out = std::process::Command::new("ffmpeg").args(["-v", "error", "-y"]).args(args).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// Test files, created once: 10 s of video as MP4 and HLS (2 s per segment).
fn media() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("mediathek-media-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = |n: &str| dir.join(n).display().to_string();
        ffmpeg(&[
            "-f", "lavfi", "-i", "testsrc2=s=320x180:r=25:d=10", "-f", "lavfi", "-i", "sine=d=10", "-c:v", "libx264",
            "-preset", "ultrafast", "-b:v", "1600k", "-minrate", "1600k", "-maxrate", "1600k", "-bufsize", "800k",
            "-x264-params", "nal-hrd=cbr", "-pix_fmt", "yuv420p", "-g", "25", "-c:a", "aac",
            "-movflags", "+faststart", &path("v.mp4"),
        ]);
        ffmpeg(&["-i", &path("v.mp4"), "-c", "copy", "-f", "hls", "-hls_time", "2", "-hls_list_size", "0", &path("v.m3u8")]);
        // like arte: all segments in one file, separate audio
        for (track, name) in [("0:v", "one_v"), ("0:a", "one_a")] {
            ffmpeg(&[
                "-i", &path("v.mp4"), "-map", track, "-c", "copy", "-f", "hls", "-hls_time", "2", "-hls_list_size", "0",
                "-hls_segment_type", "fmp4", "-hls_flags", "single_file", &path(&format!("{name}.m3u8")),
            ]);
        }
        std::fs::write(dir.join("master.m3u8"), MASTER).unwrap();
        dir
    })
}

/// Minimal web server. Special paths: `/lost/…` misses one segment, `/cut/…`
/// ends in the middle, `/flaky/…` fails at the first request, `/moved/…`
/// redirects to `/new/…`.
struct Server {
    port: u16,
    /// (path, user agent)
    requests: Arc<Mutex<Vec<(String, String)>>>,
}

impl Server {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let log = requests.clone();
        tokio::spawn(async move {
            while let Ok((c, _)) = listener.accept().await {
                tokio::spawn(answer(c, log.clone()));
            }
        });
        Self { port, requests }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

async fn answer(mut c: TcpStream, log: Arc<Mutex<Vec<(String, String)>>>) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        match c.read_u8().await {
            Ok(b) => head.push(b),
            Err(_) => return,
        }
    }
    let head = String::from_utf8(head).unwrap();
    let path = head.split(' ').nth(1).unwrap().to_string();
    let headers: HashMap<String, &str> =
        head.lines().skip(1).filter_map(|l| l.split_once(": ")).map(|(k, v)| (k.to_lowercase(), v)).collect();
    let first = {
        let mut log = log.lock().unwrap();
        let first = !log.iter().any(|(p, _)| *p == path);
        log.push((path.clone(), headers.get("user-agent").unwrap_or(&"").to_string()));
        first
    };
    let name = path.rsplit('/').next().unwrap();
    if path.starts_with("/moved/") {
        let head = format!("HTTP/1.1 302 Found\r\nLocation: /new/{name}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let _ = c.write_all(head.as_bytes()).await;
        return;
    }
    let data = match name {
        "geoprotection.m3u8" => Some(b"#EXTM3U".to_vec()),
        "sub.xml" => Some(TTML.as_bytes().to_vec()),
        _ if path.starts_with("/lost/") && name == "v2.ts" => None,
        _ => std::fs::read(media().join(name)).ok(),
    };
    let Some(data) = data.filter(|_| !(path.starts_with("/flaky/") && first)) else {
        // 5xx is worth another attempt, 4xx is not
        let status = if path.starts_with("/flaky/") { "500 Oops" } else { "404 Not Found" };
        let _ = c.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await;
        return;
    };
    let start: usize = headers
        .get("range")
        .and_then(|r| r.strip_prefix("bytes=")?.split('-').next()?.parse().ok())
        .unwrap_or(0)
        .min(data.len());
    let end = if path.starts_with("/cut/") { data.len() / 2 } else { data.len() };
    let head = format!(
        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        data.len() - 1,
        data.len(),
        data.len() - start
    );
    let _ = c.write_all(head.as_bytes()).await;
    let _ = c.write_all(&data[start.min(end)..end]).await;
}

struct Setup {
    server: Server,
    dir: PathBuf,
    dirs: Dirs,
    db: Db,
    cfg: Config,
}

impl Setup {
    async fn new(name: &str) -> Self {
        media();
        let dir = std::env::temp_dir().join(format!("mediathek-dl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dirs = Dirs { config: dir.join("config.toml"), state: dir.join("state") };
        let db = Db::open(&dirs.db()).unwrap();
        Self { server: Server::start().await, dir, dirs, db, cfg: Config::default() }
    }

    fn add(&self, name: &str, hd: &str, normal: &str, sub: &str) -> PathBuf {
        let url = |p: &str| if p.is_empty() { String::new() } else { self.server.url(p) };
        let dest = self.dir.join(format!("out/{name}.mkv"));
        let video = Video {
            id: name.into(),
            title: name.into(),
            duration: 10,
            url_video_hd: url(hd),
            url_video: url(normal),
            url_subtitle: url(sub),
            ..Video::default()
        };
        let d = NewDownload { video, base: self.dir.join("out"), dest: dest.clone(), quality: Quality::Hd };
        assert_eq!(self.db.enqueue(&[d]).unwrap(), 1);
        dest
    }

    fn start(&self) -> (watch::Sender<bool>, tokio::task::JoinHandle<Result<()>>) {
        let (stop, stopped) = watch::channel(false);
        let client = Client::new(&self.cfg.network.agent()).unwrap();
        let lock = lock(&self.dirs).unwrap().expect("lock is free");
        let (db, cfg, dirs) = (self.db.clone(), self.cfg.clone(), self.dirs.clone());
        let task = tokio::spawn(run(lock, db, cfg, dirs, client, Arc::new(|m| eprintln!("{m}")), stopped));
        (stop, task)
    }

    async fn wait(&self, what: &str, done: impl Fn(&[Download]) -> bool) -> Vec<Download> {
        for _ in 0..600 {
            let d = self.db.downloads().unwrap();
            if done(&d) {
                return d;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timeout: {what}: {:#?}", self.db.downloads().unwrap());
    }

    /// Works through the queue and returns the result.
    async fn finish(&self) -> Vec<Download> {
        let (stop, task) = self.start();
        let d = self.wait("queue", |d| d.iter().all(|d| !d.status.is_open())).await;
        stop.send(true).unwrap();
        task.await.unwrap().unwrap();
        d
    }

    fn files(&self) -> Vec<String> {
        let Ok(rd) = std::fs::read_dir(self.dir.join("out")) else { return Vec::new() };
        rd.map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn streams(file: &Path) -> String {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_name:stream_tags=language", "-of", "csv=p=0"])
        .arg(file)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().split_whitespace().collect::<Vec<_>>().join(" ")
}

#[tokio::test(flavor = "multi_thread")]
async fn redirected_playlist() {
    let s = Setup::new("moved").await;
    s.add("moved", "/moved/master.m3u8", "", "");
    let d = s.finish().await;
    assert_eq!((d[0].status, &d[0].message), (Status::Done, &None));
    // relative addresses belong to the new location
    assert!(s.server.requests.lock().unwrap().iter().any(|(p, _)| p == "/new/one_v.m3u8"));
}

#[tokio::test(flavor = "multi_thread")]
async fn mp4_and_hls_with_subtitles() {
    let s = Setup::new("ok").await;
    let mp4 = s.add("mp4", "/v.mp4", "", "/sub.xml");
    let hls = s.add("hls", "/v.m3u8", "", "/broken.xml");
    let d = s.finish().await;
    assert_eq!((d[0].status, &d[0].message), (Status::Done, &None));
    assert_eq!(streams(&mp4), "h264 aac subrip,ger");
    // broken subtitles do not matter
    let log = std::fs::read_to_string(d[1].log.as_ref().unwrap()).unwrap();
    assert_eq!((d[1].status, d[1].message.is_some()), (Status::Done, true), "{:?}\n{log}", d[1].message);
    assert_eq!(streams(&hls), "h264 aac");
    assert!((d[1].progress.total - 10.0).abs() < 0.5 && d[1].progress.bytes > 1_000_000, "{:?}", d[1].progress);
    assert_eq!(s.files().len(), 2);

    // the same user agent everywhere, including playlist and segments
    let requests = s.server.requests.lock().unwrap();
    assert!(requests.iter().any(|(p, _)| p == "/v4.ts"));
    for (path, agent) in requests.iter() {
        assert_eq!(agent, &s.cfg.network.agent(), "{path}");
    }
    // the proxy password does not end up in the log
    let log = std::fs::read_to_string(d[0].log.as_ref().unwrap()).unwrap();
    assert!(log.contains(":***@127.0.0.1"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn single_file_stream_is_loaded_directly() {
    let s = Setup::new("single").await;
    let dest = s.add("arte", "/master.m3u8", "", "/sub.xml");
    let d = s.finish().await;
    assert_eq!((d[0].status, &d[0].message), (Status::Done, &None));
    assert_eq!(streams(&dest), "h264 aac,de subrip,ger");
    // ffmpeg gets the files, not the playlists
    let mut paths: Vec<_> = s.server.requests.lock().unwrap().iter().map(|(p, _)| p.clone()).collect();
    paths.sort();
    paths.dedup();
    assert_eq!(paths, ["/master.m3u8", "/one_a.m3u8", "/one_a.m4s", "/one_v.m3u8", "/one_v.m4s", "/sub.xml"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn incomplete_downloads_fail() {
    let s = Setup::new("bad").await;
    s.add("lost", "/lost/v.m3u8", "", "");
    s.add("cut", "/cut/v.mp4", "", "");
    s.add("missing", "/none.mp4", "", "");
    s.add("geo", "/moved/geoprotection.m3u8", "", "");
    let mut placeholder = s.db.downloads().unwrap()[1].video.clone();
    placeholder.title = "placeholder".into();
    placeholder.url_video_hd = s.server.url("/v.mp4");
    placeholder.duration = 5400;
    let d = NewDownload { video: placeholder, base: "/".into(), dest: s.dir.join("out/p.mkv"), quality: Quality::Hd };
    s.db.enqueue(&[d]).unwrap();
    let d = s.finish().await;
    for (d, reason) in d.iter().zip([tr!("message.lost_segments"), "incomplete: 0:00:05 of 0:00:10".into(), "404".into(), tr!("message.geo_blocked"), "0:00:10 of 1:30:00".into()]) {
        let message = d.message.as_deref().unwrap_or_default();
        assert!(d.status == Status::Failed && message.contains(&reason), "{}: {message}", d.video.title);
    }
    assert_eq!(s.files(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn fallback_and_retry() {
    let s = Setup::new("retry").await;
    s.add("fallback", "/none.mp4", "/v.mp4", "");
    s.add("flaky", "/flaky/v.mp4", "", "");
    let existing = s.add("existing", "/v.mp4", "", "");
    std::fs::create_dir_all(existing.parent().unwrap()).unwrap();
    std::fs::write(&existing, "x").unwrap();
    let d = s.finish().await;
    assert_eq!((d[0].status, d[0].message.is_some()), (Status::Done, true), "{:?}", d[0].message);
    assert_eq!((d[1].status, &d[1].message), (Status::Done, &None));
    assert_eq!(d[2].status, Status::Skipped);
    assert_eq!(std::fs::read(&existing).unwrap(), b"x");
}

#[tokio::test(flavor = "multi_thread")]
async fn limit_applies_to_all_downloads_together() {
    let mut s = Setup::new("limit").await;
    s.cfg.download.parallel = 2;
    // The database wins over the config
    s.cfg.network.limit_mbit = 0.1;
    s.db.set_limit(Some(8.0)).unwrap();
    s.add("a", "/v.mp4", "", "");
    s.add("b", "/v.m3u8", "", "");
    let start = Instant::now();
    let d = s.finish().await;
    let secs = start.elapsed().as_secs_f64();
    assert!(d.iter().all(|d| d.status == Status::Done));
    let bytes: u64 = d.iter().map(|d| d.progress.bytes).sum();
    let mbit = bytes as f64 * 8.0 / 1e6 / secs;
    // start and end of ffmpeg count as well, so it can only be slower
    assert!((5.0..8.3).contains(&mbit), "{mbit} Mbit/s, {bytes} bytes in {secs} s");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_stop_and_resume() {
    let s = Setup::new("stop").await;
    s.db.set_limit(Some(1.0)).unwrap();
    s.add("a", "/v.mp4", "", "");
    s.add("b", "/v.mp4", "", "");
    let (stop, task) = s.start();
    assert!(lock(&s.dirs).unwrap().is_none());

    let d = s.wait("first", |d| d[0].progress.bytes > 0).await;
    s.db.cancel(d[0].id).unwrap();
    let d = s.wait("second", |d| d[1].progress.bytes > 0).await;
    assert_eq!(d[0].status, Status::Skipped);

    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    assert_eq!(s.db.downloads().unwrap()[1].status, Status::Pending);
    assert_eq!(s.files(), Vec::<String>::new());

    // Paused: nothing starts. Then raise the limit during the download.
    s.db.set_paused(true).unwrap();
    let (stop, task) = s.start();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(s.db.downloads().unwrap()[1].status, Status::Pending);
    s.db.set_paused(false).unwrap();
    s.wait("running again", |d| d[1].progress.bytes > 0).await;
    s.db.set_limit(Some(0.0)).unwrap();
    let start = Instant::now();
    s.wait("done", |d| d[1].status == Status::Done).await;
    assert!(start.elapsed() < Duration::from_secs(8), "{:?}", start.elapsed());
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}
