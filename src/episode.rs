//! Season, episode and variants (audio description, trailer …) from titles.

use std::sync::LazyLock;

use regex::Regex;

static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s*\(?\bS(\d{1,4})\s*[/_. -]?\s*E(\d{1,4})\b\)?").expect("valid regex")
});
static WORDS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bStaffel\s+(\d{1,4})\s*[,:/|–-]?\s*(?:Folge|Episode)\s+(\d{1,4})\b").expect("valid regex"));
static PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^Folge \d+\s*[:|–-]\s*").expect("valid regex"));
static VARIANT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)audiodeskription|hörfassung|gebärdensprache|originalversion|originalfassung|klare sprache|\bomu\b|\((ad|dgs|ögs|ov)\)|^trailer\b|[(|]\s*trailer\b|\btrailer\)?$",
    )
    .expect("valid regex")
});

static MOVIE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+) [-–] \p{L}[\p{L} -]*, [^,]*\b((?:19|20)\d\d)$").expect("valid regex")
});

/// (season, episode) if the title contains both.
pub fn number(title: &str) -> Option<(u32, u32)> {
    let c = NUMBER.captures(title).or_else(|| WORDS.captures(title))?;
    Some((c[1].parse().ok()?, c[2].parse().ok()?))
}

/// Title without numbering, for file names.
pub fn clean(title: &str) -> String {
    let s = NUMBER.replace_all(title, "");
    let s = PREFIX.replace(s.trim(), "");
    let s = s.trim();
    if s.is_empty() { title.trim().into() } else { s.into() }
}

/// Title for movies: `Looper - Spielfilm, USA 2012` becomes `Looper (2012)`.
pub fn movie_title(title: &str) -> String {
    let title = clean(title);
    match MOVIE.captures(&title) {
        Some(c) => format!("{} ({})", c[1].trim(), &c[2]),
        None => title,
    }
}

/// Audio description, sign language, original version, trailer …
pub fn is_variant(title: &str) -> bool {
    VARIANT.is_match(title)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(number("Folge 7: Die roten Schuhe (S03/E07)"), Some((3, 7)));
        assert_eq!(number("Folge 1161: Schöne Bescherung (S29/E31) (Audiodeskription)"), Some((29, 31)));
        assert_eq!(number("Lametta fürs Ohr (S2024/E17)"), Some((2024, 17)));
        assert_eq!(number("Staffel 2, Folge 3: Test"), Some((2, 3)));
        assert_eq!(number("S01E05"), Some((1, 5)));
        assert_eq!(number("Folge 7: ohne Staffel"), None);
        assert_eq!(number("Die Wannseekonferenz (1/3)"), None);
    }

    #[test]
    fn cleaning() {
        assert_eq!(clean("Folge 7: Die roten Schuhe (S03/E07)"), "Die roten Schuhe");
        assert_eq!(clean("Hotel (S01/E03) (Originalversion)"), "Hotel (Originalversion)");
        assert_eq!(clean("Baum fällt"), "Baum fällt");
        assert_eq!(clean("(S01/E03)"), "(S01/E03)");
    }

    #[test]
    fn movie_titles() {
        assert_eq!(movie_title("Swiss Army Man - Spielfilm, USA 2016"), "Swiss Army Man (2016)");
        let t = "King’s Land - Spielfilm, Dänemark/Schweden/Norwegen/Deutschland  2023";
        assert_eq!(movie_title(t), "King’s Land (2023)");
        let t = "Curveball – Wir machen die Wahrheit - Spielfilm, Deutschland 2020";
        assert_eq!(movie_title(t), "Curveball – Wir machen die Wahrheit (2020)");
        for t in ["Ghostbusters - Frozen Empire", "Väterchen Frost (2019)", "Berlin, Berlin 2020", "Looper"] {
            assert_eq!(movie_title(t), t);
        }
    }

    #[test]
    fn variants() {
        for t in ["X (Audiodeskription)", "X (Gebärdensprache)", "X (S01/E03) (Originalversion)", "Trailer: \"Babylon Berlin\"", "X (OmU)", "Wetter (ÖGS) vom 24.12.", "X | Trailer"] {
            assert!(is_variant(t), "{t}");
        }
        for t in ["Trailerpark-Geschichten", "Baum fällt", "Der Trailer der Tränen"] {
            assert!(!is_variant(t), "{t}");
        }
    }
}
