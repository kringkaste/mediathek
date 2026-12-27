//! Converts broadcaster subtitles (TTML/EBU-TT) to SRT, which ffmpeg can read.

use anyhow::{Context, Result, bail};
use roxmltree::{Document, Node, ParsingOptions};

#[derive(Debug, PartialEq)]
pub struct Subtitle {
    /// `srt` or `vtt`
    pub ext: &'static str,
    pub text: String,
    /// Two-letter language code from the document.
    pub lang: Option<String>,
}

pub fn convert(data: &[u8]) -> Result<Subtitle> {
    let text = String::from_utf8_lossy(data);
    let text = text.trim_start_matches('\u{feff}').trim_start();
    if text.starts_with("WEBVTT") {
        return Ok(Subtitle { ext: "vtt", text: text.into(), lang: None });
    }
    ttml(text)
}

struct Cue {
    begin: f64,
    end: f64,
    text: String,
}

fn ttml(text: &str) -> Result<Subtitle> {
    let doc = Document::parse_with_options(text, ParsingOptions { allow_dtd: false, ..Default::default() })
        .with_context(|| tr!("subtitle.invalid"))?;
    let root = doc.root_element();
    let attr = |node: Node, name: &str| node.attributes().find(|a| a.name() == name).map(|a| a.value().to_string());
    let rate = |name: &str, default: f64| {
        attr(root, name).and_then(|v| v.parse().ok()).filter(|v: &f64| *v > 0.0).unwrap_or(default)
    };
    let (fps, ticks) = (rate("frameRate", 25.0), rate("tickRate", 1.0));
    let time = |node: Node, name: &str| attr(node, name).and_then(|v| parse_time(&v, fps, ticks));

    let mut cues = Vec::new();
    for p in doc.descendants().filter(|n| n.tag_name().name() == "p") {
        let Some(begin) = time(p, "begin") else { continue };
        let Some(end) = time(p, "end").or_else(|| time(p, "dur").map(|d| begin + d)) else { continue };
        let mut raw = String::new();
        collect(p, &mut raw);
        let text = tidy(&raw);
        // Placeholders at the start and between dialogues
        if end > begin && !["", ".", "*"].contains(&text.as_str()) {
            cues.push(Cue { begin, end, text });
        }
    }
    if cues.is_empty() {
        bail!("{}", tr!("subtitle.empty"));
    }
    // ARD counts from 10:00:00 like a broadcast tape
    let first = cues.iter().map(|c| c.begin).fold(f64::INFINITY, f64::min);
    let offset = if first >= 36_000.0 { 36_000.0 } else { 0.0 };
    cues.sort_by(|a, b| a.begin.total_cmp(&b.begin));

    let mut out = String::new();
    for (i, c) in cues.iter().enumerate() {
        out.push_str(&format!("{}\n{} --> {}\n{}\n\n", i + 1, stamp(c.begin - offset), stamp(c.end - offset), c.text));
    }
    let lang = attr(root, "lang").map(|l| l.chars().take_while(|c| c.is_alphabetic()).collect::<String>().to_lowercase());
    Ok(Subtitle { ext: "srt", text: out, lang: lang.filter(|l| !l.is_empty()) })
}

/// Text with a marker (\u{1}) for every line break.
fn collect(node: Node, out: &mut String) {
    for c in node.children() {
        if c.is_text() {
            out.push_str(c.text().unwrap_or_default());
        } else if c.tag_name().name() == "br" {
            out.push('\u{1}');
        } else if c.is_element() && c.tag_name().name() != "metadata" {
            collect(c, out);
        }
    }
}

fn tidy(raw: &str) -> String {
    // ORF escapes the line breaks
    let raw = raw.replace("<br/>", "\u{1}").replace("<br />", "\u{1}").replace("<br>", "\u{1}");
    raw.split('\u{1}')
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// `HH:MM:SS.mmm`, `HH:MM:SS:FF` or an offset like `0.30s`.
fn parse_time(s: &str, fps: f64, ticks: f64) -> Option<f64> {
    let s = s.trim();
    let parts: Vec<&str> = s.split(':').collect();
    let secs = if parts.len() >= 3 {
        let n = |i: usize| parts[i].parse::<f64>().ok();
        let frames = if parts.len() > 3 { n(3)? / fps } else { 0.0 };
        n(0)? * 3600.0 + n(1)? * 60.0 + n(2)? + frames
    } else {
        let unit = s.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
        let value: f64 = s[..s.len() - unit.len()].parse().ok()?;
        value
            * match unit {
                "h" => 3600.0,
                "m" => 60.0,
                "s" => 1.0,
                "ms" => 0.001,
                "f" => 1.0 / fps,
                "t" => 1.0 / ticks,
                _ => return None,
            }
    };
    (secs.is_finite() && secs >= 0.0).then_some(secs)
}

fn stamp(secs: f64) -> String {
    let ms = (secs * 1000.0).round().max(0.0) as u64;
    format!("{:02}:{:02}:{:02},{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ard_offset_and_spans() {
        let s = r##"<?xml version="1.0" encoding="UTF-8"?><!-- x --><tt:tt xmlns:tt="http://www.w3.org/ns/ttml" xml:lang="de"><tt:body><tt:div>
            <tt:p begin="10:00:00.000" end="10:00:01.000"><tt:span>.</tt:span></tt:p>
            <tt:p begin="10:00:13.320" end="10:00:16.160"><tt:span>Weihnachtlicher</tt:span><tt:br/><tt:span>Chor &amp; Musik</tt:span></tt:p>
            </tt:div></tt:body></tt:tt>"##;
        let r = convert(s.as_bytes()).unwrap();
        assert_eq!(r.text, "1\n00:00:13,320 --> 00:00:16,160\nWeihnachtlicher\nChor & Musik\n\n");
        assert_eq!((r.ext, r.lang.as_deref()), ("srt", Some("de")));
    }

    #[test]
    fn orf_seconds_and_escaped_breaks() {
        let s = r#"<tt xmlns="http://www.w3.org/ns/ttml"><head>TTML</head><body><div><p begin="0.30s" end="1.20s">*</p><p begin="12.60s" end="15.70s"># Was soll ich?  &lt;br/&gt;Was soll sie?</p></div></body></tt>"#;
        assert_eq!(convert(s.as_bytes()).unwrap().text, "1\n00:00:12,600 --> 00:00:15,700\n# Was soll ich?\nWas soll sie?\n\n");
    }

    #[test]
    fn kika_empty_paragraph_and_srf_whitespace() {
        let s = "<tt xmlns=\"http://www.w3.org/ns/ttml\"><body><p begin=\"00:00:00.000\" end=\"00:00:01.000\" />\n<p begin=\"00:00:01.16\" end=\"00:00:03.24\">\n   Grüezi\n   mitenand </p></body></tt>";
        assert_eq!(convert(s.as_bytes()).unwrap().text, "1\n00:00:01,160 --> 00:00:03,240\nGrüezi mitenand\n\n");
    }

    #[test]
    fn vtt_and_errors() {
        assert_eq!(convert("\u{feff}WEBVTT\n\n".as_bytes()).unwrap().ext, "vtt");
        assert!(convert(b"<html>404").is_err());
        assert!(convert(b"<tt><body/></tt>").is_err());
    }

    #[test]
    fn times() {
        assert_eq!(parse_time("00:00:01:05", 25.0, 1.0), Some(1.2));
        assert_eq!(parse_time("1500ms", 25.0, 1.0), Some(1.5));
        assert_eq!(parse_time("abc", 25.0, 1.0), None);
    }
}
