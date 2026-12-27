//! Naming templates: `{topic} - S{season:02}E{episode:02}`.
//!
//! `:0N` pads numbers to N digits. `{{` and `}}` are literal braces.
//! `.mkv` is appended.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::api::Video;
use crate::config::Naming;
use crate::episode;

const PLACEHOLDERS: [&str; 6] = ["topic", "title", "channel", "date", "season", "episode"];
/// File systems allow 255 bytes; leaves room for `.mkv.part`.
const MAX_PART: usize = 240;

#[derive(Debug, Clone, Default)]
pub struct NameContext {
    pub topic: String,
    pub title: String,
    pub channel: String,
    pub date: String,
    /// (season, episode)
    pub number: Option<(u32, u32)>,
}

impl NameContext {
    pub fn new(v: &Video, number: Option<(u32, u32)>) -> Self {
        Self {
            topic: v.topic.clone(),
            title: episode::clean(&v.title),
            channel: v.channel.clone(),
            date: v.date().format("%Y-%m-%d").to_string(),
            number,
        }
    }
}

enum Value<'a> {
    Str(&'a str),
    Num(u32),
}

pub fn render(template: &str, ctx: &NameContext) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                out.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                out.push('}');
            }
            '{' => {
                let mut spec = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some(c) => spec.push(c),
                        None => return Err(tr!("naming.unclosed")),
                    }
                }
                let (name, fmt) = match spec.split_once(':') {
                    Some((n, f)) => (n.trim(), Some(f.trim())),
                    None => (spec.trim(), None),
                };
                let number = || ctx.number.ok_or_else(|| tr!("naming.no_number"));
                let value = match name {
                    "topic" => Value::Str(&ctx.topic),
                    "title" => Value::Str(&ctx.title),
                    "channel" => Value::Str(&ctx.channel),
                    "date" => Value::Str(&ctx.date),
                    "season" => Value::Num(number()?.0),
                    "episode" => Value::Num(number()?.1),
                    other => return Err(tr!("naming.unknown", name = format!("{{{other}}}"))),
                };
                match (value, fmt) {
                    // '/' in values is not a directory separator, only '/' in the template itself
                    (Value::Str(s), None) => out.push_str(&s.replace('/', "-")),
                    (Value::Num(n), None) => out.push_str(&n.to_string()),
                    (Value::Num(n), Some(f)) => {
                        let width: usize = f
                            .trim_start_matches('0')
                            .parse()
                            .ok()
                            .filter(|w| *w <= 9)
                            .ok_or_else(|| tr!("naming.bad_format", format = f))?;
                        out.push_str(&format!("{n:0width$}"));
                    }
                    (Value::Str(_), Some(f)) => return Err(tr!("naming.numbers_only", format = f)),
                }
            }
            '}' => return Err(tr!("naming.single_brace")),
            c => out.push(c),
        }
    }
    Ok(out)
}

/// Checks a template without a real video.
pub fn check_template(template: &str) -> Result<(), String> {
    let s = "x".to_string();
    let ctx = NameContext { topic: s.clone(), title: s.clone(), channel: s.clone(), date: s, number: Some((1, 1)) };
    relative_path(&render(template, &ctx)?, true).map(|_| ())
}

/// First template placeholder in `s`, e.g. `{season:02}`. Other braces are
/// allowed in directory names and ignored.
pub fn find_placeholder(s: &str) -> Option<&str> {
    s.match_indices('{').find_map(|(start, _)| {
        let len = s[start..].find('}')?;
        let name = s[start + 1..start + len].split(':').next()?.trim();
        PLACEHOLDERS.contains(&name).then(|| &s[start..=start + len])
    })
}

/// Parses and checks a target directory.
pub fn target_dir(s: &str) -> Result<PathBuf, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err(tr!("target.missing_dir"));
    }
    if let Some(p) = find_placeholder(s) {
        return Err(tr!("naming.in_target_dir", name = p));
    }
    let dir = crate::config::expand_tilde(s);
    if !dir.is_absolute() {
        return Err(tr!("target.not_absolute"));
    }
    if dir.exists() && !dir.is_dir() {
        return Err(tr!("common.not_a_directory", path = dir.display()));
    }
    Ok(dir)
}

/// Turns a rendered name into a valid file name.
pub fn sanitize(name: &str, windows_safe: bool) -> String {
    let s: String = name
        .chars()
        .map(|c| match c {
            '/' | '\0' => '-',
            '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' if windows_safe => '-',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let mut s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.len() > MAX_PART {
        let end = (0..=MAX_PART).rev().find(|i| s.is_char_boundary(*i)).unwrap_or(0);
        s.truncate(end);
    }
    s.trim_end_matches(['.', ' ']).to_string()
}

/// Splits a rendered name at '/' into subdirectories + file name. Every part
/// is sanitized; empty parts and ".." are not allowed.
pub fn relative_path(rendered: &str, windows_safe: bool) -> Result<PathBuf, String> {
    let mut rel = PathBuf::new();
    for part in rendered.split('/') {
        let clean = sanitize(part, windows_safe);
        if clean.is_empty() {
            return Err(if rendered.contains('/') { tr!("naming.bad_part") } else { tr!("naming.empty") });
        }
        rel.push(clean);
    }
    Ok(rel)
}

/// Full target path of a video.
pub fn dest(dir: &Path, template: &str, ctx: &NameContext, windows_safe: bool) -> Result<PathBuf, String> {
    let mut p = dir.join(relative_path(&render(template, ctx)?, windows_safe)?);
    let name = format!("{}.mkv", p.file_name().unwrap_or_default().to_string_lossy());
    p.set_file_name(name);
    Ok(p)
}

/// Target path without a form: the number comes from the title, otherwise the
/// dated template applies.
pub fn auto_dest(dir: &Path, custom: &str, naming: &Naming, v: &Video) -> Result<PathBuf, String> {
    let number = episode::number(&v.title);
    let template = match (custom.trim(), number) {
        ("", Some(_)) => &naming.template,
        ("", None) => &naming.dated_template,
        (t, _) => t,
    };
    let ctx = NameContext::new(v, number);
    match dest(dir, template, &ctx, naming.windows_safe) {
        // A custom template may need a number this video does not have
        Err(_) if number.is_none() && !custom.trim().is_empty() => {
            dest(dir, &naming.dated_template, &ctx, naming.windows_safe)
        }
        r => r,
    }
}

/// Target path relative to the target directory, for display.
pub fn display_rel(dest: &Path, base: &Path) -> String {
    dest.strip_prefix(base).unwrap_or(dest).display().to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conflict {
    /// Target file already exists.
    Exists,
    /// Another entry of the job results in the same name.
    Duplicate,
}

#[derive(Debug, Clone)]
pub struct PlannedName {
    pub dest: Result<PathBuf, String>,
    pub conflict: Option<Conflict>,
}

/// Computes the target names of all videos in job order.
pub fn plan(items: &[NameContext], dir: &Path, template: &str, windows_safe: bool) -> Vec<PlannedName> {
    let dests: Vec<_> = items.iter().map(|ctx| dest(dir, template, ctx, windows_safe)).collect();
    let mut counts: HashMap<&PathBuf, usize> = HashMap::new();
    for d in dests.iter().flatten() {
        *counts.entry(d).or_default() += 1;
    }
    let conflict = |d: &PathBuf| match counts[d] {
        2.. => Some(Conflict::Duplicate),
        _ => d.exists().then_some(Conflict::Exists),
    };
    let conflicts: Vec<_> = dests.iter().map(|d| d.as_ref().ok().and_then(conflict)).collect();
    dests.into_iter().zip(conflicts).map(|(dest, conflict)| PlannedName { dest, conflict }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> NameContext {
        NameContext {
            topic: "Der Prinz".into(),
            title: "Teil 1/2".into(),
            channel: "ARD".into(),
            date: "2026-12-24".into(),
            number: Some((1, 7)),
        }
    }

    fn video(title: &str) -> Video {
        Video { topic: "Tatort".into(), title: title.into(), timestamp: 1_798_065_300, ..Video::default() }
    }

    #[test]
    fn renders_placeholders() {
        assert_eq!(render("{topic} - S{season:02}E{episode:02}", &ctx()).unwrap(), "Der Prinz - S01E07");
        assert_eq!(render("{date} {channel} {title}", &ctx()).unwrap(), "2026-12-24 ARD Teil 1-2");
        assert_eq!(render("{{x}} {episode}", &ctx()).unwrap(), "{x} 7");
    }

    #[test]
    fn render_errors() {
        for t in ["{foo}", "{title", "{title:02}", "a } b", "{episode:099999}"] {
            assert!(render(t, &ctx()).is_err(), "{t}");
        }
        assert!(render("{season}", &NameContext { number: None, ..ctx() }).is_err());
        assert!(check_template("{topic}//{title}").is_err());
        assert!(check_template("{topic}/{title}").is_ok());
    }

    #[test]
    fn target_dirs() {
        assert!(target_dir("/srv/{episode}").unwrap_err().contains("{episode}"));
        assert!(target_dir("srv").is_err());
        assert!(target_dir(" ").is_err());
        assert_eq!(target_dir("/srv/{tvdb-1}/Fünf").unwrap(), PathBuf::from("/srv/{tvdb-1}/Fünf"));
    }

    #[test]
    fn sanitizing() {
        assert_eq!(sanitize("Star Trek: TNG / Teil 1", true), "Star Trek- TNG - Teil 1");
        assert_eq!(sanitize("Star Trek: TNG", false), "Star Trek: TNG");
        assert_eq!(sanitize("  ..  ", true), "");
        assert_eq!(sanitize("Ende.", true), "Ende");
        let long = sanitize(&"ä".repeat(300), true);
        assert!(long.len() <= MAX_PART && long.chars().all(|c| c == 'ä'));
        assert!(relative_path("../b", true).is_err());
    }

    #[test]
    fn automatic_names() {
        let (dir, n) = (Path::new("/out"), Naming::default());
        let name = |custom: &str, title: &str| auto_dest(dir, custom, &n, &video(title)).unwrap().display().to_string();
        assert_eq!(name("", "Folge 7: Rot (S03/E07)"), "/out/Tatort/Season 03/Tatort - S03E07.mkv");
        assert!(name("", "Baum: fällt").ends_with(" - Baum- fällt.mkv"));
        assert_eq!(name("{title}", "Baum"), "/out/Baum.mkv");
        // no number in the title: back to the dated template
        assert!(name("{topic} {episode}", "Baum").starts_with("/out/Tatort/Tatort - 2026-12-2"));
    }

    #[test]
    fn plan_detects_duplicates_and_existing() {
        let dir = std::env::temp_dir().join(format!("mediathek-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("X 2.mkv"), b"").unwrap();
        let items: Vec<_> = [1, 2, 3, 3].map(|i| NameContext { number: Some((1, i)), ..ctx() }).into();
        let p = plan(&items, &dir, "X {episode}", true);
        std::fs::remove_dir_all(&dir).unwrap();
        let c: Vec<_> = p.into_iter().map(|p| p.conflict).collect();
        assert_eq!(c, [None, Some(Conflict::Exists), Some(Conflict::Duplicate), Some(Conflict::Duplicate)]);
    }
}
