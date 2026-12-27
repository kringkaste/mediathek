//! Client for the MediathekViewWeb search API and the search syntax.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use hickory_resolver::TokioResolver;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;

use crate::episode;

const API_URL: &str = "https://mediathekviewweb.de/api/query";
/// The API never returns more results per request.
pub const MAX_PAGE: usize = 1000;
/// Subtitles and playlists are well below 1 MB.
const MAX_FILE: u64 = 20_000_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    #[default]
    Hd,
    Normal,
    Low,
}

impl Quality {
    pub fn next(self) -> Self {
        match self {
            Quality::Hd => Quality::Normal,
            Quality::Normal => Quality::Low,
            Quality::Low => Quality::Hd,
        }
    }

    pub fn label(self) -> String {
        match self {
            Quality::Hd => "HD".into(),
            Quality::Normal => tr!("quality.normal"),
            Quality::Low => tr!("quality.low"),
        }
    }

    /// Maximum picture height for streams with several variants.
    pub fn max_height(self) -> u32 {
        match self {
            Quality::Hd => u32::MAX,
            Quality::Normal => 720,
            Quality::Low => 480,
        }
    }
}

/// Numbers are sometimes missing, null or strings.
fn lenient<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Number(n) => n.as_u64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).max(0.0) as u64),
        serde_json::Value::String(s) => s.trim().parse().unwrap_or(0),
        _ => 0,
    })
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Video {
    pub id: String,
    pub channel: String,
    pub topic: String,
    pub title: String,
    pub description: String,
    /// Broadcast time as a Unix timestamp.
    #[serde(deserialize_with = "lenient")]
    pub timestamp: u64,
    /// Seconds, 0 = unknown.
    #[serde(deserialize_with = "lenient")]
    pub duration: u64,
    /// Bytes of the normal quality, 0 = unknown.
    #[serde(deserialize_with = "lenient")]
    pub size: u64,
    pub url_website: String,
    pub url_subtitle: String,
    pub url_video: String,
    pub url_video_low: String,
    pub url_video_hd: String,
}

impl Video {
    pub fn date(&self) -> chrono::DateTime<chrono::Local> {
        chrono::DateTime::from_timestamp(self.timestamp as i64, 0).unwrap_or_default().into()
    }

    /// Video URLs, the wanted quality first, then the fallbacks.
    pub fn urls(&self, quality: Quality) -> Vec<&str> {
        let (hd, normal, low) = (&self.url_video_hd, &self.url_video, &self.url_video_low);
        let order = match quality {
            Quality::Hd => [hd, normal, low],
            Quality::Normal => [normal, low, hd],
            Quality::Low => [low, normal, hd],
        };
        let mut urls: Vec<&str> = Vec::new();
        for u in order {
            if is_http(u) && !urls.contains(&u.as_str()) {
                urls.push(u);
            }
        }
        urls
    }
}

/// The URLs come from a third party, so only web addresses are accepted.
pub fn is_http(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

/// Search terms, same syntax as on mediathekviewweb.de plus `-word`:
/// `!channel #topic +title *description >minutes <minutes -exclude`, everything
/// else matches topic or title. Phrases go in quotes: `#"Der Alte"`. Exclusions
/// take a prefix as well: `-!channel -#topic -+title`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Query {
    channels: Vec<String>,
    topics: Vec<String>,
    titles: Vec<String>,
    descriptions: Vec<String>,
    text: String,
    min_minutes: Option<u64>,
    max_minutes: Option<u64>,
    exclude: Vec<Exclude>,
}

/// Terms in lower case.
#[derive(Debug, Clone, PartialEq)]
enum Exclude {
    Channel(String),
    Topic(String),
    Title(String),
    /// Topic or title
    Text(String),
}

impl Exclude {
    fn parse(s: &str) -> Option<Self> {
        let (kind, term): (fn(String) -> Self, _) = match s.chars().next()? {
            '!' => (Self::Channel, &s[1..]),
            '#' => (Self::Topic, &s[1..]),
            '+' => (Self::Title, &s[1..]),
            _ => (Self::Text, s),
        };
        let term = term.trim().to_lowercase();
        (!term.is_empty()).then(|| kind(term))
    }

    fn matches(&self, v: &Video) -> bool {
        let contains = |text: &str, term: &str| text.to_lowercase().contains(term);
        match self {
            Self::Channel(c) => is_channel(&v.channel, c),
            Self::Topic(t) => contains(&v.topic, t),
            Self::Title(t) => contains(&v.title, t),
            Self::Text(t) => contains(&v.topic, t) || contains(&v.title, t),
        }
    }
}

/// `arte` also stands for ARTE.DE, ARTE.FR …, but `zdf` not for ZDFinfo.
fn is_channel(channel: &str, wanted: &str) -> bool {
    let channel = channel.to_lowercase();
    channel.strip_prefix(wanted).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

impl Query {
    pub fn parse(s: &str) -> Result<Self, String> {
        let q = Self::parse_terms(s)?;
        // Without any of these, the API answers with everything it has
        let duration = q.min_minutes.is_some_and(|m| m > 0) || q.max_minutes.is_some();
        if q.channels.is_empty() && !q.has_text() && !duration {
            return Err(tr!("query.empty"));
        }
        Ok(q)
    }

    /// Default filter from the config: exclusions, duration and channels.
    pub fn parse_filter(s: &str) -> Result<Self, String> {
        let q = Self::parse_terms(s)?;
        if q.has_text() { Err(tr!("query.bad_filter")) } else { Ok(q) }
    }

    fn has_text(&self) -> bool {
        !self.text.is_empty() || [&self.topics, &self.titles, &self.descriptions].iter().any(|v| !v.is_empty())
    }

    /// Adds the default filter. What this query asks for explicitly wins.
    pub fn with_filter(mut self, filter: &Query) -> Self {
        let wanted: Vec<String> = [&self.topics, &self.titles, &self.descriptions]
            .into_iter()
            .flatten()
            .chain([&self.text])
            .map(|t| t.to_lowercase())
            .collect();
        let overruled = |x: &Exclude| match x {
            Exclude::Channel(c) => self.channels.iter().any(|w| is_channel(w, c)),
            Exclude::Topic(t) | Exclude::Title(t) | Exclude::Text(t) => wanted.iter().any(|w| w.contains(t)),
        };
        let exclude: Vec<_> = filter.exclude.iter().filter(|x| !overruled(x)).cloned().collect();
        self.exclude.extend(exclude);
        if self.channels.is_empty() {
            self.channels = filter.channels.clone();
        }
        if self.min_minutes.is_none() && self.max_minutes.is_none() {
            (self.min_minutes, self.max_minutes) = (filter.min_minutes, filter.max_minutes);
        }
        self
    }

    fn parse_terms(s: &str) -> Result<Self, String> {
        let mut q = Self::default();
        for word in split_words(s) {
            let mut chars = word.chars();
            let prefix = chars.next().unwrap_or(' ');
            let rest = chars.as_str().replace(',', " ").trim().to_string();
            let minutes = || rest.parse::<u64>().map_err(|_| tr!("query.bad_minutes", word = word));
            match prefix {
                '!' | '#' | '+' | '*' | '-' if rest.is_empty() => continue,
                '!' => q.channels.push(rest),
                '#' => q.topics.push(rest),
                '+' => q.titles.push(rest),
                '*' => q.descriptions.push(rest),
                '-' => q.exclude.extend(Exclude::parse(&rest)),
                '>' => q.min_minutes = Some(minutes()?),
                '<' => q.max_minutes = Some(minutes()?),
                _ => {
                    if !q.text.is_empty() {
                        q.text.push(' ');
                    }
                    q.text.push_str(&word);
                }
            }
        }
        Ok(q)
    }

    fn body(&self, offset: usize, size: usize) -> serde_json::Value {
        let mut queries = Vec::new();
        for (field, values) in [
            ("channel", &self.channels),
            ("topic", &self.topics),
            ("title", &self.titles),
            ("description", &self.descriptions),
        ] {
            queries.extend(values.iter().map(|v| json!({"fields": [field], "query": v})));
        }
        if !self.text.is_empty() {
            queries.push(json!({"fields": ["topic", "title"], "query": self.text}));
        }
        let mut body = json!({
            "queries": queries,
            "sortBy": "timestamp",
            "sortOrder": "desc",
            "future": false,
            "offset": offset,
            "size": size,
        });
        if let Some(m) = self.min_minutes {
            body["duration_min"] = json!(m * 60);
        }
        if let Some(m) = self.max_minutes {
            body["duration_max"] = json!(m * 60);
        }
        body
    }

    /// Filters the API does not know.
    pub fn accepts(&self, v: &Video, variants: bool) -> bool {
        (variants || !episode::is_variant(&v.title)) && !self.exclude.iter().any(|x| x.matches(v))
    }
}

/// Splits at spaces outside of quotes and removes the quotes.
fn split_words(s: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut quoted = false;
    for c in s.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => words.push(String::new()),
            c => words.last_mut().expect("not empty").push(c),
        }
    }
    words.retain(|w| !w.is_empty());
    words
}

/// One page of results.
#[derive(Debug, Clone, Default)]
pub struct Page {
    pub videos: Vec<Video>,
    /// Hits on the server, before local filters.
    pub total: usize,
    /// Results fetched from the server, before local filters.
    pub fetched: usize,
}

fn parse_response(text: &str) -> Result<(Vec<Video>, usize)> {
    #[derive(Deserialize)]
    struct Response {
        result: Option<ResultPart>,
        err: Option<serde_json::Value>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ResultPart {
        results: Vec<Video>,
        query_info: Info,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Info {
        total_results: usize,
    }
    let r: Response = serde_json::from_str(text).with_context(|| tr!("api.bad_response"))?;
    match (r.result, r.err) {
        (Some(p), None) => Ok((p.results, p.query_info.total_results)),
        (_, err) => bail!("{}", tr!("api.error", error = err.unwrap_or_default())),
    }
}

/// DNS without glibc: a static binary cannot load the NSS modules.
/// None without a usable /etc/resolv.conf, then only IP addresses work.
#[derive(Clone)]
pub struct Dns(Option<Arc<TokioResolver>>);

impl Dns {
    pub fn new() -> Self {
        Self(TokioResolver::builder_tokio().and_then(|b| b.build()).ok().map(Arc::new))
    }

    pub async fn lookup(&self, host: &str) -> Result<Vec<std::net::IpAddr>> {
        if let Ok(ip) = host.trim_matches(['[', ']']).parse() {
            return Ok(vec![ip]);
        }
        let resolver = self.0.as_ref().with_context(|| tr!("api.dns"))?;
        Ok(resolver.lookup_ip(host).await?.iter().collect())
    }
}

impl reqwest::dns::Resolve for Dns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let dns = self.clone();
        Box::pin(async move {
            let ips = dns.lookup(name.as_str()).await?;
            let addrs: reqwest::dns::Addrs = Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            Ok(addrs)
        })
    }
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    url: String,
    pub dns: Dns,
}

impl Client {
    pub fn new(user_agent: &str) -> Result<Self> {
        // Bundled CA certificates, so the static binary runs everywhere
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        // Deprecated in favor of aws-lc, which is hard to link statically
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let dns = Dns::new();
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .dns_resolver(Arc::new(dns.clone()))
            .user_agent(user_agent)
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            .build()?;
        // The override is for tests
        let url = std::env::var("MEDIATHEK_API_URL").unwrap_or_else(|_| API_URL.into());
        Ok(Self { http, url, dns })
    }

    pub async fn search(&self, query: &Query, variants: bool, offset: usize, size: usize) -> Result<Page> {
        let body = query.body(offset, size.min(MAX_PAGE)).to_string();
        let r = self.http.post(&self.url).header("Content-Type", "text/plain").body(body).send().await?;
        let text = r.error_for_status()?.text().await?;
        let (mut videos, total) = parse_response(&text)?;
        let fetched = videos.len();
        videos.retain(|v| query.accepts(v, variants));
        Ok(Page { videos, total, fetched })
    }

    /// Small files: subtitles and playlists. Also returns the address after redirects.
    pub async fn fetch(&self, url: &str) -> Result<(reqwest::Url, Vec<u8>)> {
        if !is_http(url) {
            bail!("{}", tr!("api.bad_url"));
        }
        let mut r = self.http.get(url).send().await?.error_for_status()?;
        let mut data = Vec::new();
        while let Some(chunk) = r.chunk().await? {
            data.extend_from_slice(&chunk);
            if data.len() as u64 > MAX_FILE {
                bail!("{}", tr!("api.too_large"));
            }
        }
        Ok((r.url().clone(), data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_syntax() {
        let q = Query::parse(r##"!ARD #"Der Alte" +Mord,Nacht *Wien >60 <120 -Trailer krimi neu"##).unwrap();
        let b = q.body(0, 50);
        assert_eq!(
            b["queries"],
            json!([
                {"fields": ["channel"], "query": "ARD"},
                {"fields": ["topic"], "query": "Der Alte"},
                {"fields": ["title"], "query": "Mord Nacht"},
                {"fields": ["description"], "query": "Wien"},
                {"fields": ["topic", "title"], "query": "krimi neu"},
            ])
        );
        assert_eq!((&b["duration_min"], &b["duration_max"]), (&json!(3600), &json!(7200)));
        assert!(!q.accepts(&Video { title: "TRAILER: x".into(), ..Video::default() }, true));
    }

    fn video(channel: &str, topic: &str, title: &str) -> Video {
        Video { channel: channel.into(), topic: topic.into(), title: title.into(), ..Video::default() }
    }

    #[test]
    fn exclusions_by_field() {
        let q = Query::parse(r##"krimi -!arte -!ZDF -#"Der Alte" -+Teaser -Wetter -! -#"##).unwrap();
        let ok = |c, t, n| q.accepts(&video(c, t, n), false);
        assert!(!ok("ARTE.DE", "x", "x") && !ok("ZDF", "x", "x") && ok("ZDFinfo", "x", "x"));
        assert!(!ok("ARD", "Der Alte", "x") && ok("ARD", "x", "Der Alte"));
        assert!(!ok("ARD", "x", "Teaser") && ok("ARD", "Teaser", "x"));
        assert!(!ok("ARD", "Wetter", "x") && !ok("ARD", "x", "Das Wetter"));
    }

    #[test]
    fn default_filter() {
        let filter = Query::parse_filter("-!ORF -!ARTE.FR -Wetter >5").unwrap();
        let query = |s: &str| Query::parse(s).unwrap().with_filter(&filter);
        let q = query("tatort");
        assert!(!q.accepts(&video("ORF", "Tatort", "x"), false) && q.accepts(&video("ARD", "Tatort", "x"), false));
        assert_eq!(q.body(0, 1)["duration_min"], 300);
        // explicit terms win, the rest still applies
        let q = query("!orf #Tatort <3");
        assert!(q.accepts(&video("ORF", "Tatort", "x"), false) && !q.accepts(&video("ORF", "Wetter", "x"), false));
        assert_eq!((&q.body(0, 1)["duration_min"], &q.body(0, 1)["duration_max"]), (&json!(null), &json!(180)));
        // a broader term keeps the exclusion
        assert!(!query("!ARTE x").accepts(&video("ARTE.FR", "x", "x"), false));
        assert!(query("!ARTE.FR x").accepts(&video("ARTE.FR", "x", "x"), false));
        assert!(query("#Wetter").accepts(&video("ARD", "Wetter", "x"), false));

        let only = Query::parse_filter("!ARD").unwrap();
        let channels = |s: &str| Query::parse(s).unwrap().with_filter(&only).channels;
        assert_eq!((channels("x"), channels("x !ZDF")), (vec!["ARD".to_string()], vec!["ZDF".to_string()]));
        assert!(Query::parse_filter("").is_ok() && Query::parse_filter("Tatort").is_err());
        // the filter alone is no search
        assert!(Query::parse("-!ORF").is_err());
    }

    #[test]
    fn rejects_empty_queries() {
        for s in ["", "  ", "#", ">0", "-foo", "\"\""] {
            assert!(Query::parse(s).is_err(), "{s}");
        }
        assert!(Query::parse("x >abc").is_err());
    }

    #[test]
    fn duration_is_enough() {
        let q = Query::parse(">80 -sport").unwrap();
        assert_eq!((&q.body(0, 1)["queries"], &q.body(0, 1)["duration_min"]), (&json!([]), &json!(4800)));
        assert!(!q.accepts(&video("ARD", "Sportschau", "x"), false) && q.accepts(&video("ARD", "Film", "x"), false));
        assert!(Query::parse("<10").is_ok());
    }

    #[test]
    fn variants_are_filtered() {
        let q = Query::parse("tatort").unwrap();
        let v = Video { title: "Baum fällt (Audiodeskription)".into(), ..Video::default() };
        assert!(!q.accepts(&v, false));
        assert!(q.accepts(&v, true));
    }

    #[test]
    fn response_with_odd_numbers() {
        let s = r#"{"result":{"results":[{"id":"a","title":"T","size":null,"duration":"","timestamp":"17"}],
            "queryInfo":{"totalResults":3}},"err":null}"#;
        let (v, total) = parse_response(s).unwrap();
        assert_eq!((v[0].size, v[0].duration, v[0].timestamp, total), (0, 0, 17, 3));
        assert!(parse_response(r#"{"result":null,"err":["bad"]}"#).unwrap_err().to_string().contains("bad"));
    }

    #[test]
    fn quality_fallback() {
        let v = Video {
            url_video: "https://a/n.mp4".into(),
            url_video_low: "https://a/n.mp4".into(),
            url_video_hd: "file:///etc/passwd".into(),
            ..Video::default()
        };
        assert_eq!(v.urls(Quality::Hd), ["https://a/n.mp4"]);
    }
}
