//! HLS playlists: chooses the variant and finds the actual files.
//!
//! ffmpeg would open every variant of a master playlist. It also fails on
//! streams whose segments are byte ranges of one big MP4 file (arte). Such a
//! file is complete and gets downloaded directly.

use anyhow::{Context, Result, bail};
use reqwest::Url;

use crate::api::{Client, Quality, is_http};

/// What ffmpeg has to download.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Source {
    pub url: String,
    /// Separate audio tracks.
    pub audio: Vec<Audio>,
    /// Playing time in seconds, 0 = unknown.
    pub duration: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Audio {
    pub url: String,
    pub lang: Option<String>,
}

/// The broadcaster does not deliver the video to this country.
#[derive(Debug)]
pub struct GeoBlocked;

impl std::fmt::Display for GeoBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&tr!("message.geo_blocked"))
    }
}

impl std::error::Error for GeoBlocked {}

pub fn is_playlist(url: &str) -> bool {
    url.split(['?', '#']).next().is_some_and(|u| u.ends_with(".m3u8"))
}

pub async fn resolve(client: &Client, url: &str, quality: Quality) -> Result<Source> {
    let (base, text) = fetch(client, url).await?;
    let Some(variant) = choose(&text, quality) else {
        let (url, duration) = media(&base, &text)?;
        return Ok(Source { url, audio: Vec::new(), duration });
    };
    let load = async |uri: &str| {
        let (base, text) = fetch(client, &join(&base, uri)?).await?;
        media(&base, &text)
    };
    let (url, duration) = load(&variant.uri).await?;
    let mut audio = Vec::new();
    for (uri, lang) in variant.audio {
        audio.push(Audio { url: load(&uri).await?.0, lang });
    }
    Ok(Source { url, audio, duration })
}

/// Playlist and its address after redirects.
async fn fetch(client: &Client, url: &str) -> Result<(Url, String)> {
    let (url, data) = client.fetch(url).await?;
    // ORF redirects to a placeholder clip
    if url.path().contains("geoprotection") {
        return Err(GeoBlocked.into());
    }
    let text = String::from_utf8_lossy(&data).into_owned();
    if !text.trim_start_matches('\u{feff}').starts_with("#EXTM3U") {
        bail!("{}", tr!("message.bad_playlist"));
    }
    Ok((url, text))
}

/// The playlist comes from a third party, so check the result.
fn join(base: &Url, uri: &str) -> Result<String> {
    let url = base.join(uri)?.to_string();
    if !is_http(&url) {
        bail!("{}", tr!("api.bad_url"));
    }
    Ok(url)
}

struct Variant {
    uri: String,
    /// (URI, language)
    audio: Vec<(String, Option<String>)>,
}

/// Best variant within the wanted height, otherwise the smallest. None if this
/// is not a master playlist.
fn choose(text: &str, quality: Quality) -> Option<Variant> {
    let mut variants = Vec::new();
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    while let Some(l) = lines.next() {
        let Some(a) = l.strip_prefix("#EXT-X-STREAM-INF:") else { continue };
        let uri = lines.next().filter(|u| !u.starts_with('#'))?;
        let height: u32 = attr(a, "RESOLUTION").and_then(|r| r.split_once('x')?.1.parse().ok()).unwrap_or(0);
        // More devices can play H.264
        let h264 = attr(a, "CODECS").is_some_and(|c| c.contains("avc1"));
        let bandwidth: u64 = attr(a, "BANDWIDTH").and_then(|b| b.parse().ok()).unwrap_or(0);
        variants.push(((height, h264, bandwidth), uri, attr(a, "AUDIO")));
    }
    let fitting = variants.iter().filter(|v| v.0.0 <= quality.max_height()).max_by_key(|v| v.0);
    let (_, uri, group) = fitting.or_else(|| variants.iter().min_by_key(|v| v.0))?;
    let audio = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("#EXT-X-MEDIA:"))
        .filter(|a| attr(a, "TYPE") == Some("AUDIO") && group.is_some() && attr(a, "GROUP-ID") == *group)
        // without URI: the audio is part of the video
        .filter_map(|a| Some((attr(a, "URI")?.to_string(), attr(a, "LANGUAGE").map(String::from))))
        .collect();
    Some(Variant { uri: uri.to_string(), audio })
}

/// Address to download and playing time of a media playlist.
fn media(base: &Url, text: &str) -> Result<(String, f64)> {
    // Without an end, ffmpeg would record forever
    if !text.lines().any(|l| l.trim() == "#EXT-X-ENDLIST") {
        bail!("{}", tr!("message.live"));
    }
    let mut duration = 0.0;
    let mut files: Vec<&str> = Vec::new();
    let (mut ranges, mut init, mut encrypted) = (0, false, false);
    for l in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(d) = l.strip_prefix("#EXTINF:") {
            duration += d.split(',').next().and_then(|d| d.trim().parse::<f64>().ok()).unwrap_or(0.0);
        } else if let Some(a) = l.strip_prefix("#EXT-X-MAP:") {
            files.extend(attr(a, "URI"));
            init = attr(a, "BYTERANGE").is_some_and(|r| r.ends_with("@0"));
        } else if l.starts_with("#EXT-X-BYTERANGE:") {
            ranges += 1;
        } else if let Some(a) = l.strip_prefix("#EXT-X-KEY:") {
            encrypted |= attr(a, "METHOD") != Some("NONE");
        } else if !l.starts_with('#') {
            files.push(l);
        }
    }
    let first = files.first().context(tr!("message.bad_playlist"))?;
    let single = init && !encrypted && ranges == files.len() - 1 && files.iter().all(|f| f == first);
    let url = if single { join(base, first)? } else { base.to_string() };
    Ok((url, duration))
}

/// Value from an attribute list like `A=1,B="x,y"`.
fn attr<'a>(list: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = list;
    while let Some((key, value)) = rest.split_once('=') {
        let (value, next) = match value.strip_prefix('"') {
            Some(v) => v.split_once('"')?,
            None => value.split_at(value.find(',').unwrap_or(value.len())),
        };
        if key.trim_start_matches(',').trim() == name {
            return Some(value);
        }
        rest = next;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shortened playlist from arte: the first variant is not the best.
    const MASTER: &str = r#"#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1437936,CODECS="avc1.4D001E,mp4a.40.2",RESOLUTION=768x432,AUDIO="a0"
v432.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=3646504,CODECS="avc1.640028,mp4a.40.2",RESOLUTION=1920x1080,AUDIO="a0"
v1080.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=4291888,CODECS="hev1.1.6.L120.B0,mp4a.40.2",RESOLUTION=1920x1080,AUDIO="a0"
v1080_h265.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2434072,CODECS="avc1.64001F,mp4a.40.2",RESOLUTION=1280x720,AUDIO="a0"
v720.m3u8
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=120984,RESOLUTION=768x432,URI="iframe.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a0",LANGUAGE="de",NAME="VOA",URI="aud.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="other",LANGUAGE="fr",URI="no.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="a0",URI="sub.m3u8"
"#;

    #[test]
    fn variants() {
        let v = choose(MASTER, Quality::Hd).unwrap();
        assert_eq!((v.uri.as_str(), v.audio), ("v1080.m3u8", vec![("aud.m3u8".into(), Some("de".into()))]));
        assert_eq!(choose(MASTER, Quality::Normal).unwrap().uri, "v720.m3u8");
        assert_eq!(choose(MASTER, Quality::Low).unwrap().uri, "v432.m3u8");
        assert!(choose("#EXTM3U\n#EXTINF:6,\na.ts\n#EXT-X-ENDLIST", Quality::Hd).is_none());
    }

    #[test]
    fn media_playlists() {
        let base = Url::parse("https://a.de/x/v.m3u8?t=1").unwrap();
        let single = "#EXTM3U\n#EXT-X-MAP:URI=\"v.mp4\",BYTERANGE=\"1206@0\"\n#EXTINF:6.0,\n#EXT-X-BYTERANGE:10@1206\nv.mp4\n#EXTINF:4.5,\n#EXT-X-BYTERANGE:9@1216\nv.mp4\n#EXT-X-ENDLIST";
        assert_eq!(media(&base, single).unwrap(), ("https://a.de/x/v.mp4".into(), 10.5));
        let segments = "#EXTM3U\n#EXTINF:6,\n1.ts\n#EXTINF:6,\n2.ts\n#EXT-X-ENDLIST";
        assert_eq!(media(&base, segments).unwrap(), (base.to_string(), 12.0));
        assert!(media(&base, "#EXTM3U\n#EXTINF:6,\n1.ts").is_err());
        assert!(media(&base, &single.replace("v.mp4", "file:///etc/passwd")).is_err());
    }
}
