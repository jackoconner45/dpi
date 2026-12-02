// The session, as an extension sees it through `ctx.sessionManager` and the action members.
//
// ## Why a handle rather than the session
//
// An extension runs on its own OS thread, and what it can reach from there must be `Send + Sync`
// and callable with `&self`. The extension binding is also built *before* the session: both hosts
// need the extensions' tools and flags in order to construct it. So the binding takes this handle in
// two steps - once with the transcript store, which a host has before the session exists, and again
// with the session itself, which is what lets an appended entry be reported to the renderer.
//
// Between the two steps every read works: `session_start` runs with the store bound, which is when an
// extension restores the state it appended on the previous run. After the second step a write also
// publishes `entry_appended`, so the TUI draws a custom entry without waiting for a turn to end.
//
// The original needs no seam at all: its extensions share one JavaScript realm with the session, so
// `runtime.appendEntry` simply closes over the `AgentSession` instance. A QuickJS context per
// extension makes that impossible, so the session is handed over as a capability - the same
// information with an explicit boundary.

use std::sync::{Arc, Mutex};

use dpi_ai_core::JsonValue;
use dpi_ai_core::content::UserContentBlock;
use serde_json::{Value as Json, json};

use crate::core::agent_session::SessionError;
use crate::core::agent_session::agent_session::{SessionCore, deliver};
use crate::core::agent_session::config::ModelMutationOptions;
use crate::core::agent_session::events::AgentSessionEvent;
use crate::core::agent_session::prompt::UserMessageContent;
use crate::core::agent_session::seams::SessionStore;
use crate::core::agent_session::state::Delivery;
use crate::messages::MessageContent;

/// The session members an extension may read and write.
///
/// Every method is callable from an extension's thread, which is why none of them is async: the
/// original's are either synchronous or settle a promise the handler awaited, and a host call that
/// blocked on a tokio task would need a runtime handle the extension thread does not have.
pub trait SessionAccess: Send + Sync {
    /// The session's id, `ctx.sessionManager.getSessionId()`.
    fn session_id(&self) -> String;

    /// The session's file, or `None` when the session is in memory.
    fn session_file(&self) -> Option<String>;

    /// The session's display name, `ctx.getSessionName()`.
    fn session_name(&self) -> Option<String>;

    /// Records a display name, `ctx.setSessionName(name)`.
    fn set_session_name(&self, name: &str);

    /// The transcript as the file stores it, `ctx.sessionManager.getEntries()`.
    fn entries_json(&self) -> String;

    /// The conversation a request is built from, `ctx.sessionManager.buildSessionProjection()`.
    fn projection_json(&self) -> String;

    /// Appends an extension's own data entry, `ctx.appendEntry(type, data)`; returns its id.
    fn append_entry(&self, custom_type: &str, data: Option<Json>) -> String;

    /// Appends an extension-injected message, `ctx.sendMessage(message)`; returns its id.
    fn append_custom_message(
        &self,
        custom_type: &str,
        content: &Json,
        display: bool,
        details: Option<Json>,
    ) -> String;

    /// Attaches a label to an entry, `ctx.setLabel(entryId, label)`.
    fn append_label(&self, entry_id: &str, label: &str) -> String;

    /// The text of a `custom_message` entry, for `/tree` after navigating to one.
    fn custom_message_text(&self, id: &str) -> Option<String>;

    /// Starts a user turn, `dpi.sendUserMessage(content, options)`.
    ///
    /// This is the session's prompt path, not the transcript path: the message goes through the
    /// same `prompt` a typed turn does, so `deliverAs` steers or follows up behind a running turn and
    /// a missing `deliverAs` starts one. The call returns once the turn has been *started* - the
    /// future is handed to the host's runtime, because the extension thread must not sit inside the
    /// session's run loop while the agent is working. A failure after the turn started is recorded on
    /// the handle ([`SessionHandle::take_errors`]); a refusal before it started is the `Err`.
    ///
    /// # Errors
    ///
    /// A message naming why the turn could not be started: no session attached yet, no runtime to
    /// run it on, or content that is not a prompt.
    fn send_user_message(
        &self,
        content: &Json,
        deliver_as: Option<&str>,
        expand_prompt_templates: bool,
    ) -> Result<(), String>;

    /// Switches the session's model, `api.setModel(model)`.
    ///
    /// `Ok(false)` is the original's answer when the provider has no auth: the switch is refused
    /// rather than selecting a model that cannot answer. `Ok(true)` means the session is now on that
    /// model - the switch itself has been applied, not queued.
    ///
    /// # Errors
    ///
    /// A message naming why the model could not be resolved or applied.
    fn set_model(&self, model: &Json) -> Result<bool, String>;

    /// The session's live cycle list, `ctx.scopedModels`.
    ///
    /// Every entry is `{ model, thinkingLevel }`, with `thinkingLevel` absent when the entry did not
    /// ask for one. Read per access rather than cached, because `/scoped-models` replaces the list
    /// while the session runs.
    fn scoped_models_json(&self) -> String;

    /// Records the theme `ctx.ui.setTheme` applied, `settingsManager.setTheme(name)`.
    ///
    /// Returns whether the store saved it; the theme has already been applied either way.
    fn set_theme_setting(&self, name: &str) -> bool;
}

/// The interactive host's own submit queue, as `dpi.sendUserMessage` reaches it.
///
/// The TUI runs a turn by enqueuing it on the mode's command channel: that queue is what the agent
/// thread pumps, and a `prompt` awaited from anywhere else would sit against a loop nobody is
/// driving. So the mode installs this sink when it creates its channel, and `send_user_message`
/// hands the text over instead of spawning a turn of its own. `None` is a process with no
/// interactive mode (print, RPC), which keep the runtime route.
///
/// The closure answers whether it took the message: a host that has already shut its channel down
/// says `false`, and the caller falls back rather than reporting a turn that will never run.
static PROMPT_SINK: Mutex<Option<PromptSink>> = Mutex::new(None);

/// A host's submit path: the text, the `deliverAs` spelling, and whether it was accepted.
pub type PromptSink = Arc<dyn Fn(&str, Option<&str>) -> bool + Send + Sync>;

/// Installs (or clears) the interactive submit sink.
pub fn set_prompt_sink(sink: Option<PromptSink>) {
    if let Ok(mut slot) = PROMPT_SINK.lock() {
        *slot = sink;
    }
}

/// The installed sink, if any.
fn prompt_sink() -> Option<PromptSink> {
    PROMPT_SINK.lock().ok().and_then(|slot| slot.clone())
}

/// A host's session: the store always, the session itself once it exists.
pub struct SessionHandle {
    store: Arc<dyn SessionStore>,
    /// The session, attached after construction so an append can be reported to the renderer.
    core: Mutex<Option<Arc<SessionCore>>>,
    /// The runtime a started turn runs on.
    ///
    /// Captured at construction, when a host is inside its async startup, because the extension's
    /// thread is not a runtime thread: `Handle::current()` there panics, and a turn that had to run
    /// on the extension's own stack would deadlock the moment the agent awaited its own transport.
    /// A handle built outside a runtime answers `None`, and the turn members refuse by name.
    runtime: Mutex<Option<tokio::runtime::Handle>>,
    /// Failures a started turn produced after the call returned.
    ///
    /// `sendUserMessage` is fire-and-forget in the original too: it returns immediately and reports a
    /// failure through the runner's error sink. Here the sink is this log, which the host drains and a
    /// test reads.
    errors: Arc<Mutex<Vec<String>>>,
}

impl SessionHandle {
    /// A handle over a transcript store, before the session exists.
    #[must_use]
    pub fn new(store: Arc<dyn SessionStore>) -> Arc<Self> {
        Arc::new(Self {
            store,
            core: Mutex::new(None),
            runtime: Mutex::new(tokio::runtime::Handle::try_current().ok()),
            errors: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// A handle whose turn members run on `runtime`, for a host that builds it outside one.
    #[must_use]
    pub fn new_with_runtime(
        store: Arc<dyn SessionStore>,
        runtime: tokio::runtime::Handle,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            core: Mutex::new(None),
            runtime: Mutex::new(Some(runtime)),
            errors: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Attaches the session, so a write is reported to whoever is drawing.
    pub fn attach(&self, core: Arc<SessionCore>) {
        if let Ok(mut slot) = self.core.lock() {
            *slot = Some(core);
        }
    }

    /// The attached session, or `None` before a host has one.
    fn session_core(&self) -> Option<Arc<SessionCore>> {
        self.core.lock().ok().and_then(|slot| slot.clone())
    }

    /// The runtime a turn runs on.
    fn runtime(&self) -> Option<tokio::runtime::Handle> {
        self.runtime.lock().ok().and_then(|slot| slot.clone())
    }

    /// Takes the failures a started turn reported.
    ///
    /// Drained rather than read so a host that logs them does not log the same one every poll.
    pub fn take_errors(&self) -> Vec<String> {
        self.errors
            .lock()
            .map(|mut errors| std::mem::take(&mut *errors))
            .unwrap_or_default()
    }

    /// Reports an entry the session just wrote.
    ///
    /// The original emits `entry_appended` from inside its `appendEntry` action, which is why a
    /// custom entry is drawn without a turn ending first. Before the session is attached there is no
    /// listener to tell, and an extension loading its state has nothing to draw yet.
    fn publish_entry(&self, entry_id: String) {
        let core = self.core.lock().ok().and_then(|slot| slot.clone());
        if let Some(core) = core {
            deliver(
                &core.listeners,
                &AgentSessionEvent::EntryAppended { entry_id },
            );
        }
    }
}

/// A message's content, normalised the way `sendCustomMessage` normalises it.
fn content_from_json(value: &Json) -> MessageContent {
    match value {
        // `message.content ?? []`: a missing or null content is an empty block list.
        Json::Null => MessageContent::Blocks(Vec::new()),
        Json::String(text) => MessageContent::Text(text.clone()),
        Json::Array(items) => MessageContent::Blocks(
            items
                .iter()
                .filter_map(|item| {
                    serde_json::from_value::<dpi_ai_core::content::UserContentBlock>(item.clone())
                        .ok()
                })
                .collect(),
        ),
        // A number, boolean or object is not a content shape dpi accepts; an empty list is what its
        // `?? []` produces for a value it cannot use.
        _ => MessageContent::Blocks(Vec::new()),
    }
}

/// A user turn's content, which `sendUserMessage` takes as text or as ordered text/image blocks.
///
/// The split into text and images happens in the session ([`UserMessageContent::split`]), so the two
/// shapes are kept apart here rather than flattened: an image-only message is a valid turn.
fn user_message_content(value: &Json) -> UserMessageContent {
    match value {
        Json::String(text) => UserMessageContent::Text(text.clone()),
        Json::Array(items) => UserMessageContent::Blocks(
            items
                .iter()
                .filter_map(|item| serde_json::from_value::<UserContentBlock>(item.clone()).ok())
                .collect(),
        ),
        // `undefined` is the only other value the original tolerates: it reaches the prompt as the
        // empty string, which the session refuses or sends exactly as a typed empty line would.
        _ => UserMessageContent::Text(String::new()),
    }
}

/// `deliverAs`, as the delivery the session queues behind a running turn.
fn delivery(name: &str) -> Option<Delivery> {
    match name {
        "steer" => Some(Delivery::Steer),
        "followUp" => Some(Delivery::FollowUp),
        "nextTurn" => Some(Delivery::NextTurn),
        // An unknown spelling is no delivery at all, which starts a turn when the agent is idle.
        _ => None,
    }
}

/// The model a `setModel` call named, resolved through the session's own catalog.
///
/// The registry is the authority for a pair it knows - it carries `api`, `baseUrl` and the limits a
/// bare `{ provider, id }` does not - while a complete model object is accepted for a provider the
/// extension registered itself and the catalog has not seen.
fn resolve_model(core: &SessionCore, model: &Json) -> Result<dpi_ai_core::Model, String> {
    let provider = model
        .get("provider")
        .and_then(Json::as_str)
        .ok_or_else(|| "api.setModel: model.provider must be a string".to_owned())?;
    let id = model
        .get("id")
        .and_then(Json::as_str)
        .ok_or_else(|| "api.setModel: model.id must be a string".to_owned())?;
    if let Some(found) = core.deps.models.get_model(provider, id) {
        return Ok(found);
    }
    serde_json::from_value::<dpi_ai_core::Model>(model.clone()).map_err(|error| {
        format!(
            "api.setModel: \"{provider}/{id}\" is not in this session's catalog and the object is \
             not a model: {error}"
        )
    })
}

impl SessionAccess for SessionHandle {
    fn session_id(&self) -> String {
        self.store.session_id()
    }

    fn session_file(&self) -> Option<String> {
        self.store.session_file()
    }

    fn session_name(&self) -> Option<String> {
        self.store.session_name()
    }

    fn set_session_name(&self, name: &str) {
        let entry_id = self.store.append_session_info(name);
        self.publish_entry(entry_id);
    }

    fn entries_json(&self) -> String {
        let entries: Vec<JsonValue> = self
            .store
            .file_entries()
            .iter()
            .map(crate::session_manager::SessionEntry::to_json)
            .collect();
        serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_owned())
    }

    fn projection_json(&self) -> String {
        // `SessionProjection` is the session's own view and carries no serde derive - it holds
        // `AgentMessage`s, which do. The shape the original's `buildSessionProjection()` answers is
        // `{ messages, entries }`, so the messages are serialised directly and each entry is
        // attributed to the entry it came from.
        let projection = self.store.projection();
        let entries: Vec<Json> = projection
            .entries
            .iter()
            .map(|entry| {
                json!({
                    "sourceEntryId": entry.source_entry_id,
                    "messages": entry.messages,
                })
            })
            .collect();
        let document = json!({
            "messages": projection.messages,
            "entries": entries,
        });
        document.to_string()
    }

    fn append_entry(&self, custom_type: &str, data: Option<Json>) -> String {
        let entry_id = self
            .store
            .append_custom_entry(custom_type, data.map(JsonValue::from));
        self.publish_entry(entry_id.clone());
        entry_id
    }

    fn append_custom_message(
        &self,
        custom_type: &str,
        content: &Json,
        display: bool,
        details: Option<Json>,
    ) -> String {
        let entry_id = self.store.append_custom_message(
            custom_type,
            content_from_json(content),
            display,
            details.map(JsonValue::from),
        );
        self.publish_entry(entry_id.clone());
        entry_id
    }

    fn append_label(&self, entry_id: &str, label: &str) -> String {
        let new_id = self.store.append_label_change(entry_id, label);
        self.publish_entry(new_id.clone());
        new_id
    }

    fn custom_message_text(&self, id: &str) -> Option<String> {
        self.store.custom_message_text(id)
    }

    fn send_user_message(
        &self,
        content: &Json,
        deliver_as: Option<&str>,
        expand_prompt_templates: bool,
    ) -> Result<(), String> {
        let Some(core) = self.session_core() else {
            return Err(
                "api.sendUserMessage: the host has not attached its session yet, so there is no \
                 turn to start"
                    .to_owned(),
            );
        };
        let Some(runtime) = self.runtime() else {
            return Err(
                "api.sendUserMessage: the session handle was built outside a runtime, so a turn \
                 cannot be started from this thread"
                    .to_owned(),
            );
        };
        // A mode with its own submit queue takes the message there, so the turn runs on the thread
        // that pumps the agent and the transcript is drawn exactly as a typed line's is. Only
        // text-only content can travel that way: the queue carries a string.
        if let Json::String(text) = content
            && let Some(sink) = prompt_sink()
            && sink(text, deliver_as)
        {
            return Ok(());
        }
        let content = user_message_content(content);
        let deliver_as = deliver_as.and_then(delivery);
        // The turn runs on the host's runtime, not here. `prompt` drives the whole agent loop -
        // provider stream, tool calls, retries - and awaiting it on the extension's thread would hold
        // that thread for the length of a turn while the agent awaited the extension's own handlers:
        // a deadlock. Handing it to the runtime is what the original's `void this.sendUserMessage()`
        // does with its unresolved promise.
        let handle = self.errors.clone();
        runtime.spawn(async move {
            if let Err(error) = core
                .send_user_message(content, deliver_as, expand_prompt_templates)
                .await
            {
                if let Ok(mut errors) = handle.lock() {
                    errors.push(error.to_string());
                }
            }
        });
        Ok(())
    }

    fn set_model(&self, model: &Json) -> Result<bool, String> {
        let Some(core) = self.session_core() else {
            return Err("api.setModel: the host has not attached its session yet".to_owned());
        };
        let Some(runtime) = self.runtime() else {
            return Err(
                "api.setModel: the session handle was built outside a runtime, so the switch \
                 cannot be applied"
                    .to_owned(),
            );
        };
        let model = resolve_model(core.as_ref(), model)?;
        // Applied before the call answers, because the original hands back a promise that resolves
        // *after* the switch: an extension that awaits `setModel` then reads `ctx.model` must see the
        // new one. The extension thread is a plain `std::thread`, so blocking on this future is the
        // same trade `ctx.modelRegistry.complete` makes.
        match runtime.block_on(core.set_model(model, ModelMutationOptions::default())) {
            Ok(()) => Ok(true),
            // `NoAuth` is the original's `false`: the provider cannot answer, so the switch is
            // refused rather than selecting a model that will fail on its first request.
            Err(SessionError::NoAuth { .. }) => Ok(false),
            Err(error) => Err(error.to_string()),
        }
    }

    fn scoped_models_json(&self) -> String {
        let Some(core) = self.session_core() else {
            return "[]".to_owned();
        };
        let entries: Vec<Json> = core
            .scoped_models()
            .into_iter()
            .map(|scoped| {
                let mut entry = serde_json::Map::new();
                if let Ok(model) = serde_json::to_value(&scoped.model) {
                    entry.insert("model".to_owned(), model);
                }
                if let Some(level) = scoped.thinking_level
                    && let Ok(level) = serde_json::to_value(level)
                {
                    entry.insert("thinkingLevel".to_owned(), level);
                }
                Json::Object(entry)
            })
            .collect();
        Json::Array(entries).to_string()
    }

    fn set_theme_setting(&self, name: &str) -> bool {
        self.session_core()
            .is_some_and(|core| core.deps.settings.set_theme(name))
    }
}

/// A session handle for a host that has only its store so far.
#[must_use]
pub fn session_access(store: Arc<dyn SessionStore>) -> Arc<dyn SessionAccess> {
    SessionHandle::new(store)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_normalises_the_way_the_original_does() {
        assert_eq!(
            content_from_json(&Json::String("hi".to_owned())),
            MessageContent::Text("hi".to_owned())
        );
        assert_eq!(
            content_from_json(&Json::Null),
            MessageContent::Blocks(Vec::new())
        );
        let block = serde_json::json!({ "type": "text", "text": "hello" });
        match content_from_json(&serde_json::json!([block])) {
            MessageContent::Blocks(blocks) => assert_eq!(blocks.len(), 1),
            other => panic!("expected one block, got {other:?}"),
        }
    }

    #[test]
    fn a_value_that_is_not_content_is_an_empty_list() {
        assert_eq!(
            content_from_json(&serde_json::json!({ "nope": true })),
            MessageContent::Blocks(Vec::new())
        );
    }
}
