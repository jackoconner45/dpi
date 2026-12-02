// `node:util` `stripVTControlCharacters`, used by `Connection`'s stderr handling.
//
// Removes ANSI escape sequences (CSI `\x1b[...`, OSC `\x1b]...` terminated by BEL or `\x1b\\`, and other `\x1b`
// two-byte / `C1` CSI `\x9b` sequences) while keeping ordinary text. Matching Node's `ANSI_REGEX`.

/// Remove terminal escape sequences from `text`.
pub fn strip_vt_control_characters(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\u{1b}' || c == '\u{9b}' {
            i = skip_escape(&chars, i + 1, c == '\u{9b}');
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// After `\x1b` (or `\x9b` for C1 CSI), skip the rest of the sequence; returns index after it.
fn skip_escape(chars: &[char], i: usize, c1_csi: bool) -> usize {
    if c1_csi {
        // C1 CSI: `\x9b params final`
        return skip_csi(chars, i);
    }
    if i >= chars.len() {
        return i;
    }
    match chars[i] {
        // CSI: `\x1b[ ... final-byte`
        '[' => skip_csi(chars, i + 1),
        // OSC: `\x1b] ... BEL` or `\x1b] ... \x1b\\`
        ']' => skip_osc(chars, i + 1),
        // DCS/SOS/PM/APC strings terminated by `\x1b\\`
        'P' | 'X' | '^' | '_' => skip_st(chars, i + 1),
        // other `\x1b X` two-byte sequences
        _ => i + 1,
    }
}

fn skip_csi(chars: &[char], mut i: usize) -> usize {
    // intermediate `?`, `#`, `(`, etc. and parameter bytes 0x30-0x3F; final 0x40-0x7E
    while i < chars.len() {
        let c = chars[i];
        if ('\u{40}'..='\u{7e}').contains(&c) {
            return i + 1;
        }
        i += 1;
    }
    i
}

fn skip_osc(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() {
        if chars[i] == '\u{7}' {
            return i + 1;
        }
        if chars[i] == '\u{1b}' && i + 1 < chars.len() && chars[i + 1] == '\\' {
            return i + 2;
        }
        i += 1;
    }
    i
}

fn skip_st(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() {
        if chars[i] == '\u{1b}' && i + 1 < chars.len() && chars[i + 1] == '\\' {
            return i + 2;
        }
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_csi() {
        assert_eq!(strip_vt_control_characters("\u{1b}[31mred\u{1b}[0m"), "red");
        assert_eq!(strip_vt_control_characters("a\u{1b}[2Kb"), "ab");
    }

    #[test]
    fn keeps_text() {
        assert_eq!(strip_vt_control_characters("plain"), "plain");
    }
}
