// The Lark grammar providers use to constrain a model's judgement of the source format.
//
// Kept as its own file because it is a verbatim copy of the original's string: a provider compiles
// it, so any change to the whitespace or the anchors changes what the provider accepts. It only
// fixes the shape of the options line; the options JSON and the code are checked by
// [`crate::source::parse_source`].

/// `CODEMODE_SOURCE_GRAMMAR`, byte for byte.
pub const SOURCE_GRAMMAR: &str = r"
start: options_source | plain_source
options_source: OPTIONS_LINE NEWLINE SOURCE
plain_source: SOURCE

OPTIONS_LINE: /[ \t]*\/\/ @options:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
";
