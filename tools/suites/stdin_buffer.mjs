// Golden values for stdin sequence reassembly.
//
// StdinBuffer decides where one keystroke ends and the next begins. Every renderer, key matcher and
// editor depends on that split, and it is fed by arbitrary chunk boundaries from the terminal — so
// the interesting cases are all about a single logical sequence arriving in pieces.
//
// The buffer is stateful but purely so: `process` returns the complete sequences and never touches
// a clock, because the original arms a `setTimeout` that the port exposes as a deadline instead.
// Each case here is a script of chunks; the fixture records what every chunk yielded.

const { StdinBuffer } = await import("/home/malachi/pi/packages/tui/src/stdin-buffer.ts");

/** Feed `chunks` to one buffer and record what each chunk emitted, in order. */
const record = (name, chunks, options) => {
	const buffer = new StdinBuffer(options);
	const steps = [];
	// ONE ordered list: the original emits both kinds from a single EventEmitter, so recording them
	// in two arrays and concatenating would report a paste before the text that preceded it.
	const emitted = [];
	buffer.on("data", (sequence) => emitted.push({ kind: "data", sequence }));
	buffer.on("paste", (content) => emitted.push({ kind: "paste", content }));
	for (const chunk of chunks) {
		const before = emitted.length;
		buffer.process(chunk);
		steps.push({ chunk, emitted: emitted.slice(before) });
	}
	// Any sequence still buffered is what the original would flush on its timeout.
	return {
		name,
		options: options ?? null,
		steps,
		buffered: buffer.getBuffer(),
		// The CONFIGURED timeouts, which are not the port's `timeout_ms` deadline: that answers
		// "how long until the pending buffer is released", which is `None` when nothing is pending.
		sequenceTimeoutMs: buffer.timeoutMs,
		escapeTimeoutMs: buffer.escapeTimeoutMs,
	};
};

const cases = [];

// A plain keystroke is emitted whole.
cases.push(record("single character", ["a"]));
cases.push(record("several characters", ["abc"]));

// The motivating case from the module header: an SGR mouse report split across three reads.
cases.push(
	record("split SGR mouse report", ["\x1b", "[<35", ";20;5m"]),
);
// The same report arriving whole must produce the same single sequence.
cases.push(record("whole SGR mouse report", ["\x1b[<35;20;5M"]));

// A lone ESC waits for the escape timeout; `flush` is what the timeout would do.
cases.push(record("lone escape is buffered", ["\x1b"]));

// Arrow keys and their SS3 form.
cases.push(record("up arrow whole", ["\x1b[A"]));
cases.push(record("up arrow split", ["\x1b[", "A"]));
cases.push(record("SS3 up arrow", ["\x1bOA"]));

// A partial CSI stays buffered until completed.
cases.push(record("partial CSI", ["\x1b[1"]));
cases.push(record("partial CSI then completion", ["\x1b[1", "5A"]));

// Bracketed paste: content is emitted as one paste, and text after the end marker is re-processed.
cases.push(record("whole bracketed paste", ["\x1b[200~hello\x1b[201~"]));
cases.push(
	record("bracketed paste split across chunks", [
		"\x1b[200~hel",
		"lo world\x1b[20",
		"1~",
	]),
);
cases.push(
	record("text before and after a paste", ["a\x1b[200~x\x1b[201~b"]),
);
cases.push(record("paste containing an escape", ["\x1b[200~a\x1b[Ab\x1b[201~"]));

// A terminal reply header keeps waiting, because a batched legacy Alt keystroke can look like one.
cases.push(record("OSC colour reply", ["\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\"]));
cases.push(record("program status reply", ["\x1b]7501;?\x1b\\"]));

// Kitty printable: the key event and its text are duplicates, so only one is emitted.
cases.push(record("kitty printable with text", ["\x1b[97u", "a"]));
cases.push(record("kitty printable alone", ["\x1b[97u"]));

// The old-style mouse report is ESC [ M plus exactly three bytes.
cases.push(record("old-style mouse whole", ["\x1b[Mabc"]));
cases.push(record("old-style mouse split", ["\x1b[Ma", "bc"]));

// Explicit timeouts flow through to the deadline the host drives.
cases.push(record("custom timeouts", ["\x1b"], { timeout: 20, escapeTimeout: 5 }));

export async function generate() {
	return { cases };
}
