// pi-durable `LineScanner`: computes a `LineScan` from a file's bytes fed in order, in bounded memory.
//
// Decoded sizes use the same streaming WHATWG decoder as decoding the whole file at once; a byte-order mark at the
// start of the file is not counted. `start_line`/`end_line` are 0-based, `end_line > start_line`, `end_line` absent
// means to the end.

use super::decode::{Utf8Decoder, starts_with_bom};
use super::types::LineScan;

const NEWLINE: u8 = 0x0a;

/// pi-durable `LineScanner`.
pub struct LineScanner {
    start_line: u64,
    end_line: u64,
    position: u64,
    newlines: u64,
    line_start: u64,
    start: Option<u64>,
    end: Option<u64>,
    first_line_end: Option<u64>,
    last_line_start: Option<u64>,
    selected_bytes: u64,
    first_line_bytes: u64,
    selection: Option<Utf8Decoder>,
    first_line: Option<Utf8Decoder>,
    head: Option<Vec<u8>>,
    bom: bool,
}

impl LineScanner {
    /// `start_line`/`end_line` non-negative integers with `end_line > start_line`; `end_line` absent: to the end.
    pub fn new(start_line: u64, end_line: Option<u64>) -> Result<LineScanner, LineScanRangeError> {
        let end_line = end_line.unwrap_or(u64::MAX);
        if end_line <= start_line {
            return Err(LineScanRangeError);
        }
        let mut scanner = LineScanner {
            start_line,
            end_line,
            position: 0,
            newlines: 0,
            line_start: 0,
            start: None,
            end: None,
            first_line_end: None,
            last_line_start: None,
            selected_bytes: 0,
            first_line_bytes: 0,
            selection: None,
            first_line: None,
            head: Some(Vec::new()),
            bom: false,
        };
        if start_line == 0 {
            scanner.begin(0);
        }
        Ok(scanner)
    }

    /// Feed the next chunk in order.
    pub fn push(&mut self, chunk: &[u8]) {
        let mut chunk = chunk;
        if let Some(head) = &mut self.head {
            let take = (3 - head.len()).min(chunk.len());
            head.extend_from_slice(&chunk[..take]);
            if head.len() < 3 {
                return;
            }
            let head = std::mem::take(head);
            self.head = None;
            self.bom = starts_with_bom(&head);
            self.process(&head);
            chunk = &chunk[take..];
        }
        self.process(chunk);
    }

    /// The `LineScan` for everything fed.
    pub fn finish(&mut self) -> LineScan {
        if self.head.is_some() {
            let head = self.head.take().unwrap_or_default();
            self.head = None;
            self.bom = starts_with_bom(&head);
            self.process(&head);
        }
        let size = self.position;
        let Some(start) = self.start else {
            return LineScan {
                newlines: self.newlines,
                start: size,
                end: size,
                first_line_end: size,
                last_line_start: size,
                selected_bytes: 0,
                first_line_bytes: 0,
            };
        };
        if self.first_line_end.is_none() {
            self.end_first_line(size);
        }
        if self.end.is_none() {
            self.end_selection(size);
        }
        LineScan {
            newlines: self.newlines,
            start,
            end: self.end.unwrap_or(size),
            first_line_end: self.first_line_end.unwrap_or(size),
            // A selection that reaches past the last line ends with the last line.
            last_line_start: self.last_line_start.unwrap_or(self.line_start),
            selected_bytes: self.selected_bytes,
            first_line_bytes: self.first_line_bytes,
        }
    }

    fn process(&mut self, chunk: &[u8]) {
        let base = self.position;
        let mut from = 0usize;
        let mut index = chunk.iter().position(|&b| b == NEWLINE);
        while let Some(idx) = index {
            // The newline ends line `newlines`. It belongs to the selection between selected lines only.
            self.feed(chunk, base, from, idx);
            let line = self.newlines;
            let position = base + idx as u64;
            if line == self.start_line {
                self.end_first_line(position);
            }
            if line == self.end_line.wrapping_sub(1) {
                self.end_selection(position);
            }
            self.feed(chunk, base, idx, idx + 1);
            from = idx + 1;
            self.newlines += 1;
            self.line_start = position + 1;
            if self.newlines == self.start_line {
                self.begin(self.line_start);
            }
            if self.newlines == self.end_line.wrapping_sub(1) {
                self.last_line_start = Some(self.line_start);
            }
            index = chunk[from..]
                .iter()
                .position(|&b| b == NEWLINE)
                .map(|p| p + from);
        }
        self.feed(chunk, base, from, chunk.len());
        self.position += chunk.len() as u64;
    }

    fn begin(&mut self, start: u64) {
        self.start = Some(start);
        if self.start_line == self.end_line.wrapping_sub(1) {
            self.last_line_start = Some(start);
        }
        self.selection = Some(Utf8Decoder::new());
        self.first_line = Some(Utf8Decoder::new());
    }

    fn end_first_line(&mut self, position: u64) {
        self.first_line_end = Some(position);
        if let Some(decoder) = &mut self.first_line {
            let mut text = String::new();
            decoder.end(&mut text);
            self.first_line_bytes += text.len() as u64;
            self.first_line = None;
        }
    }

    fn end_selection(&mut self, position: u64) {
        self.end = Some(position);
        if let Some(decoder) = &mut self.selection {
            let mut text = String::new();
            decoder.end(&mut text);
            self.selected_bytes += text.len() as u64;
            self.selection = None;
        }
    }

    /// Feed `chunk[from, to)`, which starts at file offset `base`, to the decoders of ranges still open.
    fn feed(&mut self, chunk: &[u8], base: u64, mut from: usize, to: usize) {
        // Decoding the whole file drops a leading byte-order mark.
        if self.bom && (base + from as u64) < 3 {
            from = to.min(3usize.saturating_sub(base as usize));
        }
        if to <= from {
            return;
        }
        let bytes = &chunk[from..to];
        if let Some(decoder) = &mut self.selection {
            let mut text = String::new();
            decoder.push(bytes, &mut text);
            self.selected_bytes += text.len() as u64;
        }
        if let Some(decoder) = &mut self.first_line {
            let mut text = String::new();
            decoder.push(bytes, &mut text);
            self.first_line_bytes += text.len() as u64;
        }
    }
}

/// `LineScanner` constructor error: invalid line range.
#[derive(Clone, Copy, Debug)]
pub struct LineScanRangeError;
