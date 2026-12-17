//! Sparse index of record positions.
//!
//! A full index would store one offset per record. On a file with 500 million
//! records that is several gigabytes, which defeats the purpose of the
//! application. Instead the index stores one checkpoint every N records
//! (default 1024). To reach record K, the app jumps to the nearest checkpoint
//! at or before K and scans forward the remaining (at most N) records.
//!
//! Checkpoints are kept as deltas from the previous checkpoint offset. The
//! in-memory cost is the same as storing absolute offsets (8 bytes each), but
//! the delta form compresses well when the index is saved to disk in a later
//! step.
//!
//! The index is built incrementally by the background indexer through
//! [`SparseIndex::add_record`], so navigation works while indexing is still
//! running.

use std::io;

use crate::chunk_reader::ChunkReader;
use crate::file_source::{SharedSource, DEFAULT_CHUNK_SIZE};
use crate::scanner::{RecordSpan, RootKind, Scanner};

/// Default number of records between two checkpoints.
pub const DEFAULT_CHECKPOINT_INTERVAL: u64 = 1024;

/// Magic bytes at the start of an index sidecar.
const SIDECAR_MAGIC: &[u8; 4] = b"LJVI";
/// Current sidecar format version.
const SIDECAR_VERSION: u32 = 1;

/// Sparse map from record numbers to byte offsets.
#[derive(Debug, Clone)]
pub struct SparseIndex {
    interval: u64,
    /// Offset deltas. Checkpoint `i` covers record `i * interval`; its absolute
    /// offset is the sum of `deltas[0..=i]`.
    deltas: Vec<u64>,
    last_checkpoint_offset: u64,
    records: u64,
    bytes_scanned: u64,
    last_record_end: u64,
    complete: bool,
    root: RootKind,
}

impl Default for SparseIndex {
    fn default() -> Self {
        Self::new(DEFAULT_CHECKPOINT_INTERVAL)
    }
}

impl SparseIndex {
    /// Creates an empty index. `interval` is raised to at least 1.
    pub fn new(interval: u64) -> Self {
        Self {
            interval: interval.max(1),
            deltas: Vec::new(),
            last_checkpoint_offset: 0,
            records: 0,
            bytes_scanned: 0,
            last_record_end: 0,
            complete: false,
            root: RootKind::Empty,
        }
    }

    /// Number of records between two checkpoints.
    pub fn interval(&self) -> u64 {
        self.interval
    }

    /// Number of records known to the index so far.
    pub fn record_count(&self) -> u64 {
        self.records
    }

    /// Number of bytes scanned so far. Used to bound rescanning when the index
    /// is still incomplete.
    pub fn bytes_scanned(&self) -> u64 {
        self.bytes_scanned
    }

    /// Offset just past the last complete record.
    ///
    /// Indexing can resume here after a pause without re-reading the whole
    /// file, because a record boundary is a safe place to restart the scanner.
    pub fn last_record_end(&self) -> u64 {
        self.last_record_end
    }

    /// True when the whole file has been indexed.
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// Root kind detected by the scanner, or [`RootKind::Empty`] before the
    /// first record.
    pub fn root_kind(&self) -> RootKind {
        self.root
    }

    /// Number of stored checkpoints.
    pub fn checkpoint_count(&self) -> usize {
        self.deltas.len()
    }

    /// Records the root kind. The indexer calls this once the scanner has
    /// decided what the file contains.
    pub fn set_root_kind(&mut self, root: RootKind) {
        self.root = root;
    }

    /// Updates the number of bytes scanned for progress reporting.
    pub fn set_bytes_scanned(&mut self, bytes: u64) {
        self.bytes_scanned = bytes.max(self.bytes_scanned);
    }

    /// Marks the index as complete.
    pub fn set_complete(&mut self) {
        self.complete = true;
    }

    /// Adds the next record, in file order.
    ///
    /// Must be called once per record, including incomplete ones. Every
    /// `interval`-th record also stores a checkpoint.
    pub fn add_record(&mut self, span: &RecordSpan) {
        if self.records.is_multiple_of(self.interval) {
            let delta = if self.deltas.is_empty() {
                span.start
            } else {
                span.start.saturating_sub(self.last_checkpoint_offset)
            };
            self.deltas.push(delta);
            self.last_checkpoint_offset = span.start;
        }
        self.records += 1;
        self.last_record_end = span.end.max(self.last_record_end);
    }

    /// Absolute offset of checkpoint `index`, decoded from the deltas.
    pub fn checkpoint_offset(&self, index: usize) -> Option<u64> {
        if index >= self.deltas.len() {
            return None;
        }
        let mut offset = 0u64;
        for delta in &self.deltas[..=index] {
            offset = offset.saturating_add(*delta);
        }
        Some(offset)
    }

    /// Checkpoint at or before `record`, as `(record number, byte offset)`.
    pub fn checkpoint_for(&self, record: u64) -> Option<(u64, u64)> {
        let index = (record / self.interval) as usize;
        let offset = self.checkpoint_offset(index)?;
        Some((index as u64 * self.interval, offset))
    }

    /// Serializes the index into a compact binary form.
    ///
    /// The format is little-endian and fixed-size, so a sidecar for millions of
    /// checkpoints stays small and can be written without a serializer.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(50 + self.deltas.len() * 8);
        out.extend_from_slice(SIDECAR_MAGIC);
        out.extend_from_slice(&SIDECAR_VERSION.to_le_bytes());
        out.extend_from_slice(&self.interval.to_le_bytes());
        out.extend_from_slice(&self.records.to_le_bytes());
        out.extend_from_slice(&self.bytes_scanned.to_le_bytes());
        out.extend_from_slice(&self.last_record_end.to_le_bytes());
        out.push(u8::from(self.complete));
        out.push(root_code(self.root));
        out.extend_from_slice(&(self.deltas.len() as u64).to_le_bytes());
        for delta in &self.deltas {
            out.extend_from_slice(&delta.to_le_bytes());
        }
        out
    }

    /// Restores an index written by [`SparseIndex::to_bytes`].
    ///
    /// Returns an error for a truncated, corrupt or incompatible sidecar.
    pub fn from_bytes(bytes: &[u8]) -> io::Result<Self> {
        let mut reader = ByteReader::new(bytes);

        if reader.take(4)? != &SIDECAR_MAGIC[..] {
            return Err(invalid("not an index sidecar"));
        }
        let version = reader.u32()?;
        if version != SIDECAR_VERSION {
            return Err(invalid("unsupported index sidecar version"));
        }

        let interval = reader.u64()?;
        let records = reader.u64()?;
        let bytes_scanned = reader.u64()?;
        let last_record_end = reader.u64()?;
        let complete = reader.u8()? != 0;
        let root = root_from_code(reader.u8()?)?;
        let count = reader.u64()?;
        let count = usize::try_from(count).map_err(|_| invalid("too many checkpoints"))?;

        let expected = if records == 0 {
            0
        } else {
            records.div_ceil(interval.max(1)) as usize
        };
        if count != expected {
            return Err(invalid("checkpoint count does not match record count"));
        }

        let mut deltas = Vec::with_capacity(count);
        for _ in 0..count {
            deltas.push(reader.u64()?);
        }
        if !reader.is_empty() {
            return Err(invalid("trailing bytes in index sidecar"));
        }

        let mut last_checkpoint_offset = 0u64;
        for delta in &deltas {
            last_checkpoint_offset = last_checkpoint_offset.saturating_add(*delta);
        }

        Ok(Self {
            interval: interval.max(1),
            deltas,
            last_checkpoint_offset,
            records,
            bytes_scanned,
            last_record_end,
            complete,
            root,
        })
    }

    /// Rewinds the index so `record` and every later record will be scanned
    /// again.
    ///
    /// The sparse index can only resume at a checkpoint boundary, so it drops
    /// the suffix starting at the nearest checkpoint at or before `record`
    /// (at most `interval - 1` records before it). Earlier checkpoints are
    /// kept, the root kind is kept, and the index is marked incomplete.
    /// Returns the first record that must be re-indexed.
    ///
    /// After a record is edited, call this with the edited record number and
    /// hand the index to [`crate::Indexer::start_with_index`]; scanning then
    /// starts at the retained checkpoint offset instead of at byte zero.
    pub fn rewind_to_record(&mut self, record: u64) -> u64 {
        let interval = self.interval.max(1);
        if self.records == 0 {
            self.last_checkpoint_offset = 0;
            self.bytes_scanned = 0;
            self.last_record_end = 0;
            self.complete = false;
            return 0;
        }
        let target = record.min(self.records - 1);
        let boundary_record = target / interval * interval;
        let boundary_checkpoint = (boundary_record / interval) as usize;

        // The checkpoint at `boundary_record` itself is dropped and rebuilt by
        // the scanner. Retain every earlier checkpoint and make the previous
        // one the base for the next delta. For the very first checkpoint its
        // offset is the start of record 0: resuming from there skips any BOM,
        // root bracket, or whitespace before that record.
        let boundary_offset = self.checkpoint_offset(boundary_checkpoint).unwrap_or(0);
        self.deltas.truncate(boundary_checkpoint);
        self.last_checkpoint_offset = if boundary_checkpoint == 0 {
            0
        } else {
            self.checkpoint_offset(boundary_checkpoint - 1).unwrap_or(0)
        };
        self.records = boundary_record;
        self.bytes_scanned = boundary_offset;
        self.last_record_end = boundary_offset;
        self.complete = false;
        boundary_record
    }

    /// Reads up to `max` consecutive record spans starting at `start_record`.
    ///
    /// Used by the UI to fill a window of rows. Starts from the nearest
    /// checkpoint and scans forward once, so filling a page costs one
    /// checkpoint scan instead of one per row.
    pub fn read_spans(
        &self,
        source: &SharedSource,
        start_record: u64,
        max: usize,
    ) -> io::Result<Vec<RecordSpan>> {
        if max == 0 || start_record >= self.records {
            return Ok(Vec::new());
        }

        let Some(first) = self.locate(source, start_record)? else {
            return Ok(Vec::new());
        };

        let mut spans = Vec::with_capacity(max.min(4096));
        spans.push(first);
        if spans.len() >= max {
            return Ok(spans);
        }

        let end = self.bytes_scanned.max(first.end);
        if end <= first.end {
            return Ok(spans);
        }

        let mut scanner = Scanner::resume(self.root, first.end);
        let mut reader = ChunkReader::new(source.clone(), first.end, end, DEFAULT_CHUNK_SIZE)?;
        while let Some(chunk) = reader.next_chunk()? {
            scanner.feed(chunk.offset(), chunk.data(), &mut |span| {
                if spans.len() < max {
                    spans.push(span);
                }
            });
            if spans.len() >= max {
                break;
            }
        }

        if spans.len() < max {
            scanner.finish(end, &mut |span| {
                if spans.len() < max {
                    spans.push(span);
                }
            });
        }

        Ok(spans)
    }

    /// Finds the span of `record`, or `None` when the record is not indexed
    /// yet.
    ///
    /// Scans at most one checkpoint interval worth of records, starting from
    /// the nearest checkpoint. Only the already-scanned part of the file is
    /// searched, so callers can use this while indexing is still running.
    pub fn locate(&self, source: &SharedSource, record: u64) -> io::Result<Option<RecordSpan>> {
        if record >= self.records {
            return Ok(None);
        }

        let (start_record, start_offset) = match self.checkpoint_for(record) {
            Some(found) => found,
            None => return Ok(None),
        };

        // A checkpoint can only be scanned up to where indexing has reached.
        let end = self.bytes_scanned.max(start_offset);
        if end <= start_offset {
            return Ok(None);
        }

        let mut scanner = Scanner::resume(self.root, start_offset);
        let mut reader = ChunkReader::new(source.clone(), start_offset, end, DEFAULT_CHUNK_SIZE)?;
        let mut number = start_record;
        let mut found: Option<RecordSpan> = None;

        while let Some(chunk) = reader.next_chunk()? {
            scanner.feed(chunk.offset(), chunk.data(), &mut |span| {
                if found.is_none() {
                    if number == record {
                        found = Some(span);
                    }
                    number += 1;
                }
            });
            if found.is_some() {
                break;
            }
        }

        if found.is_none() {
            scanner.finish(end, &mut |span| {
                if found.is_none() {
                    if number == record {
                        found = Some(span);
                    }
                    number += 1;
                }
            });
        }

        Ok(found)
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn root_code(root: RootKind) -> u8 {
    match root {
        RootKind::Array => 0,
        RootKind::Object => 1,
        RootKind::Scalar => 2,
        RootKind::Empty => 3,
    }
}

fn root_from_code(code: u8) -> io::Result<RootKind> {
    match code {
        0 => Ok(RootKind::Array),
        1 => Ok(RootKind::Object),
        2 => Ok(RootKind::Scalar),
        3 => Ok(RootKind::Empty),
        _ => Err(invalid("unknown root kind in index sidecar")),
    }
}

struct ByteReader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> ByteReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn take(&mut self, count: usize) -> io::Result<&'a [u8]> {
        let end = self
            .position
            .checked_add(count)
            .ok_or_else(|| invalid("index sidecar is truncated"))?;
        let slice = self
            .bytes
            .get(self.position..end)
            .ok_or_else(|| invalid("index sidecar is truncated"))?;
        self.position = end;
        Ok(slice)
    }

    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> io::Result<u32> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> io::Result<u64> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn is_empty(&self) -> bool {
        self.position >= self.bytes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::MemorySource;

    fn build_index(json: &[u8], interval: u64) -> (SparseIndex, Vec<RecordSpan>) {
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

    #[test]
    fn stores_one_checkpoint_per_interval() {
        let json = br#"[{"n":0},{"n":1},{"n":2},{"n":3},{"n":4}]"#;
        let (index, spans) = build_index(json, 2);

        assert_eq!(index.record_count(), 5);
        assert_eq!(index.checkpoint_count(), 3); // records 0, 2 and 4
        assert_eq!(index.checkpoint_offset(0), Some(spans[0].start));
        assert_eq!(index.checkpoint_offset(1), Some(spans[2].start));
        assert_eq!(index.checkpoint_offset(2), Some(spans[4].start));
        assert_eq!(index.checkpoint_offset(3), None);
        assert!(index.is_complete());
    }

    #[test]
    fn locates_every_record() {
        let json = br#"[{"n":0},{"n":1},{"n":2},{"n":3},{"n":4}]"#;
        let (index, spans) = build_index(json, 2);
        let source = MemorySource::shared(json.to_vec());

        for (expected_number, expected) in spans.iter().enumerate() {
            let found = index.locate(&source, expected_number as u64).unwrap();
            assert_eq!(found, Some(*expected), "record {expected_number}");
        }
        assert_eq!(index.locate(&source, 5).unwrap(), None);
    }

    #[test]
    fn locates_records_from_various_checkpoints() {
        // Many small records, so that rescanning crosses several read chunks.
        let mut json = String::from("[");
        for number in 0..300 {
            if number > 0 {
                json.push(',');
            }
            json.push_str(&format!(
                r#"{{"n":{number},"s":"padding padding padding"}}"#
            ));
        }
        json.push(']');

        let (index, spans) = build_index(json.as_bytes(), 16);
        let source = MemorySource::shared(json.clone().into_bytes());

        for number in [0usize, 15, 16, 17, 255, 299] {
            let found = index.locate(&source, number as u64).unwrap().unwrap();
            assert_eq!(found, spans[number], "record {number}");
        }
    }

    #[test]
    fn reads_a_window_of_records() {
        let json = br#"[{"n":0},{"n":1},{"n":2},{"n":3}]"#;
        let (index, spans) = build_index(json, 2);
        let source = MemorySource::shared(json.to_vec());

        let window = index.read_spans(&source, 1, 2).unwrap();
        assert_eq!(window, spans[1..3].to_vec());

        let window = index.read_spans(&source, 3, 10).unwrap();
        assert_eq!(window, spans[3..].to_vec());

        assert!(index.read_spans(&source, 9, 2).unwrap().is_empty());
        assert!(index.read_spans(&source, 0, 0).unwrap().is_empty());
    }

    #[test]
    fn rewinding_keeps_the_prefix_and_restarts_at_a_checkpoint() {
        let json = br#"[ {"n":0},{"n":1},{"n":2},{"n":3},{"n":4},{"n":5},{"n":6} ]"#;
        let (mut index, spans) = build_index(json, 3);
        assert_eq!(index.checkpoint_count(), 3); // records 0, 3 and 6

        let first = index.rewind_to_record(4);
        assert_eq!(first, 3);
        assert_eq!(index.record_count(), 3);
        assert!(!index.is_complete());
        assert_eq!(index.checkpoint_count(), 1);
        assert_eq!(index.checkpoint_offset(0), Some(spans[0].start));
        assert_eq!(index.bytes_scanned(), spans[3].start);
        assert_eq!(index.last_record_end(), spans[3].start);

        let source = MemorySource::shared(json.to_vec());
        for (number, expected) in spans.iter().enumerate().take(3) {
            assert_eq!(
                index.locate(&source, number as u64).unwrap(),
                Some(*expected)
            );
        }
        assert_eq!(index.locate(&source, 3).unwrap(), None);

        let first = index.rewind_to_record(0);
        assert_eq!(first, 0);
        assert_eq!(index.record_count(), 0);
        assert_eq!(index.checkpoint_count(), 0);
        assert_eq!(index.bytes_scanned(), spans[0].start);
        assert_eq!(index.last_record_end(), spans[0].start);
    }

    #[test]
    fn an_index_round_trips_through_its_binary_form() {
        let json = br#"[{"n":0},{"n":1},{"n":2},{"n":3},{"n":4}]"#;
        let (index, _) = build_index(json, 2);
        let bytes = index.to_bytes();
        let restored = SparseIndex::from_bytes(&bytes).unwrap();

        assert_eq!(restored.interval(), index.interval());
        assert_eq!(restored.record_count(), index.record_count());
        assert_eq!(restored.bytes_scanned(), index.bytes_scanned());
        assert_eq!(restored.last_record_end(), index.last_record_end());
        assert_eq!(restored.root_kind(), index.root_kind());
        assert!(restored.is_complete());
        assert_eq!(restored.checkpoint_count(), index.checkpoint_count());
        for checkpoint in 0..index.checkpoint_count() {
            assert_eq!(
                restored.checkpoint_offset(checkpoint),
                index.checkpoint_offset(checkpoint)
            );
        }
    }

    #[test]
    fn a_corrupt_sidecar_is_rejected() {
        assert!(SparseIndex::from_bytes(b"nope").is_err());

        let json = br#"[1,2,3]"#;
        let (index, _) = build_index(json, 2);
        let mut bytes = index.to_bytes();
        bytes[0] = b'X';
        assert!(SparseIndex::from_bytes(&bytes).is_err());

        let mut bytes = index.to_bytes();
        bytes.truncate(bytes.len() - 1);
        assert!(SparseIndex::from_bytes(&bytes).is_err());
    }

    #[test]
    fn index_of_an_incomplete_file_still_locates_known_records() {
        let json = br#"[{"a":1},{"b":2},{"c":"#;
        let (index, spans) = build_index(json, 1);
        let source = MemorySource::shared(json.to_vec());

        assert_eq!(spans.len(), 3);
        assert!(spans[2].incomplete);

        for number in 0..3u64 {
            let found = index.locate(&source, number).unwrap().unwrap();
            assert_eq!(found, spans[number as usize]);
        }
    }
}
