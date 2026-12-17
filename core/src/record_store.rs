//! Record cache with a byte budget, large-record handling and lazy children.
//!
//! The store is per tab. It reads records on demand, keeps the ones that were
//! recently used and frees the least recently used record when the byte budget
//! is exceeded. Records pinned as visible are never freed.
//!
//! Records larger than a configurable threshold (1 MiB by default) are not
//! loaded. They are represented by their size and expanded one level at a time
//! straight from the file, so a 500 MB record can be inspected without ever
//! being held in memory.

use std::collections::{HashMap, HashSet};
use std::io;
use std::mem::size_of;
use std::sync::Arc;

use crate::file_source::SharedSource;
use crate::memory::ByteBudget;
use crate::scanner::{RecordSpan, RootKind};
use crate::value::{self, NodeSpan, Outline, ValueKind};

/// Records larger than this are not loaded into memory (1 MiB).
pub const DEFAULT_LARGE_RECORD_THRESHOLD: u64 = 1024 * 1024;

/// Maximum number of children kept per expanded node.
pub const DEFAULT_OUTLINE_LIMIT: usize = 100_000;

/// Fixed cost charged for each cached record on top of its data.
const ENTRY_OVERHEAD: u64 = 96;

/// Bytes read from a large record to classify it.
const HEAD_BYTES: usize = 256;

/// Longest preview stored for the record list.
const MAX_PREVIEW_CHARS: usize = 120;

/// Settings that affect how records are cached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreConfig {
    /// Records above this size are collapsed and streamed on expansion.
    pub large_record_threshold: u64,
    /// Maximum number of children kept when a container is expanded.
    pub outline_child_limit: usize,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            large_record_threshold: DEFAULT_LARGE_RECORD_THRESHOLD,
            outline_child_limit: DEFAULT_OUTLINE_LIMIT,
        }
    }
}

/// Everything the record list needs to draw one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordSummary {
    /// Record number, counted from zero.
    pub number: u64,
    /// Kind of the record's value.
    pub kind: ValueKind,
    /// Size of the record in bytes.
    pub size: u64,
    /// Short one-line preview.
    pub preview: String,
    /// True when the record is too large to load and must be expanded.
    pub collapsed: bool,
    /// True when the record does not look like valid JSON.
    pub broken: bool,
    /// True when the file ended in the middle of this record.
    pub incomplete: bool,
}

#[derive(Debug)]
struct Entry {
    span: RecordSpan,
    accounted: u64,
    last_used: u64,
    summary: RecordSummary,
    data: EntryData,
    outlines: HashMap<u64, Arc<Outline>>,
}

#[derive(Debug)]
enum EntryData {
    /// Too large to load; expand from the file instead.
    Collapsed,
    /// Loaded bytes, plus a note when the record looks broken.
    Loaded {
        bytes: Vec<u8>,
        broken: Option<String>,
    },
    /// Could not be represented at all (for example an empty record).
    Failed { message: String },
}

impl EntryData {
    fn bytes(&self) -> Option<&[u8]> {
        match self {
            EntryData::Loaded { bytes, .. } => Some(bytes),
            _ => None,
        }
    }
}

/// Byte-budgeted cache of records.
pub struct RecordStore {
    source: SharedSource,
    budget: ByteBudget,
    config: StoreConfig,
    root: RootKind,
    entries: HashMap<u64, Entry>,
    visible: HashSet<u64>,
    clock: u64,
}

impl std::fmt::Debug for RecordStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordStore")
            .field("entries", &self.entries.len())
            .field("visible", &self.visible.len())
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

impl RecordStore {
    /// Creates a store with default settings and the given memory limit.
    pub fn new(source: SharedSource, budget_bytes: u64) -> Self {
        Self::with_config(source, budget_bytes, StoreConfig::default())
    }

    /// Creates a store with explicit settings.
    pub fn with_config(source: SharedSource, budget_bytes: u64, config: StoreConfig) -> Self {
        Self {
            source,
            budget: ByteBudget::new(budget_bytes),
            config,
            root: RootKind::Empty,
            entries: HashMap::new(),
            visible: HashSet::new(),
            clock: 0,
        }
    }

    /// Tells the store what the root of the file is, so that object records
    /// (which include their key) are classified and expanded by value.
    pub fn set_root_kind(&mut self, root: RootKind) {
        self.root = root;
    }

    /// Current settings.
    pub fn config(&self) -> StoreConfig {
        self.config
    }

    /// Replaces the settings. Existing cached records stay until they are
    /// evicted; new loads use the new limits.
    pub fn set_config(&mut self, config: StoreConfig) {
        self.config = config;
        self.make_room();
    }

    /// Memory limit in bytes.
    pub fn budget_limit(&self) -> u64 {
        self.budget.limit()
    }

    /// Changes the memory limit and evicts until it is respected, if possible.
    pub fn set_budget_limit(&mut self, bytes: u64) {
        self.budget.set_limit(bytes);
        self.make_room();
    }

    /// Bytes currently accounted for.
    pub fn used_bytes(&self) -> u64 {
        self.budget.used()
    }

    /// Number of records currently cached.
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// True when the record is cached.
    pub fn is_loaded(&self, number: u64) -> bool {
        self.entries.contains_key(&number)
    }

    /// Summary of a cached record, without loading anything.
    pub fn summary_cached(&self, number: u64) -> Option<RecordSummary> {
        self.entries.get(&number).map(|entry| entry.summary.clone())
    }

    /// Summaries of all cached records, used to snapshot an inactive tab
    /// without touching the disk.
    pub fn cached_summaries(&self) -> Vec<(u64, RecordSummary)> {
        self.entries
            .iter()
            .map(|(number, entry)| (*number, entry.summary.clone()))
            .collect()
    }

    /// Marks records as visible. Visible records are never evicted.
    pub fn pin_visible(&mut self, records: impl IntoIterator<Item = u64>) {
        self.visible = records.into_iter().collect();
        self.make_room();
    }

    /// Removes one record from the cache. If it is visible it may be loaded
    /// again on the next request.
    pub fn release_record(&mut self, number: u64) {
        self.remove(number);
    }

    /// Drops every cached record and releases all accounted bytes.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.visible.clear();
        self.budget.reset();
        self.clock = 0;
    }

    /// Summary used to draw a record row. Loads the record if needed.
    pub fn summary(&mut self, number: u64, span: RecordSpan) -> io::Result<RecordSummary> {
        self.ensure(number, span)?;
        Ok(match self.entries.get(&number) {
            Some(entry) => entry.summary.clone(),
            None => Self::fallback_summary(number, span),
        })
    }

    /// Prefetches records in the background window. Each record is loaded and
    /// cached; the cache may evict older prefetched records.
    pub fn prefetch(
        &mut self,
        records: impl IntoIterator<Item = (u64, RecordSpan)>,
    ) -> io::Result<()> {
        for (number, span) in records {
            self.ensure(number, span)?;
        }
        Ok(())
    }

    /// Byte range of the record's value.
    ///
    /// For an object-root file the record text includes its key; this method
    /// skips it so callers can classify or display just the value.
    pub fn root_span(&mut self, number: u64, span: RecordSpan) -> io::Result<NodeSpan> {
        self.ensure(number, span)?;
        self.root_node(number, span)
    }

    /// Outline of the record's own value. `None` for scalars.
    pub fn root_outline(
        &mut self,
        number: u64,
        span: RecordSpan,
    ) -> io::Result<Option<Arc<Outline>>> {
        self.ensure(number, span)?;
        let node = self.root_node(number, span)?;
        if let Some(outline) = self.cached_outline(number, node.start) {
            return Ok(Some(outline));
        }
        self.build_outline(number, span, node)
    }

    /// Outline of one child of a record. `None` when the node is not a
    /// container. Expanding is lazy: only this node's direct children are
    /// produced.
    pub fn expand(
        &mut self,
        number: u64,
        span: RecordSpan,
        node: NodeSpan,
    ) -> io::Result<Option<Arc<Outline>>> {
        self.ensure(number, span)?;
        if let Some(outline) = self.cached_outline(number, node.start) {
            return Ok(Some(outline));
        }
        self.build_outline(number, span, node)
    }

    /// Kind of one node, read from a short prefix.
    pub fn node_kind(
        &mut self,
        number: u64,
        span: RecordSpan,
        node: NodeSpan,
    ) -> io::Result<ValueKind> {
        self.ensure(number, span)?;
        self.kind_of(number, span, node)
    }

    /// Display text for one node value.
    ///
    /// For a cached record the exact bytes are used. For a collapsed record at
    /// most `max_bytes` are read from the file.
    pub fn node_text(
        &mut self,
        number: u64,
        span: RecordSpan,
        node: NodeSpan,
        max_bytes: usize,
    ) -> io::Result<String> {
        self.ensure(number, span)?;
        let kind = self.kind_of(number, span, node)?;

        let text = match self.entries.get(&number).map(|entry| &entry.data) {
            Some(EntryData::Loaded { bytes, .. }) => match Self::slice(bytes, span, node) {
                Some(slice) => {
                    let take = slice.len().min(max_bytes.max(1));
                    value::display_text(kind, &slice[..take])
                }
                None => String::new(),
            },
            Some(EntryData::Collapsed) => {
                let take = usize::try_from(node.len())
                    .unwrap_or(usize::MAX)
                    .min(max_bytes);
                let bytes = self.read_at_most(node.start, take)?;
                value::display_text(kind, &bytes)
            }
            _ => String::new(),
        };

        Ok(text)
    }

    /// Exact JSON text of one node, used by the copy buttons.
    ///
    /// Containers are returned verbatim, including every nested object and
    /// array. Values larger than `max_bytes` are rejected instead of being
    /// silently truncated, so a copied object is always complete.
    pub fn node_copy_text(
        &mut self,
        number: u64,
        span: RecordSpan,
        node: NodeSpan,
        max_bytes: usize,
    ) -> io::Result<String> {
        self.ensure(number, span)?;
        let kind = self.kind_of(number, span, node)?;
        if !kind.is_container() {
            return self.node_text(number, span, node, max_bytes);
        }

        let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        if node.len() > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "this value is too large to copy ({} bytes, limit {max_bytes} bytes)",
                    node.len()
                ),
            ));
        }

        let bytes = match self.entries.get(&number).map(|entry| &entry.data) {
            Some(EntryData::Loaded { bytes, .. }) => {
                Self::slice(bytes, span, node).map(|slice| slice.to_vec())
            }
            Some(EntryData::Collapsed) => {
                let take = usize::try_from(node.len()).unwrap_or(0);
                Some(self.read_at_most(node.start, take)?)
            }
            _ => None,
        };
        let Some(bytes) = bytes else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the value is no longer available",
            ));
        };
        Ok(String::from_utf8_lossy(bytes.trim_ascii()).into_owned())
    }

    /// Exact raw text of one record, including the key for an object-root file.
    ///
    /// Used by the in-panel editor. Records larger than `max_bytes` and records
    /// that are not valid UTF-8 are rejected with a clear error instead of
    /// being truncated, because saving truncated text would corrupt the file.
    pub fn record_text(&self, span: RecordSpan, max_bytes: usize) -> io::Result<String> {
        let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        if span.len() > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "this record is too large to edit ({} bytes, limit {max_bytes} bytes)",
                    span.len()
                ),
            ));
        }
        let len = usize::try_from(span.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "this record is too large to edit on this machine",
            )
        })?;
        let mut bytes = vec![0u8; len];
        self.source.read_exact_at(span.start, &mut bytes)?;
        String::from_utf8(bytes).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "this record is not valid UTF-8 and cannot be edited as text",
            )
        })
    }

    fn fallback_summary(number: u64, span: RecordSpan) -> RecordSummary {
        RecordSummary {
            number,
            kind: ValueKind::Invalid,
            size: span.len(),
            preview: String::new(),
            collapsed: false,
            broken: true,
            incomplete: span.incomplete,
        }
    }

    fn ensure(&mut self, number: u64, span: RecordSpan) -> io::Result<()> {
        let reload = match self.entries.get(&number) {
            Some(entry) => entry.span != span,
            None => true,
        };
        if reload {
            self.remove(number);
            self.load(number, span)?;
        }
        self.touch(number);
        Ok(())
    }

    fn load(&mut self, number: u64, span: RecordSpan) -> io::Result<()> {
        let size = span.len();

        if size == 0 {
            let entry = Entry {
                span,
                accounted: 0,
                last_used: 0,
                summary: RecordSummary {
                    number,
                    kind: ValueKind::Invalid,
                    size,
                    preview: String::new(),
                    collapsed: false,
                    broken: true,
                    incomplete: span.incomplete,
                },
                data: EntryData::Failed {
                    message: "empty record".to_string(),
                },
                outlines: HashMap::new(),
            };
            self.insert(number, entry);
            return Ok(());
        }

        let small = usize::try_from(size)
            .map(|bytes| size <= self.config.large_record_threshold && bytes > 0)
            .unwrap_or(false);

        if small {
            let mut bytes = vec![0u8; size as usize];
            self.source.read_exact_at(span.start, &mut bytes)?;
            let kind = self.classify_record(&bytes);
            let broken = kind == ValueKind::Invalid;
            let entry = Entry {
                span,
                accounted: 0,
                last_used: 0,
                summary: RecordSummary {
                    number,
                    kind,
                    size,
                    preview: value::preview_text(&bytes, MAX_PREVIEW_CHARS),
                    collapsed: false,
                    broken,
                    incomplete: span.incomplete,
                },
                data: EntryData::Loaded {
                    bytes,
                    broken: broken.then(|| "record does not look like valid JSON".to_string()),
                },
                outlines: HashMap::new(),
            };
            self.insert(number, entry);
        } else {
            let head = self.read_at_most(span.start, HEAD_BYTES)?;
            let kind = self.classify_record(&head);
            let entry = Entry {
                span,
                accounted: 0,
                last_used: 0,
                summary: RecordSummary {
                    number,
                    kind,
                    size,
                    preview: format!("{} · {} (expand to view)", kind.label(), human_size(size)),
                    collapsed: true,
                    broken: kind == ValueKind::Invalid,
                    incomplete: span.incomplete,
                },
                data: EntryData::Collapsed,
                outlines: HashMap::new(),
            };
            self.insert(number, entry);
        }

        Ok(())
    }

    fn classify_record(&self, bytes: &[u8]) -> ValueKind {
        if self.root == RootKind::Object {
            if let Some(start) = value::member_value_start(bytes) {
                return value::classify(&bytes[start..]);
            }
        }
        value::classify(bytes)
    }

    fn cached_outline(&self, number: u64, node_start: u64) -> Option<Arc<Outline>> {
        self.entries
            .get(&number)
            .and_then(|entry| entry.outlines.get(&node_start))
            .cloned()
    }

    fn build_outline(
        &mut self,
        number: u64,
        span: RecordSpan,
        node: NodeSpan,
    ) -> io::Result<Option<Arc<Outline>>> {
        let kind = self.kind_of(number, span, node)?;
        if !kind.is_container() {
            return Ok(None);
        }

        let outline = match self.entries.get(&number) {
            Some(Entry {
                data: EntryData::Loaded { bytes, .. },
                ..
            }) => match Self::slice(bytes, span, node) {
                Some(slice) => {
                    value::outline_from_bytes(slice, node.start, self.config.outline_child_limit)
                }
                None => Outline::default(),
            },
            Some(Entry {
                data: EntryData::Collapsed,
                ..
            }) => {
                let node_span = RecordSpan {
                    start: node.start,
                    end: node.end,
                    incomplete: false,
                };
                value::outline_from_file(
                    &self.source,
                    node_span,
                    self.config.outline_child_limit,
                    crate::file_source::DEFAULT_CHUNK_SIZE,
                )?
            }
            _ => return Ok(None),
        };

        let outline = Arc::new(outline);
        if let Some(entry) = self.entries.get_mut(&number) {
            entry.outlines.insert(node.start, outline.clone());
        }
        self.reaccount(number);
        self.make_room();
        Ok(Some(outline))
    }

    fn root_node(&self, number: u64, span: RecordSpan) -> io::Result<NodeSpan> {
        if self.root != RootKind::Object {
            return Ok(NodeSpan {
                start: span.start,
                end: span.end,
            });
        }

        let offset = match self
            .entries
            .get(&number)
            .and_then(|entry| entry.data.bytes())
        {
            Some(bytes) => value::member_value_start(bytes),
            None => {
                let head = self.read_at_most(span.start, 4096)?;
                value::member_value_start(&head)
            }
        };

        match offset {
            Some(index) if span.start + index as u64 <= span.end => Ok(NodeSpan {
                start: span.start + index as u64,
                end: span.end,
            }),
            _ => Ok(NodeSpan {
                start: span.start,
                end: span.end,
            }),
        }
    }

    fn kind_of(&self, number: u64, span: RecordSpan, node: NodeSpan) -> io::Result<ValueKind> {
        match self.entries.get(&number).map(|entry| &entry.data) {
            Some(EntryData::Loaded { bytes, .. }) => match Self::slice(bytes, span, node) {
                Some(slice) => Ok(value::classify(slice)),
                None => Ok(ValueKind::Invalid),
            },
            Some(EntryData::Collapsed) => {
                let head = self.read_at_most(node.start, HEAD_BYTES)?;
                Ok(value::classify(&head))
            }
            _ => Ok(ValueKind::Invalid),
        }
    }

    fn slice(bytes: &[u8], span: RecordSpan, node: NodeSpan) -> Option<&[u8]> {
        let start = node.start.checked_sub(span.start)?;
        let end = node.end.checked_sub(span.start)?;
        if end < start {
            return None;
        }
        let start = usize::try_from(start).ok()?;
        let end = usize::try_from(end).ok()?;
        bytes.get(start..end)
    }

    fn read_at_most(&self, offset: u64, max_bytes: usize) -> io::Result<Vec<u8>> {
        let len = self.source.len()?;
        if offset >= len || max_bytes == 0 {
            return Ok(Vec::new());
        }
        let want = usize::try_from((len - offset).min(max_bytes as u64)).unwrap_or(0);
        let mut buf = vec![0u8; want];
        self.source.read_exact_at(offset, &mut buf)?;
        Ok(buf)
    }

    fn insert(&mut self, number: u64, mut entry: Entry) {
        entry.accounted = Self::accounted(&entry);
        self.clock = self.clock.saturating_add(1);
        entry.last_used = self.clock;
        self.budget.reserve(entry.accounted);
        self.entries.insert(number, entry);
        self.make_room_except(Some(number));
    }

    fn touch(&mut self, number: u64) {
        self.clock = self.clock.saturating_add(1);
        if let Some(entry) = self.entries.get_mut(&number) {
            entry.last_used = self.clock;
        }
    }

    fn remove(&mut self, number: u64) {
        if let Some(entry) = self.entries.remove(&number) {
            self.budget.release(entry.accounted);
        }
    }

    fn reaccount(&mut self, number: u64) {
        let new_total = match self.entries.get(&number) {
            Some(entry) => Self::accounted(entry),
            None => return,
        };
        let old_total = match self.entries.get(&number) {
            Some(entry) => entry.accounted,
            None => return,
        };
        if new_total == old_total {
            return;
        }
        self.budget.release(old_total);
        self.budget.reserve(new_total);
        if let Some(entry) = self.entries.get_mut(&number) {
            entry.accounted = new_total;
        }
    }

    fn make_room(&mut self) {
        self.make_room_except(None);
    }

    fn make_room_except(&mut self, keep: Option<u64>) {
        while self.budget.over_budget() {
            let victim = self
                .entries
                .iter()
                .filter(|(number, _)| !self.visible.contains(*number) && Some(**number) != keep)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(number, _)| *number);

            match victim {
                Some(number) => self.remove(number),
                None => break,
            }
        }
    }

    fn accounted(entry: &Entry) -> u64 {
        let mut total = ENTRY_OVERHEAD + entry.summary.preview.len() as u64;
        total = total.saturating_add(
            entry
                .outlines
                .values()
                .map(|outline| Self::outline_bytes(outline))
                .sum::<u64>(),
        );
        total = total.saturating_add(match &entry.data {
            EntryData::Collapsed => 0,
            EntryData::Loaded { bytes, broken } => {
                bytes.len() as u64 + broken.as_ref().map(|text| text.len() as u64).unwrap_or(0)
            }
            EntryData::Failed { message } => message.len() as u64,
        });
        total
    }

    fn outline_bytes(outline: &Outline) -> u64 {
        (size_of::<NodeSpan>() as u64)
            .saturating_mul(outline.children.len() as u64)
            .saturating_add(32)
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::Scanner;
    use crate::test_support::MemorySource;

    fn spans(json: &[u8]) -> Vec<RecordSpan> {
        let mut scanner = Scanner::new();
        let mut spans = Vec::new();
        scanner.feed(0, json, &mut |span| spans.push(span));
        scanner.finish(json.len() as u64, &mut |span| spans.push(span));
        spans
    }

    fn array_store(json: &[u8]) -> (RecordStore, Vec<RecordSpan>) {
        let spans = spans(json);
        let store = RecordStore::new(MemorySource::shared(json.to_vec()), 1_000_000);
        (store, spans)
    }

    #[test]
    fn summarises_a_small_record() {
        let json = br#"[{"a":1,"b":[true,null,"x"]},{"c":2}]"#;
        let (mut store, spans) = array_store(json);
        let summary = store.summary(0, spans[0]).unwrap();

        assert_eq!(summary.number, 0);
        assert_eq!(summary.kind, ValueKind::Object);
        assert_eq!(summary.size, spans[0].len());
        assert!(!summary.collapsed);
        assert!(!summary.broken);
        assert!(summary.preview.starts_with("{\"a\":1"));
    }

    #[test]
    fn expands_containers_one_level_at_a_time() {
        let json = br#"[{"a":1,"b":[true,null,"x"]},{"c":2}]"#;
        let (mut store, spans) = array_store(json);

        let root = store.root_outline(0, spans[0]).unwrap().unwrap();
        assert_eq!(root.len(), 2);
        assert_eq!(root.children[0].key.as_deref(), Some("a"));
        assert_eq!(root.children[1].key.as_deref(), Some("b"));

        let nested = store
            .expand(0, spans[0], root.children[1].span)
            .unwrap()
            .unwrap();
        assert_eq!(nested.len(), 3);
        assert!(nested.children.iter().all(|child| child.key.is_none()));

        assert_eq!(
            store
                .node_text(0, spans[0], root.children[0].span, 64)
                .unwrap(),
            "1"
        );
        assert_eq!(
            store
                .node_text(0, spans[0], nested.children[2].span, 64)
                .unwrap(),
            "\"x\""
        );
    }

    #[test]
    fn copy_text_includes_nested_objects_and_arrays() {
        let json = br#"[{"user":{"name":"Ada","tags":[1,{"deep":true}]},"n":5}]"#;
        let (mut store, spans) = array_store(json);
        let root = store.root_outline(0, spans[0]).unwrap().unwrap();
        let user = root.children[0].span;

        assert_eq!(
            store.node_copy_text(0, spans[0], user, 4096).unwrap(),
            r#"{"name":"Ada","tags":[1,{"deep":true}]}"#
        );
        assert_eq!(
            store
                .node_copy_text(0, spans[0], root.children[1].span, 4096)
                .unwrap(),
            "5"
        );
    }

    #[test]
    fn copy_text_rejects_a_container_above_the_limit() {
        let json = br#"[{"a":{"nested":[1,2,3]}}]"#;
        let (mut store, spans) = array_store(json);
        let root = store.root_outline(0, spans[0]).unwrap().unwrap();
        let nested = root.children[0].span;

        let error = store.node_copy_text(0, spans[0], nested, 8).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("too large to copy"));
    }

    #[test]
    fn record_text_returns_the_exact_span_and_enforces_limits() {
        let json = br#"[{"a":1},{"b":"text"}]"#;
        let (store, array_spans) = array_store(json);
        assert_eq!(
            store.record_text(array_spans[1], 64).unwrap(),
            r#"{"b":"text"}"#
        );

        let error = store.record_text(array_spans[1], 4).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("too large to edit"));

        let json = br#"{"name":"Ada","n":1}"#;
        let object_spans = spans(json);
        let mut store = RecordStore::new(MemorySource::shared(json.to_vec()), 1_000_000);
        store.set_root_kind(RootKind::Object);
        assert_eq!(
            store.record_text(object_spans[0], 64).unwrap(),
            r#""name":"Ada""#
        );
    }

    #[test]
    fn large_records_are_collapsed_and_streamed() {
        let json = br#"[{"a":1,"b":[true,null,"x"]}]"#;
        let spans = spans(json);
        let config = StoreConfig {
            large_record_threshold: 4,
            outline_child_limit: 1000,
        };
        let mut store =
            RecordStore::with_config(MemorySource::shared(json.to_vec()), 1_000_000, config);

        let summary = store.summary(0, spans[0]).unwrap();
        assert!(summary.collapsed);
        assert!(summary.preview.contains("expand to view"));

        let root = store.root_outline(0, spans[0]).unwrap().unwrap();
        assert_eq!(root.len(), 2);
        let nested = store
            .expand(0, spans[0], root.children[1].span)
            .unwrap()
            .unwrap();
        assert_eq!(nested.len(), 3);
        assert_eq!(
            store
                .node_text(0, spans[0], nested.children[0].span, 64)
                .unwrap(),
            "true"
        );
        assert_eq!(
            store
                .node_copy_text(0, spans[0], root.children[1].span, 64)
                .unwrap(),
            r#"[true,null,"x"]"#
        );
    }

    #[test]
    fn object_root_records_are_classified_by_value() {
        let json = br#"{"user":{"name":"Ada","tags":[1,2]},"n":5}"#;
        let spans = spans(json);
        let mut store = RecordStore::new(MemorySource::shared(json.to_vec()), 1_000_000);
        store.set_root_kind(RootKind::Object);

        let user = store.summary(0, spans[0]).unwrap();
        assert_eq!(user.kind, ValueKind::Object);
        assert_eq!(
            user.preview.as_str(),
            "\"user\":{\"name\":\"Ada\",\"tags\":[1,2]}"
        );

        let outline = store.root_outline(0, spans[0]).unwrap().unwrap();
        assert_eq!(outline.len(), 2);
        assert_eq!(outline.children[0].key.as_deref(), Some("name"));

        let number = store.summary(1, spans[1]).unwrap();
        assert_eq!(number.kind, ValueKind::Number);
        assert!(store.root_outline(1, spans[1]).unwrap().is_none());
    }

    #[test]
    fn visible_records_survive_eviction() {
        let json = br#"[{"a":1},{"b":2}]"#;
        let (mut store, spans) = array_store(json);

        store.summary(0, spans[0]).unwrap();
        store.summary(1, spans[1]).unwrap();
        assert_eq!(store.entry_count(), 2);

        store.pin_visible([1]);
        store.set_budget_limit(0);

        assert!(store.is_loaded(1));
        assert!(!store.is_loaded(0));
        assert!(store.used_bytes() > 0);

        store.clear();
        assert_eq!(store.entry_count(), 0);
        assert_eq!(store.used_bytes(), 0);
    }

    #[test]
    fn broken_and_empty_records_are_flagged() {
        let json = br#"[oops]"#;
        let spans = spans(json);
        let mut store = RecordStore::new(MemorySource::shared(json.to_vec()), 1_000_000);

        let summary = store.summary(0, spans[0]).unwrap();
        assert!(summary.broken);
        assert_eq!(summary.kind, ValueKind::Invalid);

        let empty = RecordSpan {
            start: 2,
            end: 2,
            incomplete: false,
        };
        let summary = store.summary(99, empty).unwrap();
        assert!(summary.broken);
        assert_eq!(summary.size, 0);
    }
}
