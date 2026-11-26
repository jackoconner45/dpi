// Keyboard input parsing and matching, ported from packages/tui/src/keys.ts.
//
// Two input encodings arrive from a terminal: the legacy escape sequences (`\x1b[A`, `\x1bOP`,
// `\x00` for ctrl+space, ...) and the Kitty keyboard protocol (CSI u), which additionally reports
// modifiers, alternate keys and press/repeat/release event types. `matches_key` decides whether raw
// input is a binding, `parse_key` names an input, and both must agree with the original exactly
// because keybindings are configured as strings.
//
// The original keeps key identifiers as plain strings and re-parses them on every match. Here the
// identifier is a parsed `KeyId` (modifiers plus key text) so a binding can be validated and
// compared cheaply, while `KeyId::parse` and `KeyId::as_str` accept and produce the original's
// strings unchanged: `TUI_KEYBINDINGS`, user configuration and `matchesKey` are all string-based,
// so the wire form cannot change.

use std::sync::atomic::{AtomicBool, Ordering};

/// Terminal modifier bits, in the Kitty/modifyOtherKeys order.
const MOD_SHIFT: i32 = 1;
const MOD_ALT: i32 = 2;
const MOD_CTRL: i32 = 4;
const MOD_SUPER: i32 = 8;

/// Caps Lock and Num Lock are reported in the modifier bits but must not affect a match.
const LOCK_MASK: i32 = 64 + 128;

/// Codepoints the original special-cases because terminals encode them as control bytes or as
/// Kitty's private-use numpad range.
const CP_ESCAPE: i64 = 27;
const CP_TAB: i64 = 9;
const CP_ENTER: i64 = 13;
const CP_SPACE: i64 = 32;
const CP_BACKSPACE: i64 = 127;
/// Numpad Enter under the Kitty protocol.
const CP_KP_ENTER: i64 = 57414;

const CP_UP: i64 = -1;
const CP_DOWN: i64 = -2;
const CP_RIGHT: i64 = -3;
const CP_LEFT: i64 = -4;

const CP_DELETE: i64 = -10;
const CP_INSERT: i64 = -11;
const CP_PAGE_UP: i64 = -12;
const CP_PAGE_DOWN: i64 = -13;
const CP_HOME: i64 = -14;
const CP_END: i64 = -15;
const CP_F1: i64 = -21;
const CP_F2: i64 = -22;
const CP_F3: i64 = -23;
const CP_F4: i64 = -24;
const CP_F5: i64 = -25;
const CP_F6: i64 = -26;
const CP_F7: i64 = -27;
const CP_F8: i64 = -28;
const CP_F9: i64 = -29;
const CP_F10: i64 = -30;
const CP_F11: i64 = -31;
const CP_F12: i64 = -32;

/// Kitty reserves this Private Use Area range for keys that are not text (F13-F35, media keys,
/// modifier keys): a CSI-u codepoint in it must never be inserted as a character.
const KITTY_FUNCTIONAL_PUA_START: i64 = 57344;
const KITTY_FUNCTIONAL_PUA_END: i64 = 63743;

/// Printable keys the original names `SYMBOL_KEYS`.
const SYMBOL_KEYS: &[char] = &[
    '`', '-', '=', '[', ']', '\\', ';', '\'', ',', '.', '/', '!', '@', '#', '$', '%', '^', '&',
    '*', '(', ')', '_', '+', '|', '~', '{', '}', ':', '<', '>', '?',
];

/// Symbols produced by Shift on a US layout, which modifyOtherKeys reports as their base key.
const SHIFTED_SYMBOL_KEYS: &[char] = &[
    '~', '!', '@', '#', '$', '%', '^', '&', '*', '(', ')', '_', '+', '|', '{', '}', ':', '<', '>',
    '?',
];

/// Modifier spellings, in the order the original strips them from an identifier.
const MODIFIER_NAMES: [&str; 4] = ["shift", "alt", "ctrl", "super"];

// =============================================================================
// Global Kitty Protocol State
// =============================================================================

/// The original stores this in a module-level `let`, set once by `ProcessTerminal` after protocol
/// negotiation. An atomic matches that lifetime: one process-wide flag, read on every key event.
static KITTY_PROTOCOL_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Record whether the terminal negotiated the Kitty keyboard protocol.
pub fn set_kitty_protocol_active(active: bool) {
    KITTY_PROTOCOL_ACTIVE.store(active, Ordering::Relaxed);
}

/// Whether the Kitty keyboard protocol is currently active.
pub fn is_kitty_protocol_active() -> bool {
    KITTY_PROTOCOL_ACTIVE.load(Ordering::Relaxed)
}

// =============================================================================
// Key Identifiers
// =============================================================================

/// A modifier set, used by `KeyId` and by modifier matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Modifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    /// The Kitty "super" modifier. Spelled `super_key` because `super` is a Rust keyword.
    pub super_key: bool,
}

impl Modifiers {
    /// The bits of a modifier set, in the Kitty/modifyOtherKeys order.
    pub fn bits(self) -> i32 {
        let mut bits = 0;
        if self.shift {
            bits |= MOD_SHIFT;
        }
        if self.alt {
            bits |= MOD_ALT;
        }
        if self.ctrl {
            bits |= MOD_CTRL;
        }
        if self.super_key {
            bits |= MOD_SUPER;
        }
        bits
    }

    /// Whether no modifier is set.
    pub fn is_empty(self) -> bool {
        self.bits() == 0
    }
}

/// A key identifier, e.g. `ctrl+c` or `shift+alt+up`.
///
/// `raw` keeps the spelling it was parsed from, because the binding registry treats identifiers as
/// opaque strings: two spellings of the same key (`Ctrl+C` and `ctrl+c`) are distinct entries and
/// distinct conflicts in the original. `key` is the lowercased remainder, which is what matching
/// switches on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyId {
    raw: String,
    key: String,
    modifiers: Modifiers,
}

impl KeyId {
    /// Parse a key identifier, mirroring `parseKeyId`.
    ///
    /// Returns `None` for the forms the original rejects: an empty key, a repeated modifier
    /// (`ctrl+ctrl+c`), or a `+` that is not the key itself. The key text is not validated against
    /// the known key names; `matches_key` simply never matches an unknown one.
    pub fn parse(text: &str) -> Option<KeyId> {
        let lower = text.to_lowercase();
        let mut rest = lower.as_str();
        let mut modifiers = Modifiers::default();
        loop {
            let mut stripped = None;
            for name in MODIFIER_NAMES {
                if let Some(after) = rest.strip_prefix(name).and_then(|r| r.strip_prefix('+')) {
                    stripped = Some((name, after));
                    break;
                }
            }
            let Some((name, after)) = stripped else {
                break;
            };
            let flag = match name {
                "shift" => &mut modifiers.shift,
                "alt" => &mut modifiers.alt,
                "ctrl" => &mut modifiers.ctrl,
                _ => &mut modifiers.super_key,
            };
            if *flag {
                return None;
            }
            *flag = true;
            rest = after;
        }
        if rest.is_empty() || (rest.contains('+') && rest != "+") {
            return None;
        }
        Some(KeyId {
            raw: text.to_string(),
            key: rest.to_string(),
            modifiers,
        })
    }

    /// The key identifier exactly as it was parsed, the form every string API uses.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// The lowercased key text without its modifiers.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The parsed modifiers.
    pub fn modifiers(&self) -> Modifiers {
        self.modifiers
    }
}

impl std::fmt::Display for KeyId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.raw)
    }
}

/// A builder mirroring the original's `Key` helper object.
///
/// The original has string constants (`Key.escape`) and string builders (`Key.ctrl("c")`), typed to
/// produce `KeyId` strings. Here both return a parsed `KeyId`: the port never needs an unparsed
/// identifier, and parsing at construction means a typo in the key name is caught where it is
/// written. Arguments are lowercased by `KeyId::parse`, so `Key::ctrl("C")` and `Key::ctrl("c")`
/// build the same binding, while `as_str` reproduces the spelling given.
pub struct Key;

impl Key {
    fn id(text: &str) -> KeyId {
        KeyId::parse(text).expect("literal key id is structurally valid")
    }

    /// `escape`, the key rather than the character.
    pub fn escape() -> KeyId {
        Self::id("escape")
    }
    /// `esc`, an alias the original also accepts.
    pub fn esc() -> KeyId {
        Self::id("esc")
    }
    /// `enter`.
    pub fn enter() -> KeyId {
        Self::id("enter")
    }
    /// `return`, an alias of `enter`.
    pub fn return_key() -> KeyId {
        Self::id("return")
    }
    /// `tab`.
    pub fn tab() -> KeyId {
        Self::id("tab")
    }
    /// `space`.
    pub fn space() -> KeyId {
        Self::id("space")
    }
    /// `backspace`.
    pub fn backspace() -> KeyId {
        Self::id("backspace")
    }
    /// `delete`.
    pub fn delete() -> KeyId {
        Self::id("delete")
    }
    /// `insert`.
    pub fn insert() -> KeyId {
        Self::id("insert")
    }
    /// `clear`.
    pub fn clear() -> KeyId {
        Self::id("clear")
    }
    /// `home`.
    pub fn home() -> KeyId {
        Self::id("home")
    }
    /// `end`.
    pub fn end() -> KeyId {
        Self::id("end")
    }
    /// `pageUp`.
    pub fn page_up() -> KeyId {
        Self::id("pageUp")
    }
    /// `pageDown`.
    pub fn page_down() -> KeyId {
        Self::id("pageDown")
    }
    /// `up`.
    pub fn up() -> KeyId {
        Self::id("up")
    }
    /// `down`.
    pub fn down() -> KeyId {
        Self::id("down")
    }
    /// `left`.
    pub fn left() -> KeyId {
        Self::id("left")
    }
    /// `right`.
    pub fn right() -> KeyId {
        Self::id("right")
    }
    /// `f1` through `f12`.
    pub fn function(number: u8) -> KeyId {
        assert!((1..=12).contains(&number), "function keys are f1..f12");
        Self::id(&format!("f{number}"))
    }
    /// The backtick key.
    pub fn backtick() -> KeyId {
        Self::id("`")
    }
    /// The hyphen key.
    pub fn hyphen() -> KeyId {
        Self::id("-")
    }
    /// The equals key.
    pub fn equals() -> KeyId {
        Self::id("=")
    }
    /// The left bracket key.
    pub fn left_bracket() -> KeyId {
        Self::id("[")
    }
    /// The right bracket key.
    pub fn right_bracket() -> KeyId {
        Self::id("]")
    }
    /// The backslash key.
    pub fn backslash() -> KeyId {
        Self::id("\\")
    }
    /// The semicolon key.
    pub fn semicolon() -> KeyId {
        Self::id(";")
    }
    /// The quote key.
    pub fn quote() -> KeyId {
        Self::id("'")
    }
    /// The comma key.
    pub fn comma() -> KeyId {
        Self::id(",")
    }
    /// The period key.
    pub fn period() -> KeyId {
        Self::id(".")
    }
    /// The slash key.
    pub fn slash() -> KeyId {
        Self::id("/")
    }
    /// The exclamation mark key.
    pub fn exclamation() -> KeyId {
        Self::id("!")
    }
    /// The at sign key.
    pub fn at() -> KeyId {
        Self::id("@")
    }
    /// The hash key.
    pub fn hash() -> KeyId {
        Self::id("#")
    }
    /// The dollar key.
    pub fn dollar() -> KeyId {
        Self::id("$")
    }
    /// The percent key.
    pub fn percent() -> KeyId {
        Self::id("%")
    }
    /// The caret key.
    pub fn caret() -> KeyId {
        Self::id("^")
    }
    /// The ampersand key.
    pub fn ampersand() -> KeyId {
        Self::id("&")
    }
    /// The asterisk key.
    pub fn asterisk() -> KeyId {
        Self::id("*")
    }
    /// The left parenthesis key.
    pub fn left_parenthesis() -> KeyId {
        Self::id("(")
    }
    /// The right parenthesis key.
    pub fn right_parenthesis() -> KeyId {
        Self::id(")")
    }
    /// The underscore key.
    pub fn underscore() -> KeyId {
        Self::id("_")
    }
    /// The plus key.
    pub fn plus() -> KeyId {
        Self::id("+")
    }
    /// The pipe key.
    pub fn pipe() -> KeyId {
        Self::id("|")
    }
    /// The tilde key.
    pub fn tilde() -> KeyId {
        Self::id("~")
    }
    /// The left brace key.
    pub fn left_brace() -> KeyId {
        Self::id("{")
    }
    /// The right brace key.
    pub fn right_brace() -> KeyId {
        Self::id("}")
    }
    /// The colon key.
    pub fn colon() -> KeyId {
        Self::id(":")
    }
    /// The less-than key.
    pub fn less_than() -> KeyId {
        Self::id("<")
    }
    /// The greater-than key.
    pub fn greater_than() -> KeyId {
        Self::id(">")
    }
    /// The question mark key.
    pub fn question() -> KeyId {
        Self::id("?")
    }

    /// `ctrl+<key>`.
    pub fn ctrl(key: &str) -> KeyId {
        Self::id(&format!("ctrl+{key}"))
    }
    /// `shift+<key>`.
    pub fn shift(key: &str) -> KeyId {
        Self::id(&format!("shift+{key}"))
    }
    /// `alt+<key>`.
    pub fn alt(key: &str) -> KeyId {
        Self::id(&format!("alt+{key}"))
    }
    /// `super+<key>`.
    pub fn super_(key: &str) -> KeyId {
        Self::id(&format!("super+{key}"))
    }
    /// `ctrl+shift+<key>`.
    pub fn ctrl_shift(key: &str) -> KeyId {
        Self::id(&format!("ctrl+shift+{key}"))
    }
    /// `shift+ctrl+<key>`.
    pub fn shift_ctrl(key: &str) -> KeyId {
        Self::id(&format!("shift+ctrl+{key}"))
    }
    /// `ctrl+alt+<key>`.
    pub fn ctrl_alt(key: &str) -> KeyId {
        Self::id(&format!("ctrl+alt+{key}"))
    }
    /// `alt+ctrl+<key>`.
    pub fn alt_ctrl(key: &str) -> KeyId {
        Self::id(&format!("alt+ctrl+{key}"))
    }
    /// `shift+alt+<key>`.
    pub fn shift_alt(key: &str) -> KeyId {
        Self::id(&format!("shift+alt+{key}"))
    }
    /// `alt+shift+<key>`.
    pub fn alt_shift(key: &str) -> KeyId {
        Self::id(&format!("alt+shift+{key}"))
    }
    /// `ctrl+super+<key>`.
    pub fn ctrl_super(key: &str) -> KeyId {
        Self::id(&format!("ctrl+super+{key}"))
    }
    /// `super+ctrl+<key>`.
    pub fn super_ctrl(key: &str) -> KeyId {
        Self::id(&format!("super+ctrl+{key}"))
    }
    /// `shift+super+<key>`.
    pub fn shift_super(key: &str) -> KeyId {
        Self::id(&format!("shift+super+{key}"))
    }
    /// `super+shift+<key>`.
    pub fn super_shift(key: &str) -> KeyId {
        Self::id(&format!("super+shift+{key}"))
    }
    /// `alt+super+<key>`.
    pub fn alt_super(key: &str) -> KeyId {
        Self::id(&format!("alt+super+{key}"))
    }
    /// `super+alt+<key>`.
    pub fn super_alt(key: &str) -> KeyId {
        Self::id(&format!("super+alt+{key}"))
    }
    /// `ctrl+shift+alt+<key>`.
    pub fn ctrl_shift_alt(key: &str) -> KeyId {
        Self::id(&format!("ctrl+shift+alt+{key}"))
    }
    /// `ctrl+shift+super+<key>`.
    pub fn ctrl_shift_super(key: &str) -> KeyId {
        Self::id(&format!("ctrl+shift+super+{key}"))
    }
}

// =============================================================================
// Number Helpers (JS Semantics)
// =============================================================================

/// A run of ASCII digits as `parseInt(text, 10)` would read it.
fn parse_int(text: &str) -> f64 {
    text.parse::<f64>().unwrap_or(f64::NAN)
}

/// JavaScript's ToInt32: truncate toward zero modulo 2^32, then reinterpret as signed.
///
/// The original masks doubles with `&`, which is ToInt32. Keeping the double and converting here
/// makes absurd modifier values (a 2^32 multiple) behave exactly as in JS.
fn to_int32(value: f64) -> i32 {
    if !value.is_finite() || value == 0.0 {
        return 0;
    }
    let modulo = value.trunc() % 4_294_967_296.0;
    let modulo = if modulo < 0.0 {
        modulo + 4_294_967_296.0
    } else {
        modulo
    };
    modulo as u32 as i32
}

/// A parsed codepoint. Oversized values saturate, which the original's double comparisons reject
/// just as well.
fn to_i64(value: f64) -> i64 {
    value as i64
}

/// `String.fromCharCode(code)`: the code point is taken modulo 65536, and a lone surrogate has no
/// `char`, so it can never be a known symbol.
fn from_char_code(code: i64) -> Option<char> {
    let unit = code.rem_euclid(65536) as u32;
    char::from_u32(unit)
}

fn is_symbol_key(code: i64) -> bool {
    from_char_code(code).is_some_and(|ch| SYMBOL_KEYS.contains(&ch))
}

fn is_shifted_symbol_key(code: i64) -> bool {
    from_char_code(code).is_some_and(|ch| SHIFTED_SYMBOL_KEYS.contains(&ch))
}

// =============================================================================
// Kitty Protocol Parsing
// =============================================================================

/// Press/repeat/release, reported by the Kitty protocol with flag 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEventType {
    Press,
    Repeat,
    Release,
}

/// A parsed Kitty CSI-u sequence, or one of the legacy forms that carries a modifier.
///
/// The original also records the event type of every sequence it parses in a module-level
/// `_lastEventType` that nothing reads; the field is kept here so the grammar and its tests stay
/// complete.
#[derive(Debug, Clone, PartialEq)]
struct ParsedKittySequence {
    codepoint: i64,
    /// The key the terminal would produce with Shift held.
    shifted_key: Option<i64>,
    /// The key at the same position in a standard PC-101 layout.
    base_layout_key: Option<i64>,
    /// Raw modifier value minus one, kept as the double `parseInt` produced.
    modifier: f64,
    event_type: KeyEventType,
}

/// Cursor over the parameter text of a CSI sequence.
struct Parameters<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parameters<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    /// Consume a run of ASCII digits. An empty run is only accepted where the pattern allows it
    /// (`:(\d*)` for the shifted key).
    fn digits(&mut self, allow_empty: bool) -> Option<&'a str> {
        let bytes: &'a [u8] = self.bytes;
        let start = self.pos;
        while self.pos < bytes.len() && bytes[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if start == self.pos && !allow_empty {
            return None;
        }
        Some(std::str::from_utf8(&bytes[start..self.pos]).expect("ascii digits"))
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.bytes.get(self.pos) == Some(&byte) {
            self.pos += 1;
            return true;
        }
        false
    }

    fn at_end(&self) -> bool {
        self.pos == self.bytes.len()
    }
}

/// Event type from an event field: 2 = repeat, 3 = release, anything else = press.
fn parse_event_type(text: Option<&str>) -> KeyEventType {
    match text {
        None => KeyEventType::Press,
        Some(text) => match parse_int(text) as i64 {
            2 => KeyEventType::Repeat,
            3 => KeyEventType::Release,
            _ => KeyEventType::Press,
        },
    }
}

/// `ESC [ <codepoint>[:<shifted>[:<base>]][;<mod>[:<event>]] u`, with the Kitty alternate-key flag.
fn parse_csi_u(data: &str) -> Option<ParsedKittySequence> {
    let body = data.strip_prefix("\x1b[")?.strip_suffix('u')?;
    let mut params = Parameters::new(body);
    let codepoint = params.digits(false)?;
    let mut shifted_key = None;
    let mut base_layout_key = None;
    if params.eat(b':') {
        let shifted = params.digits(true)?;
        if !shifted.is_empty() {
            shifted_key = Some(to_i64(parse_int(shifted)));
        }
        if params.eat(b':') {
            base_layout_key = Some(to_i64(parse_int(params.digits(false)?)));
        }
    }
    let mut modifier = 1.0;
    if params.eat(b';') {
        modifier = parse_int(params.digits(false)?);
    }
    let mut event_type = KeyEventType::Press;
    if params.eat(b':') {
        event_type = parse_event_type(Some(params.digits(false)?));
    }
    if !params.at_end() {
        return None;
    }
    Some(ParsedKittySequence {
        codepoint: to_i64(parse_int(codepoint)),
        shifted_key,
        base_layout_key,
        modifier: modifier - 1.0,
        event_type,
    })
}

/// `ESC [ 1 ; <mod>[:<event>] A|B|C|D`, the arrow keys with modifiers.
fn parse_modified_arrow(data: &str) -> Option<ParsedKittySequence> {
    let body = data
        .strip_prefix("\x1b[1;")?
        .strip_suffix(['A', 'B', 'C', 'D'])?;
    let arrow = data.as_bytes()[data.len() - 1];
    let mut params = Parameters::new(body);
    let modifier = parse_int(params.digits(false)?);
    let mut event_type = KeyEventType::Press;
    if params.eat(b':') {
        event_type = parse_event_type(Some(params.digits(false)?));
    }
    if !params.at_end() {
        return None;
    }
    let codepoint = match arrow {
        b'A' => CP_UP,
        b'B' => CP_DOWN,
        b'C' => CP_RIGHT,
        _ => CP_LEFT,
    };
    Some(ParsedKittySequence {
        codepoint,
        shifted_key: None,
        base_layout_key: None,
        modifier: modifier - 1.0,
        event_type,
    })
}

/// `ESC [ <num>[;<mod>[:<event>]] ~`, the functional keys.
fn parse_functional_with_modifier(data: &str) -> Option<ParsedKittySequence> {
    let body = data.strip_prefix("\x1b[")?.strip_suffix('~')?;
    let mut params = Parameters::new(body);
    let key_num = to_i64(parse_int(params.digits(false)?));
    let mut modifier = 1.0;
    if params.eat(b';') {
        modifier = parse_int(params.digits(false)?);
    }
    let mut event_type = KeyEventType::Press;
    if params.eat(b':') {
        event_type = parse_event_type(Some(params.digits(false)?));
    }
    if !params.at_end() {
        return None;
    }
    let codepoint = match key_num {
        2 => CP_INSERT,
        3 => CP_DELETE,
        5 => CP_PAGE_UP,
        6 => CP_PAGE_DOWN,
        7 => CP_HOME,
        8 => CP_END,
        11 => CP_F1,
        12 => CP_F2,
        13 => CP_F3,
        14 => CP_F4,
        15 => CP_F5,
        17 => CP_F6,
        18 => CP_F7,
        19 => CP_F8,
        20 => CP_F9,
        21 => CP_F10,
        23 => CP_F11,
        24 => CP_F12,
        _ => return None,
    };
    Some(ParsedKittySequence {
        codepoint,
        shifted_key: None,
        base_layout_key: None,
        modifier: modifier - 1.0,
        event_type,
    })
}

/// `ESC [ 1 ; <mod>[:<event>] H|F`, home and end with modifiers.
fn parse_modified_home_end(data: &str) -> Option<ParsedKittySequence> {
    let body = data.strip_prefix("\x1b[1;")?.strip_suffix(['H', 'F'])?;
    let final_byte = data.as_bytes()[data.len() - 1];
    let mut params = Parameters::new(body);
    let modifier = parse_int(params.digits(false)?);
    let mut event_type = KeyEventType::Press;
    if params.eat(b':') {
        event_type = parse_event_type(Some(params.digits(false)?));
    }
    if !params.at_end() {
        return None;
    }
    Some(ParsedKittySequence {
        codepoint: if final_byte == b'H' { CP_HOME } else { CP_END },
        shifted_key: None,
        base_layout_key: None,
        modifier: modifier - 1.0,
        event_type,
    })
}

/// `ESC [ [1;<mod>[:<event>]] P|Q|S`, F1/F2/F4.
///
/// F3 is absent: `ESC [ 1 ; <mod> R` collides with cursor position reports, so terminals send
/// `ESC [ 13 ~` instead.
fn parse_modified_f_key(data: &str) -> Option<ParsedKittySequence> {
    let body = data.strip_prefix("\x1b[")?;
    let final_byte = *body.as_bytes().last()?;
    if !matches!(final_byte, b'P' | b'Q' | b'S') {
        return None;
    }
    let body = &body[..body.len() - 1];
    let mut modifier = 1.0;
    let mut event_type = KeyEventType::Press;
    if !body.is_empty() {
        let mut params = Parameters::new(body.strip_prefix("1;")?);
        modifier = parse_int(params.digits(false)?);
        if params.eat(b':') {
            event_type = parse_event_type(Some(params.digits(false)?));
        }
        if !params.at_end() {
            return None;
        }
    }
    Some(ParsedKittySequence {
        codepoint: match final_byte {
            b'P' => CP_F1,
            b'Q' => CP_F2,
            _ => CP_F4,
        },
        shifted_key: None,
        base_layout_key: None,
        modifier: modifier - 1.0,
        event_type,
    })
}

fn parse_kitty_sequence(data: &str) -> Option<ParsedKittySequence> {
    parse_csi_u(data)
        .or_else(|| parse_modified_arrow(data))
        .or_else(|| parse_functional_with_modifier(data))
        .or_else(|| parse_modified_home_end(data))
        .or_else(|| parse_modified_f_key(data))
}

/// `ESC [ 27 ; <mod> ; <keycode> ~`, xterm's modifyOtherKeys, used when Kitty is not negotiated.
/// Modifier values are 1-indexed: 2 = shift, 3 = alt, 5 = ctrl.
fn parse_modify_other_keys_sequence(data: &str) -> Option<(i64, f64)> {
    let body = data.strip_prefix("\x1b[27;")?.strip_suffix('~')?;
    let (modifier, keycode) = body.split_once(';')?;
    if modifier.is_empty() || keycode.is_empty() {
        return None;
    }
    if !modifier.bytes().all(|b| b.is_ascii_digit()) || !keycode.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((to_i64(parse_int(keycode)), parse_int(modifier) - 1.0))
}

/// Map Kitty's keypad/functional private-use codepoints onto the characters and actions they
/// stand for.
fn normalize_kitty_functional_codepoint(codepoint: i64) -> i64 {
    match codepoint {
        57399 => 48,
        57400 => 49,
        57401 => 50,
        57402 => 51,
        57403 => 52,
        57404 => 53,
        57405 => 54,
        57406 => 55,
        57407 => 56,
        57408 => 57,
        57409 => 46,
        57410 => 47,
        57411 => 42,
        57412 => 45,
        57413 => 43,
        57415 => 61,
        57416 => 44,
        57417 => CP_LEFT,
        57418 => CP_RIGHT,
        57419 => CP_UP,
        57420 => CP_DOWN,
        57421 => CP_PAGE_UP,
        57422 => CP_PAGE_DOWN,
        57423 => CP_HOME,
        57424 => CP_END,
        57425 => CP_INSERT,
        57426 => CP_DELETE,
        other => other,
    }
}

/// With Shift held, an uppercase Latin letter is the same key as its lowercase form.
fn normalize_shifted_letter_identity_codepoint(codepoint: i64, modifier: f64) -> i64 {
    let effective = to_int32(modifier) & !LOCK_MASK;
    if (effective & MOD_SHIFT) != 0 && (65..=90).contains(&codepoint) {
        return codepoint + 32;
    }
    codepoint
}

/// Which symbol set a logical Shift match may consume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymbolSet {
    /// Every symbol the original names.
    All,
    /// Only symbols Shift produces on a US layout.
    Shifted,
}

impl SymbolSet {
    fn contains(self, codepoint: i64) -> bool {
        match self {
            SymbolSet::All => is_symbol_key(codepoint),
            SymbolSet::Shifted => is_shifted_symbol_key(codepoint),
        }
    }
}

/// The symbol a Shift-held key produces, if the terminal reported the shifted keycode.
///
/// Kitty reports e.g. `+` as Shift plus the physical `=` key. A binding names the produced symbol,
/// so this consumes the implicit Shift while keeping Ctrl, Alt and Super.
fn logical_shifted_symbol_candidate(
    codepoint: Option<i64>,
    modifier: f64,
    allowed: SymbolSet,
) -> Option<(i64, i32)> {
    let codepoint = codepoint?;
    let bits = to_int32(modifier);
    if (bits & MOD_SHIFT) == 0 {
        return None;
    }
    let normalized = normalize_kitty_functional_codepoint(codepoint);
    if !allowed.contains(normalized) {
        return None;
    }
    Some((normalized, bits & !MOD_SHIFT))
}

fn matches_kitty_sequence(data: &str, expected_codepoint: i64, expected_modifier: i32) -> bool {
    let Some(parsed) = parse_kitty_sequence(data) else {
        return false;
    };
    let actual_mod = to_int32(parsed.modifier) & !LOCK_MASK;
    let expected_mod = expected_modifier & !LOCK_MASK;

    let normalized_codepoint = normalize_shifted_letter_identity_codepoint(
        normalize_kitty_functional_codepoint(parsed.codepoint),
        parsed.modifier,
    );
    let normalized_expected_codepoint = normalize_shifted_letter_identity_codepoint(
        normalize_kitty_functional_codepoint(expected_codepoint),
        f64::from(expected_modifier),
    );

    // Physical match: primary codepoint and every reported modifier match.
    if actual_mod == expected_mod && normalized_codepoint == normalized_expected_codepoint {
        return true;
    }

    // Logical match: the shifted keycode names the symbol the binding used. The physical
    // `shift+=` spelling still matches above.
    if let Some((symbol, symbol_mod)) =
        logical_shifted_symbol_candidate(parsed.shifted_key, parsed.modifier, SymbolSet::All)
    {
        if (symbol_mod & !LOCK_MASK) == expected_mod
            && symbol == normalize_kitty_functional_codepoint(expected_codepoint)
        {
            return true;
        }
    }

    if actual_mod != expected_mod {
        return false;
    }

    // Alternate match: the standard PC-101 key for non-Latin layouts, so Ctrl+С (Cyrillic) matches
    // Ctrl+c. Used only when the codepoint is not already a known letter or symbol, otherwise a
    // remapped layout (Dvorak, Colemak, xremap) would let Ctrl+K match Ctrl+V.
    if parsed.base_layout_key == Some(expected_codepoint) {
        let cp = normalized_codepoint;
        let is_latin_letter = (97..=122).contains(&cp);
        if !is_latin_letter && !is_symbol_key(cp) {
            return true;
        }
    }

    false
}

fn matches_modify_other_keys(data: &str, expected_keycode: i64, expected_modifier: i32) -> bool {
    let Some((codepoint, modifier)) = parse_modify_other_keys_sequence(data) else {
        return false;
    };
    codepoint == expected_keycode && modifier == f64::from(expected_modifier)
}

fn matches_printable_modify_other_keys(
    data: &str,
    expected_keycode: i64,
    expected_modifier: i32,
) -> bool {
    let Some((codepoint, modifier)) = parse_modify_other_keys_sequence(data) else {
        return false;
    };
    let physical_match = modifier == f64::from(expected_modifier)
        && normalize_shifted_letter_identity_codepoint(codepoint, modifier)
            == normalize_shifted_letter_identity_codepoint(
                expected_keycode,
                f64::from(expected_modifier),
            );
    if physical_match {
        return true;
    }
    match logical_shifted_symbol_candidate(Some(codepoint), modifier, SymbolSet::Shifted) {
        Some((symbol, symbol_mod)) => symbol_mod == expected_modifier && symbol == expected_keycode,
        None => false,
    }
}

/// Whether this session is Windows Terminal, where raw 0x08 means Ctrl+Backspace.
///
/// Read at call time, like the original: the environment belongs to the process, and caching it
/// would only make the answer untestable.
fn is_windows_terminal_session() -> bool {
    let truthy = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    truthy("WT_SESSION") && !truthy("SSH_CONNECTION") && !truthy("SSH_CLIENT") && !truthy("SSH_TTY")
}

/// Raw 0x08 is ambiguous in legacy terminals: Ctrl+Backspace on Windows Terminal, plain Backspace
/// on some legacy terminals and tmux setups, and Ctrl+H as well. Explicit sequences win over this.
fn matches_raw_backspace(data: &str, expected_modifier: i32) -> bool {
    if data == "\x7f" {
        return expected_modifier == 0;
    }
    if data != "\x08" {
        return false;
    }
    if is_windows_terminal_session() {
        expected_modifier == MOD_CTRL
    } else {
        expected_modifier == 0
    }
}

// =============================================================================
// Legacy Sequences
// =============================================================================

/// Legacy sequences that name a navigation or function key without modifiers.
fn legacy_key_sequences(key: &str) -> Option<&'static [&'static str]> {
    Some(match key {
        "up" => &["\x1b[A", "\x1bOA"],
        "down" => &["\x1b[B", "\x1bOB"],
        "right" => &["\x1b[C", "\x1bOC"],
        "left" => &["\x1b[D", "\x1bOD"],
        "home" => &["\x1b[H", "\x1bOH", "\x1b[1~", "\x1b[7~"],
        "end" => &["\x1b[F", "\x1bOF", "\x1b[4~", "\x1b[8~"],
        "insert" => &["\x1b[2~"],
        "delete" => &["\x1b[3~"],
        "pageup" => &["\x1b[5~", "\x1b[[5~"],
        "pagedown" => &["\x1b[6~", "\x1b[[6~"],
        "clear" => &["\x1b[E", "\x1bOE"],
        "f1" => &["\x1bOP", "\x1b[11~", "\x1b[[A"],
        "f2" => &["\x1bOQ", "\x1b[12~", "\x1b[[B"],
        "f3" => &["\x1bOR", "\x1b[13~", "\x1b[[C"],
        "f4" => &["\x1bOS", "\x1b[14~", "\x1b[[D"],
        "f5" => &["\x1b[15~", "\x1b[[E"],
        "f6" => &["\x1b[17~"],
        "f7" => &["\x1b[18~"],
        "f8" => &["\x1b[19~"],
        "f9" => &["\x1b[20~"],
        "f10" => &["\x1b[21~"],
        "f11" => &["\x1b[23~"],
        "f12" => &["\x1b[24~"],
        _ => return None,
    })
}

/// Shift-modified legacy forms (`\x1b[a` for shift+up, `\x1b[2$` for shift+insert, ...).
fn legacy_shift_sequences(key: &str) -> Option<&'static [&'static str]> {
    Some(match key {
        "up" => &["\x1b[a"],
        "down" => &["\x1b[b"],
        "right" => &["\x1b[c"],
        "left" => &["\x1b[d"],
        "clear" => &["\x1b[e"],
        "insert" => &["\x1b[2$"],
        "delete" => &["\x1b[3$"],
        "pageup" => &["\x1b[5$"],
        "pagedown" => &["\x1b[6$"],
        "home" => &["\x1b[7$"],
        "end" => &["\x1b[8$"],
        _ => return None,
    })
}

/// Ctrl-modified legacy forms (`\x1bOa` for ctrl+up, `\x1b[2^` for ctrl+insert, ...).
fn legacy_ctrl_sequences(key: &str) -> Option<&'static [&'static str]> {
    Some(match key {
        "up" => &["\x1bOa"],
        "down" => &["\x1bOb"],
        "right" => &["\x1bOc"],
        "left" => &["\x1bOd"],
        "clear" => &["\x1bOe"],
        "insert" => &["\x1b[2^"],
        "delete" => &["\x1b[3^"],
        "pageup" => &["\x1b[5^"],
        "pagedown" => &["\x1b[6^"],
        "home" => &["\x1b[7^"],
        "end" => &["\x1b[8^"],
        _ => return None,
    })
}

/// Whether the input is the legacy sequence for `key` with exactly `modifier` (shift or ctrl).
fn matches_legacy_modifier_sequence(data: &str, key: &str, modifier: i32) -> bool {
    let sequences = if modifier == MOD_SHIFT {
        legacy_shift_sequences(key)
    } else if modifier == MOD_CTRL {
        legacy_ctrl_sequences(key)
    } else {
        None
    };
    sequences.is_some_and(|sequences| sequences.contains(&data))
}

/// Unambiguous legacy sequences and the identifier each one means.
fn legacy_sequence_key_id(data: &str) -> Option<&'static str> {
    Some(match data {
        "\x1bOA" => "up",
        "\x1bOB" => "down",
        "\x1bOC" => "right",
        "\x1bOD" => "left",
        "\x1bOH" => "home",
        "\x1bOF" => "end",
        "\x1b[E" => "clear",
        "\x1bOE" => "clear",
        "\x1bOe" => "ctrl+clear",
        "\x1b[e" => "shift+clear",
        "\x1b[2~" => "insert",
        "\x1b[2$" => "shift+insert",
        "\x1b[2^" => "ctrl+insert",
        "\x1b[3$" => "shift+delete",
        "\x1b[3^" => "ctrl+delete",
        "\x1b[[5~" => "pageUp",
        "\x1b[[6~" => "pageDown",
        "\x1b[a" => "shift+up",
        "\x1b[b" => "shift+down",
        "\x1b[c" => "shift+right",
        "\x1b[d" => "shift+left",
        "\x1bOa" => "ctrl+up",
        "\x1bOb" => "ctrl+down",
        "\x1bOc" => "ctrl+right",
        "\x1bOd" => "ctrl+left",
        "\x1b[5$" => "shift+pageUp",
        "\x1b[6$" => "shift+pageDown",
        "\x1b[7$" => "shift+home",
        "\x1b[8$" => "shift+end",
        "\x1b[5^" => "ctrl+pageUp",
        "\x1b[6^" => "ctrl+pageDown",
        "\x1b[7^" => "ctrl+home",
        "\x1b[8^" => "ctrl+end",
        "\x1bOP" => "f1",
        "\x1bOQ" => "f2",
        "\x1bOR" => "f3",
        "\x1bOS" => "f4",
        "\x1b[11~" => "f1",
        "\x1b[12~" => "f2",
        "\x1b[13~" => "f3",
        "\x1b[14~" => "f4",
        "\x1b[[A" => "f1",
        "\x1b[[B" => "f2",
        "\x1b[[C" => "f3",
        "\x1b[[D" => "f4",
        "\x1b[[E" => "f5",
        "\x1b[15~" => "f5",
        "\x1b[17~" => "f6",
        "\x1b[18~" => "f7",
        "\x1b[19~" => "f8",
        "\x1b[20~" => "f9",
        "\x1b[21~" => "f10",
        "\x1b[23~" => "f11",
        "\x1b[24~" => "f12",
        "\x1bb" => "alt+left",
        "\x1bf" => "alt+right",
        "\x1bp" => "alt+up",
        "\x1bn" => "alt+down",
        _ => return None,
    })
}

// =============================================================================
// Event Type Queries
// =============================================================================

/// Byte patterns that make a release event, in the Kitty and legacy encodings.
const RELEASE_MARKERS: &[&str] = &[
    ":3u", ":3~", ":3A", ":3B", ":3C", ":3D", ":3H", ":3F", ":3P", ":3Q", ":3S",
];

/// Byte patterns that make a repeat event.
const REPEAT_MARKERS: &[&str] = &[
    ":2u", ":2~", ":2A", ":2B", ":2C", ":2D", ":2H", ":2F", ":2P", ":2Q", ":2S",
];

/// Bracketed paste content is never a key event, even when it contains a pattern like
/// `90:62:3F:A5`. Terminal re-wraps pasted data, so it always starts with this marker.
const PASTE_START: &str = "\x1b[200~";

/// Whether the raw input is a Kitty key release (protocol flag 2 only).
pub fn is_key_release(data: &str) -> bool {
    if data.contains(PASTE_START) {
        return false;
    }
    RELEASE_MARKERS.iter().any(|marker| data.contains(marker))
}

/// Whether the raw input is a Kitty key repeat (protocol flag 2 only).
pub fn is_key_repeat(data: &str) -> bool {
    if data.contains(PASTE_START) {
        return false;
    }
    REPEAT_MARKERS.iter().any(|marker| data.contains(marker))
}

// =============================================================================
// Generic Key Matching
// =============================================================================

/// The control character a key produces when Ctrl is held, if any.
///
/// The universal formula is `code & 0x1f`: letters map to 1-26, and `[`, `\`, `]` and `_` map to
/// 27-31. `-` is the same physical key as `_` on US keyboards, so it maps to 31 as well.
fn raw_ctrl_char(key: &str) -> Option<char> {
    let ch = key.to_lowercase().chars().next()?;
    let code = ch as u32;
    if (97..=122).contains(&code) || matches!(ch, '[' | '\\' | ']' | '_') {
        return char::from_u32(code & 0x1f);
    }
    if ch == '-' {
        return char::from_u32(31);
    }
    None
}

/// The codepoint of an `f1`..`f12` identifier.
fn function_key_codepoint(key: &str) -> Option<i64> {
    Some(match key {
        "f1" => CP_F1,
        "f2" => CP_F2,
        "f3" => CP_F3,
        "f4" => CP_F4,
        "f5" => CP_F5,
        "f6" => CP_F6,
        "f7" => CP_F7,
        "f8" => CP_F8,
        "f9" => CP_F9,
        "f10" => CP_F10,
        "f11" => CP_F11,
        "f12" => CP_F12,
        _ => return None,
    })
}

/// Match raw terminal input against a key identifier. Mirrors `matchesKey`.
///
/// Dispatch is by key name, then by modifier: a legacy sequence is only accepted for the exact
/// modifier combination the terminal sends it for, while Kitty and modifyOtherKeys forms carry the
/// modifier explicitly. Ambiguous inputs (`\x08`, `\x1b\r`, `\n`) resolve by which protocol is
/// active.
pub fn matches_key(data: &str, key_id: &KeyId) -> bool {
    let key = key_id.key();
    let modifier = key_id.modifiers().bits();
    let kitty = is_kitty_protocol_active();

    match key {
        "escape" | "esc" => {
            if modifier != 0 {
                return false;
            }
            return data == "\x1b"
                || matches_kitty_sequence(data, CP_ESCAPE, 0)
                || matches_modify_other_keys(data, CP_ESCAPE, 0);
        }

        "space" => {
            if !kitty {
                if modifier == MOD_CTRL && data == "\x00" {
                    return true;
                }
                if modifier == MOD_ALT && data == "\x1b " {
                    return true;
                }
            }
            if modifier == 0 {
                return data == " "
                    || matches_kitty_sequence(data, CP_SPACE, 0)
                    || matches_modify_other_keys(data, CP_SPACE, 0);
            }
            return matches_kitty_sequence(data, CP_SPACE, modifier)
                || matches_modify_other_keys(data, CP_SPACE, modifier);
        }

        "tab" => {
            if modifier == MOD_SHIFT {
                return data == "\x1b[Z"
                    || matches_kitty_sequence(data, CP_TAB, MOD_SHIFT)
                    || matches_modify_other_keys(data, CP_TAB, MOD_SHIFT);
            }
            if modifier == 0 {
                return data == "\t" || matches_kitty_sequence(data, CP_TAB, 0);
            }
            return matches_kitty_sequence(data, CP_TAB, modifier)
                || matches_modify_other_keys(data, CP_TAB, modifier);
        }

        "enter" | "return" => {
            if modifier == MOD_SHIFT {
                if matches_kitty_sequence(data, CP_ENTER, MOD_SHIFT)
                    || matches_kitty_sequence(data, CP_KP_ENTER, MOD_SHIFT)
                {
                    return true;
                }
                if matches_modify_other_keys(data, CP_ENTER, MOD_SHIFT) {
                    return true;
                }
                // With Kitty active these legacy forms are custom terminal mappings: `\x1b\r` is
                // Kitty's "map shift+enter send_text all \e\r", `\n` is Ghostty's
                // "keybind = shift+enter=text:\n".
                if kitty {
                    return data == "\x1b\r" || data == "\n";
                }
                return false;
            }
            if modifier == MOD_ALT {
                if matches_kitty_sequence(data, CP_ENTER, MOD_ALT)
                    || matches_kitty_sequence(data, CP_KP_ENTER, MOD_ALT)
                {
                    return true;
                }
                if matches_modify_other_keys(data, CP_ENTER, MOD_ALT) {
                    return true;
                }
                // `\x1b\r` is alt+enter only in legacy mode; with Kitty it arrives as CSI u.
                if !kitty {
                    return data == "\x1b\r";
                }
                return false;
            }
            if modifier == 0 {
                return data == "\r"
                    || (!kitty && data == "\n")
                    // SS3 M, numpad enter in some terminals.
                    || data == "\x1bOM"
                    || matches_kitty_sequence(data, CP_ENTER, 0)
                    || matches_kitty_sequence(data, CP_KP_ENTER, 0);
            }
            return matches_kitty_sequence(data, CP_ENTER, modifier)
                || matches_kitty_sequence(data, CP_KP_ENTER, modifier)
                || matches_modify_other_keys(data, CP_ENTER, modifier);
        }

        "backspace" => {
            if modifier == MOD_ALT {
                if data == "\x1b\x7f" || data == "\x1b\x08" {
                    return true;
                }
                return matches_kitty_sequence(data, CP_BACKSPACE, MOD_ALT)
                    || matches_modify_other_keys(data, CP_BACKSPACE, MOD_ALT);
            }
            if modifier == MOD_CTRL {
                if matches_raw_backspace(data, MOD_CTRL) {
                    return true;
                }
                return matches_kitty_sequence(data, CP_BACKSPACE, MOD_CTRL)
                    || matches_modify_other_keys(data, CP_BACKSPACE, MOD_CTRL);
            }
            if modifier == 0 {
                return matches_raw_backspace(data, 0)
                    || matches_kitty_sequence(data, CP_BACKSPACE, 0)
                    || matches_modify_other_keys(data, CP_BACKSPACE, 0);
            }
            return matches_kitty_sequence(data, CP_BACKSPACE, modifier)
                || matches_modify_other_keys(data, CP_BACKSPACE, modifier);
        }

        "insert" | "delete" | "home" | "end" | "pageup" | "pagedown" => {
            let codepoint = match key {
                "insert" => CP_INSERT,
                "delete" => CP_DELETE,
                "home" => CP_HOME,
                "end" => CP_END,
                "pageup" => CP_PAGE_UP,
                _ => CP_PAGE_DOWN,
            };
            if modifier == 0 {
                return legacy_key_sequences(key)
                    .is_some_and(|sequences| sequences.contains(&data))
                    || matches_kitty_sequence(data, codepoint, 0);
            }
            if matches_legacy_modifier_sequence(data, key, modifier) {
                return true;
            }
            return matches_kitty_sequence(data, codepoint, modifier);
        }

        "clear" => {
            if modifier == 0 {
                return legacy_key_sequences("clear")
                    .is_some_and(|sequences| sequences.contains(&data));
            }
            return matches_legacy_modifier_sequence(data, "clear", modifier);
        }

        "up" | "down" => {
            let (codepoint, alt_legacy) = if key == "up" {
                (CP_UP, "\x1bp")
            } else {
                (CP_DOWN, "\x1bn")
            };
            if modifier == MOD_ALT {
                return data == alt_legacy || matches_kitty_sequence(data, codepoint, MOD_ALT);
            }
            if modifier == 0 {
                return legacy_key_sequences(key)
                    .is_some_and(|sequences| sequences.contains(&data))
                    || matches_kitty_sequence(data, codepoint, 0);
            }
            if matches_legacy_modifier_sequence(data, key, modifier) {
                return true;
            }
            return matches_kitty_sequence(data, codepoint, modifier);
        }

        "left" | "right" => {
            let (codepoint, alt_csi, alt_legacy, alt_char, ctrl_csi) = if key == "left" {
                (CP_LEFT, "\x1b[1;3D", "\x1bB", "\x1bb", "\x1b[1;5D")
            } else {
                (CP_RIGHT, "\x1b[1;3C", "\x1bF", "\x1bf", "\x1b[1;5C")
            };
            if modifier == MOD_ALT {
                return data == alt_csi
                    || (!kitty && data == alt_legacy)
                    || data == alt_char
                    || matches_kitty_sequence(data, codepoint, MOD_ALT);
            }
            if modifier == MOD_CTRL {
                return data == ctrl_csi
                    || matches_legacy_modifier_sequence(data, key, MOD_CTRL)
                    || matches_kitty_sequence(data, codepoint, MOD_CTRL);
            }
            if modifier == 0 {
                return legacy_key_sequences(key)
                    .is_some_and(|sequences| sequences.contains(&data))
                    || matches_kitty_sequence(data, codepoint, 0);
            }
            if matches_legacy_modifier_sequence(data, key, modifier) {
                return true;
            }
            return matches_kitty_sequence(data, codepoint, modifier);
        }

        _ => {}
    }

    if let Some(codepoint) = function_key_codepoint(key) {
        if modifier == 0
            && legacy_key_sequences(key).is_some_and(|sequences| sequences.contains(&data))
        {
            return true;
        }
        return matches_kitty_sequence(data, codepoint, modifier);
    }

    // Single letter, digit or symbol. The original uses `key.length === 1` (UTF-16 units) and then
    // ranges over the code unit, so anything non-ASCII never matches; a byte-length check is the
    // same predicate.
    if key.len() == 1 {
        let byte = key.as_bytes()[0];
        let is_letter = byte.is_ascii_lowercase();
        let is_digit = byte.is_ascii_digit();
        let is_symbol = SYMBOL_KEYS.contains(&(byte as char));
        if is_letter || is_digit || is_symbol {
            let codepoint = i64::from(byte);
            let raw_ctrl = raw_ctrl_char(key);

            if modifier == MOD_CTRL | MOD_ALT && !kitty {
                // Legacy ctrl+alt+key is ESC followed by the control character. If that does not
                // match, keep going so CSI u and modifyOtherKeys from tmux are still recognized.
                if let Some(control) = raw_ctrl {
                    if data == format!("\x1b{control}") {
                        return true;
                    }
                }
            }

            if modifier == MOD_ALT && !kitty {
                // Legacy alt+printable key is ESC followed by the key.
                if data == format!("\x1b{key}") {
                    return true;
                }
            }

            if modifier == MOD_CTRL {
                // Legacy ctrl+key sends the control character.
                if let Some(control) = raw_ctrl {
                    if data == control.to_string() {
                        return true;
                    }
                }
                return matches_kitty_sequence(data, codepoint, MOD_CTRL)
                    || matches_printable_modify_other_keys(data, codepoint, MOD_CTRL);
            }

            if modifier == MOD_SHIFT | MOD_CTRL {
                return matches_kitty_sequence(data, codepoint, MOD_SHIFT | MOD_CTRL)
                    || matches_printable_modify_other_keys(data, codepoint, MOD_SHIFT | MOD_CTRL);
            }

            if modifier == MOD_SHIFT {
                // Legacy shift+letter produces the uppercase character.
                if is_letter && data == key.to_uppercase() {
                    return true;
                }
                return matches_kitty_sequence(data, codepoint, MOD_SHIFT)
                    || matches_printable_modify_other_keys(data, codepoint, MOD_SHIFT);
            }

            if modifier != 0 {
                return matches_kitty_sequence(data, codepoint, modifier)
                    || matches_printable_modify_other_keys(data, codepoint, modifier);
            }

            // Both the raw character and the sequence forms, because a release event only ever
            // arrives as a sequence.
            return data == key
                || matches_kitty_sequence(data, codepoint, 0)
                || matches_printable_modify_other_keys(data, codepoint, 0);
        }
    }

    false
}

// =============================================================================
// Name Parsing
// =============================================================================

/// `key_name` prefixed with its modifiers in the original's canonical order.
///
/// `None` for modifier bits an identifier cannot express (locks, hyper, ...), which is what keeps
/// unknown terminal modifiers from inventing key names.
fn format_key_name_with_modifiers(key_name: &str, modifier: f64) -> Option<String> {
    let effective = to_int32(modifier) & !LOCK_MASK;
    let supported = MOD_SHIFT | MOD_CTRL | MOD_ALT | MOD_SUPER;
    if (effective & !supported) != 0 {
        return None;
    }
    let mut mods: Vec<&str> = Vec::new();
    if (effective & MOD_SHIFT) != 0 {
        mods.push("shift");
    }
    if (effective & MOD_CTRL) != 0 {
        mods.push("ctrl");
    }
    if (effective & MOD_ALT) != 0 {
        mods.push("alt");
    }
    if (effective & MOD_SUPER) != 0 {
        mods.push("super");
    }
    if mods.is_empty() {
        Some(key_name.to_string())
    } else {
        Some(format!("{}+{key_name}", mods.join("+")))
    }
}

/// Name a parsed codepoint, or `None` when it is not a key the original recognises.
fn format_parsed_key(
    codepoint: i64,
    modifier: f64,
    base_layout_key: Option<i64>,
) -> Option<String> {
    let normalized_codepoint = normalize_kitty_functional_codepoint(codepoint);
    let identity_codepoint =
        normalize_shifted_letter_identity_codepoint(normalized_codepoint, modifier);

    // Use the base layout key only when the codepoint is not already a recognised Latin letter,
    // digit or symbol: for those the codepoint is authoritative regardless of physical position,
    // which stops a remapped layout from reporting the wrong key name.
    let is_latin_letter = (97..=122).contains(&identity_codepoint);
    let is_digit = (48..=57).contains(&identity_codepoint);
    let is_known_symbol = is_symbol_key(identity_codepoint);
    let effective_codepoint = if is_latin_letter || is_digit || is_known_symbol {
        identity_codepoint
    } else {
        base_layout_key.unwrap_or(identity_codepoint)
    };

    let named = if effective_codepoint == CP_ESCAPE {
        Some("escape")
    } else if effective_codepoint == CP_TAB {
        Some("tab")
    } else if effective_codepoint == CP_ENTER || effective_codepoint == CP_KP_ENTER {
        Some("enter")
    } else if effective_codepoint == CP_SPACE {
        Some("space")
    } else if effective_codepoint == CP_BACKSPACE {
        Some("backspace")
    } else if effective_codepoint == CP_DELETE {
        Some("delete")
    } else if effective_codepoint == CP_INSERT {
        Some("insert")
    } else if effective_codepoint == CP_HOME {
        Some("home")
    } else if effective_codepoint == CP_END {
        Some("end")
    } else if effective_codepoint == CP_PAGE_UP {
        Some("pageUp")
    } else if effective_codepoint == CP_PAGE_DOWN {
        Some("pageDown")
    } else if effective_codepoint == CP_UP {
        Some("up")
    } else if effective_codepoint == CP_DOWN {
        Some("down")
    } else if effective_codepoint == CP_LEFT {
        Some("left")
    } else if effective_codepoint == CP_RIGHT {
        Some("right")
    } else {
        None
    };
    if let Some(name) = named {
        return format_key_name_with_modifiers(name, modifier);
    }

    if (CP_F12..=CP_F1).contains(&effective_codepoint) {
        return format_key_name_with_modifiers(
            &format!("f{}", CP_F1 - effective_codepoint + 1),
            modifier,
        );
    }
    if (48..=57).contains(&effective_codepoint) || (97..=122).contains(&effective_codepoint) {
        return format_key_name_with_modifiers(
            &from_char_code(effective_codepoint)
                .expect("ascii")
                .to_string(),
            modifier,
        );
    }
    if let Some(ch) = from_char_code(effective_codepoint).filter(|ch| SYMBOL_KEYS.contains(ch)) {
        return format_key_name_with_modifiers(&ch.to_string(), modifier);
    }
    None
}

/// Name raw terminal input, mirroring `parseKey`.
pub fn parse_key_string(data: &str) -> Option<String> {
    if let Some(kitty) = parse_kitty_sequence(data) {
        let (codepoint, modifier) = match logical_shifted_symbol_candidate(
            kitty.shifted_key,
            kitty.modifier,
            SymbolSet::All,
        ) {
            Some((codepoint, modifier)) => (codepoint, f64::from(modifier)),
            None => (kitty.codepoint, kitty.modifier),
        };
        return format_parsed_key(codepoint, modifier, kitty.base_layout_key);
    }

    if let Some((codepoint, modifier)) = parse_modify_other_keys_sequence(data) {
        let (codepoint, modifier) =
            match logical_shifted_symbol_candidate(Some(codepoint), modifier, SymbolSet::Shifted) {
                Some((codepoint, modifier)) => (codepoint, f64::from(modifier)),
                None => (codepoint, modifier),
            };
        return format_parsed_key(codepoint, modifier, None);
    }

    // Mode-aware legacy sequences: with Kitty active these ambiguous inputs are custom mappings,
    // `\x1b\r` for Kitty and `\n` for Ghostty, both meaning shift+enter.
    if is_kitty_protocol_active() && (data == "\x1b\r" || data == "\n") {
        return Some("shift+enter".to_string());
    }

    if let Some(id) = legacy_sequence_key_id(data) {
        return Some(id.to_string());
    }

    // Legacy sequences, used when the Kitty protocol is not active or the sequence is unambiguous.
    // Order matters: `\x7f`, `\x08` and the raw control bytes below must be decided before the
    // single-character fallback, which would read `\x08` as ctrl+h.
    let literal = match data {
        "\x1b" => "escape",
        "\x1c" => "ctrl+\\",
        "\x1d" => "ctrl+]",
        "\x1f" => "ctrl+-",
        "\x1b\x1b" => "ctrl+alt+[",
        "\x1b\x1c" => "ctrl+alt+\\",
        "\x1b\x1d" => "ctrl+alt+]",
        "\x1b\x1f" => "ctrl+alt+-",
        "\t" => "tab",
        "\r" => "enter",
        "\x1bOM" => "enter",
        "\x00" => "ctrl+space",
        " " => "space",
        "\x7f" => "backspace",
        "\x1b[Z" => "shift+tab",
        "\x1b\x7f" | "\x1b\x08" => "alt+backspace",
        "\x1b[A" => "up",
        "\x1b[B" => "down",
        "\x1b[C" => "right",
        "\x1b[D" => "left",
        "\x1b[H" | "\x1bOH" => "home",
        "\x1b[F" | "\x1bOF" => "end",
        "\x1b[3~" => "delete",
        "\x1b[5~" => "pageUp",
        "\x1b[6~" => "pageDown",
        _ => "",
    };
    if !literal.is_empty() {
        return Some(literal.to_string());
    }

    if !is_kitty_protocol_active() && data == "\n" {
        return Some("enter".to_string());
    }

    if data == "\x08" {
        return Some(
            if is_windows_terminal_session() {
                "ctrl+backspace"
            } else {
                "backspace"
            }
            .to_string(),
        );
    }

    if !is_kitty_protocol_active() {
        if data == "\x1b\r" {
            return Some("alt+enter".to_string());
        }
        if data == "\x1b " {
            return Some("alt+space".to_string());
        }
        if data == "\x1bB" {
            return Some("alt+left".to_string());
        }
        if data == "\x1bF" {
            return Some("alt+right".to_string());
        }
        // Two-byte ESC sequences: ctrl+alt+letter for control characters, else alt+key.
        if data.len() == 2 && data.as_bytes()[0] == 0x1b {
            let code = data.as_bytes()[1];
            if (1..=26).contains(&code) {
                return Some(format!("ctrl+alt+{}", char::from(code + 96)));
            }
            let key = char::from(code);
            if code.is_ascii_lowercase() || code.is_ascii_digit() || SYMBOL_KEYS.contains(&key) {
                return Some(format!("alt+{key}"));
            }
        }
    }

    // Raw Ctrl+letter and plain printable text.
    if data.len() == 1 {
        let code = data.as_bytes()[0];
        if (1..=26).contains(&code) {
            return Some(format!("ctrl+{}", char::from(code + 96)));
        }
        if (32..=126).contains(&code) {
            return Some(data.to_string());
        }
    }

    None
}

/// Name raw terminal input as a parsed identifier.
///
/// Every identifier `parse_key_string` produces is structurally valid (`+` only ever appears as the
/// key itself), so the conversion cannot fail; the expectation documents that invariant.
pub fn parse_key(data: &str) -> Option<KeyId> {
    parse_key_string(data)
        .map(|text| KeyId::parse(&text).expect("parse_key produces a structurally valid key id"))
}

// =============================================================================
// Printable Decoding
// =============================================================================

/// The character a Kitty CSI-u sequence would insert, if it is text.
fn kitty_printable_char(data: &str) -> Option<char> {
    let body = data.strip_prefix("\x1b[")?.strip_suffix('u')?;
    let mut params = Parameters::new(body);
    let codepoint = params.digits(false)?;
    let mut shifted_key = None;
    if params.eat(b':') {
        let shifted = params.digits(true)?;
        if !shifted.is_empty() {
            shifted_key = Some(to_i64(parse_int(shifted)));
        }
        if params.eat(b':') {
            params.digits(false)?;
        }
    }
    let mut mod_value = 1.0;
    if params.eat(b';') {
        mod_value = parse_int(params.digits(false)?);
    }
    if params.eat(b':') {
        params.digits(false)?;
    }
    if !params.at_end() {
        return None;
    }

    let modifier = to_int32(mod_value - 1.0);
    // Only plain or Shift-modified text keys: Ctrl, Alt and unsupported modifier bits are bindings.
    let allowed = MOD_SHIFT | LOCK_MASK;
    if (modifier & !allowed) != 0 {
        return None;
    }
    if (modifier & (MOD_ALT | MOD_CTRL)) != 0 {
        return None;
    }

    let mut effective = to_i64(parse_int(codepoint));
    if (modifier & MOD_SHIFT) != 0 {
        if let Some(shifted) = shifted_key {
            effective = shifted;
        }
    }
    effective = normalize_kitty_functional_codepoint(effective);
    // Control characters and unmapped functional keys (F13-F35, media keys) are not text.
    if effective < 32 {
        return None;
    }
    if (KITTY_FUNCTIONAL_PUA_START..=KITTY_FUNCTIONAL_PUA_END).contains(&effective) {
        return None;
    }
    // `String.fromCodePoint` throws outside the Unicode range, which the original turns into
    // `undefined`; a truncating cast would wrap such a value into a valid character instead.
    let truncated = u32::try_from(effective).unwrap_or(u32::MAX);
    char::from_u32(truncated)
}

/// Decode a Kitty CSI-u sequence into the character it would insert.
///
/// With Kitty flag 1 (disambiguate) terminals send CSI-u for every key, including printable ones;
/// this extracts the character. Only plain or Shift-modified keys qualify and the shifted keycode
/// wins when Shift is held.
pub fn decode_kitty_printable(data: &str) -> Option<String> {
    kitty_printable_char(data).map(String::from)
}

fn decode_modify_other_keys_printable(data: &str) -> Option<String> {
    let (codepoint, modifier) = parse_modify_other_keys_sequence(data)?;
    let modifier = to_int32(modifier) & !LOCK_MASK;
    if (modifier & !MOD_SHIFT) != 0 {
        return None;
    }
    if codepoint < 32 {
        return None;
    }
    let truncated = u32::try_from(codepoint).unwrap_or(u32::MAX);
    char::from_u32(truncated).map(String::from)
}

/// Decode either encoding into the character it would insert, if any.
pub fn decode_printable_key(data: &str) -> Option<String> {
    decode_kitty_printable(data).or_else(|| decode_modify_other_keys_printable(data))
}
