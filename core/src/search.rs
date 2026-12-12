//! Streaming, cancellable search with Find Next.
//!
//! Search walks records in file order, starting from a record number. For each
//! record it first looks at the raw bytes (the cheap prefilter) and then, for
//! records small enough to hold, verifies the key and value rules with the
//! same lazy outline helpers the viewer uses.
//!
//! The job never builds a result list: it stops at the first hit, reports it,
//! and the UI starts a new job from the following record when the user presses
//! Find Next. Records above [`SearchConfig::max_in_memory_record`] are matched
//! on their raw bytes only, so a 500 MB record can still be searched without
//! being loaded.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use memchr::memmem;
use rayon::prelude::*;
use rayon::ThreadPool;

use crate::chunk_reader::ChunkReader;
use crate::file_source::{SharedSource, DEFAULT_CHUNK_SIZE};
use crate::index::SparseIndex;
use crate::scanner::{RecordSpan, RootKind, Scanner};
use crate::value::{self, ValueKind};

/// Deepest nesting searched inside one record.
const MAX_DEPTH: usize = 64;

/// Maximum number of children examined per container while matching.
const MAX_CHILDREN: usize = 100_000;

/// Longest preview attached to a hit.
const MAX_PREVIEW_CHARS: usize = 120;

/// What the user is looking for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchQuery {
    /// Text to find in keys and/or values.
    pub text: String,
    /// Optional attribute name. When set, only members with this key are
    /// considered, and both the key and the value must match.
    pub key: Option<String>,
    /// Match case exactly when true.
    pub case_sensitive: bool,
    /// Require the whole key/value to equal the search text, instead of a
    /// substring match.
    pub exact: bool,
    /// Only search attribute names.
    pub key_only: bool,
    /// Only search values.
    pub value_only: bool,
}

impl SearchQuery {
    /// True when the query contains nothing to search for.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.key.as_deref().unwrap_or("").is_empty()
    }
}

/// Settings for one search run.
#[derive(Debug, Clone, Copy)]
pub struct SearchConfig {
    /// Generation ID, used to drop stale events.
    pub generation: u64,
    /// First record to examine. For a forward search this is the first record
    /// at or after the cursor; for a backward search it is the first record
    /// searched while moving toward record zero.
    pub start_record: u64,
    /// Search backwards from `start_record` instead of forwards.
    pub backward: bool,
    /// Bytes read per chunk.
    pub chunk_size: usize,
    /// Minimum time between two progress events.
    pub progress_interval: Duration,
    /// Number of worker threads used to verify records. `0` or `1` keeps the
    /// search on one thread.
    pub threads: usize,
    /// Records at or below this size are loaded and matched structurally.
    /// Larger records are matched on raw bytes only.
    pub max_in_memory_record: u64,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            generation: 0,
            start_record: 0,
            backward: false,
            chunk_size: DEFAULT_CHUNK_SIZE,
            progress_interval: Duration::from_millis(150),
            threads: 0,
            max_in_memory_record: 16 * 1024 * 1024,
        }
    }
}

/// Progress of one search run.
#[derive(Debug, Clone, Copy)]
pub struct SearchProgress {
    /// Generation of the run.
    pub generation: u64,
    /// Records examined so far.
    pub records_scanned: u64,
    /// Records that were known when the run started.
    pub records_total: u64,
    /// Bytes examined so far.
    pub bytes_scanned: u64,
    /// Time spent since the run started.
    pub elapsed: Duration,
    /// Hits found so far (zero or one, because Find Next stops at the first).
    pub hits: u64,
}

impl SearchProgress {
    /// Fraction of the known records examined, between 0 and 1.
    pub fn fraction(&self) -> f32 {
        if self.records_total == 0 {
            1.0
        } else {
            (self.records_scanned as f32 / self.records_total as f32).clamp(0.0, 1.0)
        }
    }

    /// Records examined per second.
    pub fn records_per_second(&self) -> f64 {
        let seconds = self.elapsed.as_secs_f64();
        if seconds > 0.0 {
            self.records_scanned as f64 / seconds
        } else {
            0.0
        }
    }
}

/// One match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    /// Record number, counted from zero.
    pub record: u64,
    /// Byte range of the record.
    pub span: RecordSpan,
    /// Short one-line preview.
    pub preview: String,
    /// True when the record was too large to verify structurally and only the
    /// raw bytes were searched.
    pub raw_match: bool,
}

/// Events sent by a search run.
#[derive(Debug, Clone)]
pub enum SearchEvent {
    /// The run started.
    Started {
        /// Generation of the run.
        generation: u64,
        /// Records known when the run started.
        records_total: u64,
    },
    /// Periodic progress report.
    Progress(SearchProgress),
    /// A match was found.
    Hit(SearchHit),
    /// The run reached the end without another hit.
    Finished(SearchProgress),
    /// The run was cancelled.
    Cancelled {
        /// Generation of the run.
        generation: u64,
    },
    /// The file could not be read.
    Failed {
        /// Generation of the run.
        generation: u64,
        /// Human-readable error message.
        message: String,
    },
}

/// Channel through which a search run reports events.
pub type SearchEventReceiver = Receiver<SearchEvent>;

/// Handle to a running search thread.
///
/// Dropping the handle cancels the run and waits for the thread to stop.
pub struct SearchHandle {
    generation: u64,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for SearchHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchHandle")
            .field("generation", &self.generation)
            .field("running", &self.is_running())
            .finish_non_exhaustive()
    }
}

impl SearchHandle {
    /// Starts a search on a new thread.
    pub fn start(
        source: SharedSource,
        index: SparseIndex,
        query: SearchQuery,
        config: SearchConfig,
    ) -> io::Result<(Self, SearchEventReceiver)> {
        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&cancel);
        let generation = config.generation;

        let handle = thread::Builder::new()
            .name("json-search".to_string())
            .spawn(move || run(source, index, query, config, sender, thread_cancel))?;

        Ok((
            Self {
                generation,
                cancel,
                handle: Some(handle),
            },
            receiver,
        ))
    }

    /// Generation ID of this run.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// True while the worker thread is alive.
    pub fn is_running(&self) -> bool {
        self.handle
            .as_ref()
            .map(|handle| !handle.is_finished())
            .unwrap_or(false)
    }

    /// Cancels the run and waits for the worker thread to stop.
    pub fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SearchHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn run(
    source: SharedSource,
    index: SparseIndex,
    query: SearchQuery,
    config: SearchConfig,
    events: Sender<SearchEvent>,
    cancel: Arc<AtomicBool>,
) {
    let generation = config.generation;
    let records_total = index.record_count();
    let started = Instant::now();
    let _ = events.send(SearchEvent::Started {
        generation,
        records_total,
    });

    let finish_empty = |events: &Sender<SearchEvent>, hits: u64, scanned: u64, bytes: u64| {
        let _ = events.send(SearchEvent::Finished(SearchProgress {
            generation,
            records_scanned: scanned,
            records_total,
            bytes_scanned: bytes,
            elapsed: started.elapsed(),
            hits,
        }));
    };

    if config.backward {
        run_backward(
            source,
            index,
            query,
            config,
            events,
            cancel,
            generation,
            records_total,
            started,
        );
        return;
    }

    if query.is_empty() || config.start_record >= records_total {
        finish_empty(&events, 0, 0, 0);
        return;
    }

    let Some((checkpoint_record, checkpoint_offset)) = index.checkpoint_for(config.start_record)
    else {
        finish_empty(&events, 0, 0, 0);
        return;
    };

    let end = index.bytes_scanned().max(checkpoint_offset);
    let root = index.root_kind();
    let mut scanner = Scanner::resume(root, checkpoint_offset);
    let mut reader = match ChunkReader::new(
        source.clone(),
        checkpoint_offset,
        end,
        config.chunk_size.max(1),
    ) {
        Ok(reader) => reader,
        Err(error) => {
            let _ = events.send(SearchEvent::Failed {
                generation,
                message: error.to_string(),
            });
            return;
        }
    };

    let threads = config.threads.max(1);
    let pool = if threads > 1 {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .ok()
    } else {
        None
    };
    // Verify in bounded slices, so a chunk holding millions of tiny records
    // cannot make the parallel result set huge. Slices are checked in order,
    // which keeps hits in file order.
    let slice_len = threads.saturating_mul(16).clamp(64, 8192);
    let check = CheckContext {
        pool: pool.as_ref(),
        source: &source,
        query: &query,
        root,
        max_in_memory: config.max_in_memory_record,
    };

    let mut record = checkpoint_record;
    let mut scanned = 0u64;
    let mut bytes_scanned = checkpoint_offset;
    let mut hit: Option<SearchHit> = None;
    let mut failure: Option<io::Error> = None;
    let mut last_progress = Instant::now();
    let mut pending: Vec<(u64, RecordSpan)> = Vec::new();

    loop {
        let chunk = match reader.next_chunk() {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(error) => {
                failure = Some(error);
                break;
            }
        };
        let chunk_offset = chunk.offset();
        let chunk_len = chunk.data().len() as u64;

        scanner.feed(chunk_offset, chunk.data(), &mut |span| {
            let number = record;
            record = record.saturating_add(1);
            if number < config.start_record || number >= records_total {
                return;
            }
            pending.push((number, span));
        });
        bytes_scanned = chunk_offset.saturating_add(chunk_len);

        if cancel.load(Ordering::Relaxed) {
            let _ = events.send(SearchEvent::Cancelled { generation });
            return;
        }

        match flush_pending(&mut pending, &check, slice_len, false) {
            Ok((found, examined)) => {
                scanned = scanned.saturating_add(examined);
                if let Some(found) = found {
                    hit = Some(found);
                    break;
                }
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }

        if cancel.load(Ordering::Relaxed) {
            let _ = events.send(SearchEvent::Cancelled { generation });
            return;
        }
        if last_progress.elapsed() >= config.progress_interval {
            last_progress = Instant::now();
            let _ = events.send(SearchEvent::Progress(SearchProgress {
                generation,
                records_scanned: scanned,
                records_total,
                bytes_scanned,
                elapsed: started.elapsed(),
                hits: 0,
            }));
        }
    }

    if let Some(error) = failure {
        let _ = events.send(SearchEvent::Failed {
            generation,
            message: error.to_string(),
        });
        return;
    }

    if cancel.load(Ordering::Relaxed) {
        let _ = events.send(SearchEvent::Cancelled { generation });
        return;
    }

    // A scalar root and the final record of an incomplete file are only
    // emitted by `finish`.
    if hit.is_none() {
        scanner.finish(end, &mut |span| {
            let number = record;
            record = record.saturating_add(1);
            if number < config.start_record || number >= records_total {
                return;
            }
            pending.push((number, span));
        });
        match flush_pending(&mut pending, &check, slice_len, false) {
            Ok((found, examined)) => {
                scanned = scanned.saturating_add(examined);
                hit = found;
            }
            Err(error) => {
                let _ = events.send(SearchEvent::Failed {
                    generation,
                    message: error.to_string(),
                });
                return;
            }
        }
    }

    let hits = u64::from(hit.is_some());
    if let Some(found) = hit {
        let _ = events.send(SearchEvent::Hit(found));
    }
    let _ = events.send(SearchEvent::Finished(SearchProgress {
        generation,
        records_scanned: scanned,
        records_total,
        bytes_scanned,
        elapsed: started.elapsed(),
        hits,
    }));
}

/// Records read in one backward-search batch.
const BACKWARD_BATCH: u64 = 4096;

#[allow(clippy::too_many_arguments)]
fn run_backward(
    source: SharedSource,
    index: SparseIndex,
    query: SearchQuery,
    config: SearchConfig,
    events: Sender<SearchEvent>,
    cancel: Arc<AtomicBool>,
    generation: u64,
    records_total: u64,
    started: Instant,
) {
    let finish_empty = |events: &Sender<SearchEvent>, hits: u64, scanned: u64, bytes: u64| {
        let _ = events.send(SearchEvent::Finished(SearchProgress {
            generation,
            records_scanned: scanned,
            records_total,
            bytes_scanned: bytes,
            elapsed: started.elapsed(),
            hits,
        }));
    };

    if query.is_empty() || records_total == 0 || config.start_record >= records_total {
        finish_empty(&events, 0, 0, 0);
        return;
    }

    let threads = config.threads.max(1);
    let pool = if threads > 1 {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .ok()
    } else {
        None
    };
    let slice_len = threads.saturating_mul(16).clamp(64, 8192);
    let root = index.root_kind();
    let check = CheckContext {
        pool: pool.as_ref(),
        source: &source,
        query: &query,
        root,
        max_in_memory: config.max_in_memory_record,
    };

    let mut end = config.start_record.min(records_total - 1);
    let mut scanned = 0u64;
    let mut bytes_scanned = 0u64;
    let mut hit: Option<SearchHit> = None;
    let mut failure: Option<io::Error> = None;
    let mut last_progress = Instant::now();

    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = events.send(SearchEvent::Cancelled { generation });
            return;
        }

        let start = end.saturating_sub(BACKWARD_BATCH - 1);
        let count =
            usize::try_from(end.saturating_sub(start).saturating_add(1)).unwrap_or(usize::MAX);
        let spans = match index.read_spans(&source, start, count) {
            Ok(spans) => spans,
            Err(error) => {
                failure = Some(error);
                break;
            }
        };
        if spans.is_empty() {
            break;
        }

        let mut pending: Vec<(u64, RecordSpan)> = spans
            .into_iter()
            .enumerate()
            .map(|(offset, span)| (start.saturating_add(offset as u64), span))
            .filter(|(number, _)| *number <= end)
            .collect();
        if pending.is_empty() {
            break;
        }
        let batch_bytes = pending
            .iter()
            .fold(0u64, |total, (_, span)| total.saturating_add(span.len()));

        match flush_pending(&mut pending, &check, slice_len, true) {
            Ok((found, examined)) => {
                scanned = scanned.saturating_add(examined);
                bytes_scanned = bytes_scanned.saturating_add(batch_bytes);
                if let Some(found) = found {
                    hit = Some(found);
                    break;
                }
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }

        if start == 0 {
            break;
        }
        end = start - 1;

        if last_progress.elapsed() >= config.progress_interval {
            last_progress = Instant::now();
            let _ = events.send(SearchEvent::Progress(SearchProgress {
                generation,
                records_scanned: scanned,
                records_total,
                bytes_scanned,
                elapsed: started.elapsed(),
                hits: 0,
            }));
        }
    }

    if let Some(error) = failure {
        let _ = events.send(SearchEvent::Failed {
            generation,
            message: error.to_string(),
        });
        return;
    }

    if cancel.load(Ordering::Relaxed) {
        let _ = events.send(SearchEvent::Cancelled { generation });
        return;
    }

    let hits = u64::from(hit.is_some());
    if let Some(found) = hit {
        let _ = events.send(SearchEvent::Hit(found));
    }
    let _ = events.send(SearchEvent::Finished(SearchProgress {
        generation,
        records_scanned: scanned,
        records_total,
        bytes_scanned,
        elapsed: started.elapsed(),
        hits,
    }));
}

/// Shared inputs for verifying record slices.
struct CheckContext<'a> {
    pool: Option<&'a ThreadPool>,
    source: &'a SharedSource,
    query: &'a SearchQuery,
    root: RootKind,
    max_in_memory: u64,
}

/// Verifies `pending` in order, in bounded parallel slices.
fn flush_pending(
    pending: &mut Vec<(u64, RecordSpan)>,
    check: &CheckContext<'_>,
    slice_len: usize,
    backward: bool,
) -> io::Result<(Option<SearchHit>, u64)> {
    let mut hit = None;
    let mut examined = 0u64;
    let mut offset = 0usize;

    while offset < pending.len() {
        let end = (offset + slice_len).min(pending.len());
        let slice = &pending[offset..end];
        if let Some(found) = check_slice(check, slice, backward)? {
            examined = examined.saturating_add((end - offset) as u64);
            hit = Some(found);
            break;
        }
        examined = examined.saturating_add(slice.len() as u64);
        offset = end;
    }

    pending.clear();
    Ok((hit, examined))
}

/// Checks one ordered slice of records, using the pool when one is configured.
fn check_slice(
    check: &CheckContext<'_>,
    slice: &[(u64, RecordSpan)],
    backward: bool,
) -> io::Result<Option<SearchHit>> {
    let CheckContext {
        pool,
        source,
        query,
        root,
        max_in_memory,
    } = *check;

    if let Some(pool) = pool {
        let results: Vec<io::Result<Option<SearchHit>>> = pool.install(|| {
            slice
                .par_iter()
                .map(|(number, span)| {
                    check_record(source, *span, query, root, max_in_memory).map(|hit| {
                        hit.map(|mut hit| {
                            hit.record = *number;
                            hit
                        })
                    })
                })
                .collect()
        });
        // `collect` keeps the input order, so the first hit in that order is
        // the earliest record in the slice. A backward search takes the last.
        if backward {
            for result in results.into_iter().rev() {
                match result {
                    Ok(Some(hit)) => return Ok(Some(hit)),
                    Ok(None) => {}
                    Err(error) => return Err(error),
                }
            }
        } else {
            for result in results {
                match result {
                    Ok(Some(hit)) => return Ok(Some(hit)),
                    Ok(None) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(None)
    } else if backward {
        for (number, span) in slice.iter().rev() {
            if let Some(mut hit) = check_record(source, *span, query, root, max_in_memory)? {
                hit.record = *number;
                return Ok(Some(hit));
            }
        }
        Ok(None)
    } else {
        for (number, span) in slice {
            if let Some(mut hit) = check_record(source, *span, query, root, max_in_memory)? {
                hit.record = *number;
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }
}

fn check_record(
    source: &SharedSource,
    span: RecordSpan,
    query: &SearchQuery,
    root: RootKind,
    max_in_memory: u64,
) -> io::Result<Option<SearchHit>> {
    let size = span.len();

    if size <= max_in_memory {
        let bytes = read_span(source, span)?;
        if matches_record(&bytes, root, query) {
            return Ok(Some(SearchHit {
                record: 0,
                span,
                preview: value::preview_text(&bytes, MAX_PREVIEW_CHARS),
                raw_match: false,
            }));
        }
        return Ok(None);
    }

    // Too large to hold: prefilter on raw bytes. A key filter requires both
    // the key and the value text to appear somewhere in the record.
    let mut needles: Vec<&str> = Vec::new();
    if let Some(key) = &query.key {
        needles.push(key.as_str());
    }
    if !query.key_only && !query.text.is_empty() {
        needles.push(query.text.as_str());
    }
    if query.key_only && query.key.is_none() && !query.text.is_empty() {
        needles.push(query.text.as_str());
    }
    if needles.is_empty() {
        return Ok(None);
    }

    for needle in needles {
        if !contains(source, span, needle, query.case_sensitive)? {
            return Ok(None);
        }
    }

    let head = read_head(source, span, 512)?;
    Ok(Some(SearchHit {
        record: 0,
        span,
        preview: value::preview_text(&head, MAX_PREVIEW_CHARS),
        raw_match: true,
    }))
}

fn read_span(source: &SharedSource, span: RecordSpan) -> io::Result<Vec<u8>> {
    let len = usize::try_from(span.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "record is too large to load"))?;
    let mut bytes = vec![0u8; len];
    source.read_exact_at(span.start, &mut bytes)?;
    Ok(bytes)
}

fn read_head(source: &SharedSource, span: RecordSpan, max: usize) -> io::Result<Vec<u8>> {
    let want = usize::try_from(span.len()).unwrap_or(usize::MAX).min(max);
    let mut bytes = vec![0u8; want];
    source.read_exact_at(span.start, &mut bytes)?;
    Ok(bytes)
}

fn contains(
    source: &SharedSource,
    span: RecordSpan,
    needle: &str,
    case_sensitive: bool,
) -> io::Result<bool> {
    if needle.is_empty() {
        return Ok(true);
    }

    let mut needle_bytes = needle.as_bytes().to_vec();
    if !case_sensitive {
        needle_bytes.make_ascii_lowercase();
    }

    let overlap = needle_bytes.len().saturating_sub(1);
    let mut reader = ChunkReader::new(source.clone(), span.start, span.end, DEFAULT_CHUNK_SIZE)?;
    let mut carry: Vec<u8> = Vec::new();
    let mut buffer: Vec<u8> = Vec::new();

    while let Some(chunk) = reader.next_chunk()? {
        buffer.clear();
        buffer.extend_from_slice(&carry);
        buffer.extend_from_slice(chunk.data());
        if !case_sensitive {
            buffer.make_ascii_lowercase();
        }
        if memmem::find(&buffer, &needle_bytes).is_some() {
            return Ok(true);
        }

        let data = chunk.data();
        let keep = overlap.min(data.len());
        carry.clear();
        carry.extend_from_slice(&data[data.len() - keep..]);
    }

    Ok(false)
}

/// True when one record matches the query.
///
/// Exposed for unit tests and for callers that already hold the record bytes.
pub fn matches_record(bytes: &[u8], root: RootKind, query: &SearchQuery) -> bool {
    if query.is_empty() {
        return false;
    }

    if root == RootKind::Object {
        if let Some(value_start) = value::member_value_start(bytes) {
            let key = member_key(&bytes[..value_start]);
            return member_matches(key.as_deref(), &bytes[value_start..], query, 0);
        }
    }

    member_matches(None, bytes, query, 0)
}

fn member_key(prefix: &[u8]) -> Option<String> {
    let trimmed = trim(prefix);
    if trimmed.first() != Some(&b'"') {
        return None;
    }
    let mut escaped = false;
    for (index, &byte) in trimmed.iter().enumerate().skip(1) {
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            return value::parse_json_string(&trimmed[..=index]).ok();
        }
    }
    None
}

fn trim(bytes: &[u8]) -> &[u8] {
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &bytes[start..end]
}

fn member_matches(key: Option<&str>, value: &[u8], query: &SearchQuery, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }

    let kind = value::classify(value);
    let text = query.text.as_str();
    let key_filter = query.key.as_deref();

    let key_matches_text = key.is_some_and(|key| {
        !text.is_empty() && text_matches(key, text, query.case_sensitive, query.exact)
    });
    let key_matches_filter = key_filter.is_some_and(|filter| {
        key.is_some_and(|key| text_matches(key, filter, query.case_sensitive, query.exact))
    });

    if query.key_only && !query.value_only {
        let needle = key_filter.unwrap_or(text);
        if !needle.is_empty()
            && key.is_some_and(|key| text_matches(key, needle, query.case_sensitive, query.exact))
        {
            return true;
        }
    } else if query.value_only && !query.key_only {
        if !kind.is_container() && !text.is_empty() {
            let plain = value::plain_text(kind, value);
            if text_matches(&plain, text, query.case_sensitive, query.exact) {
                return true;
            }
        }
    } else if let Some(_filter) = key_filter {
        // Key plus value: the member key must match the attribute name and the
        // value must match the text. A missing text means "any value".
        if key_matches_filter && (text.is_empty() || value_matches_text(kind, value, query)) {
            return true;
        }
    } else {
        // No attribute name: match values (and, for convenience, key names when
        // the user asked for both key and value).
        if query.key_only && query.value_only {
            if key_matches_text || value_matches_text(kind, value, query) {
                return true;
            }
        } else if value_matches_text(kind, value, query) {
            return true;
        }
    }

    if kind.is_container() && depth < MAX_DEPTH {
        let outline = value::outline_from_bytes(value, 0, MAX_CHILDREN);
        for child in &outline.children {
            let start = usize::try_from(child.span.start).unwrap_or(usize::MAX);
            let end = usize::try_from(child.span.end).unwrap_or(usize::MAX);
            if start <= end
                && end <= value.len()
                && member_matches(child.key.as_deref(), &value[start..end], query, depth + 1)
            {
                return true;
            }
        }
    }

    false
}

fn value_matches_text(kind: ValueKind, value: &[u8], query: &SearchQuery) -> bool {
    if kind.is_container() || query.text.is_empty() {
        return false;
    }
    let plain = value::plain_text(kind, value);
    text_matches(&plain, &query.text, query.case_sensitive, query.exact)
}

fn text_matches(haystack: &str, needle: &str, case_sensitive: bool, exact: bool) -> bool {
    if needle.is_empty() {
        return true;
    }
    if case_sensitive {
        if exact {
            haystack == needle
        } else {
            haystack.contains(needle)
        }
    } else {
        let haystack = haystack.to_lowercase();
        let needle = needle.to_lowercase();
        if exact {
            haystack == needle
        } else {
            haystack.contains(&needle)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::Scanner;
    use crate::test_support::MemorySource;

    fn index_of(json: &[u8], interval: u64) -> (SparseIndex, Vec<RecordSpan>) {
        let mut scanner = Scanner::new();
        let mut spans = Vec::new();
        scanner.feed(0, json, &mut |span| spans.push(span));
        scanner.finish(json.len() as u64, &mut |span| spans.push(span));

        let mut index = SparseIndex::new(interval);
        index.set_root_kind(scanner.root_kind());
        index.set_bytes_scanned(json.len() as u64);
        for span in &spans {
            index.add_record(span);
        }
        index.set_complete();
        (index, spans)
    }

    fn search(
        json: &[u8],
        query: SearchQuery,
        start_record: u64,
    ) -> (Vec<SearchHit>, SearchProgress) {
        search_from(json, query, start_record, false)
    }

    fn search_backward(
        json: &[u8],
        query: SearchQuery,
        start_record: u64,
    ) -> (Vec<SearchHit>, SearchProgress) {
        search_from(json, query, start_record, true)
    }

    fn search_from(
        json: &[u8],
        query: SearchQuery,
        start_record: u64,
        backward: bool,
    ) -> (Vec<SearchHit>, SearchProgress) {
        let (index, _) = index_of(json, 2);
        let source = MemorySource::shared(json.to_vec());
        let config = SearchConfig {
            generation: 1,
            start_record,
            backward,
            chunk_size: 4096,
            progress_interval: Duration::from_millis(1),
            threads: 4,
            max_in_memory_record: 1024 * 1024,
        };
        let (handle, events) = SearchHandle::start(source, index, query, config).unwrap();

        let mut hits = Vec::new();
        let mut finished = None;
        for _ in 0..10_000 {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(SearchEvent::Hit(hit)) => hits.push(hit),
                Ok(SearchEvent::Finished(progress)) => {
                    finished = Some(progress);
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        drop(handle);
        (hits, finished.expect("search should finish"))
    }

    #[test]
    fn finds_a_value_and_reports_its_record() {
        let json = br#"[{"name":"Ada"},{"name":"Grace"},{"name":"Alan"}]"#;
        let (hits, progress) = search(
            json,
            SearchQuery {
                text: "grace".to_string(),
                ..SearchQuery::default()
            },
            0,
        );

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record, 1);
        assert_eq!(progress.hits, 1);
        assert!(progress.records_scanned >= 2);
    }

    #[test]
    fn find_next_starts_after_the_previous_hit() {
        let json = br#"[{"name":"Ada"},{"name":"Ada"},{"name":"Ada"}]"#;
        let query = SearchQuery {
            text: "Ada".to_string(),
            case_sensitive: true,
            exact: true,
            ..SearchQuery::default()
        };

        let (hits, _) = search(json, query.clone(), 0);
        assert_eq!(hits[0].record, 0);

        let (hits, _) = search(json, query.clone(), hits[0].record + 1);
        assert_eq!(hits[0].record, 1);

        let (hits, _) = search(json, query, 2);
        assert_eq!(hits[0].record, 2);
    }

    #[test]
    fn find_previous_starts_before_the_previous_hit() {
        let json = br#"[{"name":"Ada"},{"name":"Ada"},{"name":"Ada"}]"#;
        let query = SearchQuery {
            text: "Ada".to_string(),
            case_sensitive: true,
            exact: true,
            ..SearchQuery::default()
        };

        let (hits, _) = search_backward(json, query.clone(), 2);
        assert_eq!(hits[0].record, 2);

        let (hits, _) = search_backward(json, query.clone(), 1);
        assert_eq!(hits[0].record, 1);

        let (hits, _) = search_backward(json, query, 0);
        assert_eq!(hits[0].record, 0);
    }

    #[test]
    fn backward_search_stops_when_nothing_earlier_matches() {
        let json = br#"[{"name":"Bob"},{"name":"Ada"},{"name":"Ada"}]"#;
        let query = SearchQuery {
            text: "Ada".to_string(),
            case_sensitive: true,
            exact: true,
            ..SearchQuery::default()
        };

        let (hits, progress) = search_backward(json, query, 0);
        assert!(hits.is_empty());
        assert_eq!(progress.hits, 0);
    }

    #[test]
    fn parallel_checks_keep_the_earliest_hit_in_order() {
        let json = br#"[{"v":"hit"},{"v":"hit","x":1},{"v":"hit"},{"v":"hit"}]"#;
        let query = SearchQuery {
            text: "hit".to_string(),
            case_sensitive: true,
            exact: true,
            ..SearchQuery::default()
        };

        let (hits, _) = search(json, query.clone(), 0);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record, 0);

        let (hits, _) = search(json, query, 2);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record, 2);
    }

    #[test]
    fn key_plus_value_requires_both() {
        let json = br#"[{"user":"Ada","city":"London"},{"user":"Grace","city":"Ada"}]"#;
        let query = SearchQuery {
            text: "Ada".to_string(),
            key: Some("user".to_string()),
            case_sensitive: true,
            exact: true,
            ..SearchQuery::default()
        };

        let (hits, _) = search(json, query, 0);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record, 0);
    }

    #[test]
    fn key_only_and_value_only_narrow_the_match() {
        let json = br#"[{"name":"Ada"},{"other":"name"}]"#;

        let key_only = SearchQuery {
            text: "name".to_string(),
            key_only: true,
            case_sensitive: true,
            ..SearchQuery::default()
        };
        let (hits, _) = search(json, key_only, 0);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record, 0);

        let value_only = SearchQuery {
            text: "name".to_string(),
            value_only: true,
            case_sensitive: true,
            exact: true,
            ..SearchQuery::default()
        };
        let (hits, _) = search(json, value_only, 0);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record, 1);
    }

    #[test]
    fn nested_values_are_searched() {
        let json = br#"[{"a":{"b":[1,2,{"deep":"needle"}]}}]"#;
        let query = SearchQuery {
            text: "needle".to_string(),
            ..SearchQuery::default()
        };
        let (hits, _) = search(json, query, 0);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record, 0);
    }

    #[test]
    fn object_root_records_are_searched_by_key_and_value() {
        let json = br#"{"one":{"v":1},"two":{"v":2}}"#;
        let query = SearchQuery {
            text: "2".to_string(),
            key: Some("v".to_string()),
            case_sensitive: true,
            exact: true,
            ..SearchQuery::default()
        };
        let (hits, _) = search(json, query, 0);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].record, 1);
    }

    #[test]
    fn large_records_fall_back_to_raw_matching() {
        let json =
            br#"[{"text":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa needle aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]"#;
        let (index, _) = index_of(json, 1);
        let source = MemorySource::shared(json.to_vec());
        let query = SearchQuery {
            text: "needle".to_string(),
            ..SearchQuery::default()
        };
        let config = SearchConfig {
            generation: 1,
            start_record: 0,
            backward: false,
            chunk_size: 5,
            progress_interval: Duration::from_millis(1),
            threads: 1,
            max_in_memory_record: 8,
        };
        let (handle, events) = SearchHandle::start(source, index, query, config).unwrap();

        let mut hit = None;
        for _ in 0..1000 {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(SearchEvent::Hit(found)) => hit = Some(found),
                Ok(SearchEvent::Finished(_)) => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        drop(handle);
        let hit = hit.expect("large record should match");
        assert!(hit.raw_match);
    }

    #[test]
    fn a_cancelled_search_reports_cancelled() {
        let json = br#"[1,2,3,4,5,6,7,8,9,10]"#;
        let (index, _) = index_of(json, 2);
        let source = MemorySource::shared(json.to_vec());
        let query = SearchQuery {
            text: "missing".to_string(),
            ..SearchQuery::default()
        };
        let config = SearchConfig {
            generation: 9,
            start_record: 0,
            backward: false,
            chunk_size: 1,
            progress_interval: Duration::from_millis(1),
            threads: 1,
            max_in_memory_record: 1024,
        };
        let (mut handle, events) = SearchHandle::start(source, index, query, config).unwrap();
        handle.cancel();

        let mut cancelled = false;
        for _ in 0..1000 {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(SearchEvent::Cancelled { generation }) => {
                    assert_eq!(generation, 9);
                    cancelled = true;
                    break;
                }
                Ok(SearchEvent::Finished(_)) => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(cancelled);
    }
}
