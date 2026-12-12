//! Helpers shared by the crate's unit tests.
//!
//! This module is only compiled for `cargo test`.

use std::io;
use std::sync::Arc;

use crate::file_source::{FileIdentity, FileSource, SharedSource};

/// A [`FileSource`] backed by a byte vector, for tests that do not need a real
/// file on disk.
pub(crate) struct MemorySource {
    data: Vec<u8>,
}

impl MemorySource {
    /// Builds a source from in-memory bytes.
    pub(crate) fn new(data: impl Into<Vec<u8>>) -> Self {
        Self { data: data.into() }
    }

    /// Builds a source wrapped in an `Arc`, ready to hand to a reader.
    pub(crate) fn shared(data: impl Into<Vec<u8>>) -> SharedSource {
        Arc::new(Self::new(data))
    }
}

impl FileSource for MemorySource {
    fn len(&self) -> io::Result<u64> {
        Ok(self.data.len() as u64)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.data.len() as u64 {
            return Ok(0);
        }
        let start = offset as usize;
        let count = (self.data.len() - start).min(buf.len());
        buf[..count].copy_from_slice(&self.data[start..start + count]);
        Ok(count)
    }

    fn identity(&self) -> io::Result<FileIdentity> {
        Ok(FileIdentity {
            len: self.data.len() as u64,
            modified: None,
        })
    }
}
