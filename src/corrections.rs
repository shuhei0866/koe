//! Finds which words of the final text were corrected, so an overlay can show
//! the spoken form turning into the right one ("ラスト" → "Rust").
//!
//! Only known pairs are considered: the dictionary, the learned terms, and the
//! terms learned from this very utterance. Comparing the two texts freely would
//! also light up rewording and punctuation, and a highlight on the wrong word is
//! worse than none. When it is unclear whether a word was corrected, it is left
//! as plain text.

use std::collections::{BTreeMap, HashSet};

/// A run of the final text, in order. Joining every `text` gives the final text.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Segment {
    pub text: String,
    /// What was heard, when this run is a corrected word.
    pub heard: Option<String>,
    /// The correction was learned from this utterance.
    pub learned: bool,
}

struct Fix {
    heard: String,
    learned: bool,
    /// Never mark more words than were misheard.
    remaining: usize,
}

/// Split `text` at its corrected words.
///
/// `raw` is the recognizer's output, before the dictionary was applied.
/// `known` and `learned` are (misrecognized, correct) pairs; a pair in both
/// counts as known. Returns `None` when no correction can be shown.
pub fn find<'a>(
    raw: &str,
    text: &str,
    known: impl IntoIterator<Item = (&'a str, &'a str)>,
    learned: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Option<Vec<Segment>> {
    let known: HashSet<(&str, &str)> = known.into_iter().collect();
    let mut pairs: Vec<(&str, &str, bool)> =
        known.iter().map(|&(from, to)| (from, to, false)).collect();
    pairs.extend(
        learned
            .into_iter()
            .filter(|pair| !known.contains(pair))
            .map(|(from, to)| (from, to, true)),
    );
    // The pairs come from hash maps. Sort them so that the same utterance always
    // gives the same result; the longest misrecognized form wins.
    pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.cmp(b)));

    let mut fixes: BTreeMap<&str, Fix> = BTreeMap::new();
    for (from, to, learned) in pairs {
        if from.is_empty() || to.is_empty() || from == to || fixes.contains_key(to) {
            continue;
        }
        let corrected = raw
            .matches(from)
            .count()
            .saturating_sub(text.matches(from).count());
        // If the recognizer already wrote the correct form somewhere, there is
        // no telling which occurrence was the corrected one.
        if corrected == 0 || contains_word(raw, to) {
            continue;
        }
        fixes.insert(
            to,
            Fix {
                heard: from.to_string(),
                learned,
                remaining: corrected,
            },
        );
    }

    let mut segments = Vec::new();
    let mut plain_from = 0;
    let mut pos = 0;
    while let Some(c) = text[pos..].chars().next() {
        let hit = fixes
            .iter_mut()
            .filter(|(to, fix)| fix.remaining > 0 && is_word_at(text, pos, to))
            .max_by_key(|(to, _)| to.len());
        let Some((to, fix)) = hit else {
            pos += c.len_utf8();
            continue;
        };
        if plain_from < pos {
            segments.push(plain(&text[plain_from..pos]));
        }
        fix.remaining -= 1;
        segments.push(Segment {
            text: to.to_string(),
            heard: Some(fix.heard.clone()),
            learned: fix.learned,
        });
        pos += to.len();
        plain_from = pos;
    }
    if segments.is_empty() {
        return None;
    }
    if plain_from < text.len() {
        segments.push(plain(&text[plain_from..]));
    }
    Some(segments)
}

pub fn plain(text: &str) -> Segment {
    Segment {
        text: text.to_string(),
        heard: None,
        learned: false,
    }
}

fn contains_word(text: &str, word: &str) -> bool {
    text.match_indices(word)
        .any(|(pos, _)| is_word_at(text, pos, word))
}

/// Whether `word` starts at byte `pos` and is not part of a longer ASCII word:
/// "Rust" is not in "Rustacean", but it is in "Rustの".
fn is_word_at(text: &str, pos: usize, word: &str) -> bool {
    let Some(rest) = text[pos..].strip_prefix(word) else {
        return false;
    };
    let joins = |a: Option<char>, b: Option<char>| matches!((a, b), (Some(a), Some(b)) if a.is_ascii_alphanumeric() && b.is_ascii_alphanumeric());
    !joins(text[..pos].chars().next_back(), word.chars().next())
        && !joins(word.chars().next_back(), rest.chars().next())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KNOWN: &[(&str, &str)] = &[
        ("ラスト", "Rust"),
        ("ウェイランド", "Wayland"),
        ("トーキョー", "Tokio"),
        ("ノード", "Node.js"),
    ];

    fn run(raw: &str, text: &str, learned: &[(&str, &str)]) -> Option<Vec<Segment>> {
        let found = find(raw, text, KNOWN.iter().copied(), learned.iter().copied());
        if let Some(segments) = &found {
            let joined: String = segments.iter().map(|s| s.text.as_str()).collect();
            assert_eq!(joined, text, "the segments must rebuild the final text");
        }
        found
    }

    /// (heard, text, learned) of the corrected words only.
    fn fixed(raw: &str, text: &str, learned: &[(&str, &str)]) -> Vec<(String, String, bool)> {
        run(raw, text, learned)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|s| s.heard.map(|heard| (heard, s.text, s.learned)))
            .collect()
    }

    fn word(heard: &str, text: &str, learned: bool) -> (String, String, bool) {
        (heard.into(), text.into(), learned)
    }

    #[test]
    fn marks_each_corrected_word_in_order() {
        assert_eq!(
            fixed(
                "ラストのデーモンでウェイランドのエラー処理を見直して",
                "Rust のデーモンで、Wayland のエラー処理を見直して。",
                &[]
            ),
            [
                word("ラスト", "Rust", false),
                word("ウェイランド", "Wayland", false)
            ]
        );
    }

    #[test]
    fn tells_newly_learned_words_from_known_ones() {
        assert_eq!(
            fixed(
                "タウリのアプリにトーキョーのタスクを足して",
                "Tauri のアプリに Tokio のタスクを足して。",
                // The model may "learn" a pair that the dictionary already has.
                &[("タウリ", "Tauri"), ("トーキョー", "Tokio")]
            ),
            [
                word("タウリ", "Tauri", true),
                word("トーキョー", "Tokio", false)
            ]
        );
    }

    #[test]
    fn rewording_and_punctuation_are_not_corrections() {
        assert_eq!(
            run(
                "明日の打ち合わせは十時からでお願いします",
                "明日の打ち合わせは10時からでお願いします。",
                &[]
            ),
            None
        );
        assert_eq!(run("", "", &[]), None);
    }

    #[test]
    fn a_word_the_ai_kept_as_spoken_is_not_marked() {
        // The dictionary turned it into Rust, and the AI put it back.
        assert_eq!(run("ラスト一周です", "ラスト一周です。", &[]), None);
    }

    #[test]
    fn unclear_occurrences_are_left_alone() {
        // One of the two was already right; which one was corrected is unknown.
        assert_eq!(run("Rustとラスト", "RustとRust", &[]), None);
    }

    #[test]
    fn part_of_a_longer_word_is_not_marked() {
        assert_eq!(run("ラスト仲間", "Rustacean 仲間", &[]), None);
        assert_eq!(
            fixed("ラストの本", "Rustの本", &[]),
            [word("ラスト", "Rust", false)]
        );
    }

    #[test]
    fn marks_no_more_words_than_were_misheard() {
        assert_eq!(
            fixed("ラストを書く", "Rust を書く。Rust は言語。", &[]).len(),
            1
        );
        assert_eq!(fixed("ラストとラスト", "Rust と Rust", &[]).len(), 2);
    }

    #[test]
    fn overlapping_corrections_prefer_the_longer_word() {
        assert_eq!(
            fixed(
                "クロードコードを使う",
                "Claude Code を使う",
                &[("クロード", "Claude"), ("クロードコード", "Claude Code")]
            ),
            [word("クロードコード", "Claude Code", true)]
        );
    }

    #[test]
    fn symbols_in_the_correct_form_are_fine() {
        assert_eq!(
            fixed("ノードで動かす", "Node.js で動かす。", &[]),
            [word("ノード", "Node.js", false)]
        );
    }
}
