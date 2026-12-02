// Incremental, tolerant parsing of JSON text that arrives in pieces, such as streamed tool-call
// arguments. Ported from `@earendil-works/pi-ai`'s `utils/streaming-json.ts`.
//
// `StreamingJsonParser::append` reads each piece once, so a stream costs time and memory linear in
// its length, and `snapshot()` returns the value of the text read so far. Snapshots never change
// once returned: the parser copies the containers that are still open (the "open path") into every
// new snapshot and shares completed containers and strings. The rules for incomplete text follow
// `parseStreamingJson()`:
//
//   * An unterminated string shows the characters read so far; an unterminated escape is held back
//     until complete.
//   * An unterminated container shows the members and elements read so far.
//   * A member whose key or value has not started is omitted.
//   * An unterminated literal shows its value once it is a prefix of `true`, `false` or `null`; an
//     unterminated number shows its value when the digits read so far form a number (an exponent
//     without digits is ignored).
//
// Malformed text is read leniently, the way `repairJson()` and `parseStreamingJson()` treat it: raw
// control characters in strings are kept, an invalid escape such as `\d` stays literal text, missing
// commas and colons are tolerated, values in invalid positions and unknown words are dropped, and
// text after the root value is ignored. The parser never fails. A caller that needs the exact value
// of the finished text parses it once.
//
// Differences from `parseStreamingJson()` on incomplete text: trailing whitespace inside an
// unterminated string is kept (it was trimmed), a string that contains a raw control character or an
// invalid escape stays visible while it streams (it was dropped until the document was complete),
// and `NaN` and `Infinity` words are dropped.
//
// `append` also returns the changes the piece made, for a writer that keeps its own copy of the
// value and applies them instead of re-assigning snapshots: `Set` when a key, an array item or a
// finished value appears (a new string is set once with its first text, a container empty),
// `Append` when the piece extended an open string. Unterminated numbers and literals are not
// reported until they end. A container nested more than 32 levels deep is reported as one `Set` of
// its whole value when it closes, so paths stay short.
//
// Cost: copying the open path costs its member and element count. Each `append` earns copy credit
// proportional to its length plus a constant; `snapshot` spends it and returns the previous
// snapshot while the open path costs more than the credit. So a document that keeps a very large
// container open (thousands of elements) shows a preview that lags a little behind the text, and no
// input makes the total work grow faster than the text.

use crate::json::{JsonObject, JsonValue};

/// Where a value sits in its parent; absent for a value in an invalid position, which is read but
/// dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Slot {
    Root,
    Member(String),
    Element(usize),
}

/// A path from the root value: member keys and array indices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsonPathSegment {
    /// An object member's key.
    Key(String),
    /// An array element's index.
    Index(usize),
}

/// A path from the root value.
pub type JsonPath = Vec<JsonPathSegment>;

/// One change a piece of text made to the value; see the module comment.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonChange {
    /// A key, an array item or a finished value appeared.
    Set {
        /// Where it appeared.
        path: JsonPath,
        /// The value.
        value: JsonValue,
    },
    /// The piece extended an open string.
    Append {
        /// The string's path.
        path: JsonPath,
        /// The text added.
        text: String,
    },
}

/// A change still being extended by the piece being read.
#[derive(Clone, Debug)]
enum OpenChange {
    Set { path: JsonPath, value: JsonValue },
    Append { path: JsonPath, text: String },
}

/// An open object or array. Its `container` is never handed out while open; snapshots get copies.
#[derive(Debug)]
struct Frame {
    container: JsonValue,
    slot: Option<Slot>,
    /// Where the container sits, when its changes are reported.
    path: Option<JsonPath>,
    /// Whether changes inside it are reported; when not, its whole value is reported as it closes.
    reports_inside: bool,
    /// Members or elements; what a copy of the container costs.
    size: usize,
    /// Objects: the key read last, where the member value goes.
    key: Option<String>,
    phase: Phase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Key,
    Colon,
    Value,
    Comma,
}

/// An unterminated string.
#[derive(Debug)]
struct OpenString {
    target: StringTarget,
    slot: Option<Slot>,
    text: String,
    /// Escape read so far: empty for none, otherwise a backslash and up to five more characters.
    escape: String,
    /// Where a value string sits, when its changes are reported.
    path: Option<JsonPath>,
    /// The change this string extends, while it is the newest change of the piece.
    change: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StringTarget {
    Key,
    Value,
}

// Changes are reported at most this deep, so a path costs O(1) to build.
const MAX_REPORTED_DEPTH: usize = 32;

// Copy credit per append and per appended character. The floor keeps small documents fresh at every
// snapshot.
const CREDIT_PER_APPEND: usize = 256;
const CREDIT_PER_CHARACTER: usize = 8;
// An unterminated number longer than this is not shown until it ends, so `snapshot` stays cheap.
const MAX_PENDING_SCALAR_LENGTH: usize = 64;

const QUOTE: char = '"';
const BACKSLASH: char = '\\';

/// Incremental, tolerant JSON parser; see the module comment for its rules and costs.
#[derive(Debug, Default)]
pub struct StreamingJsonParser {
    root: Option<JsonValue>,
    done: bool,
    stack: Vec<Frame>,
    string: Option<OpenString>,
    scalar: String,
    scalar_slot: Option<Slot>,
    /// Sum of `size + 1` over the open path: what a fresh snapshot copies.
    path_cost: usize,
    credit: usize,
    dirty: bool,
    snapshot: Option<JsonValue>,
    /// Changes of the piece being read.
    changes: Vec<OpenChange>,
}

impl StreamingJsonParser {
    /// A parser for an empty text.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Read the next piece of text; returns the changes it made, in order. Costs time linear in
    /// the piece's length.
    pub fn append(&mut self, text: &str) -> Vec<JsonChange> {
        self.credit += CREDIT_PER_APPEND + CREDIT_PER_CHARACTER * text.chars().count();
        self.changes.clear();
        if let Some(open) = &mut self.string {
            open.change = None;
        }
        let characters: Vec<char> = text.chars().collect();
        let mut index = 0;
        while index < characters.len() && !self.done {
            if self.string.is_some() {
                index = self.read_string(&characters, index);
            } else if !self.scalar.is_empty() {
                index = self.read_scalar(&characters, index);
            } else {
                self.structural(characters[index]);
                index += 1;
            }
        }
        self.changes.iter().map(OpenChange::to_change).collect()
    }

    /// The value of the text read so far: `None` before a value starts, otherwise a plain JSON
    /// value that never changes afterwards. Returns the previous snapshot while the text read since
    /// did not change the value, or while a fresh copy of the open path is not yet paid for (see
    /// the module comment).
    pub fn snapshot(&mut self) -> Option<&JsonValue> {
        if self.dirty {
            let pending = self.pending_scalar();
            let cost = self.path_cost + usize::from(pending.is_some());
            if cost <= self.credit {
                self.credit -= cost;
                self.dirty = false;
                self.snapshot = Some(self.copy_open_path(pending));
            }
        }
        self.snapshot.as_ref()
    }

    /// Read string characters from `start` until the string ends or the text does; returns the next
    /// index.
    fn read_string(&mut self, text: &[char], start: usize) -> usize {
        let mut run_start = start;
        let mut index = start;
        while index < text.len() {
            let code = text[index];
            if !self
                .string
                .as_ref()
                .expect("a string is open")
                .escape
                .is_empty()
            {
                if self.continue_escape(text[index]) {
                    run_start = index + 1;
                    index += 1;
                    continue;
                }
                // Not part of the escape: read it as a normal string character below.
                run_start = index;
            }
            if code == QUOTE {
                if index > run_start {
                    self.append_string(&text[run_start..index].iter().collect::<String>());
                }
                self.end_string();
                return index + 1;
            }
            if code == BACKSLASH {
                if index > run_start {
                    self.append_string(&text[run_start..index].iter().collect::<String>());
                }
                self.string.as_mut().expect("a string is open").escape = String::from("\\");
                run_start = index + 1;
            }
            index += 1;
        }
        if text.len() > run_start {
            self.append_string(&text[run_start..].iter().collect::<String>());
        }
        text.len()
    }

    /// Read number or literal characters from `start` up to the next delimiter; returns the
    /// delimiter's index.
    fn read_scalar(&mut self, text: &[char], start: usize) -> usize {
        let mut end = start;
        while end < text.len() && !is_delimiter(text[end]) {
            end += 1;
        }
        if end > start {
            self.scalar.extend(&text[start..end]);
            if self.scalar_slot.is_some() {
                self.dirty = true;
            }
        }
        if end < text.len() {
            self.end_scalar();
        }
        end
    }

    /// Handle one character outside strings.
    fn structural(&mut self, character: char) {
        match character {
            ' ' | '\t' | '\n' | '\r' => {}
            '"' => self.start_string(),
            '{' => self.open_container(JsonValue::Object(JsonObject::new())),
            '[' => self.open_container(JsonValue::Array(Vec::new())),
            '}' | ']' => self.close_container(),
            ':' => {
                if let Some(frame) = self.stack.last_mut() {
                    if is_object(&frame.container) && frame.phase == Phase::Colon {
                        frame.phase = Phase::Value;
                    }
                }
            }
            ',' => {
                if let Some(frame) = self.stack.last_mut() {
                    frame.phase = if is_array(&frame.container) {
                        Phase::Value
                    } else {
                        Phase::Key
                    };
                }
            }
            other => {
                self.scalar.clear();
                self.scalar.push(other);
                self.scalar_slot = self.value_slot();
                if self.scalar_slot.is_some() {
                    self.dirty = true;
                }
            }
        }
    }

    /// Where a value starting now goes, or `None` when this position takes no value.
    fn value_slot(&self) -> Option<Slot> {
        let Some(frame) = self.stack.last() else {
            return if self.root.is_none() {
                Some(Slot::Root)
            } else {
                None
            };
        };
        if let JsonValue::Array(elements) = &frame.container {
            return Some(Slot::Element(elements.len()));
        }
        // A missing colon is tolerated: `{"a" 1}` reads as `{"a": 1}`.
        if matches!(frame.phase, Phase::Value | Phase::Colon) {
            if let Some(key) = &frame.key {
                return Some(Slot::Member(key.clone()));
            }
        }
        None
    }

    fn start_string(&mut self) {
        // A missing comma is tolerated: `{"a": 1 "b": 2}` reads the second member.
        let starts_key = self.stack.last().is_some_and(|frame| {
            is_object(&frame.container) && matches!(frame.phase, Phase::Key | Phase::Comma)
        });
        if starts_key {
            self.string = Some(OpenString {
                target: StringTarget::Key,
                slot: None,
                text: String::new(),
                escape: String::new(),
                path: None,
                change: None,
            });
            return;
        }
        let slot = self.value_slot();
        let path = self.reported_path(slot.as_ref());
        self.string = Some(OpenString {
            target: StringTarget::Value,
            slot: slot.clone(),
            text: String::new(),
            escape: String::new(),
            path: path.clone(),
            change: None,
        });
        self.place(slot.as_ref(), JsonValue::String(String::new()));
        if let Some(path) = path {
            let index = self.report(OpenChange::Set {
                path,
                value: JsonValue::String(String::new()),
            });
            self.string.as_mut().expect("just set").change = Some(index);
        }
    }

    /// The path of a value at `slot` in the innermost open container, when its changes are reported.
    fn reported_path(&self, slot: Option<&Slot>) -> Option<JsonPath> {
        match slot {
            None => None,
            Some(Slot::Root) => Some(Vec::new()),
            Some(Slot::Member(key)) => {
                let frame = self.stack.last()?;
                if !frame.reports_inside {
                    return None;
                }
                let mut path = frame.path.clone()?;
                path.push(JsonPathSegment::Key(key.clone()));
                Some(path)
            }
            Some(Slot::Element(index)) => {
                let frame = self.stack.last()?;
                if !frame.reports_inside {
                    return None;
                }
                let mut path = frame.path.clone()?;
                path.push(JsonPathSegment::Index(*index));
                Some(path)
            }
        }
    }

    /// Record a change; returns its index in the piece's change list.
    fn report(&mut self, change: OpenChange) -> usize {
        self.changes.push(change);
        self.changes.len() - 1
    }

    /// Continue an escape with `character`; returns false when it is not part of it and must be
    /// read normally.
    fn continue_escape(&mut self, character: char) -> bool {
        let escape = self
            .string
            .as_ref()
            .expect("a string is open")
            .escape
            .clone();
        if escape == "\\" {
            if let Some(decoded) = simple_escape(character) {
                self.string.as_mut().expect("a string is open").escape = String::new();
                self.append_string(decoded);
                return true;
            }
            if character == 'u' {
                self.string.as_mut().expect("a string is open").escape = String::from("\\u");
                return true;
            }
            // Invalid escape: keep the backslash as text and read the character normally, as
            // `repairJson()` does.
            self.string.as_mut().expect("a string is open").escape = String::new();
            self.append_string("\\");
            return false;
        }
        if character.is_ascii_hexdigit() {
            let open = self.string.as_mut().expect("a string is open");
            open.escape.push(character);
            if open.escape.chars().count() < 6 {
                return true;
            }
            let hex: String = open.escape.chars().skip(2).collect();
            let decoded = u32::from_str_radix(&hex, 16).unwrap_or(0xfffd);
            let text = char::from_u32(decoded).unwrap_or('\u{fffd}').to_string();
            open.escape = String::new();
            self.append_string(&text);
            return true;
        }
        // `\u` without four hex digits: keep it as text and read the character normally, as
        // `repairJson()` does.
        let literal = self
            .string
            .as_mut()
            .expect("a string is open")
            .escape
            .clone();
        self.string.as_mut().expect("a string is open").escape = String::new();
        self.append_string(&literal);
        false
    }

    fn append_string(&mut self, text: &str) {
        let open = self.string.as_mut().expect("a string is open");
        open.text.push_str(text);
        let (target, slot, path, change, current) = (
            open.target,
            open.slot.clone(),
            open.path.clone(),
            open.change,
            open.text.clone(),
        );
        if target != StringTarget::Value {
            return;
        }
        self.place(slot.as_ref(), JsonValue::String(current));
        let Some(path) = path else { return };
        // Extend this string's newest change while nothing came after it; otherwise report an append.
        if let Some(index) = change {
            if index + 1 == self.changes.len() {
                match &mut self.changes[index] {
                    OpenChange::Set { value, .. } => {
                        if let JsonValue::String(existing) = value {
                            existing.push_str(text);
                        }
                    }
                    OpenChange::Append { text: existing, .. } => existing.push_str(text),
                }
                return;
            }
        }
        let index = self.report(OpenChange::Append {
            path,
            text: text.to_string(),
        });
        self.string.as_mut().expect("a string is open").change = Some(index);
    }

    fn end_string(&mut self) {
        let Some(open) = self.string.take() else {
            return;
        };
        if open.target == StringTarget::Key {
            if let Some(frame) = self.stack.last_mut() {
                frame.key = Some(open.text);
                frame.phase = Phase::Colon;
            }
            return;
        }
        self.value_ended();
    }

    fn end_scalar(&mut self) {
        let token = std::mem::take(&mut self.scalar);
        let slot = self.scalar_slot.take();
        if let Some(value) = scalar_value(&token) {
            self.place(slot.as_ref(), value.clone());
            if let Some(path) = self.reported_path(slot.as_ref()) {
                self.report(OpenChange::Set { path, value });
            }
        }
        self.value_ended();
    }

    /// The value of the unterminated scalar at the end of the text, if it shows.
    fn pending_scalar(&self) -> Option<(Slot, JsonValue)> {
        let slot = self.scalar_slot.clone()?;
        let token = &self.scalar;
        if token.is_empty() || token.chars().count() > MAX_PENDING_SCALAR_LENGTH {
            return None;
        }
        pending_scalar_value(token).map(|value| (slot, value))
    }

    fn open_container(&mut self, container: JsonValue) {
        let slot = self.value_slot();
        let path = self.reported_path(slot.as_ref());
        self.place(slot.as_ref(), container.clone());
        let empty = if is_array(&container) {
            JsonValue::Array(Vec::new())
        } else {
            JsonValue::Object(JsonObject::new())
        };
        self.stack.push(Frame {
            container,
            slot,
            path: path.clone(),
            reports_inside: path
                .as_ref()
                .is_some_and(|path| path.len() < MAX_REPORTED_DEPTH),
            size: 0,
            key: None,
            phase: if is_array(&empty) {
                Phase::Value
            } else {
                Phase::Key
            },
        });
        self.path_cost += 1;
        self.dirty = true;
        // A fresh container: the working one keeps changing, and a change never does.
        if let Some(path) = path {
            self.report(OpenChange::Set { path, value: empty });
        }
    }

    fn close_container(&mut self) {
        let Some(frame) = self.stack.pop() else {
            // A stray closer outside any container is ignored.
            return;
        };
        self.path_cost -= frame.size + 1;
        self.dirty = true;
        // A container is a value here, not a shared reference as in JavaScript: while it was open
        // its members went into the frame's own container, so closing it is what writes the
        // finished value into its parent (or the root).
        let slot = frame.slot.clone();
        match slot {
            Some(Slot::Root) => self.root = Some(frame.container.clone()),
            Some(other) => {
                if let Some(parent) = self.stack.last_mut() {
                    place_in(&mut parent.container, &other, frame.container.clone());
                }
            }
            None => {}
        }
        // Too deep to report inside: the whole value, final now that it is closed.
        if let (Some(path), false) = (frame.path.clone(), frame.reports_inside) {
            self.report(OpenChange::Set {
                path,
                value: frame.container,
            });
        }
        self.value_ended();
    }

    /// A value in the innermost open container, or the root value when there is none, has ended.
    fn value_ended(&mut self) {
        match self.stack.last_mut() {
            Some(frame) => frame.phase = Phase::Comma,
            None => {
                // Text after the root value is ignored, but only once a root value exists.
                if self.root.is_some() {
                    self.done = true;
                }
            }
        }
    }

    /// Set the value at `slot` in the open path; nothing for a value in an invalid position.
    fn place(&mut self, slot: Option<&Slot>, value: JsonValue) {
        let Some(slot) = slot else { return };
        self.dirty = true;
        if matches!(slot, Slot::Root) {
            self.root = Some(value);
            return;
        }
        let frame = self.stack.last_mut().expect("a slot implies an open frame");
        // Whether it grew the container is the only thing the cost accounting needs; an overwrite
        // costs nothing.
        if place_in(&mut frame.container, slot, value) {
            frame.size += 1;
            self.path_cost += 1;
        }
    }

    /// A fresh snapshot: copies of the open containers, innermost first, each holding the copy of
    /// its open child.
    fn copy_open_path(&self, pending: Option<(Slot, JsonValue)>) -> JsonValue {
        if self.stack.is_empty() {
            return match pending {
                Some((Slot::Root, value)) => value,
                _ => self.root.clone().unwrap_or(JsonValue::Null),
            };
        }
        let mut child: Option<JsonValue> = None;
        let mut child_slot: Option<Slot> = None;
        for depth in (0..self.stack.len()).rev() {
            let frame = &self.stack[depth];
            let mut copy = match &frame.container {
                JsonValue::Array(elements) => JsonValue::Array(elements.clone()),
                JsonValue::Object(members) => JsonValue::Object(members.clone()),
                other => other.clone(),
            };
            if depth + 1 == self.stack.len() {
                if let Some((slot, value)) = &pending {
                    set_slot(&mut copy, slot, value.clone());
                }
            }
            if let (Some(value), Some(slot)) = (child.clone(), child_slot.clone()) {
                set_slot(&mut copy, &slot, value);
            }
            child = Some(copy);
            child_slot = frame.slot.clone();
        }
        match child_slot {
            Some(Slot::Root) => child.unwrap_or(JsonValue::Null),
            _ => self.root.clone().unwrap_or(JsonValue::Null),
        }
    }
}

impl OpenChange {
    fn to_change(&self) -> JsonChange {
        match self {
            Self::Set { path, value } => JsonChange::Set {
                path: path.clone(),
                value: value.clone(),
            },
            Self::Append { path, text } => JsonChange::Append {
                path: path.clone(),
                text: text.clone(),
            },
        }
    }
}

/// The arguments of one streaming tool call: the raw text, for the one full parse when the call
/// ends, and a `StreamingJsonParser` for the partial arguments in between.
///
/// Providers keep one per call in their own stream state, never on the content block, so the raw
/// text never reaches partial messages or transcripts.
#[derive(Debug, Default)]
pub struct ToolCallArgumentsStream {
    text: String,
    parser: StreamingJsonParser,
    snapshot: Option<JsonValue>,
    arguments: JsonObject,
}

/// What `replace` did: the missing piece when the provider's text continues the text so far, and the
/// partial arguments of the result.
#[derive(Clone, Debug)]
pub struct ReplaceOutcome {
    /// The piece appended, or `None` when the text started over.
    pub delta: Option<String>,
    /// The partial arguments of the text now.
    pub arguments: JsonObject,
}

impl ToolCallArgumentsStream {
    /// A stream that has received no text.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The raw argument text received so far.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Append a piece of argument text; returns the partial arguments, unchanged unless they moved.
    pub fn append(&mut self, delta: &str) -> JsonObject {
        self.text.push_str(delta);
        self.parser.append(delta);
        self.partial()
    }

    /// Take the provider's complete argument text. When it continues the text so far, returns the
    /// missing piece as `delta`; otherwise starts over with `text`. Either way returns the partial
    /// arguments of `text`.
    pub fn replace(&mut self, text: &str) -> ReplaceOutcome {
        if text.starts_with(&self.text) {
            let delta = text[self.text.len()..].to_string();
            let arguments = if delta.is_empty() {
                self.partial()
            } else {
                self.append(&delta)
            };
            return ReplaceOutcome {
                delta: Some(delta),
                arguments,
            };
        }
        self.text.clear();
        self.parser = StreamingJsonParser::new();
        let arguments = self.append(text);
        ReplaceOutcome {
            delta: None,
            arguments,
        }
    }

    /// The final arguments: one full parse of the complete text, which reports malformed arguments.
    pub fn finish(&self) -> crate::json_parse::ToolCallArguments {
        crate::json_parse::parse_tool_call_arguments(Some(&self.text))
    }

    fn partial(&mut self) -> JsonObject {
        let Some(snapshot) = self.parser.snapshot().cloned() else {
            return self.arguments.clone();
        };
        if self.snapshot.as_ref() == Some(&snapshot) {
            return self.arguments.clone();
        }
        self.snapshot = Some(snapshot.clone());
        // Tool arguments are an object; any other partial value shows as no arguments yet.
        self.arguments = match snapshot {
            JsonValue::Object(members) => members,
            _ => JsonObject::new(),
        };
        self.arguments.clone()
    }
}

/// A simple escape's decoded text.
fn simple_escape(character: char) -> Option<&'static str> {
    Some(match character {
        '"' => "\"",
        '\\' => "\\",
        '/' => "/",
        'b' => "\u{8}",
        'f' => "\u{c}",
        'n' => "\n",
        'r' => "\r",
        't' => "\t",
        _ => return None,
    })
}

fn is_object(value: &JsonValue) -> bool {
    matches!(value, JsonValue::Object(_))
}

fn is_array(value: &JsonValue) -> bool {
    matches!(value, JsonValue::Array(_))
}

fn is_delimiter(character: char) -> bool {
    matches!(
        character,
        ' ' | '\t' | '\n' | '\r' | ',' | ':' | '{' | '}' | '[' | ']' | '"'
    )
}

/// The value of a complete number or literal token; `None` for anything else, which is dropped.
fn scalar_value(token: &str) -> Option<JsonValue> {
    match token {
        "true" => return Some(JsonValue::Bool(true)),
        "false" => return Some(JsonValue::Bool(false)),
        "null" => return Some(JsonValue::Null),
        _ => {}
    }
    if is_number(token) {
        return token.parse::<f64>().ok().map(JsonValue::from);
    }
    None
}

/// The value an unterminated number or literal token shows.
fn pending_scalar_value(token: &str) -> Option<JsonValue> {
    for (literal, value) in [
        ("true", JsonValue::Bool(true)),
        ("false", JsonValue::Bool(false)),
        ("null", JsonValue::Null),
    ] {
        if literal.starts_with(token) {
            return Some(value);
        }
    }
    if is_number(token) {
        return token.parse::<f64>().ok().map(JsonValue::from);
    }
    // An exponent without digits is ignored: the mantissa is what the text shows.
    let mantissa = number_without_exponent_digits(token);
    mantissa
        .and_then(|text| text.parse::<f64>().ok())
        .map(JsonValue::from)
}

/// Writes `value` at `slot` in `container`, returning whether it added a member or element (rather
/// than overwriting one). The slot for a new element is the array's length, so that is a push.
fn place_in(container: &mut JsonValue, slot: &Slot, value: JsonValue) -> bool {
    match (container, slot) {
        (JsonValue::Array(elements), Slot::Element(index)) => {
            if *index == elements.len() {
                elements.push(value);
                true
            } else {
                elements[*index] = value;
                false
            }
        }
        (JsonValue::Object(members), Slot::Member(key)) => {
            let grew = members.get(key).is_none();
            members.insert(key.clone(), value);
            grew
        }
        _ => false,
    }
}

fn set_slot(container: &mut JsonValue, slot: &Slot, value: JsonValue) {
    place_in(container, slot, value);
}

/// A number token, spelled the way ECMAScript's grammar allows.
fn is_number(token: &str) -> bool {
    let mut characters = token.chars();
    if characters.clone().next() == Some('-') {
        characters.next();
    }
    // The integer part: `0`, or a nonzero digit and any digits.
    match characters.next() {
        Some('0') => {
            if characters
                .as_str()
                .starts_with(|c: char| c.is_ascii_digit())
            {
                return false;
            }
        }
        Some(first) if first.is_ascii_digit() => {
            while characters
                .as_str()
                .starts_with(|c: char| c.is_ascii_digit())
            {
                characters.next();
            }
        }
        _ => return false,
    }
    let rest = characters.as_str();
    let mut rest = rest;
    if let Some(stripped) = rest.strip_prefix('.') {
        let digits = stripped.chars().take_while(char::is_ascii_digit).count();
        if digits == 0 {
            return false;
        }
        rest = &stripped[digits..];
    }
    if let Some(stripped) = rest.strip_prefix(['e', 'E']) {
        let stripped = stripped.strip_prefix(['+', '-']).unwrap_or(stripped);
        let digits = stripped.chars().take_while(char::is_ascii_digit).count();
        if digits == 0 {
            return false;
        }
        rest = &stripped[digits..];
    }
    rest.is_empty()
}

/// The mantissa of a token whose exponent has no digits, which is what such a token shows.
fn number_without_exponent_digits(token: &str) -> Option<&str> {
    let trimmed = token.strip_suffix(['+', '-']).unwrap_or(token);
    let mantissa = trimmed.strip_suffix(['e', 'E'])?;
    is_number(mantissa).then_some(mantissa)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_of(pieces: &[&str]) -> JsonValue {
        let mut parser = StreamingJsonParser::new();
        for piece in pieces {
            parser.append(piece);
        }
        parser.snapshot().cloned().unwrap_or(JsonValue::Null)
    }

    #[test]
    fn a_complete_document_parses() {
        assert_eq!(
            snapshot_of(&["{\"a\": 1, \"b\": [true, null]}"]),
            JsonValue::parse(r#"{"a":1,"b":[true,null]}"#).expect("parses")
        );
    }

    #[test]
    fn pieces_assemble_into_the_whole_value() {
        let whole = snapshot_of(&["{\"key\": \"a long string\", \"n\": 12}"]);
        let split = snapshot_of(&["{\"key\": \"a lo", "ng string\", \"n\": 1", "2}"]);
        assert_eq!(whole, split);
    }

    #[test]
    fn an_unterminated_string_shows_what_was_read() {
        assert_eq!(
            snapshot_of(&["{\"a\": \"hel"]),
            JsonValue::parse(r#"{"a":"hel"}"#).expect("parses")
        );
    }

    #[test]
    fn an_unterminated_number_shows_when_it_is_a_number() {
        assert_eq!(
            snapshot_of(&["{\"a\": 12"]),
            JsonValue::parse(r#"{"a":12}"#).expect("parses")
        );
        // `1e` is not a number, and an exponent without digits falls back to the mantissa.
        assert_eq!(
            snapshot_of(&["{\"a\": 1e"]),
            JsonValue::parse(r#"{"a":1}"#).expect("parses")
        );
    }

    #[test]
    fn an_unterminated_literal_shows_once_it_is_a_prefix() {
        assert_eq!(
            snapshot_of(&["{\"a\": tru"]),
            JsonValue::parse(r#"{"a":true}"#).expect("parses")
        );
        // `tx` is not a prefix of any literal, so the member is omitted; the root object is there.
        // Measured against the original: `{}`.
        assert_eq!(
            snapshot_of(&["{\"a\": tx"]),
            JsonValue::parse("{}").expect("parses")
        );
    }

    #[test]
    fn a_member_without_a_value_is_omitted() {
        assert_eq!(
            snapshot_of(&["{\"a\": 1, \"b\""]),
            JsonValue::parse(r#"{"a":1}"#).expect("parses")
        );
    }

    #[test]
    fn malformed_text_is_read_leniently() {
        // Missing colon, missing comma, an invalid escape and a stray closer.
        assert_eq!(
            snapshot_of(&[r#"{"a" 1 "b": 2}x"#]),
            JsonValue::parse(r#"{"a":1,"b":2}"#).expect("parses")
        );
        assert_eq!(
            snapshot_of(&[r#"{"a": "x\dy"}"#]),
            JsonValue::parse(r#"{"a":"x\\dy"}"#).expect("parses")
        );
    }

    #[test]
    fn text_after_the_root_value_is_ignored() {
        assert_eq!(
            snapshot_of(&["{\"a\": 1} {\"b\": 2}"]),
            JsonValue::parse(r#"{"a":1}"#).expect("parses")
        );
    }

    #[test]
    fn changes_report_where_a_value_appeared() {
        let mut parser = StreamingJsonParser::new();
        let changes = parser.append(r#"{"a": 1, "b": "x"}"#);
        assert_eq!(
            changes,
            vec![
                JsonChange::Set {
                    path: Vec::new(),
                    value: JsonValue::parse("{}").expect("parses"),
                },
                JsonChange::Set {
                    path: vec![JsonPathSegment::Key("a".into())],
                    value: JsonValue::from(1.0),
                },
                // The string's own change is extended in place, so it is one `set` holding all of
                // the text read in that piece: the original reports exactly this.
                JsonChange::Set {
                    path: vec![JsonPathSegment::Key("b".into())],
                    value: JsonValue::String(String::from("x")),
                },
            ]
        );
    }

    #[test]
    fn a_tool_call_stream_accumulates_its_text() {
        let mut stream = ToolCallArgumentsStream::new();
        let partial = stream.append(r#"{"path": "/tmp/"#);
        assert_eq!(
            partial.get("path"),
            Some(&JsonValue::String(String::from("/tmp/")))
        );
        let outcome = stream.replace(r#"{"path": "/tmp/a.txt", "mode": "read"}"#);
        assert_eq!(
            outcome.delta.as_deref(),
            Some("a.txt\", \"mode\": \"read\"}")
        );
        assert_eq!(stream.text(), r#"{"path": "/tmp/a.txt", "mode": "read"}"#);
    }

    #[test]
    fn a_replaced_tool_call_stream_starts_over() {
        let mut stream = ToolCallArgumentsStream::new();
        stream.append(r#"{"a": 1}"#);
        let outcome = stream.replace(r#"{"b": 2}"#);
        assert_eq!(outcome.delta, None);
        assert_eq!(stream.text(), r#"{"b": 2}"#);
        assert_eq!(outcome.arguments.get("b"), Some(&JsonValue::from(2.0)));
    }
}
