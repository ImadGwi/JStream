//! Background indexer.
//!
//! The indexer owns one worker thread. It scans the file with [`Scanner`],
//! fills a [`SparseIndex`] and reports progress through a channel, so the UI
//! thread never touches the file and never blocks.
//!
//! Each run carries a generation ID. Results from an older generation are
//! dropped by the UI, which makes cancelling and restarting safe.
//!
//! The index is updated in batches once per read chunk, which keeps locking
//! cheap while still letting navigation work during indexing.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::chunk_reader::ChunkReader;
use crate::file_source::{SharedSource, DEFAULT_CHUNK_SIZE};
use crate::index::{SparseIndex, DEFAULT_CHECKPOINT_INTERVAL};
use crate::scanner::{RecordSpan, RootKind, Scanner};

/// Channel through which the indexer reports events.
pub type IndexEventReceiver = Receiver<IndexEvent>;

/// Progress snapshot of one indexing run.
#[derive(Debug, Clone, Copy)]
pub struct IndexProgress {
    /// Generation of the run that produced this snapshot.
    pub generation: u64,
    /// Bytes scanned so far.
    pub bytes_scanned: u64,
    /// Total size of the file in bytes.
    pub total_bytes: u64,
    /// Records found so far.
    pub records: u64,
    /// Time spent since the run started.
    pub elapsed: Duration,
    /// True when indexing is finished.
    pub complete: bool,
    /// Root kind detected by the scanner.
    pub root: RootKind,
}

impl IndexProgress {
    /// Fraction of the file scanned, between 0 and 1.
    pub fn fraction(&self) -> f32 {
        if self.total_bytes == 0 {
            1.0
        } else {
            (self.bytes_scanned as f32 / self.total_bytes as f32).clamp(0.0, 1.0)
        }
    }

    /// Scanning speed in bytes per second.
    pub fn bytes_per_second(&self) -> f64 {
        let seconds = self.elapsed.as_secs_f64();
        if seconds > 0.0 {
            self.bytes_scanned as f64 / seconds
        } else {
            0.0
        }
    }

    /// Records found per second.
    pub fn records_per_second(&self) -> f64 {
        let seconds = self.elapsed.as_secs_f64();
        if seconds > 0.0 {
            self.records as f64 / seconds
        } else {
            0.0
        }
    }
}

/// Events sent by the indexer to the UI.
#[derive(Debug, Clone)]
pub enum IndexEvent {
    /// The run started.
    Started {
        /// Generation of the run.
        generation: u64,
        /// File size in bytes.
        total_bytes: u64,
    },
    /// The first record boundary is known and can be displayed.
    FirstRecord {
        /// Generation of the run.
        generation: u64,
        /// Span of the first record.
        span: RecordSpan,
        /// Root kind already detected by the scanner. The record store needs it
        /// to classify object-root records correctly before indexing finishes.
        root: RootKind,
    },
    /// Periodic progress report.
    Progress(IndexProgress),
    /// The whole file was indexed.
    Finished(IndexProgress),
    /// The file could not be read.
    Failed {
        /// Generation of the run.
        generation: u64,
        /// Human-readable error message.
        message: String,
    },
    /// The run was cancelled.
    Cancelled {
        /// Generation of the run.
        generation: u64,
    },
}

/// Settings for one indexing run.
#[derive(Debug, Clone, Copy)]
pub struct IndexerConfig {
    /// Generation ID, used to drop stale results.
    pub generation: u64,
    /// Bytes read per chunk.
    pub chunk_size: usize,
    /// Records between two index checkpoints.
    pub checkpoint_interval: u64,
    /// Minimum time between two progress events.
    pub progress_interval: Duration,
}

impl Default for IndexerConfig {
    fn default() -> Self {
        Self {
            generation: 0,
            chunk_size: DEFAULT_CHUNK_SIZE,
            checkpoint_interval: DEFAULT_CHECKPOINT_INTERVAL,
            progress_interval: Duration::from_millis(250),
        }
    }
}

/// An index that can be read while the indexer keeps growing it.
#[derive(Debug, Clone)]
pub struct SharedIndex {
    inner: Arc<Mutex<SparseIndex>>,
}

impl SharedIndex {
    /// Creates an empty shared index.
    pub fn new(checkpoint_interval: u64) -> Self {
        Self::from_index(SparseIndex::new(checkpoint_interval))
    }

    /// Wraps an existing index, for example one loaded from a sidecar.
    pub fn from_index(index: SparseIndex) -> Self {
        Self {
            inner: Arc::new(Mutex::new(index)),
        }
    }

    /// Reads the index under the lock.
    pub fn read<R>(&self, read: impl FnOnce(&SparseIndex) -> R) -> R {
        read(&self.lock())
    }

    /// Mutates the index under the lock.
    pub fn with_mut<R>(&self, update: impl FnOnce(&mut SparseIndex) -> R) -> R {
        update(&mut self.lock())
    }

    /// Copies the current index.
    pub fn snapshot(&self) -> SparseIndex {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, SparseIndex> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Handle to a running indexer thread.
///
/// Dropping the handle cancels the run and waits for the thread to stop.
pub struct Indexer {
    generation: u64,
    index: SharedIndex,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Indexer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Indexer")
            .field("generation", &self.generation)
            .field("running", &self.is_running())
            .finish_non_exhaustive()
    }
}

impl Indexer {
    /// Starts indexing `source` on a new thread.
    ///
    /// The returned receiver delivers events until the run finishes, fails or
    /// is cancelled.
    pub fn start(
        source: SharedSource,
        config: IndexerConfig,
    ) -> io::Result<(Self, IndexEventReceiver)> {
        let index = SharedIndex::new(config.checkpoint_interval);
        Self::start_with_index(source, index, config)
    }

    /// Starts or resumes indexing on a new thread, using an existing index.
    ///
    /// When the index already contains records, scanning continues at
    /// [`SparseIndex::last_record_end`] instead of starting at the beginning.
    /// This is what lets an inactive tab pause its indexer and resume later.
    pub fn start_with_index(
        source: SharedSource,
        index: SharedIndex,
        config: IndexerConfig,
    ) -> io::Result<(Self, IndexEventReceiver)> {
        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));

        let thread_index = index.clone();
        let thread_cancel = Arc::clone(&cancel);
        let handle = thread::Builder::new()
            .name("json-indexer".to_string())
            .spawn(move || run(source, config, sender, thread_cancel, thread_index))?;

        Ok((
            Self {
                generation: config.generation,
                index,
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

    /// The shared index being filled by this run.
    pub fn index(&self) -> SharedIndex {
        self.index.clone()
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

impl Drop for Indexer {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn run(
    source: SharedSource,
    config: IndexerConfig,
    events: Sender<IndexEvent>,
    cancel: Arc<AtomicBool>,
    index: SharedIndex,
) {
    let generation = config.generation;
    let result = index_file(&source, config, &events, &cancel, &index);

    match result {
        Ok(()) => {
            if cancel.load(Ordering::Relaxed) {
                let _ = events.send(IndexEvent::Cancelled { generation });
            }
        }
        Err(error) => {
            if cancel.load(Ordering::Relaxed) {
                let _ = events.send(IndexEvent::Cancelled { generation });
            } else {
                let _ = events.send(IndexEvent::Failed {
                    generation,
                    message: error.to_string(),
                });
            }
        }
    }
}

fn index_file(
    source: &SharedSource,
    config: IndexerConfig,
    events: &Sender<IndexEvent>,
    cancel: &AtomicBool,
    index: &SharedIndex,
) -> io::Result<()> {
    let generation = config.generation;
    let total_bytes = source.len()?;
    let started = Instant::now();
    let _ = events.send(IndexEvent::Started {
        generation,
        total_bytes,
    });

    let (resume_offset, resume_record, resume_root, already_complete) = index.read(|shared| {
        (
            shared.last_record_end(),
            shared.record_count(),
            shared.root_kind(),
            shared.is_complete(),
        )
    });

    if already_complete {
        let records = index.read(|shared| shared.record_count());
        let _ = events.send(IndexEvent::Finished(IndexProgress {
            generation,
            bytes_scanned: total_bytes,
            total_bytes,
            records,
            elapsed: started.elapsed(),
            complete: true,
            root: resume_root,
        }));
        return Ok(());
    }

    let mut scanner = if resume_record == 0 {
        Scanner::new()
    } else {
        Scanner::resume(resume_root, resume_offset)
    };
    let mut reader = ChunkReader::new(
        source.clone(),
        resume_offset,
        total_bytes,
        config.chunk_size,
    )?;
    let mut pending: Vec<RecordSpan> = Vec::with_capacity(256);
    let mut publish_first = resume_record == 0;
    let mut last_progress = Instant::now();

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }

        let Some(chunk) = reader.next_chunk()? else {
            break;
        };
        let chunk_end = chunk.end();
        scanner.feed(chunk.offset(), chunk.data(), &mut |span| pending.push(span));

        let root = scanner.root_kind();

        if publish_first {
            if let Some(span) = pending.first().copied() {
                publish_first = false;
                let _ = events.send(IndexEvent::FirstRecord {
                    generation,
                    span,
                    root,
                });
            }
        }

        index.with_mut(|shared| {
            shared.set_root_kind(root);
            shared.set_bytes_scanned(chunk_end);
            for span in pending.drain(..) {
                shared.add_record(&span);
            }
        });

        if last_progress.elapsed() >= config.progress_interval {
            last_progress = Instant::now();
            let records = index.read(|shared| shared.record_count());
            let _ = events.send(IndexEvent::Progress(IndexProgress {
                generation,
                bytes_scanned: chunk_end,
                total_bytes,
                records,
                elapsed: started.elapsed(),
                complete: false,
                root,
            }));
        }
    }

    let mut tail: Vec<RecordSpan> = Vec::new();
    scanner.finish(total_bytes, &mut |span| tail.push(span));

    let root = scanner.root_kind();
    index.with_mut(|shared| {
        shared.set_root_kind(root);
        shared.set_bytes_scanned(total_bytes);
        for span in tail.drain(..) {
            shared.add_record(&span);
        }
        shared.set_complete();
    });

    let records = index.read(|shared| shared.record_count());
    let _ = events.send(IndexEvent::Finished(IndexProgress {
        generation,
        bytes_scanned: total_bytes,
        total_bytes,
        records,
        elapsed: started.elapsed(),
        complete: true,
        root,
    }));

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::MemorySource;

    #[test]
    fn indexes_a_file_and_reports_it() {
        let json = br#"[{"n":0},{"n":1},{"n":2}]"#;
        let source = MemorySource::shared(json.to_vec());
        let config = IndexerConfig {
            generation: 7,
            chunk_size: 8,
            checkpoint_interval: 1,
            progress_interval: Duration::from_millis(1),
        };
        let (mut indexer, events) = Indexer::start(source, config).unwrap();

        let mut first = None;
        let mut finished = None;
        for _ in 0..1000 {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(IndexEvent::FirstRecord { span, .. }) => first = Some(span),
                Ok(IndexEvent::Finished(progress)) => {
                    finished = Some(progress);
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }

        let finished = finished.expect("indexer should finish");
        assert_eq!(finished.generation, 7);
        assert_eq!(finished.records, 3);
        assert_eq!(finished.bytes_scanned, json.len() as u64);
        assert!(finished.complete);
        assert_eq!(finished.fraction(), 1.0);
        assert!(first.is_some());

        let index = indexer.index();
        let (records, complete, root) =
            index.read(|index| (index.record_count(), index.is_complete(), index.root_kind()));
        assert_eq!(records, 3);
        assert!(complete);
        assert_eq!(root, RootKind::Array);

        indexer.cancel();
    }

    #[test]
    fn resumes_indexing_from_the_last_record_end() {
        let json = br#"[{"n":0},{"n":1},{"n":2},{"n":3}]"#;
        let mut scanner = Scanner::new();
        let mut spans = Vec::new();
        scanner.feed(0, json, &mut |span| spans.push(span));
        scanner.finish(json.len() as u64, &mut |span| spans.push(span));
        assert_eq!(spans.len(), 4);

        let mut partial = SparseIndex::new(1);
        partial.set_root_kind(RootKind::Array);
        partial.set_bytes_scanned(spans[1].end);
        partial.add_record(&spans[0]);
        partial.add_record(&spans[1]);
        let index = SharedIndex::from_index(partial);

        let source = MemorySource::shared(json.to_vec());
        let config = IndexerConfig {
            generation: 3,
            chunk_size: 4,
            checkpoint_interval: 1,
            progress_interval: Duration::from_millis(1),
        };
        let (mut indexer, events) = Indexer::start_with_index(source, index, config).unwrap();

        let mut finished = None;
        let mut saw_first = false;
        for _ in 0..1000 {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(IndexEvent::FirstRecord { .. }) => saw_first = true,
                Ok(IndexEvent::Finished(progress)) => {
                    finished = Some(progress);
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }

        let finished = finished.expect("resumed indexer should finish");
        assert_eq!(finished.records, 4);
        assert!(finished.complete);
        assert!(
            !saw_first,
            "a resumed run should not republish the first record"
        );

        let source = MemorySource::shared(json.to_vec());
        let shared = indexer.index();
        for (number, span) in spans.iter().enumerate() {
            let found = shared
                .read(|index| index.locate(&source, number as u64))
                .unwrap();
            assert_eq!(found, Some(*span), "record {number}");
        }
        indexer.cancel();
    }

    #[test]
    fn reindexes_only_the_suffix_after_an_edit_changes_offsets() {
        let original = br#"[{"n":0},{"n":1},{"n":2},{"n":3},{"n":4},{"n":5}]"#;
        let edited =
            br#"[{"n":0},{"n":1},{"n":2},{"n":3,"extra":"a much longer value"},{"n":4},{"n":5}]"#;

        let build = |json: &[u8], interval: u64| {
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
            (SharedIndex::from_index(index), spans)
        };

        let (shared, _) = build(original, 2);
        let first = shared.with_mut(|index| index.rewind_to_record(3));
        assert_eq!(first, 2, "record 3 shares a checkpoint block with record 2");

        let source = MemorySource::shared(edited.to_vec());
        let config = IndexerConfig {
            generation: 9,
            chunk_size: 7,
            checkpoint_interval: 2,
            progress_interval: Duration::from_millis(1),
        };
        let (mut indexer, events) =
            Indexer::start_with_index(source.clone(), shared.clone(), config).unwrap();

        let mut finished = None;
        let mut saw_first = false;
        for _ in 0..1000 {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(IndexEvent::FirstRecord { .. }) => saw_first = true,
                Ok(IndexEvent::Finished(progress)) => {
                    finished = Some(progress);
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }

        let finished = finished.expect("reindexed suffix should finish");
        assert_eq!(finished.records, 6);
        assert!(finished.complete);
        assert!(!saw_first, "the retained prefix is not published again");

        let (_, expected) = build(edited, 2);
        for (number, span) in expected.iter().enumerate() {
            let found = shared
                .read(|index| index.locate(&source, number as u64))
                .unwrap();
            assert_eq!(found, Some(*span), "record {number}");
        }
        indexer.cancel();
    }

    #[test]
    fn reindexes_object_members_from_a_retained_checkpoint() {
        let original = br#"{"a":{"n":0},"b":{"n":1},"c":{"n":2},"d":{"n":3}}"#;
        let edited = br#"{"a":{"n":0},"b":{"n":1},"c":{"n":2,"x":"longer value"},"d":{"n":3}}"#;

        let build = |json: &[u8]| {
            let mut scanner = Scanner::new();
            let mut spans = Vec::new();
            scanner.feed(0, json, &mut |span| spans.push(span));
            scanner.finish(json.len() as u64, &mut |span| spans.push(span));
            let mut index = SparseIndex::new(2);
            index.set_root_kind(scanner.root_kind());
            index.set_bytes_scanned(json.len() as u64);
            for span in &spans {
                index.add_record(span);
            }
            index.set_complete();
            (SharedIndex::from_index(index), spans)
        };

        let (shared, original_spans) = build(original);
        assert_eq!(shared.read(|index| index.root_kind()), RootKind::Object);
        let first = shared.with_mut(|index| index.rewind_to_record(2));
        assert_eq!(first, 2);

        let source = MemorySource::shared(edited.to_vec());
        let config = IndexerConfig {
            generation: 3,
            chunk_size: 5,
            checkpoint_interval: 2,
            progress_interval: Duration::from_millis(1),
        };
        let (mut indexer, events) =
            Indexer::start_with_index(source.clone(), shared.clone(), config).unwrap();
        let mut finished = false;
        for _ in 0..1000 {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(IndexEvent::Finished(progress)) => {
                    assert_eq!(progress.records, 4);
                    assert_eq!(progress.root, RootKind::Object);
                    finished = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(finished);

        let (_, expected) = build(edited);
        for (number, span) in expected.iter().enumerate() {
            let found = shared
                .read(|index| index.locate(&source, number as u64))
                .unwrap();
            assert_eq!(found, Some(*span), "record {number}");
        }
        // The prefix before the edited record was kept, not rescanned.
        assert_eq!(original_spans[0], expected[0]);
        assert_eq!(original_spans[1], expected[1]);
        indexer.cancel();
    }

    #[test]
    fn reindexes_a_scalar_root_after_an_edit() {
        let mut index = SparseIndex::new(2);
        index.set_root_kind(RootKind::Scalar);
        index.set_bytes_scanned(5);
        index.add_record(&RecordSpan {
            start: 0,
            end: 5,
            incomplete: false,
        });
        index.set_complete();
        let shared = SharedIndex::from_index(index);
        assert_eq!(
            shared.with_mut(|index| index.rewind_to_record(0)),
            0,
            "the only record must be scanned again"
        );

        let edited = br#"1234567890"#;
        let source = MemorySource::shared(edited.to_vec());
        let config = IndexerConfig {
            generation: 4,
            chunk_size: 4,
            checkpoint_interval: 2,
            progress_interval: Duration::from_millis(1),
        };
        let (mut indexer, events) =
            Indexer::start_with_index(source.clone(), shared.clone(), config).unwrap();
        let mut finished = false;
        for _ in 0..1000 {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(IndexEvent::Finished(progress)) => {
                    assert_eq!(progress.records, 1);
                    assert!(progress.complete);
                    finished = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(finished);
        assert_eq!(
            shared.read(|index| index.locate(&source, 0)).unwrap(),
            Some(RecordSpan {
                start: 0,
                end: 10,
                incomplete: false,
            })
        );
        indexer.cancel();
    }

    #[test]
    fn an_empty_file_finishes_without_records() {
        let source = MemorySource::shared(Vec::new());
        let config = IndexerConfig::default();
        let (mut indexer, events) = Indexer::start(source, config).unwrap();

        let mut finished = None;
        for _ in 0..100 {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(IndexEvent::Finished(progress)) => {
                    finished = Some(progress);
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }

        let finished = finished.expect("indexer should finish");
        assert_eq!(finished.records, 0);
        assert_eq!(finished.total_bytes, 0);
        assert!(finished.complete);
        indexer.cancel();
    }
}
