//! Tolerant, streaming scanner for top-level JSON records.
//!
//! The scanner is the heart of the application. It walks the raw bytes of a
//! file and finds where each top-level record starts and ends. It is a
//! **scanner, not a parser**: it does not validate JSON, does not build values
//! and never fails on malformed input. Text inside strings is skipped without
//! being interpreted, so braces and commas in string values are harmless.
//!
//! The result of one pass is a stream of [`RecordSpan`] values. The indexer
//! consumes them as they appear, which is what makes the first record visible
//! before indexing finishes.
//!
//! # Record definition
//!
//! - Root is an array (`[...]`): every element is a record.
//! - Root is an object (`{...}`): every top-level member is a record, and the
//!   record includes the key, for example `"name": "Ada"`.
//! - Root is a single scalar: the whole root is one record.
//!
//! # Chunking
//!
//! [`Scanner::feed`] can be called with consecutive chunks of any size. Nesting
//! depth, the inside-a-string flag and the escape flag are carried across
//! calls, so a string or a nested object may span chunks. The only requirement
//! is that the very first call contains at least the first three bytes of the
//! file, so that a UTF-8 byte order mark can be recognised.

use memchr::memchr2;

/// Kind of the root value of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind {
    /// Root is an array; every element is a record.
    Array,
    /// Root is an object; every top-level member is a record.
    Object,
    /// Root is a single scalar value; the whole file is one record.
    Scalar,
    /// Nothing meaningful was found (empty or whitespace-only file).
    Empty,
}

/// Byte range of one top-level record, as found by [`Scanner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordSpan {
    /// Offset of the first byte of the record.
    pub start: u64,
    /// Offset just past the last byte of the record.
    pub end: u64,
    /// True when the file ended before the record (or its root) was closed.
    /// The record is still handed out so that data is never silently lost.
    pub incomplete: bool,
}

impl RecordSpan {
    /// Length of the record in bytes.
    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    /// True when the span holds no bytes.
    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Looking for the first non-whitespace byte of the file.
    Start,
    /// Inside the root array.
    Array,
    /// Inside the root object.
    Object,
    /// The root is a single scalar value.
    Scalar,
    /// Root closed or input exhausted; nothing more to do.
    Done,
}

/// Streaming scanner that reports top-level record boundaries.
#[derive(Debug)]
pub struct Scanner {
    root: RootKind,
    phase: Phase,
    depth: u32,
    in_string: bool,
    escaped: bool,
    record_start: Option<u64>,
    last_significant: u64,
    finished: bool,
}

impl Default for Scanner {
    fn default() -> Self {
        Self::new()
    }
}

impl Scanner {
    /// Creates a scanner at the start of a file.
    pub fn new() -> Self {
        Self {
            root: RootKind::Empty,
            phase: Phase::Start,
            depth: 0,
            in_string: false,
            escaped: false,
            record_start: None,
            last_significant: 0,
            finished: false,
        }
    }

    /// Creates a scanner that starts in the middle of a known root, at a record
    /// boundary.
    ///
    /// Used to resume from an index checkpoint: the scanner does not need to
    /// see the root bracket again. `offset` is where the next record starts.
    pub fn resume(root: RootKind, offset: u64) -> Self {
        let phase = match root {
            RootKind::Array => Phase::Array,
            RootKind::Object => Phase::Object,
            RootKind::Scalar => Phase::Scalar,
            RootKind::Empty => Phase::Start,
        };
        // A resumed scalar always starts at the first significant byte of the
        // record, so the span must be open from that byte onward.
        let record_start = (root == RootKind::Scalar).then_some(offset);
        Self {
            root,
            phase,
            depth: 0,
            in_string: false,
            escaped: false,
            record_start,
            last_significant: offset,
            finished: false,
        }
    }

    /// Root kind, as detected so far. [`RootKind::Empty`] until the first
    /// non-whitespace byte has been seen.
    pub fn root_kind(&self) -> RootKind {
        self.root
    }

    /// True when the scanner has seen the end of the root or [`Scanner::finish`]
    /// has been called.
    pub fn is_finished(&self) -> bool {
        self.finished || self.phase == Phase::Done
    }

    /// Processes the next chunk of the file.
    ///
    /// `offset` is the absolute file offset of `bytes[0]`. Every record that
    /// becomes complete inside this chunk is passed to `on_record`, in file
    /// order. A record that starts in this chunk and is still open at its end
    /// is NOT reported; it is completed by a later call or by
    /// [`Scanner::finish`].
    pub fn feed<F>(&mut self, offset: u64, bytes: &[u8], on_record: &mut F)
    where
        F: FnMut(RecordSpan),
    {
        if bytes.is_empty() || self.phase == Phase::Done {
            return;
        }

        let mut i = 0usize;

        // A UTF-8 byte order mark is not part of the JSON value.
        if offset == 0
            && self.phase == Phase::Start
            && bytes.len() >= 3
            && bytes[0] == 0xEF
            && bytes[1] == 0xBB
            && bytes[2] == 0xBF
        {
            i = 3;
        }

        while i < bytes.len() {
            if self.phase == Phase::Done {
                break;
            }

            let absolute = offset + i as u64;
            let byte = bytes[i];

            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                    self.last_significant = absolute;
                    i += 1;
                    continue;
                }

                if byte == b'\\' {
                    self.escaped = true;
                    self.last_significant = absolute;
                    i += 1;
                    continue;
                }

                if byte == b'"' {
                    self.in_string = false;
                    self.last_significant = absolute;
                    i += 1;
                    continue;
                }

                // Inside a long string, jump straight to the next quote or
                // backslash instead of looking at every byte.
                match memchr2(b'"', b'\\', &bytes[i..]) {
                    Some(0) => {
                        // Cannot happen (the current byte was checked above),
                        // but never risk an underflow.
                        i += 1;
                    }
                    Some(position) => {
                        self.last_significant = absolute + position as u64 - 1;
                        i += position;
                    }
                    None => {
                        self.last_significant = offset + bytes.len() as u64 - 1;
                        i = bytes.len();
                    }
                }
                continue;
            }

            if byte == b' ' || byte == b'\t' || byte == b'\r' || byte == b'\n' {
                i += 1;
                continue;
            }

            self.last_significant = absolute;

            match self.phase {
                Phase::Start => match byte {
                    b'[' => {
                        self.root = RootKind::Array;
                        self.phase = Phase::Array;
                    }
                    b'{' => {
                        self.root = RootKind::Object;
                        self.phase = Phase::Object;
                    }
                    b'}' | b']' => {
                        self.root = RootKind::Empty;
                        self.phase = Phase::Done;
                    }
                    _ => {
                        // A scalar root: the whole value is one record.
                        self.root = RootKind::Scalar;
                        self.phase = Phase::Scalar;
                        self.record_start = Some(absolute);
                    }
                },
                Phase::Array | Phase::Object => match byte {
                    b'"' => {
                        self.begin_record(absolute);
                        self.in_string = true;
                    }
                    b'{' | b'[' => {
                        self.begin_record(absolute);
                        self.depth = self.depth.saturating_add(1);
                    }
                    b'}' | b']' => {
                        if self.depth > 0 {
                            self.depth -= 1;
                        } else {
                            self.close_record(absolute, false, on_record);
                            self.phase = Phase::Done;
                        }
                    }
                    b',' if self.depth == 0 => {
                        self.close_record(absolute, false, on_record);
                    }
                    _ => {
                        self.begin_record(absolute);
                    }
                },
                // Scalar values run to the end of the file; only whitespace
                // tracking above matters.
                Phase::Scalar => {}
                Phase::Done => {}
            }

            i += 1;
        }
    }

    /// Closes the file. Reports a record that was still open at the end of the
    /// input, marked incomplete so the UI can flag it.
    ///
    /// `total_len` is the file length in bytes.
    pub fn finish<F>(&mut self, total_len: u64, on_record: &mut F)
    where
        F: FnMut(RecordSpan),
    {
        if self.finished {
            return;
        }
        self.finished = true;

        let incomplete = matches!(self.phase, Phase::Array | Phase::Object);

        if let Some(start) = self.record_start.take() {
            // Drop trailing whitespace from a record cut off by the end of the
            // file, but never cut into the record itself.
            let end = (self.last_significant.saturating_add(1))
                .max(start)
                .min(total_len);
            if end > start {
                on_record(RecordSpan {
                    start,
                    end,
                    incomplete,
                });
            }
        }

        self.phase = Phase::Done;
    }

    fn begin_record(&mut self, absolute: u64) {
        if self.record_start.is_none() {
            self.record_start = Some(absolute);
            self.last_significant = absolute;
        }
    }

    fn close_record<F>(&mut self, end: u64, incomplete: bool, on_record: &mut F)
    where
        F: FnMut(RecordSpan),
    {
        if let Some(start) = self.record_start.take() {
            if end > start {
                on_record(RecordSpan {
                    start,
                    end,
                    incomplete,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_all(bytes: &[u8]) -> (RootKind, Vec<RecordSpan>) {
        let mut scanner = Scanner::new();
        let mut spans = Vec::new();
        scanner.feed(0, bytes, &mut |span| spans.push(span));
        scanner.finish(bytes.len() as u64, &mut |span| spans.push(span));
        (scanner.root_kind(), spans)
    }

    fn scan_in_chunks(bytes: &[u8], chunk_size: usize) -> Vec<RecordSpan> {
        let mut scanner = Scanner::new();
        let mut spans = Vec::new();
        let mut offset = 0u64;
        while offset < bytes.len() as u64 {
            let end = (offset + chunk_size as u64).min(bytes.len() as u64);
            let piece = &bytes[offset as usize..end as usize];
            scanner.feed(offset, piece, &mut |span| spans.push(span));
            offset = end;
        }
        scanner.finish(bytes.len() as u64, &mut |span| spans.push(span));
        spans
    }

    fn text<'a>(bytes: &'a [u8], span: &RecordSpan) -> &'a str {
        std::str::from_utf8(&bytes[span.start as usize..span.end as usize]).unwrap()
    }

    #[test]
    fn array_of_objects() {
        let json = br#"[{ "a": [1,2], "b": "x,y" }, {"c":1}]"#;
        let (root, spans) = scan_all(json);

        assert_eq!(root, RootKind::Array);
        assert_eq!(spans.len(), 2);
        assert_eq!(text(json, &spans[0]), r#"{ "a": [1,2], "b": "x,y" }"#);
        assert_eq!(text(json, &spans[1]), r#"{"c":1}"#);
        assert!(spans.iter().all(|span| !span.incomplete));
    }

    #[test]
    fn strings_hide_structure_and_escapes() {
        let json = br#"["a\"b", "c\\", "d,e", "f[g]h"]"#;
        let (_, spans) = scan_all(json);

        assert_eq!(spans.len(), 4);
        assert_eq!(text(json, &spans[0]), r#""a\"b""#);
        assert_eq!(text(json, &spans[1]), r#""c\\""#);
        assert_eq!(text(json, &spans[2]), r#""d,e""#);
        assert_eq!(text(json, &spans[3]), r#""f[g]h""#);
    }

    #[test]
    fn object_root_yields_key_value_records() {
        let json = br#"{"a": 1, "b": {"c": 2}, "d": [3]}"#;
        let (root, spans) = scan_all(json);

        assert_eq!(root, RootKind::Object);
        assert_eq!(spans.len(), 3);
        assert_eq!(text(json, &spans[0]), r#""a": 1"#);
        assert_eq!(text(json, &spans[1]), r#""b": {"c": 2}"#);
        assert_eq!(text(json, &spans[2]), r#""d": [3]"#);
    }

    #[test]
    fn empty_array_has_no_records() {
        let (root, spans) = scan_all(b" [ \n ] ");
        assert_eq!(root, RootKind::Array);
        assert!(spans.is_empty());
    }

    #[test]
    fn empty_object_has_no_records() {
        let (root, spans) = scan_all(b"{}");
        assert_eq!(root, RootKind::Object);
        assert!(spans.is_empty());
    }

    #[test]
    fn truncated_record_is_reported_incomplete() {
        let json = br#"[{"a":1}, {"b":"#;
        let (_, spans) = scan_all(json);

        assert_eq!(spans.len(), 2);
        assert_eq!(text(json, &spans[0]), r#"{"a":1}"#);
        assert!(!spans[0].incomplete);
        assert_eq!(text(json, &spans[1]), r#"{"b":"#);
        assert!(spans[1].incomplete);
    }

    #[test]
    fn chunked_scanning_matches_a_single_pass() {
        let json = br#"[{"k":"a,b\"c","n":[1,{"x":2}]},{"n":3},"tail"]"#;
        let (root, expected) = scan_all(json);

        assert_eq!(root, RootKind::Array);
        for chunk_size in 1..=9 {
            assert_eq!(
                scan_in_chunks(json, chunk_size),
                expected,
                "chunk size {chunk_size}"
            );
        }
    }

    #[test]
    fn byte_order_mark_and_whitespace_are_skipped() {
        let json = b"\xEF\xBB\xBF\n [1, 2]\n";
        let (root, spans) = scan_all(json);

        assert_eq!(root, RootKind::Array);
        assert_eq!(spans.len(), 2);
        assert_eq!(text(json, &spans[0]), "1");
        assert_eq!(text(json, &spans[1]), "2");
    }

    #[test]
    fn scalar_root_is_one_record() {
        let json = b" 42 \n";
        let (root, spans) = scan_all(json);

        assert_eq!(root, RootKind::Scalar);
        assert_eq!(spans.len(), 1);
        assert_eq!(text(json, &spans[0]), "42");
        assert!(!spans[0].incomplete);
    }

    #[test]
    fn whitespace_only_file_has_no_records() {
        let (root, spans) = scan_all(b" \r\n\t ");
        assert_eq!(root, RootKind::Empty);
        assert!(spans.is_empty());
    }

    #[test]
    fn resume_scans_from_the_middle_of_an_array() {
        let json = br#"[{"a":1},{"b":2},{"c":3}]"#;
        let start = json
            .windows(7)
            .position(|window| window == b"{\"b\":2}".as_slice())
            .unwrap() as u64;

        let mut scanner = Scanner::resume(RootKind::Array, start);
        let mut spans = Vec::new();
        scanner.feed(start, &json[start as usize..], &mut |span| spans.push(span));

        assert_eq!(spans.len(), 2);
        assert_eq!(text(json, &spans[0]), r#"{"b":2}"#);
        assert_eq!(text(json, &spans[1]), r#"{"c":3}"#);
    }

    #[test]
    fn resume_reports_a_scalar_from_its_start_even_after_leading_space() {
        let json = b"  \"hello\"  \n";
        let (_, full) = scan_all(json);
        let start = full[0].start;
        assert_eq!(start, 2);

        let mut scanner = Scanner::resume(RootKind::Scalar, start);
        let mut spans = Vec::new();
        scanner.feed(start, &json[start as usize..], &mut |span| spans.push(span));
        scanner.finish(json.len() as u64, &mut |span| spans.push(span));

        assert_eq!(spans, full);
        assert_eq!(text(json, &spans[0]), "\"hello\"");
    }
}
