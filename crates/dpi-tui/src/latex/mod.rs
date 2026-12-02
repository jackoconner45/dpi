// Terminal-friendly LaTeX math rendering, ported from `packages/tui/src/latex.ts`.
//
// The renderer parses a small LaTeX subset into a plain string, keeping layout constructs (stacked
// fractions, limits, matrices) out of band as private-use-area sentinels that index a side table of
// [`LayoutNode`]s. That is what lets a layout node travel through an ordinary `String` until
// [`render_layout`] expands it into multiple lines.
//
// The original leans on regular expressions for five passes. Rust's `regex` crate cannot express
// lookbehind, `\p{L}` classes or `(?=...)` lookahead, so those passes are hand-written here; each one
// carries a comment naming the construct that forced it.

pub(crate) mod tables;

use crate::width::visible_width;
use tables::{
    ACCENTS, BLACKBOARD, DISPLAY_LIMIT_SYMBOLS, FONT_SWITCH_COMMANDS, IGNORED_COMMANDS,
    LIMIT_OPERATORS, NAMED_OPERATORS, NEGATED_SYMBOLS, NEGATIVE_SPACING_COMMANDS, PLAIN_WRAPPERS,
    RELATION_COMMANDS, SIZE_COMMANDS, SPACING_COMMANDS, SUBSCRIPTS, SUPERSCRIPTS, SYMBOLS,
};

// Private-use sentinels that carry layout and invisible spacing through a plain string. The exact
// code points matter: the original writes them into the same string as the text, then strips them.
const LAYOUT_MARKER_START: char = '\u{f0000}';
const LAYOUT_MARKER_END: char = '\u{f0001}';
const PROTECTED_SPACE: char = '\u{f0002}';
const NAMED_OPERATOR_START: char = '\u{f0004}';
const NAMED_OPERATOR_END: char = '\u{f0005}';
// Used to drop a thin space after the previous token; it is removed before output.
const NEGATIVE_SPACE: char = '\u{0000}';

/// Options for [`render_latex_with_options`], mirroring the original `RenderLatexOptions`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderLatexOptions {
    /// Stack fractions and operator limits vertically, as display math does.
    pub display: bool,
}

/// Render a basic LaTeX math expression as terminal-friendly Unicode text.
///
/// `display` selects display math: fractions stack over a rule and operator limits move above and
/// below their operator. Returns `None` when the expression contains unsupported or malformed syntax.
pub fn render_latex(source: &str, display: bool) -> Option<String> {
    render_latex_with_options(source, RenderLatexOptions { display })
}

/// Render with an options struct, for callers porting the original `RenderLatexOptions` shape.
pub fn render_latex_with_options(source: &str, options: RenderLatexOptions) -> Option<String> {
    let mut layout_nodes = Vec::new();
    let rendered = {
        let mut parser = LatexParser::new(source, &mut layout_nodes, options.display);
        parser.render()?
    };

    if layout_nodes.is_empty() {
        return Some(rendered.replace(PROTECTED_SPACE, " "));
    }

    let lines = render_layout(&rendered, &layout_nodes).lines;
    let indentation = lines
        .iter()
        .filter(|line| !js_trim(line).is_empty())
        .map(|line| leading_whitespace(line))
        .min()
        .unwrap_or(usize::MAX);
    let out: Vec<String> = lines
        .iter()
        .map(|line| {
            let chars: Vec<char> = line.chars().collect();
            let start = indentation.min(chars.len());
            let sliced: String = chars[start..].iter().collect();
            js_trim_end(&sliced).to_string()
        })
        .collect();
    Some(js_trim_end(&out.join("\n")).replace(PROTECTED_SPACE, " "))
}

// ---------------------------------------------------------------------------------------------
// JavaScript string semantics
// ---------------------------------------------------------------------------------------------

/// The ECMAScript `\s` set.
///
/// It differs from Rust's `char::is_whitespace`: JS excludes U+0085 and includes U+FEFF, and the
/// parser uses `\s` everywhere (whitespace collapsing, `trim`, whitespace detection).
fn is_js_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\u{9}'..='\u{d}'
            | '\u{20}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

fn js_trim_start(value: &str) -> &str {
    value.trim_start_matches(is_js_whitespace)
}

fn js_trim_end(value: &str) -> &str {
    value.trim_end_matches(is_js_whitespace)
}

fn js_trim(value: &str) -> &str {
    js_trim_end(js_trim_start(value))
}

/// `\p{L}` or `\p{N}`. Rust's `char::is_alphabetic` is the closest built-in predicate; it matches
/// `\p{L}` for every character that appears in math input.
fn is_letter_or_number(ch: char) -> bool {
    ch.is_alphabetic() || ch.is_numeric()
}

fn is_ascii_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

// ---------------------------------------------------------------------------------------------
// Script and fraction formatting
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScriptKind {
    Sub,
    Sup,
}

/// Map every character through `table`, or fail if any character has no mapping.
fn replace_characters(value: &str, table: &[(&str, &str)]) -> Option<String> {
    let mut result = String::with_capacity(value.len());
    for ch in value.chars() {
        let mut buffer = [0u8; 4];
        result.push_str(tables::lookup(table, ch.encode_utf8(&mut buffer))?);
    }
    Some(result)
}

/// Drop whitespace around `=`, `+` and `-`; `\s*([=+-])\s*` replaced by the operator.
fn normalize_script_value(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut chars = js_trim(value).chars().peekable();
    while let Some(ch) = chars.next() {
        if matches!(ch, '=' | '+' | '-') {
            // The `\s*` before the operator swallows spaces already emitted.
            while result.chars().next_back().is_some_and(is_js_whitespace) {
                result.pop();
            }
            result.push(ch);
            // The `\s*` after the operator swallows the following spaces.
            while chars.peek().copied().is_some_and(is_js_whitespace) {
                chars.next();
            }
        } else {
            result.push(ch);
        }
    }
    result
}

fn format_unicode_script(value: &str, kind: ScriptKind) -> Option<String> {
    let normalized = normalize_script_value(value);
    let table = match kind {
        ScriptKind::Sub => SUBSCRIPTS,
        ScriptKind::Sup => SUPERSCRIPTS,
    };
    replace_characters(&normalized, table)
}

fn format_script(value: &str, kind: ScriptKind) -> String {
    let normalized = normalize_script_value(value);
    if let Some(unicode) = format_unicode_script(&normalized, kind) {
        return unicode;
    }

    let prefix = match kind {
        ScriptKind::Sub => "_",
        ScriptKind::Sup => "^",
    };
    let single_character = normalized.chars().count() == 1;
    let plain_subscript = kind == ScriptKind::Sub
        && !normalized.is_empty()
        && normalized.chars().all(|ch| ch.is_ascii_alphabetic());
    if single_character || plain_subscript {
        format!("{prefix}{normalized}")
    } else {
        format!("{prefix}({normalized})")
    }
}

/// `^[\p{L}\p{N}.]+$`, hand-written because `regex` needs the `unicode` classes spelled out.
fn is_simple_math_word(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|ch| is_letter_or_number(ch) || ch == '.')
}

/// `^[\p{N}.]+$`.
fn is_simple_number(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|ch| ch.is_numeric() || ch == '.')
}

fn format_fraction(numerator: &str, denominator: &str) -> String {
    let numerator = js_trim(numerator);
    let denominator = js_trim(denominator);
    let simple_numerator = is_simple_math_word(numerator);
    let simple_denominator = is_simple_number(denominator) || denominator.chars().count() == 1;
    let numerator = if simple_numerator {
        numerator.to_string()
    } else {
        format!("({numerator})")
    };
    let denominator = if simple_denominator {
        denominator.to_string()
    } else {
        format!("({denominator})")
    };
    format!("{numerator}/{denominator}")
}

fn format_root(value: &str, symbol: &str) -> String {
    let value = js_trim(value);
    if is_simple_math_word(value) {
        format!("{symbol}{value}")
    } else {
        format!("{symbol}({value})")
    }
}

// ---------------------------------------------------------------------------------------------
// Output normalization
// ---------------------------------------------------------------------------------------------

fn is_named_operator_left_boundary(ch: char) -> bool {
    is_letter_or_number(ch) || matches!(ch, ')' | ']' | '}' | LAYOUT_MARKER_END)
}

fn is_named_operator_right_boundary(ch: char) -> bool {
    is_letter_or_number(ch) || matches!(ch, '√' | LAYOUT_MARKER_START)
}

/// Collapse runs of spaces and tabs into one space; `[ \t]+` has no lookaround but is trivial.
fn collapse_spaces_and_tabs(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch == ' ' || ch == '\t' {
            if result.ends_with(' ') {
                continue;
            }
            result.push(' ');
        } else {
            result.push(ch);
        }
    }
    result
}

/// Turn the named-operator sentinels into spacing, then trim and normalize each line.
///
/// The original uses `(?<=[...])` lookbehind for the left boundary and `(?=...)` lookahead for the
/// right one; both are written out as neighbouring-character checks here.
fn normalize_output(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();

    // Left pass: a named operator directly after a symbol or word gets a leading space.
    let mut left = String::with_capacity(value.len());
    for (index, ch) in chars.iter().enumerate() {
        if *ch == NAMED_OPERATOR_START {
            if index > 0 && is_named_operator_left_boundary(chars[index - 1]) {
                left.push(' ');
            }
            continue;
        }
        left.push(*ch);
    }

    // Right pass: a named operator directly before a symbol or word gets a trailing space. The
    // left pass already removed the start sentinel, so only ordinary neighbours remain.
    let chars: Vec<char> = left.chars().collect();
    let mut right = String::with_capacity(left.len());
    for (index, ch) in chars.iter().enumerate() {
        if *ch == NAMED_OPERATOR_END {
            if chars
                .get(index + 1)
                .copied()
                .is_some_and(is_named_operator_right_boundary)
            {
                right.push(' ');
            }
            continue;
        }
        right.push(*ch);
    }

    let lines: Vec<&str> = right.split('\n').collect();
    let last = lines.len();
    let kept: Vec<String> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            let collapsed = collapse_spaces_and_tabs(line);
            let trimmed = js_trim(&collapsed).to_string();
            // Empty lines survive only between content lines, not at either edge.
            if !trimmed.is_empty() || (index > 0 && index + 1 < last) {
                Some(trimmed)
            } else {
                None
            }
        })
        .collect();

    js_trim(&kept.join("\n")).to_string()
}

// ---------------------------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------------------------

struct FractionNode {
    numerator: String,
    denominator: String,
}

struct OperatorNode {
    operator: String,
    lower: Option<String>,
    upper: Option<String>,
}

struct ScriptNode {
    lower: Option<String>,
    upper: Option<String>,
}

struct MatrixNode {
    lines: Vec<String>,
    baseline: usize,
}

enum LayoutNode {
    Fraction(FractionNode),
    Operator(OperatorNode),
    Script(ScriptNode),
    Matrix(MatrixNode),
}

struct Layout {
    lines: Vec<String>,
    width: usize,
    baseline: usize,
}

fn pad_layout_line(line: &str, width: usize, centered: bool) -> String {
    let padding = width.saturating_sub(visible_width(line));
    let left = if centered { padding / 2 } else { 0 };
    format!("{}{}{}", " ".repeat(left), line, " ".repeat(padding - left))
}

fn join_layouts(layouts: &[Layout]) -> Layout {
    if layouts.is_empty() {
        return Layout {
            lines: vec![String::new()],
            width: 0,
            baseline: 0,
        };
    }

    let baseline = layouts
        .iter()
        .map(|layout| layout.baseline)
        .max()
        .unwrap_or(0);
    let below = layouts
        .iter()
        .map(|layout| layout.lines.len().saturating_sub(layout.baseline + 1))
        .max()
        .unwrap_or(0);
    let width: usize = layouts.iter().map(|layout| layout.width).sum();

    let mut lines = Vec::with_capacity(baseline + below + 1);
    for row in 0..=baseline + below {
        let mut line = String::new();
        for layout in layouts {
            let source_row = row as isize - baseline as isize + layout.baseline as isize;
            if source_row >= 0 && (source_row as usize) < layout.lines.len() {
                line.push_str(&pad_layout_line(
                    &layout.lines[source_row as usize],
                    layout.width,
                    false,
                ));
            } else {
                line.push_str(&" ".repeat(layout.width));
            }
        }
        lines.push(js_trim_end(&line).to_string());
    }

    Layout {
        lines,
        width,
        baseline,
    }
}

/// Find the next `\u{f0000}<digits>\u{f0001}` marker, returning its start, end and node index.
fn next_layout_marker(chars: &[char], from: usize) -> Option<(usize, usize, usize)> {
    let mut index = from;
    while index < chars.len() {
        if chars[index] == LAYOUT_MARKER_START {
            let digits_start = index + 1;
            let mut digits_end = digits_start;
            while digits_end < chars.len() && chars[digits_end].is_ascii_digit() {
                digits_end += 1;
            }
            if digits_end > digits_start
                && digits_end < chars.len()
                && chars[digits_end] == LAYOUT_MARKER_END
            {
                let node_index =
                    chars[digits_start..digits_end]
                        .iter()
                        .fold(0usize, |value, digit| {
                            value
                                .saturating_mul(10)
                                .saturating_add(*digit as usize - '0' as usize)
                        });
                return Some((index, digits_end + 1, node_index));
            }
        }
        index += 1;
    }
    None
}

/// Parse a trailing layout marker, mirroring `TRAILING_LAYOUT_MARKER_PATTERN`.
fn trailing_layout_marker(value: &str) -> Option<usize> {
    let chars: Vec<char> = value.chars().collect();
    if chars.last() != Some(&LAYOUT_MARKER_END) {
        return None;
    }
    let end = chars.len() - 1;
    let mut start = end;
    while start > 0 && chars[start - 1].is_ascii_digit() {
        start -= 1;
    }
    if start == end || start == 0 || chars[start - 1] != LAYOUT_MARKER_START {
        return None;
    }
    Some(chars[start..end].iter().fold(0usize, |value, digit| {
        value
            .saturating_mul(10)
            .saturating_add(*digit as usize - '0' as usize)
    }))
}

fn render_layout(source: &str, nodes: &[LayoutNode]) -> Layout {
    let mut rendered_lines: Vec<String> = Vec::new();
    let mut first_baseline = 0;

    for source_line in source.split('\n') {
        let chars: Vec<char> = source_line.chars().collect();
        let mut layouts: Vec<Layout> = Vec::new();
        let mut position = 0;
        let mut previous: Option<&LayoutNode> = None;
        let mut scan = 0;

        while let Some((index, end, node_index)) = next_layout_marker(&chars, scan) {
            scan = end;
            let Some(node) = nodes.get(node_index) else {
                continue;
            };

            if index > position {
                let sliced: String = chars[position..index].iter().collect();
                let trimmed = if previous.is_some() {
                    js_trim_start(&sliced)
                } else {
                    &sliced
                };
                let trimmed = js_trim_end(trimmed);
                let preserve_leading = matches!(previous, Some(LayoutNode::Matrix(_)))
                    && sliced.chars().next().is_some_and(is_js_whitespace);
                let preserve_trailing = matches!(node, LayoutNode::Matrix(_))
                    && sliced.chars().next_back().is_some_and(is_js_whitespace);
                let text = if !trimmed.is_empty() {
                    format!(
                        "{}{}{}",
                        if preserve_leading { " " } else { "" },
                        trimmed,
                        if preserve_trailing { " " } else { "" }
                    )
                } else if preserve_leading || preserve_trailing {
                    " ".to_string()
                } else {
                    String::new()
                };
                layouts.push(Layout {
                    width: visible_width(&text),
                    lines: vec![text],
                    baseline: 0,
                });
            }

            match node {
                LayoutNode::Fraction(fraction) => {
                    let numerator = render_layout(&fraction.numerator, nodes);
                    let denominator = render_layout(&fraction.denominator, nodes);
                    let content_width = numerator.width.max(denominator.width).max(1);
                    let width = content_width + 2;
                    let mut lines: Vec<String> = numerator
                        .lines
                        .iter()
                        .map(|line| pad_layout_line(line, width, true))
                        .collect();
                    lines.push(format!(" {} ", "─".repeat(content_width)));
                    lines.extend(
                        denominator
                            .lines
                            .iter()
                            .map(|line| pad_layout_line(line, width, true)),
                    );
                    layouts.push(Layout {
                        lines,
                        width,
                        baseline: numerator.lines.len(),
                    });
                }
                LayoutNode::Operator(operator) => {
                    let content_width = visible_width(&operator.operator)
                        .max(operator.lower.as_deref().map_or(0, visible_width))
                        .max(operator.upper.as_deref().map_or(0, visible_width));
                    let mut lines = Vec::new();
                    if let Some(upper) = &operator.upper {
                        lines.push(format!("{} ", pad_layout_line(upper, content_width, true)));
                    }
                    lines.push(format!(
                        "{} ",
                        pad_layout_line(&operator.operator, content_width, true)
                    ));
                    if let Some(lower) = &operator.lower {
                        lines.push(format!("{} ", pad_layout_line(lower, content_width, true)));
                    }
                    layouts.push(Layout {
                        lines,
                        width: content_width + 1,
                        baseline: if operator.upper.is_some() { 1 } else { 0 },
                    });
                }
                LayoutNode::Script(script) => {
                    let upper = script
                        .upper
                        .as_deref()
                        .map(|value| render_layout(value, nodes));
                    let lower = script
                        .lower
                        .as_deref()
                        .map(|value| render_layout(value, nodes));
                    let width = upper
                        .as_ref()
                        .map_or(0, |layout| layout.width)
                        .max(lower.as_ref().map_or(0, |layout| layout.width));
                    let mut lines = Vec::new();
                    if let Some(upper) = &upper {
                        lines.extend(
                            upper
                                .lines
                                .iter()
                                .map(|line| pad_layout_line(line, width, false)),
                        );
                    }
                    lines.push(" ".repeat(width));
                    if let Some(lower) = &lower {
                        lines.extend(
                            lower
                                .lines
                                .iter()
                                .map(|line| pad_layout_line(line, width, false)),
                        );
                    }
                    layouts.push(Layout {
                        lines,
                        width,
                        baseline: upper.as_ref().map_or(0, |layout| layout.lines.len()),
                    });
                }
                LayoutNode::Matrix(matrix) => {
                    let width = matrix
                        .lines
                        .iter()
                        .map(|line| visible_width(line))
                        .max()
                        .unwrap_or(0);
                    let lines = matrix
                        .lines
                        .iter()
                        .map(|line| pad_layout_line(line, width, false))
                        .collect();
                    layouts.push(Layout {
                        lines,
                        width,
                        baseline: matrix.baseline,
                    });
                }
            }

            position = end;
            previous = Some(node);
        }

        if position < chars.len() {
            let sliced: String = chars[position..].iter().collect();
            let trimmed = if previous.is_some() {
                js_trim_start(&sliced)
            } else {
                &sliced
            };
            let text = if matches!(previous, Some(LayoutNode::Matrix(_)))
                && sliced.chars().next().is_some_and(is_js_whitespace)
            {
                format!(" {trimmed}")
            } else {
                trimmed.to_string()
            };
            layouts.push(Layout {
                width: visible_width(&text),
                lines: vec![text],
                baseline: 0,
            });
        }

        let line_layout = join_layouts(&layouts);
        if rendered_lines.is_empty() {
            first_baseline = line_layout.baseline;
        }
        rendered_lines.extend(line_layout.lines);
    }

    let width = rendered_lines
        .iter()
        .map(|line| visible_width(line))
        .max()
        .unwrap_or(0);
    Layout {
        lines: rendered_lines,
        width,
        baseline: first_baseline,
    }
}

fn leading_whitespace(line: &str) -> usize {
    line.chars().take_while(|ch| is_js_whitespace(*ch)).count()
}

// ---------------------------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum LowerStyle {
    Bracket,
    Script,
}

struct LatexParser<'a> {
    source: Vec<char>,
    layout_nodes: &'a mut Vec<LayoutNode>,
    display: bool,
    position: usize,
    supported: bool,
    stack_fractions: bool,
    script_depth: usize,
}

impl<'a> LatexParser<'a> {
    fn new(source: &str, layout_nodes: &'a mut Vec<LayoutNode>, display: bool) -> Self {
        Self {
            source: source.chars().collect(),
            layout_nodes,
            display,
            position: 0,
            supported: true,
            stack_fractions: true,
            script_depth: 0,
        }
    }

    fn render(&mut self) -> Option<String> {
        let rendered = self.parse_sequence(None);
        if !self.supported || self.position != self.source.len() {
            return None;
        }
        Some(normalize_output(&rendered))
    }

    fn slice(&self, start: usize, end: usize) -> String {
        self.source[start..end].iter().collect()
    }

    fn peek(&self) -> Option<char> {
        self.source.get(self.position).copied()
    }

    fn skip_whitespace(&mut self) {
        while self
            .source
            .get(self.position)
            .copied()
            .is_some_and(is_js_whitespace)
        {
            self.position += 1;
        }
    }

    fn skip_spaces_and_tabs(&mut self) {
        while matches!(self.source.get(self.position), Some(' ' | '\t')) {
            self.position += 1;
        }
    }

    fn parse_sequence(&mut self, end_character: Option<char>) -> String {
        let mut result = String::new();
        while self.position < self.source.len() {
            let character = self.source[self.position];

            if end_character == Some(character) {
                self.position += 1;
                return result;
            }

            if character == '}' {
                self.supported = false;
                return result;
            }

            if character == '{' {
                self.position += 1;
                let nested = self.parse_sequence(Some('}'));
                result.push_str(&nested);
                continue;
            }

            if character == '\\' {
                let command = self.parse_command();
                if command == "\0" {
                    // Negative spacing pulls back the space the previous token emitted.
                    let trimmed = js_trim_end(&result).to_string();
                    let mut trimmed = trimmed;
                    if trimmed.ends_with(NAMED_OPERATOR_END) {
                        trimmed.pop();
                    }
                    result = trimmed;
                } else {
                    result.push_str(&command);
                }
                continue;
            }

            if character == '^' || character == '_' {
                self.position += 1;
                result = js_trim_end(&result).to_string();
                let script = self.parse_scripts(character);
                if result.ends_with(NAMED_OPERATOR_END) {
                    result.pop();
                    result.push_str(&script);
                    result.push(NAMED_OPERATOR_END);
                } else {
                    result.push_str(&script);
                }
                continue;
            }

            if is_js_whitespace(character) {
                result.push_str(&self.parse_whitespace());
                continue;
            }

            if matches!(character, '=' | '<' | '>') {
                result = format!("{} {} ", js_trim_end(&result), character);
                self.position += 1;
                continue;
            }

            if character == '&' {
                self.position += 1;
                continue;
            }

            if character == '~' {
                self.position += 1;
                result.push(' ');
                continue;
            }

            if character == '.' {
                if let Some(node_index) = trailing_layout_marker(&result) {
                    if let Some(LayoutNode::Matrix(matrix)) = self.layout_nodes.get_mut(node_index)
                    {
                        // A period on a matrix's last line belongs to that line, which keeps the
                        // matrix from becoming a separate layout block before sentence punctuation.
                        if let Some(last) = matrix.lines.last_mut() {
                            last.push(character);
                        }
                        self.position += 1;
                        continue;
                    }
                }
            }

            result.push(character);
            self.position += 1;
        }

        if end_character.is_some() {
            self.supported = false;
        }
        result
    }

    fn parse_scripts(&mut self, initial_marker: char) -> String {
        let mut sub: Option<String> = None;
        let mut sup: Option<String> = None;
        let mut order: Vec<ScriptKind> = Vec::new();

        let (kind, value) = self.take_script_argument(initial_marker);
        match kind {
            ScriptKind::Sub => sub = Some(value),
            ScriptKind::Sup => sup = Some(value),
        }
        order.push(kind);

        let mut next_position = self.position;
        while next_position < self.source.len() && is_js_whitespace(self.source[next_position]) {
            next_position += 1;
        }
        if next_position < self.source.len() {
            let next_marker = self.source[next_position];
            if matches!(next_marker, '^' | '_') && next_marker != initial_marker {
                self.position = next_position + 1;
                let (kind, value) = self.take_script_argument(next_marker);
                match kind {
                    ScriptKind::Sub => sub = Some(value),
                    ScriptKind::Sup => sup = Some(value),
                }
                order.push(kind);
            }
        }

        let sub_unicode = sub
            .as_deref()
            .and_then(|value| format_unicode_script(value, ScriptKind::Sub));
        let sup_unicode = sup
            .as_deref()
            .and_then(|value| format_unicode_script(value, ScriptKind::Sup));

        let can_use_layout = [sub.as_deref(), sup.as_deref()]
            .into_iter()
            .flatten()
            .all(|value| {
                if value.contains('/') {
                    return false;
                }
                // Multi-character values of plain letters stay inline, but a nested layout or an
                // uppercase marker (or `*`) may stack.
                value.contains(LAYOUT_MARKER_START)
                    || value.chars().count() <= 1
                    || value
                        .chars()
                        .any(|ch| ch.is_ascii_uppercase() || ch == '*' || ch == '∗')
            });
        let needs_layout = self.display
            && can_use_layout
            && (self.script_depth > 0
                || (sub.is_some() && sub_unicode.is_none())
                || (sup.is_some() && sup_unicode.is_none()));

        if !needs_layout {
            return order
                .iter()
                .map(|kind| match kind {
                    ScriptKind::Sub => sub_unicode
                        .clone()
                        .unwrap_or_else(|| format_script(sub.as_deref().unwrap_or(""), *kind)),
                    ScriptKind::Sup => sup_unicode
                        .clone()
                        .unwrap_or_else(|| format_script(sup.as_deref().unwrap_or(""), *kind)),
                })
                .collect();
        }

        let index = self.layout_nodes.len();
        self.layout_nodes.push(LayoutNode::Script(ScriptNode {
            lower: sub.as_deref().map(normalize_output),
            upper: sup.as_deref().map(normalize_output),
        }));
        format!("{LAYOUT_MARKER_START}{index}{LAYOUT_MARKER_END}")
    }

    fn take_script_argument(&mut self, marker: char) -> (ScriptKind, String) {
        let kind = if marker == '_' {
            ScriptKind::Sub
        } else {
            ScriptKind::Sup
        };
        self.script_depth += 1;
        let value = self.parse_required_argument(false);
        self.script_depth -= 1;
        (kind, value)
    }

    fn parse_whitespace(&mut self) -> String {
        self.skip_whitespace();
        " ".to_string()
    }

    fn parse_command(&mut self) -> String {
        self.position += 1;
        if self.position >= self.source.len() {
            self.supported = false;
            return String::new();
        }

        let first = self.source[self.position];
        if first == '\n' || first == '\r' {
            self.position += 1;
            if first == '\r' && self.peek() == Some('\n') {
                self.position += 1;
            }
            return " ".to_string();
        }

        let command = if first.is_ascii_alphabetic() {
            let start = self.position;
            while self
                .source
                .get(self.position)
                .is_some_and(|ch| ch.is_ascii_alphabetic())
            {
                self.position += 1;
            }
            self.slice(start, self.position)
        } else {
            self.position += 1;
            first.to_string()
        };

        if command == "\\" {
            return "\n".to_string();
        }
        if tables::contains(SPACING_COMMANDS, &command) {
            return " ".to_string();
        }
        if tables::contains(NEGATIVE_SPACING_COMMANDS, &command) {
            return NEGATIVE_SPACE.to_string();
        }
        if tables::contains(FONT_SWITCH_COMMANDS, &command) {
            self.skip_whitespace();
            return String::new();
        }
        if tables::contains(IGNORED_COMMANDS, &command) {
            return String::new();
        }
        if matches!(command.as_str(), "{" | "}" | "$" | "%" | "#" | "_" | "&") {
            return command;
        }
        if command == "|" {
            return "‖".to_string();
        }
        if command == "not" {
            let value = js_trim(&self.parse_required_argument(false)).to_string();
            if let Some(negated) = tables::lookup(NEGATED_SYMBOLS, &value) {
                return format!(" {negated} ");
            }
            let mut characters = value.chars();
            let Some(first) = characters.next() else {
                self.supported = false;
                return String::new();
            };
            return format!(" {first}\u{338}{} ", characters.as_str());
        }
        if tables::contains(LIMIT_OPERATORS, &command) {
            return self.parse_operator(&command, LowerStyle::Bracket, true, true);
        }

        if let Some(symbol) = tables::lookup(SYMBOLS, &command) {
            if tables::contains(DISPLAY_LIMIT_SYMBOLS, &command) {
                return self.parse_operator(symbol, LowerStyle::Script, true, false);
            }
            return if command == "cdot"
                || command == "times"
                || tables::contains(RELATION_COMMANDS, &command)
            {
                format!(" {symbol} ")
            } else {
                symbol.to_string()
            };
        }
        if tables::contains(NAMED_OPERATORS, &command) {
            return format!("{NAMED_OPERATOR_START}{command}{NAMED_OPERATOR_END}");
        }
        if tables::contains(SIZE_COMMANDS, &command) {
            return String::new();
        }
        if matches!(command.as_str(), "left" | "middle" | "right") {
            if self.peek() == Some('.') {
                self.position += 1;
            }
            return String::new();
        }
        if matches!(command.as_str(), "frac" | "dfrac" | "tfrac") {
            let should_stack = self.display && self.stack_fractions && command != "tfrac";
            let numerator = self.parse_required_argument(!should_stack);
            let denominator = self.parse_required_argument(!should_stack);
            if should_stack {
                let index = self.layout_nodes.len();
                self.layout_nodes.push(LayoutNode::Fraction(FractionNode {
                    numerator: normalize_output(&numerator),
                    denominator: normalize_output(&denominator),
                }));
                return format!("{LAYOUT_MARKER_START}{index}{LAYOUT_MARKER_END}");
            }
            return format_fraction(&numerator, &denominator);
        }
        if command == "sqrt" {
            let degree = self
                .parse_optional_argument()
                .map(|value| js_trim(&value).to_string());
            let value = self.parse_required_argument(true);
            match degree.as_deref() {
                None | Some("2") => return format_root(&value, "√"),
                Some("3") => return format_root(&value, "∛"),
                Some("4") => return format_root(&value, "∜"),
                Some(other) => {
                    return format!(
                        "{}{}",
                        format_script(other, ScriptKind::Sup),
                        format_root(&value, "√")
                    );
                }
            }
        }
        if matches!(command.as_str(), "boxed" | "fbox") {
            return format!("[{}]", js_trim(&self.parse_required_argument(true)));
        }
        if matches!(command.as_str(), "binom" | "dbinom" | "tbinom") {
            let numerator = self.parse_required_argument(true);
            let denominator = self.parse_required_argument(true);
            return format!("({numerator} choose {denominator})");
        }
        if let Some(accent) = tables::lookup(ACCENTS, &command) {
            let value = self.parse_required_argument(true);
            return if value.chars().count() == 1 {
                format!("{value}{accent}")
            } else {
                format!("{command}({value})")
            };
        }
        if command == "mathbb" {
            let value = self.parse_required_argument(true);
            return value
                .chars()
                .map(|character| {
                    let mut buffer = [0u8; 4];
                    match tables::lookup(BLACKBOARD, character.encode_utf8(&mut buffer)) {
                        Some(mapped) => mapped.to_string(),
                        None => character.to_string(),
                    }
                })
                .collect::<String>();
        }
        if command == "operatorname" {
            let starred = self.peek() == Some('*');
            if starred {
                self.position += 1;
            }
            let operator =
                js_trim(&normalize_output(&self.parse_required_argument(true))).to_string();
            return self.parse_operator(&operator, LowerStyle::Bracket, starred, true);
        }
        if matches!(command.as_str(), "mod" | "bmod") {
            return " mod ".to_string();
        }
        if matches!(command.as_str(), "pmod" | "pod") {
            let value = js_trim(&self.parse_required_argument(true)).to_string();
            return if command == "pmod" {
                format!(" (mod {value})")
            } else {
                format!(" ({value})")
            };
        }
        if matches!(command.as_str(), "overset" | "stackrel") {
            let upper = self.parse_required_argument(true);
            let value = js_trim(&self.parse_required_argument(true)).to_string();
            return format!("{value}{}", format_script(&upper, ScriptKind::Sup));
        }
        if command == "underset" {
            let lower = self.parse_required_argument(true);
            let value = js_trim(&self.parse_required_argument(true)).to_string();
            return format!("{value}{}", format_script(&lower, ScriptKind::Sub));
        }
        if tables::contains(PLAIN_WRAPPERS, &command) {
            let value = self.parse_required_argument(true);
            return if command.starts_with("text") || command == "mbox" {
                value
            } else {
                js_trim(&value).to_string()
            };
        }
        if command == "begin" {
            return self.parse_environment();
        }
        if command == "end" {
            self.supported = false;
            return String::new();
        }

        self.supported = false;
        format!("\\{command}")
    }

    fn parse_operator(
        &mut self,
        operator: &str,
        inline_lower_style: LowerStyle,
        display_limits: bool,
        spaced: bool,
    ) -> String {
        let mut use_display_limits = display_limits;

        // `^\\(limits|nolimits)(?![A-Za-z])`: the negative lookahead is a check on the character
        // after the word, so a plain word scan plus one character decides the match.
        let mut modifier_position = self.position;
        while matches!(self.source.get(modifier_position), Some(' ' | '\t')) {
            modifier_position += 1;
        }
        if matches!(self.source.get(modifier_position), Some('\\')) {
            let word_start = modifier_position + 1;
            let mut word_end = word_start;
            while self
                .source
                .get(word_end)
                .is_some_and(|ch| ch.is_ascii_alphabetic())
            {
                word_end += 1;
            }
            let word = self.slice(word_start, word_end);
            if matches!(word.as_str(), "limits" | "nolimits") {
                use_display_limits = word == "limits";
                self.position = word_end;
            }
        }

        let mut lower: Option<String> = None;
        let mut upper: Option<String> = None;
        loop {
            let mut script_position = self.position;
            while matches!(self.source.get(script_position), Some(' ' | '\t')) {
                script_position += 1;
            }
            let Some(kind) = self.source.get(script_position).copied() else {
                break;
            };
            if kind != '_' && kind != '^' {
                break;
            }
            self.position = script_position + 1;
            let value = normalize_output(&self.parse_required_argument(false)).replace(' ', "");
            if kind == '_' {
                if lower.is_some() {
                    self.supported = false;
                }
                lower = Some(value);
            } else {
                if upper.is_some() {
                    self.supported = false;
                }
                upper = Some(value);
            }
        }

        if self.display && use_display_limits && (lower.is_some() || upper.is_some()) {
            let index = self.layout_nodes.len();
            self.layout_nodes.push(LayoutNode::Operator(OperatorNode {
                operator: operator.to_string(),
                lower,
                upper,
            }));
            return format!("{LAYOUT_MARKER_START}{index}{LAYOUT_MARKER_END}");
        }

        let mut rendered = operator.to_string();
        if let Some(lower) = &lower {
            rendered.push_str(&match inline_lower_style {
                LowerStyle::Bracket => format!("[{lower}]"),
                LowerStyle::Script => format_script(lower, ScriptKind::Sub),
            });
        }
        if let Some(upper) = &upper {
            rendered.push_str(&format_script(upper, ScriptKind::Sup));
        }
        if spaced {
            format!(" {rendered} ")
        } else {
            rendered
        }
    }

    fn parse_required_argument(&mut self, stack_fractions: bool) -> String {
        let previous = self.stack_fractions;
        self.stack_fractions = previous && stack_fractions;
        let value = self.parse_required_argument_value();
        self.stack_fractions = previous;
        value
    }

    fn parse_required_argument_value(&mut self) -> String {
        self.skip_whitespace();
        let Some(character) = self.peek() else {
            self.supported = false;
            return String::new();
        };
        if character == '{' {
            self.position += 1;
            return self.parse_sequence(Some('}'));
        }
        if character == '\\' {
            return self.parse_command();
        }
        self.position += 1;
        character.to_string()
    }

    fn parse_optional_argument(&mut self) -> Option<String> {
        self.skip_spaces_and_tabs();
        if self.peek() != Some('[') {
            return None;
        }
        let mut end = self.position + 1;
        while end < self.source.len() && self.source[end] != ']' {
            end += 1;
        }
        if end >= self.source.len() {
            self.supported = false;
            return None;
        }
        let value = self.slice(self.position + 1, end);
        self.position = end + 1;
        Some(self.render_nested(&value, true))
    }

    fn read_raw_group(&mut self) -> Option<String> {
        self.skip_spaces_and_tabs();
        if self.peek() != Some('{') {
            self.supported = false;
            return None;
        }
        self.position += 1;
        let start = self.position;
        let mut depth = 1;
        while self.position < self.source.len() {
            let character = self.source[self.position];
            if character == '\\' {
                self.position += 2;
                continue;
            }
            if character == '{' {
                depth += 1;
            }
            if character == '}' {
                depth -= 1;
            }
            if depth == 0 {
                let value = self.slice(start, self.position);
                self.position += 1;
                return Some(value);
            }
            self.position += 1;
        }
        self.supported = false;
        None
    }

    fn parse_environment(&mut self) -> String {
        let Some(environment) = self.read_raw_group() else {
            return String::new();
        };
        let end_marker: Vec<char> = format!("\\end{{{environment}}}").chars().collect();
        let Some(end) = find_substring(&self.source, &end_marker, self.position) else {
            self.supported = false;
            return String::new();
        };
        let body = self.slice(self.position, end);
        self.position = end + end_marker.len();

        if matches!(
            environment.as_str(),
            "equation" | "equation*" | "displaymath"
        ) {
            let rendered = self.render_nested(&body, true);
            return js_trim(&rendered).to_string();
        }

        if matches!(
            environment.as_str(),
            "aligned"
                | "align"
                | "align*"
                | "alignedat"
                | "alignat"
                | "alignat*"
                | "gather"
                | "gathered"
                | "multline"
                | "multline*"
                | "split"
        ) {
            let aligned_at = matches!(environment.as_str(), "alignedat" | "alignat" | "alignat*");
            let aligned_body = if aligned_at {
                strip_leading_group(&body)
            } else {
                body.clone()
            };
            let rows: Vec<String> = split_environment_rows(&aligned_body)
                .into_iter()
                .map(|row| {
                    let cells: Vec<&str> = row.split('&').collect();
                    let source = if aligned_at {
                        let count = cells.len().div_ceil(2);
                        (0..count)
                            .map(|index| {
                                let start = index * 2;
                                let end = (start + 2).min(cells.len());
                                cells[start..end].join("")
                            })
                            .collect::<Vec<_>>()
                            .join(" ")
                    } else {
                        cells.join("")
                    };
                    js_trim(&self.render_nested(&source, true)).to_string()
                })
                .filter(|row| !row.is_empty())
                .collect();
            return rows.join("\n");
        }

        if matches!(environment.as_str(), "cases" | "cases*") {
            return self.render_cases(&body);
        }

        if matches!(
            environment.as_str(),
            "array"
                | "matrix"
                | "smallmatrix"
                | "pmatrix"
                | "bmatrix"
                | "Bmatrix"
                | "vmatrix"
                | "Vmatrix"
        ) {
            let matrix_body = if environment == "array" {
                strip_leading_group(&body)
            } else {
                body.clone()
            };
            return self.render_matrix(&environment, &matrix_body);
        }

        self.supported = false;
        body
    }

    fn render_cases(&mut self, body: &str) -> String {
        let rows: Vec<Vec<String>> = split_environment_rows(body)
            .into_iter()
            .map(|row| {
                row.split('&')
                    .map(|cell| js_trim(&self.render_nested(cell, false)).to_string())
                    .collect()
            })
            .filter(|row: &Vec<String>| row.iter().any(|cell| !cell.is_empty()))
            .collect();

        let value_of =
            |row: &[String]| strip_trailing_comma(row.first().map_or("", String::as_str));
        let value_width = rows
            .iter()
            .map(|row| visible_width(&value_of(row)))
            .max()
            .unwrap_or(0);

        let contents: Vec<String> = rows
            .iter()
            .map(|row| {
                let value = value_of(row);
                let condition = row.get(1).map_or("", String::as_str);
                if condition.is_empty() {
                    return value;
                }
                let condition_prefix = if starts_with_condition_keyword(condition) {
                    " "
                } else {
                    " if "
                };
                format!(
                    "{}{}{}{}",
                    value,
                    PROTECTED_SPACE
                        .to_string()
                        .repeat(value_width.saturating_sub(visible_width(&value))),
                    condition_prefix,
                    condition
                )
            })
            .collect();

        if contents.len() <= 1 {
            return contents
                .first()
                .map_or_else(String::new, |content| format!("⎧ {content}"));
        }

        let middle = contents.len() / 2;
        let mut visual_rows: Vec<Option<String>> = contents
            .iter()
            .map(|content| Some(content.clone()))
            .collect();
        if contents.len() % 2 == 0 {
            visual_rows.insert(middle, None);
        }
        let lines: Vec<String> = visual_rows
            .iter()
            .enumerate()
            .map(|(index, content)| {
                let delimiter = if index == 0 {
                    "⎧"
                } else if index == visual_rows.len() - 1 {
                    "⎩"
                } else {
                    "⎨"
                };
                match content {
                    None => delimiter.to_string(),
                    Some(content) => format!("{delimiter} {content}"),
                }
            })
            .collect();
        let index = self.layout_nodes.len();
        self.layout_nodes.push(LayoutNode::Matrix(MatrixNode {
            lines,
            baseline: middle,
        }));
        format!("{LAYOUT_MARKER_START}{index}{LAYOUT_MARKER_END}")
    }

    fn render_matrix(&mut self, environment: &str, body: &str) -> String {
        let matrix: Vec<Vec<String>> = split_environment_rows(body)
            .into_iter()
            .map(|row| {
                row.split('&')
                    .map(|cell| js_trim(&self.render_nested(cell, false)).to_string())
                    .collect()
            })
            .filter(|row: &Vec<String>| row.iter().any(|cell| !cell.is_empty()))
            .collect();

        let column_count = matrix.iter().map(Vec::len).max().unwrap_or(0);
        let column_widths: Vec<usize> = (0..column_count)
            .map(|column| {
                matrix
                    .iter()
                    .map(|row| visible_width(row.get(column).map_or("", String::as_str)))
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        let rows: Vec<String> = matrix
            .iter()
            .map(|row| {
                (0..column_count)
                    .map(|column| {
                        let cell = row.get(column).map_or("", String::as_str);
                        let padding = column_widths[column].saturating_sub(visible_width(cell));
                        format!("{cell}{}", PROTECTED_SPACE.to_string().repeat(padding))
                    })
                    .collect::<Vec<_>>()
                    .join(" │ ")
            })
            .collect();

        let lines: Vec<String> = if matches!(environment, "array" | "matrix" | "smallmatrix") {
            rows.clone()
        } else {
            let delimiters: Option<[&str; 6]> = match environment {
                "pmatrix" => Some(["⎛", "⎞", "⎜", "⎟", "⎝", "⎠"]),
                "bmatrix" => Some(["⎡", "⎤", "⎢", "⎥", "⎣", "⎦"]),
                "Bmatrix" => Some(["⎧", "⎫", "⎨", "⎬", "⎩", "⎭"]),
                "vmatrix" => Some(["│", "│", "│", "│", "│", "│"]),
                "Vmatrix" => Some(["║", "║", "║", "║", "║", "║"]),
                _ => None,
            };
            let Some(delimiters) = delimiters else {
                self.supported = false;
                return rows.join("\n");
            };
            rows.iter()
                .enumerate()
                .map(|(index, row)| {
                    let left = if index == 0 {
                        delimiters[0]
                    } else if index == rows.len() - 1 {
                        delimiters[4]
                    } else {
                        delimiters[2]
                    };
                    let right = if index == 0 {
                        delimiters[1]
                    } else if index == rows.len() - 1 {
                        delimiters[5]
                    } else {
                        delimiters[3]
                    };
                    format!("{left} {row} {right}")
                })
                .collect()
        };

        if lines.len() <= 1 {
            return lines.first().cloned().unwrap_or_default();
        }
        let index = self.layout_nodes.len();
        self.layout_nodes
            .push(LayoutNode::Matrix(MatrixNode { lines, baseline: 0 }));
        format!("{LAYOUT_MARKER_START}{index}{LAYOUT_MARKER_END}")
    }

    fn render_nested(&mut self, source: &str, stack_fractions: bool) -> String {
        let display = self.display && stack_fractions;
        let rendered = {
            let mut parser = LatexParser::new(source, &mut *self.layout_nodes, display);
            parser.render()
        };
        match rendered {
            Some(rendered) => rendered,
            None => {
                self.supported = false;
                source.to_string()
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Environment helpers
// ---------------------------------------------------------------------------------------------

fn find_substring(haystack: &[char], needle: &[char], from: usize) -> Option<usize> {
    if needle.is_empty() || from > haystack.len() || haystack.len() < needle.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}

/// `\\\\(?:\[[^\]\n]*\])?` as a split: a row break is two backslashes and an optional `[..]`.
fn split_environment_rows(body: &str) -> Vec<String> {
    let chars: Vec<char> = body.chars().collect();
    let mut rows = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '\\' && chars.get(index + 1) == Some(&'\\') {
            let mut end = index + 2;
            if chars.get(end) == Some(&'[') {
                let mut close = end + 1;
                while close < chars.len() && chars[close] != ']' && chars[close] != '\n' {
                    close += 1;
                }
                if chars.get(close) == Some(&']') {
                    end = close + 1;
                }
            }
            rows.push(chars[start..index].iter().collect());
            start = end;
            index = end;
            continue;
        }
        index += 1;
    }
    rows.push(chars[start..].iter().collect());
    rows
}

/// `^\s*\{[^}]*\}` removed from the front; the optional column spec of `array` and `alignedat`.
fn strip_leading_group(body: &str) -> String {
    let chars: Vec<char> = body.chars().collect();
    let mut start = 0;
    while start < chars.len() && is_js_whitespace(chars[start]) {
        start += 1;
    }
    if chars.get(start) == Some(&'{') {
        let mut close = start + 1;
        while close < chars.len() && chars[close] != '}' {
            close += 1;
        }
        if close < chars.len() {
            return chars[close + 1..].iter().collect();
        }
    }
    body.to_string()
}

/// `,\s*$` removed from the end.
fn strip_trailing_comma(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut end = chars.len();
    while end > 0 && is_js_whitespace(chars[end - 1]) {
        end -= 1;
    }
    if end > 0 && chars[end - 1] == ',' {
        chars[..end - 1].iter().collect()
    } else {
        value.to_string()
    }
}

/// `^(?:if|when|for|otherwise)\b` case-insensitively; `\b` is ASCII word boundary.
fn starts_with_condition_keyword(condition: &str) -> bool {
    ["if", "when", "for", "otherwise"]
        .iter()
        .any(|keyword| starts_with_word(condition, keyword))
}

fn starts_with_word(text: &str, keyword: &str) -> bool {
    let mut chars = text.chars();
    for expected in keyword.chars() {
        match chars.next() {
            Some(actual) if actual.eq_ignore_ascii_case(&expected) => {}
            _ => return false,
        }
    }
    chars.next().is_none_or(|next| !is_ascii_word_char(next))
}
