// The hooks the session installs on its agent.
//
// The original assigns six hooks onto a live `Agent` (`beforeToolCall`, `afterToolCall`,
// `prepareRequest`, `prepareNextTurn`, `finishTurn`, `transformContext`), which Rust cannot do: an
// `Agent` takes its hooks at construction. So the hooks are a type here, built with a slot that is
// filled once the session exists, and the session builds its agent through
// [`AgentSession::create`].
//
// ## Why the hooks hold a slot rather than a `Weak`
//
// The session owns the agent; the agent owns its hooks; the hooks need the session. That is a cycle, so
// the hooks hold a weak reference - but the `Arc<SessionCore>` cannot exist before the agent that the
// core owns is built. [`HookSlot`] breaks the ordering: it is created empty, the agent takes hooks
// over it, and the session installs itself afterwards. A hook called while the slot is empty (which
// cannot happen for a run, since the run is driven by the session) answers as the no-op default.
//
// ## What each hook is for
//
//   * **`prepare_request`** replaces the request's context with the session projection, so the request
//     carries the store's conversation rather than the agent's append-only buffer. It also routes a
//     virtual model and runs a threshold compaction before the request.
//   * **`prepare_next_turn`** compacts before the next assistant response and rebuilds the prompt and
//     tool loadout, which is where a mid-conversation tool change becomes a system-message patch.
//   * **`finish_turn`** dispatches `turn_end` and lets a handler ask for one more request.
//   * **`transform_context`** hides declarations a loadout hook hid and projects a forced prompt.
//   * **`before_tool_call` / `after_tool_call`** dispatch `tool_call` and `tool_result`.

use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use dpi_agent::hooks::{
    AgentHooks, AgentRequestUpdate, AgentTurnContext, PrepareRequestContext, TurnDecision,
};
use dpi_agent::tool_hooks::{
    AfterToolCallContext, AfterToolCallResult, BeforeToolCallContext, BeforeToolCallResult,
};
use dpi_agent::{AgentMessage, CancelToken, ToolCallHooks};
use dpi_ai_core::{Message, ModelThinkingLevel, ThinkingLevel};

use crate::core::agent_session::agent_session::SessionCore;
use crate::core::agent_session::turns::{prepare_next_turn, prepare_request};
use crate::messages::convert_to_llm;

/// Where the session installs itself for the hooks to find.
///
/// `Mutex<Option<Weak<…>>>` rather than `OnceLock` because a session may be replaced (a fork installs a
/// new core over the same agent), and the slot has to accept the replacement.
#[derive(Default)]
pub struct HookSlot {
    core: Mutex<Option<Weak<SessionCore>>>,
}

impl std::fmt::Debug for HookSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("HookSlot").finish_non_exhaustive()
    }
}

impl HookSlot {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Points the slot at a session.
    pub fn install(&self, core: &Arc<SessionCore>) {
        *self
            .core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::downgrade(core));
    }

    /// The session, while it exists.
    pub fn core(&self) -> Option<Arc<SessionCore>> {
        self.core
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(Weak::upgrade)
    }
}

/// The hooks the session installs.
pub struct SessionHooks {
    slot: Arc<HookSlot>,
}

impl SessionHooks {
    /// Hooks that read the session from `slot`.
    #[must_use]
    pub fn new(slot: Arc<HookSlot>) -> Self {
        Self { slot }
    }
}

#[async_trait]
impl AgentHooks for SessionHooks {
    fn convert_to_llm(&self, messages: &[AgentMessage]) -> Vec<Message> {
        match self.slot.core() {
            Some(_core) => convert_to_llm(messages),
            // `core/messages.ts`'s conversion, not `dpi-agent`'s default: the default drops every custom
            // entry, and a `!!` bash execution is a custom entry that must stay dropped, while a
            // `bashExecution` and both summary roles become user messages.
            None => convert_to_llm(messages),
        }
    }

    async fn transform_context(
        &self,
        messages: Vec<AgentMessage>,
        signal: &CancelToken,
    ) -> Vec<AgentMessage> {
        match self.slot.core() {
            Some(core) => core.transform_context(messages, signal).await,
            None => messages,
        }
    }

    async fn finish_turn(
        &self,
        turn: &AgentTurnContext,
        signal: &CancelToken,
    ) -> Option<TurnDecision> {
        let core = self.slot.core()?;
        core.finish_turn(turn, signal).await
    }

    async fn prepare_request(
        &self,
        request: &PrepareRequestContext,
        signal: &CancelToken,
    ) -> Option<AgentRequestUpdate> {
        let core = self.slot.core()?;
        prepare_request(core.as_ref(), request, signal).await
    }

    async fn prepare_next_turn(
        &self,
        turn: &AgentTurnContext,
        signal: &CancelToken,
    ) -> Option<dpi_agent::AgentLoopTurnUpdate> {
        let core = self.slot.core()?;
        prepare_next_turn(core.as_ref(), turn, signal).await
    }

    async fn get_api_key(&self, _provider: &str) -> Option<String> {
        // Auth reaches a request through `prepare_request`'s routing, which applies the model runtime's
        // answer to the model and the stream options. This hook stays unused so an explicit key in the
        // options is never silently replaced.
        None
    }
}

#[async_trait]
impl ToolCallHooks for SessionHooks {
    async fn before_tool_call(
        &self,
        context: &BeforeToolCallContext,
        _signal: &CancelToken,
    ) -> Option<BeforeToolCallResult> {
        let core = self.slot.core()?;
        core.before_tool_call(context, None).await
    }

    async fn after_tool_call(
        &self,
        context: &AfterToolCallContext,
        _signal: &CancelToken,
    ) -> Option<AfterToolCallResult> {
        let core = self.slot.core()?;
        core.after_tool_call(context, None).await
    }
}

/// Converts a model level to a request level, `"off"` becoming `None`.
///
/// The two types differ by exactly that member, and the direction matters: a request cannot ask for
/// `off` - it omits the field, which is what a provider's "no reasoning" means.
#[must_use]
pub fn thinking_level_option(level: ModelThinkingLevel) -> Option<ThinkingLevel> {
    match level {
        ModelThinkingLevel::Off => None,
        ModelThinkingLevel::Minimal => Some(ThinkingLevel::Minimal),
        ModelThinkingLevel::Low => Some(ThinkingLevel::Low),
        ModelThinkingLevel::Medium => Some(ThinkingLevel::Medium),
        ModelThinkingLevel::High => Some(ThinkingLevel::High),
        ModelThinkingLevel::Xhigh => Some(ThinkingLevel::Xhigh),
        ModelThinkingLevel::Max => Some(ThinkingLevel::Max),
    }
}

/// The model level a request asked for, `None` becoming `"off"`.
#[must_use]
pub fn model_thinking_level(level: Option<ThinkingLevel>) -> ModelThinkingLevel {
    match level {
        None => ModelThinkingLevel::Off,
        Some(ThinkingLevel::Minimal) => ModelThinkingLevel::Minimal,
        Some(ThinkingLevel::Low) => ModelThinkingLevel::Low,
        Some(ThinkingLevel::Medium) => ModelThinkingLevel::Medium,
        Some(ThinkingLevel::High) => ModelThinkingLevel::High,
        Some(ThinkingLevel::Xhigh) => ModelThinkingLevel::Xhigh,
        Some(ThinkingLevel::Max) => ModelThinkingLevel::Max,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_level_round_trips_through_the_request_option() {
        for level in crate::defaults::THINKING_LEVEL_OPTIONS {
            assert_eq!(model_thinking_level(thinking_level_option(level)), level);
        }
        assert_eq!(thinking_level_option(ModelThinkingLevel::Off), None);
        assert_eq!(model_thinking_level(None), ModelThinkingLevel::Off);
    }

    #[test]
    fn an_empty_slot_answers_none() {
        let slot = HookSlot::new();
        assert!(slot.core().is_none());
    }
}
