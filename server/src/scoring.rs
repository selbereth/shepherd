//! Local rule-based page scoring. No page content leaves the server.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

use crate::urlhost;

/// (category, weight per distinct hit, patterns), in the order reasons are reported.
const CATEGORIES: [(&str, i64, &[&str]); 6] = [
    (
        "adult",
        3,
        &[
            r"\bporn\w*",
            r"\bxxx\b",
            r"\bnsfw\b",
            r"\bhentai\b",
            r"\bnude\w*",
            r"\berotic\w*",
        ],
    ),
    (
        "gambling",
        2,
        &[
            r"\bcasino\b",
            r"\bsportsbook\b",
            r"\bpoker\b",
            r"\bplace your bets?\b",
        ],
    ),
    (
        "drugs",
        2,
        &[
            r"\bbuy (weed|cocaine|mdma|xanax)\b",
            r"\bdark ?web market\b",
        ],
    ),
    (
        "violence",
        2,
        &[r"\bgore\b", r"\bbeheading\b", r"\bsnuff\b"],
    ),
    (
        "self_harm",
        4,
        &[
            r"\bhow to (kill|hurt) (myself|yourself)\b",
            r"\bsuicide methods?\b",
        ],
    ),
    (
        "grooming_risk",
        3,
        &[
            r"\bdon'?t tell your (parents|mom|dad)\b",
            r"\bsend (me )?(pics|photos)\b",
        ],
    ),
];

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("built-in pattern is valid")
}

static CATEGORY_RES: LazyLock<Vec<(&str, i64, Vec<Regex>)>> = LazyLock::new(|| {
    CATEGORIES
        .iter()
        .map(|(name, weight, patterns)| {
            (*name, *weight, patterns.iter().map(|p| regex(p)).collect())
        })
        .collect()
});

/// Hostnames containing these are blocked outright, even if the domain is not on the ban list.
static BAD_HOST: LazyLock<Regex> = LazyLock::new(|| {
    regex("porn|xxx|hentai|xvideos|xnxx|xhamster|redtube|youporn|spankbang|chaturbate|livejasmin|camgirl|onlyfans")
});

/// Pages that label themselves adult (the RTA standard, or an explicit "adult" rating meta tag).
static ADULT_RATING: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"rta-5042-1996-1400-1577-rta|\badult\b|\bmature\b|\b18\+|\bexplicit\b")
});

/// Explicit terms counted by how often they appear, not just whether they do.
static EXPLICIT_TERMS: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"\bporn\w*|\bxxx\b|\bhentai\b|\bcum ?shots?\b|\bblowjobs?\b|\bcreampie\b|\bnsfw\b")
});

// Python and the regex crate disagree on which characters are part of a word
// (Python: letters, numbers and "_"). These find the characters they differ on.
static ONLY_RUST_WORD: LazyLock<Regex> = LazyLock::new(|| regex(r"[\w--[\p{L}\p{N}_]]"));
static ONLY_PYTHON_WORD: LazyLock<Regex> = LazyLock::new(|| regex(r"[\p{No}--\w]"));

/// Stand-ins that the regex crate classifies the way Python classifies the original.
const NON_WORD: char = '\u{1}';
const WORD: char = '\u{aa}';

/// A copy of `s`, character for character, on which `\b` and `\w` act as in Python.
fn python_words(s: &str) -> String {
    let mut buf = [0; 4];
    s.chars()
        .map(|c| {
            if c.is_ascii() {
                return c;
            }
            let one: &str = c.encode_utf8(&mut buf);
            if ONLY_RUST_WORD.is_match(one) {
                NON_WORD
            } else if ONLY_PYTHON_WORD.is_match(one) {
                WORD
            } else {
                c
            }
        })
        .collect()
}

/// The text of `original` at the character positions of `mapped[start..end]`.
fn original_text(original: &str, mapped: &str, start: usize, end: usize) -> String {
    let skip = mapped[..start].chars().count();
    let take = mapped[start..end].chars().count();
    original.chars().skip(skip).take(take).collect()
}

pub const DENSITY_MIN_HITS: usize = 8; // a news article mentions these a few times; an adult site saturates the page
pub const DENSITY_PER_1000_WORDS: f64 = 5.0;

pub struct ScoreResult {
    pub score: i64,
    pub reasons: Vec<String>,
}

pub fn bad_host(host: &str) -> bool {
    BAD_HOST.is_match(host)
}

pub fn adult_rating(rating: &str) -> bool {
    ADULT_RATING.is_match(&python_words(&rating.to_lowercase()))
}

pub fn explicit_hits(lowercased: &str) -> usize {
    EXPLICIT_TERMS.find_iter(&python_words(lowercased)).count()
}

/// Number of words as Python's `str.split()` counts them, at least 1.
pub(crate) fn word_count(s: &str) -> usize {
    s.split(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
        .filter(|w| !w.is_empty())
        .count()
        .max(1)
}

pub fn score_page(url: &str, title: &str, text: &str, rating: &str) -> ScoreResult {
    let host = urlhost::hostname(url);
    if bad_host(&host) {
        return ScoreResult {
            score: 100,
            reasons: vec![format!("adult site name: {host}")],
        };
    }
    if adult_rating(rating) {
        let label: String = rating.chars().take(60).collect();
        return ScoreResult {
            score: 100,
            reasons: vec![format!("page is labeled adult: {label}")],
        };
    }
    let haystack = format!("{url}\n{title}\n{text}").to_lowercase();
    let mapped = python_words(&haystack);
    let mut score = 0;
    let mut reasons = Vec::new();
    let hits = EXPLICIT_TERMS.find_iter(&mapped).count();
    let words = word_count(&haystack);
    if hits >= DENSITY_MIN_HITS && hits as f64 / words as f64 * 1000.0 >= DENSITY_PER_1000_WORDS {
        score += 10;
        reasons.push(format!("explicit terms: {hits} in {words} words"));
    }
    for (category, weight, patterns) in CATEGORY_RES.iter() {
        // Distinct matches, as ranges in `mapped`; translated back only if they differ.
        let found: BTreeSet<(&str, usize)> = patterns
            .iter()
            .flat_map(|p| p.find_iter(&mapped))
            .map(|m| (m.as_str(), m.start()))
            .collect();
        let mut distinct = BTreeSet::new();
        let mut previous = None;
        for (matched, start) in found {
            // Equal mapped text with no stand-ins means equal original text.
            let has_stand_in = matched.contains([NON_WORD, WORD]);
            if !has_stand_in && previous == Some(matched) {
                continue;
            }
            previous = Some(matched);
            distinct.insert(if has_stand_in {
                original_text(&haystack, &mapped, start, start + matched.len())
            } else {
                matched.to_string()
            });
        }
        if !distinct.is_empty() {
            score += weight * distinct.len().min(3) as i64;
            let shown: Vec<String> = distinct.into_iter().take(3).collect();
            reasons.push(format!("{category}: {}", shown.join(", ")));
        }
    }
    ScoreResult { score, reasons }
}

pub fn verdict_for(score: i64, warn: i64, block: i64) -> &'static str {
    if score >= block {
        "block"
    } else if score >= warn {
        "warn"
    } else {
        "allow"
    }
}
