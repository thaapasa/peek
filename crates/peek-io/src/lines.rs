use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ops::Range;

use anyhow::{Context, Result};

use crate::source::{ByteSource, InputSource};

/// Chunk size for streamed reads. Matches the value `InputSource` uses for
/// its line/byte scans so behavior is consistent across the input layer.
const READ_CHUNK: usize = 64 * 1024;

/// Capture a byte-offset anchor every N lines so jumping into the middle
/// of a multi-million-line file only requires reading at most N lines from
/// the nearest anchor.
const ANCHOR_STRIDE: usize = 1024;

/// Stateful text decoder supplied by a viewer. Implementations must sanitize
/// text and regenerate supported styling rather than relay input escapes.
/// Clones capture the state immediately before the next logical line.
/// Decoding returns one logical line. The styling flag must not change
/// its visible text or the state captured for subsequent lines.
pub trait LineTransform {
    fn clone_state(&self) -> Box<dyn LineTransform>;
    fn decode(&mut self, line: &str, styled: bool) -> String;
}

struct TransformIndex {
    stride: usize,
    checkpoints: BTreeMap<usize, (u64, Box<dyn LineTransform>)>,
}

/// Streaming, random-access view of an input source as a sequence of
/// lines. Total line count and a sparse byte-offset anchor table are
/// computed once at construction (one full pass over the source); after
/// that, individual lines or windows can be fetched without ever loading
/// the whole file into memory.
///
/// Line semantics match `str::lines`:
/// - Lines are split on `\n`; a trailing `\r` is stripped.
/// - A trailing fragment without a `\n` counts as its own line.
/// - An empty source has zero lines; `"\n"` has one (empty) line.
///
/// All `InputSource` variants go through the same path. In-memory
/// sources (stdin, extracted entries) read via cheap `Bytes` slicing;
/// files seek per chunk via `FileByteSource`; ranged views translate
/// offsets through `RangeByteSource`.
pub struct LineSource {
    bs: Box<dyn ByteSource>,
    transform: Option<RefCell<TransformIndex>>,
    /// `anchors[k]` is the byte offset where line `k * ANCHOR_STRIDE` starts.
    /// Always non-empty: `anchors[0]` is `0`.
    anchors: Vec<u64>,
    total_lines: usize,
    total_bytes: u64,
    /// True iff the source's final byte is `\n`. Lets the pipe path
    /// preserve byte-for-byte fidelity for un-highlighted text — the
    /// last line is written without a synthesized newline when the
    /// source didn't have one.
    ends_with_newline: bool,
}

impl LineSource {
    /// Build a `LineSource` over the given input. Performs one streaming
    /// scan of the source to count newlines and capture sparse anchors.
    pub fn open(source: &InputSource) -> Result<Self> {
        let bs = source.open_byte_source()?;
        let (anchors, total_lines, total_bytes, ends_with_newline) = scan(bs.as_ref())?;
        Ok(Self {
            bs,
            transform: None,
            anchors,
            total_lines,
            total_bytes,
            ends_with_newline,
        })
    }

    /// Open a text view with a stateful decoder. Sparse snapshots bound
    /// index memory to 4097 decoder states, without parsing at startup.
    pub fn open_transformed(source: &InputSource, decoder: Box<dyn LineTransform>) -> Result<Self> {
        let mut lines = Self::open(source)?;
        lines.transform = Some(RefCell::new(TransformIndex {
            stride: 64.max(lines.total_lines.div_ceil(4096)),
            checkpoints: BTreeMap::from([(0, (0, decoder))]),
        }));
        Ok(lines)
    }

    pub fn has_transform(&self) -> bool {
        self.transform.is_some()
    }

    /// Read regenerated styling instead of the visible text used by search
    /// and geometry. Ordinary sources return the same sanitized text.
    pub fn styled_window(&self, range: Range<usize>) -> Result<Vec<String>> {
        self.window_impl(range, true)
    }

    pub fn total_lines(&self) -> usize {
        self.total_lines
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Whether the source's final byte was `\n`. Empty sources return
    /// `false`. Used by the pipe path to preserve byte-for-byte output
    /// for un-highlighted text.
    pub fn ends_with_newline(&self) -> bool {
        self.ends_with_newline
    }

    /// Fetch the line at `idx` (0-based). Returns an empty string for
    /// indices at or past `total_lines`.
    #[cfg(test)]
    pub fn line(&self, idx: usize) -> Result<String> {
        let mut v = self.window(idx..idx + 1)?;
        Ok(v.pop().unwrap_or_default())
    }

    /// Fetch lines in the half-open range `[start, end)`. Out-of-range
    /// indices are clamped to `total_lines` (so a caller can pass
    /// `scroll..scroll+rows` and get fewer lines back near EOF).
    pub fn window(&self, range: Range<usize>) -> Result<Vec<String>> {
        self.window_impl(range, false)
    }

    fn window_impl(&self, range: Range<usize>, styled: bool) -> Result<Vec<String>> {
        let start = range.start.min(self.total_lines);
        let end = range.end.min(self.total_lines);
        if start >= end {
            return Ok(Vec::new());
        }

        if let Some(index) = &self.transform {
            let (anchor, offset, decoder) = {
                let index = index.borrow();
                let (&line, (offset, decoder)) = index
                    .checkpoints
                    .range(..=start)
                    .next_back()
                    .expect("initial decoder checkpoint");
                (line, *offset, decoder.clone_state())
            };
            let mut reader = LineReader::new(self.bs.as_ref(), offset);
            reader.transform = Some(decoder);
            reader.index = Some(index);
            reader.logical_line = anchor;
            let mut out = Vec::with_capacity(end - start);
            for line in anchor..end {
                reader.styled = styled && line >= start;
                let Some(decoded) = reader.next_line()? else {
                    break;
                };
                if line >= start {
                    out.push(decoded);
                }
            }
            return Ok(out);
        }
        let anchor_idx = start / ANCHOR_STRIDE;
        let anchor_line = anchor_idx * ANCHOR_STRIDE;
        let anchor_byte = self.anchors[anchor_idx];

        let mut reader = LineReader::new(self.bs.as_ref(), anchor_byte);

        // Skip lines between the anchor and the window start. Uses the
        // non-decoding `skip_line` so jumping deep into a file doesn't
        // allocate (and UTF-8-validate) up to `ANCHOR_STRIDE` throwaway
        // strings on every window fetch. A non-UTF-8 line *outside* the
        // requested window therefore won't surface as an error — only the
        // returned window lines are decoded.
        for _ in anchor_line..start {
            if !reader.skip_line()? {
                return Ok(Vec::new());
            }
        }

        let mut out = Vec::with_capacity(end - start);
        for _ in start..end {
            match reader.next_line()? {
                Some(line) => out.push(line),
                None => break,
            }
        }
        Ok(out)
    }

    /// Iterate every line from the start. Callers like the pipe path
    /// stream the whole file through this; callers needing random access
    /// use `window`.
    pub fn iter_all(&self) -> LineReader<'_> {
        self.reader(false)
    }

    pub fn iter_styled(&self) -> LineReader<'_> {
        self.reader(true)
    }

    fn reader(&self, styled: bool) -> LineReader<'_> {
        let mut reader = LineReader::new(self.bs.as_ref(), 0);
        reader.styled = styled;
        if let Some(index) = &self.transform {
            reader.transform = index
                .borrow()
                .checkpoints
                .get(&0)
                .map(|(_, d)| d.clone_state());
            reader.index = Some(index);
        }
        reader
    }
}

/// Forward-only line iterator over a `ByteSource`. Pulls chunks lazily
/// and accumulates the in-progress line in a small carry buffer so chunk
/// boundaries never split a line.
pub struct LineReader<'a> {
    bs: &'a dyn ByteSource,
    transform: Option<Box<dyn LineTransform>>,
    index: Option<&'a RefCell<TransformIndex>>,
    logical_line: usize,
    styled: bool,
    /// Next byte offset to read from the source.
    next_offset: u64,
    /// Accumulated bytes of the in-progress line, before its `\n`.
    carry: Vec<u8>,
    /// True once the source has been fully read.
    eof: bool,
    /// True once the synthesized trailing line (file with no final `\n`)
    /// has been emitted.
    final_emitted: bool,
}

impl<'a> LineReader<'a> {
    fn new(bs: &'a dyn ByteSource, start: u64) -> Self {
        Self {
            bs,
            transform: None,
            index: None,
            logical_line: 0,
            styled: false,
            next_offset: start,
            carry: Vec::new(),
            eof: false,
            final_emitted: false,
        }
    }

    /// Source bytes consumed through the last returned line, excluding read-ahead.
    pub fn bytes_consumed(&self) -> u64 {
        self.next_offset - self.carry.len() as u64
    }

    /// Read the next complete line. Returns `Ok(None)` after EOF (and
    /// after any trailing no-newline fragment has been emitted).
    pub fn next_line(&mut self) -> Result<Option<String>> {
        loop {
            if let Some(pos) = self.carry.iter().position(|b| *b == b'\n') {
                let mut line_bytes = self.carry.split_off(pos + 1);
                std::mem::swap(&mut line_bytes, &mut self.carry);
                line_bytes.pop(); // drop the '\n'
                if line_bytes.last() == Some(&b'\r') {
                    line_bytes.pop();
                }
                return Ok(Some(self.decode(line_bytes)?));
            }

            if self.eof {
                if !self.final_emitted && !self.carry.is_empty() {
                    self.final_emitted = true;
                    let bytes = std::mem::take(&mut self.carry);
                    return Ok(Some(self.decode(bytes)?));
                }
                return Ok(None);
            }

            self.refill()?;
        }
    }

    fn decode(&mut self, bytes: Vec<u8>) -> Result<String> {
        self.logical_line += 1;
        if let Some(decoder) = &mut self.transform {
            let text = String::from_utf8(bytes).context("input is not valid UTF-8")?;
            let output = decoder.decode(&text, self.styled);
            if let Some(index) = self.index {
                let mut index = index.borrow_mut();
                if self.logical_line.is_multiple_of(index.stride) {
                    let offset = self.next_offset - self.carry.len() as u64;
                    index
                        .checkpoints
                        .entry(self.logical_line)
                        .or_insert_with(|| (offset, decoder.clone_state()));
                }
            }
            Ok(output)
        } else {
            decode(bytes)
        }
    }

    /// Advance past one line without decoding it. Same framing as
    /// [`Self::next_line`] (consume through the next `\n`, else the
    /// trailing no-newline fragment) but allocates no `String` and does
    /// not validate UTF-8. Used to walk from an anchor to a window start
    /// cheaply. Returns `false` once EOF is reached with nothing left to
    /// skip.
    fn skip_line(&mut self) -> Result<bool> {
        loop {
            if let Some(pos) = self.carry.iter().position(|b| *b == b'\n') {
                self.carry.drain(..pos + 1);
                return Ok(true);
            }

            if self.eof {
                if !self.final_emitted && !self.carry.is_empty() {
                    self.final_emitted = true;
                    self.carry.clear();
                    return Ok(true);
                }
                return Ok(false);
            }

            self.refill()?;
        }
    }

    /// Pull one more `READ_CHUNK` from the source into `carry`, advancing
    /// `next_offset`. Sets `eof` and leaves `carry` untouched once the
    /// source is exhausted. The single place line framing pumps the
    /// source, so `next_line` and `skip_line` can't drift on offset
    /// bookkeeping or the EOF flag.
    fn refill(&mut self) -> Result<()> {
        let buf = self.bs.read_range(self.next_offset, READ_CHUNK)?;
        if buf.is_empty() {
            self.eof = true;
        } else {
            self.next_offset += buf.len() as u64;
            self.carry.extend_from_slice(&buf);
        }
        Ok(())
    }
}

impl Iterator for LineReader<'_> {
    type Item = Result<String>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.next_line() {
            Ok(Some(s)) => Some(Ok(s)),
            Ok(None) => None,
            Err(e) => Some(Err(e)),
        }
    }
}

fn decode(bytes: Vec<u8>) -> Result<String> {
    let s = String::from_utf8(bytes).context("input is not valid UTF-8")?;
    // Neutralise terminal-control sequences before this line reaches any
    // display / pipe path — content must never drive the terminal. Reuse
    // the owned `s` when already clean so the common path doesn't allocate.
    Ok(match crate::sanitize::sanitize_terminal_controls(&s) {
        std::borrow::Cow::Borrowed(_) => s,
        std::borrow::Cow::Owned(clean) => clean,
    })
}

/// One streaming pass: count newlines, capture an anchor every
/// `ANCHOR_STRIDE` lines, return the totals.
///
/// Stays on `read_range` (not `BufReader::read_until`) because this runs at
/// every `LineSource::open` and a tight byte scan over 64 KB chunks beats
/// per-line function-call overhead on long files.
///
/// Newline-byte counting is safe over raw bytes: in UTF-8, no continuation
/// or multibyte-start byte ever has the value `0x0A`, so the count is
/// independent of how chunks split codepoints.
fn scan(bs: &dyn ByteSource) -> Result<(Vec<u64>, usize, u64, bool)> {
    let total_bytes = bs.len();
    let mut anchors = vec![0u64];
    let mut newline_count = 0usize;
    let mut offset = 0u64;
    let mut last_byte: Option<u8> = None;

    while offset < total_bytes {
        let buf = bs.read_range(offset, READ_CHUNK)?;
        if buf.is_empty() {
            break;
        }
        for (i, b) in buf.iter().enumerate() {
            if *b == b'\n' {
                newline_count += 1;
                if newline_count.is_multiple_of(ANCHOR_STRIDE) {
                    anchors.push(offset + (i + 1) as u64);
                }
            }
        }
        last_byte = buf.last().copied().or(last_byte);
        offset += buf.len() as u64;
    }

    let ends_with_newline = matches!(last_byte, Some(b'\n'));
    let total_lines = newline_count
        + match last_byte {
            Some(b'\n') => 0,
            Some(_) => 1,
            None => 0,
        };

    Ok((anchors, total_lines, total_bytes, ends_with_newline))
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Write;
    use std::path::PathBuf;

    use bytes::Bytes;

    use super::*;

    fn stdin_source(text: &str) -> InputSource {
        InputSource::stdin(Bytes::copy_from_slice(text.as_bytes()))
    }

    fn write_temp(name: &str, data: &[u8]) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("peek-linesource-{}-{}", std::process::id(), name));
        let mut f = File::create(&path).unwrap();
        f.write_all(data).unwrap();
        path
    }

    #[derive(Clone)]
    struct CountLines(usize);

    impl LineTransform for CountLines {
        fn clone_state(&self) -> Box<dyn LineTransform> {
            Box::new(self.clone())
        }
        fn decode(&mut self, line: &str, _styled: bool) -> String {
            let output = format!("{}:{line}", self.0);
            self.0 += 1;
            output
        }
    }

    #[test]
    fn transformed_stream_checkpoints_keep_line_state_and_offsets() {
        let source = stdin_source(&"value\n".repeat(5000));
        let lines = LineSource::open_transformed(&source, Box::new(CountLines(0))).unwrap();
        assert_eq!(lines.iter_all().count(), 5000);
        assert_eq!(
            lines.transform.as_ref().unwrap().borrow().checkpoints.len(),
            79
        );
        for target in [4999, 65, 1023, 1024, 0] {
            assert_eq!(
                lines.window(target..target + 1).unwrap(),
                [format!("{target}:value")]
            );
        }
        let mut reader = lines.iter_styled();
        assert_eq!(reader.next().unwrap().unwrap(), "0:value");
        assert_eq!(reader.bytes_consumed(), 6);
        assert_eq!(reader.next().unwrap().unwrap(), "1:value");
        assert_eq!(reader.bytes_consumed(), 12);
    }

    #[test]
    fn empty_source_has_zero_lines() {
        let s = stdin_source("");
        let ls = LineSource::open(&s).unwrap();
        assert_eq!(ls.total_lines(), 0);
        assert_eq!(ls.window(0..10).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn single_line_no_trailing_newline() {
        let s = stdin_source("only");
        let ls = LineSource::open(&s).unwrap();
        assert_eq!(ls.total_lines(), 1);
        assert_eq!(ls.window(0..1).unwrap(), vec!["only"]);
    }

    #[test]
    fn single_line_with_trailing_newline() {
        let s = stdin_source("only\n");
        let ls = LineSource::open(&s).unwrap();
        assert_eq!(ls.total_lines(), 1);
        assert_eq!(ls.window(0..1).unwrap(), vec!["only"]);
    }

    #[test]
    fn multiple_lines_with_and_without_tail() {
        let with_tail = stdin_source("a\nb\nc\n");
        assert_eq!(LineSource::open(&with_tail).unwrap().total_lines(), 3);

        let no_tail = stdin_source("a\nb\nc");
        assert_eq!(LineSource::open(&no_tail).unwrap().total_lines(), 3);
    }

    #[test]
    fn empty_lines_count() {
        // matches str::lines("a\n\nb") = ["a", "", "b"]
        let s = stdin_source("a\n\nb\n");
        let ls = LineSource::open(&s).unwrap();
        assert_eq!(ls.total_lines(), 3);
        assert_eq!(ls.window(0..3).unwrap(), vec!["a", "", "b"]);
    }

    #[test]
    fn crlf_line_endings_are_stripped() {
        let s = stdin_source("alpha\r\nbeta\r\ngamma");
        let ls = LineSource::open(&s).unwrap();
        assert_eq!(ls.total_lines(), 3);
        assert_eq!(ls.window(0..3).unwrap(), vec!["alpha", "beta", "gamma"]);
    }

    #[test]
    fn matches_str_lines_for_common_inputs() {
        for input in ["", "x", "x\n", "x\ny", "x\ny\n", "\n", "\n\n", "a\n\nb"] {
            let s = stdin_source(input);
            let ls = LineSource::open(&s).unwrap();
            let expected: Vec<String> = input.lines().map(String::from).collect();
            assert_eq!(ls.total_lines(), expected.len(), "input = {input:?}");
            assert_eq!(ls.window(0..expected.len()).unwrap(), expected);
        }
    }

    #[test]
    fn window_in_middle_of_file() {
        let mut text = String::new();
        for i in 0..200 {
            text.push_str(&format!("line {i}\n"));
        }
        let s = stdin_source(&text);
        let ls = LineSource::open(&s).unwrap();
        assert_eq!(ls.total_lines(), 200);
        let w = ls.window(50..55).unwrap();
        assert_eq!(
            w,
            vec!["line 50", "line 51", "line 52", "line 53", "line 54"]
        );
    }

    #[test]
    fn window_clamps_past_eof() {
        let s = stdin_source("a\nb\nc\n");
        let ls = LineSource::open(&s).unwrap();
        assert_eq!(ls.window(2..10).unwrap(), vec!["c"]);
        assert_eq!(ls.window(10..20).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn line_lookup_round_trips_with_window() {
        let s = stdin_source("alpha\nbeta\ngamma\ndelta\n");
        let ls = LineSource::open(&s).unwrap();
        for i in 0..4 {
            assert_eq!(ls.line(i).unwrap(), ls.window(i..i + 1).unwrap()[0]);
        }
    }

    #[test]
    fn anchors_capture_periodic_offsets() {
        // Build a source with 3 anchor strides + a remainder so we exercise
        // both the anchor jump and the post-anchor skip.
        let n = ANCHOR_STRIDE * 3 + 17;
        let mut text = String::with_capacity(n * 8);
        for i in 0..n {
            text.push_str(&format!("L{i}\n"));
        }
        let s = stdin_source(&text);
        let ls = LineSource::open(&s).unwrap();
        assert_eq!(ls.total_lines(), n);
        // Jump deep into the file via window — verifies anchor lookup +
        // skip path produce the right line.
        let target = ANCHOR_STRIDE * 2 + 5;
        let w = ls.window(target..target + 1).unwrap();
        assert_eq!(w, vec![format!("L{target}")]);
    }

    #[test]
    fn multibyte_utf8_across_chunk_boundary() {
        // Pad the source so a multibyte character straddles a 64 KB
        // read boundary. The newline-byte counter operates on bytes
        // (safe for UTF-8) and the line decoder must reassemble the
        // codepoint across chunks.
        let pad = "x".repeat(READ_CHUNK - 1); // boundary lands inside "ä"
        let text = format!("{pad}ä\nnext\n");
        let s = stdin_source(&text);
        let ls = LineSource::open(&s).unwrap();
        assert_eq!(ls.total_lines(), 2);
        assert_eq!(
            ls.window(0..2).unwrap(),
            vec![format!("{pad}ä"), "next".to_string()]
        );
    }

    #[test]
    fn file_backed_source_matches_stdin() {
        let text = "alpha\nbeta\ngamma\ndelta\n";
        let path = write_temp("file-match", text.as_bytes());
        let file_src = InputSource::File(path.clone());
        let stdin_src = stdin_source(text);

        let from_file = LineSource::open(&file_src).unwrap();
        let from_stdin = LineSource::open(&stdin_src).unwrap();

        assert_eq!(from_file.total_lines(), from_stdin.total_lines());
        assert_eq!(
            from_file.window(0..from_file.total_lines()).unwrap(),
            from_stdin.window(0..from_stdin.total_lines()).unwrap()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn iter_all_yields_every_line() {
        let s = stdin_source("a\nb\nc\nd");
        let ls = LineSource::open(&s).unwrap();
        let collected: Vec<String> = ls.iter_all().collect::<Result<_>>().unwrap();
        assert_eq!(collected, vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn skipped_line_invalid_utf8_does_not_error() {
        // Line 0 is non-UTF-8; line 1 is clean. Fetching the window that
        // starts at line 1 skips line 0 without decoding it, so the bad
        // bytes outside the window don't surface as an error.
        let mut data = b"bad\x80line\n".to_vec();
        data.extend_from_slice(b"good\n");
        let s = InputSource::stdin(Bytes::from(data));
        let ls = LineSource::open(&s).unwrap();
        assert_eq!(ls.total_lines(), 2);
        assert_eq!(ls.window(1..2).unwrap(), vec!["good"]);
        // The in-window bad line still errors when decoded.
        assert!(ls.window(0..1).is_err());
    }

    #[test]
    fn invalid_utf8_errors() {
        // Lone continuation byte; not valid UTF-8.
        let s = InputSource::stdin(Bytes::from_static(&[0x80]));
        let ls = LineSource::open(&s).unwrap();
        assert!(ls.line(0).is_err());
    }
}
