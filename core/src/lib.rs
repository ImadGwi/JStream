//! Core of JStream.
//!
//! This crate contains everything except the user interface: positional file
//! access, the tolerant scanner and sparse index, the record cache, search,
//! tab state, the memory budget manager and the NDJSON converter.
//!
//! Nothing here depends on a UI toolkit, so the engine can be built and tested
//! on its own.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod chunk_reader;
pub mod editor;
pub mod file_source;
pub mod index;
pub mod indexer;
pub mod memory;
pub mod ndjson;
pub mod record_store;
pub mod scanner;
pub mod search;
pub mod session;
pub mod settings;
pub mod sidecar;
pub mod value;

#[cfg(test)]
mod test_support;

pub use chunk_reader::{Chunk, ChunkReader};
pub use editor::{validate_record_text, write_edited_file, EditWrite, EDIT_LIMIT};
pub use file_source::{
    open_file, utf8_bom_len, DiskFile, FileIdentity, FileSource, SharedSource, DEFAULT_CHUNK_SIZE,
};
pub use index::{SparseIndex, DEFAULT_CHECKPOINT_INTERVAL};
pub use indexer::{
    IndexEvent, IndexEventReceiver, IndexProgress, Indexer, IndexerConfig, SharedIndex,
};
pub use memory::{ByteBudget, MemoryManager, MemoryPlan, TabUsage};
pub use ndjson::{
    default_output_path, ConvertConfig, ConvertEvent, ConvertEventReceiver, ConvertHandle,
    ConvertProgress, DEFAULT_CONVERT_CHUNK,
};
pub use record_store::{
    RecordStore, RecordSummary, StoreConfig, DEFAULT_LARGE_RECORD_THRESHOLD, DEFAULT_OUTLINE_LIMIT,
};
pub use scanner::{RecordSpan, RootKind, Scanner};
pub use search::{
    matches_record, SearchConfig, SearchEvent, SearchEventReceiver, SearchHandle, SearchHit,
    SearchProgress, SearchQuery,
};
pub use session::{session_path, Session, TabState};
pub use settings::{
    app_data_dir, converted_dir, index_dir, settings_path, InvalidLinePolicy, Settings,
};
pub use sidecar::{identity_hash, sidecar_path};
pub use value::{ChildNode, NodeSpan, Outline, ValueKind};

#[cfg(not(any(unix, windows)))]
compile_error!("JStream supports Windows and Linux only.");
