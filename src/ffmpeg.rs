//! ffmpeg/ffprobe: command lines and parsing of their output.

use std::path::Path;
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use tokio::process::Command;

use crate::hls::Source;

/// The URLs come from a third party: no local files or other protocols.
const PROTOCOLS: &str = "http,https,tcp,tls,crypto,httpproxy";

/// Longest pause in seconds before ffmpeg gives up reconnecting.
const RECONNECT_MAX: &str = if cfg!(test) { "1" } else { "20" };

#[derive(Clone)]
pub struct Net {
    pub proxy: String,
    pub user_agent: String,
}

pub struct SubtitleInput<'a> {
    pub path: &'a Path,
    /// Three-letter code
    pub lang: &'a str,
}

pub struct Job<'a> {
    pub source: &'a Source,
    pub net: &'a Net,
    pub subtitle: Option<SubtitleInput<'a>>,
    pub title: &'a str,
    pub website: &'a str,
    pub out: &'a Path,
}

pub fn args(j: &Job) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-nostats", "-progress", "pipe:1"].map(String::from).into();
    let mut add = |s: &[&str]| a.extend(s.iter().map(|s| s.to_string()));
    let audio = &j.source.audio;
    for url in std::iter::once(&j.source.url).chain(audio.iter().map(|a| &a.url)) {
        add(&["-protocol_whitelist", PROTOCOLS, "-http_proxy", &j.net.proxy, "-user_agent", &j.net.user_agent]);
        add(&["-rw_timeout", "60000000", "-reconnect", "1", "-reconnect_streamed", "1"]);
        add(&["-reconnect_on_network_error", "1", "-reconnect_delay_max", RECONNECT_MAX, "-i", url]);
    }
    if let Some(s) = &j.subtitle {
        add(&["-i", &format!("file:{}", s.path.display())]);
    }
    add(&["-map", "0:v:0?"]);
    if audio.is_empty() {
        add(&["-map", "0:a?"]);
    }
    for (i, track) in audio.iter().enumerate() {
        add(&["-map", &format!("{}:a:0", i + 1)]);
        if let Some(l) = &track.lang {
            add(&[&format!("-metadata:s:a:{i}"), &format!("language={l}")]);
        }
    }
    if let Some(s) = &j.subtitle {
        add(&["-map", &format!("{}:s:0", audio.len() + 1), "-c:s", "srt"]);
        add(&["-metadata:s:s:0", &format!("language={}", s.lang), "-disposition:s:0", "0"]);
    }
    add(&["-c:v", "copy", "-c:a", "copy"]);
    add(&["-metadata", &format!("title={}", j.title), "-metadata", &format!("comment={}", j.website)]);
    add(&["-f", "matroska", "-y", &format!("file:{}", j.out.display())]);
    a
}

/// Representation for logs, with simple shell quoting.
pub fn shell_line(program: &str, args: &[String]) -> String {
    let q = |s: &str| {
        if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=,+".contains(c)) {
            s.to_string()
        } else {
            format!("'{}'", s.replace('\'', r"'\''"))
        }
    };
    std::iter::once(program).chain(args.iter().map(String::as_str)).map(q).collect::<Vec<_>>().join(" ")
}

/// Reads `-progress` output. Returns the finished playing time after every block.
#[derive(Default)]
pub struct ProgressParser {
    time: f64,
    frame: f64,
}

impl ProgressParser {
    /// With sparse subtitles out_time lags behind, then the frame count helps.
    pub fn feed(&mut self, line: &str, fps: f64) -> Option<f64> {
        let (k, v) = line.trim().split_once('=')?;
        match k {
            "out_time_us" => self.time = v.trim().parse::<f64>().map_or(self.time, |us| us.max(0.0) / 1e6),
            "frame" => self.frame = v.trim().parse().unwrap_or(self.frame),
            "progress" => return Some(if fps > 0.0 { self.time.max(self.frame / fps) } else { self.time }),
            _ => {}
        }
        None
    }
}

/// What the log says about the input and about problems.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct LogInfo {
    /// Playing time of the video input in seconds, 0 = unknown.
    pub duration: f64,
    pub fps: f64,
    /// ffmpeg skips broken HLS segments and still reports success.
    pub lost_segments: bool,
    /// HTTP 4xx: another attempt with the same URL is pointless.
    pub http_error: bool,
    pub disk_full: bool,
}

impl LogInfo {
    pub fn feed(&mut self, line: &str) {
        let l = line.trim();
        if self.duration == 0.0
            && let Some(d) = l.strip_prefix("Duration: ").and_then(|r| parse_clock(r.split(',').next()?))
        {
            self.duration = d;
        }
        if self.fps == 0.0
            && l.starts_with("Stream #0:")
            && let Some((head, _)) = l.split_once(" fps")
        {
            self.fps = head.rsplit(' ').next().and_then(|n| n.parse().ok()).unwrap_or(0.0);
        }
        self.lost_segments |= l.contains("failed too many times, skipping");
        self.http_error |= l.contains("Server returned 4") || l.contains("HTTP error 4");
        self.disk_full |= l.contains("No space left on device");
    }
}

/// `HH:MM:SS.fff` in seconds.
fn parse_clock(s: &str) -> Option<f64> {
    let mut p = s.trim().split(':').map(|n| n.parse::<f64>().ok());
    let (h, m, s) = (p.next()??, p.next()??, p.next()??);
    Some(h * 3600.0 + m * 60.0 + s)
}

#[derive(Deserialize, Default)]
struct Probe {
    #[serde(default)]
    streams: Vec<Stream>,
    #[serde(default)]
    format: Format,
}

#[derive(Deserialize)]
struct Stream {
    codec_type: Option<String>,
    #[serde(default)]
    tags: std::collections::HashMap<String, String>,
}

#[derive(Deserialize, Default)]
struct Format {
    duration: Option<String>,
}

async fn probe(ffprobe: &str, file: &Path) -> Result<Probe> {
    let out = Command::new(ffprobe)
        .args(["-v", "error", "-of", "json", "-show_format", "-show_streams", "-i"])
        .arg(format!("file:{}", file.display()))
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| tr!("common.cannot_start", cmd = ffprobe))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("ffprobe: {}", err.lines().last().unwrap_or_default());
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

/// Playing time of the video track (audio if there is none) in a finished file.
pub async fn track_duration(ffprobe: &str, file: &Path) -> Result<f64> {
    let p = probe(ffprobe, file).await?;
    let of = |kind: &str| {
        let s = p.streams.iter().find(|s| s.codec_type.as_deref() == Some(kind))?;
        s.tags.get("DURATION").and_then(|d| parse_clock(d))
    };
    let whole = || p.format.duration.as_ref().and_then(|d| d.parse().ok());
    of("video").or_else(|| of("audio")).or_else(whole).with_context(|| tr!("message.no_tracks"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hls::Audio;

    #[test]
    fn progress() {
        let mut p = ProgressParser::default();
        let mut feed = |s: &str, fps| s.lines().filter_map(|l| p.feed(l, fps)).last();
        assert_eq!(feed("frame=100\nout_time_us=4000000\nprogress=continue", 25.0), Some(4.0));
        assert_eq!(feed("frame=500\nout_time_us=N/A\nprogress=end", 25.0), Some(20.0));
    }

    #[test]
    fn log_lines() {
        let mut i = LogInfo::default();
        for l in [
            "  Duration: 01:28:21.04, start: 0.000000, bitrate: 5130 kb/s",
            "  Stream #0:0[0x1](und): Video: h264 (High), yuv420p(tv), 1920x1080, 4999 kb/s, 50 fps, 50 tbr, 90k tbn",
            "  Duration: 00:10:00.00, start: 0.000000",
            "[in#0/hls @ 0x5] Segment 525 of playlist 0 failed too many times, skipping",
        ] {
            i.feed(l);
        }
        assert_eq!(i, LogInfo { duration: 5301.04, fps: 50.0, lost_segments: true, ..LogInfo::default() });
        i.feed("[https @ 0x] HTTP error 404 Not Found");
        assert!(i.http_error);
    }

    #[test]
    fn command_line() {
        let net = Net { proxy: "http://p".into(), user_agent: "mediathek/1".into() };
        let track = |url: &str| Audio { url: url.into(), lang: Some("de".into()) };
        let mut source = Source { url: "https://a/v.mp4".into(), audio: vec![track("https://a/a.mp4")], duration: 0.0 };
        let line = |source: &Source| {
            shell_line("ffmpeg", &args(&Job {
                source,
                net: &net,
                subtitle: Some(SubtitleInput { path: Path::new("/tmp/s.srt"), lang: "ger" }),
                title: "It's",
                website: "",
                out: Path::new("/out/a.mkv.part"),
            }))
        };
        let l = line(&source);
        assert_eq!(l.matches("-user_agent mediathek/1").count(), 2);
        assert!(l.contains("-map '0:v:0?' -map 1:a:0 -metadata:s:a:0 language=de -map 2:s:0"), "{l}");
        assert!(l.contains(r"'title=It'\''s'"));
        assert!(l.ends_with("-f matroska -y file:/out/a.mkv.part"));
        source.audio.clear();
        assert!(line(&source).contains("-map '0:v:0?' -map '0:a?' -map 1:s:0"));
    }
}
