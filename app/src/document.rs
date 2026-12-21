//! One open file (a tab): index, record cache worker, cursor and snapshot state.
//!
//! The document owns everything that becomes large while a tab is active. All
//! record reads, including index lookups, happen on a [`StoreWorker`] thread;
//! the UI only looks at cached summaries, outlines and node text, so it never
//! blocks on file I/O. When the tab becomes inactive it keeps the small sparse
//! index, the cursor and a snapshot of the visible summaries, and drops the
//! cache worker.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use large_json_core::sidecar;
use large_json_core::{
    open_file, FileIdentity, FileSource, IndexEvent, IndexEventReceiver, IndexProgress, Indexer,
    IndexerConfig, NodeSpan, Outline, RecordSpan, RecordSummary, RootKind, Settings, SharedIndex,
    SharedSource, SparseIndex, StoreConfig, DEFAULT_OUTLINE_LIMIT,
};

use crate::store_worker::{NodeValue, StoreCommand, StoreReply, StoreWorker, NODE_TEXT_LIMIT};

/// Height of one row in the record list.
pub const ROW_HEIGHT: f32 = 22.0;

/// Maximum number of summaries asked for in one frame.
const PREFETCH_PER_FRAME: usize = 32;

/// Maximum summaries kept in the UI cache outside the snapshot.
const SUMMARY_CACHE_LIMIT: usize = 4096;

/// Maximum record spans kept in the UI cache.
const SPAN_CACHE_LIMIT: usize = 65536;

/// Maximum outlines and node values kept in the UI cache.
const NODE_CACHE_LIMIT: usize = 2048;

/// Maximum records queued for summary loading at once.
const REQUEST_QUEUE_LIMIT: usize = 256;

/// Progress of one indexing run, as shown by the status bar.
#[derive(Debug, Clone)]
pub struct ProgressView {
    /// Bytes scanned so far.
    pub bytes_scanned: u64,
    /// Total file size in bytes.
    pub total_bytes: u64,
    /// Records known so far.
    pub records: u64,
    /// Time spent indexing.
    pub elapsed: Duration,
    /// True when the whole file has been indexed.
    pub complete: bool,
    /// Root kind detected by the scanner.
    pub root: RootKind,
    /// Last indexing error, if any.
    pub failed: Option<String>,
}

impl ProgressView {
    /// Fraction of the file scanned, between 0 and 1.
    pub fn fraction(&self) -> f32 {
        if self.total_bytes == 0 {
            1.0
        } else {
            (self.bytes_scanned as f32 / self.total_bytes as f32).clamp(0.0, 1.0)
        }
    }

    /// Bytes per second.
    pub fn bytes_per_second(&self) -> f64 {
        let seconds = self.elapsed.as_secs_f64();
        if seconds > 0.0 {
            self.bytes_scanned as f64 / seconds
        } else {
            0.0
        }
    }

    /// Estimated seconds remaining, or `None` when finished or not moving.
    pub fn eta_seconds(&self) -> Option<f64> {
        let speed = self.bytes_per_second();
        if speed <= 0.0 || self.complete {
            return None;
        }
        let remaining = self.total_bytes.saturating_sub(self.bytes_scanned);
        Some(remaining as f64 / speed)
    }
}

/// One open file.
pub struct Document {
    /// Stable tab identifier, used for egui widget IDs.
    pub id: u64,
    /// File path.
    pub path: PathBuf,
    /// Size and modification time when the file was opened.
    pub identity: FileIdentity,
    /// Shared positional reader.
    pub source: SharedSource,
    /// Background indexer, when indexing is running.
    pub indexer: Option<Indexer>,
    events: Option<IndexEventReceiver>,
    /// Sparse index, shared with the indexer.
    pub index: SharedIndex,
    /// Background record store, absent while the tab is inactive.
    store: Option<StoreWorker>,
    epoch: u64,
    store_config: StoreConfig,
    budget_limit: u64,
    /// Indexing progress.
    pub progress: ProgressView,
    /// Selected record.
    pub selected: Option<u64>,
    /// Path of the selected node, for the breadcrumb.
    pub selected_path: Option<String>,
    /// Vertical scroll offset of the record list.
    pub scroll_offset: f32,
    /// Offset to apply once when the tab is activated.
    pub pending_scroll_offset: Option<f32>,
    /// Record to reveal once, accounting for expanded rows in the table.
    pub pending_record: Option<u64>,
    /// Summaries kept while the tab is inactive.
    pub snapshot: HashMap<u64, RecordSummary>,
    /// Row summaries received from the worker.
    pub summaries: HashMap<u64, RecordSummary>,
    /// Record spans received from the worker.
    pub spans: HashMap<u64, RecordSpan>,
    /// Expanded outlines, keyed by record and node start.
    pub outlines: HashMap<(u64, u64), Arc<Outline>>,
    /// Node kinds and text, keyed by record and node start.
    pub nodes: HashMap<(u64, u64), NodeValue>,
    /// Root node spans of records whose detail was opened.
    pub root_nodes: HashMap<u64, NodeSpan>,
    /// Nodes expanded in the table and detail tree, keyed by record and node
    /// start offset.
    pub expanded: HashSet<(u64, u64)>,
    /// Records whose root node is expanded in the table.
    pub expanded_records: HashSet<u64>,
    /// Records waiting for their root node before expanding.
    pending_expand: HashSet<u64>,
    requested_summaries: HashSet<u64>,
    requested_outlines: HashSet<(u64, u64)>,
    requested_nodes: HashSet<(u64, u64)>,
    requested_roots: HashSet<u64>,
    /// Records seen to be malformed.
    pub broken: HashSet<u64>,
    /// Last error shown for this tab.
    pub error: Option<String>,
    /// Text waiting to be copied to the clipboard.
    pub clipboard: Option<String>,
    /// True while this tab is the active one.
    pub active: bool,
    /// True when the file changed on disk since it was opened.
    pub changed: bool,
    /// True when the user dismissed the "file changed" prompt.
    pub change_dismissed: bool,
    /// Generation of the current indexing run.
    pub generation: u64,
    /// Time of the last sidecar save attempt.
    last_sidecar_save: Instant,
}

impl Document {
    /// Opens a file and starts (or resumes) indexing.
    pub fn open(path: PathBuf, id: u64, generation: u64, settings: &Settings) -> io::Result<Self> {
        let disk = open_file(&path)?;
        let identity = disk.identity()?;
        let source: SharedSource = Arc::new(disk);

        let loaded = sidecar::load(&path, identity).ok().flatten();
        let (index, indexer, events) = match loaded {
            Some(existing) => {
                let complete = existing.is_complete();
                let shared = SharedIndex::from_index(existing);
                if complete {
                    (shared, None, None)
                } else {
                    let config = IndexerConfig {
                        generation,
                        checkpoint_interval: settings.checkpoint_interval,
                        ..IndexerConfig::default()
                    };
                    let (indexer, events) =
                        Indexer::start_with_index(source.clone(), shared.clone(), config)?;
                    (shared, Some(indexer), Some(events))
                }
            }
            None => {
                let shared = SharedIndex::new(settings.checkpoint_interval);
                let config = IndexerConfig {
                    generation,
                    checkpoint_interval: settings.checkpoint_interval,
                    ..IndexerConfig::default()
                };
                let (indexer, events) =
                    Indexer::start_with_index(source.clone(), shared.clone(), config)?;
                (shared, Some(indexer), Some(events))
            }
        };

        let (records, bytes_scanned, complete, root) = index.read(|index| {
            (
                index.record_count(),
                index.bytes_scanned(),
                index.is_complete(),
                index.root_kind(),
            )
        });

        let mut document = Self {
            id,
            path,
            identity,
            source,
            indexer,
            events,
            index,
            store: None,
            epoch: 0,
            store_config: StoreConfig {
                large_record_threshold: settings.large_record_threshold,
                outline_child_limit: DEFAULT_OUTLINE_LIMIT,
            },
            budget_limit: settings.tab_cache_bytes,
            progress: ProgressView {
                bytes_scanned: if complete {
                    identity.len
                } else {
                    bytes_scanned
                },
                total_bytes: identity.len,
                records,
                elapsed: Duration::ZERO,
                complete,
                root,
                failed: None,
            },
            selected: None,
            selected_path: None,
            scroll_offset: 0.0,
            pending_scroll_offset: None,
            pending_record: None,
            snapshot: HashMap::new(),
            summaries: HashMap::new(),
            spans: HashMap::new(),
            outlines: HashMap::new(),
            nodes: HashMap::new(),
            root_nodes: HashMap::new(),
            expanded: HashSet::new(),
            expanded_records: HashSet::new(),
            pending_expand: HashSet::new(),
            requested_summaries: HashSet::new(),
            requested_outlines: HashSet::new(),
            requested_nodes: HashSet::new(),
            requested_roots: HashSet::new(),
            broken: HashSet::new(),
            error: None,
            clipboard: None,
            active: true,
            changed: false,
            change_dismissed: false,
            generation,
            last_sidecar_save: Instant::now(),
        };
        document.start_store(settings);
        Ok(document)
    }

    fn start_store(&mut self, settings: &Settings) {
        self.epoch = self.epoch.wrapping_add(1);
        self.store_config = StoreConfig {
            large_record_threshold: settings.large_record_threshold,
            outline_child_limit: DEFAULT_OUTLINE_LIMIT,
        };
        self.budget_limit = settings.tab_cache_bytes;
        self.store = StoreWorker::start(
            self.source.clone(),
            self.index.clone(),
            self.budget_limit,
            self.store_config,
            self.progress.root,
        )
        .ok();
        if self.store.is_none() {
            self.error = Some("Could not start the record reader.".to_string());
        }
    }

    fn send(&self, command: StoreCommand) -> bool {
        self.store
            .as_ref()
            .map(|store| store.send(command))
            .unwrap_or(false)
    }

    fn configure_store(&mut self) {
        let command = StoreCommand::Configure {
            root: self.progress.root,
            config: self.store_config,
            budget: self.budget_limit,
        };
        let _ = self.send(command);
    }

    /// True while the indexer is still scanning.
    pub fn is_indexing(&self) -> bool {
        !self.progress.complete && self.indexer.is_some()
    }

    /// True while the record worker has requests in flight.
    pub fn is_loading(&self) -> bool {
        !self.requested_summaries.is_empty()
            || !self.requested_roots.is_empty()
            || !self.requested_outlines.is_empty()
            || !self.requested_nodes.is_empty()
    }

    /// Polls index and record events without blocking.
    pub fn poll_events(&mut self) {
        self.poll_store();
        while let Some(event) = self
            .events
            .as_ref()
            .and_then(|events| events.try_recv().ok())
        {
            self.handle_event(event);
        }
    }

    fn poll_store(&mut self) {
        let replies = self
            .store
            .as_ref()
            .map(|store| store.drain())
            .unwrap_or_default();
        for reply in replies {
            self.handle_reply(reply);
        }
    }

    fn handle_reply(&mut self, reply: StoreReply) {
        match reply {
            StoreReply::Summary {
                epoch,
                number,
                span,
                result,
            } if epoch == self.epoch => {
                self.requested_summaries.remove(&number);
                if let Some(span) = span {
                    self.remember_span(number, span);
                }
                match result {
                    Ok(Some(summary)) => {
                        if summary.broken {
                            self.broken.insert(number);
                        }
                        self.summaries.insert(number, summary);
                        if self.summaries.len() > SUMMARY_CACHE_LIMIT {
                            let cursor = self.selected.unwrap_or(0);
                            self.summaries
                                .retain(|number, _| number.abs_diff(cursor) < 2048);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.error = Some(format!("Could not read record {}: {error}", number + 1));
                    }
                }
            }
            StoreReply::Root {
                epoch,
                number,
                result,
            } if epoch == self.epoch => {
                self.requested_roots.remove(&number);
                match result {
                    Ok(Some(root)) => {
                        self.root_nodes.insert(number, root.node);
                        if self.pending_expand.remove(&number) {
                            self.expanded.insert((number, root.node.start));
                            self.expanded_records.insert(number);
                        }
                        match root.outline {
                            Some(outline) => {
                                self.outlines.insert((number, root.node.start), outline);
                            }
                            None => {
                                self.nodes.insert(
                                    (number, root.node.start),
                                    NodeValue {
                                        kind: root.kind,
                                        text: root.text.unwrap_or_default(),
                                    },
                                );
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.error = Some(format!("Could not read record {}: {error}", number + 1));
                    }
                }
            }
            StoreReply::Outline {
                epoch,
                number,
                node_start,
                result,
            } if epoch == self.epoch => {
                self.requested_outlines.remove(&(number, node_start));
                match result {
                    Ok(Some(outline)) => {
                        self.outlines.insert((number, node_start), outline);
                        self.trim_node_cache();
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.error = Some(format!("Could not expand a node: {error}"));
                    }
                }
            }
            StoreReply::Node {
                epoch,
                number,
                node_start,
                result,
            } if epoch == self.epoch => {
                self.requested_nodes.remove(&(number, node_start));
                match result {
                    Ok(Some(value)) => {
                        self.nodes.insert((number, node_start), value);
                        self.trim_node_cache();
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.error = Some(format!("Could not read a node: {error}"));
                    }
                }
            }
            StoreReply::Copied { result } => match result {
                Ok(text) => self.clipboard = Some(text),
                Err(error) => self.error = Some(format!("Could not copy the value: {error}")),
            },
            _ => {}
        }
    }

    fn trim_node_cache(&mut self) {
        if self.outlines.len() > NODE_CACHE_LIMIT || self.nodes.len() > NODE_CACHE_LIMIT {
            self.outlines.clear();
            self.nodes.clear();
            self.root_nodes.clear();
        }
    }

    fn remember_span(&mut self, number: u64, span: RecordSpan) {
        if self.spans.len() >= SPAN_CACHE_LIMIT && !self.spans.contains_key(&number) {
            self.spans.clear();
        }
        self.spans.insert(number, span);
    }

    fn handle_event(&mut self, event: IndexEvent) {
        match event {
            IndexEvent::Started {
                generation,
                total_bytes,
            } if generation == self.generation => {
                self.progress.total_bytes = total_bytes;
            }
            IndexEvent::FirstRecord {
                generation,
                span: _,
                root,
            } if generation == self.generation => {
                if self.progress.root != root {
                    self.progress.root = root;
                    self.configure_store();
                }
            }
            IndexEvent::Progress(progress) if progress.generation == self.generation => {
                self.apply_progress(progress);
            }
            IndexEvent::Finished(progress) if progress.generation == self.generation => {
                self.apply_progress(progress);
                self.events = None;
                self.indexer = None;
                self.save_sidecar();
            }
            IndexEvent::Failed {
                generation,
                message,
            } if generation == self.generation => {
                self.progress.failed = Some(message);
                self.events = None;
                self.indexer = None;
            }
            IndexEvent::Cancelled { generation } if generation == self.generation => {
                self.events = None;
                self.indexer = None;
            }
            _ => {}
        }
    }

    fn apply_progress(&mut self, progress: IndexProgress) {
        let root_changed = self.progress.root != progress.root;
        self.progress.bytes_scanned = progress.bytes_scanned;
        self.progress.total_bytes = progress.total_bytes;
        self.progress.records = progress.records;
        self.progress.elapsed = progress.elapsed;
        self.progress.complete = progress.complete;
        self.progress.root = progress.root;
        if root_changed {
            self.configure_store();
        }
    }

    fn save_sidecar(&mut self) {
        if !self.progress.complete || self.last_sidecar_save.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_sidecar_save = Instant::now();
        let index = self.index.snapshot();
        let path = self.path.clone();
        let identity = self.identity;
        // Sidecar writing is small but still disk I/O; keep it off the UI
        // thread.
        let _ = thread::Builder::new()
            .name("json-sidecar".to_string())
            .spawn(move || {
                let _ = sidecar::save(&path, identity, &index);
            });
    }

    /// Releases the record cache and pauses indexing, keeping the index,
    /// cursor and a snapshot of the visible records.
    pub fn deactivate(&mut self, settings: &Settings) {
        self.indexer = None;
        self.events = None;
        self.active = false;

        if !self.summaries.is_empty() {
            let mut summaries: Vec<(u64, RecordSummary)> = self
                .summaries
                .iter()
                .map(|(number, summary)| (*number, summary.clone()))
                .collect();
            summaries.sort_by_key(|(number, _)| *number);
            if summaries.len() > settings.inactive_snapshot_records {
                let keep = settings.inactive_snapshot_records;
                let cursor = self.selected.unwrap_or(0);
                let mut start = summaries.len().saturating_sub(keep) / 2;
                if let Some(position) = summaries.iter().position(|(number, _)| *number >= cursor) {
                    start = position.saturating_sub(keep / 2);
                }
                start = start.min(summaries.len().saturating_sub(keep));
                summaries = summaries.into_iter().skip(start).take(keep).collect();
            }
            self.snapshot = summaries.into_iter().collect();
        }

        self.release_cache();
        // Drop the worker (and its cache) while the tab is inactive. Activating
        // the tab starts a fresh worker and refills it in the background.
        self.store = None;
    }

    /// Restores the tab: shows the snapshot, then refills the cache in the
    /// background.
    pub fn activate(&mut self, settings: &Settings) {
        self.active = true;
        self.pending_scroll_offset = Some(self.scroll_offset);
        self.pending_record = None;
        if self.store.is_none() {
            self.start_store(settings);
        } else {
            self.store_config = StoreConfig {
                large_record_threshold: settings.large_record_threshold,
                outline_child_limit: DEFAULT_OUTLINE_LIMIT,
            };
            self.budget_limit = settings.tab_cache_bytes;
            self.configure_store();
        }

        if !self.progress.complete && self.indexer.is_none() {
            self.generation = self.generation.wrapping_add(1);
            let config = IndexerConfig {
                generation: self.generation,
                checkpoint_interval: settings.checkpoint_interval,
                ..IndexerConfig::default()
            };
            if let Ok((indexer, events)) =
                Indexer::start_with_index(self.source.clone(), self.index.clone(), config)
            {
                self.indexer = Some(indexer);
                self.events = Some(events);
            }
        }
    }

    /// Applies new settings to the tab.
    pub fn update_settings(&mut self, settings: &Settings) {
        self.store_config = StoreConfig {
            large_record_threshold: settings.large_record_threshold,
            outline_child_limit: DEFAULT_OUTLINE_LIMIT,
        };
        if self.active {
            self.budget_limit = settings.tab_cache_bytes;
        }
        self.configure_store();
    }

    /// Drops every cached record. The worker reports zero use almost
    /// immediately; the UI cache is cleared at once.
    pub fn release_cache(&mut self) {
        let _ = self.send(StoreCommand::Clear);
        self.summaries.clear();
        self.spans.clear();
        self.outlines.clear();
        self.nodes.clear();
        self.root_nodes.clear();
        self.requested_summaries.clear();
        self.requested_outlines.clear();
        self.requested_nodes.clear();
        self.requested_roots.clear();
    }

    /// Bytes held by the record worker, as of its last operation.
    pub fn used_bytes(&self) -> u64 {
        self.store
            .as_ref()
            .map(|store| store.used_bytes())
            .unwrap_or(0)
    }

    /// Current cache budget in bytes.
    pub fn budget_limit(&self) -> u64 {
        self.budget_limit
    }

    /// Changes the cache budget and lets the worker evict.
    pub fn set_budget(&mut self, bytes: u64) {
        if self.budget_limit != bytes {
            self.budget_limit = bytes;
            self.configure_store();
        }
    }

    /// Marks records as visible so the worker never evicts them.
    pub fn pin_visible(&mut self, records: Vec<u64>) {
        let _ = self.send(StoreCommand::PinVisible(records));
    }

    /// Span of a record, or `None` while the worker is locating it.
    ///
    /// A missing span triggers a summary request, whose reply carries the span.
    pub fn span(&mut self, number: u64) -> Option<RecordSpan> {
        if let Some(span) = self.spans.get(&number) {
            return Some(*span);
        }
        self.request_summary(number);
        None
    }

    /// Summary for a row, using the snapshot while a tab is waking up.
    ///
    /// This never waits: a missing summary is requested from the worker and the
    /// row shows a placeholder until it arrives.
    pub fn summary(&mut self, number: u64) -> Option<RecordSummary> {
        if let Some(summary) = self.summaries.get(&number) {
            return Some(summary.clone());
        }
        if let Some(summary) = self.snapshot.get(&number) {
            return Some(summary.clone());
        }
        self.request_summary(number);
        None
    }

    /// Requests a row summary without waiting.
    pub fn request_summary(&mut self, number: u64) {
        if self.summaries.contains_key(&number) || !self.requested_summaries.insert(number) {
            return;
        }
        // Keep the request queue bounded when the user scrolls very fast.
        if self.requested_summaries.len() > REQUEST_QUEUE_LIMIT {
            self.requested_summaries.remove(&number);
            return;
        }
        let sent = self.send(StoreCommand::Summary {
            epoch: self.epoch,
            number,
        });
        if !sent {
            self.requested_summaries.remove(&number);
        }
    }

    /// Makes sure the whole-record outline or text has been requested.
    ///
    /// Returns true once the root node is known.
    pub fn ensure_root(&mut self, number: u64) -> bool {
        if self.root_nodes.contains_key(&number) {
            return true;
        }
        if self.requested_roots.insert(number) {
            let sent = self.send(StoreCommand::Root {
                epoch: self.epoch,
                number,
            });
            if !sent {
                self.requested_roots.remove(&number);
            }
        }
        false
    }

    /// Root value span of a record, once its detail has loaded.
    pub fn root_node(&self, number: u64) -> Option<NodeSpan> {
        self.root_nodes.get(&number).copied()
    }

    /// True when the record row is expanded in the table.
    pub fn is_record_expanded(&self, number: u64) -> bool {
        self.expanded_records.contains(&number)
    }

    /// True when one node is expanded in the table or detail tree.
    pub fn is_expanded(&self, number: u64, node: NodeSpan) -> bool {
        self.expanded.contains(&(number, node.start))
    }

    /// Records with an expanded root, for building the table rows.
    pub fn expanded_records(&self) -> Vec<u64> {
        self.expanded_records.iter().copied().collect()
    }

    /// Expands or collapses a record row in the table.
    pub fn toggle_record(&mut self, number: u64) {
        if self.pending_expand.remove(&number) {
            return;
        }
        if self.expanded_records.contains(&number) {
            if let Some(root) = self.root_node(number) {
                self.collapse_node(number, root);
            }
            return;
        }
        if let Some(root) = self.root_node(number) {
            self.expand_node(number, root);
        } else {
            self.pending_expand.insert(number);
            let _ = self.ensure_root(number);
        }
    }

    /// Expands or collapses one container node.
    pub fn toggle_node(&mut self, number: u64, node: NodeSpan) {
        if self.expanded.contains(&(number, node.start)) {
            self.collapse_node(number, node);
        } else {
            self.expand_node(number, node);
            let _ = self.ensure_outline(number, node);
        }
    }

    fn expand_node(&mut self, number: u64, node: NodeSpan) {
        self.expanded.insert((number, node.start));
        if self.root_nodes.get(&number).copied() == Some(node) {
            self.expanded_records.insert(number);
        }
    }

    fn collapse_node(&mut self, number: u64, node: NodeSpan) {
        self.expanded.remove(&(number, node.start));
        if self.root_nodes.get(&number).copied() == Some(node) {
            self.expanded_records.remove(&number);
            self.expanded.retain(|(record, _)| *record != number);
        } else {
            self.expanded.retain(|(record, start)| {
                *record != number || *start < node.start || *start >= node.end
            });
        }

        // Keep the collapsed node's own outline so its header can still show
        // the child count, but release cached outlines and values below it.
        self.outlines.retain(|(record, start), _| {
            *record != number || *start == node.start || *start < node.start || *start >= node.end
        });
        self.nodes.retain(|(record, start), _| {
            *record != number || *start == node.start || *start < node.start || *start >= node.end
        });
    }

    /// Cached outline of one node.
    pub fn outline(&self, number: u64, node_start: u64) -> Option<Arc<Outline>> {
        self.outlines.get(&(number, node_start)).cloned()
    }

    /// Cached kind and text of one node.
    pub fn node_value(&self, number: u64, node_start: u64) -> Option<NodeValue> {
        self.nodes.get(&(number, node_start)).cloned()
    }

    /// Asks for the kind and text of a node. Returns the value when cached.
    pub fn node_info(&mut self, number: u64, node: NodeSpan) -> Option<NodeValue> {
        if let Some(value) = self.nodes.get(&(number, node.start)) {
            return Some(value.clone());
        }
        if self.requested_nodes.insert((number, node.start)) {
            let sent = self.send(StoreCommand::Node {
                epoch: self.epoch,
                number,
                node,
                max_text: NODE_TEXT_LIMIT,
            });
            if !sent {
                self.requested_nodes.remove(&(number, node.start));
            }
        }
        None
    }

    /// Asks for the children of a node. Returns them when cached.
    pub fn ensure_outline(&mut self, number: u64, node: NodeSpan) -> Option<Arc<Outline>> {
        if let Some(outline) = self.outlines.get(&(number, node.start)) {
            return Some(outline.clone());
        }
        if self.requested_outlines.insert((number, node.start)) {
            let sent = self.send(StoreCommand::Expand {
                epoch: self.epoch,
                number,
                node,
            });
            if !sent {
                self.requested_outlines.remove(&(number, node.start));
            }
        }
        None
    }

    /// Asks the worker to put a value on the clipboard.
    ///
    /// `node` is the value to copy; `None` copies the whole record value.
    pub fn request_copy(&mut self, number: u64, node: Option<NodeSpan>) {
        let _ = self.send(StoreCommand::Copy { number, node });
    }

    /// Selects a record and schedules the list to scroll to it.
    pub fn select(&mut self, number: u64) {
        self.selected = Some(number);
        self.selected_path = Some(format!("$[{}]", number + 1));
        self.pending_record = Some(number);
        self.request_summary(number);
    }

    /// Selects a record and one node path without moving the list.
    pub fn select_path(&mut self, number: u64, path: String) {
        self.selected = Some(number);
        self.selected_path = Some(path);
        self.pending_record = None;
        self.request_summary(number);
    }

    /// Selects a record when its span is already known (used by search).
    pub fn select_span(&mut self, number: u64, span: RecordSpan) {
        self.remember_span(number, span);
        self.selected = Some(number);
        self.selected_path = Some(format!("$[{}]", number + 1));
        self.pending_record = Some(number);
    }

    /// Jumps to a record, clamped to the known range.
    pub fn goto(&mut self, number: u64) {
        let count = self.progress.records;
        if count == 0 {
            return;
        }
        self.select(number.min(count - 1));
    }

    /// Requests a small number of records around the visible range.
    pub fn prefetch_around(&mut self, first: u64, last: u64, settings: &Settings) {
        if !self.active {
            return;
        }
        let count = self.progress.records;
        let mut sent = 0usize;

        let ahead_end = last
            .saturating_add(settings.prefetch_ahead as u64)
            .min(count.saturating_sub(1));
        for number in last.saturating_add(1)..=ahead_end {
            if sent >= PREFETCH_PER_FRAME {
                return;
            }
            if self.summaries.contains_key(&number) || self.requested_summaries.contains(&number) {
                continue;
            }
            self.request_summary(number);
            sent += 1;
        }

        let behind_start = first.saturating_sub(settings.prefetch_behind as u64);
        for number in (behind_start..first).rev() {
            if sent >= PREFETCH_PER_FRAME {
                return;
            }
            if self.summaries.contains_key(&number) || self.requested_summaries.contains(&number) {
                continue;
            }
            self.request_summary(number);
            sent += 1;
        }
    }

    /// True when the file changed on disk since it was opened.
    pub fn identity_changed(&self) -> bool {
        match self.source.identity() {
            Ok(identity) => identity != self.identity,
            Err(_) => false,
        }
    }

    /// Number of records known so far.
    pub fn record_count(&self) -> u64 {
        self.progress.records
    }

    /// Current sparse index snapshot.
    pub fn index_snapshot(&self) -> SparseIndex {
        self.index.snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_json(name: &str, bytes: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "jstream-document-{}-{name}.json",
            std::process::id()
        ));
        fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn opens_indexes_and_releases_a_file() {
        let path = temp_json("open", br#"[{"a":1},{"b":[1,2,3]},true]"#);
        let settings = Settings::default();
        let mut document = Document::open(path.clone(), 1, 1, &settings).unwrap();

        let started = Instant::now();
        while !document.progress.complete && started.elapsed() < Duration::from_secs(10) {
            document.poll_events();
            thread::sleep(Duration::from_millis(5));
        }

        assert!(document.progress.complete);
        assert_eq!(document.record_count(), 3);

        document.select(1);
        assert_eq!(document.selected, Some(1));

        let started = Instant::now();
        let mut summary = None;
        let mut span = None;
        while (summary.is_none() || span.is_none()) && started.elapsed() < Duration::from_secs(10) {
            document.poll_events();
            summary = document.summary(1);
            span = document.span(1);
            thread::sleep(Duration::from_millis(5));
        }
        let summary = summary.expect("summary should arrive");
        assert!(!summary.preview.is_empty());
        assert!(!summary.broken);
        assert!(span.is_some());

        let started = Instant::now();
        while !document.ensure_root(1) && started.elapsed() < Duration::from_secs(10) {
            document.poll_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(document.ensure_root(1));
        let root = document.root_node(1).expect("root span should arrive");
        let started = Instant::now();
        while document.ensure_outline(1, root).is_none()
            && started.elapsed() < Duration::from_secs(10)
        {
            document.poll_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(document.outline(1, root.start).is_some());

        document.deactivate(&settings);
        assert!(document.snapshot.contains_key(&1));
        assert_eq!(document.used_bytes(), 0);

        document.activate(&settings);
        assert!(document.selected.is_some());

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn missing_files_are_reported() {
        let path = std::env::temp_dir().join("jstream-document-missing.json");
        let _ = fs::remove_file(&path);
        assert!(Document::open(path, 1, 1, &Settings::default()).is_err());
    }
}
