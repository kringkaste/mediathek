//! Local HTTP proxy between ffmpeg and the network.
//!
//! ffmpeg can only throttle relative to the playing time. All its traffic
//! therefore passes through this proxy, which limits the bandwidth of all
//! downloads together and counts the bytes of each one. HTTPS stays encrypted
//! (`CONNECT` tunnel).

use std::collections::HashMap;
use std::io::{Error, ErrorKind, Read, Result};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::Engine;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

use crate::api::Dns;

const CHUNK: usize = 16 * 1024;
const MAX_HEAD: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Token bucket without a burst: every chunk reserves its time slot.
#[derive(Default)]
struct Limiter(Mutex<(f64, Option<Instant>)>);

impl Limiter {
    /// Bytes per second, 0 = unlimited. Applies to running transfers too.
    fn set_rate(&self, rate: f64) {
        let mut s = lock(&self.0);
        if s.0 != rate {
            *s = (rate, None);
        }
    }

    /// Time to wait before `n` bytes may be passed on.
    fn reserve(&self, n: usize, now: Instant) -> Duration {
        let mut s = lock(&self.0);
        let (rate, next) = *s;
        if rate <= 0.0 {
            return Duration::ZERO;
        }
        let end = next.map_or(now, |t| t.max(now)) + Duration::from_secs_f64(n as f64 / rate);
        s.1 = Some(end);
        end - now
    }
}

struct Shared {
    limiter: Limiter,
    /// Bytes per download.
    counters: Mutex<HashMap<i64, Arc<AtomicU64>>>,
    /// Keeps other local users out.
    secret: String,
    dns: Dns,
}

pub struct Proxy {
    port: u16,
    shared: Arc<Shared>,
    task: tokio::task::JoinHandle<()>,
}

impl Proxy {
    pub async fn start(dns: Dns) -> Result<Self> {
        let mut random = [0u8; 16];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
        let secret = random.iter().map(|b| format!("{b:02x}")).collect();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let shared = Arc::new(Shared { limiter: Limiter::default(), counters: Mutex::default(), secret, dns });
        let s = shared.clone();
        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((client, _)) => {
                        let s = s.clone();
                        tokio::spawn(async move {
                            let _ = serve(client, &s).await;
                        });
                    }
                    // e.g. too many open files
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        });
        Ok(Self { port, shared, task })
    }

    /// Limit in Mbit/s, 0 = unlimited.
    pub fn set_limit(&self, mbit: f64) {
        self.shared.limiter.set_rate(mbit * 1_000_000.0 / 8.0);
    }

    /// Registers a download. Returns the proxy URL for ffmpeg and the byte counter.
    pub fn register(&self, id: i64) -> (String, Arc<AtomicU64>) {
        let counter = Arc::new(AtomicU64::new(0));
        lock(&self.shared.counters).insert(id, counter.clone());
        (format!("http://{id}:{}@127.0.0.1:{}", self.shared.secret, self.port), counter)
    }

    pub fn unregister(&self, id: i64) {
        lock(&self.shared.counters).remove(&id);
    }

    /// Hides the password in log files.
    pub fn redact(&self, s: &str) -> String {
        s.replace(&self.shared.secret, "***")
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Request {
    method: String,
    host: String,
    port: u16,
    /// Request for the server (plain HTTP only).
    forward: Vec<u8>,
    auth: Option<String>,
}

fn parse(head: &str) -> Option<Request> {
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target) = (first.next()?.to_string(), first.next()?);
    let (authority, path, default_port) = if method == "CONNECT" {
        (target, "", 443)
    } else {
        let rest = target.strip_prefix("http://")?;
        let at = rest.find('/').unwrap_or(rest.len());
        (&rest[..at], &rest[at..], 80)
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !p.contains(']') => (h, p.parse().ok()?),
        _ => (authority, default_port),
    };
    let mut auth = None;
    // One request per connection keeps the forwarding simple
    let mut forward = format!("{method} {} HTTP/1.1\r\nConnection: close\r\n", if path.is_empty() { "/" } else { path });
    for line in lines.filter(|l| !l.is_empty()) {
        let (name, value) = line.split_once(':')?;
        match name.to_ascii_lowercase().as_str() {
            "proxy-authorization" => auth = value.trim().strip_prefix("Basic ").map(String::from),
            "connection" | "proxy-connection" => {}
            _ => forward.push_str(&format!("{line}\r\n")),
        }
    }
    forward.push_str("\r\n");
    Some(Request { method, host: host.into(), port, forward: forward.into_bytes(), auth })
}

fn counter(s: &Shared, auth: Option<&str>) -> Option<Arc<AtomicU64>> {
    let plain = base64::engine::general_purpose::STANDARD.decode(auth?).ok()?;
    let plain = String::from_utf8(plain).ok()?;
    let (id, secret) = plain.split_once(':')?;
    (secret == s.secret).then(|| lock(&s.counters).get(&id.parse().ok()?).cloned())?
}

async fn serve(mut client: TcpStream, s: &Shared) -> Result<()> {
    let mut buf = Vec::new();
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > MAX_HEAD || client.read_buf(&mut buf).await? == 0 {
            return Err(ErrorKind::InvalidData.into());
        }
    };
    let Some(req) = std::str::from_utf8(&buf[..end]).ok().and_then(parse) else {
        return reply(client, "400 Bad Request").await;
    };
    let Some(counter) = counter(s, req.auth.as_deref()) else {
        return reply(client, "407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"mediathek\"").await;
    };
    let mut server = match connect(s, &req.host, req.port).await {
        Ok(c) => c,
        Err(_) => return reply(client, "502 Bad Gateway").await,
    };
    if req.method == "CONNECT" {
        client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
    } else {
        server.write_all(&req.forward).await?;
    }
    server.write_all(&buf[end..]).await?;

    let (mut cr, mut cw) = client.split();
    let (mut sr, mut sw) = server.split();
    // Either side closing ends the connection
    tokio::select! {
        r = tokio::io::copy(&mut cr, &mut sw) => {
            r?;
        }
        r = copy_limited(&mut sr, &mut cw, s, &counter) => r?,
    }
    Ok(())
}

async fn reply(mut client: TcpStream, status: &str) -> Result<()> {
    client.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await?;
    client.shutdown().await
}

async fn connect(s: &Shared, host: &str, port: u16) -> Result<TcpStream> {
    let ips = s.dns.lookup(host).await.map_err(Error::other)?;
    let mut last = Error::from(ErrorKind::NotFound);
    for ip in ips {
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((ip, port))).await {
            Ok(Ok(c)) => return Ok(c),
            Ok(Err(e)) => last = e,
            Err(_) => last = ErrorKind::TimedOut.into(),
        }
    }
    Err(last)
}

async fn copy_limited(
    from: &mut (impl AsyncRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
    s: &Shared,
    counter: &AtomicU64,
) -> Result<()> {
    let mut buf = vec![0; CHUNK];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            return to.shutdown().await;
        }
        let wait = s.limiter.reserve(n, Instant::now());
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
        to.write_all(&buf[..n]).await?;
        counter.fetch_add(n as u64, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_shares_the_rate() {
        let l = Limiter::default();
        let now = Instant::now();
        assert_eq!(l.reserve(1000, now), Duration::ZERO);
        l.set_rate(1000.0);
        assert_eq!(l.reserve(500, now), Duration::from_millis(500));
        assert_eq!(l.reserve(500, now), Duration::from_millis(1000));
        // unused time does not add up
        assert_eq!(l.reserve(500, now + Duration::from_secs(60)), Duration::from_millis(500));
        l.set_rate(0.0);
        assert_eq!(l.reserve(500, now), Duration::ZERO);
    }

    #[test]
    fn parses_requests() {
        let r = parse("CONNECT a.de:443 HTTP/1.1\r\nHost: x\r\nProxy-Authorization: Basic abc\r\n\r\n").unwrap();
        assert_eq!((r.host.as_str(), r.port, r.auth.as_deref()), ("a.de", 443, Some("abc")));
        let r = parse("GET http://a.de/x?y=1 HTTP/1.1\r\nUser-Agent: m\r\nConnection: keep-alive\r\nProxy-Authorization: Basic abc\r\n\r\n").unwrap();
        assert_eq!((r.host.as_str(), r.port), ("a.de", 80));
        assert_eq!(String::from_utf8(r.forward).unwrap(), "GET /x?y=1 HTTP/1.1\r\nConnection: close\r\nUser-Agent: m\r\n\r\n");
        assert!(parse("GET /local HTTP/1.1\r\n\r\n").is_none());
    }
}
