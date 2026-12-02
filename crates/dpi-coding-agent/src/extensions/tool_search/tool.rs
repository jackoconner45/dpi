// Tool discovery: a BM25 ranker over tool metadata, ported from `extensions/tool-search/tool.ts`.
//
// A tool that is neither declared to the model nor reachable from codemode is invisible: the model
// cannot see it, and nothing tells it the tool exists. `tool_search` is the escape hatch. It ranks the
// tools that are *not* declared (`codemode` and `deferred` exposure), reports the matches, and loads
// them so the next model call declares them. Loading goes through the active tool set, so it is
// recorded in the transcript like any other tool change and survives `/tree`, resume and fork.
//
// The ranker is shared with codemode's `searchTools()`, which is why it is a value rather than a
// function: one ranker per script, one per tool call.
//
// ## Shape
//
// The original is `interface`s and a class. The port keeps the behaviour and states what a Rust caller
// sees instead:
//
//   * `ToolRanker` is a trait because the original says a hybrid ranker with embeddings can replace
//     BM25. [`Bm25Ranker`] is the only implementation, as upstream has only one.
//   * `Pick<ExtensionAPI, "getAllTools" | "getActiveTools" | "setActiveTools">` is
//     [`ToolSearchHost`]: the three session questions, as a trait, because the session is the only
//     object that can answer them. `getAllTools()` returns the session's `ToolInfo`, which carries only
//     a namespace *name*; a document wants the namespace's description and instructions too, so the
//     host reports [`ToolSearchToolInfo`] and [`ExtensionActionsHost`] adapts a session to it.
//   * `limit` is a JavaScript number in the original and is validated as one (`Number.isInteger`), so
//     the argument is read as a JSON number here, not as a `usize`.
//
// ## Documented deviations
//
//   * **Word segmentation.** `tokenize` runs `Intl.Segmenter` over text that is not plain ASCII. Rust
//     has no ICU, so the non-ASCII branch segments with `dpi_tui::word_navigation::word_segments`, which
//     the TUI crate wrote for exactly this reason (UAX #29 boundaries plus ICU's shared-script runs).
//     The ASCII fast path - the one every tool name and description in practice takes - is the
//     original's own `split(" ")` and is byte-identical.
//   * **`\p{L}\p{M}\p{N}`** is `char::is_alphanumeric() || is_combining_mark(c)`. `is_alphabetic` is
//     `\p{L}` plus the small `Other_Alphabetic` set, so the two can differ for a combining-style
//     letter that is not a mark; nothing in a tool name or schema description reaches that set.
//   * **The schema walk's cycle guard.** The original holds a `Set<unknown>` of subschema *objects*
//     reached through a `$ref`. A `JsonValue` here is cloned when a reference resolves, so identity is
//     gone; the guard becomes the set of `$ref` strings already followed, which stops the same cycle
//     because a local reference cycle can only repeat through the same reference text.
//   * **`normalizeName`'s non-ASCII characters.** `/[^a-z0-9_$]/g` without the `u` flag replaces one
//     UTF-16 code unit with `_`, so an astral character becomes two. Here one `char` becomes one `_`.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use dpi_agent::{AgentToolResult, ToolFailure};
use dpi_ai_core::{JsonObject, JsonValue, TextContent};
use dpi_codemode::resolve_schema_ref;
use dpi_tui::word_navigation::word_segments;
use unicode_normalization::UnicodeNormalization;

use crate::core::agent_session::tools::{ToolExposure, ToolInfo};
use crate::core::extensions::types::ExtensionActions;
use crate::core::tools::tool_definition_wrapper::{ExecutableTool, ToolExecuteFn, ToolInvocation};
use crate::extensions::tool_definition::{ToolDefinition, ToolNamespace, ToolReach};
use crate::typebox::{Schema, optional, required};

/// The name the model calls.
pub const TOOL_SEARCH_TOOL_NAME: &str = "tool_search";

/// How many tools a search returns when the call states no limit.
pub const DEFAULT_TOOL_SEARCH_LIMIT: usize = 8;

/// The `limit` description, which names the default in the tool's schema.
///
/// A literal because a schema description is `&'static str`; `a_limit_description_states_the_default`
/// keeps it equal to [`DEFAULT_TOOL_SEARCH_LIMIT`].
const LIMIT_DESCRIPTION: &str = "Maximum number of tools to return. Defaults to 8.";

/// A tool as the ranker sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolSearchDocument {
    /// The tool's name, which is what a match reports.
    pub name: String,
    /// Description, schema descriptions and property names.
    pub text: String,
    /// Name, description and instructions of the tool's namespace, or `""` without one.
    ///
    /// Always present: the original writes `namespace ? [...] : ""`, so an unnamespaced tool carries an
    /// empty string rather than an absent field, and the ranker tokenizes nothing from it.
    pub namespace_text: String,
}

/// One ranked tool.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolSearchMatch {
    /// The tool's name.
    pub name: String,
    /// The BM25 score. Ties keep document order.
    pub score: f64,
}

/// Ranks tools for a query.
pub trait ToolRanker: Send + Sync {
    /// The best `limit` matches for `query`, best first.
    fn rank(
        &self,
        query: &str,
        documents: &[ToolSearchDocument],
        limit: usize,
    ) -> Vec<ToolSearchMatch>;
}

/// The English words a query or a document's text does not count.
///
/// Both sides drop them, so a query `the screenshot of a window` weighs only the three content words.
const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "is", "it", "of", "on",
    "or", "that", "the", "this", "to", "with",
];

/// The words of `text`: identifier boundaries split, lowercase, stop words dropped, plural stems
/// reduced to their singular.
#[must_use]
pub fn tokenize(text: &str) -> Vec<String> {
    let normalized = clean_for_words(text);
    // The segmenter costs about 15 times a split. Plain ASCII splits into the same words at spaces, so
    // only other text, such as Chinese written without spaces, goes through it.
    let words: Vec<String> = if normalized.chars().all(|character| {
        character.is_ascii_lowercase() || character.is_ascii_digit() || character == ' '
    }) {
        normalized.split(' ').map(str::to_owned).collect()
    } else {
        word_segments(&normalized)
            .into_iter()
            .map(|segment| {
                if segment.is_word_like {
                    segment.text
                } else {
                    String::new()
                }
            })
            .collect()
    };
    words
        .into_iter()
        .filter(|word| !word.is_empty() && !STOP_WORDS.contains(&word.as_str()))
        .map(|word| {
            if word
                .chars()
                .all(|character| character.is_ascii_lowercase() || character.is_ascii_digit())
            {
                stem(&word)
            } else {
                word
            }
        })
        .collect()
}

/// Splits camelCase, applies the two case boundaries and drops everything that is not a word character.
///
/// The order is the original's: boundaries are inserted on the cased text, then lowercased, then
/// non-word runs collapse to one space.
fn clean_for_words(text: &str) -> String {
    let nfc: String = text.nfc().collect();
    let lower_before_upper = split_before_upper_after_lower(&nfc);
    let acronym_end = split_acronym_end(&lower_before_upper);
    let lowered = acronym_end.to_lowercase();
    let mut out = String::with_capacity(lowered.len());
    let mut in_gap = false;
    for character in lowered.chars() {
        if character.is_alphanumeric() || unicode_normalization::char::is_combining_mark(character)
        {
            out.push(character);
            in_gap = false;
        } else if !in_gap {
            out.push(' ');
            in_gap = true;
        }
    }
    out
}

/// `/([a-z0-9])([A-Z])/g`: a space before an uppercase letter that follows a lowercase letter or digit.
fn split_before_upper_after_lower(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut previous: Option<char> = None;
    for character in text.chars() {
        if character.is_ascii_uppercase()
            && previous
                .is_some_and(|previous| previous.is_ascii_lowercase() || previous.is_ascii_digit())
        {
            out.push(' ');
        }
        out.push(character);
        previous = Some(character);
    }
    out
}

/// `/([A-Z]+)([A-Z][a-z])/g`: a space inside an uppercase run whose last letter starts a word.
fn split_acronym_end(text: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (index, character) in characters.iter().enumerate() {
        if *character == '_' {
            out.push(*character);
            continue;
        }
        let starts_lowered_word = characters
            .get(index + 1)
            .is_some_and(char::is_ascii_lowercase);
        let follows_upper = index > 0 && characters[index - 1].is_ascii_uppercase();
        if character.is_ascii_uppercase() && starts_lowered_word && follows_upper {
            out.push(' ');
        }
        out.push(*character);
    }
    out
}

/// The naive singular form: `issues` matches `issue`, `searches` matches `search`.
///
/// Applied only to a lowercase ASCII word, which is why the length and suffix tests can work on chars.
fn stem(term: &str) -> String {
    let length = term.chars().count();
    if length > 4 && term.ends_with("ies") {
        return format!("{}y", &term[..length - 3]);
    }
    if length > 4
        && ["ches", "shes", "sses", "xes", "zes"]
            .iter()
            .any(|suffix| term.ends_with(suffix))
    {
        return term[..length - 2].to_owned();
    }
    if length > 3 && term.ends_with('s') && !term.ends_with("ss") {
        return term[..length - 1].to_owned();
    }
    term.to_owned()
}

/// The schema's descriptions and property names, recursively, following local `$ref`s.
///
/// `seen` holds the `$ref` strings already followed, so a recursive definition is read once and a
/// definition no property references is never read at all.
///
/// `root_refs` is the same schema as `dpi-codemode`'s `resolve_schema_ref` reads it, because those
/// declarations render from a `serde_json::Value`. A resolved subtree's own property names therefore
/// arrive in sorted order rather than in declaration order, which reorders text only inside a `$ref`
/// target; the walk of the root itself stays insertion-ordered.
fn schema_text(
    schema: &JsonValue,
    root_refs: &serde_json::Value,
    parts: &mut Vec<String>,
    seen: &mut BTreeSet<String>,
) {
    let Some(object) = schema.as_object() else {
        return;
    };
    if let Some(reference) = object.get("$ref").and_then(JsonValue::as_str) {
        if !seen.contains(reference) {
            seen.insert(reference.to_owned());
            if let Some(target) = resolve_schema_ref(reference, root_refs) {
                schema_text(&JsonValue::from(target), root_refs, parts, seen);
            }
        }
    }
    if let Some(description) = object.get("description").and_then(JsonValue::as_str) {
        parts.push(description.to_owned());
    }
    if let Some(properties) = object.get("properties").and_then(JsonValue::as_object) {
        for (name, property) in properties.iter() {
            parts.push(name.to_owned());
            schema_text(property, root_refs, parts, seen);
        }
    }
    if let Some(items) = object.get("items") {
        schema_text(items, root_refs, parts, seen);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(variants) = object.get(key).and_then(JsonValue::as_array) {
            for variant in variants {
                schema_text(variant, root_refs, parts, seen);
            }
        }
    }
}

/// The search text of a tool: its description, then the schema's descriptions and property names, and
/// separately the namespace's name, description and instructions.
#[must_use]
pub fn create_tool_search_document(
    name: &str,
    description: &str,
    parameters: &JsonObject,
    namespace: Option<&ToolNamespace>,
) -> ToolSearchDocument {
    let root = JsonValue::Object(parameters.clone());
    let root_refs = serde_json::Value::from(root.clone());
    let mut parts = vec![description.to_owned()];
    schema_text(&root, &root_refs, &mut parts, &mut BTreeSet::new());
    let text = parts
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    ToolSearchDocument {
        name: name.to_owned(),
        text,
        namespace_text: namespace.map_or_else(String::new, |namespace| {
            format!(
                "{} {} {}",
                namespace.name,
                namespace.description.as_deref().unwrap_or(""),
                namespace.instructions.as_deref().unwrap_or("")
            )
        }),
    }
}

/// Lowercase, with characters that are invalid in a script identifier as `_`, so `dev-radius` matches
/// `dev_radius`.
fn normalize_name(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .chars()
        .map(|character| {
            if character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || character == '_'
                || character == '$'
            {
                character
            } else {
                '_'
            }
        })
        .collect()
}

/// Whether the whole query is the tool's name: its full name, or its local name, so `thread_read` and
/// `app__thread_read` both name `mcp__app__thread_read`. `suffix` is `__<query>`.
fn is_exact_name_query(normalized_name: &str, query: &str, suffix: &str) -> bool {
    normalized_name == query || normalized_name.ends_with(suffix)
}

/// A query term in the name counts this many times its IDF.
///
/// The text part of a term is at most `k1 + 1` (2.2) times its IDF and about 1 for a single mention, so
/// a name match beats any number of mentions in the description.
const NAME_WEIGHT: f64 = 3.0;

/// A query term in the namespace name, description or instructions counts this many times its IDF.
///
/// Every tool of a server shares them, so they help find the server but not the tool in it.
const NAMESPACE_WEIGHT: f64 = 0.5;

/// A document split into the fields the ranker weighs differently.
struct IndexedDocument {
    name: String,
    /// The name as [`normalize_name`] writes it, which the exact-query test compares.
    normalized_name: String,
    /// Terms of the name, for example `mcp`, `app`, `thread`, `read`.
    name_terms: BTreeSet<String>,
    /// Terms of the last `__` segment of the name, the part models say.
    local_name_terms: Vec<String>,
    text_counts: BTreeMap<String, usize>,
    text_length: usize,
    namespace_terms: BTreeSet<String>,
}

/// Splits a document into the fields [`Bm25Ranker`] weighs.
fn index_document(document: &ToolSearchDocument) -> IndexedDocument {
    let mut text_counts: BTreeMap<String, usize> = BTreeMap::new();
    for term in tokenize(&document.text) {
        *text_counts.entry(term).or_insert(0) += 1;
    }
    let text_length = text_counts.values().sum();
    let segments: Vec<&str> = document.name.split("__").collect();
    let local = segments.last().copied().unwrap_or_default();
    IndexedDocument {
        name: document.name.clone(),
        normalized_name: normalize_name(&document.name),
        name_terms: tokenize(&document.name).into_iter().collect(),
        local_name_terms: unique(tokenize(local)),
        text_counts,
        text_length,
        namespace_terms: tokenize(&document.namespace_text).into_iter().collect(),
    }
}

/// The terms in first-seen order, which is what `[...new Set(...)]` produces.
fn unique(terms: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    terms
        .into_iter()
        .filter(|term| seen.insert(term.clone()))
        .collect()
}

/// The Okapi BM25 parameters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bm25Options {
    /// Term-frequency saturation. Default 1.2.
    pub k1: f64,
    /// Length normalisation. Default 0.75.
    pub b: f64,
}

impl Default for Bm25Options {
    fn default() -> Self {
        Self { k1: 1.2, b: 0.75 }
    }
}

/// Okapi BM25 over the description, with the name and the namespace as separate fields.
///
/// The ranking rules, in the order the sort applies them:
///
///   * a query that is exactly a tool's name ranks that tool first, before coverage;
///   * a tool that matches more of the query's terms, in any field, ranks above one that matches fewer;
///   * a query term in the name scores more than any number of mentions in the description, and a tool
///     whose whole local name is in the query gets a bonus worth one more match of every query term;
///   * the description alone is length-normalised, so a long name or long namespace instructions do not
///     lower a tool's score. Ties keep document order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bm25Ranker {
    options: Bm25Options,
}

impl Bm25Ranker {
    /// A ranker with explicit parameters.
    #[must_use]
    pub fn new(options: Bm25Options) -> Self {
        Self { options }
    }

    /// A ranker with the original's parameters, which is what every caller uses.
    #[must_use]
    pub fn with_defaults() -> Self {
        Self::new(Bm25Options::default())
    }
}

impl ToolRanker for Bm25Ranker {
    fn rank(
        &self,
        query: &str,
        documents: &[ToolSearchDocument],
        limit: usize,
    ) -> Vec<ToolSearchMatch> {
        let query_terms = unique(tokenize(query));
        if query_terms.is_empty() || documents.is_empty() || limit == 0 {
            return Vec::new();
        }
        let k1 = self.options.k1;
        let b = self.options.b;
        let indexed: Vec<IndexedDocument> = documents.iter().map(index_document).collect();
        let average_length = {
            let total: usize = indexed.iter().map(|document| document.text_length).sum();
            let average = total as f64 / indexed.len() as f64;
            if average == 0.0 { 1.0 } else { average }
        };
        let idf: Vec<(String, f64)> = query_terms
            .iter()
            .map(|term| {
                let frequency = indexed
                    .iter()
                    .filter(|document| {
                        document.name_terms.contains(term)
                            || document.text_counts.contains_key(term)
                            || document.namespace_terms.contains(term)
                    })
                    .count() as f64;
                let documents = indexed.len() as f64;
                (
                    term.clone(),
                    (1.0 + (documents - frequency + 0.5) / (frequency + 0.5)).ln(),
                )
            })
            .collect();
        let full_name_bonus: f64 = idf.iter().map(|(_, value)| value).sum();
        let exact_query = normalize_name(query);
        let exact_suffix = format!("__{exact_query}");
        let mut matches: Vec<(ToolSearchMatch, usize, bool)> = Vec::new();
        for document in &indexed {
            let norm = k1 * (1.0 - b + (b * document.text_length as f64) / average_length);
            let mut score = 0.0;
            let mut covered = 0usize;
            for (term, term_idf) in &idf {
                let count = document.text_counts.get(term).copied().unwrap_or(0) as f64;
                let weight = if document.name_terms.contains(term) {
                    NAME_WEIGHT
                } else {
                    0.0
                } + if document.namespace_terms.contains(term) {
                    NAMESPACE_WEIGHT
                } else {
                    0.0
                } + (count * (k1 + 1.0)) / (count + norm);
                if weight > 0.0 {
                    covered += 1;
                }
                score += term_idf * weight;
            }
            if score == 0.0 {
                continue;
            }
            // A tool whose whole local name is in the query gets one more match of every query term.
            if !document.local_name_terms.is_empty()
                && document
                    .local_name_terms
                    .iter()
                    .all(|term| query_terms.contains(term))
            {
                score += full_name_bonus;
            }
            matches.push((
                ToolSearchMatch {
                    name: document.name.clone(),
                    score,
                },
                covered,
                is_exact_name_query(&document.normalized_name, &exact_query, &exact_suffix),
            ));
        }
        // Stable, so equal scores keep document order, as the original's `Array.prototype.sort` does.
        matches.sort_by(
            |(left, left_covered, left_exact), (right, right_covered, right_exact)| {
                right_exact
                    .cmp(left_exact)
                    .then_with(|| right_covered.cmp(left_covered))
                    .then_with(|| {
                        right
                            .score
                            .partial_cmp(&left.score)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            },
        );
        matches
            .into_iter()
            .take(limit)
            .map(|(matched, _, _)| matched)
            .collect()
    }
}

/// The tool's arguments.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolSearchInput {
    /// What to search for.
    pub query: String,
    /// How many tools to load, defaulting to [`DEFAULT_TOOL_SEARCH_LIMIT`].
    pub limit: Option<f64>,
}

/// The result's details, which the transcript records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolSearchToolDetails {
    /// The tools this call loaded.
    pub loaded: Vec<String>,
}

/// A tool as the search sees it: the session's `ToolInfo`, plus the namespace a document needs.
///
/// The original's `getAllTools()` returns `ToolInfo`, whose `namespace` is a whole `ToolNamespace`. The
/// session's ported `ToolInfo` carries only the namespace *name*; a host that has more reports it here,
/// and [`ExtensionActionsHost`] reports what the session has.
#[derive(Clone, Debug)]
pub struct ToolSearchToolInfo {
    /// The tool's name.
    pub name: String,
    /// What it does.
    pub description: String,
    /// Its argument schema.
    pub parameters: JsonObject,
    /// How the model reaches it, as the session's registry reports it (`ToolInfo.exposure`).
    pub exposure: ToolExposure,
    /// The group it belongs to.
    pub namespace: Option<ToolNamespace>,
}

/// The session questions a search needs.
pub trait ToolSearchHost: Send + Sync {
    /// Every registered tool, in registration order.
    fn all_tools(&self) -> Vec<ToolSearchToolInfo>;
    /// The names of the active tools, which are the ones already declared.
    fn active_tools(&self) -> Vec<String>;
    /// Replaces the active tool set by name.
    fn set_active_tools(&self, names: Vec<String>);
}

/// A [`ToolSearchHost`] over a session's [`ExtensionActions`].
///
/// The namespace arrives as a name only, because that is what the session records; a document built
/// through this adapter therefore ranks on the namespace name and not on its instructions.
pub struct ExtensionActionsHost {
    actions: Arc<dyn ExtensionActions>,
}

impl ExtensionActionsHost {
    /// The host an `ExtensionAPI`-shaped session provides, which is what `{ tools: dpi }` is upstream.
    #[must_use]
    pub fn new(actions: Arc<dyn ExtensionActions>) -> Self {
        Self { actions }
    }
}

impl ToolSearchHost for ExtensionActionsHost {
    fn all_tools(&self) -> Vec<ToolSearchToolInfo> {
        self.actions
            .get_all_tools()
            .into_iter()
            .map(|info: ToolInfo| ToolSearchToolInfo {
                name: info.name,
                description: info.description,
                parameters: info.parameters,
                exposure: info.exposure,
                namespace: info.namespace.map(|name| ToolNamespace {
                    name,
                    ..ToolNamespace::default()
                }),
            })
            .collect()
    }

    fn active_tools(&self) -> Vec<String> {
        self.actions.get_active_tools()
    }

    fn set_active_tools(&self, names: Vec<String>) {
        self.actions.set_active_tools(&names);
    }
}

/// Whether `tool_search` can load a tool with this exposure.
fn is_searchable(exposure: ToolExposure) -> bool {
    matches!(exposure, ToolExposure::Codemode | ToolExposure::Deferred)
}

/// Ranks the searchable tools that are not active yet and activates the matches.
///
/// Activation is recorded in the transcript like any tool change, so a search survives `/tree`.
fn search_and_load(host: &dyn ToolSearchHost, query: &str, limit: usize) -> Vec<(String, String)> {
    let active = host.active_tools();
    let candidates: Vec<ToolSearchToolInfo> = host
        .all_tools()
        .into_iter()
        .filter(|tool| {
            is_searchable(tool.exposure) && !active.iter().any(|name| name == &tool.name)
        })
        .collect();
    let documents: Vec<ToolSearchDocument> = candidates
        .iter()
        .map(|tool| {
            create_tool_search_document(
                &tool.name,
                &tool.description,
                &tool.parameters,
                tool.namespace.as_ref(),
            )
        })
        .collect();
    let matches = Bm25Ranker::with_defaults().rank(query, &documents, limit);
    if matches.is_empty() {
        return Vec::new();
    }
    let mut next = active;
    next.extend(matches.iter().map(|matched| matched.name.clone()));
    host.set_active_tools(next);
    matches
        .into_iter()
        .map(|matched| {
            let description = candidates
                .iter()
                .find(|tool| tool.name == matched.name)
                .map(|tool| tool.description.clone())
                .unwrap_or_default();
            (matched.name, description)
        })
        .collect()
}

/// The `tool_search` description.
///
/// It does not list the searchable tools or their namespaces, so it stays the same while tools are
/// registered, for example when MCP servers connect.
pub const TOOL_SEARCH_DESCRIPTION: &str = "# Tool discovery\n\nSearches over deferred tool metadata with BM25 and exposes matching tools for the next model call.\n\nSome of the tools, such as tools of MCP servers, may not have been provided to you upfront, and you should use this tool (`tool_search`) to search for the required tools. For MCP tool discovery, always use `tool_search`.";

/// What `create_tool_search_tool_definition` is given.
#[derive(Clone, Default)]
pub struct ToolSearchToolOptions {
    /// The session's tools.
    ///
    /// Without it the tool finds nothing, which is the original's `options.tools ? ... : []`: a tool
    /// built outside a session has no tool set to search.
    pub tools: Option<Arc<dyn ToolSearchHost>>,
}

/// The `tool_search` tool.
#[must_use]
pub fn create_tool_search_tool_definition(options: ToolSearchToolOptions) -> ExecutableTool {
    let parameters = Schema::object(vec![
        required(
            "query",
            Schema::string().described("Search query for deferred tools."),
        ),
        optional("limit", Schema::number().described(LIMIT_DESCRIPTION)),
    ]);
    let definition = ToolDefinition {
        name: TOOL_SEARCH_TOOL_NAME.to_owned(),
        label: TOOL_SEARCH_TOOL_NAME.to_owned(),
        description: TOOL_SEARCH_DESCRIPTION.to_owned(),
        prompt_snippet: Some(
            "Search for tools that are not loaded yet and load the matches".to_owned(),
        ),
        parameters,
        // Searching is not something scripts need; it changes what the model sees.
        exposure: crate::extensions::tool_definition::ToolExposure::ModelOnly,
        // A query can match any tool that is not declared yet.
        reaches_tools: Some(Arc::new(|_input: &JsonObject| ToolReach::All)),
        ..ToolDefinition::new(
            TOOL_SEARCH_TOOL_NAME,
            TOOL_SEARCH_DESCRIPTION,
            Schema::object(Vec::new()),
        )
    };
    let execute: ToolExecuteFn = Arc::new(move |invocation: ToolInvocation| {
        let tools = options.tools.clone();
        Box::pin(async move { execute_search(tools.as_deref(), invocation).await })
            as Pin<Box<dyn Future<Output = Result<AgentToolResult, ToolFailure>> + Send>>
    });
    ExecutableTool::new(definition, execute)
}

/// The tool body: validate, search, load, and report what was loaded.
async fn execute_search(
    host: Option<&dyn ToolSearchHost>,
    invocation: ToolInvocation,
) -> Result<AgentToolResult, ToolFailure> {
    let input = read_input(&invocation.arguments);
    if input.query.trim().is_empty() {
        return Err(ToolFailure::new("query must not be empty"));
    }
    let limit = match input.limit {
        None => DEFAULT_TOOL_SEARCH_LIMIT,
        Some(limit) if limit.is_finite() && limit.fract() == 0.0 && limit > 0.0 => limit as usize,
        Some(_) => return Err(ToolFailure::new("limit must be a positive integer")),
    };
    let loaded = host
        .map(|host| search_and_load(host, &input.query, limit))
        .unwrap_or_default();
    let text = if loaded.is_empty() {
        "No matching tools found.".to_owned()
    } else {
        let names = loaded
            .iter()
            .map(|(name, description)| format!("- {name}: {}", first_line(description.trim())))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "Loaded {} tool{}. They are available from your next call:\n{names}",
            loaded.len(),
            if loaded.len() == 1 { "" } else { "s" }
        )
    };
    let details = ToolSearchToolDetails {
        loaded: loaded.into_iter().map(|(name, _)| name).collect(),
    };
    let mut object = JsonObject::default();
    object.insert(
        "loaded",
        JsonValue::Array(
            details
                .loaded
                .iter()
                .map(|name| JsonValue::String(name.clone()))
                .collect(),
        ),
    );
    Ok(AgentToolResult {
        content: vec![TextContent::new(text).into()],
        details: Some(JsonValue::Object(object)),
        ..AgentToolResult::default()
    })
}

/// The first line of a description, which is the one a loaded-tools list shows.
///
/// `split(/\r?\n/)[0]`: a `\r` is only a separator when a `\n` follows it, so a lone `\r` stays.
fn first_line(text: &str) -> &str {
    match text.find('\n') {
        Some(index) => text[..index].strip_suffix('\r').unwrap_or(&text[..index]),
        None => text,
    }
}

/// The validated arguments, as the values the body reads.
///
/// The schema guarantees `query` is a string; a call that arrives without one is a query of nothing,
/// which the empty-query check refuses with the original's message.
fn read_input(arguments: &JsonValue) -> ToolSearchInput {
    ToolSearchInput {
        query: arguments
            .get("query")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned(),
        limit: arguments.get("limit").and_then(|limit| match limit {
            JsonValue::Number(number) => Some(number.get()),
            _ => None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(name: &str, text: &str) -> ToolSearchDocument {
        ToolSearchDocument {
            name: name.to_owned(),
            text: text.to_owned(),
            namespace_text: String::new(),
        }
    }

    #[test]
    fn a_limit_description_states_the_default() {
        assert_eq!(
            LIMIT_DESCRIPTION,
            format!("Maximum number of tools to return. Defaults to {DEFAULT_TOOL_SEARCH_LIMIT}.")
        );
    }

    #[test]
    fn tokenize_drops_stop_words_and_underscores() {
        assert_eq!(
            tokenize("Reads the Thread_Reads of an app"),
            ["read", "thread", "read", "app"]
        );
        assert_eq!(tokenize("issue"), ["issue"]);
        assert_eq!(tokenize("issues"), ["issue"]);
        assert_eq!(tokenize("searches"), ["search"]);
    }

    #[test]
    fn tokenize_applies_the_two_case_boundaries() {
        assert_eq!(tokenize("HTTPServer"), ["http", "server"]);
        assert_eq!(tokenize("readFileSync"), ["read", "file", "sync"]);
    }

    #[test]
    fn an_empty_query_ranks_nothing() {
        let ranker = Bm25Ranker::with_defaults();
        assert!(ranker.rank("the of", &[document("a", "b")], 8).is_empty());
        assert!(ranker.rank("read", &[], 8).is_empty());
        assert!(ranker.rank("read", &[document("a", "read")], 0).is_empty());
    }

    #[test]
    fn a_name_match_beats_a_description_mention() {
        let ranker = Bm25Ranker::with_defaults();
        let documents = [
            document("store", "a description that mentions read in passing"),
            document("read", "something else entirely"),
        ];
        let matches = ranker.rank("read", &documents, 8);
        assert_eq!(matches[0].name, "read");
    }

    #[test]
    fn an_exact_name_query_ranks_first_before_coverage() {
        let ranker = Bm25Ranker::with_defaults();
        let documents = [
            document("store", "read and write and read"),
            document("mcp__docs__read", "other words"),
        ];
        let matches = ranker.rank("read", &documents, 8);
        assert_eq!(matches[0].name, "mcp__docs__read");
    }
}
