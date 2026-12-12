//! Lazy JSON value helpers: classification, outlines and display text.
//!
//! A record is never parsed into a full `serde_json::Value`. Instead the app
//! classifies a value from its first byte, and expands containers one level at
//! a time into the spans of their direct children (see [`Outline`]). The spans
//! are byte offsets, so a 500 MB record can be walked without holding it in
//! memory.
//!
//! Parsing here is deliberately tolerant: malformed input produces
//! [`ValueKind::Invalid`] or partial outlines instead of errors.

use std::io;

use crate::chunk_reader::ChunkReader;
use crate::file_source::{SharedSource, DEFAULT_CHUNK_SIZE};
use crate::scanner::RecordSpan;

/// Longest key that is kept while outlining an object. Longer keys are dropped
/// (the value span is still reported).
const MAX_KEY_BYTES: usize = 4096;

/// Maximum length of a display string produced by [`display_text`].
const MAX_TEXT_CHARS: usize = 200;

/// Kind of a JSON value, decided from its first non-whitespace byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    /// `{ ... }`
    Object,
    /// `[ ... ]`
    Array,
    /// `"..."`
    String,
    /// A number, kept as text so that large integers do not lose precision.
    Number,
    /// `true` or `false`
    Bool,
    /// `null`
    Null,
    /// Anything that does not start like a JSON value.
    Invalid,
}

impl ValueKind {
    /// True for objects and arrays, the only kinds that can be expanded.
    pub fn is_container(self) -> bool {
        matches!(self, ValueKind::Object | ValueKind::Array)
    }

    /// Short human-readable name, used by status text and the collapsed
    /// placeholder.
    pub fn label(self) -> &'static str {
        match self {
            ValueKind::Object => "object",
            ValueKind::Array => "array",
            ValueKind::String => "string",
            ValueKind::Number => "number",
            ValueKind::Bool => "boolean",
            ValueKind::Null => "null",
            ValueKind::Invalid => "invalid",
        }
    }
}

/// Byte range of one value inside a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeSpan {
    /// Offset of the first byte of the value.
    pub start: u64,
    /// Offset just past the last byte of the value.
    pub end: u64,
}

impl NodeSpan {
    /// Length of the value in bytes.
    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    /// True when the span holds no bytes.
    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }
}

/// One direct child of a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildNode {
    /// Member name for object children, `None` for array elements and broken
    /// members.
    pub key: Option<String>,
    /// Exact byte range of the child value (not including the key).
    pub span: NodeSpan,
}

/// Direct children of one container, produced on demand.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outline {
    /// Children in file order, up to the configured limit.
    pub children: Vec<ChildNode>,
    /// True when more children existed but the limit was reached.
    pub truncated: bool,
}

impl Outline {
    /// Number of children kept.
    pub fn len(&self) -> usize {
        self.children.len()
    }

    /// True when the container has no children in this outline.
    pub fn is_empty(&self) -> bool {
        self.children.is_empty()
    }
}

fn is_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && is_whitespace(bytes[start]) {
        start += 1;
    }
    while end > start && is_whitespace(bytes[end - 1]) {
        end -= 1;
    }
    &bytes[start..end]
}

/// Classifies a value from its first non-whitespace byte.
pub fn classify(bytes: &[u8]) -> ValueKind {
    let Some(byte) = bytes.iter().copied().find(|byte| !is_whitespace(*byte)) else {
        return ValueKind::Invalid;
    };
    match byte {
        b'{' => ValueKind::Object,
        b'[' => ValueKind::Array,
        b'"' => ValueKind::String,
        b't' | b'f' => ValueKind::Bool,
        b'n' => ValueKind::Null,
        b'-' | b'0'..=b'9' => ValueKind::Number,
        _ => ValueKind::Invalid,
    }
}

fn shorten(text: String, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text;
    }
    let mut short: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    short.push('…');
    short
}

fn single_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Plain text of one scalar value, without quotes or JSON escapes.
///
/// Strings are unescaped; numbers, booleans and `null` are returned as written.
/// Used by search so that `"Ada"` matches the text `Ada` rather than the raw
/// bytes with quotes.
pub fn plain_text(kind: ValueKind, bytes: &[u8]) -> String {
    let trimmed = trim_ascii(bytes);
    match kind {
        ValueKind::String => match parse_json_string(trimmed) {
            Ok(text) => text,
            Err(_) => String::from_utf8_lossy(trimmed).into_owned(),
        },
        _ => String::from_utf8_lossy(trimmed).into_owned(),
    }
}

/// Text shown for one value in the tree.
pub fn display_text(kind: ValueKind, bytes: &[u8]) -> String {
    let trimmed = trim_ascii(bytes);
    match kind {
        ValueKind::Object => "{ … }".to_string(),
        ValueKind::Array => "[ … ]".to_string(),
        ValueKind::String => match parse_json_string(trimmed) {
            Ok(text) => shorten(format!("\"{text}\""), MAX_TEXT_CHARS),
            Err(_) => shorten(single_line(trimmed), MAX_TEXT_CHARS),
        },
        ValueKind::Number | ValueKind::Bool | ValueKind::Null => {
            shorten(single_line(trimmed), MAX_TEXT_CHARS)
        }
        ValueKind::Invalid => shorten(single_line(trimmed), MAX_TEXT_CHARS),
    }
}

/// Error returned when a byte range is not a valid JSON string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StringError;

/// Parses a JSON string literal, including escapes and `\uXXXX` sequences.
///
/// Returns the unescaped contents without the surrounding quotes. The input
/// must be exactly one string literal (surrounding whitespace is allowed).
pub fn parse_json_string(bytes: &[u8]) -> Result<String, StringError> {
    let trimmed = trim_ascii(bytes);
    if trimmed.len() < 2 || trimmed[0] != b'"' || trimmed[trimmed.len() - 1] != b'"' {
        return Err(StringError);
    }
    let inner = std::str::from_utf8(&trimmed[1..trimmed.len() - 1]).map_err(|_| StringError)?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();

    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next().ok_or(StringError)? {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'b' => out.push('\u{0008}'),
            'f' => out.push('\u{000C}'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'u' => {
                let first = read_hex4(&mut chars)?;
                let code = if (0xD800..=0xDBFF).contains(&first) {
                    if chars.next() != Some('\\') || chars.next() != Some('u') {
                        return Err(StringError);
                    }
                    let second = read_hex4(&mut chars)?;
                    if !(0xDC00..=0xDFFF).contains(&second) {
                        return Err(StringError);
                    }
                    0x10000 + ((first - 0xD800) as u32) * 0x400 + (second - 0xDC00) as u32
                } else {
                    first as u32
                };
                out.push(char::from_u32(code).ok_or(StringError)?);
            }
            _ => return Err(StringError),
        }
    }

    Ok(out)
}

fn read_hex4(chars: &mut std::str::Chars<'_>) -> Result<u16, StringError> {
    let mut value: u16 = 0;
    for _ in 0..4 {
        let digit = chars
            .next()
            .ok_or(StringError)?
            .to_digit(16)
            .ok_or(StringError)?;
        value = value * 16 + digit as u16;
    }
    Ok(value)
}

/// One-line preview of a whole record, used in the record list.
pub fn preview_text(bytes: &[u8], max_chars: usize) -> String {
    shorten(single_line(trim_ascii(bytes)), max_chars)
}

/// Finds the start of the value in an object member such as `"key": value`.
///
/// Returns the byte index just after the top-level colon and any whitespace,
/// or `None` when no colon is found.
pub fn member_value_start(bytes: &[u8]) -> Option<usize> {
    let mut in_string = false;
    let mut escaped = false;
    let mut depth = 0u32;

    for (index, &byte) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }

        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => depth = depth.saturating_add(1),
            b'}' | b']' => depth = depth.saturating_sub(1),
            b':' if depth == 0 => {
                let mut start = index + 1;
                while start < bytes.len() && is_whitespace(bytes[start]) {
                    start += 1;
                }
                return Some(start);
            }
            _ => {}
        }
    }
    None
}

/// Builds the outline of a container held in memory.
///
/// `base` is the absolute file offset of `bytes[0]`; child spans use absolute
/// offsets. At most `limit` children are kept.
pub fn outline_from_bytes(bytes: &[u8], base: u64, limit: usize) -> Outline {
    let mut collector = Collector::new(limit);
    let mut scanner = OutlineScanner::new();
    scanner.feed(base, bytes, &mut |key, span| collector.push(key, span));
    if !collector.truncated {
        scanner.finish(base.saturating_add(bytes.len() as u64), &mut |key, span| {
            collector.push(key, span)
        });
    }
    collector.finish()
}

/// Builds the outline of a container by streaming it from the file.
///
/// Uses one chunk buffer, so memory stays bounded even for a huge container.
pub fn outline_from_file(
    source: &SharedSource,
    span: RecordSpan,
    limit: usize,
    chunk_size: usize,
) -> io::Result<Outline> {
    let mut collector = Collector::new(limit);
    let mut scanner = OutlineScanner::new();
    let mut reader = ChunkReader::new(source.clone(), span.start, span.end, chunk_size.max(1))?;

    while !collector.truncated {
        match reader.next_chunk()? {
            Some(chunk) => {
                scanner.feed(chunk.offset(), chunk.data(), &mut |key, child| {
                    collector.push(key, child)
                });
            }
            None => break,
        }
    }

    if !collector.truncated {
        scanner.finish(span.end, &mut |key, child| collector.push(key, child));
    }

    Ok(collector.finish())
}

/// Builds an outline from the file with the default chunk size.
pub fn outline_from_source(
    source: &SharedSource,
    span: RecordSpan,
    limit: usize,
) -> io::Result<Outline> {
    outline_from_file(source, span, limit, DEFAULT_CHUNK_SIZE)
}

struct Collector {
    children: Vec<ChildNode>,
    limit: usize,
    truncated: bool,
}

impl Collector {
    fn new(limit: usize) -> Self {
        Self {
            children: Vec::new(),
            limit,
            truncated: false,
        }
    }

    fn push(&mut self, key: Option<String>, span: NodeSpan) {
        if self.children.len() < self.limit {
            self.children.push(ChildNode { key, span });
        } else {
            self.truncated = true;
        }
    }

    fn finish(self) -> Outline {
        Outline {
            children: self.children,
            truncated: self.truncated,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Before the first member/element.
    Start,
    /// Reading an object key string.
    Key,
    /// After the key, waiting for `:`.
    AfterKey,
    /// After `:`, waiting for the first byte of the value.
    ValueStart,
    /// Inside a child value.
    Value,
    /// Container closed.
    Done,
}

/// Streaming outline builder for one container.
///
/// It understands one level of structure and skips nested values without
/// interpreting them, so the cost of expanding a node is proportional to the
/// bytes it covers, not to the number of descendants kept in memory.
struct OutlineScanner {
    object: bool,
    started_root: bool,
    done: bool,
    depth: u32,
    in_string: bool,
    escaped: bool,
    mode: Mode,
    child_start: u64,
    key_raw: Vec<u8>,
    current_key: Option<String>,
}

impl OutlineScanner {
    fn new() -> Self {
        Self {
            object: false,
            started_root: false,
            done: false,
            depth: 0,
            in_string: false,
            escaped: false,
            mode: Mode::Start,
            child_start: 0,
            key_raw: Vec::new(),
            current_key: None,
        }
    }

    fn feed<F>(&mut self, offset: u64, bytes: &[u8], on_child: &mut F)
    where
        F: FnMut(Option<String>, NodeSpan),
    {
        let mut i = 0usize;
        while i < bytes.len() {
            if self.done {
                break;
            }

            let absolute = offset + i as u64;
            let byte = bytes[i];

            if self.in_string {
                if self.mode == Mode::Key && self.key_raw.len() < MAX_KEY_BYTES {
                    self.key_raw.push(byte);
                }

                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.in_string = false;
                    if self.mode == Mode::Key {
                        self.finish_key();
                    }
                }

                i += 1;
                continue;
            }

            if is_whitespace(byte) {
                i += 1;
                continue;
            }

            match self.mode {
                Mode::Start => {
                    if !self.started_root {
                        self.object = byte == b'{';
                        self.started_root = true;
                        i += 1;
                        continue;
                    }

                    if byte == b'}' || byte == b']' {
                        self.done = true;
                    } else if self.object {
                        if byte == b'"' {
                            self.mode = Mode::Key;
                            self.in_string = true;
                            self.key_raw.clear();
                            self.key_raw.push(byte);
                        }
                    } else {
                        self.begin_value(absolute, None);
                        self.consume_value_start(byte);
                    }
                    i += 1;
                }
                Mode::Key => {
                    // Only reachable after the string has closed, which changes
                    // the mode to `AfterKey`.
                    i += 1;
                }
                Mode::AfterKey => {
                    if byte == b':' {
                        self.mode = Mode::ValueStart;
                    } else if byte == b',' || byte == b'}' || byte == b']' {
                        self.current_key = None;
                        self.mode = Mode::Start;
                        if byte == b'}' || byte == b']' {
                            self.done = true;
                        }
                    }
                    i += 1;
                }
                Mode::ValueStart => {
                    if byte == b'}' || byte == b']' {
                        self.done = true;
                    } else {
                        let key = self.current_key.take();
                        self.begin_value(absolute, key);
                        self.consume_value_start(byte);
                    }
                    i += 1;
                }
                Mode::Value => {
                    match byte {
                        b'"' => self.in_string = true,
                        b'{' | b'[' => {
                            self.depth = self.depth.saturating_add(1);
                        }
                        b'}' | b']' => {
                            if self.depth > 0 {
                                self.depth -= 1;
                            } else {
                                self.emit(absolute, on_child);
                                self.mode = Mode::Done;
                                self.done = true;
                            }
                        }
                        b',' if self.depth == 0 => {
                            self.emit(absolute, on_child);
                            self.mode = Mode::Start;
                        }
                        _ => {}
                    }
                    i += 1;
                }
                Mode::Done => {
                    i += 1;
                }
            }
        }
    }

    fn finish<F>(&mut self, total_len: u64, on_child: &mut F)
    where
        F: FnMut(Option<String>, NodeSpan),
    {
        if !self.done && self.mode == Mode::Value && total_len > self.child_start {
            self.emit(total_len, on_child);
        }
        self.done = true;
    }

    fn begin_value(&mut self, absolute: u64, key: Option<String>) {
        self.child_start = absolute;
        self.current_key = key;
        self.mode = Mode::Value;
    }

    fn consume_value_start(&mut self, byte: u8) {
        match byte {
            b'"' => self.in_string = true,
            b'{' | b'[' => self.depth = 1,
            _ => {}
        }
    }

    fn emit<F>(&mut self, end: u64, on_child: &mut F)
    where
        F: FnMut(Option<String>, NodeSpan),
    {
        if end > self.child_start {
            let span = NodeSpan {
                start: self.child_start,
                end,
            };
            on_child(self.current_key.take(), span);
        } else {
            self.current_key = None;
        }
    }

    fn finish_key(&mut self) {
        let raw = std::mem::take(&mut self.key_raw);
        self.current_key = parse_json_string(&raw).ok();
        self.mode = Mode::AfterKey;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outline(bytes: &[u8]) -> Outline {
        outline_from_bytes(bytes, 0, 1000)
    }

    fn keys(outline: &Outline) -> Vec<Option<&str>> {
        outline
            .children
            .iter()
            .map(|child| child.key.as_deref())
            .collect()
    }

    fn texts<'a>(bytes: &'a [u8], outline: &'a Outline) -> Vec<&'a str> {
        outline
            .children
            .iter()
            .map(|child| {
                std::str::from_utf8(&bytes[child.span.start as usize..child.span.end as usize])
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn classifies_values() {
        assert_eq!(classify(b"  {\"a\":1}"), ValueKind::Object);
        assert_eq!(classify(b"[1]"), ValueKind::Array);
        assert_eq!(classify(b" \"x\" "), ValueKind::String);
        assert_eq!(classify(b"-12.5e3"), ValueKind::Number);
        assert_eq!(classify(b"true"), ValueKind::Bool);
        assert_eq!(classify(b"null"), ValueKind::Null);
        assert_eq!(classify(b"oops"), ValueKind::Invalid);
        assert_eq!(classify(b"   "), ValueKind::Invalid);
    }

    #[test]
    fn outlines_an_object_with_keys() {
        let json = br#"{"a":1,"b":[true,null,"x"],"c":{"d":2}}"#;
        let outline = outline(json);

        assert_eq!(keys(&outline), vec![Some("a"), Some("b"), Some("c")]);
        assert_eq!(
            texts(json, &outline),
            vec!["1", r#"[true,null,"x"]"#, r#"{"d":2}"#]
        );
        assert!(!outline.truncated);
    }

    #[test]
    fn outlines_an_array() {
        let json = br#"[1, {"a":2}, [3,4], "s"]"#;
        let outline = outline(json);

        assert_eq!(keys(&outline), vec![None, None, None, None]);
        assert_eq!(
            texts(json, &outline),
            vec!["1", r#"{"a":2}"#, "[3,4]", r#""s""#]
        );
    }

    #[test]
    fn commas_and_brackets_inside_strings_are_ignored() {
        let json = br#"["a,b", "c]d", {"e": "f,g"}]"#;
        let outline = outline(json);
        assert_eq!(outline.len(), 3);
        assert_eq!(texts(json, &outline)[0], r#""a,b""#);
    }

    #[test]
    fn escapes_in_keys_and_values_are_handled() {
        let json = br#"{"a\"b": "c\\d"}"#;
        let outline = outline(json);
        assert_eq!(keys(&outline), vec![Some("a\"b")]);
        assert_eq!(texts(json, &outline), vec![r#""c\\d""#]);
    }

    #[test]
    fn an_empty_container_has_no_children() {
        assert!(outline(b"{}").is_empty());
        assert!(outline(b"[ ]").is_empty());
    }

    #[test]
    fn the_child_limit_marks_the_outline_truncated() {
        let json = b"[1,2,3,4,5]";
        let outline = outline_from_bytes(json, 0, 2);
        assert_eq!(outline.len(), 2);
        assert!(outline.truncated);
    }

    #[test]
    fn display_text_unescapes_strings() {
        assert_eq!(display_text(ValueKind::String, br#""a\nb""#), "\"a\nb\"");
        assert_eq!(display_text(ValueKind::Number, b" 42 "), "42");
        assert_eq!(display_text(ValueKind::Object, b"{}"), "{ … }");
    }

    #[test]
    fn member_value_start_skips_the_key() {
        let bytes = br#""name"  :  {"a":1}"#;
        assert_eq!(member_value_start(bytes), Some(11));
        assert_eq!(member_value_start(b"no colon here"), None);
        // A colon inside a string must not count.
        assert_eq!(member_value_start(br#""a:b": 5"#), Some(7));
    }

    #[test]
    fn preview_text_collapses_whitespace() {
        assert_eq!(preview_text(b"  {\n  \"a\": 1 }  ", 40), "{ \"a\": 1 }");
    }

    #[test]
    fn streaming_outline_matches_the_in_memory_outline() {
        let json = br#"{"a":[1,2],"b":{"c":"x,y"},"d":null}"#;
        let expected = outline(json);

        let source: SharedSource = crate::test_support::MemorySource::shared(json.to_vec());
        let span = RecordSpan {
            start: 0,
            end: json.len() as u64,
            incomplete: false,
        };
        for chunk_size in 1..=7 {
            let streamed = outline_from_file(&source, span, 1000, chunk_size).unwrap();
            assert_eq!(streamed, expected, "chunk size {chunk_size}");
        }
    }
}
