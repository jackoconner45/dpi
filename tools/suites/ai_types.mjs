// Golden values for the pi-ai message model and streaming contract.
//
// `types.ts` is types only, so there is nothing to call: the oracle is the *shape* the original's
// types produce when a value of each one is serialised. Every value below is written as the
// TypeScript type declares it and then recorded with `JSON.stringify`, which is the wire form the
// Rust port has to reproduce byte for byte.
//
// The cases are chosen for the shapes that a port gets wrong:
//
//   * `content` as a bare string vs. an array of blocks (`UserMessage`, `SystemMessage`).
//   * optional members absent, and `null` where the original declares `| null` or `| undefined`.
//   * empty arrays and empty objects.
//   * unknown members, at the top level and nested inside a tool result's `details`.
//   * images with base64 payloads, and tool calls whose arguments nest deeply.
//   * numbers that must stay numbers and keep their text: `3` not `3.0`, `0.000001` not `1e-6`,
//     `1e+21`, epoch-millisecond timestamps.
//   * every one of the twelve `AssistantMessageEvent` variants.
//   * every per-provider option type, including the SDK unions (`toolChoice`, `serviceTier`).
//
// Each entry is `{ name, type, json }`: `json` is `JSON.stringify(value)` and `type` names the
// TypeScript type it was built as, which is the Rust type the case must round-trip through.

const baseUsage = {
	input: 1200,
	output: 34,
	cacheRead: 1000,
	cacheWrite: 0,
	totalTokens: 1234,
	cost: { input: 0.0036, output: 0.00051, cacheRead: 0.0003, cacheWrite: 0, total: 0.00411 },
};

const assistantBase = {
	role: "assistant",
	content: [],
	api: "anthropic-messages",
	provider: "anthropic",
	model: "claude-sonnet-4-5",
	usage: baseUsage,
	stopReason: "stop",
	timestamp: 1731000000000,
};

const textBlock = { type: "text", text: "Here is the file." };
const thinkingBlock = {
	type: "thinking",
	thinking: "The user wants the contents.",
	thinkingSignature: "sig-abc",
};
const redactedThinking = {
	type: "thinking",
	thinking: "",
	thinkingSignature: "encrypted-payload==",
	redacted: true,
};
const imageBlock = {
	type: "image",
	data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg==",
	mimeType: "image/png",
};
const toolCallBlock = {
	type: "toolCall",
	id: "toolu_01ABC",
	name: "read",
	arguments: { path: "src/types.ts", options: { limit: 2000, encoding: "utf8" }, tags: ["a", "b"] },
};

// The cases, grouped by the Rust type each one exercises.
const cases = [
	// ---- content blocks ----
	{ name: "text_block", type: "TextContent", value: textBlock },
	{ name: "text_block_with_signature", type: "TextContent", value: { ...textBlock, textSignature: '{"v":1,"id":"msg_1","phase":"final_answer"}' } },
	{ name: "text_block_empty_text", type: "TextContent", value: { type: "text", text: "" } },
	{ name: "thinking_block", type: "ThinkingContent", value: thinkingBlock },
	{ name: "thinking_block_redacted", type: "ThinkingContent", value: redactedThinking },
	{ name: "thinking_block_redacted_false", type: "ThinkingContent", value: { type: "thinking", thinking: "x", redacted: false } },
	{ name: "image_block", type: "ImageContent", value: imageBlock },
	{ name: "tool_call_block", type: "ToolCall", value: toolCallBlock },
	{ name: "tool_call_block_google", type: "ToolCall", value: { ...toolCallBlock, thoughtSignature: "thought-sig", namespace: "mcp__server" } },
	{ name: "tool_call_block_arguments_error", type: "ToolCall", value: { type: "toolCall", id: "c1", name: "write", arguments: {}, argumentsError: 'Expected an object, got "not json"' } },
	{ name: "tool_call_block_empty_arguments", type: "ToolCall", value: { type: "toolCall", id: "c1", name: "now", arguments: {} } },
	{ name: "tool_call_block_unknown_member", type: "ToolCall", value: { ...toolCallBlock, extraProviderField: 1 } },

	// ---- system messages ----
	{ name: "system_message_text", type: "SystemMessage", value: { role: "system", content: "You are a coding agent.", timestamp: 0 } },
	{ name: "system_message_blocks", type: "SystemMessage", value: { role: "system", content: [textBlock, { type: "text", text: "Second paragraph." }], timestamp: 1731000000000 } },
	{
		name: "system_message_sections_and_tools",
		type: "SystemMessage",
		value: {
			role: "system",
			content: "Base prompt",
			sections: { rules: "Be concise.", style: null },
			toolsAdded: [
				{
					name: "read",
					description: "Read a file",
					parameters: {
						type: "object",
						properties: { path: { type: "string" } },
						required: ["path"],
					},
				},
				{
					name: "grep",
					description: "Search",
					parameters: { type: "object", properties: {}, additionalProperties: false },
					constrainedSampling: { type: "json_schema", strict: "require" },
				},
			],
			toolsRemoved: [{ name: "old_tool" }],
			timestamp: 1731000000001,
		},
	},
	{ name: "system_message_empty_strings", type: "SystemMessage", value: { role: "system", content: "", timestamp: 0 } },
	{ name: "system_message_empty_sections", type: "SystemMessage", value: { role: "system", content: "p", sections: {}, toolsAdded: [], toolsRemoved: [], timestamp: 2 } },

	// ---- user messages ----
	{ name: "user_message_string", type: "UserMessage", value: { role: "user", content: "Hello", timestamp: 1731000000000 } },
	{ name: "user_message_blocks", type: "UserMessage", value: { role: "user", content: [textBlock, imageBlock], timestamp: 1731000000000 } },
	{ name: "user_message_empty_content", type: "UserMessage", value: { role: "user", content: "", timestamp: 0 } },
	{ name: "user_message_empty_blocks", type: "UserMessage", value: { role: "user", content: [], timestamp: 0 } },

	// ---- assistant messages ----
	{ name: "assistant_pending", type: "AssistantMessage", value: { ...assistantBase, content: [], stopReason: "pending" } },
	{ name: "assistant_all_blocks", type: "AssistantMessage", value: { ...assistantBase, content: [textBlock, thinkingBlock, toolCallBlock] } },
	// Members are written in `types.ts` declaration order throughout, which is the order the Rust
	// struct declares them. `JSON.stringify` writes keys in construction order, and the adapters in
	// `src/api/` build these objects as literals in exactly this order.
	{ name: "assistant_with_metadata", type: "AssistantMessage", value: {
		role: "assistant",
		content: [textBlock],
		api: "anthropic-messages",
		provider: "anthropic",
		model: "claude-sonnet-4-5",
		responseModel: "claude-sonnet-4-5-20250929",
		responseId: "msg_01XYZ",
		providerThinkingLevel: "high",
		thinkingLevel: "high",
		usage: baseUsage,
		stopReason: "stop",
		rawStopReason: "end_turn",
		endTurn: true,
		timestamp: 1731000000000,
		durationMs: 1234,
	} },
	{ name: "assistant_error", type: "AssistantMessage", value: {
		role: "assistant",
		content: [],
		api: "anthropic-messages",
		provider: "anthropic",
		model: "claude-sonnet-4-5",
		usage: baseUsage,
		stopReason: "error",
		errorMessage: "Overloaded",
		timestamp: 1731000000000,
	} },
	{ name: "assistant_aborted", type: "AssistantMessage", value: {
		role: "assistant",
		content: [],
		api: "anthropic-messages",
		provider: "anthropic",
		model: "claude-sonnet-4-5",
		usage: baseUsage,
		stopReason: "aborted",
		errorMessage: "Request was aborted",
		timestamp: 1731000000000,
	} },
	{ name: "assistant_tool_use", type: "AssistantMessage", value: { ...assistantBase, content: [toolCallBlock], stopReason: "toolUse" } },
	{ name: "assistant_length", type: "AssistantMessage", value: { ...assistantBase, content: [textBlock], stopReason: "length" } },
	{ name: "assistant_deferred", type: "AssistantMessage", value: {
		role: "assistant",
		content: [],
		api: "openai-responses",
		provider: "openai",
		model: "o3",
		usage: baseUsage,
		stopReason: "deferred",
		deferred: {
			provider: "openai",
			modelId: "o3",
			api: "openai-responses",
			id: "resp_123",
			expiresAt: 1731003600000,
			pollAfterMs: 5000,
			data: { cursor: "abc", nested: { deep: [1, 2, { k: null }] } },
		},
		timestamp: 1731000000000,
	} },
	{ name: "assistant_usage_full", type: "AssistantMessage", value: {
		role: "assistant",
		content: [textBlock],
		api: "anthropic-messages",
		provider: "anthropic",
		model: "claude-sonnet-4-5",
		usage: {
			input: 200000,
			output: 2048,
			cacheRead: 190000,
			cacheWrite: 5000,
			cacheWrite1h: 4000,
			reasoning: 512,
			totalTokens: 207048,
			cost: { input: 0.6, output: 0.03, cacheRead: 0.057, cacheWrite: 0.0015, total: 0.6885, totalFromProvider: true },
		},
		stopReason: "stop",
		timestamp: 1731000000000,
	} },
	{ name: "assistant_diagnostics", type: "AssistantMessage", value: {
		role: "assistant",
		content: [textBlock],
		api: "anthropic-messages",
		provider: "anthropic",
		model: "claude-sonnet-4-5",
		diagnostics: [
			{ type: "retry", timestamp: 1731000000001, error: { name: "Error", message: "503", code: 503 } },
			{ type: "fallback", timestamp: 1731000000002, error: { name: "ThrownValue", message: "boom", code: "E_BOOM" }, details: { model: "x", attempts: 3 } },
		],
		usage: baseUsage,
		stopReason: "stop",
		timestamp: 1731000000000,
	} },
	{ name: "assistant_api_custom", type: "AssistantMessage", value: { ...assistantBase, api: "my-custom-api", content: [textBlock] } },

	// ---- tool results ----
	{ name: "tool_result_text", type: "ToolResultMessage", value: {
		role: "toolResult",
		toolCallId: "toolu_01ABC",
		toolName: "read",
		content: [{ type: "text", text: "file contents" }],
		isError: false,
		timestamp: 1731000000000,
	} },
	{ name: "tool_result_with_details", type: "ToolResultMessage", value: {
		role: "toolResult",
		toolCallId: "toolu_01ABC",
		toolName: "grep",
		content: [{ type: "text", text: "3 matches" }, imageBlock],
		details: {
			hits: [
				{ path: "a.ts", line: 10, scores: [0.5, 0.25], meta: { nested: { deeper: { deepest: null } } } },
				{ path: "b.ts", line: 20, scores: [], meta: {} },
			],
			count: 3,
			truncated: false,
			ratio: 0.0001,
		},
		isError: false,
		timestamp: 1731000000001,
		durationMs: 42,
	} },
	{ name: "tool_result_error", type: "ToolResultMessage", value: {
		role: "toolResult",
		toolCallId: "c9",
		toolName: "bash",
		content: [{ type: "text", text: "command not found" }],
		isError: true,
		timestamp: 1731000000002,
	} },
	{ name: "tool_result_nested_calls", type: "ToolResultMessage", value: {
		role: "toolResult",
		toolCallId: "c10",
		toolName: "codemode",
		content: [{ type: "text", text: "done" }],
		nestedCalls: {
			calls: [
				{ id: "n1", name: "read", arguments: { path: "a.ts" }, status: "ok", durationMs: 5 },
				{ id: "n2", name: "write", argumentsBytes: 4096, status: "error", error: "denied" },
				{ id: "n3", name: "grep", status: "unfinished" },
			],
			complete: false,
		},
		isError: false,
		timestamp: 1731000000003,
	} },
	{ name: "tool_result_usage", type: "ToolResultMessage", value: {
		role: "toolResult",
		toolCallId: "c11",
		toolName: "llm",
		content: [{ type: "text", text: "ok" }],
		usage: { input: 10, output: 5, cacheRead: 0, cacheWrite: 0, totalTokens: 15, cost: { input: 0.1, output: 0.2, cacheRead: 0, cacheWrite: 0, total: 0.3 } },
		isError: false,
		timestamp: 1731000000004,
	} },
	{ name: "tool_result_null_details", type: "ToolResultMessage", value: {
		role: "toolResult",
		toolCallId: "c12",
		toolName: "x",
		content: [],
		details: null,
		isError: false,
		timestamp: 0,
	} },

	// ---- unknown members, at every level ----
	{ name: "unknown_top_level_user", type: "UserMessage", value: { role: "user", content: "hi", timestamp: 1, futureField: { a: 1 } } },
	{ name: "unknown_in_block", type: "TextContent", value: { type: "text", text: "x", providerExtra: [1, 2] } },
	{ name: "unknown_in_assistant", type: "AssistantMessage", value: {
		role: "assistant",
		content: [textBlock],
		api: "anthropic-messages",
		provider: "anthropic",
		model: "claude-sonnet-4-5",
		usage: baseUsage,
		stopReason: "stop",
		timestamp: 1731000000000,
		futureMetadata: { trace: "abc" },
	} },

	// ---- every enum value, so no wire name is left unverified ----
	{ name: "transport_sse", type: "StreamOptions", value: { transport: "sse" } },
	{ name: "transport_websocket", type: "StreamOptions", value: { transport: "websocket" } },
	{ name: "transport_auto", type: "StreamOptions", value: { transport: "auto" } },
	{ name: "hosted_tool_file_search", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "file_search" } } },
	{ name: "hosted_tool_web_search_preview", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "web_search_preview" } } },
	{ name: "hosted_tool_computer", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "computer" } } },
	{ name: "hosted_tool_computer_use", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "computer_use" } } },
	{ name: "hosted_tool_computer_use_preview", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "computer_use_preview" } } },
	{ name: "hosted_tool_web_search_preview_dated", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "web_search_preview_2025_03_11" } } },
	{ name: "hosted_tool_image_generation", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "image_generation" } } },
	{ name: "hosted_tool_code_interpreter", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "code_interpreter" } } },
	{ name: "hosted_tool_mcp", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "mcp" } } },
	{ name: "tagged_tool_shell", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "shell" } } },
	{ name: "tagged_tool_programmatic", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "programmatic_tool_calling" } } },
	{ name: "responses_custom_choice", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "custom", name: "grammar" } } },
	{ name: "responses_preset_none", type: "OpenAIResponsesOptions", value: { toolChoice: "none" } },
	{ name: "responses_preset_required", type: "OpenAIResponsesOptions", value: { toolChoice: "required" } },
	{ name: "service_tier_auto", type: "OpenAIResponsesOptions", value: { serviceTier: "auto" } },
	{ name: "service_tier_default", type: "OpenAIResponsesOptions", value: { serviceTier: "default" } },
	{ name: "service_tier_flex", type: "OpenAIResponsesOptions", value: { serviceTier: "flex" } },
	{ name: "service_tier_scale", type: "OpenAIResponsesOptions", value: { serviceTier: "scale" } },
	{ name: "service_tier_priority", type: "OpenAIResponsesOptions", value: { serviceTier: "priority" } },
	{ name: "service_tier_ultrafast", type: "OpenAIResponsesOptions", value: { serviceTier: "ultrafast" } },
	{ name: "summary_concise", type: "OpenAIResponsesOptions", value: { reasoningSummary: "concise" } },
	{ name: "summary_auto", type: "OpenAIResponsesOptions", value: { reasoningSummary: "auto" } },
	{ name: "summary_detailed", type: "OpenAIResponsesOptions", value: { reasoningSummary: "detailed" } },
	{ name: "codex_summary_off", type: "OpenAICodexResponsesOptions", value: { reasoningSummary: "off" } },
	{ name: "codex_summary_null", type: "OpenAICodexResponsesOptions", value: { reasoningSummary: null } },
	{ name: "effort_minimal", type: "OpenAIResponsesOptions", value: { reasoningEffort: "minimal" } },
	{ name: "effort_low", type: "OpenAIResponsesOptions", value: { reasoningEffort: "low" } },
	{ name: "effort_medium", type: "OpenAIResponsesOptions", value: { reasoningEffort: "medium" } },
	{ name: "effort_max", type: "OpenAIResponsesOptions", value: { reasoningEffort: "max" } },
	{ name: "verbosity_low", type: "OpenAICodexResponsesOptions", value: { textVerbosity: "low" } },
	{ name: "verbosity_medium", type: "OpenAICodexResponsesOptions", value: { textVerbosity: "medium" } },
	{ name: "thinking_budget_field_bedrock", type: "BedrockOptions", value: { toolChoice: "none", reasoning: "high", thinkingDisplay: "summarized" } },
	{ name: "anthropic_effort_low", type: "AnthropicOptions", value: { effort: "low" } },
	{ name: "anthropic_effort_medium", type: "AnthropicOptions", value: { effort: "medium" } },
	{ name: "anthropic_effort_high", type: "AnthropicOptions", value: { effort: "high" } },
	{ name: "anthropic_effort_max", type: "AnthropicOptions", value: { effort: "max" } },
	{ name: "anthropic_display_summarized", type: "AnthropicOptions", value: { thinkingDisplay: "summarized" } },
	{ name: "anthropic_choice_auto", type: "AnthropicOptions", value: { toolChoice: "auto" } },
	{ name: "anthropic_choice_none", type: "AnthropicOptions", value: { toolChoice: "none" } },
	{ name: "google_level_unspecified", type: "GoogleOptions", value: { thinking: { enabled: true, level: "THINKING_LEVEL_UNSPECIFIED" } } },
	{ name: "google_level_minimal", type: "GoogleOptions", value: { thinking: { enabled: true, level: "MINIMAL" } } },
	{ name: "google_level_low", type: "GoogleOptions", value: { thinking: { enabled: true, level: "LOW" } } },
	{ name: "google_level_medium", type: "GoogleOptions", value: { thinking: { enabled: true, level: "MEDIUM" } } },
	{ name: "google_level_high", type: "GoogleOptions", value: { thinking: { enabled: true, level: "HIGH" } } },
	{ name: "google_choice_auto", type: "GoogleOptions", value: { toolChoice: "auto" } },
	{ name: "google_choice_none", type: "GoogleOptions", value: { toolChoice: "none" } },
	{ name: "mistral_effort_low", type: "MistralOptions", value: { reasoningEffort: "low" } },
	{ name: "mistral_effort_medium", type: "MistralOptions", value: { reasoningEffort: "medium" } },
	{ name: "mistral_effort_high", type: "MistralOptions", value: { reasoningEffort: "high" } },
	{ name: "mistral_choice_auto", type: "MistralOptions", value: { toolChoice: "auto" } },
	{ name: "mistral_choice_none", type: "MistralOptions", value: { toolChoice: "none" } },
	{ name: "mistral_choice_any", type: "MistralOptions", value: { toolChoice: "any" } },
	{ name: "completions_choice_none", type: "OpenAICompletionsOptions", value: { toolChoice: "none" } },
	{ name: "completions_choice_auto", type: "OpenAICompletionsOptions", value: { toolChoice: "auto" } },
	{ name: "completions_choice_required", type: "OpenAICompletionsOptions", value: { toolChoice: "required" } },
	{ name: "pi_choice_auto", type: "PiMessagesOptions", value: { toolChoice: "auto" } },
	{ name: "pi_choice_none", type: "PiMessagesOptions", value: { toolChoice: "none" } },
	{ name: "codex_choice_auto", type: "OpenAICodexResponsesOptions", value: { toolChoice: "auto" } },
	{ name: "codex_choice_none", type: "OpenAICodexResponsesOptions", value: { toolChoice: "none" } },
	{ name: "cache_retention_none", type: "StreamOptions", value: { cacheRetention: "none" } },
	{ name: "cache_retention_short", type: "StreamOptions", value: { cacheRetention: "short" } },
	{ name: "deferred_window_15m", type: "SimpleStreamOptions", value: { deferred: { window: "15m" } } },
	{ name: "thinking_levels_all", type: "SimpleStreamOptions", value: { reasoning: "minimal" } },
	{ name: "thinking_level_low", type: "SimpleStreamOptions", value: { reasoning: "low" } },
	{ name: "thinking_level_medium", type: "SimpleStreamOptions", value: { reasoning: "medium" } },
	{ name: "thinking_level_high", type: "SimpleStreamOptions", value: { reasoning: "high" } },
	{ name: "thinking_level_max", type: "SimpleStreamOptions", value: { reasoning: "max" } },

	{ name: "constrained_prefer", type: "SystemMessage", value: {
		role: "system",
		content: "p",
		toolsAdded: [{ name: "t", description: "d", parameters: { type: "object" }, constrainedSampling: { type: "json_schema", strict: "prefer" } }],
		timestamp: 0,
	} },
	{ name: "constrained_disabled", type: "SystemMessage", value: {
		role: "system",
		content: "p",
		toolsAdded: [{ name: "t", description: "d", parameters: { type: "object" }, constrainedSampling: false }],
		timestamp: 0,
	} },
	{ name: "text_signature_commentary", type: "TextSignatureV1", value: { v: 1, id: "msg_1", phase: "commentary" } },
	{ name: "text_signature_final", type: "TextSignatureV1", value: { v: 1, id: "msg_2", phase: "final_answer" } },
	{ name: "text_signature_bare", type: "TextSignatureV1", value: { v: 1, id: "msg_3" } },

	// ---- JSON value edge cases ----
	{ name: "json_numbers", type: "JsonValue", value: [0, -1, 3, 0.1, 0.000001, 1e-7, 1e21, 2.5e-8, 123.45, 9007199254740991] },
	{ name: "json_nested", type: "JsonValue", value: { a: null, b: true, c: false, d: [], e: {}, f: [[1], [2, [3]]], g: { h: { i: "deep" } } } },
	{ name: "json_integer_like_keys", type: "JsonObject", value: { b: 1, 2: 2, a: 3, 10: 4 } },

	// ---- option types ----
	{ name: "options_empty_stream", type: "StreamOptions", value: {} },
	{ name: "options_stream_full", type: "StreamOptions", value: {
		apiKey: "sk-test",
		env: { AWS_REGION: "us-east-1" },
		headers: { "x-api-key": null, accept: "application/json" },
		identity: { userAgent: "short", attribution: { name: "app", url: "https://app.test", categories: ["cli-agent"] }, version: "9.9.9" },
		timeoutMs: 60000,
		maxRetries: 2,
		maxRetryDelayMs: 0,
		temperature: 0.7,
		samplingParams: { top_p: 0.9, top_k: 40 },
		maxTokens: 8192,
		transport: "websocket-cached",
		cacheRetention: "long",
		sessionId: "sess-1",
		disableContinuation: true,
		websocketConnectTimeoutMs: 5000,
		metadata: { user_id: "u1", extra: { nested: true } },
	} },
	{ name: "options_identity_attribution_null", type: "StreamOptions", value: { identity: { attribution: null } } },
	{ name: "options_identity_empty", type: "ClientIdentity", value: {} },
	{ name: "options_simple", type: "SimpleStreamOptions", value: {
		toolChoice: "none",
		reasoning: "xhigh",
		deferred: { window: "24h" },
		thinkingBudgets: { minimal: 1024, low: 2048, medium: 8192, high: 16384 },
	} },
	{ name: "options_simple_deferred_false", type: "SimpleStreamOptions", value: { reasoning: "minimal", deferred: false } },
	{ name: "options_simple_deferred_true", type: "SimpleStreamOptions", value: { deferred: true } },
	{ name: "options_deferred_fetch", type: "DeferredFetchOptions", value: { apiKey: "k", wait: 30000 } },
	{ name: "options_provider_request", type: "ProviderRequestOptions", value: { headers: { authorization: null }, timeoutMs: 1000, maxRetries: 0 } },

	// ---- per-provider options ----
	{ name: "anthropic_full", type: "AnthropicOptions", value: {
		apiKey: "k",
		temperature: 1,
		maxTokens: 16000,
		thinkingEnabled: true,
		thinkingBudgetTokens: 8192,
		effort: "xhigh",
		thinkingDisplay: "omitted",
		interleavedThinking: false,
		toolChoice: { type: "tool", name: "read" },
	} },
	{ name: "anthropic_tool_choice_preset", type: "AnthropicOptions", value: { thinkingEnabled: false, toolChoice: "any" } },
	{ name: "bedrock_full", type: "BedrockOptions", value: {
		region: "us-east-1",
		profile: "default",
		toolChoice: "auto",
		reasoning: "medium",
		thinkingBudgets: { low: 1024 },
		interleavedThinking: true,
		thinkingDisplay: "summarized",
		requestMetadata: { team: "eng", costcenter: "1234" },
		bearerToken: "token",
	} },
	{ name: "google_full", type: "GoogleOptions", value: { toolChoice: "any", thinking: { enabled: true, budgetTokens: -1, level: "XHIGH" } } },
	{ name: "google_thinking_budget_zero", type: "GoogleOptions", value: { thinking: { enabled: false, budgetTokens: 0 } } },
	{ name: "google_vertex_full", type: "GoogleVertexOptions", value: { toolChoice: "none", thinking: { enabled: true }, project: "proj", location: "us-central1" } },
	{ name: "mistral_full", type: "MistralOptions", value: { toolChoice: { type: "function", function: { name: "f" } }, promptMode: "reasoning", reasoningEffort: "max" } },
	{ name: "mistral_tool_choice_preset", type: "MistralOptions", value: { toolChoice: "required", reasoningEffort: "none" } },
	{ name: "openai_responses_full", type: "OpenAIResponsesOptions", value: {
		reasoningEffort: "xhigh",
		reasoningSummary: "detailed",
		serviceTier: "fast",
		toolChoice: { type: "function", name: "read" },
	} },
	{ name: "openai_responses_nulls", type: "OpenAIResponsesOptions", value: { reasoningSummary: null, serviceTier: null } },
	{ name: "openai_responses_hosted_tool", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "computer_use_preview" } } },
	{ name: "openai_responses_allowed_tools", type: "OpenAIResponsesOptions", value: {
		toolChoice: { type: "allowed_tools", mode: "required", tools: [{ type: "function", name: "a" }, { type: "mcp", server_label: "s" }] },
	} },
	{ name: "openai_responses_tagged_tool", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "apply_patch" } } },
	{ name: "openai_responses_mcp_choice", type: "OpenAIResponsesOptions", value: { toolChoice: { type: "mcp", server_label: "deepwiki", name: null } } },
	{ name: "azure_responses_full", type: "AzureOpenAIResponsesOptions", value: {
		azureApiVersion: "v1",
		azureResourceName: "my-resource",
		azureBaseUrl: "https://r.openai.azure.com/openai/v1",
		azureDeploymentName: "gpt-5",
		reasoningEffort: "high",
		toolChoice: "auto",
		reasoningSummary: "auto",
	} },
	{ name: "azure_endpoint", type: "AzureEndpointOptions", value: { apiKey: "k", azureDeploymentName: "d" } },
	{ name: "codex_full", type: "OpenAICodexResponsesOptions", value: {
		reasoningEffort: "none",
		reasoningSummary: "off",
		serviceTier: "priority",
		textVerbosity: "high",
		toolChoice: "required",
	} },
	{ name: "codex_summary_on", type: "OpenAICodexResponsesOptions", value: { reasoningEffort: "max", reasoningSummary: "on" } },
	{ name: "completions_full", type: "OpenAICompletionsOptions", value: {
		toolChoice: { type: "function", function: { name: "read" } },
		reasoningEffort: "xhigh",
		thinkingBudgets: { high: 32000 },
	} },
	{ name: "completions_allowed", type: "OpenAICompletionsOptions", value: {
		toolChoice: { type: "allowed_tools", allowed_tools: { mode: "auto", tools: [{ type: "function", function: { name: "f" } }] } },
	} },
	{ name: "completions_custom", type: "OpenAICompletionsOptions", value: { toolChoice: { type: "custom", custom: { name: "grammar_tool" } } } },
	{ name: "pi_messages_full", type: "PiMessagesOptions", value: { reasoning: "minimal", toolChoice: { function: { name: "f" } }, debug: true } },
	{ name: "pi_messages_preset", type: "PiMessagesOptions", value: { toolChoice: "required", debug: false } },

	// ---- model descriptors ----
	{ name: "model_chat_minimal", type: "Model", value: {
		id: "claude-sonnet-4-5",
		name: "Claude Sonnet 4.5",
		api: "anthropic-messages",
		provider: "anthropic",
		baseUrl: "https://api.anthropic.com",
		input: ["text", "image"],
		cost: { input: 3, output: 15, cacheRead: 0.3, cacheWrite: 3.75 },
		reasoning: true,
		contextWindow: 200000,
		maxTokens: 64000,
	} },
	{ name: "model_chat_full", type: "Model", value: {
		type: "chat",
		id: "gpt-5.1",
		name: "GPT-5.1",
		api: "openai-responses",
		provider: "openai",
		baseUrl: "https://api.openai.com/v1",
		input: ["text"],
		inputLimits: { maxRequestBytes: 10485760, images: { resize: { maxWidth: 2048, maxHeight: 2048, maxBytes: 4000000, jpegQuality: 85 }, maxPerMessage: 10, maxPerRequest: 50 } },
		cost: { input: 1.25, output: 10, cacheRead: 0.125, cacheWrite: 0, tiers: [{ inputTokensAbove: 200000, input: 2.5, output: 20, cacheRead: 0.25, cacheWrite: 0 }] },
		headers: { "x-custom": "1" },
		reasoning: true,
		thinkingLevelMap: { off: null, minimal: "minimal", low: "low", high: "high", xhigh: "xhigh", max: "max" },
		promptCache: { short: 300, long: 86400 },
		contextWindow: 400000,
		maxTokens: 128000,
		samplingParams: { top_p: 1 },
		samplingParamsByThinkingLevel: { high: { temperature: 1 }, low: { temperature: 0.3 } },
		compat: { supportsReasoningEffort: true, supportsDeveloperRole: false, supportsStrictMode: true },
	} },
	{ name: "model_image", type: "ImageModel", value: {
		type: "image",
		id: "flux-pro",
		name: "FLUX Pro",
		api: "openrouter-images",
		provider: "openrouter",
		baseUrl: "https://openrouter.ai/api/v1",
		input: ["text"],
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
		output: ["image", "text"],
	} },
	{ name: "model_classifier", type: "ClassifierModel", value: {
		type: "classifier",
		id: "guard",
		name: "Guard",
		api: "pi-decision",
		provider: "pi",
		baseUrl: "https://pi.test",
		input: ["text", "image"],
		cost: { input: 0.1, output: 0, cacheRead: 0, cacheWrite: 0 },
		contextWindow: 8192,
		compat: { imageInput: "assets", sendImageOptInHeader: true },
	} },

	// ---- context ----
	{ name: "context_public", type: "Context", value: {
		systemPrompt: "You are pi.",
		messages: [{ role: "user", content: "hi", timestamp: 1 }],
		tools: [{ name: "read", description: "d", parameters: { type: "object" } }],
	} },
	{ name: "transcript_context", type: "TranscriptContext", value: {
		messages: [
			{ role: "system", content: "p", timestamp: 0 },
			{ role: "user", content: "u", timestamp: 1 },
		],
	} },

	// ---- assistant images ----
	{ name: "assistant_images", type: "AssistantImages", value: {
		api: "openrouter-images",
		provider: "openrouter",
		model: "flux-pro",
		output: [imageBlock, { type: "text", text: "a cat" }],
		responseId: "img_1",
		usage: baseUsage,
		stopReason: "stop",
		timestamp: 1731000000000,
	} },
	{ name: "assistant_images_error", type: "AssistantImages", value: {
		api: "openrouter-images",
		provider: "openrouter",
		model: "flux-pro",
		output: [],
		stopReason: "error",
		errorMessage: "quota",
		timestamp: 1,
	} },
];

// Every assistant event variant, built from a real partial message.
const partial = { ...assistantBase, content: [textBlock], stopReason: "pending" };

// Assistant messages inside events, written in declaration order for the same reason as the
// standalone cases above.
const assistantError = {
	role: "assistant",
	content: [],
	api: "anthropic-messages",
	provider: "anthropic",
	model: "claude-sonnet-4-5",
	usage: baseUsage,
	stopReason: "error",
	errorMessage: "Overloaded",
	timestamp: 1731000000000,
};
const assistantAborted = {
	role: "assistant",
	content: [],
	api: "anthropic-messages",
	provider: "anthropic",
	model: "claude-sonnet-4-5",
	usage: baseUsage,
	stopReason: "aborted",
	errorMessage: "Request was aborted",
	timestamp: 1731000000000,
};
const assistantDone = {
	role: "assistant",
	content: [textBlock],
	api: "anthropic-messages",
	provider: "anthropic",
	model: "claude-sonnet-4-5",
	usage: baseUsage,
	stopReason: "stop",
	timestamp: 1731000000000,
};
const events = [
	{ name: "event_start", value: { type: "start", partial: { ...assistantBase, content: [], stopReason: "pending" } } },
	{ name: "event_text_start", value: { type: "text_start", contentIndex: 0, partial: { ...partial, content: [{ type: "text", text: "" }] } } },
	{ name: "event_text_delta", value: { type: "text_delta", contentIndex: 0, delta: "Here is", partial } },
	{ name: "event_text_end", value: { type: "text_end", contentIndex: 0, content: "Here is the file.", partial } },
	{ name: "event_thinking_start", value: { type: "thinking_start", contentIndex: 1, partial } },
	{ name: "event_thinking_delta", value: { type: "thinking_delta", contentIndex: 1, delta: "The user", partial } },
	{ name: "event_thinking_end", value: { type: "thinking_end", contentIndex: 1, content: "The user wants the contents.", partial } },
	{ name: "event_toolcall_start", value: { type: "toolcall_start", contentIndex: 2, partial } },
	{ name: "event_toolcall_delta", value: { type: "toolcall_delta", contentIndex: 2, delta: '{"path":', partial } },
	{ name: "event_toolcall_end", value: { type: "toolcall_end", contentIndex: 2, toolCall: toolCallBlock, partial } },
	{ name: "event_done_stop", value: { type: "done", reason: "stop", message: assistantDone } },
	{ name: "event_done_length", value: { type: "done", reason: "length", message: { ...assistantBase, content: [textBlock], stopReason: "length" } } },
	{ name: "event_done_tool_use", value: { type: "done", reason: "toolUse", message: { ...assistantBase, content: [toolCallBlock], stopReason: "toolUse" } } },
	{ name: "event_done_deferred", value: { type: "done", reason: "deferred", message: { ...assistantBase, content: [], stopReason: "deferred" } } },
	{ name: "event_error", value: { type: "error", reason: "error", error: assistantError } },
	{ name: "event_aborted", value: { type: "aborted_placeholder", value: 0 } },
];
// Fix the aborted event: `{ type: "aborted" }` is not a wire value; the event is `error` with
// `reason: "aborted"`.
events[events.length - 1] = {
	name: "event_aborted",
	value: { type: "error", reason: "aborted", error: assistantAborted },
};

// Cases that need an event-section message in scope.
cases.push(
	{
		name: "model_thinking_level_off",
		type: "AssistantMessage",
		value: {
			role: "assistant",
			content: [textBlock],
			api: "anthropic-messages",
			provider: "anthropic",
			model: "claude-sonnet-4-5",
			thinkingLevel: "off",
			usage: baseUsage,
			stopReason: "stop",
			timestamp: 1731000000000,
		},
	},
	{
		name: "model_thinking_level_xhigh",
		type: "AssistantMessage",
		value: {
			role: "assistant",
			content: [textBlock],
			api: "anthropic-messages",
			provider: "anthropic",
			model: "claude-sonnet-4-5",
			thinkingLevel: "xhigh",
			usage: baseUsage,
			stopReason: "stop",
			timestamp: 1731000000000,
		},
	},
	{
		name: "stop_reason_pending",
		type: "AssistantMessage",
		value: {
			role: "assistant",
			content: [textBlock],
			api: "anthropic-messages",
			provider: "anthropic",
			model: "claude-sonnet-4-5",
			usage: baseUsage,
			stopReason: "pending",
			timestamp: 1731000000000,
		},
	},
	{
		name: "stop_reason_tooluse",
		type: "AssistantMessage",
		value: {
			role: "assistant",
			content: [toolCallBlock],
			api: "anthropic-messages",
			provider: "anthropic",
			model: "claude-sonnet-4-5",
			usage: baseUsage,
			stopReason: "toolUse",
			timestamp: 1731000000000,
		},
	},
);

export async function generate() {
	// The message types are erased at runtime, so the values above are transcribed from the
	// declarations in `types.ts` and named after them. Three things keep that honest instead of
	// hopeful:
	//
	//   1. The modules this crate ports that *do* exist at runtime are imported for real:
	//      `utils/event-stream.ts` supplies the stream whose behaviour the sequences below record,
	//      and `utils/diagnostics.ts` supplies the diagnostic builder. A renamed export fails here.
	//   2. Every `type` name recorded below must still be declared in the original sources.
	//   3. The stream sequences below are produced by the original `AssistantMessageEventStream`
	//      itself, so event order, `durationMs` stamping and the "drop events after the terminal
	//      one" rule are the original's behaviour rather than a reading of it.
	const eventStream = await import("/home/malachi/pi/packages/ai/src/utils/event-stream.ts");
	const diagnostics = await import("/home/malachi/pi/packages/ai/src/utils/diagnostics.ts");
	for (const name of ["AssistantMessageEventStream", "createAssistantMessageEventStream"]) {
		if (typeof eventStream[name] === "undefined") {
			throw new Error(`utils/event-stream.ts no longer exports ${name}`);
		}
	}
	for (const name of ["createAssistantMessageDiagnostic", "extractDiagnosticError"]) {
		if (typeof diagnostics[name] === "undefined") {
			throw new Error(`utils/diagnostics.ts no longer exports ${name}`);
		}
	}

	const { readFileSync, readdirSync } = await import("node:fs");
	const { join } = await import("node:path");
	const sourceRoot = "/home/malachi/pi/packages/ai/src";
	const declared = new Set();
	const walk = (dir) => {
		for (const entry of readdirSync(dir, { withFileTypes: true })) {
			const path = join(dir, entry.name);
			if (entry.isDirectory()) {
				walk(path);
				continue;
			}
			if (!entry.name.endsWith(".ts")) continue;
			const text = readFileSync(path, "utf8");
			for (const match of text.matchAll(
				/export\s+(?:declare\s+)?(?:interface|type|class)\s+([A-Za-z_$][\w$]*)/g,
			)) {
				declared.add(match[1]);
			}
		}
	};
	walk(sourceRoot);

	const recorded = [];
	for (const entry of cases) {
		recorded.push({ name: entry.name, type: entry.type, json: JSON.stringify(entry.value) });
	}
	for (const entry of events) {
		recorded.push({ name: entry.name, type: "AssistantMessageEvent", json: JSON.stringify(entry.value) });
	}

	// Every recorded string must be JSON that parses back to the same text. A case whose
	// `JSON.stringify` output is not stable would make the Rust round-trip assertion meaningless.
	const checked = recorded.map((entry) => {
		if (!declared.has(entry.type)) {
			throw new Error(`case ${entry.name}: ${entry.type} is not declared in ${sourceRoot}`);
		}
		const parsed = JSON.parse(entry.json);
		const again = JSON.stringify(parsed);
		if (again !== entry.json) {
			throw new Error(`case ${entry.name}: JSON.stringify is not stable (${entry.json} vs ${again})`);
		}
		return entry;
	});

	return { cases: checked, streams: await recordStreams() };
}

// Records the original stream's own behaviour for the sequences the Rust tests replay.
//
// Every scenario pushes the same events through a real `AssistantMessageEventStream` and records
// what a consumer would observe: the event types in order, the terminal result, and the events'
// JSON. `durationMs` is normalised to "present" because its value comes from `performance.now()`;
// the Rust test asserts presence, not the number, which no second clock can reproduce.
async function recordStreams() {
	const { AssistantMessageEventStream } = await import("/home/malachi/pi/packages/ai/src/utils/event-stream.ts");

	const event = (name) => events.find((entry) => entry.name === name).value;
	const stripTiming = (value) => {
		if (value === null || typeof value !== "object") return value;
		const copy = Array.isArray(value) ? [] : {};
		for (const [key, inner] of Object.entries(value)) {
			copy[key] = key === "durationMs" ? "number" : stripTiming(inner);
		}
		return copy;
	};
	// The consumer's view of one scenario: pushed events in the order a consumer reads them.
	const run = async (pushed, { endResult } = {}) => {
		const stream = new AssistantMessageEventStream();
		for (const item of pushed) stream.push(item);
		if (endResult !== undefined) stream.end(endResult);
		else stream.end();
		const observed = [];
		for await (const item of stream) observed.push(item.type);
		const result = await Promise.race([
			stream.result(),
			new Promise((resolve) => setTimeout(() => resolve("<pending>"), 25)),
		]);
		return {
			// The exact events pushed, so the Rust replay uses the same values the original saw rather
			// than re-deriving them from their types.
			pushedJson: pushed.map((item) => JSON.stringify(item)),
			observed,
			result: result === "<pending>" ? "<pending>" : stripTiming(result),
			durationMs:
				result === "<pending>" || result === undefined || result === null
					? "absent"
					: typeof result.durationMs === "number"
						? "number"
						: "absent",
		};
	};

	const start = event("event_start");
	const textStart = event("event_text_start");
	const textDelta = event("event_text_delta");
	const textEnd = event("event_text_end");
	const done = event("event_done_stop");
	const failed = event("event_error");
	const aborted = event("event_aborted");

	return {
		// A successful response: start, deltas, done.
		success: await run([start, textStart, textDelta, textEnd, done]),
		// A failure before `start`: the stream still terminates with `error` and yields nothing else.
		error_only: await run([failed]),
		// An `error` after `start`: the terminal event is the failure, and the result is its message.
		start_then_error: await run([start, textDelta, failed]),
		// Cancellation is an `error` event with `reason: "aborted"`, not a thrown value.
		aborted: await run([start, aborted]),
		// Events after the terminal one are dropped: the original guards `push` with `this.done`.
		after_terminal_dropped: await run([start, done, textDelta, failed]),
		// `end()` without a result finishes the stream and leaves the result promise pending.
		end_without_result: await run([start], { endResult: undefined }),
		// `end(message)` supplies the result when no terminal event carried one.
		end_with_result: await run([start], {
			endResult: {
				...assistantBase,
				content: [textBlock],
				stopReason: "aborted",
				errorMessage: "aborted by caller",
			},
		}),
		// A forwarded message older than the stream keeps its own `durationMs` (absent here), which is
		// how a deferred result fetched later stays untimed.
		forwarded_untimed: await run([
			{
				type: "done",
				reason: "stop",
				message: { ...assistantBase, content: [textBlock], timestamp: 1 },
			},
		]),
		// A message stamped at or after the stream's creation is timed: `durationMs` is set from the
		// monotonic clock, rounded and floored at 0. The stamp is a pinned future value rather than
		// `Date.now()`: a live clock made every regeneration differ, so the fixture could never be
		// checked against the original and the suite looked green while proving nothing.
		fresh_timed: await run([
			{
				type: "done",
				reason: "stop",
				message: { ...assistantBase, content: [textBlock], timestamp: 4102444800000 },
			},
		]),
		// An already-timed forwarded message keeps its own duration instead of being re-timed.
		already_timed: await run([
			{
				type: "done",
				reason: "stop",
				message: { ...assistantBase, content: [textBlock], timestamp: 4102444800000, durationMs: 4242 },
			},
		]),
	};
}
