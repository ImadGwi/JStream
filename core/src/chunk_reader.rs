//! Sequential reading of a file in fixed-size chunks.
//!
//! The indexer, search jobs and the NDJSON converter all walk over byte ranges
//! of a file. [`ChunkReader`] hands out one chunk at a time from a shared
//! [`crate::file_source::FileSource`], so memory use stays bounded no matter
//! how large the file is:
//! at most one chunk buffer per reader is alive.

use std::io;

use crate::file_source::SharedSource;

/// One piece of a file produced by [`ChunkReader`].
#[derive(Debug, Clone, Copy)]
pub struct Chunk<'a> {
    offset: u64,
    data: &'a [u8],
}

impl<'a> Chunk<'a> {
    /// Absolute byte offset of the first byte in the chunk.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// The bytes of the chunk.
    pub fn data(&self) -> &'a [u8] {
        self.data
    }

    /// Absolute offset just past the last byte in the chunk.
    pub fn end(&self) -> u64 {
        self.offset + self.data.len() as u64
    }

    /// Number of bytes in the chunk.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// True when the chunk holds no bytes. A reader never produces an empty
    /// chunk; the method exists for completeness.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

/// Reads a byte range of a file front to back, one chunk at a time.
///
/// The reader keeps one reusable buffer, so calling [`next_chunk`] does not
/// allocate after the first call. Chunks are consecutive: the end offset of
/// one chunk is the start offset of the next one.
///
/// [`next_chunk`]: ChunkReader::next_chunk
pub struct ChunkReader {
    source: SharedSource,
    start: u64,
    position: u64,
    end: u64,
    chunk_size: usize,
    buf: Vec<u8>,
}

impl std::fmt::Debug for ChunkReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkReader")
            .field("position", &self.position)
            .field("end", &self.end)
            .field("chunk_size", &self.chunk_size)
            .finish_non_exhaustive()
    }
}

impl ChunkReader {
    /// Creates a reader over the byte range `start..end`.
    ///
    /// `start` and `end` are clamped to the current file length, so asking for
    /// more than the file holds is harmless. `chunk_size` is raised to at least
    /// `1` so that reading always makes progress.
    pub fn new(source: SharedSource, start: u64, end: u64, chunk_size: usize) -> io::Result<Self> {
        let file_len = source.len()?;
        let start = start.min(file_len);
        let end = end.clamp(start, file_len);
        let chunk_size = chunk_size.max(1);
        Ok(Self {
            source,
            start,
            position: start,
            end,
            chunk_size,
            buf: Vec::with_capacity(chunk_size),
        })
    }

    /// Creates a reader over the whole file.
    pub fn for_whole_file(source: SharedSource, chunk_size: usize) -> io::Result<Self> {
        let file_len = source.len()?;
        Self::new(source, 0, file_len, chunk_size)
    }

    /// Current read position: the offset of the next chunk.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// End of the range being read.
    pub fn end(&self) -> u64 {
        self.end
    }

    /// Chunk size in bytes (at least 1).
    pub fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    /// Bytes left to read.
    pub fn remaining(&self) -> u64 {
        self.end.saturating_sub(self.position)
    }

    /// True when every byte of the range has been handed out.
    pub fn is_finished(&self) -> bool {
        self.position >= self.end
    }

    /// Moves the read position to `position`, clamped to the reader's range.
    ///
    /// Used when search resumes just after the last hit. Moving backwards is
    /// allowed; chunks are always read forwards from the new position.
    pub fn seek(&mut self, position: u64) {
        self.position = position.clamp(self.start, self.end);
    }

    /// Returns the next chunk, or `None` at the end of the range.
    ///
    /// The chunk borrows the reader's internal buffer, so the borrow ends
    /// before the next call.
    pub fn next_chunk(&mut self) -> io::Result<Option<Chunk<'_>>> {
        if self.position >= self.end {
            return Ok(None);
        }

        let want = self.remaining().min(self.chunk_size as u64) as usize;
        self.buf.resize(want, 0);
        self.source.read_exact_at(self.position, &mut self.buf)?;

        let offset = self.position;
        self.position += want as u64;
        Ok(Some(Chunk {
            offset,
            data: &self.buf[..want],
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::MemorySource;

    fn collect(mut reader: ChunkReader) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(chunk) = reader.next_chunk().unwrap() {
            out.extend_from_slice(chunk.data());
        }
        out
    }

    #[test]
    fn reads_the_whole_file_in_order() {
        let data: Vec<u8> = (0..=255u8).collect();
        let source = MemorySource::shared(data.clone());
        let mut reader = ChunkReader::new(source, 0, 256, 10).unwrap();

        let mut collected = Vec::new();
        while let Some(chunk) = reader.next_chunk().unwrap() {
            assert_eq!(chunk.offset(), collected.len() as u64);
            assert_eq!(chunk.end(), chunk.offset() + chunk.len() as u64);
            collected.extend_from_slice(chunk.data());
        }

        assert_eq!(collected, data);
        assert!(reader.is_finished());
        assert!(reader.next_chunk().unwrap().is_none());
    }

    #[test]
    fn reads_only_the_requested_range() {
        let source = MemorySource::shared(b"abcdefghij".to_vec());
        let reader = ChunkReader::new(source, 2, 7, 2).unwrap();
        assert_eq!(collect(reader), b"cdefg");
    }

    #[test]
    fn clamps_the_end_to_the_file_length() {
        let source = MemorySource::shared(b"abc".to_vec());
        let reader = ChunkReader::new(source, 0, 100, 4).unwrap();
        assert_eq!(reader.end(), 3);
        assert_eq!(reader.remaining(), 3);
        assert_eq!(collect(reader), b"abc");
    }

    #[test]
    fn empty_range_yields_nothing() {
        let source = MemorySource::shared(b"abc".to_vec());
        let reader = ChunkReader::new(source, 2, 2, 4).unwrap();
        assert!(reader.is_finished());
        assert_eq!(collect(reader), b"");
    }

    #[test]
    fn zero_chunk_size_is_raised_to_one() {
        let source = MemorySource::shared(b"ab".to_vec());
        let reader = ChunkReader::new(source, 0, 2, 0).unwrap();
        assert_eq!(reader.chunk_size(), 1);
        assert_eq!(collect(reader), b"ab");
    }

    #[test]
    fn seek_moves_the_position_within_the_range() {
        let source = MemorySource::shared(b"0123456789".to_vec());
        let mut reader = ChunkReader::new(source, 1, 8, 3).unwrap();

        let first = reader.next_chunk().unwrap().unwrap();
        assert_eq!(first.offset(), 1);
        assert_eq!(first.data(), b"123");

        reader.seek(5);
        let chunk = reader.next_chunk().unwrap().unwrap();
        assert_eq!(chunk.offset(), 5);
        assert_eq!(chunk.data(), b"567");

        // Seeking past the end clamps to the end.
        reader.seek(1000);
        assert!(reader.is_finished());
        assert!(reader.next_chunk().unwrap().is_none());
    }

    #[test]
    fn whole_file_reader_starts_at_zero() {
        let source = MemorySource::shared(b"hello".to_vec());
        let reader = ChunkReader::for_whole_file(source, 2).unwrap();
        assert_eq!(reader.position(), 0);
        assert_eq!(reader.end(), 5);
        assert_eq!(collect(reader), b"hello");
    }
}
