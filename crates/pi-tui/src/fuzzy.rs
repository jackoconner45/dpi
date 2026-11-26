// Fuzzy matching for completion lists, ported from fuzzy.ts.
//
// The score is a small penalty function rather than a ranking heuristic: consecutive matches and
// word-boundary matches are rewarded, gaps and later positions penalised. It is reproduced exactly
// because scores decide ordering, and a different order reorders the completion list.

/// Whether the query matched, and its score. Lower is better.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FuzzyMatch {
    pub matches: bool,
    pub score: f64,
}

impl FuzzyMatch {
    fn no_match() -> Self {
        Self {
            matches: false,
            score: 0.0,
        }
    }

    fn matched(score: f64) -> Self {
        Self {
            matches: true,
            score,
        }
    }
}

/// Characters that count as a word boundary before a match.
///
/// The original tests `[\s\-_./:]`, where `\s` is ECMAScript's whitespace set rather than Unicode's:
/// it includes U+FEFF and the other space separators, and excludes U+0085.
fn is_boundary(ch: char) -> bool {
    matches!(ch, '-' | '_' | '.' | '/' | ':') || crate::transform::is_whitespace_char(ch)
}

/// Score one alignment: the positions in the text where query characters matched.
///
/// `last_match_index` starts at -1 rather than `None`, matching the original's initialiser. That is
/// load-bearing: for a match at index 0 the test `lastMatchIndex === i - 1` is `-1 === -1`, so the
/// first character of a text also earns the consecutive-match bonus.
fn score_positions(text: &[char], positions: &[usize]) -> f64 {
    let mut score = 0.0f64;
    let mut last_match_index: isize = -1;
    let mut consecutive = 0i64;

    for &index in positions {
        if last_match_index == index as isize - 1 {
            consecutive += 1;
            score -= (consecutive * 5) as f64;
        } else {
            consecutive = 0;
            // Penalise the gap that was skipped.
            if last_match_index >= 0 {
                score += ((index as isize - last_match_index - 1) * 2) as f64;
            }
        }

        // A match at the start or right after a separator is worth more.
        if index == 0 || is_boundary(text[index - 1]) {
            score -= 10.0;
        }

        // Slight penalty for later matches, so earlier alignments win ties.
        score += index as f64 * 0.1;
        last_match_index = index as isize;
    }

    score
}

/// Match a lowercase query against lowercase text.
fn match_query(query: &[char], text: &[char]) -> FuzzyMatch {
    if query.is_empty() {
        return FuzzyMatch::matched(0.0);
    }
    if query.len() > text.len() {
        return FuzzyMatch::no_match();
    }

    // Greedy alignment: each query character at its first occurrence after the previous one.
    let mut positions = Vec::with_capacity(query.len());
    let mut search_from = 0usize;
    for wanted in query {
        let Some(offset) = text[search_from..].iter().position(|ch| ch == wanted) else {
            return FuzzyMatch::no_match();
        };
        let index = search_from + offset;
        positions.push(index);
        search_from = index + 1;
    }

    let mut score = score_positions(text, &positions);

    // The greedy alignment can scatter the query over an earlier, unrelated part of the text:
    // "opus" in "openrouter openrouter/anthropic/claude-opus" takes o, p, u from "openrouter".
    // Score every contiguous occurrence too and keep the best.
    let mut start = 0usize;
    while start + query.len() <= text.len() {
        if text[start..start + query.len()] == *query {
            for (k, position) in positions.iter_mut().enumerate() {
                *position = start + k;
            }
            score = score.min(score_positions(text, &positions));
        }
        start += 1;
    }

    if query == text {
        score -= 100.0;
    }

    FuzzyMatch::matched(score)
}

/// Split a query like "s1" into its letters and digits.
fn split_alpha_numeric(query: &[char]) -> Option<(Vec<char>, Vec<char>)> {
    let letters: Vec<char> = query
        .iter()
        .copied()
        .take_while(|ch| ch.is_ascii_lowercase())
        .collect();
    let digits: Vec<char> = query[letters.len()..].to_vec();
    if letters.is_empty() || digits.is_empty() {
        return None;
    }
    if !digits.iter().all(char::is_ascii_digit) {
        return None;
    }
    Some((letters, digits))
}

/// Split a query like "1s" into its digits and letters.
fn split_numeric_alpha(query: &[char]) -> Option<(Vec<char>, Vec<char>)> {
    let digits: Vec<char> = query
        .iter()
        .copied()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    let letters: Vec<char> = query[digits.len()..].to_vec();
    if digits.is_empty() || letters.is_empty() {
        return None;
    }
    if !letters.iter().all(|ch| ch.is_ascii_lowercase()) {
        return None;
    }
    Some((digits, letters))
}

/// Whether the query matches the text, and with what score.
///
/// A query whose letters and digits are in the other order still matches, at a penalty of 5, so
/// "s1" finds "1s".
pub fn fuzzy_match(query: &str, text: &str) -> FuzzyMatch {
    let query_lower: Vec<char> = query.to_lowercase().chars().collect();
    let text_lower: Vec<char> = text.to_lowercase().chars().collect();

    let primary = match_query(&query_lower, &text_lower);
    if primary.matches {
        return primary;
    }

    let swapped: Vec<char> = match split_alpha_numeric(&query_lower) {
        Some((letters, digits)) => digits.into_iter().chain(letters).collect(),
        None => match split_numeric_alpha(&query_lower) {
            Some((digits, letters)) => letters.into_iter().chain(digits).collect(),
            None => return primary,
        },
    };

    let swapped_match = match_query(&swapped, &text_lower);
    if !swapped_match.matches {
        return primary;
    }
    FuzzyMatch::matched(swapped_match.score + 5.0)
}

/// Filter and sort items by match quality, best first.
///
/// The query is split on whitespace and slashes, and every token must match.
pub fn fuzzy_filter<T>(items: Vec<T>, query: &str, get_text: impl Fn(&T) -> String) -> Vec<T> {
    if query.trim().is_empty() {
        return items;
    }
    let tokens: Vec<&str> = query
        .trim()
        .split([' ', '\t', '\n', '\r', '/'])
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return items;
    }

    let mut scored: Vec<(T, f64)> = Vec::new();
    for item in items {
        let text = get_text(&item);
        let mut total = 0.0;
        let mut all_match = true;
        for token in &tokens {
            let matched = fuzzy_match(token, &text);
            if matched.matches {
                total += matched.score;
            } else {
                all_match = false;
                break;
            }
        }
        if all_match {
            scored.push((item, total));
        }
    }

    // Stable sort keeps the input order among equal scores, as the original's sort does.
    scored.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    scored.into_iter().map(|(item, _)| item).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_matches_everything() {
        assert_eq!(fuzzy_match("", "anything"), FuzzyMatch::matched(0.0));
    }

    #[test]
    fn characters_must_appear_in_order() {
        assert!(fuzzy_match("abc", "aXbXc").matches);
        assert!(!fuzzy_match("cba", "abc").matches);
        assert!(!fuzzy_match("abcd", "abc").matches);
    }

    #[test]
    fn exact_match_is_strongly_preferred() {
        let exact = fuzzy_match("file", "file");
        let partial = fuzzy_match("file", "a file name");
        assert!(exact.score < partial.score);
    }

    #[test]
    fn consecutive_matches_beat_scattered_ones() {
        let consecutive = fuzzy_match("abc", "abcxxxx");
        let scattered = fuzzy_match("abc", "axbxcxxx");
        assert!(consecutive.score < scattered.score);
    }

    #[test]
    fn swapped_letters_and_digits_still_match() {
        let direct = fuzzy_match("s1", "s1");
        let swapped = fuzzy_match("s1", "1s");
        assert!(swapped.matches);
        assert!(swapped.score > direct.score, "swapped form is penalised");
    }

    #[test]
    fn filter_requires_every_token() {
        let items = vec![
            "editor.ts".to_string(),
            "terminal.ts".to_string(),
            "editor-test.ts".to_string(),
        ];
        let result = fuzzy_filter(items, "editor ts", |item| item.clone());
        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|item| item.contains("editor")));
    }

    #[test]
    fn empty_filter_query_returns_input_order() {
        let items = vec!["b".to_string(), "a".to_string()];
        assert_eq!(
            fuzzy_filter(items, "   ", |item| item.clone()),
            vec!["b", "a"]
        );
    }
}
