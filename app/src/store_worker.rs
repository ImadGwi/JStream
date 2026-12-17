//! Per-tab record worker.
//!
//! All record reads, index lookups and lazy expansions happen on this thread,
//! so the UI thread only ever looks at memory. The worker owns the
//! byte-budgeted [`RecordStore`]; the UI sends requests and receives small
//! results (row summaries, outlines and node text) through channels.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use large_json_core::{
    NodeSpan, Outline, RecordSpan, RecordStore, RecordSummary, RootKind, SharedIndex, SharedSource,
    StoreConfig, ValueKind,
};

/// Bytes read for a scalar root value.
const ROOT_TEXT_LIMIT: usize = 4096;

/// Maximum text returned by a node-text request.
pub const NODE_TEXT_LIMIT: usize = 512;

/// Maximum text returned by a "copy value" request.
pub const COPY_LIMIT: usize = 32 * 1024 * 1024;

/// Records fetched per span-cache page.
const PAGE_RECORDS: u64 = 256;

/// A cached page of record spans.
#[derive(Debug, Default)]
struct SpanWindow {
    first: u64,
    spans: Vec<RecordSpan>,
}

impl SpanWindow {
    fn get(&self, number: u64) -> Option<RecordSpan> {
        let offset = number.checked_sub(self.first)?;
        let index = usize::try_from(offset).ok()?;
        self.spans.get(index).copied()
    }

    fn set(&mut self, first: u64, spans: Vec<RecordSpan>) {
        self.first = first;
        self.spans = spans;
    }

    fn clear(&mut self) {
        self.first = 0;
        self.spans.clear();
    }
}

/// One request to the record worker.
#[derive(Debug)]
pub enum StoreCommand {
    /// Summary for the record list.
    Summary {
        /// Worker epoch.
        epoch: u64,
        /// Record number.
        number: u64,
    },
    /// Kind, root node and outline of a whole record.
    Root {
        /// Worker epoch.
        epoch: u64,
        /// Record number.
        number: u64,
    },
    /// Direct children of one node.
    Expand {
        /// Worker epoch.
        epoch: u64,
        /// Record number.
        number: u64,
        /// Node to expand.
        node: NodeSpan,
    },
    /// Kind and display text of one node.
    Node {
        /// Worker epoch.
        epoch: u64,
        /// Record number.
        number: u64,
        /// Node to read.
        node: NodeSpan,
        /// Maximum text length.
        max_text: usize,
    },
    /// Full display text for the clipboard.
    Copy {
        /// Record number.
        number: u64,
        /// Node to copy; `None` means the whole record value.
        node: Option<NodeSpan>,
    },
    /// Raw text of one record, for the editor.
    EditText {
        /// Worker epoch.
        epoch: u64,
        /// Record number.
        number: u64,
        /// Maximum record size accepted.
        max_bytes: usize,
    },
    /// Apply new settings.
    Configure {
        /// Root kind of the file.
        root: RootKind,
        /// Cache settings.
        config: StoreConfig,
        /// Active cache budget in bytes.
        budget: u64,
    },
    /// Records currently visible; they are never evicted.
    PinVisible(Vec<u64>),
    /// Drop every cached record.
    Clear,
    /// Stop the worker.
    Shutdown,
}

/// Kind and short text of one node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeValue {
    /// Value kind.
    pub kind: ValueKind,
    /// Display text.
    pub text: String,
}

/// Result of a root request.
#[derive(Debug)]
pub struct RootValue {
    /// Byte range of the record's value (the key of an object-root record is
    /// skipped).
    pub node: NodeSpan,
    /// Kind of the value.
    pub kind: ValueKind,
    /// Direct children for a container.
    pub outline: Option<Arc<Outline>>,
    /// Display text for a scalar.
    pub text: Option<String>,
}

/// One reply from the record worker.
#[derive(Debug)]
pub enum StoreReply {
    /// A row summary. `None` means the record is not indexed yet.
    Summary {
        /// Worker epoch.
        epoch: u64,
        /// Record number.
        number: u64,
        /// Span located for the record, so the UI can cache it.
        span: Option<RecordSpan>,
        /// Summary or error.
        result: Result<Option<RecordSummary>, String>,
    },
    /// A whole-record description. `None` means the record is not indexed yet.
    Root {
        /// Worker epoch.
        epoch: u64,
        /// Record number.
        number: u64,
        /// Root value or error.
        result: Result<Option<RootValue>, String>,
    },
    /// Children of one node.
    Outline {
        /// Worker epoch.
        epoch: u64,
        /// Record number.
        number: u64,
        /// Node that was expanded.
        node_start: u64,
        /// Outline or error.
        result: Result<Option<Arc<Outline>>, String>,
    },
    /// Kind and text of one node. `None` means the record is not indexed yet.
    Node {
        /// Worker epoch.
        epoch: u64,
        /// Record number.
        number: u64,
        /// Node that was read.
        node_start: u64,
        /// Value or error.
        result: Result<Option<NodeValue>, String>,
    },
    /// Text for the clipboard.
    Copied {
        /// Value or error.
        result: Result<String, String>,
    },
    /// Text for the editor.
    EditText {
        /// Worker epoch.
        epoch: u64,
        /// Record number.
        number: u64,
        /// Span located for the record, so the editor knows which bytes to replace.
        span: Option<RecordSpan>,
        /// Raw record text or error.
        result: Result<String, String>,
    },
}

/// A running record worker.
pub struct StoreWorker {
    commands: Sender<StoreCommand>,
    replies: Receiver<StoreReply>,
    usage: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for StoreWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreWorker")
            .field("used", &self.usage.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl StoreWorker {
    /// Starts a worker with an empty cache.
    pub fn start(
        source: SharedSource,
        index: SharedIndex,
        budget: u64,
        config: StoreConfig,
        root: RootKind,
    ) -> io::Result<Self> {
        let (commands, command_rx) = mpsc::channel();
        let (reply_tx, replies) = mpsc::channel();
        let usage = Arc::new(AtomicU64::new(0));
        let thread_usage = Arc::clone(&usage);

        let handle = thread::Builder::new()
            .name("json-record-store".to_string())
            .spawn(move || {
                run(
                    source,
                    index,
                    budget,
                    config,
                    root,
                    command_rx,
                    reply_tx,
                    thread_usage,
                )
            })?;

        Ok(Self {
            commands,
            replies,
            usage,
            handle: Some(handle),
        })
    }

    /// Sends a command. Errors mean the worker has stopped.
    pub fn send(&self, command: StoreCommand) -> bool {
        self.commands.send(command).is_ok()
    }

    /// Non-blocking reply drain.
    pub fn drain(&self) -> Vec<StoreReply> {
        self.replies.try_iter().collect()
    }

    /// Bytes accounted by the worker's record cache.
    pub fn used_bytes(&self) -> u64 {
        self.usage.load(Ordering::Relaxed)
    }
}

impl Drop for StoreWorker {
    fn drop(&mut self) {
        let _ = self.commands.send(StoreCommand::Shutdown);
        // Do not join: a worker can be in the middle of a large streamed read.
        // It owns no state the UI needs and exits when the channel closes.
        self.handle.take();
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    source: SharedSource,
    index: SharedIndex,
    budget: u64,
    config: StoreConfig,
    root: RootKind,
    commands: Receiver<StoreCommand>,
    replies: Sender<StoreReply>,
    usage: Arc<AtomicU64>,
) {
    let mut store = RecordStore::with_config(source.clone(), budget, config);
    store.set_root_kind(root);
    let mut window = SpanWindow::default();

    while let Ok(command) = commands.recv() {
        match command {
            StoreCommand::Summary { epoch, number } => {
                let mut located = None;
                let result = (|| {
                    let Some(span) = locate(&index, &source, &mut window, number)? else {
                        return Ok(None);
                    };
                    located = Some(span);
                    store
                        .summary(number, span)
                        .map(Some)
                        .map_err(|error| error.to_string())
                })();
                usage.store(store.used_bytes(), Ordering::Relaxed);
                let _ = replies.send(StoreReply::Summary {
                    epoch,
                    number,
                    span: located,
                    result,
                });
            }
            StoreCommand::Root { epoch, number } => {
                let result = (|| {
                    let Some(span) = locate(&index, &source, &mut window, number)? else {
                        return Ok(None);
                    };
                    read_root(&mut store, number, span).map(Some)
                })();
                usage.store(store.used_bytes(), Ordering::Relaxed);
                let _ = replies.send(StoreReply::Root {
                    epoch,
                    number,
                    result,
                });
            }
            StoreCommand::Expand {
                epoch,
                number,
                node,
            } => {
                let result = (|| {
                    let Some(span) = locate(&index, &source, &mut window, number)? else {
                        return Ok(None);
                    };
                    store
                        .expand(number, span, node)
                        .map_err(|error| error.to_string())
                })();
                usage.store(store.used_bytes(), Ordering::Relaxed);
                let _ = replies.send(StoreReply::Outline {
                    epoch,
                    number,
                    node_start: node.start,
                    result,
                });
            }
            StoreCommand::Node {
                epoch,
                number,
                node,
                max_text,
            } => {
                let result = (|| {
                    let Some(span) = locate(&index, &source, &mut window, number)? else {
                        return Ok(None);
                    };
                    read_node(&mut store, number, span, node, max_text).map(Some)
                })();
                usage.store(store.used_bytes(), Ordering::Relaxed);
                let _ = replies.send(StoreReply::Node {
                    epoch,
                    number,
                    node_start: node.start,
                    result,
                });
            }
            StoreCommand::Copy { number, node } => {
                let result = (|| {
                    let Some(span) = locate(&index, &source, &mut window, number)? else {
                        return Err("the record is not indexed yet".to_string());
                    };
                    let node = match node {
                        Some(node) => node,
                        None => store
                            .root_span(number, span)
                            .map_err(|error| error.to_string())?,
                    };
                    store
                        .node_copy_text(number, span, node, COPY_LIMIT)
                        .map_err(|error| error.to_string())
                })();
                usage.store(store.used_bytes(), Ordering::Relaxed);
                let _ = replies.send(StoreReply::Copied { result });
            }
            StoreCommand::EditText {
                epoch,
                number,
                max_bytes,
            } => {
                let mut located = None;
                let result = (|| {
                    let Some(span) = locate(&index, &source, &mut window, number)? else {
                        return Err("the record is not indexed yet".to_string());
                    };
                    located = Some(span);
                    store
                        .record_text(span, max_bytes)
                        .map_err(|error| error.to_string())
                })();
                let _ = replies.send(StoreReply::EditText {
                    epoch,
                    number,
                    span: located,
                    result,
                });
            }
            StoreCommand::Configure {
                root,
                config,
                budget,
            } => {
                store.set_root_kind(root);
                store.set_config(config);
                store.set_budget_limit(budget);
                usage.store(store.used_bytes(), Ordering::Relaxed);
            }
            StoreCommand::PinVisible(numbers) => {
                store.pin_visible(numbers);
                usage.store(store.used_bytes(), Ordering::Relaxed);
            }
            StoreCommand::Clear => {
                store.clear();
                window.clear();
                usage.store(0, Ordering::Relaxed);
            }
            StoreCommand::Shutdown => break,
        }
    }
}

fn locate(
    index: &SharedIndex,
    source: &SharedSource,
    window: &mut SpanWindow,
    number: u64,
) -> Result<Option<RecordSpan>, String> {
    if let Some(span) = window.get(number) {
        return Ok(Some(span));
    }

    let first = number / PAGE_RECORDS * PAGE_RECORDS;
    let spans = index
        .read(|index| index.read_spans(source, first, PAGE_RECORDS as usize))
        .map_err(|error| error.to_string())?;
    window.set(first, spans);
    Ok(window.get(number))
}

fn read_root(store: &mut RecordStore, number: u64, span: RecordSpan) -> Result<RootValue, String> {
    let node = store
        .root_span(number, span)
        .map_err(|error| error.to_string())?;
    let kind = store
        .node_kind(number, span, node)
        .map_err(|error| error.to_string())?;
    let outline = if kind.is_container() {
        store
            .root_outline(number, span)
            .map_err(|error| error.to_string())?
    } else {
        None
    };
    let text = if outline.is_none() {
        Some(
            store
                .node_text(number, span, node, ROOT_TEXT_LIMIT)
                .map_err(|error| error.to_string())?,
        )
    } else {
        None
    };
    Ok(RootValue {
        node,
        kind,
        outline,
        text,
    })
}

fn read_node(
    store: &mut RecordStore,
    number: u64,
    span: RecordSpan,
    node: NodeSpan,
    max_text: usize,
) -> Result<NodeValue, String> {
    let kind = store
        .node_kind(number, span, node)
        .map_err(|error| error.to_string())?;
    let text = if kind.is_container() {
        String::new()
    } else {
        store
            .node_text(number, span, node, max_text)
            .map_err(|error| error.to_string())?
    };
    Ok(NodeValue { kind, text })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(start: u64, end: u64) -> RecordSpan {
        RecordSpan {
            start,
            end,
            incomplete: false,
        }
    }

    #[test]
    fn span_windows_are_relative_to_their_first_record() {
        let mut window = SpanWindow::default();
        assert!(window.get(10).is_none());

        window.set(10, vec![span(1, 2), span(2, 4)]);
        assert_eq!(window.get(10), Some(span(1, 2)));
        assert_eq!(window.get(11), Some(span(2, 4)));
        assert!(window.get(9).is_none());
        assert!(window.get(12).is_none());

        window.clear();
        assert!(window.get(10).is_none());
    }
}
