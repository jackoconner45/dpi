// The transcript viewport: session events become the mounted components the user reads.
//
// This is the small half of `modes/interactive/chat-viewport.ts`: the part that owns the ordered
// transcript and decides which component renders each entry. Scrolling, follow mode and the
// alternate-screen viewport are deliberately absent - the main-screen renderer scrolls back on its
// own, so a scroll controller would be structure without work to do here.
//
// An assistant message is kept as the partial `AssistantMessage` the stream carried, not as
// accumulated text. That is what lets the ported `AssistantMessageView` render thinking, tool calls
// and stop explanations with the same rules the rest of the interactive mode uses.

use std::cell::RefCell;
use std::rc::Rc;

use dpi_agent::AgentEvent;
use dpi_ai_core::AssistantMessage;
use dpi_tui::component::SharedComponent;
use dpi_tui::components::basic::{Container, Spacer, Text, TruncatedText, VStack};
use dpi_tui::components::scroll_view::{
    ScrollFollow, ScrollOverscroll, ScrollView, ScrollViewOptions, ScrollViewScrollbar,
};
use dpi_tui::components::style::Painter;
use dpi_tui::layout_node::StackEntry;

use crate::core::agent_session::events::AgentSessionEvent;
use crate::core::agent_session::seams::SessionEntry;
use crate::core::agent_session::skill::parse_skill_block;
use crate::messages::{BashExecutionMessage, BranchSummaryMessage, CompactionSummaryMessage};
use crate::modes::interactive::components::assistant_message::{
    AssistantMessageSnapshot, AssistantMessageView,
};
use crate::modes::interactive::components::bash_execution::{BashCompletion, BashExecution};
use crate::modes::interactive::components::branch_summary_message::BranchSummaryMessageComponent;
use crate::modes::interactive::components::compaction_summary_message::CompactionSummaryMessageComponent;
use crate::modes::interactive::components::skill_invocation_message::SkillInvocationMessageComponent;
use crate::modes::interactive::components::tool_execution::{
    ToolExecutionComponent, ToolExecutionOptions, ToolExecutionResult, ToolRendererEntry,
};
use crate::modes::interactive::components::user_message::UserMessage;
use crate::modes::interactive::theme::theme::{Theme, current_theme};

/// Options configuring the shared fullscreen transcript + fixed input-dock layout.
#[derive(Clone)]
pub struct FullscreenChatViewportOptions {
    /// Scrollable transcript document container.
    pub document: SharedComponent,
    /// Pending queued messages container mounted in the dock.
    pub pending_messages: SharedComponent,
    /// Status indicator container mounted above the editor.
    pub status: SharedComponent,
    /// Primary interactive input editor container.
    pub editor: SharedComponent,
    /// Bottom status footer container.
    pub footer: SharedComponent,
    /// Optional extension widget container above the editor.
    pub widgets_above: Option<SharedComponent>,
    /// Optional extension widget container below the editor.
    pub widgets_below: Option<SharedComponent>,
    /// Scrollbar visibility policy for the transcript scroll view.
    pub scrollbar: ScrollViewScrollbar,
    /// Optional painter styling the scrollbar track.
    pub scrollbar_track_style: Option<Painter>,
    /// Optional painter styling the scrollbar thumb.
    pub scrollbar_thumb_style: Option<Painter>,
}

/// Shared fullscreen transcript scroll view and fixed dock root layout.
pub struct FullscreenChatViewport {
    /// Outer vertical layout root for `TuiAltScreen::set_layout_root`.
    pub root: SharedComponent,
    /// Primary transcript scroll view wrapping `options.document`.
    pub transcript: Rc<RefCell<ScrollView>>,
}

/// Builds the shared fullscreen transcript + fixed input-dock layout, mirroring `createChatViewport`.
#[must_use]
pub fn create_chat_viewport(options: FullscreenChatViewportOptions) -> FullscreenChatViewport {
    let transcript = Rc::new(RefCell::new(ScrollView::new(
        options.document,
        ScrollViewOptions {
            follow: ScrollFollow::End,
            primary: true,
            overscroll: ScrollOverscroll::Chain,
            scrollbar: options.scrollbar,
            scrollbar_track_style: options.scrollbar_track_style,
            scrollbar_thumb_style: options.scrollbar_thumb_style,
            scrollbar_hide_delay_ms: None,
        },
    )));

    let shrink_entry = |component: SharedComponent, min_size: usize| StackEntry {
        component,
        basis: None,
        grow: 0,
        shrink: 1,
        min_size,
        max_size: usize::MAX,
        visible: None,
    };

    let mut dock_entries = vec![
        shrink_entry(options.pending_messages, 0),
        shrink_entry(options.status, 0),
    ];
    if let Some(widgets_above) = options.widgets_above {
        dock_entries.push(shrink_entry(widgets_above, 0));
    }
    dock_entries.push(shrink_entry(options.editor, 3));
    if let Some(widgets_below) = options.widgets_below {
        dock_entries.push(shrink_entry(widgets_below, 0));
    }
    dock_entries.push(shrink_entry(options.footer, 0));

    let dock = Rc::new(RefCell::new(VStack::with_entries(dock_entries, 0))) as SharedComponent;

    let root_entries = vec![
        StackEntry {
            component: Rc::clone(&transcript) as SharedComponent,
            basis: Some(0),
            grow: 1,
            shrink: 1,
            min_size: 1,
            max_size: usize::MAX,
            visible: None,
        },
        StackEntry {
            component: dock,
            basis: None,
            grow: 0,
            shrink: 1,
            min_size: 1,
            max_size: usize::MAX,
            visible: None,
        },
    ];
    let root = Rc::new(RefCell::new(VStack::with_entries(root_entries, 0))) as SharedComponent;

    FullscreenChatViewport { root, transcript }
}

/// One rendered turn of the conversation.
#[derive(Clone, Debug)]
pub enum Entry {
    /// A prompt the user sent.
    User(String),
    /// An assistant response, possibly still streaming.
    Assistant(AssistantMessageSnapshot),
    /// A `!`/`!!` command the user ran, rendered between the borders of its execution.
    Bash(BashExecutionMessage),
    /// A tool call or its result, rendered as one line of text.
    Tool(String),
    /// A tool invocation and its latest streamed result.
    ToolExecution {
        id: String,
        name: String,
        args: dpi_ai_core::JsonValue,
        result: Option<ToolExecutionResult>,
        partial: bool,
    },
    /// An error or a status line.
    Info(String),
    /// An accent confirmation with a blank line above and below (`/new`).
    AccentNotice(String),
    /// A startup notice, held by index into the viewport's notice table.
    ///
    /// The original appends these to its chat container as components, which is why they land under
    /// a replayed conversation rather than above it. An index keeps `Entry` cheap to clone and free
    /// of a component it cannot `Debug`.
    Notice(usize),
    /// A status line in two tones, which is how `/debug` reports the log it wrote: the confirmation in
    /// the accent colour and the path beneath it in the muted one, as one `ThemedText` with no blank
    /// line between them.
    InfoPair {
        /// The first line, in the accent colour.
        accent: String,
        /// The second line, in the muted colour.
        muted: String,
    },
    /// `showError`: a blank line, then an error line indented by one cell.
    ///
    /// Its own variant because the original opens a spacer before every error - a command that fails
    /// (`/export` on an in-memory session) reads differently from a status line that sits right under
    /// the content above it. The text already carries its `Error: ` prefix, as `showError` adds it.
    Error(String),
    /// `showWarning`: a blank line, then a warning-coloured line.
    ///
    /// Its own variant because the original opens a spacer before it (`showWarning`'s
    /// `addChild(new Spacer(1))`), which an `Info` line - a status the mode adds without a gap - does
    /// not have. An extension's `ctx.ui.notify(.., "warning")` arrives here.
    Warning(String),
    /// An extension-injected message, `dpi.sendMessage({ customType, content, display: true })`.
    ///
    /// The original draws it as `CustomMessageComponent`: a blank line, a box padded one row top and
    /// bottom whose first line is the bold `[customType]` label in the custom-message label colour, a
    /// blank line, then the content as markdown in the custom-message text colour.
    CustomMessage {
        /// The extension's own type name, shown as `[customType]`.
        custom_type: String,
        /// The content's text.
        text: String,
        /// The component tree the extension's message renderer answered, when it has one.
        ///
        /// Kept beside the text rather than rendering it to lines: a component re-renders at whatever
        /// width the transcript is drawn at, and `/clear` or a resize replays the tree rather than a
        /// row of text captured at the old width.
        tree: Option<dpi_ai_core::JsonValue>,
    },
    /// A TUI-only row an extension appended with `dpi.appendEntry`, drawn by its entry renderer.
    CustomEntry {
        /// The extension's type name, which selects the renderer.
        custom_type: String,
        /// The component tree the renderer answered, when one is registered.
        tree: Option<dpi_ai_core::JsonValue>,
    },
    /// A line an extension raised through `ctx.ui.notify`.
    ///
    /// Its own variant because the original draws it differently from an error: `showStatus` appends a
    /// blank spacer and a dim one-space-indented line, and *replaces* that line when the next
    /// notification arrives instead of adding another. An `Info` entry is a warning and never
    /// collapses.
    ExtensionStatus(String),
    /// `showExtensionError`: an extension handler's failure.
    ///
    /// The original appends the message in the error colour and, under it, the handler's own stack
    /// dim and indented by two cells inside the text (one more from the component's padding). No
    /// spacer opens the block - unlike `showError` - so it sits directly under the line above it.
    ExtensionFailure {
        /// `Extension "<path>" error: <message>`.
        message: String,
        /// The stack's lines, trimmed, without the first (which repeats the message).
        stack: Option<Vec<String>>,
    },
}

impl Entry {
    /// The entry's plain text, for a renderer that does not need components.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::User(text)
            | Self::Tool(text)
            | Self::Info(text)
            | Self::Error(text)
            | Self::Warning(text)
            | Self::AccentNotice(text) => text.clone(),
            Self::CustomMessage {
                custom_type, text, ..
            } => format!("[{custom_type}]\n{text}"),
            Self::CustomEntry { custom_type, .. } => format!("[{custom_type}]"),
            Self::InfoPair { accent, muted } => format!("{accent}\n{muted}"),
            Self::Notice(_) => String::new(),
            Self::ExtensionStatus(text) => text.clone(),
            Self::ExtensionFailure { message, .. } => message.clone(),
            Self::Bash(message) => message.to_text(),
            Self::ToolExecution { name, result, .. } => format!(
                "{} {}",
                name,
                result.as_ref().map_or_else(String::new, |result| {
                    dpi_agent::AgentToolResult {
                        content: result.content.clone(),
                        ..Default::default()
                    }
                    .text_content()
                })
            ),
            Self::Assistant(snapshot) => snapshot
                .blocks
                .iter()
                .map(|block| match block {
                    crate::modes::interactive::components::assistant_message::Block::Text(text)
                    | crate::modes::interactive::components::assistant_message::Block::Thinking(
                        text,
                    ) => text.as_str(),
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// The conversation the interactive mode draws.
#[derive(Default)]
pub struct ChatViewport {
    entries: Vec<Entry>,
    /// The components behind [`Entry::Notice`], in the order they were appended.
    notices: Vec<SharedComponent>,
    cwd: String,
    steering: Vec<String>,
    follow_up: Vec<String>,
    hide_thinking: bool,
    tools_expanded: bool,
    /// Whether the last assistant entry is still growing; `AssistantMessageView` shows its cursor.
    streaming: bool,
    /// `setHiddenThinkingLabel`: the text a collapsed thinking block shows instead of its body.
    /// `None` keeps the component's own default.
    hidden_thinking_label: Option<String>,
    /// `bugReportHintShown`: the `/bug` suggestion is added once per session.
    bug_report_hint_shown: bool,
    /// `installChangeWarningShown`: the "install changed under you" warning is added once, and
    /// suppresses the `/bug` hint when it fires.
    install_change_warning_shown: bool,
}

impl ChatViewport {
    /// An empty transcript.
    #[must_use]
    pub fn new() -> Self {
        Self::with_cwd(
            std::env::current_dir()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        )
    }

    /// Creates a transcript bound to the session's working directory.
    #[must_use]
    pub fn with_cwd(cwd: String) -> Self {
        Self {
            cwd,
            ..Self::default()
        }
    }

    /// The entries in order, for a host that needs their text.
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Whether a response is being streamed.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Toggles whether assistant thinking blocks are collapsed.
    pub fn toggle_thinking(&mut self) {
        self.hide_thinking = !self.hide_thinking;
    }

    /// Toggles expanded tool results.
    pub fn toggle_tools(&mut self) {
        self.tools_expanded = !self.tools_expanded;
    }

    /// `setHiddenThinkingLabel`: the label a collapsed thinking block shows, or `None` for the
    /// component's default.
    pub fn set_hidden_thinking_label(&mut self, label: Option<String>) {
        self.hidden_thinking_label = label;
    }

    /// Adds the prompt the user just submitted.
    pub fn push_user(&mut self, text: impl Into<String>) {
        self.entries.push(Entry::User(text.into()));
        self.streaming = false;
    }

    /// Adds a status line, without a spacer (the `/bug` hint is one).
    pub fn push_info(&mut self, text: impl Into<String>) {
        self.entries.push(Entry::Info(text.into()));
    }

    /// Adds a two-tone status line: an accent confirmation and a muted detail under it.
    pub fn push_info_pair(&mut self, accent: impl Into<String>, muted: impl Into<String>) {
        self.entries.push(Entry::InfoPair {
            accent: accent.into(),
            muted: muted.into(),
        });
    }

    /// Adds an error line the way `showError` draws one: a blank line, then the message.
    pub fn push_error(&mut self, text: impl Into<String>) {
        self.entries.push(Entry::Error(text.into()));
    }

    /// Adds `showExtensionError`'s block: the failure line, then the handler's stack under it.
    ///
    /// Unlike [`Self::push_error`] there is no spacer: the original appends the row to the chat as it
    /// is, which is why a handler that fails at startup reads as part of the notice list above it.
    pub fn push_extension_failure(
        &mut self,
        message: impl Into<String>,
        stack: Option<Vec<String>>,
    ) {
        self.entries.push(Entry::ExtensionFailure {
            message: message.into(),
            stack: stack.filter(|lines| !lines.is_empty()),
        });
    }

    /// Adds an extension-injected message, `dpi.sendMessage` with `display: true`.
    /// Adds an extension-injected message, with the tree its renderer answered when it has one.
    pub fn push_custom_message(
        &mut self,
        custom_type: impl Into<String>,
        text: impl Into<String>,
        tree: Option<dpi_ai_core::JsonValue>,
    ) {
        self.entries.push(Entry::CustomMessage {
            custom_type: custom_type.into(),
            text: text.into(),
            tree,
        });
    }

    /// Adds an entry an extension appended, with the tree its entry renderer answered.
    pub fn push_custom_entry(
        &mut self,
        custom_type: impl Into<String>,
        tree: Option<dpi_ai_core::JsonValue>,
    ) {
        self.entries.push(Entry::CustomEntry {
            custom_type: custom_type.into(),
            tree,
        });
    }

    /// Adds a warning line the way `showWarning` draws one: a blank line, then the message.
    pub fn push_warning(&mut self, text: impl Into<String>) {
        self.entries.push(Entry::Warning(text.into()));
    }

    /// Adds an accent confirmation with a blank line above and below, the original's
    /// `Spacer(1)` + `ThemedText(text, 1, 1)` in the accent colour (`/new`).
    pub fn push_accent_notice(&mut self, text: impl Into<String>) {
        self.entries.push(Entry::AccentNotice(text.into()));
    }

    /// Adds an extension's notification line, the way `showStatus` adds one.
    ///
    /// Consecutive notifications collapse into the line already there - the original replaces the
    /// text it last wrote rather than appending - so a command that reports three things leaves one
    /// line showing the newest.
    pub fn push_extension_status(&mut self, text: impl Into<String>) {
        if let Some(Entry::ExtensionStatus(existing)) = self.entries.last_mut() {
            *existing = text.into();
            return;
        }
        self.entries.push(Entry::ExtensionStatus(text.into()));
    }

    /// Appends a startup notice, the original's `chatContainer.addChild` for a status line.
    ///
    /// These belong to the transcript rather than to a block above it: on a resume the original's
    /// notices land under the replayed conversation, because they are added after it.
    pub fn push_notice(&mut self, component: SharedComponent) {
        let index = self.notices.len();
        self.notices.push(component);
        self.entries.push(Entry::Notice(index));
    }

    /// Prepends startup notices, for the ones the original adds before the session is replayed.
    ///
    /// The managed-tool statuses are drawn above a resumed conversation; the tmux warning, which the
    /// original emits later in startup, is appended below it. Both are `chatContainer.addChild`
    /// calls in the original, at two different moments, and the order they leave is observable.
    pub fn push_notices_front(&mut self, components: Vec<SharedComponent>) {
        for component in components.into_iter().rev() {
            let index = self.notices.len();
            self.notices.push(component);
            self.entries.insert(0, Entry::Notice(index));
        }
    }

    /// Drops every startup notice, which `/reload` does by re-running the notice pass.
    pub fn clear_notices(&mut self) {
        self.entries
            .retain(|entry| !matches!(entry, Entry::Notice(_)));
        self.notices.clear();
    }

    /// Adds a plain-text tool message.
    pub fn push_tool(&mut self, text: impl Into<String>) {
        self.entries.push(Entry::Tool(text.into()));
    }

    /// `maybeSuggestBugReport`: after a finished error, point the user at `/bug` once.
    ///
    /// Three cases are not a bug report's business: a retryable failure (the retry layer owns it), an
    /// abort or cancel (the user ended it), and an install that changed under the running process -
    /// whose own warning is the useful one.
    ///
    /// Returns whether a line was added, which is what makes the host request a frame.
    fn maybe_suggest_bug_report(&mut self, message: &dpi_ai_core::AssistantMessage) -> bool {
        if message.stop_reason != dpi_ai_core::StopReason::Error {
            return false;
        }
        if dpi_ai::agent_loop_helpers::is_retryable_assistant_error(message) {
            return false;
        }
        if names_abort_or_cancel(message.error_message.as_deref().unwrap_or("")) {
            return false;
        }
        if self.maybe_show_install_change_warning() {
            return false;
        }
        if self.bug_report_hint_shown {
            return false;
        }
        self.bug_report_hint_shown = true;
        self.push_info(format!(
            "If this looks like a {} bug, /bug sends a report to the developers.",
            crate::config::DEFAULT_APP_NAME
        ));
        true
    }

    /// `maybeShowInstallChangeWarning`: whether the install changed while this process ran.
    ///
    /// Reports once, and returns `true` on every later call too, because the original's flag is
    /// checked before the detection: a second error must not also draw the `/bug` hint.
    ///
    /// The original names the resume command when the session is persisted; this component has no
    /// session manager, so it uses the fallback sentence the original uses when there is none.
    fn maybe_show_install_change_warning(&mut self) -> bool {
        if self.install_change_warning_shown {
            return true;
        }
        let change = startup_package_json_path().and_then(|path| {
            crate::config::detect_install_change(Some(&path), crate::config::DEFAULT_VERSION)
        });
        let Some(change) = change else {
            return false;
        };
        self.install_change_warning_shown = true;
        let cause = match change {
            crate::config::InstallChange::Updated { version } => format!(
                "{} was updated to {version} while this session was running ({})",
                crate::config::DEFAULT_APP_NAME,
                crate::config::DEFAULT_VERSION
            ),
            crate::config::InstallChange::Removed => format!(
                "The {} installation this session runs from was removed or replaced",
                crate::config::DEFAULT_APP_NAME
            ),
        };
        self.push_info(format!(
            "{cause}. Features that load code on demand can fail until restart. Restart {}.",
            crate::config::DEFAULT_APP_NAME
        ));
        true
    }

    /// Restores the visible conversation from the selected session branch.
    pub fn restore(&mut self, branch: &[SessionEntry]) {
        for entry in branch {
            match entry {
                SessionEntry::Message { message, .. } => {
                    // A bash execution is a custom message, which `as_message` does not answer: it is
                    // recognised by its role so a reloaded transcript keeps the block the user ran.
                    if let Some(bash) = BashExecutionMessage::from_agent_message(message) {
                        self.entries.push(Entry::Bash(bash));
                        continue;
                    }
                    match message.as_message() {
                        Some(dpi_ai_core::Message::User(_)) => {
                            self.on_agent_event(&AgentEvent::MessageStart {
                                message: message.clone(),
                            });
                        }
                        Some(dpi_ai_core::Message::Assistant(assistant)) => {
                            self.entries
                                .push(Entry::Assistant(AssistantMessageSnapshot::of(assistant)));
                            for block in &assistant.content {
                                if let dpi_ai_core::content::AssistantContent::ToolCall(call) =
                                    block
                                {
                                    self.entries.push(Entry::ToolExecution {
                                        id: call.id.clone(),
                                        name: call.name.clone(),
                                        args: dpi_ai_core::JsonValue::Object(
                                            call.arguments.clone(),
                                        ),
                                        result: None,
                                        partial: true,
                                    });
                                }
                            }
                        }
                        Some(dpi_ai_core::Message::ToolResult(result)) => {
                            let value = dpi_agent::AgentToolResult {
                                content: result.content.clone(),
                                details: result.details.clone(),
                                usage: result.usage.clone(),
                                is_error: Some(result.is_error),
                                ..Default::default()
                            };
                            if !self.update_tool(
                                &result.tool_call_id,
                                &value,
                                result.is_error,
                                result.duration_ms.map(|n| n.get()),
                                false,
                            ) {
                                self.push_tool(format!(
                                    "{} {}",
                                    result.tool_name,
                                    value.text_content()
                                ));
                            }
                        }
                        _ => {}
                    }
                }
                SessionEntry::Compaction {
                    id,
                    summary,
                    tokens_before,
                    timestamp_ms,
                    ..
                } => {
                    let mut component = CompactionSummaryMessageComponent::new(
                        CompactionSummaryMessage {
                            summary: summary.clone(),
                            tokens_before: *tokens_before,
                            timestamp: dpi_ai_core::JsNumber::new(*timestamp_ms),
                        },
                        None,
                        1,
                        Vec::new(),
                        Some(id.clone()),
                        None,
                    );
                    component.set_expanded(self.tools_expanded);
                    self.push_notice(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
                    self.push_notice(Rc::new(RefCell::new(component)) as SharedComponent);
                }
                SessionEntry::BranchSummary {
                    id,
                    summary,
                    timestamp_ms,
                    ..
                } => {
                    let mut component = BranchSummaryMessageComponent::new(
                        BranchSummaryMessage {
                            summary: summary.clone(),
                            from_id: None,
                            timestamp: dpi_ai_core::JsNumber::new(*timestamp_ms),
                        },
                        None,
                        1,
                        Vec::new(),
                        Some(id.clone()),
                        None,
                    );
                    component.set_expanded(self.tools_expanded);
                    self.push_notice(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
                    self.push_notice(Rc::new(RefCell::new(component)) as SharedComponent);
                }
                _ => {}
            }
        }
        self.streaming = false;
    }

    /// Replaces the visible conversation after navigating to another branch.
    pub fn replace_branch(&mut self, branch: &[SessionEntry]) {
        self.entries.clear();
        self.restore(branch);
    }

    /// Reduces one session event into the transcript.
    ///
    /// Returns whether the transcript changed, so a host only requests a frame when it did.
    pub fn on_event(&mut self, event: &AgentSessionEvent) -> bool {
        match event {
            AgentSessionEvent::Agent { event, .. } => self.on_agent_event(event),
            AgentSessionEvent::QueueUpdate {
                steering,
                follow_up,
            } => {
                if self.steering == *steering && self.follow_up == *follow_up {
                    return false;
                }
                self.steering.clone_from(steering);
                self.follow_up.clone_from(follow_up);
                true
            }
            AgentSessionEvent::AgentSettled { aborted: true } => {
                // The abort itself is the assistant message's `message_end`, which draws
                // `Operation aborted`; the original adds no line of its own when a run settles
                // cancelled.
                self.streaming = false;
                true
            }
            // The wait before a retry is drawn by the editor's status indicator, not written into
            // the transcript: `interactive-mode.ts` shows a `RetryStatusIndicator` and adds no line.
            AgentSessionEvent::AutoRetryStart { .. } => {
                let was_streaming = self.streaming;
                self.streaming = false;
                was_streaming
            }
            AgentSessionEvent::AutoRetryEnd {
                success,
                attempt,
                final_error,
            } => {
                if *success {
                    return false;
                }
                // `showError("Retry failed after N attempts: ...")`, which renders the error prefix.
                self.push_error(format!(
                    "Error: Retry failed after {attempt} attempts: {}",
                    final_error.as_deref().unwrap_or("Unknown error")
                ));
                true
            }
            // Compaction draws a spinner in the editor's indicator slot and writes nothing into the
            // transcript; the summary itself arrives as a session entry.
            AgentSessionEvent::CompactionStart { .. } => false,
            AgentSessionEvent::CompactionEnd {
                result,
                error_message,
                ..
            } => {
                // A failed compaction is reported (`showError(event.errorMessage)`), a successful one
                // only clears the spinner. The message already says which kind failed and why.
                if result.is_none()
                    && let Some(message) = error_message
                {
                    self.push_error(format!("Error: {message}"));
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    /// Reduces one agent event. Kept separate so the session's own events do not bury the match.
    fn on_agent_event(&mut self, event: &AgentEvent) -> bool {
        match event {
            AgentEvent::MessageStart { message } => {
                if let Some(dpi_ai_core::Message::User(user)) = message.as_message() {
                    let text = match &user.content {
                        dpi_ai_core::message::UserContent::Text(text) => text.clone(),
                        dpi_ai_core::message::UserContent::Blocks(blocks) => blocks
                            .iter()
                            .filter_map(|block| match block {
                                dpi_ai_core::content::UserContentBlock::Text(text) => {
                                    Some(text.text.as_str())
                                }
                                dpi_ai_core::content::UserContentBlock::Image(_) => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    };
                    self.push_user(text);
                    return true;
                }
                let Some(assistant) = message.as_assistant() else {
                    return false;
                };
                self.entries
                    .push(Entry::Assistant(AssistantMessageSnapshot::of(assistant)));
                self.streaming = true;
                true
            }
            AgentEvent::MessageUpdate {
                assistant_message_event,
                ..
            } => {
                let Some(partial) = assistant_message_event.partial() else {
                    return false;
                };
                self.update_assistant(partial, true)
            }
            AgentEvent::MessageEnd { message } => {
                let Some(assistant) = message.as_assistant() else {
                    return false;
                };
                // `message_end` gives an aborted turn its label: the original replaces `errorMessage`
                // with `Operation aborted` before the component draws it, because the provider's own
                // text is the bare `Request aborted`.
                let assistant = if assistant.stop_reason == dpi_ai_core::StopReason::Aborted {
                    let mut assistant = assistant.clone();
                    assistant.error_message = Some("Operation aborted".to_owned());
                    assistant
                } else {
                    assistant.clone()
                };
                let update = self.update_assistant(&assistant, false);
                self.streaming = false;
                // `maybeSuggestBugReport` runs on the message that reached the transcript, and only a
                // finished one: an error a retry can still fix, or an abort, is not a bug.
                let hinted = self.maybe_suggest_bug_report(&assistant);
                update || hinted
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                self.entries.push(Entry::ToolExecution {
                    id: tool_call_id.clone(),
                    name: tool_name.clone(),
                    args: args.clone(),
                    result: None,
                    partial: true,
                });
                true
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                partial_result,
                ..
            } => self.update_tool(tool_call_id, partial_result, false, None, true),
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                duration_ms,
                ..
            } => self.update_tool(
                tool_call_id,
                result,
                *is_error,
                duration_ms.map(|n| n.get()),
                false,
            ),
            _ => false,
        }
    }

    fn update_tool(
        &mut self,
        id: &str,
        value: &dpi_agent::AgentToolResult,
        is_error: bool,
        duration_ms: Option<f64>,
        is_partial: bool,
    ) -> bool {
        for entry in self.entries.iter_mut().rev() {
            if let Entry::ToolExecution {
                id: call_id,
                result,
                partial,
                ..
            } = entry
            {
                if call_id == id && *partial {
                    *result = Some(ToolExecutionResult {
                        content: value.content.clone(),
                        details: value.details.clone(),
                        is_error,
                        duration_ms,
                    });
                    *partial = is_partial;
                    return true;
                }
            }
        }
        false
    }

    /// Replaces the tail assistant entry, creating one if a provider skipped `message_start`.
    fn update_assistant(&mut self, message: &AssistantMessage, streaming: bool) -> bool {
        let snapshot = AssistantMessageSnapshot::of(message);
        let index = if self.streaming {
            self.entries
                .iter()
                .rposition(|entry| matches!(entry, Entry::Assistant(_)))
        } else {
            self.entries.len().checked_sub(1)
        };
        match index.and_then(|index| self.entries.get_mut(index)) {
            Some(Entry::Assistant(previous)) => {
                let changed = *previous != snapshot;
                *previous = snapshot;
                changed || streaming != self.streaming
            }
            _ => {
                self.entries.push(Entry::Assistant(snapshot));
                self.streaming = streaming;
                true
            }
        }
    }

    /// The components to mount, in transcript order, with a blank line between turns.
    #[must_use]
    pub fn children(&self) -> Vec<SharedComponent> {
        let theme = current_theme();
        let mut out: Vec<SharedComponent> = Vec::new();
        let streaming_index = self
            .streaming
            .then(|| {
                self.entries
                    .iter()
                    .rposition(|entry| matches!(entry, Entry::Assistant(_)))
            })
            .flatten();
        for (index, entry) in self.entries.iter().enumerate() {
            if index > 0 {
                // The original puts a blank line before every user message whose `chatContainer`
                // already has children (`addMessage`'s `user` case); the ported components carry
                // their own vertical padding, which is why the other entries are 0 apart.
                let gap = match entry {
                    Entry::User(_) => 1,
                    _ => 0,
                };
                out.push(
                    std::rc::Rc::new(std::cell::RefCell::new(Spacer::new(gap))) as SharedComponent
                );
            }
            // `showError`, `showWarning` and `showStatus` each open a spacer of their own before the
            // line, on top of any gap the entry above it already contributed. An extension's
            // `ctx.ui.notify` arrives through one of the three, so its line sits under a blank one
            // exactly as the original draws it.
            if matches!(
                entry,
                Entry::Error(_) | Entry::Warning(_) | Entry::ExtensionStatus(_)
            ) {
                out.push(
                    std::rc::Rc::new(std::cell::RefCell::new(Spacer::new(1))) as SharedComponent
                );
            }
            out.push(component_of(
                entry,
                &self.notices,
                &theme,
                streaming_index == Some(index),
                self.hide_thinking,
                self.tools_expanded,
                &self.cwd,
                self.hidden_thinking_label.as_deref(),
            ));
        }
        out
    }

    /// Adds a finished `!`/`!!` command to the transcript.
    ///
    /// The original moves the completed `BashExecution` component from the area under the editor into
    /// the chat; the port re-renders it from the message, so a reload and a live run draw the same
    /// block.
    pub fn push_bash(&mut self, message: BashExecutionMessage) {
        self.entries.push(Entry::Bash(message));
    }

    /// The queued messages shown between the transcript and the editor.
    #[must_use]
    pub fn pending_children(&self) -> Vec<SharedComponent> {
        if self.steering.is_empty() && self.follow_up.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<SharedComponent> = vec![Rc::new(RefCell::new(Spacer::new(1)))];
        let theme = current_theme();
        for (label, messages) in [("Steering", &self.steering), ("Follow-up", &self.follow_up)] {
            for message in messages {
                out.push(Rc::new(RefCell::new(TruncatedText::new(
                    theme.fg("dim", &format!("{label}: {message}")),
                    1,
                    0,
                ))));
            }
        }
        let key = crate::modes::interactive::components::keybinding_hints::key_text(
            "app.message.dequeue",
        );
        out.push(Rc::new(RefCell::new(TruncatedText::new(
            theme.fg("dim", &format!("↳ {key} to edit all queued messages")),
            1,
            0,
        ))));
        out
    }

    /// The transcript as plain lines, for tests and for a non-TTY caller.
    #[must_use]
    pub fn render(&self, width: usize) -> Vec<String> {
        self.children()
            .iter()
            .flat_map(|child| child.borrow().render(width))
            .collect()
    }
}

/// One entry's component.
// Eight: the original's `component_of` equivalent takes the entry, the notice table, the theme,
// the streaming flag, expansion, hidden-thinking label, cwd and the notice index. Bundling them in a
// struct here would only move the list.
#[allow(clippy::too_many_arguments)]
fn component_of(
    entry: &Entry,
    notices: &[SharedComponent],
    theme: &std::sync::Arc<Theme>,
    streaming: bool,
    hide_thinking: bool,
    tools_expanded: bool,
    cwd: &str,
    hidden_thinking_label: Option<&str>,
) -> SharedComponent {
    match entry {
        Entry::User(text) => user_entry_component(text, theme, tools_expanded),
        Entry::Assistant(snapshot) => {
            let mut view = AssistantMessageView::with_theme(std::sync::Arc::clone(theme));
            view.set_hide_thinking_block(hide_thinking);
            if let Some(label) = hidden_thinking_label {
                view.set_hidden_thinking_label(label);
            }
            view.update(snapshot.clone(), streaming);
            std::rc::Rc::new(std::cell::RefCell::new(view)) as SharedComponent
        }
        Entry::Bash(message) => {
            let mut component = BashExecution::new(
                message.command.clone(),
                std::sync::Arc::clone(theme),
                None,
                message.exclude_from_context,
                1,
            );
            if !message.output.is_empty() {
                component.append_output(&message.output);
            }
            // The stored entry keeps a flag, not the truncation result. Only `truncated` is read by
            // the renderer, so the rest are the empty result's values.
            let truncation = message
                .truncated
                .then(|| crate::truncate::TruncationResult {
                    content: String::new(),
                    truncated: true,
                    truncated_by: None,
                    total_lines: 0,
                    total_bytes: 0,
                    output_lines: 0,
                    output_bytes: 0,
                    last_line_partial: false,
                    first_line_exceeds_limit: false,
                    max_lines: 0,
                    max_bytes: 0,
                });
            component.set_complete(BashCompletion {
                exit_code: message.exit_code.map(|code| code as i32),
                cancelled: message.cancelled,
                truncation,
                full_output_path: message.full_output_path.clone(),
                full_output_error: message.full_output_error.clone(),
            });
            Rc::new(RefCell::new(component)) as SharedComponent
        }
        Entry::Tool(text) => {
            let color = theme.fg("toolTitle", text);
            std::rc::Rc::new(std::cell::RefCell::new(Text::new(
                format!("  {color}"),
                1,
                0,
                None,
            ))) as SharedComponent
        }
        Entry::ToolExecution {
            id,
            name,
            args,
            result,
            partial,
        } => {
            let mut component = ToolExecutionComponent::new(
                name,
                id,
                args.clone(),
                ToolExecutionOptions::default(),
                ToolRendererEntry::builtin(name),
                None,
                cwd,
            );
            component.set_args_complete();
            component.mark_execution_started();
            component.set_expanded(tools_expanded);
            if let Some(result) = result {
                component.update_result(result.clone(), *partial);
            }
            Rc::new(RefCell::new(component)) as SharedComponent
        }
        // One column of padding and no literal prefix: the original adds these lines as
        // `new ThemedText(text, this.outputPad, 0)`, which is one space. Two extra columns put the
        // `/bug` hint and the error lines at different indents from the original's.
        Entry::Info(text) => {
            let color = theme.fg("warning", text);
            std::rc::Rc::new(std::cell::RefCell::new(Text::new(color, 1, 0, None)))
                as SharedComponent
        }
        // `/debug`: `addChild(new Spacer(1))` and then one `ThemedText` with padding (1, 1), so the
        // confirmation and the path under it are two adjacent lines, one blank line above them.
        // A startup notice: the component the startup pass built, drawn where it was appended.
        Entry::Notice(index) => notices.get(*index).map_or_else(
            || {
                std::rc::Rc::new(std::cell::RefCell::new(Text::new(
                    String::new(),
                    0,
                    0,
                    None,
                ))) as SharedComponent
            },
            std::rc::Rc::clone,
        ),
        Entry::AccentNotice(text) => {
            let mut block = VStack::new(Vec::new(), 0);
            block.add_child(
                std::rc::Rc::new(std::cell::RefCell::new(Spacer::new(1))) as SharedComponent
            );
            block.add_child(std::rc::Rc::new(std::cell::RefCell::new(Text::new(
                theme.fg("accent", text),
                1,
                1,
                None,
            ))) as SharedComponent);
            std::rc::Rc::new(std::cell::RefCell::new(block)) as SharedComponent
        }
        Entry::InfoPair { accent, muted } => {
            let text = format!(
                "{}\n{}",
                theme.fg("accent", accent),
                theme.fg("muted", muted)
            );
            let mut block = VStack::new(Vec::new(), 0);
            block.add_child(
                std::rc::Rc::new(std::cell::RefCell::new(Spacer::new(1))) as SharedComponent
            );
            block.add_child(
                std::rc::Rc::new(std::cell::RefCell::new(Text::new(text, 1, 1, None)))
                    as SharedComponent,
            );
            std::rc::Rc::new(std::cell::RefCell::new(block)) as SharedComponent
        }
        // `showError`: the message in the error colour with one column of padding. Its leading spacer
        // is added by `children()`, next to every other entry's gap.
        Entry::CustomMessage {
            custom_type,
            text,
            tree,
        } => match tree.as_ref().and_then(|tree| {
            crate::extensions::js::extension_render_tree::component_from_render_tree_json(
                &tree.to_json_text(),
            )
        }) {
            // `registerMessageRenderer`'s row, drawn from the extension's own component tree; the
            // text is what falls back when it has no opinion. The component keeps the box's leading
            // spacer, which is what separates the row from the message above it - the renderer's own
            // component carries no padding of its own unless it asked for some.
            Some(component) => {
                let mut stack = VStack::new(Vec::new(), 0);
                stack.add_child(std::rc::Rc::new(std::cell::RefCell::new(Spacer::new(1))));
                stack.add_child(component);
                std::rc::Rc::new(std::cell::RefCell::new(stack)) as SharedComponent
            }
            None => custom_message_component(custom_type, text, theme),
        },
        Entry::CustomEntry { custom_type, tree } => match tree.as_ref().and_then(|tree| {
            crate::extensions::js::extension_render_tree::component_from_render_tree_json(
                &tree.to_json_text(),
            )
        }) {
            Some(component) => {
                let mut stack = VStack::new(Vec::new(), 0);
                stack.add_child(std::rc::Rc::new(std::cell::RefCell::new(Spacer::new(1))));
                stack.add_child(component);
                std::rc::Rc::new(std::cell::RefCell::new(stack)) as SharedComponent
            }
            // No renderer: the entry is TUI-only data with nothing to draw, so it is a label-only
            // row rather than invisible, which is how a broken renderer stays visible.
            None => std::rc::Rc::new(std::cell::RefCell::new(Text::new(
                theme.fg("customMessageLabel", &format!("[{custom_type}]")),
                1,
                0,
                None,
            ))) as SharedComponent,
        },
        Entry::Warning(text) => {
            let color = theme.fg("warning", text);
            std::rc::Rc::new(std::cell::RefCell::new(Text::new(color, 1, 0, None)))
                as SharedComponent
        }
        Entry::Error(text) => {
            let color = theme.fg("error", text);
            std::rc::Rc::new(std::cell::RefCell::new(Text::new(color, 1, 0, None)))
                as SharedComponent
        }
        // `showStatus`: `new ThemedText(() => theme.fg("dim", message), 1, 0)` - one column of
        // padding, no literal prefix. Its leading spacer is added by `children()`, with the error and
        // warning lines'.
        Entry::ExtensionStatus(text) => {
            let color = theme.fg("dim", text);
            std::rc::Rc::new(std::cell::RefCell::new(Text::new(color, 1, 0, None)))
                as SharedComponent
        }
        // `showExtensionError`: the message in the error colour, and the handler's stack under it,
        // dim, two cells in and trimmed. Both are one-space padded texts, so a wrapped stack line
        // loses the two-cell indent exactly as the original's `ThemedText` does, and no spacer
        // separates them: the original adds the two components back to back.
        Entry::ExtensionFailure { message, stack } => {
            let mut block = VStack::new(Vec::new(), 0);
            block.add_child(std::rc::Rc::new(std::cell::RefCell::new(Text::new(
                theme.fg("error", message),
                1,
                0,
                None,
            ))) as SharedComponent);
            if let Some(lines) = stack {
                let text = lines
                    .iter()
                    .map(|line| format!("  {line}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                block.add_child(std::rc::Rc::new(std::cell::RefCell::new(Text::new(
                    theme.fg("dim", &text),
                    1,
                    0,
                    None,
                ))) as SharedComponent);
            }
            std::rc::Rc::new(std::cell::RefCell::new(block)) as SharedComponent
        }
    }
}

/// `CustomMessageComponent`: the `[type]` label and the body inside a one-row, one-column box.
///
/// The box draws its background in the original, which this carries as the label's and body's own
/// foreground colours; the plain-text shape - blank line, label, blank line, body, blank line - is
/// what a frame comparison sees.
fn custom_message_component(
    custom_type: &str,
    text: &str,
    theme: &std::sync::Arc<Theme>,
) -> SharedComponent {
    let label = theme.fg("customMessageLabel", &format!("[{custom_type}]"));
    let body = theme.fg("customMessageText", text);
    let mut stack = VStack::new(Vec::new(), 0);
    // The component's own leading spacer, then the box's top padding row.
    stack.add_child(std::rc::Rc::new(std::cell::RefCell::new(Spacer::new(1))));
    stack.add_child(std::rc::Rc::new(std::cell::RefCell::new(Spacer::new(1))));
    stack.add_child(std::rc::Rc::new(std::cell::RefCell::new(Text::new(
        label, 1, 0, None,
    ))));
    stack.add_child(std::rc::Rc::new(std::cell::RefCell::new(Spacer::new(1))));
    stack.add_child(std::rc::Rc::new(std::cell::RefCell::new(Text::new(
        body, 1, 0, None,
    ))));
    // The box's bottom padding row.
    stack.add_child(std::rc::Rc::new(std::cell::RefCell::new(Spacer::new(1))));
    std::rc::Rc::new(std::cell::RefCell::new(stack)) as SharedComponent
}

/// One prompt, drawn the way the original's `addMessage` draws a `user` message.
///
/// A `/skill:name` prompt reaches the transcript as the expanded `<skill …>` block, and the original
/// shows that block as the collapsible `[skill] name (ctrl+o to expand)` badge with the typed
/// arguments below it (`skill-invocation-message.ts`), not as the skill body. Without the split the
/// transcript prints whatever the skill file says, which is what `/help` looked like: it
/// autocompletes to `/skill:ponytail-help` in both binaries.
fn user_entry_component(
    text: &str,
    theme: &std::sync::Arc<Theme>,
    tools_expanded: bool,
) -> SharedComponent {
    let Some(block) = parse_skill_block(text) else {
        return Rc::new(RefCell::new(UserMessage::with_theme(
            text.to_owned(),
            std::sync::Arc::clone(theme),
        ))) as SharedComponent;
    };
    let user_message = block.user_message.clone();
    let mut skill = SkillInvocationMessageComponent::new(block, None, 1, Vec::new(), None, None);
    skill.set_expanded(tools_expanded);
    let skill: SharedComponent = Rc::new(RefCell::new(skill));
    let Some(user_message) = user_message else {
        return skill;
    };
    let mut container = Container::new();
    container.add_child(skill);
    container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
    container.add_child(Rc::new(RefCell::new(UserMessage::with_theme(
        user_message,
        std::sync::Arc::clone(theme),
    ))) as SharedComponent);
    Rc::new(RefCell::new(container)) as SharedComponent
}

/// The package.json this process started from, resolved once.
///
/// The original pins the path at import time so a deleted install is not walked past to an unrelated
/// `package.json` higher up; this resolves on first use instead, which is the first error rather than
/// startup. `None` when the running binary has no package.json at all (a static build), which is the
/// case `detectInstallChange` answers `undefined` for.
fn startup_package_json_path() -> Option<std::path::PathBuf> {
    static PATH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let path = crate::config::get_package_json_path(&crate::config::get_package_dir(""));
        let path = std::path::PathBuf::from(path);
        path.is_file().then_some(path)
    })
    .clone()
}

/// `/\b(?:abort(?:ed)?|cancel(?:l?ed)?)\b/i`: an error the user caused is not a bug.
///
/// Word boundaries, not substrings: an error naming `cancellation_reason` in a URL is still an error,
/// while `aborted` and `cancelled` are the two spellings the providers use.
fn names_abort_or_cancel(text: &str) -> bool {
    const ABORT_OR_CANCEL: [&str; 5] = ["abort", "aborted", "cancel", "canceled", "cancelled"];
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .any(|word| {
            let lowered = word.to_ascii_lowercase();
            ABORT_OR_CANCEL.contains(&lowered.as_str())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_tui::components::basic::Container;
    use dpi_tui::layout_node::LayoutNode;

    fn text_box(label: &str) -> SharedComponent {
        Rc::new(RefCell::new(Text::new(label.to_owned(), 0, 0, None))) as SharedComponent
    }

    #[test]
    fn transcript_components_use_the_supplied_theme() {
        let theme = std::sync::Arc::new(
            crate::modes::interactive::theme::theme::theme_by_name(
                "light",
                dpi_tui::colors::TerminalColorMode::Truecolor,
            )
            .unwrap(),
        );
        let user = component_of(
            &Entry::User("question".into()),
            &[],
            &theme,
            false,
            false,
            false,
            ".",
            None,
        );
        let rendered = user.borrow().render(80).join("\n");
        assert!(rendered.contains(theme.bg_ansi("userMessageBg").unwrap()));
        let info = component_of(
            &Entry::Info("notice".into()),
            &[],
            &theme,
            false,
            false,
            false,
            ".",
            None,
        );
        let rendered = info.borrow().render(80).join("\n");
        assert!(rendered.contains(theme.fg_ansi("warning").unwrap()));
    }

    /// The plain text of a component's lines, with SGR sequences removed.
    fn plain_text(lines: &[String]) -> String {
        lines
            .iter()
            .map(|line| {
                let mut out = String::new();
                let mut chars = line.chars();
                while let Some(character) = chars.next() {
                    if character == '\u{1b}' {
                        for next in chars.by_ref() {
                            if next.is_ascii_alphabetic() {
                                break;
                            }
                        }
                        continue;
                    }
                    out.push(character);
                }
                out
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_compaction_entry_draws_the_summary_card_not_a_plain_line() {
        // `interactive-mode.ts` replays a compaction boundary as `CompactionSummaryMessageComponent`
        // (the boxed `[compaction]` card); a plain "Context compacted: ..." line is a different
        // presentation, and the card is what the original draws on resume.
        let mut viewport = ChatViewport::with_cwd(".".to_owned());
        viewport.restore(&[SessionEntry::Compaction {
            id: "c1".to_owned(),
            timestamp_ms: 0.0,
            summary: "earlier turns, summarised".to_owned(),
            tokens_before: 42_000,
            usage: None,
        }]);
        let rendered = viewport
            .children()
            .iter()
            .map(|child| plain_text(&child.borrow().render(80)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("compaction"),
            "the card's label is missing: {rendered:?}"
        );
        assert!(
            !rendered.contains("Context compacted:"),
            "the plain info line was drawn instead of the card: {rendered:?}"
        );
    }

    #[test]
    fn an_error_line_follows_a_warning_with_one_blank() {
        // `showWarning` then `showError`: each adds a `Spacer(1)`, so the two lines are one blank
        // apart. /export on a session with no file is the live case (the tmux warning, then the
        // failure), and at 110 columns the port had them adjacent.
        let mut viewport = ChatViewport::with_cwd(".".to_owned());
        viewport.push_info("Warning: tmux extended-keys is off.");
        viewport.push_error("Error: Failed to export session: nope.");
        let children = viewport.children();
        let mut lines = Vec::new();
        for child in &children {
            lines.extend(child.borrow().render(80));
        }
        // Each line is padded to the width and carries colour escapes, so compare the plain text of
        // the last three lines: the point of the test is the blank line between them.
        let plain: Vec<String> = lines
            .iter()
            .map(|line| {
                let mut out = String::new();
                let mut chars = line.chars();
                while let Some(character) = chars.next() {
                    if character == '\u{1b}' {
                        for next in chars.by_ref() {
                            if next.is_ascii_alphabetic() {
                                break;
                            }
                        }
                        continue;
                    }
                    out.push(character);
                }
                out.trim_end().to_owned()
            })
            .collect();
        assert_eq!(
            plain[plain.len() - 3..],
            [
                " Warning: tmux extended-keys is off.".to_owned(),
                String::new(),
                " Error: Failed to export session: nope.".to_owned(),
            ],
            "expected exactly one blank line between the warning and the error"
        );
    }

    /// The plain text of a viewport's children, escapes stripped, trailing padding trimmed.
    fn plain_lines(viewport: &ChatViewport) -> Vec<String> {
        let mut lines = Vec::new();
        for child in viewport.children() {
            lines.extend(child.borrow().render(80));
        }
        lines
            .iter()
            .map(|line| {
                let mut out = String::new();
                let mut chars = line.chars();
                while let Some(character) = chars.next() {
                    if character == '\u{1b}' {
                        for next in chars.by_ref() {
                            if next.is_ascii_alphabetic() {
                                break;
                            }
                        }
                        continue;
                    }
                    out.push(character);
                }
                out.trim_end().to_owned()
            })
            .collect()
    }

    #[test]
    fn an_extension_notification_sits_under_one_blank_line() {
        // `ctx.ui.notify(message, "info")` is `showStatus`: a `Spacer(1)` then the dim line. The
        // extension-command scenarios depend on this - the handler's only output is that line.
        let mut viewport = ChatViewport::with_cwd(".".to_owned());
        viewport.push_warning("Warning: tmux extended-keys is off.");
        viewport.push_extension_status("ZZPROBE-HANDLER-RAN args=[hi]");
        let plain = plain_lines(&viewport);
        assert_eq!(
            plain[plain.len() - 3..],
            [
                " Warning: tmux extended-keys is off.".to_owned(),
                String::new(),
                " ZZPROBE-HANDLER-RAN args=[hi]".to_owned(),
            ],
            "the status line sits under its own blank line with the original's single-space padding"
        );
    }

    #[test]
    fn consecutive_extension_notifications_replace_rather_than_append() {
        // `showStatus` reuses the spacer and text it last wrote, so two notifications in a row leave
        // one line showing the newest.
        let mut viewport = ChatViewport::with_cwd(".".to_owned());
        viewport.push_extension_status("first");
        viewport.push_extension_status("second");
        assert_eq!(viewport.entries().len(), 1);
        assert!(matches!(&viewport.entries()[0], Entry::ExtensionStatus(text) if text == "second"));
    }

    #[test]
    fn an_extension_injected_message_renders_its_label_then_body() {
        // `dpi.sendMessage({ customType, content, display: true })` is `CustomMessageComponent`: a
        // blank line, the bold `[type]` label, a blank line, the body.
        let mut viewport = ChatViewport::with_cwd(".".to_owned());
        viewport.push_custom_message("zzprobe", "ZZPROBE-CUSTOM-MESSAGE", None);
        let plain = plain_lines(&viewport);
        let body = plain
            .iter()
            .position(|line| line == " ZZPROBE-CUSTOM-MESSAGE")
            .expect("the body is drawn");
        assert_eq!(plain[body - 2], " [zzprobe]");
        assert_eq!(plain[body - 1], "");
        assert_eq!(plain[body - 3], "");
    }

    #[test]
    fn a_warning_line_opens_with_a_spacer_of_its_own() {
        // `showWarning` adds a `Spacer(1)` even when nothing precedes it, which is what separates a
        // notify warning from a plain status line.
        let mut viewport = ChatViewport::with_cwd(".".to_owned());
        viewport.push_warning("Warning: something");
        let plain = plain_lines(&viewport);
        assert_eq!(plain[0], "", "got {plain:?}");
        assert_eq!(plain[1], " Warning: something", "got {plain:?}");
    }

    #[test]
    fn a_skill_prompt_renders_as_the_collapsed_badge() {
        // `/help` autocompletes to `/skill:ponytail-help` in both binaries, so what the keypress
        // shows is the skill block. The original draws it as `[skill] name (ctrl+o to expand)` with
        // the typed arguments below, never as the skill body (`skill-invocation-message.ts`).
        let mut viewport = ChatViewport::new();
        viewport.push_user(crate::core::agent_session::skill::build_skill_block(
            "ponytail-help",
            "/s/ponytail-help/SKILL.md",
            "/s/ponytail-help",
            "export PONYTAIL_DEFAULT_MODE=ultra",
            "the docs",
        ));

        let collapsed = viewport.render(80).join("\n");
        assert!(collapsed.contains("[skill]"), "got {collapsed:?}");
        assert!(collapsed.contains("ponytail-help"), "got {collapsed:?}");
        assert!(collapsed.contains("to expand)"), "got {collapsed:?}");
        assert!(
            !collapsed.contains("export PONYTAIL_DEFAULT_MODE=ultra"),
            "the skill body belongs behind ctrl+o, got {collapsed:?}"
        );
        // The typed arguments are the user message the original renders under the badge.
        assert!(collapsed.contains("the docs"), "got {collapsed:?}");

        viewport.toggle_tools();
        let expanded = viewport.render(80).join("\n");
        assert!(
            expanded.contains("export PONYTAIL_DEFAULT_MODE=ultra"),
            "got {expanded:?}"
        );
    }

    #[test]
    fn a_prompt_that_merely_starts_with_a_skill_tag_stays_a_user_message() {
        // `parse_skill_block` only accepts the writer's whole grammar; text that merely begins with
        // the tag is a prompt and must not lose its body to a badge.
        let mut viewport = ChatViewport::new();
        viewport.push_user("<skill name=\"a\" location=\"b\">\nunterminated");
        let rendered = viewport.render(80).join("\n");
        assert!(!rendered.contains("[skill]"), "got {rendered:?}");
        assert!(rendered.contains("unterminated"), "got {rendered:?}");
    }

    #[test]
    fn restores_messages_and_matches_tool_results_by_call_id() {
        let mut assistant = dpi_ai_core::AssistantMessage::pending(
            dpi_ai_core::Api::from("test"),
            dpi_ai_core::ProviderId::from("test"),
            "model",
            dpi_ai_core::JsNumber::new(1.0),
        );
        assistant
            .content
            .push(dpi_ai_core::TextContent::new("thinking complete").into());
        assistant
            .content
            .push(dpi_ai_core::content::ToolCall::new("call", "read", Default::default()).into());
        let result = dpi_ai_core::ToolResultMessage {
            role: dpi_ai_core::message::ToolResultRole::ToolResult,
            tool_call_id: "call".into(),
            tool_name: "read".into(),
            content: vec![dpi_ai_core::TextContent::new("file contents").into()],
            details: None,
            usage: None,
            nested_calls: None,
            is_error: false,
            timestamp: dpi_ai_core::JsNumber::new(2.0),
            duration_ms: None,
            extra: Default::default(),
        };
        let branch = vec![
            SessionEntry::Message {
                id: "1".into(),
                message: dpi_agent::AgentMessage::user_text(
                    "question",
                    dpi_ai_core::JsNumber::new(0.0),
                ),
            },
            SessionEntry::Message {
                id: "2".into(),
                message: dpi_agent::AgentMessage::assistant(assistant),
            },
            SessionEntry::Message {
                id: "3".into(),
                message: dpi_agent::AgentMessage::tool_result(result),
            },
        ];
        let mut viewport = ChatViewport::new();
        viewport.restore(&branch);
        assert_eq!(viewport.entries().len(), 3);
        assert!(matches!(&viewport.entries()[0], Entry::User(text) if text == "question"));
        assert!(
            matches!(&viewport.entries()[2], Entry::ToolExecution { result: Some(result), partial: false, .. } if !result.is_error)
        );
        viewport.toggle_tools();
        assert!(viewport.render(80).join("\n").contains("file contents"));
        assert!(!viewport.is_streaming());
    }

    #[test]
    fn create_chat_viewport_wires_transcript_and_dock_entries() {
        let doc = Rc::new(RefCell::new(Container::new())) as SharedComponent;
        let viewport = create_chat_viewport(FullscreenChatViewportOptions {
            document: doc,
            pending_messages: text_box("pending"),
            status: text_box("status"),
            editor: text_box("editor"),
            footer: text_box("footer"),
            widgets_above: Some(text_box("above")),
            widgets_below: Some(text_box("below")),
            scrollbar: ScrollViewScrollbar::Auto,
            scrollbar_track_style: None,
            scrollbar_thumb_style: None,
        });

        assert!(viewport.transcript.borrow().primary);
        let root_ref = viewport.root.borrow();
        let node = root_ref.layout_node().expect("VStack exposes LayoutNode");
        let LayoutNode::Vertical(stack) = node else {
            panic!("expected vertical layout root");
        };
        assert_eq!(stack.entries.len(), 2);
        assert_eq!(stack.entries[0].basis, Some(0));
        assert_eq!(stack.entries[0].grow, 1);
        assert_eq!(stack.entries[0].min_size, 1);
        assert_eq!(stack.entries[1].basis, None);
        assert_eq!(stack.entries[1].grow, 0);

        let dock_ref = stack.entries[1].component.borrow();
        let Some(LayoutNode::Vertical(dock)) = dock_ref.layout_node() else {
            panic!("expected vertical dock stack");
        };
        assert_eq!(dock.entries.len(), 6);
        assert_eq!(dock.entries[3].min_size, 3);
    }

    #[test]
    fn create_chat_viewport_omits_optional_widgets_when_absent() {
        let viewport = create_chat_viewport(FullscreenChatViewportOptions {
            document: text_box("doc"),
            pending_messages: text_box("pending"),
            status: text_box("status"),
            editor: text_box("editor"),
            footer: text_box("footer"),
            widgets_above: None,
            widgets_below: None,
            scrollbar: ScrollViewScrollbar::Hidden,
            scrollbar_track_style: None,
            scrollbar_thumb_style: None,
        });

        let root_ref = viewport.root.borrow();
        let Some(LayoutNode::Vertical(stack)) = root_ref.layout_node() else {
            panic!("expected vertical layout root");
        };
        let dock_ref = stack.entries[1].component.borrow();
        let Some(LayoutNode::Vertical(dock)) = dock_ref.layout_node() else {
            panic!("expected vertical dock stack");
        };
        assert_eq!(dock.entries.len(), 4);
        assert_eq!(dock.entries[2].min_size, 3);
    }

    #[test]
    fn tool_results_update_the_matching_row() {
        let mut viewport = ChatViewport::new();
        for id in ["first", "second"] {
            assert!(viewport.on_agent_event(&AgentEvent::ToolExecutionStart {
                tool_call_id: id.to_owned(),
                tool_name: "custom".to_owned(),
                args: dpi_ai_core::JsonValue::Null,
            }));
        }
        assert!(viewport.on_agent_event(&AgentEvent::ToolExecutionUpdate {
            tool_call_id: "second".to_owned(),
            tool_name: "custom".to_owned(),
            args: dpi_ai_core::JsonValue::Null,
            partial_result: dpi_agent::AgentToolResult::text("working"),
        }));
        assert!(viewport.render(80).join("\n").contains("working"));
        assert!(viewport.on_agent_event(&AgentEvent::ToolExecutionEnd {
            tool_call_id: "second".to_owned(),
            tool_name: "custom".to_owned(),
            result: dpi_agent::AgentToolResult::text("finished"),
            is_error: true,
            duration_ms: None,
        }));
        assert_eq!(viewport.entries().len(), 2);
        let rendered = viewport.render(80).join("\n");
        assert!(rendered.contains("finished"));
        assert!(!rendered.contains("working"));
        assert!(matches!(
            &viewport.entries()[0],
            Entry::ToolExecution { result: None, .. }
        ));
        assert!(
            matches!(&viewport.entries()[1], Entry::ToolExecution { result: Some(result), partial: false, .. } if result.is_error)
        );
    }

    #[test]
    fn thinking_visibility_applies_to_existing_messages() {
        use crate::modes::interactive::components::assistant_message::Block;
        let mut viewport = ChatViewport::new();
        viewport
            .entries
            .push(Entry::Assistant(AssistantMessageSnapshot {
                blocks: vec![
                    Block::Thinking("private reasoning".into()),
                    Block::Text("answer".into()),
                ],
                stop_reason: dpi_ai_core::StopReason::Stop,
                error_message: None,
            }));
        assert!(viewport.render(80).join("\n").contains("private reasoning"));
        viewport.toggle_thinking();
        let hidden = viewport.render(80).join("\n");
        assert!(!hidden.contains("private reasoning"));
        assert!(hidden.contains("answer"));
        viewport.toggle_thinking();
        assert!(viewport.render(80).join("\n").contains("private reasoning"));
    }

    #[test]
    fn tool_expansion_applies_to_existing_results() {
        let mut viewport = ChatViewport::new();
        viewport.entries.push(Entry::ToolExecution {
            id: "call".into(),
            name: "read".into(),
            args: dpi_ai_core::JsonValue::parse(r#"{"path":"example.txt"}"#).unwrap(),
            result: Some(ToolExecutionResult {
                content: vec![dpi_ai_core::TextContent::new("visible when expanded").into()],
                ..ToolExecutionResult::default()
            }),
            partial: false,
        });
        assert!(
            !viewport
                .render(80)
                .join("\n")
                .contains("visible when expanded")
        );
        viewport.toggle_tools();
        assert!(
            viewport
                .render(80)
                .join("\n")
                .contains("visible when expanded")
        );
    }

    #[test]
    fn an_interleaved_error_does_not_split_the_streaming_message() {
        let mut viewport = ChatViewport::new();
        let mut message = dpi_ai_core::AssistantMessage::pending(
            dpi_ai_core::Api::from("test"),
            dpi_ai_core::ProviderId::from("test"),
            "model",
            dpi_ai_core::JsNumber::new(0.0),
        );
        viewport.on_agent_event(&AgentEvent::MessageStart {
            message: dpi_agent::AgentMessage::assistant(message.clone()),
        });
        viewport.push_info("error: rejected");
        message
            .content
            .push(dpi_ai_core::TextContent::new("answer").into());
        assert!(viewport.update_assistant(&message, true));
        assert_eq!(
            viewport
                .entries()
                .iter()
                .filter(|entry| matches!(entry, Entry::Assistant(_)))
                .count(),
            1
        );
        assert!(viewport.render(80).join("\n").contains("answer"));
    }
}
