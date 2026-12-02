// Inline token assembly: marked's `inlineTokens` loop and the tokenizer methods behind it.
//
// The loop works on the source as `char`s so that the index arithmetic marked does on UTF-16 code
// units lines up: every place a length matters is a delimiter run (`*`, `_`, `~`) or one code
// point. A parallel masked source, the same length as the original, hides links, code spans and
// HTML so the emphasis and strikethrough scans cannot see their delimiters, exactly as marked
// builds `maskedSrc`.

use std::iter::repeat_n;

use crate::chars::{is_alphanumeric, is_cjk};
use crate::delimiters::{self, Class, Kind};
use crate::helpers::{collapse_spaces, trim, unescape_punctuation};
use crate::lexer::Lexer;
use crate::options::ExtensionLevel;
use crate::scanners_inline;
use crate::tokens::{
    Br, Codespan, Delimited, Escape, Html, Image, Link, Text, Title, Token, TokenTree,
};

impl Lexer<'_> {
    /// marked's `inlineTokens`: scan one inline run into a fresh list.
    pub(crate) fn inline_tokens(&mut self, src: &str) -> Vec<Token> {
        let mut tokens = Vec::new();
        self.inline_tokens_into(src, &mut tokens);
        tokens
    }

    /// `inlineTokens(src, tokens)`: scan into an existing list, which may already hold tokens (a
    /// loose task item's checkbox is unshifted into it before the scan).
    pub(crate) fn inline_tokens_into(&mut self, src: &str, tokens: &mut Vec<Token>) {
        let chars: Vec<char> = src.chars().collect();
        // The byte offsets and the extension cut are only read when inline extensions are registered,
        // and the mask only decides emphasis, so a source without delimiters skips both passes.
        let offsets = if self.has_inline_extensions() {
            byte_offsets(&chars)
        } else {
            Vec::new()
        };
        let masked = if chars
            .iter()
            .any(|&ch| matches!(ch, '*' | '_' | '~'))
        {
            self.masked_source(&chars)
        } else {
            Vec::new()
        };
        let mut pos = 0;
        let mut prev: Option<char> = None;
        let mut keep_prev = false;
        let mut shortest = usize::MAX;

        while pos < chars.len() {
            let remaining = chars.len() - pos;
            if remaining < shortest {
                shortest = remaining;
            } else {
                break;
            }
            if !keep_prev {
                prev = None;
            }
            keep_prev = false;

            let rest = &chars[pos..];
            let rest_str = if offsets.is_empty() {
                ""
            } else {
                &src[offsets[pos]..]
            };

            // extensions
            if let Some(token) = self.extension_token(rest_str, tokens, ExtensionLevel::Inline) {
                let consumed = token.raw().chars().count().min(rest.len());
                if consumed == 0 {
                    break;
                }
                pos += consumed;
                tokens.push(token);
                continue;
            }

            // escape
            if let Some(len) = scanners_inline::escape(rest) {
                tokens.push(Token::Escape(Escape {
                    raw: collect(rest, len),
                    text: collect(&rest[1..], 1),
                }));
                pos += len;
                continue;
            }

            // tag
            if let Some(len) = scanners_inline::tag(rest) {
                let raw = collect(rest, len);
                self.tag_state(&raw);
                tokens.push(Token::Html(Html {
                    raw: raw.clone(),
                    in_link: Some(self.state.in_link),
                    in_raw_block: Some(self.state.in_raw_block),
                    block: false,
                    pre: None,
                    text: raw,
                }));
                pos += len;
                continue;
            }

            // link
            if let Some(m) = scanners_inline::link(rest)
                && let Some((token, len)) = self.link_token(rest, &m)
            {
                pos += len;
                tokens.push(token);
                continue;
            }

            // reflink, nolink
            if let Some(m) =
                scanners_inline::reflink(rest).or_else(|| scanners_inline::nolink(rest))
            {
                let link_string = collapse_spaces(&collect_range(rest, m.reference));
                let target = self.tree.link(&link_string.to_lowercase()).cloned();
                match target {
                    Some(target) => {
                        pos += m.len;
                        let label = collect_range(rest, m.label);
                        if let Some(token) = self.output_link(
                            is_image(rest),
                            collect(rest, m.len),
                            target.href,
                            target.title,
                            unescape_link_text(&label),
                        ) {
                            tokens.push(token);
                        }
                    }
                    None => {
                        // Not a defined reference: only the first character becomes text, as
                        // `reflink()` returns a one-character text token.
                        pos += 1;
                        let raw = collect(rest, 1);
                        match tokens.last_mut() {
                            Some(Token::Text(last)) => {
                                last.raw.push_str(&raw);
                                last.text.push_str(&raw);
                            }
                            _ => tokens.push(Token::Text(Text {
                                raw: raw.clone(),
                                text: raw,
                                escaped: None,
                                tokens: None,
                                inline_slot: None,
                            })),
                        }
                    }
                }
                continue;
            }

            // em & strong
            if let Some((token, len)) = self.em_strong(rest, &masked, pos, prev) {
                pos += len;
                tokens.push(token);
                continue;
            }

            // code
            if let Some(codespan) = scanners_inline::codespan(rest) {
                let raw = collect(rest, codespan.len);
                let mut text = collect_range(rest, codespan.text).replace('\n', " ");
                let has_non_space = text.bytes().any(|byte| byte != b' ');
                if has_non_space && text.starts_with(' ') && text.ends_with(' ') {
                    text = text[1..text.len() - 1].to_string();
                }
                tokens.push(Token::Codespan(Codespan { raw, text }));
                pos += codespan.len;
                continue;
            }

            // br
            if let Some(len) = scanners_inline::br(rest, self.options.breaks) {
                tokens.push(Token::Br(Br {
                    raw: collect(rest, len),
                }));
                pos += len;
                continue;
            }

            // del (gfm)
            if let Some((token, len)) = self.del(rest, &masked, pos, prev) {
                pos += len;
                tokens.push(token);
                continue;
            }

            // autolink
            if let Some(m) = scanners_inline::autolink(rest) {
                let text = collect_range(rest, m.text);
                let href = if m.is_email {
                    format!("mailto:{text}")
                } else {
                    text.clone()
                };
                tokens.push(Token::Link(Link {
                    raw: collect(rest, m.len),
                    title: Title::Omitted,
                    text: text.clone(),
                    href,
                    tokens: vec![Token::Text(Text {
                        raw: text.clone(),
                        text,
                        escaped: None,
                        tokens: None,
                        inline_slot: None,
                    })],
                }));
                pos += m.len;
                continue;
            }

            // url (gfm, and only outside `<a>`)
            if !self.state.in_link
                && let Some((token, len)) = self.url_token(rest)
            {
                pos += len;
                tokens.push(token);
                continue;
            }

            // text, clipped so it cannot swallow an extension's source
            let cut = if offsets.is_empty() {
                usize::MAX
            } else {
                self.inline_text_cut(src, &offsets, pos)
            };
            let slice = &rest[..cut.saturating_sub(pos).clamp(1, rest.len())];
            if let Some(len) = scanners_inline::text(slice, self.options.breaks) {
                let raw = collect(rest, len);
                // `_` is kept out of prevChar so a run of underscores does not look intraword.
                if !raw.ends_with('_') {
                    prev = raw.chars().last();
                }
                keep_prev = true;
                match tokens.last_mut() {
                    Some(Token::Text(last)) => {
                        last.raw.push_str(&raw);
                        last.text.push_str(&raw);
                    }
                    _ => tokens.push(Token::Text(Text {
                        raw: raw.clone(),
                        text: raw,
                        escaped: Some(self.state.in_raw_block),
                        tokens: None,
                        inline_slot: None,
                    })),
                }
                pos += len;
                continue;
            }

            break;
        }
    }

    /// `tag`'s state transitions: `<a>` opens a link, `<pre>`/`<code>`/`<kbd>`/`<script>` opens a
    /// raw block, and their closing tags close them.
    fn tag_state(&mut self, raw: &str) {
        if !self.state.in_link && starts_with_ignore_case(raw, "<a ") {
            self.state.in_link = true;
        } else if self.state.in_link && starts_with_ignore_case(raw, "</a>") {
            self.state.in_link = false;
        }
        if !self.state.in_raw_block && matches_raw_block_start(raw) {
            self.state.in_raw_block = true;
        } else if self.state.in_raw_block && matches_raw_block_end(raw) {
            self.state.in_raw_block = false;
        }
    }

    /// `link`: build the token, or `None` when the capture post-processing rejects it.
    fn link_token(&mut self, src: &[char], m: &scanners_inline::Link) -> Option<(Token, usize)> {
        let mut len = m.len;
        let mut href = collect_range(src, m.href);
        let mut title = m
            .title
            .map(|span| unescape_punctuation(&collect_range(src, span)));
        let trimmed_url = trim(&href).to_string();
        if trimmed_url.starts_with('<') {
            // CommonMark requires matching angle brackets, and the closing one cannot be escaped.
            if !trimmed_url.ends_with('>') {
                return None;
            }
            let rtrim_slash =
                crate::helpers::rtrim(&trimmed_url[..trimmed_url.len() - 1], '\\', false);
            if (trimmed_url.chars().count() - rtrim_slash.chars().count()) % 2 == 0 {
                return None;
            }
        } else {
            let chars: Vec<char> = href.chars().collect();
            let last_paren = find_closing_paren(&chars);
            if last_paren == -2 {
                return None;
            }
            if last_paren > -1 {
                let start = if src.first() == Some(&'!') { 5 } else { 4 };
                let label_len = m.label.1 - m.label.0;
                len = start + label_len + last_paren as usize;
                href = collect(&chars, last_paren as usize);
                title = None;
            }
        }
        let href = trim(&href);
        let href = if href.starts_with('<') {
            &href[1..href.len() - 1]
        } else {
            href
        };
        let token = self.output_link(
            is_image(src),
            collect(src, len),
            unescape_punctuation(href),
            title,
            unescape_link_text(&collect_range(src, m.label)),
        )?;
        Some((token, len))
    }

    /// `url`: the GFM bare-URL rule, with the TUI's override applied.
    fn url_token(&mut self, src: &[char]) -> Option<(Token, usize)> {
        let token = self.bare_url(src)?;
        if !self.overrides.stop_urls_at_cjk_punctuation {
            return Some(token);
        }
        // The TUI re-scans only up to the first character matching `cjkPunctuationRegex`.
        let Some(index) = token.0.raw().chars().position(crate::chars::ends_bare_url) else {
            return Some(token);
        };
        self.bare_url(&src[..index])
    }

    /// `url` without the override.
    fn bare_url(&mut self, src: &[char]) -> Option<(Token, usize)> {
        let m = scanners_inline::url(src)?;
        let mut text = collect(src, m.len);
        if !m.is_email {
            // `_backpedal`, applied until it stops changing.
            let mut chars: Vec<char> = text.chars().collect();
            loop {
                let (start, end) = scanners_inline::backpedal(&chars);
                if start == 0 && end == chars.len() {
                    break;
                }
                chars = chars[start..end].to_vec();
            }
            text = chars.iter().collect();
        }
        let href = if m.is_email {
            format!("mailto:{text}")
        } else if m.is_www {
            format!("http://{text}")
        } else {
            text.clone()
        };
        let token = Token::Link(Link {
            raw: text.clone(),
            title: Title::Omitted,
            text: text.clone(),
            href,
            tokens: vec![Token::Text(Text {
                raw: text.clone(),
                text,
                escaped: None,
                tokens: None,
                inline_slot: None,
            })],
        });
        // The backpedal trims the match, and marked advances by `token.raw.length`, not by the
        // length the regex found.
        let consumed = token.raw().chars().count();
        Some((token, consumed))
    }

    /// `outputLink`: the `inLink` bookkeeping around an inline scan of the link text.
    fn output_link(
        &mut self,
        is_image: bool,
        raw: String,
        href: String,
        title: Option<String>,
        text: String,
    ) -> Option<Token> {
        // `const title = link.title || null`: a link in this form always writes the key.
        let title = match title.filter(|title| !title.is_empty()) {
            Some(title) => Title::Text(title),
            None => Title::Null,
        };
        let outer_link_emitted = self.state.link_emitted;
        let outer_in_raw_block = self.state.in_raw_block;
        self.state.in_link = true;
        self.state.link_emitted = false;
        let tokens = self.inline_tokens(&text);
        let text_has_link = self.state.link_emitted;
        self.state.link_emitted = outer_link_emitted;
        self.state.in_link = false;

        if !is_image {
            // CommonMark: links may not contain other links, at any nesting level. Images are
            // exempt because their text is flattened into an alt attribute.
            if text_has_link {
                self.state.in_raw_block = outer_in_raw_block;
                return None;
            }
            self.state.link_emitted = true;
        }

        Some(if is_image {
            Token::Image(Image {
                raw,
                title,
                text,
                href,
                tokens,
            })
        } else {
            Token::Link(Link {
                raw,
                title,
                text,
                href,
                tokens,
            })
        })
    }

    /// `emStrong`: emphasis and strong emphasis, from the base rule or the CJK plugin's.
    fn em_strong(
        &mut self,
        src: &[char],
        masked: &[char],
        pos: usize,
        prev: Option<char>,
    ) -> Option<(Token, usize)> {
        let class = if self.options.gfm {
            Class::Gfm
        } else {
            Class::Marked
        };
        let delim = delimiters::l_delim(src, class)?;
        if delim.group == 0 {
            return None;
        }
        if delim.underscore_word_char() && prev.is_some_and(is_alphanumeric) {
            return None;
        }
        let next_char = delim.punctuation();
        let cjk = self.overrides.cjk_em_strong;
        let opens = next_char.is_none()
            || prev.is_none()
            || delimiters::is_inline_punctuation(prev.expect("checked above"))
            || (cjk
                && (prev.is_some_and(delimiters::is_prev_char_cjk)
                    || next_char.is_some_and(is_cjk)));
        if !opens {
            return None;
        }

        let l_len = delim.len - 1;
        let delimiter = src[0];
        let kind = if delimiter == '*' {
            Kind::Ast
        } else {
            Kind::Und
        };
        let mid_run = prev == Some(delimiter);
        let tail = &masked[pos + l_len..];
        let mut delim_total = l_len as isize;
        let mut mid_delim_total = 0isize;
        let mut from = 0;

        while let Some(run) = delimiters::find_right_delim(tail, from, kind, cjk) {
            from = run.index + run.len;
            if run.group == 0 {
                continue;
            }
            let r_len = run.run as isize;
            if cjk {
                let adjacent = delimiters::is_cjk_adjacent(&run, tail);
                let is_left_only = run.group == 3 || run.group == 4;
                let is_both = run.group == 5 || run.group == 6;
                if is_left_only && !adjacent {
                    delim_total += r_len;
                    continue;
                }
                if is_both || adjacent {
                    // CommonMark emphasis rules 9-10.
                    if l_len % 3 != 0 && (l_len as isize + r_len) % 3 == 0 {
                        mid_delim_total += r_len;
                        continue;
                    }
                    if mid_run && is_both {
                        break;
                    }
                }
            } else {
                if run.group == 3 || run.group == 4 {
                    delim_total += r_len;
                    continue;
                }
                if run.group == 5 || run.group == 6 {
                    if l_len % 3 != 0 && (l_len as isize + r_len) % 3 == 0 {
                        mid_delim_total += r_len;
                        continue;
                    }
                    if mid_run {
                        break;
                    }
                }
            }

            delim_total -= r_len;
            if delim_total > 0 {
                continue;
            }

            // Remove the extra delimiters: `*a***` becomes `*a*`.
            let r_len = r_len.min(r_len + delim_total + mid_delim_total) as usize;
            let raw_len = l_len + run.index + 1 + r_len;
            return Some(if l_len.min(r_len) % 2 == 1 {
                let text = collect(src, l_len + 1).chars().skip(1).collect::<String>();
                let _ = text;
                let raw = collect(src, raw_len);
                let inner: String = src[1..raw_len - 1].iter().collect();
                (
                    Token::Em(Delimited {
                        raw,
                        text: inner.clone(),
                        tokens: self.inline_tokens(&inner),
                    }),
                    raw_len,
                )
            } else {
                let raw = collect(src, raw_len);
                let inner: String = src[2..raw_len - 2].iter().collect();
                (
                    Token::Strong(Delimited {
                        raw,
                        text: inner.clone(),
                        tokens: self.inline_tokens(&inner),
                    }),
                    raw_len,
                )
            });
        }
        None
    }

    /// `del`: GFM strikethrough, or the TUI's strict strikethrough regex.
    fn del(
        &mut self,
        src: &[char],
        masked: &[char],
        pos: usize,
        prev: Option<char>,
    ) -> Option<(Token, usize)> {
        if self.overrides.strict_del {
            let m = scanners_inline::strict_del(src)?;
            let inner = collect_range(src, m.text);
            return Some((
                Token::Del(Delimited {
                    raw: collect(src, m.len),
                    text: inner.clone(),
                    tokens: self.inline_tokens(&inner),
                }),
                m.len,
            ));
        }

        let delim = delimiters::del_l_delim(src, Class::Marked)?;
        let next_char = if delim.group == 1 { delim.ch } else { None };
        let l_len = delim.len - 1;
        let opens = next_char.is_none()
            || prev.is_none()
            || delimiters::is_inline_punctuation(prev.expect("checked above"));
        if !opens {
            return None;
        }

        let tail = &masked[pos + l_len..];
        let mut delim_total = l_len as isize;
        let mut from = 0;
        while let Some(run) = delimiters::find_right_delim(tail, from, Kind::Del, false) {
            from = run.index + run.len;
            if run.group == 0 {
                continue;
            }
            let r_len = run.run as isize;
            if r_len != l_len as isize {
                continue;
            }
            if run.group == 3 || run.group == 4 {
                delim_total += r_len;
                continue;
            }
            delim_total -= r_len;
            if delim_total > 0 {
                continue;
            }
            let r_len = r_len.min(r_len + delim_total) as usize;
            let raw_len = l_len + run.index + 1 + r_len;
            let inner: String = src[l_len..raw_len - l_len].iter().collect();
            return Some((
                Token::Del(Delimited {
                    raw: collect(src, raw_len),
                    text: inner.clone(),
                    tokens: self.inline_tokens(&inner),
                }),
                raw_len,
            ));
        }
        None
    }

    /// How far the inline text rule may look, as an absolute character index: marked clips it at
    /// the next extension start.
    fn inline_text_cut(&self, src: &str, offsets: &[usize], pos: usize) -> usize {
        let bytes = &src[offsets[pos]..];
        let Some(cut) = self.extension_start(bytes, ExtensionLevel::Inline) else {
            return usize::MAX;
        };
        pos + bytes[..cut.min(bytes.len())].chars().count()
    }

    /// `maskedSrc`: the source with links, code spans and HTML hidden and escaped punctuation
    /// replaced, so the emphasis scans only see the delimiters that can act.
    fn masked_source(&self, src: &[char]) -> Vec<char> {
        let mut masked = src.to_vec();
        if !self.tree.links.is_empty() && src.contains(&'[') {
            // `reflinkSearch` puts `^` on both alternatives, so only a match at index 0 counts.
            if let Some(end) = reflink_search_at(&masked) {
                let m: Vec<char> = masked[..end].to_vec();
                let replacement = mask_one_reflink(&m, &self.tree);
                masked.splice(..end, replacement);
            }
        }
        mask_any_punctuation(&mut masked);
        mask_block_skip(&mut masked);
        masked
    }
}

/// The byte offset of every character in `chars`, plus one past the end.
fn byte_offsets(chars: &[char]) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(chars.len() + 1);
    let mut offset = 0;
    for ch in chars {
        offsets.push(offset);
        offset += ch.len_utf8();
    }
    offsets.push(offset);
    offsets
}

/// The first `len` characters of `src`.
fn collect(src: &[char], len: usize) -> String {
    src[..len.min(src.len())].iter().collect()
}

/// The characters in `span`.
fn collect_range(src: &[char], span: (usize, usize)) -> String {
    src[span.0.min(src.len())..span.1.min(src.len())]
        .iter()
        .collect()
}

/// Whether a link match is an image: `cap[0].charAt(0) === '!'`.
fn is_image(src: &[char]) -> bool {
    src.first() == Some(&'!')
}

/// `outputLinkReplace = /\\([\[\]])/g` → `'$1'`.
fn unescape_link_text(text: &str) -> String {
    text.replace("\\[", "[").replace("\\]", "]")
}

/// `findClosingBracket(href, '()')` over characters: `-1` balanced, `-2` more opened than closed,
/// else the index of the bracket that closes past zero.
fn find_closing_paren(chars: &[char]) -> isize {
    if !chars.contains(&')') {
        return -1;
    }
    let mut level = 0isize;
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '\\' => index += 2,
            '(' => {
                level += 1;
                index += 1;
            }
            ')' => {
                level -= 1;
                if level < 0 {
                    return index as isize;
                }
                index += 1;
            }
            _ => index += 1,
        }
    }
    if level > 0 { -2 } else { -1 }
}

/// `^<a ` ignoring case.
fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.len() >= prefix.len()
        && text.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// `other.startPreScriptTag = /^<(pre|code|kbd|script)(\s|>)/i`.
fn matches_raw_block_start(raw: &str) -> bool {
    let Some(after) = raw.strip_prefix('<') else {
        return false;
    };
    for tag in ["pre", "code", "kbd", "script"] {
        if after.len() >= tag.len()
            && after.as_bytes()[..tag.len()].eq_ignore_ascii_case(tag.as_bytes())
        {
            let rest = &after[tag.len()..];
            if rest.starts_with('>') || rest.chars().next().is_some_and(crate::chars::is_space) {
                return true;
            }
        }
    }
    false
}

/// `other.endPreScriptTag = /^<\/(pre|code|kbd|script)(\s|>)/i`.
fn matches_raw_block_end(raw: &str) -> bool {
    let Some(after) = raw.strip_prefix("</") else {
        return false;
    };
    for tag in ["pre", "code", "kbd", "script"] {
        if after.len() >= tag.len()
            && after.as_bytes()[..tag.len()].eq_ignore_ascii_case(tag.as_bytes())
        {
            let rest = &after[tag.len()..];
            if rest.starts_with('>') || rest.chars().next().is_some_and(crate::chars::is_space) {
                return true;
            }
        }
    }
    false
}

/// The `reflinkSearch` match at index 0: `reflink|nolink(?!\()`.
fn reflink_search_at(src: &[char]) -> Option<usize> {
    if let Some(m) = scanners_inline::reflink(src) {
        return Some(m.len);
    }
    let m = scanners_inline::nolink(src)?;
    if src.get(m.len) == Some(&'(') {
        return None;
    }
    Some(m.len)
}

/// `maskReflink`: replace a reference link with same-length filler so its text cannot act as
/// emphasis delimiters.
fn mask_one_reflink(m: &[char], tree: &TokenTree) -> Vec<char> {
    let Some(ref_start) = m.iter().rposition(|&ch| ch == '[') else {
        return m.to_vec();
    };
    if m.len() < 2 || ref_start + 1 > m.len() - 1 {
        return m.to_vec();
    }
    let tag: String = m[ref_start + 1..m.len() - 1].iter().collect();
    if tree.link(&tag).is_none() {
        return m.to_vec();
    }
    if ref_start > 1 && m[0] != '!' {
        let text = &m[1..ref_start - 1];
        if link_in_text(text, tree) {
            // The candidate holds a link, so it never becomes one; mask the links inside it.
            let mut out = vec!['['];
            out.extend(mask_reflinks_in(text, tree));
            out.push(']');
            out.push('[');
            out.extend(repeat_n('a', m.len() - ref_start - 2));
            out.push(']');
            return out;
        }
    }
    let mut out = vec!['['];
    out.extend(repeat_n('a', m.len().saturating_sub(2)));
    out.push(']');
    out
}

/// `text.replace(reflinkSearch, maskReflink)`, which can only rewrite a match at index 0.
fn mask_reflinks_in(text: &[char], tree: &TokenTree) -> Vec<char> {
    match reflink_search_at(text) {
        Some(end) => {
            let mut out = mask_one_reflink(&text[..end], tree);
            out.extend_from_slice(&text[end..]);
            out
        }
        None => text.to_vec(),
    }
}

/// `linkInText`: whether a link's text already holds a link (images do not count).
fn link_in_text(text: &[char], tree: &TokenTree) -> bool {
    if !text.contains(&'[') {
        return false;
    }
    let mut index = 0;
    while index < text.len() {
        let Some(len) = block_skip_at(text, index) else {
            index += 1;
            continue;
        };
        let before_is_bang = index > 0 && text[index - 1] == '!';
        if !before_is_bang && scanners_inline::link(&text[index..index + len]).is_some() {
            return true;
        }
        index += len.max(1);
    }
    if let Some(end) = reflink_search_at(text) {
        let m = &text[..end];
        let ref_start = m.iter().rposition(|&ch| ch == '[').unwrap_or(0);
        if m[0] != '!' {
            let tag: String = m[ref_start + 1..m.len() - 1].iter().collect();
            if tree.link(&tag).is_some() {
                let holds_link = ref_start > 1 && link_in_text(&m[1..ref_start - 1], tree);
                if !holds_link {
                    return true;
                }
            }
        }
    }
    false
}

/// `anyPunctuation`: `\\([\p{P}\p{S}])` replaced by `+` characters of the same length.
fn mask_any_punctuation(src: &mut [char]) {
    let mut index = 0;
    while index + 1 < src.len() {
        if src[index] == '\\' && crate::chars::is_punct_or_symbol(src[index + 1]) {
            src[index] = '+';
            src[index + 1] = '+';
            index += 2;
        } else {
            index += 1;
        }
    }
}

/// `blockSkip = /link|precode-code|html/g`, masked by `'[' + 'a'.repeat(len - 2) + ']'`.
fn mask_block_skip(src: &mut Vec<char>) {
    let mut out = Vec::with_capacity(src.len());
    let mut index = 0;
    while index < src.len() {
        match block_skip_at(src, index) {
            Some(len) if len >= 2 => {
                out.push('[');
                out.extend(repeat_n('a', len - 2));
                out.push(']');
                index += len;
            }
            _ => {
                out.push(src[index]);
                index += 1;
            }
        }
    }
    *src = out;
}

/// `blockSkip` at `index`: `link|precode-code|html`.
fn block_skip_at(src: &[char], index: usize) -> Option<usize> {
    if let Some(len) = block_skip_link(src, index) {
        return Some(len);
    }
    // The lookbehind `(?<!`)` means a code span never starts in the middle of a backtick run.
    if (index == 0 || src[index - 1] != '`')
        && let Some(len) = block_skip_code(src, index)
    {
        return Some(len);
    }
    if src.get(index) == Some(&'<') && src.get(index + 1) != Some(&' ') {
        let mut scan = index + 1;
        while scan < src.len() && src[scan] != '>' && src[scan] != '<' {
            scan += 1;
        }
        if src.get(scan) == Some(&'>') {
            return Some(scan + 1 - index);
        }
    }
    None
}

/// `(?<!`)()` `(?<b>`+)[^`]+\k<b>(?!`)`: a code span with balanced backtick runs.
fn block_skip_code(src: &[char], index: usize) -> Option<usize> {
    let run = tick_run(src, index);
    if run == 0 {
        return None;
    }
    let mut scan = index + run;
    let content_start = scan;
    while scan < src.len() && src[scan] != '`' {
        scan += 1;
    }
    if scan == content_start {
        return None;
    }
    if tick_run(src, scan) != run || src.get(scan + run) == Some(&'`') {
        return None;
    }
    Some(scan + run - index)
}

/// `\[(?:[^\[\]`]|`+[^`]+`+(?!`))*?\]\((?:\\[\s\S]|[^\\()]|\((?:\\[\s\S]|[^\\()])*\))*\)`.
fn block_skip_link(src: &[char], index: usize) -> Option<usize> {
    if src.get(index) != Some(&'[') {
        return None;
    }
    let mut scan = index + 1;
    loop {
        match src.get(scan) {
            None => return None,
            Some('[') | Some(']') => break,
            Some('`') => {
                let run = tick_run(src, scan);
                let mut content = scan + run;
                while content < src.len() && src[content] != '`' {
                    content += 1;
                }
                if content == scan + run
                    || tick_run(src, content) != run
                    || src.get(content + run) == Some(&'`')
                {
                    return None;
                }
                scan = content + run;
            }
            Some(_) => scan += 1,
        }
    }
    if src.get(scan) != Some(&']') || src.get(scan + 1) != Some(&'(') {
        return None;
    }
    scan += 2;
    loop {
        match src.get(scan) {
            None => return None,
            Some('\\') => {
                if scan + 1 >= src.len() {
                    return None;
                }
                scan += 2;
            }
            Some('(') => {
                let mut group = scan + 1;
                loop {
                    match src.get(group) {
                        None => return None,
                        Some('\\') => {
                            if group + 1 >= src.len() {
                                return None;
                            }
                            group += 2;
                        }
                        Some(')') => {
                            group += 1;
                            break;
                        }
                        Some('(') => return None,
                        Some(_) => group += 1,
                    }
                }
                scan = group;
            }
            Some(')') => return Some(scan + 1 - index),
            Some(_) => scan += 1,
        }
    }
}

/// The number of backticks starting at `index`.
fn tick_run(src: &[char], index: usize) -> usize {
    let mut run = 0;
    while src.get(index + run) == Some(&'`') {
        run += 1;
    }
    run
}
