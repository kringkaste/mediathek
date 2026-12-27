//! Job list before the start: videos and season breaks in order.
//!
//! A number in the title wins. Otherwise the position counts: the first
//! season starts at `start_season` with episode `start_index`, every break
//! increments the season and resets the episode to 1.

use crate::api::Video;
use crate::episode;

#[derive(Debug, Clone, PartialEq)]
pub enum JobEntry {
    Video(Box<Video>),
    SeasonBreak,
}

impl JobEntry {
    pub fn video(&self) -> Option<&Video> {
        match self {
            JobEntry::Video(v) => Some(v),
            JobEntry::SeasonBreak => None,
        }
    }
}

/// Only the videos, in order.
pub fn videos(entries: &[JobEntry]) -> impl Iterator<Item = &Video> {
    entries.iter().filter_map(JobEntry::video)
}

/// (season, episode) for every video, parallel to [`videos`].
pub fn numbers(entries: &[JobEntry], start_season: u32, start_index: u32) -> Vec<(u32, u32)> {
    let mut season = start_season;
    let mut index = start_index;
    let mut out = Vec::new();
    for e in entries {
        match e {
            JobEntry::Video(v) => {
                out.push(episode::number(&v.title).unwrap_or((season, index)));
                index = index.saturating_add(1);
            }
            JobEntry::SeasonBreak => {
                season = season.saturating_add(1);
                index = 1;
            }
        }
    }
    out
}

/// Season that starts after the break at position `pos`.
pub fn season_after_break(entries: &[JobEntry], pos: usize, start_season: u32) -> u32 {
    let breaks = entries.iter().take(pos + 1).filter(|e| **e == JobEntry::SeasonBreak).count();
    start_season.saturating_add(breaks as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(title: &str) -> JobEntry {
        JobEntry::Video(Box::new(Video { title: title.into(), ..Video::default() }))
    }

    #[test]
    fn numbering_with_breaks() {
        let e = [v("a"), v("b"), JobEntry::SeasonBreak, v("c"), JobEntry::SeasonBreak, v("d")];
        assert_eq!(numbers(&e, 1, 1), [(1, 1), (1, 2), (2, 1), (3, 1)]);
        // the start index applies to the first season only
        assert_eq!(numbers(&e, 3, 7), [(3, 7), (3, 8), (4, 1), (5, 1)]);
        assert_eq!(videos(&e).count(), 4);
        assert_eq!(season_after_break(&e, 2, 1), 2);
        assert_eq!(season_after_break(&e, 4, 1), 3);
    }

    #[test]
    fn title_wins() {
        assert_eq!(numbers(&[v("a"), v("b (S04/E09)"), v("c")], 1, 1), [(1, 1), (4, 9), (1, 3)]);
    }
}
