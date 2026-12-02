// NFC normalization, with the tables V8 itself produced (`tools/gen-schema-nfc-tables.mjs`).

use std::collections::HashMap;
use std::sync::OnceLock;

use super::nfc_tables::{COMBINING_RANKS, COMPOSITIONS, DECOMPOSITIONS};

const HANGUL_S_BASE: u32 = 0xac00;
const HANGUL_L_BASE: u32 = 0x1100;
const HANGUL_V_BASE: u32 = 0x1161;
const HANGUL_T_BASE: u32 = 0x11a7;
const HANGUL_L_COUNT: u32 = 19;
const HANGUL_V_COUNT: u32 = 21;
const HANGUL_T_COUNT: u32 = 28;
const HANGUL_N_COUNT: u32 = HANGUL_V_COUNT * HANGUL_T_COUNT;
const HANGUL_S_COUNT: u32 = HANGUL_L_COUNT * HANGUL_N_COUNT;

/// `String.prototype.normalize("NFC")`.
///
/// Canonical decomposition, then canonical ordering of each combining sequence, then canonical
/// composition. Hangul syllables are handled algorithmically, as the standard requires; everything else
/// comes from the tables measured from V8.
pub fn nfc(text: &str) -> String {
    let decomposed = decompose(text);
    let ordered = reorder(&decomposed);
    compose(&ordered)
}

/// `String.prototype.normalize("NFD")`, used to measure decomposition and by the tables' tests.
pub fn nfd(text: &str) -> String {
    let decomposed = decompose(text);
    let ordered = reorder(&decomposed);
    ordered
        .into_iter()
        .map(|cp| char::from_u32(cp).unwrap_or('\u{fffd}'))
        .collect()
}

/// The canonical decomposition, recursively, with Hangul syllables expanded.
fn decompose(text: &str) -> Vec<u32> {
    let mut out = Vec::with_capacity(text.len());
    for character in text.chars() {
        let code_point = character as u32;
        let syllable = code_point.wrapping_sub(HANGUL_S_BASE);
        if syllable < HANGUL_S_COUNT {
            out.push(HANGUL_L_BASE + syllable / HANGUL_N_COUNT);
            out.push(HANGUL_V_BASE + (syllable % HANGUL_N_COUNT) / HANGUL_T_COUNT);
            let trailing = syllable % HANGUL_T_COUNT;
            if trailing != 0 {
                out.push(HANGUL_T_BASE + trailing);
            }
            continue;
        }
        match decomposition(code_point) {
            Some(points) => out.extend_from_slice(points),
            None => out.push(code_point),
        }
    }
    out
}

/// Canonical ordering: a stable sort of each run of nonzero-class marks by class.
fn reorder(points: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(points.len());
    let mut run: Vec<u32> = Vec::new();
    for &code_point in points {
        if combining_rank(code_point) == 0 {
            flush(&mut out, &mut run);
            out.push(code_point);
        } else {
            run.push(code_point);
        }
    }
    flush(&mut out, &mut run);
    out
}

fn flush(out: &mut Vec<u32>, run: &mut Vec<u32>) {
    if run.is_empty() {
        return;
    }
    // Canonical ordering is *stable*: two marks of the same class keep their input order. Sorting
    // by value as well would turn `a`+U+0302+U+0301 into `a`+U+0301+U+0302, which composes to
    // U+00E1 and then blocks U+0302 - `normalize("NFC")` gives U+1EA5, not U+00E1 U+0302.
    run.sort_by_key(|&code_point| combining_rank(code_point));
    out.append(run);
}

/// Canonical composition, including the Hangul algorithm.
fn compose(points: &[u32]) -> String {
    let mut out = String::with_capacity(points.len());
    let mut composed: Vec<u32> = Vec::with_capacity(points.len());
    let mut starter: Option<usize> = None;
    // The class of the last character kept after the starter, so a mark of the same or lower class
    // blocks composition ("blocked" in the standard's terms).
    let mut last_class: u16 = 0;
    for &code_point in points {
        let class = combining_rank(code_point);
        if let Some(starter_index) = starter {
            // A combining mark is blocked by a preceding mark of the same or a higher class. A
            // starter (class 0) starts a new sequence and is blocked by nothing, so it reaches both
            // the Hangul algorithm and the pair table: U+09CB decomposes to U+09C7 + U+09BE, and
            // U+09BE is a spacing mark of class 0 that still composes back.
            let blocked = class != 0 && !composed.is_empty() && last_class >= class;
            let pair = if blocked {
                None
            } else {
                hangul_compose(composed[starter_index], code_point)
                    .or_else(|| compose_pair(composed[starter_index], code_point))
            };
            if let Some(combined) = pair {
                composed[starter_index] = combined;
                // The blocking comparison is against the last character *in the buffer*, and after
                // composing that is the composite - a starter, class 0. Keeping the mark's class
                // instead would block the next mark and stop `a`+U+0302+U+0301 at U+00E2 rather than
                // composing on to U+1EA5, which is what `normalize("NFC")` returns.
                last_class = 0;
                continue;
            }
            if class == 0 {
                starter = Some(composed.len());
                last_class = 0;
            }
        } else {
            starter = Some(0);
            last_class = 0;
        }
        if class != 0 {
            last_class = class;
        }
        composed.push(code_point);
    }
    for code_point in composed {
        out.push(char::from_u32(code_point).unwrap_or('\u{fffd}'));
    }
    out
}

/// The Hangul composition of a leading jamo with the next code point.
fn hangul_compose(first: u32, second: u32) -> Option<u32> {
    let l = first.wrapping_sub(HANGUL_L_BASE);
    if l < HANGUL_L_COUNT {
        let v = second.wrapping_sub(HANGUL_V_BASE);
        if v < HANGUL_V_COUNT {
            return Some(HANGUL_S_BASE + (l * HANGUL_V_COUNT + v) * HANGUL_T_COUNT);
        }
    }
    let s = first.wrapping_sub(HANGUL_S_BASE);
    if s < HANGUL_S_COUNT && s % HANGUL_T_COUNT == 0 {
        let t = second.wrapping_sub(HANGUL_T_BASE);
        if (1..HANGUL_T_COUNT).contains(&t) {
            return Some(first + t);
        }
    }
    None
}

fn decomposition(code_point: u32) -> Option<&'static [u32]> {
    decomposition_table().get(&code_point).copied()
}

fn combining_rank(code_point: u32) -> u16 {
    combining_table().get(&code_point).copied().unwrap_or(0)
}

fn compose_pair(starter: u32, combining: u32) -> Option<u32> {
    let key = (u64::from(starter) << 32) | u64::from(combining);
    composition_table().get(&key).copied()
}

fn decomposition_table() -> &'static HashMap<u32, &'static [u32]> {
    static TABLE: OnceLock<HashMap<u32, &'static [u32]>> = OnceLock::new();
    TABLE.get_or_init(|| {
        DECOMPOSITIONS
            .iter()
            .map(|row| (row[0], &row[1..]))
            .collect()
    })
}

fn combining_table() -> &'static HashMap<u32, u16> {
    static TABLE: OnceLock<HashMap<u32, u16>> = OnceLock::new();
    TABLE.get_or_init(|| COMBINING_RANKS.iter().copied().collect())
}

fn composition_table() -> &'static HashMap<u64, u32> {
    static TABLE: OnceLock<HashMap<u64, u32>> = OnceLock::new();
    TABLE.get_or_init(|| {
        COMPOSITIONS
            .iter()
            .map(|&[starter, combining, composed]| {
                ((u64::from(starter) << 32) | u64::from(combining), composed)
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composes_a_base_and_one_mark() {
        assert_eq!(nfc("cafe\u{301}.com"), "café.com");
        assert_eq!(nfc("café.com"), "café.com");
        assert_eq!(nfc("실례"), "실례");
    }

    #[test]
    fn orders_marks_by_class_before_composing() {
        // U+1EA5 is a with circumflex and acute. The canonical ordering puts the acute (class 230)
        // before the circumflex (class 230) - they tie, so the composed input order is kept - and
        // the pair composes to U+1EA5. Measured with `"a\u{302}\u{301}".normalize("NFC")`.
        let decomposed = "a\u{302}\u{301}";
        assert_eq!(nfc(decomposed), "\u{1ea5}");
        assert_eq!(nfd("\u{1ea5}"), "a\u{302}\u{301}");
    }

    #[test]
    fn decomposes_and_recomposes_hangul() {
        // U+1109 U+1175 U+11AF, not U+1110 U+1173 U+11AF: the latter is 틀. Measured with
        // `"실".normalize("NFD")`.
        assert_eq!(nfd("실"), "\u{1109}\u{1175}\u{11af}");
        assert_eq!(nfc("\u{1109}\u{1175}\u{11af}"), "실");
    }

    #[test]
    fn leaves_unrelated_text_alone() {
        assert_eq!(nfc("hello"), "hello");
        assert_eq!(nfc(""), "");
    }
}

#[cfg(test)]
mod trace2 {
    #[test]
    fn trace_09cb() {
        println!("rank 09be = {}", super::combining_rank(0x9be));
        println!("rank 09c7 = {}", super::combining_rank(0x9c7));
        println!("pair = {:x?}", super::compose_pair(0x9c7, 0x9be));
        println!("decompose = {:x?}", super::decompose("\u{9cb}"));
        println!("table len = {}", super::composition_table().len());
        println!(
            "hit = {:x?}",
            super::composition_table().get(&((0x9c7u64 << 32) | 0x9be))
        );
    }
}
