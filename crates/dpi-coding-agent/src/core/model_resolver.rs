// `core/model-resolver.ts`: which model a reference names, and which one a session starts on.
//
// A model reference is `id`, `provider/id`, both with an optional `:<thinking>` suffix, and every
// resolution is over a *pool* of candidates rather than the first catalog hit. That is the module's
// central decision: candidates are collected before a provider is chosen, so catalog order never decides
// between two providers that offer the same id - the result is `ambiguous` and the caller is told to
// qualify it. Three rules follow from that and each has a case in the oracle:
//
//   1. **`provider/id` is a hint, not a parse.** The whole text may also be a model id on another
//      provider (a gateway id such as `zai/glm-5`), so the named provider's own literal id wins, then a
//      raw id match on that provider, and only then a fuzzy match inside it.
//   2. **A thinking suffix is tried last.** An id may contain a colon (`qwen/qwen3-coder:exacto`), so
//      `:<level>` is only split off when the whole text matched nothing. A suffix that is not a level is
//      kept as part of the id and fails, except under `lenient`, where it is dropped with a warning.
//   3. **Usability only breaks ties.** A unique match resolves even without credentials, which is what
//      lets `--api-key` set up a provider for the first time.
//
// ## The matcher
//
// `resolveModelScopeFromModels` matches globs with `minimatch` when the reference fails, and the
// workspace has no minimatch. [`glob_matches`] is the subset those patterns use - `*`, `?`, `[...]`,
// `{a,b}` and `**` as a whole segment - with minimatch's `nocase`, and it is local to this module
// because nothing else needs it. What it does not support (the extended operators `+(a|b)`, `@(a)`,
// `!(a)` and numeric brace ranges) is matched as a literal, so a pattern using one finds nothing
// rather than finding the wrong thing.
//
// ## The fuzzy order
//
// `bestFuzzyMatch` prefers an alias (`claude-sonnet-4-5`) over a dated version
// (`claude-sonnet-4-5-20250929`), then the latest by id under `localeCompare`. Node's collation is ICU
// root, which `dpi_tui::autocomplete::locale_compare` already reproduces, so the sort uses it rather
// than a byte order: `b` sorts after `B`, and `gpt-4` after `gpt-3.5`.

use dpi_ai_core::{Model, ModelThinkingLevel};

use crate::cli::args::thinking_level_name;

/// `defaultModelPerProvider`: the preferred model id per provider, in the table's order.
///
/// A slice rather than a map because the order is behaviour: [`find_initial_model`] walks it and takes
/// the first entry that is available, so this order - not the catalog's - decides between two
/// configured providers.
pub const DEFAULT_MODEL_PER_PROVIDER: [(&str, &str); 42] = crate::core::sdk::PREFERRED_DEFAULTS;

/// One model with the thinking level a `--models` entry asked for, `ScopedModel`.
#[derive(Clone, Debug, PartialEq)]
pub struct ScopedModel {
    /// The model.
    pub model: Model,
    /// The level the entry asked for, when it asked for one.
    pub thinking_level: Option<ModelThinkingLevel>,
}

/// What [`resolve_model_reference`] is told, `ModelReferenceRequest`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelReferenceRequest {
    /// The reference: `id`, `provider/id`, both optionally with `:<thinking>`.
    pub text: String,
    /// Only consider models from this provider.
    pub provider: Option<String>,
    /// How a trailing `:<suffix>` is treated.
    pub thinking_suffix: ThinkingSuffixPolicy,
    /// Match id and name substrings when no exact match exists.
    pub fuzzy: bool,
}

/// `ModelReferenceRequest["thinkingSuffix"]`: when a trailing `:suffix` is a thinking level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThinkingSuffixPolicy {
    /// The suffix stays part of the id.
    None,
    /// A valid level is parsed; any other suffix stays part of the id.
    Strict,
    /// Like `Strict`, but an invalid suffix is dropped with a warning.
    Lenient,
}

/// `ModelReferenceResult`: what a reference resolved to.
///
/// The resolved model is stored inline because callers read it by value; boxing it would save bytes
/// in one variant and cost an allocation in the common one.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum ModelReferenceResult {
    /// One model.
    Resolved {
        /// The model.
        model: Model,
        /// The level the reference asked for, when the caller should apply one.
        thinking_level: Option<ModelThinkingLevel>,
        /// A warning, such as an invalid thinking suffix that was dropped.
        warning: Option<String>,
    },
    /// Several models claim the reference and usability could not choose.
    Ambiguous {
        /// Every candidate, the named one first.
        candidates: Vec<Model>,
        /// How many of the *other* candidates the caller may use.
        usable_count: usize,
        /// The level the reference asked for.
        thinking_level: Option<ModelThinkingLevel>,
        /// A warning, as above.
        warning: Option<String>,
    },
    /// Nothing matched.
    NotFound {
        /// Set when a provider is explicit or named by a `provider/` prefix, for building a custom id.
        target: Option<ModelReferenceTarget>,
    },
}

/// `ModelReferenceTarget`: the provider and text a custom model id would be built from.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelReferenceTarget {
    /// The provider that would serve the id.
    pub provider: String,
    /// That provider's models, its anchor first.
    pub provider_models: Vec<Model>,
    /// The text after the provider prefix as typed, including any `:<suffix>`.
    pub model_text: String,
    /// `model_text` without a valid thinking suffix, unless the policy is `None`.
    pub model_id: String,
    /// The level the suffix named, when it named one.
    pub thinking_level: Option<ModelThinkingLevel>,
}

/// `resolveModelReference`: the model a reference names, over a candidate pool.
///
/// `usable` is consulted only to break a tie between providers, so a unique match resolves even when no
/// credential exists for it. `models` is every chat model a catalog offers.
#[must_use]
pub fn resolve_model_reference(
    request: &ModelReferenceRequest,
    models: &[Model],
    usable: &dyn Fn(&str) -> bool,
) -> ModelReferenceResult {
    let text = request.text.trim();
    if text.is_empty() {
        return ModelReferenceResult::NotFound { target: None };
    }
    let constraint = request.provider.as_deref().map(str::to_lowercase);
    let pool: Vec<Model> = match &constraint {
        Some(constraint) => models
            .iter()
            .filter(|model| model.provider.as_str().to_lowercase() == *constraint)
            .cloned()
            .collect(),
        None => models.to_vec(),
    };
    let result = resolve_text(text, request, &pool, usable);
    if !matches!(result, ModelReferenceResult::NotFound { .. }) {
        return result;
    }

    let split = split_provider_prefix(text, &pool);
    let anchor = match &constraint {
        Some(_) => pool.first().cloned(),
        None => split
            .as_ref()
            .and_then(|split| {
                pool.iter()
                    .find(|model| model.provider.as_str() == split.provider)
            })
            .cloned(),
    };
    let Some(anchor) = anchor else {
        return result;
    };
    let model_text = split
        .as_ref()
        .map(|split| split.model_text.clone())
        .unwrap_or_else(|| text.to_owned());
    let suffix = match request.thinking_suffix {
        ThinkingSuffixPolicy::None => None,
        _ => split_thinking_suffix(&model_text),
    };
    let mut provider_models = vec![anchor.clone()];
    provider_models.extend(
        pool.iter()
            .filter(|model| model.provider == anchor.provider && model.id != anchor.id)
            .cloned(),
    );
    ModelReferenceResult::NotFound {
        target: Some(ModelReferenceTarget {
            provider: anchor.provider.as_str().to_owned(),
            provider_models,
            model_id: suffix
                .as_ref()
                .map(|suffix| suffix.base.clone())
                .unwrap_or_else(|| model_text.clone()),
            model_text,
            thinking_level: suffix.map(|suffix| suffix.thinking_level),
        }),
    }
}

/// `findExactModelReferenceMatch`: a bare id or `provider/id`, with no suffix and no fuzzy matching.
#[must_use]
pub fn find_exact_model_reference_match(model_reference: &str, models: &[Model]) -> Option<Model> {
    match resolve_model_reference(
        &ModelReferenceRequest {
            text: model_reference.to_owned(),
            provider: None,
            thinking_suffix: ThinkingSuffixPolicy::None,
            fuzzy: false,
        },
        models,
        &|_| true,
    ) {
        ModelReferenceResult::Resolved { model, .. } => Some(model),
        _ => None,
    }
}

/// A `:<level>` suffix, split off.
struct ThinkingSuffix {
    base: String,
    thinking_level: ModelThinkingLevel,
}

/// `splitThinkingSuffix`: the text before the last `:`, when what follows it is a level.
fn split_thinking_suffix(text: &str) -> Option<ThinkingSuffix> {
    let colon = text.rfind(':')?;
    let suffix = &text[colon + 1..];
    let thinking_level = crate::cli::args::parse_thinking_level(suffix)?;
    Some(ThinkingSuffix {
        base: text[..colon].to_owned(),
        thinking_level,
    })
}

/// A `provider/model` split, as typed.
struct ProviderSplit {
    provider: String,
    model_text: String,
}

/// `splitProviderPrefix`: the longest known provider whose id prefixes `text` up to a `/`.
///
/// Provider ids may contain `/` themselves (a URL-derived id), so the match is over the pool's own
/// provider ids, longest first, rather than over the first `/` in the text.
fn split_provider_prefix(text: &str, models: &[Model]) -> Option<ProviderSplit> {
    let lower_text = text.to_lowercase();
    let mut best: Option<ProviderSplit> = None;
    for model in models {
        let provider = model.provider.as_str();
        let prefix = provider.trim().to_lowercase();
        if prefix.is_empty() {
            continue;
        }
        if let Some(current) = &best
            && current.provider.chars().count() >= provider.chars().count()
        {
            continue;
        }
        let Some(slash) = lower_text[prefix.len().min(lower_text.len())..].find('/') else {
            continue;
        };
        let slash = slash + prefix.len();
        if lower_text[..slash].trim() != prefix {
            continue;
        }
        let model_text = text[slash + 1..].trim();
        if !model_text.is_empty() {
            best = Some(ProviderSplit {
                provider: provider.to_owned(),
                model_text: model_text.to_owned(),
            });
        }
    }
    best
}

/// `resolveText`: the exact, fuzzy and suffix passes, in the original's order.
fn resolve_text(
    text: &str,
    request: &ModelReferenceRequest,
    pool: &[Model],
    usable: &dyn Fn(&str) -> bool,
) -> ModelReferenceResult {
    if let Some(found) = select_reference(text, pool, request.fuzzy, usable) {
        return found;
    }
    if request.fuzzy
        && let Some(found) = select_fuzzy(&fuzzy_matches(text, pool), usable)
    {
        return found;
    }
    if request.thinking_suffix == ThinkingSuffixPolicy::None {
        return ModelReferenceResult::NotFound { target: None };
    }
    if let Some(thinking) = split_thinking_suffix(text) {
        let inner = resolve_text(&thinking.base, request, pool, usable);
        if matches!(inner, ModelReferenceResult::NotFound { .. }) {
            return inner;
        }
        // A warning from the inner pass wins over the suffix: the caller was already told something
        // about this reference and a second level would hide it.
        return with_thinking_level(inner, thinking.thinking_level);
    }
    if request.thinking_suffix == ThinkingSuffixPolicy::Strict {
        // Keep the invalid suffix in the id and fail, rather than resolve a different model.
        return ModelReferenceResult::NotFound { target: None };
    }
    let Some(colon) = text.rfind(':') else {
        return ModelReferenceResult::NotFound { target: None };
    };
    let suffix = &text[colon + 1..];
    let inner = resolve_text(&text[..colon], request, pool, usable);
    if matches!(inner, ModelReferenceResult::NotFound { .. }) {
        return inner;
    }
    let warning = format!(
        "Invalid thinking level \"{suffix}\" in pattern \"{text}\". Using default instead."
    );
    with_warning(inner, warning)
}

/// Replaces a result's thinking level, keeping its other members.
fn with_thinking_level(
    result: ModelReferenceResult,
    level: ModelThinkingLevel,
) -> ModelReferenceResult {
    match result {
        ModelReferenceResult::Resolved {
            model,
            warning,
            thinking_level,
        } => {
            // Only when the inner pass produced no warning: `{ ...inner, thinkingLevel: inner.warning
            // ? undefined : level }`.
            let thinking_level = if warning.is_some() {
                thinking_level
            } else {
                Some(level)
            };
            ModelReferenceResult::Resolved {
                model,
                thinking_level,
                warning,
            }
        }
        ModelReferenceResult::Ambiguous {
            candidates,
            usable_count,
            warning,
            thinking_level,
        } => {
            let thinking_level = if warning.is_some() {
                thinking_level
            } else {
                Some(level)
            };
            ModelReferenceResult::Ambiguous {
                candidates,
                usable_count,
                thinking_level,
                warning,
            }
        }
        other => other,
    }
}

/// Replaces a result's warning.
fn with_warning(result: ModelReferenceResult, message: String) -> ModelReferenceResult {
    match result {
        ModelReferenceResult::Resolved {
            model,
            thinking_level,
            ..
        } => ModelReferenceResult::Resolved {
            model,
            thinking_level,
            warning: Some(message),
        },
        ModelReferenceResult::Ambiguous {
            candidates,
            usable_count,
            thinking_level,
            ..
        } => ModelReferenceResult::Ambiguous {
            candidates,
            usable_count,
            thinking_level,
            warning: Some(message),
        },
        other => other,
    }
}

/// `selectReference`: the exact and `provider/`-hinted candidates, and the tie between them.
///
/// `provider/rest` is only a hint: the whole text may also be a model id on another provider. The
/// named provider wins when it is usable; otherwise a sole usable raw match wins, since the named one
/// could not serve the request. An unusable named match beats unusable raw ones, so `--api-key` can set
/// up the named provider.
fn select_reference(
    text: &str,
    pool: &[Model],
    fuzzy: bool,
    usable: &dyn Fn(&str) -> bool,
) -> Option<ModelReferenceResult> {
    let lower_text = text.to_lowercase();
    let raw: Vec<Model> = pool
        .iter()
        .filter(|model| model.id.to_lowercase() == lower_text)
        .cloned()
        .collect();
    let split = split_provider_prefix(text, pool);
    let named = split.as_ref().and_then(|split| {
        let provider_models: Vec<&Model> = pool
            .iter()
            .filter(|model| model.provider.as_str() == split.provider)
            .collect();
        let lower_model_text = split.model_text.to_lowercase();
        // The provider's own literal id wins over a fuzzy match inside it.
        provider_models
            .iter()
            .find(|model| model.id.to_lowercase() == lower_model_text)
            .map(|model| (*model).clone())
            .or_else(|| {
                raw.iter()
                    .find(|model| model.provider.as_str() == split.provider)
                    .cloned()
            })
            .or_else(|| {
                if !fuzzy {
                    return None;
                }
                let owned: Vec<Model> = provider_models.into_iter().cloned().collect();
                best_fuzzy_match(&fuzzy_matches(&split.model_text, &owned)).cloned()
            })
    });

    let others: Vec<Model> = raw
        .iter()
        .filter(|model| match &named {
            Some(named) => !same_model(named, model),
            None => true,
        })
        .cloned()
        .collect();
    let mut candidates: Vec<Model> = Vec::new();
    if let Some(named) = &named {
        candidates.push(named.clone());
    }
    candidates.extend(others.iter().cloned());
    if candidates.is_empty() {
        return None;
    }
    // One provider among the candidates decides it, which is the common case: an id unique to a
    // provider resolves without asking about credentials.
    let mut providers: Vec<&str> = Vec::new();
    for model in &candidates {
        let provider = model.provider.as_str();
        if !providers.contains(&provider) {
            providers.push(provider);
        }
    }
    if providers.len() == 1 {
        return Some(ModelReferenceResult::Resolved {
            model: candidates[0].clone(),
            thinking_level: None,
            warning: None,
        });
    }
    if let Some(named) = &named
        && usable(named.provider.as_str())
    {
        return Some(ModelReferenceResult::Resolved {
            model: named.clone(),
            thinking_level: None,
            warning: None,
        });
    }
    let usable_others: Vec<&Model> = others
        .iter()
        .filter(|model| usable(model.provider.as_str()))
        .collect();
    if usable_others.len() == 1 {
        return Some(ModelReferenceResult::Resolved {
            model: usable_others[0].clone(),
            thinking_level: None,
            warning: None,
        });
    }
    if usable_others.is_empty()
        && let Some(named) = named
    {
        return Some(ModelReferenceResult::Resolved {
            model: named,
            thinking_level: None,
            warning: None,
        });
    }
    Some(ModelReferenceResult::Ambiguous {
        candidates,
        usable_count: usable_others.len(),
        thinking_level: None,
        warning: None,
    })
}

/// Whether two models are the same catalog entry, by type, id and provider.
///
/// `modelsAreEqual`, inlined: the crate's `dpi_ai::models_registry::models_are_equal` takes `AnyModel`,
/// and every model here is a chat model, so the three fields are the whole comparison.
fn same_model(left: &Model, right: &Model) -> bool {
    left.id == right.id && left.provider == right.provider
}

/// `fuzzyMatches`: models whose id or name contains `text`, case-insensitively.
fn fuzzy_matches<'a>(text: &str, models: &'a [Model]) -> Vec<&'a Model> {
    let lower = text.to_lowercase();
    models
        .iter()
        .filter(|model| {
            model.id.to_lowercase().contains(&lower) || model.name.to_lowercase().contains(&lower)
        })
        .collect()
}

/// `selectFuzzy`: the best fuzzy match, or a tie across providers.
fn select_fuzzy(matches: &[&Model], usable: &dyn Fn(&str) -> bool) -> Option<ModelReferenceResult> {
    if matches.is_empty() {
        return None;
    }
    let multiple_providers = distinct_provider_count(matches.iter().copied()) > 1;
    let usable_matches: Vec<&Model> = if multiple_providers {
        matches
            .iter()
            .copied()
            .filter(|model| usable(model.provider.as_str()))
            .collect()
    } else {
        Vec::new()
    };
    let pool: Vec<&Model> = if usable_matches.is_empty() {
        matches.to_vec()
    } else {
        usable_matches.clone()
    };
    let best = best_fuzzy_match(&pool)?;
    // The same id on several providers would otherwise be decided by catalog order.
    let tied: Vec<&Model> = pool
        .iter()
        .copied()
        .filter(|model| model.id == best.id)
        .collect();
    if distinct_provider_count(tied.iter().copied()) == 1 {
        return Some(ModelReferenceResult::Resolved {
            model: best.clone(),
            thinking_level: None,
            warning: None,
        });
    }
    Some(ModelReferenceResult::Ambiguous {
        candidates: tied.iter().map(|model| (*model).clone()).collect(),
        usable_count: if usable_matches.is_empty() {
            0
        } else {
            tied.len()
        },
        thinking_level: None,
        warning: None,
    })
}

/// The number of distinct providers among `models`.
fn distinct_provider_count<'a>(models: impl Iterator<Item = &'a Model>) -> usize {
    let mut providers: Vec<&str> = Vec::new();
    for model in models {
        let provider = model.provider.as_str();
        if !providers.contains(&provider) {
            providers.push(provider);
        }
    }
    providers.len()
}

/// `bestFuzzyMatch`: an alias over a dated version, then the latest id under `localeCompare`.
fn best_fuzzy_match<'a>(matches: &[&'a Model]) -> Option<&'a Model> {
    if matches.is_empty() {
        return None;
    }
    let aliases: Vec<&Model> = matches
        .iter()
        .copied()
        .filter(|model| is_alias(&model.id))
        .collect();
    let pool: &[&Model] = if aliases.is_empty() {
        matches
    } else {
        &aliases
    };
    let mut best = pool[0];
    for candidate in &pool[1..] {
        // `b.id.localeCompare(a.id) > 0` means `a` sorts after `b`, so the later id wins.
        if dpi_tui::autocomplete::locale_compare(&candidate.id, &best.id)
            == std::cmp::Ordering::Greater
        {
            best = candidate;
        }
    }
    Some(best)
}

/// `isAlias`: `-latest`, or an id that does not end in an `YYYYMMDD` date.
fn is_alias(id: &str) -> bool {
    id.ends_with("-latest") || !has_trailing_date(id)
}

/// Whether `id` ends in `-` followed by exactly eight digits.
fn has_trailing_date(id: &str) -> bool {
    let Some((head, tail)) = id.rsplit_once('-') else {
        return false;
    };
    !head.is_empty() && tail.len() == 8 && tail.chars().all(|character| character.is_ascii_digit())
}

/// `buildFallbackModel`: a model with the requested id, based on the provider's default model.
fn build_fallback_model(provider_models: &[Model], model_id: &str) -> Model {
    let provider = provider_models[0].provider.as_str();
    let default_id = DEFAULT_MODEL_PER_PROVIDER
        .iter()
        .find(|(name, _)| *name == provider)
        .map(|(_, id)| *id);
    let base = default_id
        .and_then(|default_id| provider_models.iter().find(|model| model.id == default_id))
        .unwrap_or(&provider_models[0]);
    let mut model = base.clone();
    model.id = model_id.to_owned();
    model.name = model_id.to_owned();
    model
}

/// A scope-pattern problem, `ModelScopeDiagnostic`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelScopeDiagnostic {
    /// What went wrong.
    pub code: ModelScopeDiagnosticCode,
    /// The text a caller prints.
    pub message: String,
    /// The pattern that produced it.
    pub pattern: String,
}

/// `ModelScopeDiagnostic["code"]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelScopeDiagnosticCode {
    /// Nothing matched.
    NoMatch,
    /// A thinking suffix that is not a level was dropped.
    InvalidThinkingLevel,
    /// A pattern matched several providers.
    Ambiguous,
}

impl ModelScopeDiagnosticCode {
    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ModelScopeDiagnosticCode::NoMatch => "no-match",
            ModelScopeDiagnosticCode::InvalidThinkingLevel => "invalid-thinking-level",
            ModelScopeDiagnosticCode::Ambiguous => "ambiguous",
        }
    }
}

/// What [`resolve_model_scope_from_models`] answers, `ResolveModelScopeResult`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolveModelScopeResult {
    /// The models a cycle visits, in pattern order.
    pub scoped_models: Vec<ScopedModel>,
    /// What the patterns could not do.
    pub diagnostics: Vec<ModelScopeDiagnostic>,
}

/// `resolveModelScopeFromModels`: `--models` and `enabledModels` patterns to models.
///
/// Every model in `models` counts as usable, so credentials cannot choose between providers offering
/// the same id. All of them are added, with a warning naming the providers so the user can pick one
/// with `provider/id`.
#[must_use]
pub fn resolve_model_scope_from_models(
    patterns: &[String],
    models: &[Model],
) -> ResolveModelScopeResult {
    let mut result = ResolveModelScopeResult::default();
    for pattern in patterns {
        let is_glob = pattern.contains('*') || pattern.contains('?') || pattern.contains('[');
        if is_glob {
            // A `provider/*:high` entry carries its level after the glob.
            let thinking = split_thinking_suffix(pattern);
            let glob = thinking
                .as_ref()
                .map(|split| split.base.clone())
                .unwrap_or_else(|| pattern.clone());
            let level = thinking.as_ref().map(|split| split.thinking_level);
            // An id such as `bracketed-model[1m]` is not a glob, so an exact reference is tried first.
            let exact = resolve_model_reference(
                &ModelReferenceRequest {
                    text: glob.clone(),
                    provider: None,
                    thinking_suffix: ThinkingSuffixPolicy::None,
                    fuzzy: false,
                },
                models,
                &|_| true,
            );
            let matches: Vec<Model> = match exact {
                ModelReferenceResult::Resolved { model, .. } => vec![model],
                ModelReferenceResult::Ambiguous { candidates, .. } => {
                    push_ambiguous(&mut result, pattern, &candidates);
                    candidates
                }
                // Match against `provider/id` *and* the bare id, so `*sonnet*` needs no prefix.
                ModelReferenceResult::NotFound { .. } => models
                    .iter()
                    .filter(|model| {
                        glob_matches(&format!("{}/{}", model.provider.as_str(), model.id), &glob)
                            || glob_matches(&model.id, &glob)
                    })
                    .cloned()
                    .collect(),
            };
            if matches.is_empty() {
                push_no_match(&mut result, pattern);
            }
            for model in matches {
                add_scoped(&mut result, model, level);
            }
            continue;
        }

        match resolve_model_reference(
            &ModelReferenceRequest {
                text: pattern.clone(),
                provider: None,
                thinking_suffix: ThinkingSuffixPolicy::Lenient,
                fuzzy: true,
            },
            models,
            &|_| true,
        ) {
            ModelReferenceResult::NotFound { .. } => push_no_match(&mut result, pattern),
            ModelReferenceResult::Resolved {
                model,
                thinking_level,
                warning,
            } => {
                if let Some(warning) = warning {
                    push_invalid_level(&mut result, pattern, warning);
                }
                add_scoped(&mut result, model, thinking_level);
            }
            ModelReferenceResult::Ambiguous {
                candidates,
                thinking_level,
                warning,
                ..
            } => {
                if let Some(warning) = warning {
                    push_invalid_level(&mut result, pattern, warning);
                }
                push_ambiguous(&mut result, pattern, &candidates);
                for model in candidates {
                    add_scoped(&mut result, model, thinking_level);
                }
            }
        }
    }
    result
}

/// Adds a model unless an equal one is already scoped.
fn add_scoped(
    result: &mut ResolveModelScopeResult,
    model: Model,
    thinking_level: Option<ModelThinkingLevel>,
) {
    if !result
        .scoped_models
        .iter()
        .any(|scoped| same_model(&scoped.model, &model))
    {
        result.scoped_models.push(ScopedModel {
            model,
            thinking_level,
        });
    }
}

/// Records `No models match pattern "…"`.
fn push_no_match(result: &mut ResolveModelScopeResult, pattern: &str) {
    result.diagnostics.push(ModelScopeDiagnostic {
        code: ModelScopeDiagnosticCode::NoMatch,
        message: format!("No models match pattern \"{pattern}\""),
        pattern: pattern.to_owned(),
    });
}

/// Records the thinking-suffix warning verbatim, because the reference resolver wrote it.
fn push_invalid_level(result: &mut ResolveModelScopeResult, pattern: &str, message: String) {
    result.diagnostics.push(ModelScopeDiagnostic {
        code: ModelScopeDiagnosticCode::InvalidThinkingLevel,
        message,
        pattern: pattern.to_owned(),
    });
}

/// Records the ambiguity, naming the providers in collation order.
fn push_ambiguous(result: &mut ResolveModelScopeResult, pattern: &str, candidates: &[Model]) {
    let mut providers: Vec<&str> = Vec::new();
    for model in candidates {
        let provider = model.provider.as_str();
        if !providers.contains(&provider) {
            providers.push(provider);
        }
    }
    let mut providers: Vec<String> = providers.into_iter().map(str::to_owned).collect();
    providers.sort_by(|left, right| dpi_tui::autocomplete::locale_compare(left, right));
    result.diagnostics.push(ModelScopeDiagnostic {
        code: ModelScopeDiagnosticCode::Ambiguous,
        message: format!(
            "Pattern \"{pattern}\" matches several providers: {}. Use provider/id to choose one.",
            providers.join(", ")
        ),
        pattern: pattern.to_owned(),
    });
}

/// `minimatch(path, pattern, { nocase: true })`, for the patterns a model scope uses.
///
/// `*` and `?` never cross a `/`; `**` as a whole segment matches any number of segments, and a
/// trailing `a/**` matches `a/` as well as everything below it (which minimatch does and `a` alone does
/// not); `[...]` is a class with `[!...]`/`[^...]` negation; `{a,b}` is an alternation, nested; `\x` is a
/// literal `x`. The extended operators are matched literally, which is the documented gap.
#[must_use]
pub fn glob_matches(path: &str, pattern: &str) -> bool {
    let path = path.to_lowercase();
    let pattern = pattern.to_lowercase();
    let mut alternatives: Vec<Vec<GlobPart>> = Vec::new();
    for expanded in expand_braces(&pattern) {
        alternatives.push(compile_glob(&expanded));
    }
    // A trailing `/` on the path is a directory marker minimatch ignores.
    let trimmed = path.trim_end_matches('/');
    let candidate: Vec<String> = trimmed.split('/').map(str::to_owned).collect();
    alternatives.iter().any(|parts| {
        if match_glob_parts(parts, &candidate) {
            return true;
        }
        // minimatch's trailing `/**` compiles to `\/.+`, so `a/**` matches `a/` (the separator is the
        // `+`) but not `a`. The segment walk cannot say that, because the empty segment after the
        // separator is not a segment. Only the trailing-slash form needs the exception: with no slash
        // there is no separator for `.+` to match.
        path.ends_with('/') && pattern_ends_with_any_segments(&pattern)
    })
}

/// Whether a compiled pattern's last part is `**`, whose trailing form also matches a bare `/`.
fn pattern_ends_with_any_segments(pattern: &str) -> bool {
    pattern == "**" || pattern.ends_with("/**")
}

/// One compiled part of a glob: a whole-segment `**`, or one segment's tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
enum GlobPart {
    /// `**`.
    AnySegments,
    /// Tokens that must consume one segment in full.
    Tokens(Vec<GlobToken>),
}

/// One token inside a glob segment.
#[derive(Clone, Debug, PartialEq, Eq)]
enum GlobToken {
    /// A literal character.
    Literal(char),
    /// `?`.
    Any,
    /// `*`.
    Star,
    /// `[...]`.
    Class {
        /// The members.
        members: Vec<GlobClassMember>,
        /// Whether the class is negated.
        negated: bool,
    },
}

/// One member of a glob character class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GlobClassMember {
    /// One character.
    Char(char),
    /// An inclusive range.
    Range(char, char),
}

/// Compiles one brace-expanded pattern into parts.
fn compile_glob(pattern: &str) -> Vec<GlobPart> {
    let characters: Vec<char> = pattern.chars().collect();
    let mut parts = Vec::new();
    let mut current: Vec<GlobToken> = Vec::new();
    let mut index = 0;
    while index < characters.len() {
        match characters[index] {
            '/' => {
                parts.push(GlobPart::Tokens(std::mem::take(&mut current)));
                index += 1;
            }
            '*' if characters.get(index + 1) == Some(&'*') => {
                let at_start = current.is_empty();
                let at_end = characters.get(index + 2).is_none_or(|next| *next == '/');
                if at_start && at_end {
                    parts.push(GlobPart::AnySegments);
                    index += 2;
                    if characters.get(index) == Some(&'/') {
                        index += 1;
                    }
                } else {
                    // `**` inside a segment is one `*`, as minimatch treats it.
                    current.push(GlobToken::Star);
                    index += 2;
                }
            }
            '*' => {
                current.push(GlobToken::Star);
                index += 1;
            }
            '?' => {
                current.push(GlobToken::Any);
                index += 1;
            }
            '[' => match compile_glob_class(&characters, index) {
                Some((class, next)) => {
                    current.push(class);
                    index = next;
                }
                None => {
                    current.push(GlobToken::Literal('['));
                    index += 1;
                }
            },
            '\\' => match characters.get(index + 1) {
                Some(escaped) => {
                    current.push(GlobToken::Literal(*escaped));
                    index += 2;
                }
                None => {
                    current.push(GlobToken::Literal('\\'));
                    index += 1;
                }
            },
            other => {
                current.push(GlobToken::Literal(other));
                index += 1;
            }
        }
    }
    // A pattern ending in `**` has no trailing segment: `a/**` is two parts, not three, and the empty
    // segment a literal `push` would add is what made `a/**` fail to match `a/b`.
    if !current.is_empty() || parts.is_empty() {
        parts.push(GlobPart::Tokens(current));
    }
    parts
}

/// A glob character class at `start`, and the index after its `]`.
fn compile_glob_class(characters: &[char], start: usize) -> Option<(GlobToken, usize)> {
    let mut index = start + 1;
    let mut negated = false;
    if matches!(characters.get(index), Some('!') | Some('^')) {
        negated = true;
        index += 1;
    }
    let mut members = Vec::new();
    let mut first = true;
    while index < characters.len() {
        let character = characters[index];
        if character == ']' && !first {
            return Some((GlobToken::Class { members, negated }, index + 1));
        }
        first = false;
        if character == '\\' {
            let escaped = *characters.get(index + 1)?;
            members.push(GlobClassMember::Char(escaped));
            index += 2;
            continue;
        }
        if characters.get(index + 1) == Some(&'-')
            && characters.get(index + 2).is_some_and(|next| *next != ']')
        {
            members.push(GlobClassMember::Range(character, characters[index + 2]));
            index += 3;
            continue;
        }
        members.push(GlobClassMember::Char(character));
        index += 1;
    }
    None
}

/// Whether `parts` consume `candidate` in full.
fn match_glob_parts(parts: &[GlobPart], candidate: &[String]) -> bool {
    match parts.split_first() {
        None => candidate.is_empty(),
        Some((GlobPart::AnySegments, rest)) => {
            // `**` matching zero segments is what makes `a/**/b` match `a/b`, but *at the end* it
            // needs at least one: minimatch compiles a trailing `/**` to `\/.+`, so `a/**` matches
            // `a/b` and not `a`.
            if rest.is_empty() {
                return !candidate.is_empty();
            }
            for taken in 0..=candidate.len() {
                if match_glob_parts(rest, &candidate[taken..]) {
                    return true;
                }
            }
            false
        }
        Some((GlobPart::Tokens(tokens), rest)) => match candidate.split_first() {
            Some((segment, tail)) => {
                match_glob_tokens(tokens, &segment.chars().collect::<Vec<_>>())
                    && match_glob_parts(rest, tail)
            }
            None => false,
        },
    }
}

/// Whether `tokens` consume `text` in full, with backtracking for `*`.
fn match_glob_tokens(tokens: &[GlobToken], text: &[char]) -> bool {
    let Some(token) = tokens.first() else {
        return text.is_empty();
    };
    match token {
        GlobToken::Literal(expected) => match text.split_first() {
            Some((actual, rest)) => actual == expected && match_glob_tokens(&tokens[1..], rest),
            None => false,
        },
        GlobToken::Any => match text.split_first() {
            Some((actual, rest)) => *actual != '/' && match_glob_tokens(&tokens[1..], rest),
            None => false,
        },
        GlobToken::Star => {
            for taken in 0..=text.len() {
                if text[..taken].contains(&'/') {
                    return false;
                }
                if match_glob_tokens(&tokens[1..], &text[taken..]) {
                    return true;
                }
            }
            false
        }
        GlobToken::Class { members, negated } => match text.split_first() {
            Some((actual, rest)) => {
                let inside = members.iter().any(|member| match member {
                    GlobClassMember::Char(expected) => expected == actual,
                    GlobClassMember::Range(start, end) => start <= actual && actual <= end,
                });
                if inside == *negated {
                    return false;
                }
                match_glob_tokens(&tokens[1..], rest)
            }
            None => false,
        },
    }
}

/// `brace-expansion`'s comma alternation, nested: `a{b,c}d` becomes `abd` and `acd`.
///
/// A group with no top-level comma is left as written, which is bash's and minimatch's rule, and a
/// numeric range (`{1..3}`) is left as written because no caller uses one.
fn expand_braces(pattern: &str) -> Vec<String> {
    let characters: Vec<char> = pattern.chars().collect();
    let Some((open, close)) = first_brace_group(&characters) else {
        return vec![pattern.to_owned()];
    };
    let inner: String = characters[open + 1..close].iter().collect();
    let alternatives = split_top_level(&inner);
    if alternatives.len() < 2 {
        return vec![pattern.to_owned()];
    }
    let prefix: String = characters[..open].iter().collect();
    let suffix: String = characters[close + 1..].iter().collect();
    let mut expanded = Vec::new();
    for alternative in alternatives {
        for tail in expand_braces(&format!("{alternative}{suffix}")) {
            expanded.push(format!("{prefix}{tail}"));
        }
    }
    expanded
}

/// The first balanced `{...}` group with a top-level comma, as its brace positions.
fn first_brace_group(characters: &[char]) -> Option<(usize, usize)> {
    let mut index = 0;
    while index < characters.len() {
        if characters[index] == '\\' {
            index += 2;
            continue;
        }
        if characters[index] == '{' {
            let mut depth = 0usize;
            for (offset, character) in characters.iter().enumerate().skip(index) {
                match character {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            let inner: String = characters[index + 1..offset].iter().collect();
                            if split_top_level(&inner).len() > 1 {
                                return Some((index, offset));
                            }
                            index = offset;
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        index += 1;
    }
    None
}

/// Splits a brace group's body on its own top-level commas.
fn split_top_level(inner: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    for character in inner.chars() {
        match character {
            '{' => {
                depth += 1;
                current.push(character);
            }
            '}' => {
                depth = depth.saturating_sub(1);
                current.push(character);
            }
            ',' if depth == 0 => parts.push(std::mem::take(&mut current)),
            other => current.push(other),
        }
    }
    parts.push(current);
    parts
}

/// What [`resolve_cli_model`] is told.
pub struct ResolveCliModelOptions<'a> {
    /// `--provider`.
    pub cli_provider: Option<&'a str>,
    /// `--model`.
    pub cli_model: Option<&'a str>,
    /// `--thinking`.
    pub cli_thinking: Option<ModelThinkingLevel>,
    /// Whether `--api-key` was supplied, which stops stored credentials from choosing a provider.
    pub inline_api_key: bool,
    /// The models the runtime knows.
    pub models: &'a [Model],
    /// Whether a provider has a configured credential.
    pub has_configured_auth: &'a dyn Fn(&str) -> bool,
}

/// What a CLI model resolution answered, `ResolveCliModelResult`.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolveCliModelResult {
    /// The model, or `None` when `error` is set.
    pub model: Option<Model>,
    /// The level parsed from the reference.
    pub thinking_level: Option<ModelThinkingLevel>,
    /// A note about what was resolved instead of what was asked.
    pub warning: Option<String>,
    /// The message to print and exit on.
    pub error: Option<String>,
}

/// `resolveCliModel`: the model `--provider`/`--model` name, with a custom id as the fallback.
///
/// The fallback is the module's other half: a reference that names no catalog model but *does* name a
/// provider builds a model from that provider's default entry with the typed id, which is how a model
/// newer than the catalog is usable. `--thinking` suppresses the suffix, which then stays part of the
/// id.
#[must_use]
pub fn resolve_cli_model(options: &ResolveCliModelOptions<'_>) -> ResolveCliModelResult {
    // `!cliModel` in the original, so an empty string is an absence: `--model ""` resolves nothing
    // rather than reporting that the model named `""` was not found.
    let cli_model = match options.cli_model.filter(|model| !model.is_empty()) {
        Some(model) => model,
        None => {
            return ResolveCliModelResult {
                model: None,
                thinking_level: None,
                warning: None,
                error: None,
            };
        }
    };
    if options.models.is_empty() {
        return ResolveCliModelResult {
            model: None,
            thinking_level: None,
            warning: None,
            error: Some(
                "No models available. Check your installation or add models to models.json."
                    .to_owned(),
            ),
        };
    }

    // The provider is matched case-insensitively and then spelled as the catalog spells it, so the
    // rest of the resolution compares one spelling.
    let provider = options.cli_provider.and_then(|asked| {
        options
            .models
            .iter()
            .find(|model| model.provider.as_str().to_lowercase() == asked.to_lowercase())
            .map(|model| model.provider.as_str().to_owned())
    });
    if options.cli_provider.is_some() && provider.is_none() {
        let asked = options.cli_provider.unwrap_or_default();
        return ResolveCliModelResult {
            model: None,
            thinking_level: None,
            warning: None,
            error: Some(format!(
                "Unknown provider \"{asked}\". Use --list-models to see available providers/models."
            )),
        };
    }

    let usable: &dyn Fn(&str) -> bool = if options.inline_api_key {
        &|_| false
    } else {
        options.has_configured_auth
    };
    let result = resolve_model_reference(
        &ModelReferenceRequest {
            text: cli_model.to_owned(),
            provider,
            thinking_suffix: ThinkingSuffixPolicy::Strict,
            fuzzy: true,
        },
        options.models,
        usable,
    );
    match result {
        ModelReferenceResult::Resolved {
            model,
            thinking_level,
            warning,
        } => ResolveCliModelResult {
            model: Some(model),
            thinking_level,
            warning,
            error: None,
        },
        ModelReferenceResult::Ambiguous {
            candidates,
            usable_count,
            ..
        } => {
            let mut matches: Vec<String> = candidates
                .iter()
                .map(|model| format!("{}/{}", model.provider.as_str(), model.id))
                .collect();
            matches.sort_by(|left, right| dpi_tui::autocomplete::locale_compare(left, right));
            let auth_hint = if options.inline_api_key {
                "--api-key does not choose a provider."
            } else if usable_count == 0 {
                "No matching provider is authenticated."
            } else {
                "More than one matching provider is authenticated."
            };
            ResolveCliModelResult {
                model: None,
                thinking_level: None,
                warning: None,
                error: Some(format!(
                    "Model \"{cli_model}\" is ambiguous across providers: {}. {auth_hint} Use --provider or provider/model.",
                    matches.join(", ")
                )),
            }
        }
        ModelReferenceResult::NotFound { target } => {
            let Some(target) = target else {
                return ResolveCliModelResult {
                    model: None,
                    thinking_level: None,
                    warning: None,
                    error: Some(format!(
                        "Model \"{cli_model}\" not found. Use --list-models to see available models."
                    )),
                };
            };
            // The suffix becomes the id only when `--thinking` was not given, because then the caller
            // has no other way to ask for a level.
            let model_id = if options.cli_thinking.is_some() {
                target.model_text.clone()
            } else {
                target.model_id.clone()
            };
            let fallback_thinking = if options.cli_thinking.is_some() {
                None
            } else {
                target.thinking_level
            };
            let fallback = build_fallback_model(&target.provider_models, &model_id);
            let requested = options.cli_thinking.or(fallback_thinking);
            let model = match requested {
                Some(level) if level != ModelThinkingLevel::Off => {
                    let mut model = fallback;
                    model.reasoning = true;
                    model
                }
                _ => fallback,
            };
            ResolveCliModelResult {
                model: Some(model),
                thinking_level: fallback_thinking,
                warning: Some(format!(
                    "Model \"{}\" not found for provider \"{}\". Using custom model id.",
                    model_id, target.provider
                )),
                error: None,
            }
        }
    }
}

/// What [`find_initial_model`] is told.
pub struct FindInitialModelOptions<'a> {
    /// The models a cycle may visit, in order.
    pub scoped_models: &'a [ScopedModel],
    /// Whether this session is a resume, which keeps its recorded model.
    pub is_continuing: bool,
    /// The saved default provider.
    pub default_provider: Option<&'a str>,
    /// The saved default model.
    pub default_model_id: Option<&'a str>,
    /// The saved default level.
    pub default_thinking_level: Option<ModelThinkingLevel>,
    /// Per-model level overrides, keyed `provider/id`.
    pub model_thinking_levels: &'a [(String, ModelThinkingLevel)],
    /// The model a session starts on, `provider/id`, when one is saved.
    pub catalog: &'a dyn ModelCatalogLookup,
}

/// The three catalog questions [`find_initial_model`] asks.
///
/// A trait rather than a concrete type so a caller can hand it a runtime, a test double or an empty
/// catalog: the original takes `ModelRuntime` and calls exactly these three members.
pub trait ModelCatalogLookup {
    /// `getModel(provider, id)`.
    fn model(&self, provider: &str, model_id: &str) -> Option<Model>;
    /// `getAvailableSnapshot()`.
    fn available(&self) -> Vec<Model>;
    /// `hasConfiguredAuth(provider)`.
    fn has_configured_auth(&self, provider: &str) -> bool;
}

/// What [`find_initial_model`] answers, `InitialModelResult`.
#[derive(Clone, Debug, PartialEq)]
pub struct InitialModelResult {
    /// The model, or `None` when nothing is usable.
    pub model: Option<Model>,
    /// The level that goes with it.
    pub thinking_level: ModelThinkingLevel,
    /// Why the model differs from the saved one.
    pub fallback_message: Option<String>,
}

/// `findInitialModel`: the priority order a session starts a model with.
///
/// 1. The first scoped model, unless this is a resume - a resume keeps what the session recorded.
/// 2. The saved default, when its provider has credentials.
/// 3. The first available model, preferring [`DEFAULT_MODEL_PER_PROVIDER`]'s table order.
/// 4. Nothing.
///
/// The third step's table walk is why the table is a slice: the order decides between two configured
/// providers, not the catalog's order.
#[must_use]
pub fn find_initial_model(options: &FindInitialModelOptions<'_>) -> InitialModelResult {
    // 1.
    if let Some(scoped) = options.scoped_models.first()
        && !options.is_continuing
    {
        let key = format!("{}/{}", scoped.model.provider.as_str(), scoped.model.id);
        let per_model = options
            .model_thinking_levels
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, level)| *level);
        return InitialModelResult {
            model: Some(scoped.model.clone()),
            thinking_level: scoped
                .thinking_level
                .or(per_model)
                .or(options.default_thinking_level)
                .unwrap_or(crate::defaults::DEFAULT_THINKING_LEVEL),
            fallback_message: None,
        };
    }
    // 2.
    if let (Some(provider), Some(model_id)) = (options.default_provider, options.default_model_id)
        && let Some(found) = options.catalog.model(provider, model_id)
        && options.catalog.has_configured_auth(found.provider.as_str())
    {
        let key = format!("{provider}/{model_id}");
        let per_model = options
            .model_thinking_levels
            .iter()
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, level)| *level);
        return InitialModelResult {
            thinking_level: per_model
                .or(options.default_thinking_level)
                .unwrap_or(crate::defaults::DEFAULT_THINKING_LEVEL),
            model: Some(found),
            fallback_message: None,
        };
    }
    // 3.
    let available = options.catalog.available();
    for (provider, default_id) in DEFAULT_MODEL_PER_PROVIDER {
        if let Some(found) = available
            .iter()
            .find(|model| model.provider.as_str() == provider && model.id == default_id)
        {
            return InitialModelResult {
                model: Some(found.clone()),
                thinking_level: crate::defaults::DEFAULT_THINKING_LEVEL,
                fallback_message: None,
            };
        }
    }
    match available.first() {
        Some(model) => InitialModelResult {
            model: Some(model.clone()),
            thinking_level: crate::defaults::DEFAULT_THINKING_LEVEL,
            fallback_message: None,
        },
        // 4.
        None => InitialModelResult {
            model: None,
            thinking_level: crate::defaults::DEFAULT_THINKING_LEVEL,
            fallback_message: None,
        },
    }
}

/// The wire spelling of a level, as a diagnostic writes it.
///
/// Re-exported so a caller reading a scope diagnostic has one spelling to compare against.
#[must_use]
pub fn level_name(level: ModelThinkingLevel) -> &'static str {
    thinking_level_name(level)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::{JsNumber, ProviderId};

    /// A model with the three identifying fields set.
    fn model(provider: &str, id: &str, name: &str) -> Model {
        Model {
            id: id.to_owned(),
            name: name.to_owned(),
            provider: ProviderId::from(provider),
            context_window: JsNumber::from(1.0),
            max_tokens: JsNumber::from(1.0),
            ..Model::default()
        }
    }

    fn catalog(entries: &[(&str, &str, &str)]) -> Vec<Model> {
        entries
            .iter()
            .map(|(provider, id, name)| model(provider, id, name))
            .collect()
    }

    #[test]
    fn a_unique_match_resolves_without_credentials() {
        let models = catalog(&[("anthropic", "claude-opus-5-5", "Opus")]);
        let result = resolve_model_reference(
            &ModelReferenceRequest {
                text: "claude-opus-5-5".to_owned(),
                provider: None,
                thinking_suffix: ThinkingSuffixPolicy::Strict,
                fuzzy: true,
            },
            &models,
            &|_| false,
        );
        assert!(matches!(
            result,
            ModelReferenceResult::Resolved { ref model, .. } if model.id == "claude-opus-5-5"
        ));
    }

    #[test]
    fn an_ambiguous_reference_is_reported_rather_than_resolved() {
        let models = catalog(&[("openrouter", "glm-5", "GLM"), ("zai", "glm-5", "GLM")]);
        let result = resolve_model_reference(
            &ModelReferenceRequest {
                text: "glm-5".to_owned(),
                provider: None,
                thinking_suffix: ThinkingSuffixPolicy::Strict,
                fuzzy: true,
            },
            &models,
            &|_| true,
        );
        assert!(matches!(
            result,
            ModelReferenceResult::Ambiguous {
                usable_count: 2,
                ..
            }
        ));
    }

    #[test]
    fn the_named_provider_wins_when_it_is_usable() {
        let models = catalog(&[
            ("zai", "glm-5", "GLM"),
            ("openrouter", "zai/glm-5", "Gateway"),
        ]);
        let result = resolve_model_reference(
            &ModelReferenceRequest {
                text: "zai/glm-5".to_owned(),
                provider: None,
                thinking_suffix: ThinkingSuffixPolicy::Strict,
                fuzzy: true,
            },
            &models,
            &|provider| provider == "zai",
        );
        assert!(matches!(
            result,
            ModelReferenceResult::Resolved { ref model, .. } if model.provider.as_str() == "zai"
        ));
    }

    #[test]
    fn a_thinking_suffix_is_only_split_when_the_whole_text_matches_nothing() {
        let models = catalog(&[("openrouter", "qwen/qwen3-coder:exacto", "Coder")]);
        let exact = resolve_model_reference(
            &ModelReferenceRequest {
                text: "qwen/qwen3-coder:exacto".to_owned(),
                provider: None,
                thinking_suffix: ThinkingSuffixPolicy::Strict,
                fuzzy: false,
            },
            &models,
            &|_| true,
        );
        assert!(matches!(exact, ModelReferenceResult::Resolved { .. }));
    }

    #[test]
    fn an_invalid_suffix_under_lenient_is_dropped_with_a_warning() {
        let models = catalog(&[("anthropic", "claude-opus-5-5", "Opus")]);
        let result = resolve_model_reference(
            &ModelReferenceRequest {
                text: "claude-opus-5-5:extreme".to_owned(),
                provider: None,
                thinking_suffix: ThinkingSuffixPolicy::Lenient,
                fuzzy: true,
            },
            &models,
            &|_| true,
        );
        match result {
            ModelReferenceResult::Resolved {
                thinking_level,
                warning,
                ..
            } => {
                assert_eq!(thinking_level, None);
                assert_eq!(
                    warning.as_deref(),
                    Some(
                        "Invalid thinking level \"extreme\" in pattern \"claude-opus-5-5:extreme\". Using default instead."
                    )
                );
            }
            other => panic!("expected a resolution, got {other:?}"),
        }
    }

    #[test]
    fn an_alias_beats_a_dated_version() {
        let models = catalog(&[
            ("anthropic", "claude-sonnet-4-5-20250929", "Sonnet"),
            ("anthropic", "claude-sonnet-4-5", "Sonnet"),
        ]);
        assert_eq!(
            best_fuzzy_match(&models.iter().collect::<Vec<_>>()).map(|model| model.id.as_str()),
            Some("claude-sonnet-4-5")
        );
    }

    #[test]
    fn the_glob_subset_matches_minimatch() {
        assert!(!glob_matches("anthropic/claude-x", "*claude*"));
        assert!(glob_matches("anthropic/claude-x", "anthropic/*"));
        assert!(glob_matches("a/b/c", "a/**"));
        assert!(!glob_matches("a", "a/**"));
        assert!(glob_matches("a/b", "a/**/b"));
        assert!(glob_matches("A/B", "a/b"));
        assert!(!glob_matches("a/b", "*"));
        assert!(glob_matches("zai/glm-5.3", "zai/glm*"));
    }

    #[test]
    fn a_trailing_date_is_eight_digits_after_a_hyphen() {
        assert!(has_trailing_date("claude-sonnet-4-5-20250929"));
        assert!(!has_trailing_date("claude-sonnet-4-5"));
        assert!(!has_trailing_date("gpt-4o-2024"));
    }
}
