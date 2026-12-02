// `@earendil-works/pi-tui`'s keyboard surface: `Key`, `matchesKey`, `parseKey` and the release check.
//
// This is `packages/tui/src/keys.ts`, which is a table and a parser rather than a component: the
// identifiers a binding names (`"ctrl+shift+p"`, `"escape"`, ``"`"``), the legacy terminal sequences
// and the Kitty protocol's CSI-u form that produce them, and the one function that decides whether a
// raw input chunk is the key a binding names. All of it is arithmetic over the input string, so it
// lives here rather than behind a host call: the terminal that produced the chunk is the host's, but
// what the chunk means is the extension's business - an extension draws its own input handling.
//
// It lives in its own file because it is the largest single surface `pi_tui.js` exports (the original
// is 1400 lines) and because `pi_tui.js`'s components are its first caller: `Input` and `Editor` decide
// what a key is with `matchesKey`.
"use strict";

(function () {
	// --- the key identifiers ----------------------------------------------------------------

	/**
	 * Whether the terminal speaks the Kitty keyboard protocol.
	 *
	 * The original keeps this as module state that its terminal sets after detection. The terminal in
	 * this build never enables the protocol, so the answer is the legacy reading - which is what the
	 * original sees too until its terminal negotiates it, and the only reading a build whose terminal
	 * does not negotiate it can honestly report.
	 */
	function kittyProtocolActive() {
		return false;
	}

	/** The symbols a key identifier may name, `SYMBOL_KEYS`. */
	const SYMBOL_KEYS = new Set([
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
	]);

	/** The symbols a Kitty sequence reports as shift plus a physical key. */
	const SHIFTED_SYMBOL_KEYS = new Set("~!@#$%^&*()_+|{}:<>?");

	const MODIFIER_NAMES = ["shift", "alt", "ctrl", "super"];
	const MODIFIERS = { shift: 1, alt: 2, ctrl: 4, super: 8 };
	/** Caps Lock and Num Lock, which a Kitty modifier mask may carry and a binding never names. */
	const LOCK_MASK = 64 + 128;

	const CODEPOINTS = {
		escape: 27,
		tab: 9,
		enter: 13,
		space: 32,
		backspace: 127,
		kpEnter: 57414,
	};

	const ARROW_CODEPOINTS = { up: -1, down: -2, right: -3, left: -4 };

	const FUNCTIONAL_CODEPOINTS = {
		delete: -10,
		insert: -11,
		pageUp: -12,
		pageDown: -13,
		home: -14,
		end: -15,
		f1: -21,
		f2: -22,
		f3: -23,
		f4: -24,
		f5: -25,
		f6: -26,
		f7: -27,
		f8: -28,
		f9: -29,
		f10: -30,
		f11: -31,
		f12: -32,
	};

	/** Kitty's functional keypad keys, which stand for the key whose codepoint they map to. */
	const KITTY_FUNCTIONAL_KEY_EQUIVALENTS = new Map([
		[57399, 48],
		[57400, 49],
		[57401, 50],
		[57402, 51],
		[57403, 52],
		[57404, 53],
		[57405, 54],
		[57406, 55],
		[57407, 56],
		[57408, 57],
		[57409, 46],
		[57410, 47],
		[57411, 42],
		[57412, 45],
		[57413, 43],
		[57415, 61],
		[57416, 44],
		[57417, ARROW_CODEPOINTS.left],
		[57418, ARROW_CODEPOINTS.right],
		[57419, ARROW_CODEPOINTS.up],
		[57420, ARROW_CODEPOINTS.down],
		[57421, FUNCTIONAL_CODEPOINTS.pageUp],
		[57422, FUNCTIONAL_CODEPOINTS.pageDown],
		[57423, FUNCTIONAL_CODEPOINTS.home],
		[57424, FUNCTIONAL_CODEPOINTS.end],
		[57425, FUNCTIONAL_CODEPOINTS.insert],
		[57426, FUNCTIONAL_CODEPOINTS.delete],
	]);

	function normalizeKittyFunctionalCodepoint(codepoint) {
		const mapped = KITTY_FUNCTIONAL_KEY_EQUIVALENTS.get(codepoint);
		return mapped === undefined ? codepoint : mapped;
	}

	function normalizeShiftedLetterIdentityCodepoint(codepoint, modifier) {
		const effectiveModifier = modifier & ~LOCK_MASK;
		if ((effectiveModifier & MODIFIERS.shift) !== 0 && codepoint >= 65 && codepoint <= 90) {
			return codepoint + 32;
		}
		return codepoint;
	}

	function getLogicalShiftedSymbolCandidate(codepoint, modifier, allowedSymbols) {
		if (codepoint === undefined || (modifier & MODIFIERS.shift) === 0) return undefined;
		const normalizedCodepoint = normalizeKittyFunctionalCodepoint(codepoint);
		if (!allowedSymbols.has(String.fromCharCode(normalizedCodepoint))) return undefined;
		return { codepoint: normalizedCodepoint, modifier: modifier & ~MODIFIERS.shift };
	}

	/** The sequences a legacy terminal sends for each special key, `LEGACY_KEY_SEQUENCES`. */
	const LEGACY_KEY_SEQUENCES = {
		up: ["\x1b[A", "\x1bOA"],
		down: ["\x1b[B", "\x1bOB"],
		right: ["\x1b[C", "\x1bOC"],
		left: ["\x1b[D", "\x1bOD"],
		home: ["\x1b[H", "\x1bOH", "\x1b[1~", "\x1b[7~"],
		end: ["\x1b[F", "\x1bOF", "\x1b[4~", "\x1b[8~"],
		insert: ["\x1b[2~"],
		delete: ["\x1b[3~"],
		pageUp: ["\x1b[5~", "\x1b[[5~"],
		pageDown: ["\x1b[6~", "\x1b[[6~"],
		clear: ["\x1b[E", "\x1bOE"],
		f1: ["\x1bOP", "\x1b[11~", "\x1b[[A"],
		f2: ["\x1bOQ", "\x1b[12~", "\x1b[[B"],
		f3: ["\x1bOR", "\x1b[13~", "\x1b[[C"],
		f4: ["\x1bOS", "\x1b[14~", "\x1b[[D"],
		f5: ["\x1b[15~", "\x1b[[E"],
		f6: ["\x1b[17~"],
		f7: ["\x1b[18~"],
		f8: ["\x1b[19~"],
		f9: ["\x1b[20~"],
		f10: ["\x1b[21~"],
		f11: ["\x1b[23~"],
		f12: ["\x1b[24~"],
	};

	const LEGACY_SHIFT_SEQUENCES = {
		up: ["\x1b[a"],
		down: ["\x1b[b"],
		right: ["\x1b[c"],
		left: ["\x1b[d"],
		clear: ["\x1b[e"],
		insert: ["\x1b[2$"],
		delete: ["\x1b[3$"],
		pageUp: ["\x1b[5$"],
		pageDown: ["\x1b[6$"],
		home: ["\x1b[7$"],
		end: ["\x1b[8$"],
	};

	const LEGACY_CTRL_SEQUENCES = {
		up: ["\x1bOa"],
		down: ["\x1bOb"],
		right: ["\x1bOc"],
		left: ["\x1bOd"],
		clear: ["\x1bOe"],
		insert: ["\x1b[2^"],
		delete: ["\x1b[3^"],
		pageUp: ["\x1b[5^"],
		pageDown: ["\x1b[6^"],
		home: ["\x1b[7^"],
		end: ["\x1b[8^"],
	};

	/** The legacy sequences that are unambiguous, and the identifier each one is. */
	const LEGACY_SEQUENCE_KEY_IDS = {
		"\x1bOA": "up",
		"\x1bOB": "down",
		"\x1bOC": "right",
		"\x1bOD": "left",
		"\x1bOH": "home",
		"\x1bOF": "end",
		"\x1b[E": "clear",
		"\x1bOE": "clear",
		"\x1bOe": "ctrl+clear",
		"\x1b[e": "shift+clear",
		"\x1b[2~": "insert",
		"\x1b[2$": "shift+insert",
		"\x1b[2^": "ctrl+insert",
		"\x1b[3$": "shift+delete",
		"\x1b[3^": "ctrl+delete",
		"\x1b[[5~": "pageUp",
		"\x1b[[6~": "pageDown",
		"\x1b[a": "shift+up",
		"\x1b[b": "shift+down",
		"\x1b[c": "shift+right",
		"\x1b[d": "shift+left",
		"\x1bOa": "ctrl+up",
		"\x1bOb": "ctrl+down",
		"\x1bOc": "ctrl+right",
		"\x1bOd": "ctrl+left",
		"\x1b[5$": "shift+pageUp",
		"\x1b[6$": "shift+pageDown",
		"\x1b[7$": "shift+home",
		"\x1b[8$": "shift+end",
		"\x1b[5^": "ctrl+pageUp",
		"\x1b[6^": "ctrl+pageDown",
		"\x1b[7^": "ctrl+home",
		"\x1b[8^": "ctrl+end",
		"\x1bOP": "f1",
		"\x1bOQ": "f2",
		"\x1bOR": "f3",
		"\x1bOS": "f4",
		"\x1b[11~": "f1",
		"\x1b[12~": "f2",
		"\x1b[13~": "f3",
		"\x1b[14~": "f4",
		"\x1b[[A": "f1",
		"\x1b[[B": "f2",
		"\x1b[[C": "f3",
		"\x1b[[D": "f4",
		"\x1b[[E": "f5",
		"\x1b[15~": "f5",
		"\x1b[17~": "f6",
		"\x1b[18~": "f7",
		"\x1b[19~": "f8",
		"\x1b[20~": "f9",
		"\x1b[21~": "f10",
		"\x1b[23~": "f11",
		"\x1b[24~": "f12",
		"\x1bb": "alt+left",
		"\x1bf": "alt+right",
		"\x1bp": "alt+up",
		"\x1bn": "alt+down",
	};

	function matchesLegacySequence(data, sequences) {
		return sequences.includes(data);
	}

	function matchesLegacyModifierSequence(data, key, modifier) {
		if (modifier === MODIFIERS.shift) return matchesLegacySequence(data, LEGACY_SHIFT_SEQUENCES[key]);
		if (modifier === MODIFIERS.ctrl) return matchesLegacySequence(data, LEGACY_CTRL_SEQUENCES[key]);
		return false;
	}

	// --- the parsers ------------------------------------------------------------------------

	function parseEventType(text) {
		if (!text) return "press";
		const value = Number.parseInt(text, 10);
		if (value === 2) return "repeat";
		if (value === 3) return "release";
		return "press";
	}

	/**
	 * The Kitty protocol's CSI-u form: `<codepoint>[:<shifted>[:<base>]];<mod>[:<event>]`, plus the
	 * arrow, functional (`<num>~`), Home/End and F1/F2/F4 (`P`/`Q`/`S`) forms.
	 */
	function parseKittySequence(data) {
		const csiUMatch = data.match(/^\x1b\[(\d+)(?::(\d*))?(?::(\d+))?(?:;(\d+))?(?::(\d+))?u$/);
		if (csiUMatch) {
			const codepoint = Number.parseInt(csiUMatch[1], 10);
			const shiftedKey = csiUMatch[2] && csiUMatch[2].length > 0 ? Number.parseInt(csiUMatch[2], 10) : undefined;
			const baseLayoutKey = csiUMatch[3] ? Number.parseInt(csiUMatch[3], 10) : undefined;
			const modValue = csiUMatch[4] ? Number.parseInt(csiUMatch[4], 10) : 1;
			const eventType = parseEventType(csiUMatch[5]);
			return { codepoint, shiftedKey, baseLayoutKey, modifier: modValue - 1, eventType };
		}

		const arrowMatch = data.match(/^\x1b\[1;(\d+)(?::(\d+))?([ABCD])$/);
		if (arrowMatch) {
			const modValue = Number.parseInt(arrowMatch[1], 10);
			const eventType = parseEventType(arrowMatch[2]);
			const arrowCodes = { A: -1, B: -2, C: -3, D: -4 };
			return { codepoint: arrowCodes[arrowMatch[3]], modifier: modValue - 1, eventType };
		}

		const funcMatch = data.match(/^\x1b\[(\d+)(?:;(\d+))?(?::(\d+))?~$/);
		if (funcMatch) {
			const keyNum = Number.parseInt(funcMatch[1], 10);
			const modValue = funcMatch[2] ? Number.parseInt(funcMatch[2], 10) : 1;
			const eventType = parseEventType(funcMatch[3]);
			const funcCodes = {
				2: FUNCTIONAL_CODEPOINTS.insert,
				3: FUNCTIONAL_CODEPOINTS.delete,
				5: FUNCTIONAL_CODEPOINTS.pageUp,
				6: FUNCTIONAL_CODEPOINTS.pageDown,
				7: FUNCTIONAL_CODEPOINTS.home,
				8: FUNCTIONAL_CODEPOINTS.end,
				11: FUNCTIONAL_CODEPOINTS.f1,
				12: FUNCTIONAL_CODEPOINTS.f2,
				13: FUNCTIONAL_CODEPOINTS.f3,
				14: FUNCTIONAL_CODEPOINTS.f4,
				15: FUNCTIONAL_CODEPOINTS.f5,
				17: FUNCTIONAL_CODEPOINTS.f6,
				18: FUNCTIONAL_CODEPOINTS.f7,
				19: FUNCTIONAL_CODEPOINTS.f8,
				20: FUNCTIONAL_CODEPOINTS.f9,
				21: FUNCTIONAL_CODEPOINTS.f10,
				23: FUNCTIONAL_CODEPOINTS.f11,
				24: FUNCTIONAL_CODEPOINTS.f12,
			};
			const codepoint = funcCodes[keyNum];
			if (codepoint !== undefined) return { codepoint, modifier: modValue - 1, eventType };
		}

		const homeEndMatch = data.match(/^\x1b\[1;(\d+)(?::(\d+))?([HF])$/);
		if (homeEndMatch) {
			const modValue = Number.parseInt(homeEndMatch[1], 10);
			const eventType = parseEventType(homeEndMatch[2]);
			const codepoint = homeEndMatch[3] === "H" ? FUNCTIONAL_CODEPOINTS.home : FUNCTIONAL_CODEPOINTS.end;
			return { codepoint, modifier: modValue - 1, eventType };
		}

		const fKeyMatch = data.match(/^\x1b\[(?:1;(\d+)(?::(\d+))?)?([PQS])$/);
		if (fKeyMatch) {
			const modValue = fKeyMatch[1] ? Number.parseInt(fKeyMatch[1], 10) : 1;
			const eventType = parseEventType(fKeyMatch[2]);
			const fKeyCodes = { P: FUNCTIONAL_CODEPOINTS.f1, Q: FUNCTIONAL_CODEPOINTS.f2, S: FUNCTIONAL_CODEPOINTS.f4 };
			return { codepoint: fKeyCodes[fKeyMatch[3]], modifier: modValue - 1, eventType };
		}

		return null;
	}

	function matchesKittySequence(data, expectedCodepoint, expectedModifier) {
		const parsed = parseKittySequence(data);
		if (!parsed) return false;
		const actualMod = parsed.modifier & ~LOCK_MASK;
		const expectedMod = expectedModifier & ~LOCK_MASK;

		const normalizedCodepoint = normalizeShiftedLetterIdentityCodepoint(
			normalizeKittyFunctionalCodepoint(parsed.codepoint),
			parsed.modifier,
		);
		const normalizedExpectedCodepoint = normalizeShiftedLetterIdentityCodepoint(
			normalizeKittyFunctionalCodepoint(expectedCodepoint),
			expectedModifier,
		);

		// The physical spelling: the primary codepoint and every reported modifier agree.
		if (actualMod === expectedMod && normalizedCodepoint === normalizedExpectedCodepoint) return true;

		// The logical spelling: Kitty reports "+" as Shift plus the physical "=" key, and a binding
		// names the symbol, so the implicit Shift is consumed while Ctrl, Alt and Super stay.
		const logicalShiftedSymbol = getLogicalShiftedSymbolCandidate(parsed.shiftedKey, actualMod, SYMBOL_KEYS);
		if (
			logicalShiftedSymbol &&
			(logicalShiftedSymbol.modifier & ~LOCK_MASK) === expectedMod &&
			logicalShiftedSymbol.codepoint === normalizeKittyFunctionalCodepoint(expectedCodepoint)
		) {
			return true;
		}

		if (actualMod !== expectedMod) return false;

		// The base-layout spelling, for a non-Latin layout: the codepoint is authoritative when it is
		// already a Latin letter or a known symbol, so a remapped layout cannot make one key match
		// another.
		if (parsed.baseLayoutKey !== undefined && parsed.baseLayoutKey === expectedCodepoint) {
			const codepoint = normalizedCodepoint;
			const isLatinLetter = codepoint >= 97 && codepoint <= 122;
			const isKnownSymbol = SYMBOL_KEYS.has(String.fromCharCode(codepoint));
			if (!isLatinLetter && !isKnownSymbol) return true;
		}

		return false;
	}

	/** xterm's `modifyOtherKeys` form, which a terminal without Kitty support sends instead. */
	function parseModifyOtherKeysSequence(data) {
		const match = data.match(/^\x1b\[27;(\d+);(\d+)~$/);
		if (!match) return null;
		return { codepoint: Number.parseInt(match[2], 10), modifier: Number.parseInt(match[1], 10) - 1 };
	}

	function matchesModifyOtherKeys(data, expectedKeycode, expectedModifier) {
		const parsed = parseModifyOtherKeysSequence(data);
		if (!parsed) return false;
		return parsed.codepoint === expectedKeycode && parsed.modifier === expectedModifier;
	}

	function matchesPrintableModifyOtherKeys(data, expectedKeycode, expectedModifier) {
		const parsed = parseModifyOtherKeysSequence(data);
		if (!parsed) return false;
		const physicalMatch =
			parsed.modifier === expectedModifier &&
			normalizeShiftedLetterIdentityCodepoint(parsed.codepoint, parsed.modifier) ===
				normalizeShiftedLetterIdentityCodepoint(expectedKeycode, expectedModifier);
		if (physicalMatch) return true;
		const logicalShiftedSymbol = getLogicalShiftedSymbolCandidate(
			parsed.codepoint,
			parsed.modifier,
			SHIFTED_SYMBOL_KEYS,
		);
		return (
			logicalShiftedSymbol !== undefined &&
			logicalShiftedSymbol.modifier === expectedModifier &&
			logicalShiftedSymbol.codepoint === expectedKeycode
		);
	}

	/** Whether the session is a Windows Terminal window, where raw 0x08 is Ctrl+Backspace. */
	function isWindowsTerminalSession() {
		const env = (globalThis.process && globalThis.process.env) || {};
		return Boolean(env.WT_SESSION) && !env.SSH_CONNECTION && !env.SSH_CLIENT && !env.SSH_TTY;
	}

	function matchesRawBackspace(data, expectedModifier) {
		if (data === "\x7f") return expectedModifier === 0;
		if (data !== "\x08") return false;
		return isWindowsTerminalSession() ? expectedModifier === MODIFIERS.ctrl : expectedModifier === 0;
	}

	/** The control character a key sends under Ctrl: `code & 0x1f`, with `-` as `_`. */
	function rawCtrlChar(key) {
		const char = key.toLowerCase();
		const code = char.charCodeAt(0);
		if ((code >= 97 && code <= 122) || char === "[" || char === "\\" || char === "]" || char === "_") {
			return String.fromCharCode(code & 0x1f);
		}
		if (char === "-") return String.fromCharCode(31);
		return null;
	}

	function isDigitKey(key) {
		return key >= "0" && key <= "9";
	}

	/** A key name with its modifiers spelled as a prefix: `keyName` and `4` answer `"ctrl+keyName"`. */
	function formatKeyNameWithModifiers(keyName, modifier) {
		const mods = [];
		const effectiveMod = modifier & ~LOCK_MASK;
		const supportedModifierMask = MODIFIERS.shift | MODIFIERS.ctrl | MODIFIERS.alt | MODIFIERS.super;
		if ((effectiveMod & ~supportedModifierMask) !== 0) return undefined;
		if (effectiveMod & MODIFIERS.shift) mods.push("shift");
		if (effectiveMod & MODIFIERS.ctrl) mods.push("ctrl");
		if (effectiveMod & MODIFIERS.alt) mods.push("alt");
		if (effectiveMod & MODIFIERS.super) mods.push("super");
		return mods.length > 0 ? `${mods.join("+")}+${keyName}` : keyName;
	}

	/** A parsed codepoint and modifier as the identifier a binding spells. */
	function formatParsedKey(codepoint, modifier, baseLayoutKey) {
		const normalizedCodepoint = normalizeKittyFunctionalCodepoint(codepoint);
		const identityCodepoint = normalizeShiftedLetterIdentityCodepoint(normalizedCodepoint, modifier);

		const isLatinLetter = identityCodepoint >= 97 && identityCodepoint <= 122;
		const isDigit = identityCodepoint >= 48 && identityCodepoint <= 57;
		const isKnownSymbol = SYMBOL_KEYS.has(String.fromCharCode(identityCodepoint));
		const effectiveCodepoint =
			isLatinLetter || isDigit || isKnownSymbol ? identityCodepoint : (baseLayoutKey === undefined ? identityCodepoint : baseLayoutKey);

		let keyName;
		if (effectiveCodepoint === CODEPOINTS.escape) keyName = "escape";
		else if (effectiveCodepoint === CODEPOINTS.tab) keyName = "tab";
		else if (effectiveCodepoint === CODEPOINTS.enter || effectiveCodepoint === CODEPOINTS.kpEnter) keyName = "enter";
		else if (effectiveCodepoint === CODEPOINTS.space) keyName = "space";
		else if (effectiveCodepoint === CODEPOINTS.backspace) keyName = "backspace";
		else if (effectiveCodepoint === FUNCTIONAL_CODEPOINTS.delete) keyName = "delete";
		else if (effectiveCodepoint === FUNCTIONAL_CODEPOINTS.insert) keyName = "insert";
		else if (effectiveCodepoint === FUNCTIONAL_CODEPOINTS.home) keyName = "home";
		else if (effectiveCodepoint === FUNCTIONAL_CODEPOINTS.end) keyName = "end";
		else if (effectiveCodepoint === FUNCTIONAL_CODEPOINTS.pageUp) keyName = "pageUp";
		else if (effectiveCodepoint === FUNCTIONAL_CODEPOINTS.pageDown) keyName = "pageDown";
		else if (effectiveCodepoint <= FUNCTIONAL_CODEPOINTS.f1 && effectiveCodepoint >= FUNCTIONAL_CODEPOINTS.f12) {
			keyName = `f${FUNCTIONAL_CODEPOINTS.f1 - effectiveCodepoint + 1}`;
		} else if (effectiveCodepoint === ARROW_CODEPOINTS.up) keyName = "up";
		else if (effectiveCodepoint === ARROW_CODEPOINTS.down) keyName = "down";
		else if (effectiveCodepoint === ARROW_CODEPOINTS.left) keyName = "left";
		else if (effectiveCodepoint === ARROW_CODEPOINTS.right) keyName = "right";
		else if (effectiveCodepoint >= 48 && effectiveCodepoint <= 57) keyName = String.fromCharCode(effectiveCodepoint);
		else if (effectiveCodepoint >= 97 && effectiveCodepoint <= 122) keyName = String.fromCharCode(effectiveCodepoint);
		else if (SYMBOL_KEYS.has(String.fromCharCode(effectiveCodepoint))) keyName = String.fromCharCode(effectiveCodepoint);

		if (!keyName) return undefined;
		return formatKeyNameWithModifiers(keyName, modifier);
	}

	/** `parseKey`: the identifier a raw input chunk is, or `undefined` when it is not a key. */
	function parseKey(data) {
		const kitty = parseKittySequence(data);
		if (kitty) {
			const logicalShiftedSymbol = getLogicalShiftedSymbolCandidate(kitty.shiftedKey, kitty.modifier, SYMBOL_KEYS);
			return formatParsedKey(
				logicalShiftedSymbol ? logicalShiftedSymbol.codepoint : kitty.codepoint,
				logicalShiftedSymbol ? logicalShiftedSymbol.modifier : kitty.modifier,
				kitty.baseLayoutKey,
			);
		}

		const modifyOtherKeys = parseModifyOtherKeysSequence(data);
		if (modifyOtherKeys) {
			const logicalShiftedSymbol = getLogicalShiftedSymbolCandidate(
				modifyOtherKeys.codepoint,
				modifyOtherKeys.modifier,
				SHIFTED_SYMBOL_KEYS,
			);
			return formatParsedKey(
				logicalShiftedSymbol ? logicalShiftedSymbol.codepoint : modifyOtherKeys.codepoint,
				logicalShiftedSymbol ? logicalShiftedSymbol.modifier : modifyOtherKeys.modifier,
			);
		}

		const kittyActive = kittyProtocolActive();
		if (kittyActive && (data === "\x1b\r" || data === "\n")) return "shift+enter";

		const legacyKeyId = LEGACY_SEQUENCE_KEY_IDS[data];
		if (legacyKeyId) return legacyKeyId;

		if (data === "\x1b") return "escape";
		if (data === "\x1c") return "ctrl+\\";
		if (data === "\x1d") return "ctrl+]";
		if (data === "\x1f") return "ctrl+-";
		if (data === "\x1b\x1b") return "ctrl+alt+[";
		if (data === "\x1b\x1c") return "ctrl+alt+\\";
		if (data === "\x1b\x1d") return "ctrl+alt+]";
		if (data === "\x1b\x1f") return "ctrl+alt+-";
		if (data === "\t") return "tab";
		if (data === "\r" || (!kittyActive && data === "\n") || data === "\x1bOM") return "enter";
		if (data === "\x00") return "ctrl+space";
		if (data === " ") return "space";
		if (data === "\x7f") return "backspace";
		if (data === "\x08") return isWindowsTerminalSession() ? "ctrl+backspace" : "backspace";
		if (data === "\x1b[Z") return "shift+tab";
		if (!kittyActive && data === "\x1b\r") return "alt+enter";
		if (!kittyActive && data === "\x1b ") return "alt+space";
		if (data === "\x1b\x7f" || data === "\x1b\b") return "alt+backspace";
		if (!kittyActive && data === "\x1bB") return "alt+left";
		if (!kittyActive && data === "\x1bF") return "alt+right";
		if (!kittyActive && data.length === 2 && data[0] === "\x1b") {
			const code = data.charCodeAt(1);
			if (code >= 1 && code <= 26) return `ctrl+alt+${String.fromCharCode(code + 96)}`;
			const key = String.fromCharCode(code);
			if ((code >= 97 && code <= 122) || (code >= 48 && code <= 57) || SYMBOL_KEYS.has(key)) {
				return `alt+${key}`;
			}
		}
		if (data === "\x1b[A") return "up";
		if (data === "\x1b[B") return "down";
		if (data === "\x1b[C") return "right";
		if (data === "\x1b[D") return "left";
		if (data === "\x1b[H" || data === "\x1bOH") return "home";
		if (data === "\x1b[F" || data === "\x1bOF") return "end";
		if (data === "\x1b[3~") return "delete";
		if (data === "\x1b[5~") return "pageUp";
		if (data === "\x1b[6~") return "pageDown";

		if (data.length === 1) {
			const code = data.charCodeAt(0);
			if (code >= 1 && code <= 26) return `ctrl+${String.fromCharCode(code + 96)}`;
			if (code >= 32 && code <= 126) return data;
		}

		return undefined;
	}

	// --- matching ---------------------------------------------------------------------------

	/** A key identifier split into its key and modifiers, `parseKeyId`. */
	function parseKeyId(keyId) {
		let key = String(keyId).toLowerCase();
		const modifiers = new Set();
		while (true) {
			const modifier = MODIFIER_NAMES.find((name) => key.startsWith(`${name}+`));
			if (!modifier) break;
			if (modifiers.has(modifier)) return null;
			modifiers.add(modifier);
			key = key.slice(modifier.length + 1);
		}
		if (!key || (key.includes("+") && key !== "+")) return null;
		return {
			key,
			ctrl: modifiers.has("ctrl"),
			shift: modifiers.has("shift"),
			alt: modifiers.has("alt"),
			super: modifiers.has("super"),
		};
	}

	/**
	 * `matchesKey(data, keyId)`: whether a raw input chunk is the key a binding names.
	 *
	 * The order of each branch is the original's, because it decides what an ambiguous terminal
	 * sends: a legacy sequence is tried before the Kitty form, and Ctrl+Alt+letter is a legacy ESC
	 * pair as well as a CSI-u sequence.
	 */
	function matchesKey(data, keyId) {
		const parsed = parseKeyId(keyId);
		if (!parsed) return false;

		const { key, ctrl, shift, alt, super: superModifier } = parsed;
		let modifier = 0;
		if (shift) modifier |= MODIFIERS.shift;
		if (alt) modifier |= MODIFIERS.alt;
		if (ctrl) modifier |= MODIFIERS.ctrl;
		if (superModifier) modifier |= MODIFIERS.super;
		const kittyActive = kittyProtocolActive();

		switch (key) {
			case "escape":
			case "esc":
				if (modifier !== 0) return false;
				return (
					data === "\x1b" ||
					matchesKittySequence(data, CODEPOINTS.escape, 0) ||
					matchesModifyOtherKeys(data, CODEPOINTS.escape, 0)
				);

			case "space":
				if (!kittyActive) {
					if (modifier === MODIFIERS.ctrl && data === "\x00") return true;
					if (modifier === MODIFIERS.alt && data === "\x1b ") return true;
				}
				if (modifier === 0) {
					return (
						data === " " ||
						matchesKittySequence(data, CODEPOINTS.space, 0) ||
						matchesModifyOtherKeys(data, CODEPOINTS.space, 0)
					);
				}
				return (
					matchesKittySequence(data, CODEPOINTS.space, modifier) ||
					matchesModifyOtherKeys(data, CODEPOINTS.space, modifier)
				);

			case "tab":
				if (modifier === MODIFIERS.shift) {
					return (
						data === "\x1b[Z" ||
						matchesKittySequence(data, CODEPOINTS.tab, MODIFIERS.shift) ||
						matchesModifyOtherKeys(data, CODEPOINTS.tab, MODIFIERS.shift)
					);
				}
				if (modifier === 0) return data === "\t" || matchesKittySequence(data, CODEPOINTS.tab, 0);
				return (
					matchesKittySequence(data, CODEPOINTS.tab, modifier) ||
					matchesModifyOtherKeys(data, CODEPOINTS.tab, modifier)
				);

			case "enter":
			case "return":
				if (modifier === MODIFIERS.shift) {
					if (
						matchesKittySequence(data, CODEPOINTS.enter, MODIFIERS.shift) ||
						matchesKittySequence(data, CODEPOINTS.kpEnter, MODIFIERS.shift)
					) {
						return true;
					}
					if (matchesModifyOtherKeys(data, CODEPOINTS.enter, MODIFIERS.shift)) return true;
					if (kittyActive) return data === "\x1b\r" || data === "\n";
					return false;
				}
				if (modifier === MODIFIERS.alt) {
					if (
						matchesKittySequence(data, CODEPOINTS.enter, MODIFIERS.alt) ||
						matchesKittySequence(data, CODEPOINTS.kpEnter, MODIFIERS.alt)
					) {
						return true;
					}
					if (matchesModifyOtherKeys(data, CODEPOINTS.enter, MODIFIERS.alt)) return true;
					if (!kittyActive) return data === "\x1b\r";
					return false;
				}
				if (modifier === 0) {
					return (
						data === "\r" ||
						(!kittyActive && data === "\n") ||
						data === "\x1bOM" ||
						matchesKittySequence(data, CODEPOINTS.enter, 0) ||
						matchesKittySequence(data, CODEPOINTS.kpEnter, 0)
					);
				}
				return (
					matchesKittySequence(data, CODEPOINTS.enter, modifier) ||
					matchesKittySequence(data, CODEPOINTS.kpEnter, modifier) ||
					matchesModifyOtherKeys(data, CODEPOINTS.enter, modifier)
				);

			case "backspace":
				if (modifier === MODIFIERS.alt) {
					if (data === "\x1b\x7f" || data === "\x1b\b") return true;
					return (
						matchesKittySequence(data, CODEPOINTS.backspace, MODIFIERS.alt) ||
						matchesModifyOtherKeys(data, CODEPOINTS.backspace, MODIFIERS.alt)
					);
				}
				if (modifier === MODIFIERS.ctrl) {
					if (matchesRawBackspace(data, MODIFIERS.ctrl)) return true;
					return (
						matchesKittySequence(data, CODEPOINTS.backspace, MODIFIERS.ctrl) ||
						matchesModifyOtherKeys(data, CODEPOINTS.backspace, MODIFIERS.ctrl)
					);
				}
				if (modifier === 0) {
					return (
						matchesRawBackspace(data, 0) ||
						matchesKittySequence(data, CODEPOINTS.backspace, 0) ||
						matchesModifyOtherKeys(data, CODEPOINTS.backspace, 0)
					);
				}
				return (
					matchesKittySequence(data, CODEPOINTS.backspace, modifier) ||
					matchesModifyOtherKeys(data, CODEPOINTS.backspace, modifier)
				);

			case "insert":
			case "delete":
			case "home":
			case "end":
			case "pageup":
			case "pagedown": {
				// The legacy table spells the two page keys `pageUp`/`pageDown`; an identifier is matched
				// lower-cased, which is why the two are spelled out here.
				const tableKey = key === "pageup" ? "pageUp" : key === "pagedown" ? "pageDown" : key;
				const codepoint = FUNCTIONAL_CODEPOINTS[tableKey];
				if (modifier === 0) {
					return (
						matchesLegacySequence(data, LEGACY_KEY_SEQUENCES[tableKey]) ||
						matchesKittySequence(data, codepoint, 0)
					);
				}
				if (matchesLegacyModifierSequence(data, tableKey, modifier)) return true;
				return matchesKittySequence(data, codepoint, modifier);
			}

			case "clear":
				if (modifier === 0) return matchesLegacySequence(data, LEGACY_KEY_SEQUENCES.clear);
				return matchesLegacyModifierSequence(data, "clear", modifier);

			case "up":
			case "down":
			case "left":
			case "right": {
				const arrow = ARROW_CODEPOINTS[key];
				if (modifier === MODIFIERS.alt) {
					if (key === "up") return data === "\x1bp" || matchesKittySequence(data, arrow, MODIFIERS.alt);
					if (key === "down") return data === "\x1bn" || matchesKittySequence(data, arrow, MODIFIERS.alt);
					if (key === "left") {
						return (
							data === "\x1b[1;3D" ||
							(!kittyActive && data === "\x1bB") ||
							data === "\x1bb" ||
							matchesKittySequence(data, arrow, MODIFIERS.alt)
						);
					}
					return (
						data === "\x1b[1;3C" ||
						(!kittyActive && data === "\x1bF") ||
						data === "\x1bf" ||
						matchesKittySequence(data, arrow, MODIFIERS.alt)
					);
				}
				if (modifier === MODIFIERS.ctrl && (key === "left" || key === "right")) {
					const csi = key === "left" ? "\x1b[1;5D" : "\x1b[1;5C";
					return (
						data === csi ||
						matchesLegacyModifierSequence(data, key, MODIFIERS.ctrl) ||
						matchesKittySequence(data, arrow, MODIFIERS.ctrl)
					);
				}
				if (modifier === 0) {
					return (
						matchesLegacySequence(data, LEGACY_KEY_SEQUENCES[key]) ||
						matchesKittySequence(data, arrow, 0)
					);
				}
				if (matchesLegacyModifierSequence(data, key, modifier)) return true;
				return matchesKittySequence(data, arrow, modifier);
			}

			case "f1":
			case "f2":
			case "f3":
			case "f4":
			case "f5":
			case "f6":
			case "f7":
			case "f8":
			case "f9":
			case "f10":
			case "f11":
			case "f12": {
				if (modifier === 0 && matchesLegacySequence(data, LEGACY_KEY_SEQUENCES[key])) return true;
				return matchesKittySequence(data, FUNCTIONAL_CODEPOINTS[key], modifier);
			}

			default:
				break;
		}

		// Single letters, digits and symbols.
		if (key.length === 1 && ((key >= "a" && key <= "z") || isDigitKey(key) || SYMBOL_KEYS.has(key))) {
			const codepoint = key.charCodeAt(0);
			const rawCtrl = rawCtrlChar(key);
			const isLetter = key >= "a" && key <= "z";
			const isDigit = isDigitKey(key);

			if (modifier === MODIFIERS.ctrl + MODIFIERS.alt && !kittyActive && rawCtrl) {
				if (data === `\x1b${rawCtrl}`) return true;
			}

			if (modifier === MODIFIERS.alt && !kittyActive && (isLetter || isDigit || SYMBOL_KEYS.has(key))) {
				if (data === `\x1b${key}`) return true;
			}

			if (modifier === MODIFIERS.ctrl) {
				if (rawCtrl && data === rawCtrl) return true;
				return (
					matchesKittySequence(data, codepoint, MODIFIERS.ctrl) ||
					matchesPrintableModifyOtherKeys(data, codepoint, MODIFIERS.ctrl)
				);
			}

			if (modifier === MODIFIERS.shift + MODIFIERS.ctrl) {
				return (
					matchesKittySequence(data, codepoint, MODIFIERS.shift + MODIFIERS.ctrl) ||
					matchesPrintableModifyOtherKeys(data, codepoint, MODIFIERS.shift + MODIFIERS.ctrl)
				);
			}

			if (modifier === MODIFIERS.shift) {
				if (isLetter && data === key.toUpperCase()) return true;
				return (
					matchesKittySequence(data, codepoint, MODIFIERS.shift) ||
					matchesPrintableModifyOtherKeys(data, codepoint, MODIFIERS.shift)
				);
			}

			if (modifier !== 0) {
				return (
					matchesKittySequence(data, codepoint, modifier) ||
					matchesPrintableModifyOtherKeys(data, codepoint, modifier)
				);
			}

			return (
				data === key ||
				matchesKittySequence(data, codepoint, 0) ||
				matchesPrintableModifyOtherKeys(data, codepoint, 0)
			);
		}

		return false;
	}

	/** Whether a chunk is a Kitty release event, `isKeyRelease`. */
	function isKeyRelease(data) {
		if (data.includes("\x1b[200~")) return false;
		const text = String(data);
		return [
			":3u",
			":3~",
			":3A",
			":3B",
			":3C",
			":3D",
			":3H",
			":3F",
			":3P",
			":3Q",
			":3S",
		].some((marker) => text.includes(marker));
	}

	/** Whether a chunk is a Kitty key-repeat event, `isKeyRepeat`. */
	function isKeyRepeat(data) {
		if (data.includes("\x1b[200~")) return false;
		const text = String(data);
		return [
			":2u",
			":2~",
			":2A",
			":2B",
			":2C",
			":2D",
			":2H",
			":2F",
			":2P",
			":2Q",
			":2S",
		].some((marker) => text.includes(marker));
	}

	/**
	 * The key identifiers and the functions over them, `Key` from `keys.ts`.
	 *
	 * Every member is the original's: a constant for a named key, and a function for a modifier
	 * combination, so `Key.ctrlShift("p")` is `"ctrl+shift+p"` and `Key.pageUp` is `"pageUp"`.
	 */
	const Key = {
		escape: "escape",
		esc: "esc",
		enter: "enter",
		return: "return",
		tab: "tab",
		space: "space",
		backspace: "backspace",
		delete: "delete",
		insert: "insert",
		clear: "clear",
		home: "home",
		end: "end",
		pageUp: "pageUp",
		pageDown: "pageDown",
		up: "up",
		down: "down",
		left: "left",
		right: "right",
		f1: "f1",
		f2: "f2",
		f3: "f3",
		f4: "f4",
		f5: "f5",
		f6: "f6",
		f7: "f7",
		f8: "f8",
		f9: "f9",
		f10: "f10",
		f11: "f11",
		f12: "f12",

		backtick: "`",
		hyphen: "-",
		equals: "=",
		leftbracket: "[",
		rightbracket: "]",
		backslash: "\\",
		semicolon: ";",
		quote: "'",
		comma: ",",
		period: ".",
		slash: "/",
		exclamation: "!",
		at: "@",
		hash: "#",
		dollar: "$",
		percent: "%",
		caret: "^",
		ampersand: "&",
		asterisk: "*",
		leftparen: "(",
		rightparen: ")",
		underscore: "_",
		plus: "+",
		pipe: "|",
		tilde: "~",
		leftbrace: "{",
		rightbrace: "}",
		colon: ":",
		lessthan: "<",
		greaterthan: ">",
		question: "?",

		ctrl: (key) => `ctrl+${key}`,
		shift: (key) => `shift+${key}`,
		alt: (key) => `alt+${key}`,
		super: (key) => `super+${key}`,

		ctrlShift: (key) => `ctrl+shift+${key}`,
		shiftCtrl: (key) => `shift+ctrl+${key}`,
		ctrlAlt: (key) => `ctrl+alt+${key}`,
		altCtrl: (key) => `alt+ctrl+${key}`,
		shiftAlt: (key) => `shift+alt+${key}`,
		altShift: (key) => `alt+shift+${key}`,
		ctrlSuper: (key) => `ctrl+super+${key}`,
		superCtrl: (key) => `super+ctrl+${key}`,
		shiftSuper: (key) => `shift+super+${key}`,
		superShift: (key) => `super+shift+${key}`,
		altSuper: (key) => `alt+super+${key}`,
		superAlt: (key) => `super+alt+${key}`,

		ctrlShiftAlt: (key) => `ctrl+shift+alt+${key}`,
		ctrlShiftSuper: (key) => `ctrl+shift+super+${key}`,
	};

	globalThis.__dpiTuiKeys = { Key, matchesKey, parseKey, isKeyRelease, isKeyRepeat, parseKeyId, SYMBOL_KEYS };
})();
