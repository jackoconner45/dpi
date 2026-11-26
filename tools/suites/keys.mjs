// Golden values for the keyboard input layer: keys.ts parsing/matching and keybindings.ts.
//
// Two pieces of module state matter here. `setKittyProtocolActive` flips the protocol branch of
// every ambiguous sequence, so every corpus is run twice. `setKeybindings` installs a manager that
// `getKeybindings` returns, so the registry part is emitted as an ordered list of events the Rust
// test replays, which is the only way to pin the global's behaviour.

import {
	Key,
	decodeKittyPrintable,
	decodePrintableKey,
	isKeyRelease,
	isKeyRepeat,
	isKittyProtocolActive,
	matchesKey,
	parseKey,
	setKittyProtocolActive,
} from "/home/malachi/pi/packages/tui/src/keys.ts";
import {
	KeybindingsManager,
	TUI_KEYBINDINGS,
	getKeybindings,
	getSelectPageIndex,
	setKeybindings,
} from "/home/malachi/pi/packages/tui/src/keybindings.ts";

/** Deterministic PRNG, so regenerating cannot silently change the corpus. */
function mulberry32(seed) {
	return () => {
		seed = (seed + 0x6d2b79f5) | 0;
		let t = seed;
		t = Math.imul(t ^ (t >>> 15), t | 1);
		t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
		return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
	};
}

/** Every named key the parser can produce, with and without each modifier combination. */
const NAMED_KEYS = [
	"escape",
	"esc",
	"enter",
	"return",
	"tab",
	"space",
	"backspace",
	"delete",
	"insert",
	"clear",
	"home",
	"end",
	"pageUp",
	"pageDown",
	"up",
	"down",
	"left",
	"right",
	"f1",
	"f2",
	"f3",
	"f4",
	"f5",
	"f6",
	"f7",
	"f8",
	"f9",
	"f10",
	"f11",
	"f12",
];

const SYMBOLS = [
	"`",
	"-",
	"=",
	"[",
	"]",
	"\\",
	";",
	"'",
	",",
	".",
	"/",
	"!",
	"@",
	"#",
	"$",
	"%",
	"^",
	"&",
	"*",
	"(",
	")",
	"_",
	"+",
	"|",
	"~",
	"{",
	"}",
	":",
	"<",
	">",
	"?",
];

const LETTERS = "abcdefghijklmnopqrstuvwxyz".split("");
const DIGITS = "0123456789".split("");
const PRINTABLES = [...LETTERS, ...DIGITS, ...SYMBOLS];

/** Modifier spellings the identifier grammar accepts, in the forms bindings use. */
const PREFIXES = [
	"",
	"ctrl+",
	"shift+",
	"alt+",
	"super+",
	"ctrl+shift+",
	"shift+ctrl+",
	"ctrl+alt+",
	"alt+ctrl+",
	"shift+alt+",
	"alt+shift+",
	"ctrl+super+",
	"super+ctrl+",
	"shift+super+",
	"super+shift+",
	"alt+super+",
	"super+alt+",
	"ctrl+shift+alt+",
	"ctrl+shift+super+",
];

/** Raw input sequences a terminal sends. */
const RAW_SEQUENCES = [
	// Control bytes and plain text
	"\x00",
	"\x01",
	"\x02",
	"\x07",
	"\x08",
	"\x09",
	"\x0a",
	"\x0d",
	"\x1b",
	"\x1b\x1b",
	"\x1c",
	"\x1d",
	"\x1e",
	"\x1f",
	"\x7f",
	" ",
	"a",
	"A",
	"z",
	"Z",
	"0",
	"9",
	"+",
	"=",
	"-",
	"_",
	"\\",
	"]",
	"~",
	"\x1b ",
	"\x1b\r",
	"\x1b\n",
	"\x1b\x7f",
	"\x1b\x08",
	"\x1bB",
	"\x1bF",
	"\x1bb",
	"\x1bf",
	"\x1bp",
	"\x1bn",
	"\x1b\r",
	// UTF-8 text
	"é",
	"ñ",
	"日",
	"本",
	"😀",
	"€",
	"\u0301",
	// Legacy cursor and function sequences
	"\x1b[A",
	"\x1b[B",
	"\x1b[C",
	"\x1b[D",
	"\x1bOA",
	"\x1bOB",
	"\x1bOC",
	"\x1bOD",
	"\x1b[H",
	"\x1b[F",
	"\x1bOH",
	"\x1bOF",
	"\x1b[1~",
	"\x1b[2~",
	"\x1b[3~",
	"\x1b[4~",
	"\x1b[5~",
	"\x1b[6~",
	"\x1b[7~",
	"\x1b[8~",
	"\x1b[[5~",
	"\x1b[[6~",
	"\x1b[E",
	"\x1bOE",
	"\x1bOe",
	"\x1b[e",
	"\x1b[a",
	"\x1b[b",
	"\x1b[c",
	"\x1b[d",
	"\x1bOa",
	"\x1bOb",
	"\x1bOc",
	"\x1bOd",
	"\x1b[2$",
	"\x1b[2^",
	"\x1b[3$",
	"\x1b[3^",
	"\x1b[5$",
	"\x1b[5^",
	"\x1b[6$",
	"\x1b[6^",
	"\x1b[7$",
	"\x1b[7^",
	"\x1b[8$",
	"\x1b[8^",
	"\x1bOP",
	"\x1bOQ",
	"\x1bOR",
	"\x1bOS",
	"\x1b[11~",
	"\x1b[12~",
	"\x1b[13~",
	"\x1b[14~",
	"\x1b[15~",
	"\x1b[17~",
	"\x1b[18~",
	"\x1b[19~",
	"\x1b[20~",
	"\x1b[21~",
	"\x1b[23~",
	"\x1b[24~",
	"\x1b[[A",
	"\x1b[[B",
	"\x1b[[C",
	"\x1b[[D",
	"\x1b[[E",
	"\x1b[Z",
	"\x1bOM",
	"\x1b[1;3D",
	"\x1b[1;5D",
	"\x1b[1;3C",
	"\x1b[1;5C",
	// Bracketed paste
	"\x1b[200~hello\x1b[201~",
	"\x1b[200~90:62:3F:A5\x1b[201~",
	"\x1b[200~\x1b[97;5u\x1b[201~",
	// Malformed and truncated
	"\x1b[",
	"\x1b[1",
	"\x1b[1;",
	"\x1b[99~",
	"\x1b[1;3",
	"\x1b[u",
	"\x1b[;3u",
	"\x1b[97;",
	"\x1b[97;;5u",
	"\x1b[97:::5u",
	"\x1b[999999999999999999999999u",
	"\x1b[27;5;~",
	"\x1b[27;;97~",
	"\x1b[27;5;97",
	"plain text",
	"multi\r\nline",
];

/** CSI-u forms: codepoint, shifted key, base layout key, modifier, event type. */
function kittyCorpus() {
	const sequences = [];
	const codepoints = [27, 9, 13, 32, 127, 97, 65, 122, 90, 48, 57, 43, 61, 45, 92, 93, 96, 57414];
	for (const codepoint of codepoints) {
		sequences.push(`\x1b[${codepoint}u`);
		for (const modifier of [1, 2, 3, 5, 6, 7, 9, 17, 65, 129, 2 + 64, 5 + 128]) {
			sequences.push(`\x1b[${codepoint};${modifier}u`);
			for (const event of [1, 2, 3]) {
				sequences.push(`\x1b[${codepoint};${modifier}:${event}u`);
			}
		}
		// Alternate keys: shifted keycode alone, base layout key alone, and both.
		for (const shifted of [40, 65, 97, 65579, 57413]) {
			sequences.push(`\x1b[${codepoint}:${shifted}u`);
			sequences.push(`\x1b[${codepoint}:${shifted};2u`);
			sequences.push(`\x1b[${codepoint}:${shifted};5u`);
			sequences.push(`\x1b[${codepoint}:${shifted}:65;5u`);
			sequences.push(`\x1b[${codepoint}::65;5u`);
		}
		// Keypad (functional private use) and unmapped private use codepoints.
		for (const functional of [57399, 57403, 57409, 57413, 57416, 57417, 57421, 57426, 57344, 63743, 1114111]) {
			sequences.push(`\x1b[${functional}u`);
			sequences.push(`\x1b[${functional};5u`);
		}
	}
	// Arrow, functional, home/end and F-key forms with every modifier and event type.
	for (const final of ["A", "B", "C", "D", "H", "F", "P", "Q", "S", "R"]) {
		sequences.push(`\x1b[${final}`);
		sequences.push(`\x1b[1;${final}`);
		for (const modifier of [1, 2, 3, 5, 6, 7, 9, 17]) {
			sequences.push(`\x1b[1;${modifier}${final}`);
			for (const event of [1, 2, 3]) {
				sequences.push(`\x1b[1;${modifier}:${event}${final}`);
			}
		}
	}
	for (const keyNum of [1, 2, 3, 4, 5, 6, 7, 8, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25]) {
		sequences.push(`\x1b[${keyNum}~`);
		for (const modifier of [1, 2, 3, 5, 6, 7, 9, 17]) {
			sequences.push(`\x1b[${keyNum};${modifier}~`);
			for (const event of [1, 2, 3]) {
				sequences.push(`\x1b[${keyNum};${modifier}:${event}~`);
			}
		}
	}
	// modifyOtherKeys: CSI 27 ; modifiers ; keycode ~
	for (const codepoint of [27, 9, 13, 32, 97, 65, 48, 43, 61]) {
		for (const modifier of [1, 2, 3, 5, 6, 7, 9, 17, 65]) {
			sequences.push(`\x1b[27;${modifier};${codepoint}~`);
		}
	}
	return sequences;
}

/** Build every plain CSI-u form of a codepoint, as the Key builder cross product needs. */
function kittySequence(codepoint, modifier, shifted) {
	const shiftedPart = shifted === undefined ? "" : `:${shifted}`;
	if (modifier === 0) return `\x1b[${codepoint}${shiftedPart}u`;
	return `\x1b[${codepoint}${shiftedPart};${modifier + 1}u`;
}

export async function generate() {
	const random = mulberry32(0x4b6579);
	const allSequences = [...RAW_SEQUENCES, ...kittyCorpus()];

	// parseKey and the event-type predicates over the whole corpus, once per protocol state.
	/** @type {{input: string, kitty: boolean, key: string | undefined, release: boolean, repeat: boolean}[]} */
	const parseCases = [];
	for (const kitty of [false, true]) {
		setKittyProtocolActive(kitty);
		for (const input of allSequences) {
			parseCases.push({
				input,
				kitty,
				key: parseKey(input) ?? null,
				release: isKeyRelease(input),
				repeat: isKeyRepeat(input),
			});
		}
	}

	// Key builder: every named key, letter, digit and symbol, plain and with every modifier combo.
	const builders = [
		["escape", Key.escape],
		["esc", Key.esc],
		["enter", Key.enter],
		["return", Key.return],
		["tab", Key.tab],
		["space", Key.space],
		["backspace", Key.backspace],
		["delete", Key.delete],
		["insert", Key.insert],
		["clear", Key.clear],
		["home", Key.home],
		["end", Key.end],
		["pageUp", Key.pageUp],
		["pageDown", Key.pageDown],
		["up", Key.up],
		["down", Key.down],
		["left", Key.left],
		["right", Key.right],
		["f1", Key.f1],
		["f2", Key.f2],
		["f3", Key.f3],
		["f4", Key.f4],
		["f5", Key.f5],
		["f6", Key.f6],
		["f7", Key.f7],
		["f8", Key.f8],
		["f9", Key.f9],
		["f10", Key.f10],
		["f11", Key.f11],
		["f12", Key.f12],
		["backtick", Key.backtick],
		["hyphen", Key.hyphen],
		["equals", Key.equals],
		["leftbracket", Key.leftbracket],
		["rightbracket", Key.rightbracket],
		["backslash", Key.backslash],
		["semicolon", Key.semicolon],
		["quote", Key.quote],
		["comma", Key.comma],
		["period", Key.period],
		["slash", Key.slash],
		["exclamation", Key.exclamation],
		["at", Key.at],
		["hash", Key.hash],
		["dollar", Key.dollar],
		["percent", Key.percent],
		["caret", Key.caret],
		["ampersand", Key.ampersand],
		["asterisk", Key.asterisk],
		["leftparen", Key.leftparen],
		["rightparen", Key.rightparen],
		["underscore", Key.underscore],
		["plus", Key.plus],
		["pipe", Key.pipe],
		["tilde", Key.tilde],
		["leftbrace", Key.leftbrace],
		["rightbrace", Key.rightbrace],
		["colon", Key.colon],
		["lessthan", Key.lessthan],
		["greaterthan", Key.greaterthan],
		["question", Key.question],
	];
	const builderCases = builders.map(([name, value]) => ({ name, value }));

	// Combined modifier builders over every letter, digit and symbol.
	const combinedBuilders = [
		["ctrl", Key.ctrl],
		["shift", Key.shift],
		["alt", Key.alt],
		["super", Key.super],
		["ctrlShift", Key.ctrlShift],
		["shiftCtrl", Key.shiftCtrl],
		["ctrlAlt", Key.ctrlAlt],
		["altCtrl", Key.altCtrl],
		["shiftAlt", Key.shiftAlt],
		["altShift", Key.altShift],
		["ctrlSuper", Key.ctrlSuper],
		["superCtrl", Key.superCtrl],
		["shiftSuper", Key.shiftSuper],
		["superShift", Key.superShift],
		["altSuper", Key.altSuper],
		["superAlt", Key.superAlt],
		["ctrlShiftAlt", Key.ctrlShiftAlt],
		["ctrlShiftSuper", Key.ctrlShiftSuper],
	];
	/** @type {{builder: string, key: string, value: string}[]} */
	const combinationCases = [];
	for (const [name, build] of combinedBuilders) {
		for (const key of PRINTABLES) {
			combinationCases.push({ builder: name, key, value: build(key) });
		}
	}
	// Uppercase arguments stay uppercase in the produced identifier (the original does not lowercase
	// them at build time), which is why the port must keep the raw spelling too.
	for (const key of ["A", "Z", "C", "0", "+"]) {
		combinationCases.push({ builder: "ctrl", key, value: Key.ctrl(key) });
		combinationCases.push({ builder: "ctrlShift", key, value: Key.ctrlShift(key) });
	}

	// Key identifier grammar edge cases are part of the cross product below: `parseKeyId` has no
	// observable behaviour except deciding what matches, so an accepted-but-never-matching spelling
	// and a rejected one both simply match nothing.
	const oddSpellings = [
		"",
		"+",
		"++",
		"A",
		"CTRL+A",
		"Ctrl+Shift+P",
		"ctrl+ctrl+a",
		"ctrl+shift+ctrl+a",
		"shift+alt+ctrl+super+a",
		"super+ctrl+alt+shift+a",
		"ctrl+",
		"ctrl",
		"ctrl+shift",
		"ctrl+shift+",
		"ctrl++",
		"ctrl+-",
		"ctrl+=",
		"ctrl+\\",
		"ctrl+]",
		"ctrl+a+b",
		"meta+a",
		"ctrl+meta+a",
		"ctrl+ ",
		"ctrl+é",
		"ctrl+😀",
		"hyper+a",
		"ctrl+altgr+a",
		"   ",
		"	",
	];

	// matchesKey: the corpus sequences against a broad identifier list, both directions, per protocol.
	const bindingIds = [];
	for (const prefix of PREFIXES) {
		for (const key of NAMED_KEYS) bindingIds.push(`${prefix}${key}`);
	}
	for (const prefix of PREFIXES) {
		for (const key of PRINTABLES) bindingIds.push(`${prefix}${key}`);
	}
	for (const spelling of oddSpellings) bindingIds.push(spelling);
	bindingIds.push("ctrl+]", "ctrl+alt+]", "ctrl+\\", "ctrl+alt+\\", "ctrl+-", "ctrl+alt+-", "shift+tab");
	// Deduplicate, keeping order.
	const seen = new Set();
	const uniqueBindingIds = [];
	for (const id of bindingIds) {
		if (!seen.has(id)) {
			seen.add(id);
			uniqueBindingIds.push(id);
		}
	}

	// A sample of the corpus, so the cross product stays a readable size while still covering every
	// encoding family.
	const sampled = [];
	for (let i = 0; i < allSequences.length; i += 7) sampled.push(allSequences[i]);
	for (const input of [
		"\x00",
		"\x08",
		"\x09",
		"\x0d",
		"\x1b",
		"\x7f",
		" ",
		"a",
		"A",
		"+",
		"\x1b\r",
		"\x1b ",
		"\x1b\x7f",
		"\x1b[Z",
		"\x1b[1;5D",
		"\x1b[1;3C",
		"\x1b[106;5u",
		"\x1b[97;5u",
		"\x1b[97:43;2u",
		"\x1b[27;5;97~",
		"\x1b[57414;2u",
	]) {
		if (!sampled.includes(input)) sampled.push(input);
	}

	/** @type {{input: string, kitty: boolean, keyId: string, matches: boolean}[]} */
	// Stored compactly: matching pairs only, as `[inputIndex, keyIdIndex]`, per protocol state.
	// The fixture would grow to ~130 MB as one object per pair, and an index pair is the same
	// assertion: the test walks the full cross product and compares the set of matches.
	const matchedPairs = { off: [], on: [] };
	for (const kitty of [false, true]) {
		setKittyProtocolActive(kitty);
		const pairs = kitty ? matchedPairs.on : matchedPairs.off;
		for (let inputIndex = 0; inputIndex < sampled.length; inputIndex++) {
			for (let keyIdIndex = 0; keyIdIndex < uniqueBindingIds.length; keyIdIndex++) {
				if (matchesKey(sampled[inputIndex], uniqueBindingIds[keyIdIndex])) {
					pairs.push([inputIndex, keyIdIndex]);
				}
			}
		}
	}
	const matchCases = { inputs: sampled, keyIds: uniqueBindingIds, ...matchedPairs };

	// decodeKittyPrintable / decodePrintableKey over the corpus and a printable-focused subset.
	/** @type {{input: string, kittyPrintable: string | null, printable: string | null}[]} */
	const decodeCases = [];
	for (const input of allSequences) {
		decodeCases.push({
			input,
			kittyPrintable: decodeKittyPrintable(input) ?? null,
			printable: decodePrintableKey(input) ?? null,
		});
	}

	// Confirming that the protocol flag is readable and that the corpus left it in a known state.
	setKittyProtocolActive(false);
	const protocolProbe = { initial: isKittyProtocolActive() };

	// -------------------------------------------------------------------------
	// Keybindings: the default table, user configuration, conflicts, page index.
	// -------------------------------------------------------------------------

	const defaultTable = Object.entries(TUI_KEYBINDINGS).map(([id, definition]) => ({
		id,
		defaultKeys: Array.isArray(definition.defaultKeys) ? [...definition.defaultKeys] : [definition.defaultKeys],
		description: definition.description ?? null,
	}));
	const bindingIdsInOrder = defaultTable.map((entry) => entry.id);

	/**
	 * Snapshot a manager. Objects are emitted as ordered `[id, keys]` pairs: the original resolves
	 * bindings in object insertion order, and a JSON object would lose that order.
	 */
	function snapshot(manager) {
		return {
			keys: bindingIdsInOrder.map((id) => [id, manager.getKeys(id)]),
			conflicts: manager.getConflicts().map((conflict) => ({
				key: conflict.key,
				keybindings: [...conflict.keybindings],
			})),
			resolved: Object.entries(manager.getResolvedBindings()).map(([id, keys]) => [
				id,
				Array.isArray(keys) ? keys : [keys],
			]),
			userBindings: Object.entries(manager.getUserBindings()).map(([id, keys]) => [
				id,
				Array.isArray(keys) ? keys : [keys],
			]),
		};
	}

	/** @type {{name: string, userBindings: Record<string, string | string[]>, snapshot: object}[]} */
	const managerCases = [];
	const configs = [
		["empty", {}],
		["submit-rebound", { "tui.input.submit": ["enter", "ctrl+enter"] }],
		["select-up-extended", { "tui.select.up": ["up", "ctrl+p"] }],
		["direct-conflict", { "tui.input.submit": "ctrl+x", "tui.select.confirm": "ctrl+x" }],
		["three-way-conflict", {
			"tui.input.submit": "ctrl+x",
			"tui.select.confirm": "ctrl+x",
			"tui.select.cancel": ["escape", "ctrl+x"],
		}],
		["duplicate-keys-in-one-binding", {
			"tui.input.newLine": ["ctrl+j", "ctrl+j", "shift+enter", "shift+enter"],
		}],
		["unbind", { "tui.input.submit": [], "tui.select.confirm": [] }],
		["single-key-not-array", { "tui.editor.cursorUp": "ctrl+p" }],
		["unknown-action", { "tui.someUnknown.action": "ctrl+x", "tui.input.submit": "ctrl+x" }],
		["case-folded-spellings", { "tui.input.submit": "CTRL+X", "tui.select.confirm": "ctrl+x" }],
		["conflict-with-default-only", { "tui.editor.cursorDown": "up" }],
	];
	for (const [name, config] of configs) {
		const manager = new KeybindingsManager(TUI_KEYBINDINGS, config);
		// The configuration is emitted as ordered pairs: JSON object key order would be lost, and the
		// original resolves and reports conflicts in configuration order.
		managerCases.push({
			name,
			userBindings: Object.entries(config),
			snapshot: snapshot(manager),
		});
	}

	// A manager rebind sequence, as an ordered event list: this is how the test exercises
	// setUserBindings on a live manager.
	const managerEvents = [];
	{
		const manager = new KeybindingsManager(TUI_KEYBINDINGS);
		managerEvents.push({ op: "getKeys", args: ["tui.input.submit"], result: manager.getKeys("tui.input.submit") });
		managerEvents.push({ op: "getConflicts", args: [], result: manager.getConflicts() });
		managerEvents.push({
			op: "setUserBindings",
			args: [["tui.input.submit", "ctrl+enter"]],
			result: null,
		});
		manager.setUserBindings({ "tui.input.submit": "ctrl+enter" });
		managerEvents.push({ op: "getKeys", args: ["tui.input.submit"], result: manager.getKeys("tui.input.submit") });
		managerEvents.push({
			op: "getUserBindings",
			args: [],
			result: Object.entries(manager.getUserBindings()).map(([id, keys]) => [
				id,
				Array.isArray(keys) ? keys : [keys],
			]),
		});
		managerEvents.push({
			op: "setUserBindings",
			args: [
				["tui.input.submit", "ctrl+enter"],
				["tui.select.confirm", "ctrl+enter"],
			],
			result: null,
		});
		manager.setUserBindings({ "tui.input.submit": "ctrl+enter", "tui.select.confirm": "ctrl+enter" });
		managerEvents.push({ op: "getConflicts", args: [], result: manager.getConflicts() });
		managerEvents.push({ op: "setUserBindings", args: [], result: null });
		manager.setUserBindings({});
		managerEvents.push({ op: "getKeys", args: ["tui.input.submit"], result: manager.getKeys("tui.input.submit") });
		managerEvents.push({
			op: "getResolvedBindings",
			args: [],
			result: Object.entries(manager.getResolvedBindings()).map(([id, keys]) => [
				id,
				Array.isArray(keys) ? keys : [keys],
			]),
		});
	}

	// getSelectPageIndex: input x selected index x item count x page size.
	/** @type {{data: string, selectedIndex: number, itemCount: number, pageSize: number, index: number | null}[]} */
	const pageIndexCases = [];
	{
		const manager = new KeybindingsManager(TUI_KEYBINDINGS);
		const pageInputs = ["\x1b[5~", "\x1b[6~", "\x1b[5;5~", "\x1b[6;5~", "\x1b[5;2~", "a", "\x1b", " "];
		for (const data of pageInputs) {
			for (const selectedIndex of [0, 1, 3, 9, 10]) {
				for (const itemCount of [0, 1, 5, 10]) {
					for (const pageSize of [0, 1, 3, 10]) {
						pageIndexCases.push({
							data,
							selectedIndex,
							itemCount,
							pageSize,
							index: getSelectPageIndex(manager, data, selectedIndex, itemCount, pageSize) ?? null,
						});
					}
				}
			}
		}
	}

	// Global registry: an ordered list of events, because the port keeps it in module state.
	// `setKeybindings` is recorded as an event rather than implied, so the replay order is explicit.
	/** @type {{op: string, args: any, result: any}[]} */
	const registryEvents = [];
	{
		// `getKeybindings()` builds the default manager on first use.
		registryEvents.push({
			op: "getKeys",
			args: ["tui.input.submit"],
			result: getKeybindings().getKeys("tui.input.submit"),
		});
		registryEvents.push({
			op: "identity",
			args: [],
			result: getKeybindings() === getKeybindings(),
		});

		registryEvents.push({
			op: "setKeybindings",
			args: [["tui.input.submit", "ctrl+enter"]],
			result: null,
		});
		setKeybindings(new KeybindingsManager(TUI_KEYBINDINGS, { "tui.input.submit": "ctrl+enter" }));
		registryEvents.push({
			op: "getKeys",
			args: ["tui.input.submit"],
			result: getKeybindings().getKeys("tui.input.submit"),
		});

		// Restore the default table so later cases start from a known state.
		registryEvents.push({ op: "setKeybindings", args: [], result: null });
		setKeybindings(new KeybindingsManager(TUI_KEYBINDINGS));
		registryEvents.push({
			op: "getKeys",
			args: ["tui.input.submit"],
			result: getKeybindings().getKeys("tui.input.submit"),
		});
		registryEvents.push({
			op: "identity",
			args: [],
			result: getKeybindings() === getKeybindings(),
		});
	}

	// matches() through a manager: binding ids x corpus inputs, so the registry path is covered too.
	/** @type {any[]} */
	let managerMatchConfig = [];
	/** @type {{keybinding: string, input: string, matches: boolean}[]} */
	const managerMatchCases = [];
	{
		managerMatchConfig = [
			["tui.input.submit", ["enter", "ctrl+enter"]],
			["tui.select.cancel", ["escape", "ctrl+c"]],
		];
		const manager = new KeybindingsManager(TUI_KEYBINDINGS, Object.fromEntries(managerMatchConfig));
		const inputs = ["\r", "\n", "\x1b", "\x03", "\x1b[13;5u", "\x1b[27;5;13~", "\x1b[Z", "a"];
		for (const keybinding of ["tui.input.submit", "tui.select.cancel", "tui.input.tab", "tui.unknown"]) {
			for (const input of inputs) {
				managerMatchCases.push({ keybinding, input, matches: manager.matches(input, keybinding) });
			}
		}
	}

	// Randomized sequences: mutation fuzz over the corpus, to catch grammar edge cases a hand-written
	// list misses. Kept deterministic through the seeded PRNG. The protocol flag is recorded because
	// it decides the branch `\x1b<key>` and `\n` take.
	const fuzzCases = [];
	{
		setKittyProtocolActive(false);
		const alphabet = [..."\x1b[;:0123456789ABCDHSu~PQRSabcq"];
		for (let i = 0; i < 3000; i++) {
			const length = 1 + Math.floor(random() * 8);
			let input = "";
			for (let j = 0; j < length; j++) {
				input += alphabet[Math.floor(random() * alphabet.length)];
			}
			fuzzCases.push({
				input,
				kitty: false,
				key: parseKey(input) ?? null,
				kittyPrintable: decodeKittyPrintable(input) ?? null,
			});
		}
	}

	return {
		parseCases,
		builderCases,
		combinationCases,
		matchCases,
		decodeCases,
		fuzzCases,
		protocolProbe,
		defaultTable,
		managerCases,
		managerEvents,
		pageIndexCases,
		registryEvents,
		managerMatchCases,
		managerMatchConfig,
	};
}
