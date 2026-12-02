// Golden values for the real terminal's input negotiation.
//
// `ProcessTerminal` asks for the Kitty keyboard protocol, with a DA1 sentinel for terminals that do
// not know it, and the reply decides which key encoding every later keystroke arrives in. Both the
// parser and the escape-timeout resolver are pure, so the whole decision can be recorded here and
// replayed against the port.
//
// The reader thread and the reassembly buffer are not pure and have no place in a fixture: those
// are covered by cargo tests in `crates/dpi-tui/src/terminal.rs`.

const ROOT = "/home/malachi/pi/packages/tui/src";
const { parseKeyboardProtocolNegotiationSequence, resolveEscapeTimeoutMs } = await import(
	`${ROOT}/terminal.ts`
);

function negotiationCases() {
	const sequences = [
		// Kitty flag replies, including the zero that means "not supported".
		"\x1b[?0u",
		"\x1b[?1u",
		"\x1b[?2u",
		"\x1b[?3u",
		"\x1b[?7u",
		"\x1b[?31u",
		"\x1b[?65535u",
		// Larger than 32 bits: the original keeps a JS number, so this must not truncate.
		"\x1b[?999999999999u",
		// DA1 replies, with and without parameters.
		"\x1b[?1;2c",
		"\x1b[?1c",
		"\x1b[?c",
		"\x1b[?61;4;6;7;14;21;22;23;24;28;32;42c",
		// Near misses: a flags reply with a parameter, a wrong final byte, a bare query.
		"\x1b[?1;2u",
		"\x1b[?1;2m",
		"\x1b[?u",
		"\x1b[?1",
		"\x1b[?1;",
		"\x1b[?abc",
		"\x1b[?abcu",
		// Ordinary input that must not be mistaken for a reply.
		"\x1b[A",
		"\x1b[1;5A",
		"\x1b",
		"\x1b[",
		"\x1b[c",
		"\x1b[?",
		"a",
		"",
		"\x1b]8;;http://example.com\x07",
	];
	return sequences.map((sequence) => ({
		sequence,
		parsed: parseKeyboardProtocolNegotiationSequence(sequence) ?? null,
	}));
}

function escapeTimeoutCases() {
	// Each entry is a whole environment, so a case cannot inherit a variable from its neighbour.
	const environments = [
		{},
		{ PI_TUI_ESC_TIMEOUT: "50" },
		{ PI_TUI_ESC_TIMEOUT: "0" },
		{ PI_TUI_ESC_TIMEOUT: "-5" },
		{ PI_TUI_ESC_TIMEOUT: "abc" },
		{ PI_TUI_ESC_TIMEOUT: "" },
		{ PI_TUI_ESC_TIMEOUT: " 25 " },
		{ PI_TUI_ESC_TIMEOUT: "0x10" },
		{ PI_TUI_ESC_TIMEOUT: "1e3" },
		{ PI_TUI_ESC_TIMEOUT: "Infinity" },
		{ PI_TUI_ESC_TIMEOUT: "12.9" },
		{ SSH_CONNECTION: "10.0.0.1 1 10.0.0.2 2" },
		{ SSH_TTY: "/dev/pts/1" },
		{ SSH_CONNECTION: "" },
		// The explicit override wins over the SSH window.
		{ PI_TUI_ESC_TIMEOUT: "50", SSH_CONNECTION: "10.0.0.1 1 10.0.0.2 2" },
		// A rejected override falls through to the transport's window.
		{ PI_TUI_ESC_TIMEOUT: "0", SSH_CONNECTION: "10.0.0.1 1 10.0.0.2 2" },
	];
	return environments.map((environment) => ({
		environment,
		timeoutMs: resolveEscapeTimeoutMs(environment),
	}));
}

export async function generate() {
	return {
		negotiation: negotiationCases(),
		escapeTimeout: escapeTimeoutCases(),
	};
}
