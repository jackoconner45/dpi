// Search parsing, scoring, and sorting for the session selector, ported from
// `modes/interactive/components/session-selector-search.ts`.

use std::cmp::Ordering;

use dpi_tui::fuzzy::fuzzy_match;
use regex_lite::{Regex, RegexBuilder};

use crate::session_manager::SessionInfo;

const TIER_NAME: f64 = 0.0;
const TIER_TEXT: f64 = 1.0;
const TIER_FUZZY: f64 = 2.0;
const TIER_WEIGHT: f64 = 1_000_000.0;

/// Session list sort order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortMode {
    #[default]
    Threaded,
    Recent,
    Relevance,
}

/// Filter controlling whether unnamed sessions are shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NameFilter {
    #[default]
    All,
    Named,
}

/// One parsed search token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchToken {
    Fuzzy(String),
    Phrase(String),
}

/// Parsed mode for a session search query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchQueryMode {
    Tokens,
    Regex,
}

/// Result of parsing a user query string.
#[derive(Clone, Debug)]
pub struct ParsedSearchQuery {
    pub mode: SearchQueryMode,
    pub tokens: Vec<SearchToken>,
    pub regex: Option<Regex>,
    pub error: Option<String>,
}

/// Match outcome and score (lower is better).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MatchResult {
    pub matches: bool,
    pub score: f64,
}

fn normalize_whitespace_lower(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn tier_score(tier: f64, score: f64) -> f64 {
    tier * TIER_WEIGHT + score
}

fn match_literal_token(session: &SessionInfo, lower_value: &str) -> Option<f64> {
    let name = session
        .name
        .as_deref()
        .map(str::to_lowercase)
        .unwrap_or_default();
    if name.contains(lower_value) {
        return Some(tier_score(TIER_NAME, fuzzy_match(lower_value, &name).score));
    }
    if session.id.to_lowercase().contains(lower_value)
        || session
            .all_messages_text
            .to_lowercase()
            .contains(lower_value)
        || session.cwd.to_lowercase().contains(lower_value)
    {
        return Some(tier_score(TIER_TEXT, 0.0));
    }
    None
}

fn match_fuzzy_token(session: &SessionInfo, value: &str) -> Option<f64> {
    if let Some(literal) = match_literal_token(session, &value.to_lowercase()) {
        return Some(literal);
    }
    let name = session.name.as_deref().unwrap_or("");
    let mut best: Option<f64> = None;
    for field in [name, session.cwd.as_str()] {
        let m = fuzzy_match(value, field);
        if m.matches && best.is_none_or(|cur| m.score < cur) {
            best = Some(m.score);
        }
    }
    best.map(|score| tier_score(TIER_FUZZY, score))
}

fn match_phrase_token(session: &SessionInfo, phrase_lower: &str) -> Option<f64> {
    let name = session
        .name
        .as_deref()
        .map(normalize_whitespace_lower)
        .unwrap_or_default();
    if name.contains(phrase_lower) {
        return Some(tier_score(
            TIER_NAME,
            fuzzy_match(phrase_lower, &name).score,
        ));
    }
    if session.id.to_lowercase().contains(phrase_lower)
        || normalize_whitespace_lower(&session.all_messages_text).contains(phrase_lower)
        || normalize_whitespace_lower(&session.cwd).contains(phrase_lower)
    {
        return Some(tier_score(TIER_TEXT, 0.0));
    }
    None
}

fn match_regex(session: &SessionInfo, regex: &Regex) -> Option<f64> {
    if session
        .name
        .as_deref()
        .is_some_and(|name| regex.is_match(name))
    {
        return Some(tier_score(TIER_NAME, 0.0));
    }
    if regex.is_match(&session.id)
        || regex.is_match(&session.all_messages_text)
        || regex.is_match(&session.cwd)
    {
        return Some(tier_score(TIER_TEXT, 0.0));
    }
    None
}

/// Returns whether a session has a non-empty user-assigned display name.
#[must_use]
pub fn has_session_name(session: &SessionInfo) -> bool {
    session
        .name
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
}

fn matches_name_filter(session: &SessionInfo, filter: NameFilter) -> bool {
    match filter {
        NameFilter::All => true,
        NameFilter::Named => has_session_name(session),
    }
}

/// Parses a session picker search string supporting `re:<pattern>` and quoted phrases.
#[must_use]
pub fn parse_search_query(query: &str) -> ParsedSearchQuery {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return ParsedSearchQuery {
            mode: SearchQueryMode::Tokens,
            tokens: Vec::new(),
            regex: None,
            error: None,
        };
    }

    if let Some(rest) = trimmed.strip_prefix("re:") {
        let pattern = rest.trim();
        if pattern.is_empty() {
            return ParsedSearchQuery {
                mode: SearchQueryMode::Regex,
                tokens: Vec::new(),
                regex: None,
                error: Some("Empty regex".to_owned()),
            };
        }
        return match RegexBuilder::new(pattern).case_insensitive(true).build() {
            Ok(regex) => ParsedSearchQuery {
                mode: SearchQueryMode::Regex,
                tokens: Vec::new(),
                regex: Some(regex),
                error: None,
            },
            Err(err) => ParsedSearchQuery {
                mode: SearchQueryMode::Regex,
                tokens: Vec::new(),
                regex: None,
                error: Some(err.to_string()),
            },
        };
    }

    let mut tokens = Vec::new();
    let mut buf = String::new();
    let mut in_quote = false;

    let flush = |tokens: &mut Vec<SearchToken>, buf: &mut String, phrase: bool| {
        let v = buf.trim().to_owned();
        buf.clear();
        if v.is_empty() {
            return;
        }
        if phrase {
            tokens.push(SearchToken::Phrase(v));
        } else {
            tokens.push(SearchToken::Fuzzy(v));
        }
    };

    for ch in trimmed.chars() {
        if ch == '"' {
            flush(&mut tokens, &mut buf, in_quote);
            in_quote = !in_quote;
            continue;
        }
        if !in_quote && ch.is_whitespace() {
            flush(&mut tokens, &mut buf, false);
            continue;
        }
        buf.push(ch);
    }

    if in_quote {
        return ParsedSearchQuery {
            mode: SearchQueryMode::Tokens,
            tokens: trimmed
                .split_whitespace()
                .map(|t| SearchToken::Fuzzy(t.to_owned()))
                .collect(),
            regex: None,
            error: None,
        };
    }

    flush(&mut tokens, &mut buf, false);
    ParsedSearchQuery {
        mode: SearchQueryMode::Tokens,
        tokens,
        regex: None,
        error: None,
    }
}

/// Evaluates whether `session` matches `parsed` and returns its composite rank score.
#[must_use]
pub fn match_session(session: &SessionInfo, parsed: &ParsedSearchQuery) -> MatchResult {
    if parsed.mode == SearchQueryMode::Regex {
        let Some(regex) = &parsed.regex else {
            return MatchResult {
                matches: false,
                score: 0.0,
            };
        };
        return match match_regex(session, regex) {
            Some(score) => MatchResult {
                matches: true,
                score,
            },
            None => MatchResult {
                matches: false,
                score: 0.0,
            },
        };
    }

    let mut total_score = 0.0;
    for token in &parsed.tokens {
        let score = match token {
            SearchToken::Phrase(raw) => {
                let phrase = normalize_whitespace_lower(raw);
                if phrase.is_empty() {
                    continue;
                }
                match_phrase_token(session, &phrase)
            }
            SearchToken::Fuzzy(raw) => match_fuzzy_token(session, raw),
        };
        let Some(score) = score else {
            return MatchResult {
                matches: false,
                score: 0.0,
            };
        };
        total_score += score;
    }

    MatchResult {
        matches: true,
        score: total_score,
    }
}

/// Filters and sorts sessions by name filter, query, and sort mode.
#[must_use]
pub fn filter_and_sort_sessions(
    sessions: &[SessionInfo],
    query: &str,
    sort_mode: SortMode,
    name_filter: NameFilter,
) -> Vec<SessionInfo> {
    let name_filtered: Vec<SessionInfo> = if name_filter == NameFilter::All {
        sessions.to_vec()
    } else {
        sessions
            .iter()
            .filter(|s| matches_name_filter(s, name_filter))
            .cloned()
            .collect()
    };

    if query.trim().is_empty() {
        return name_filtered;
    }

    let parsed = parse_search_query(query);
    if parsed.error.is_some() {
        return Vec::new();
    }

    if sort_mode == SortMode::Recent {
        return name_filtered
            .into_iter()
            .filter(|s| match_session(s, &parsed).matches)
            .collect();
    }

    let mut scored: Vec<(SessionInfo, f64)> = name_filtered
        .into_iter()
        .filter_map(|s| {
            let res = match_session(&s, &parsed);
            res.matches.then_some((s, res.score))
        })
        .collect();

    scored.sort_by(|(a_sess, a_score), (b_sess, b_score)| {
        a_score
            .partial_cmp(b_score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| {
                b_sess
                    .modified_ms
                    .partial_cmp(&a_sess.modified_ms)
                    .unwrap_or(Ordering::Equal)
            })
    });

    scored.into_iter().map(|(s, _)| s).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(
        id: &str,
        name: Option<&str>,
        cwd: &str,
        text: &str,
        modified_ms: f64,
    ) -> SessionInfo {
        SessionInfo {
            path: format!("/tmp/{id}.jsonl"),
            id: id.to_owned(),
            cwd: cwd.to_owned(),
            name: name.map(str::to_owned),
            parent_session_path: None,
            created: "2026-01-01T00:00:00Z".to_owned(),
            modified_ms,
            message_count: 1,
            first_message: text.to_owned(),
            all_messages_text: text.to_owned(),
        }
    }

    #[test]
    fn parses_quoted_phrases_and_regex_queries() {
        let parsed = parse_search_query(r#"alpha "exact phrase" beta"#);
        assert_eq!(parsed.mode, SearchQueryMode::Tokens);
        assert_eq!(
            parsed.tokens,
            vec![
                SearchToken::Fuzzy("alpha".to_owned()),
                SearchToken::Phrase("exact phrase".to_owned()),
                SearchToken::Fuzzy("beta".to_owned()),
            ]
        );

        let unclosed = parse_search_query(r#""unclosed query"#);
        assert_eq!(
            unclosed.tokens,
            vec![
                SearchToken::Fuzzy("\"unclosed".to_owned()),
                SearchToken::Fuzzy("query".to_owned()),
            ]
        );

        let regex = parse_search_query("re:fix-\\d+");
        assert_eq!(regex.mode, SearchQueryMode::Regex);
        assert!(regex.error.is_none());
        assert!(regex.regex.is_some());

        let bad_regex = parse_search_query("re:[");
        assert!(bad_regex.error.is_some());
    }

    #[test]
    fn relevance_sort_ranks_name_hits_above_message_hits() {
        let msg_hit = session(
            "s1",
            Some("unrelated"),
            "/repo",
            "oauth refresh token",
            200.0,
        );
        let name_hit = session("s2", Some("oauth token work"), "/repo", "notes", 100.0);
        let ranked = filter_and_sort_sessions(
            &[msg_hit, name_hit],
            "oauth",
            SortMode::Relevance,
            NameFilter::All,
        );
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].id, "s2");
    }
}
