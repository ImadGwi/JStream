//! Positional, read-only access to files.
//!
//! The viewer never maps a file into memory and never reads a whole file at
//! once. Instead every byte on disk is addressed by an absolute offset and
//! read through [`FileSource`]. The trait exists so that the rest of the
//! engine does not care about the operating system and so that tests can use
//! an in-memory source.
//!
//! All offsets are `u64`. On a 50 GB file a 32-bit offset would overflow, so
//! `usize` and `u32` are never used for file positions.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

/// Default size of one read chunk: 1 MiB.
///
/// Indexing and search read the file in chunks of roughly this size. The
/// value is a starting point; callers may choose anything between about 64 KiB
/// and a few MiB.
pub const DEFAULT_CHUNK_SIZE: usize = 1024 * 1024;

/// A [`FileSource`] shared between threads.
///
/// One file handle is opened per tab and shared by the indexer, the prefetch
/// worker and search jobs.
pub type SharedSource = Arc<dyn FileSource>;

/// Size and modification time of a file.
///
/// Saved when a file is opened. Comparing a later snapshot with the saved one
/// tells the app whether the file changed on disk while it was open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    /// File length in bytes.
    pub len: u64,
    /// Last modification time, when the platform reports one.
    pub modified: Option<SystemTime>,
}

impl FileIdentity {
    /// True when the file has no bytes.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// A file that supports positional reads from several threads at once.
///
/// Implementations must be safe to share: the indexer, the prefetch worker and
/// search jobs read from the same source concurrently. They must not lock the
/// file on disk (Windows: full share mode) so that the user can still move or
/// delete it.
pub trait FileSource: Send + Sync {
    /// Current length of the file in bytes.
    fn len(&self) -> io::Result<u64>;

    /// Reads up to `buf.len()` bytes starting at `offset`.
    ///
    /// Returns the number of bytes read. A return value of `0` means the
    /// offset is at or past the end of the file. Reads never touch the file's
    /// seek position, so concurrent calls are allowed.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;

    /// Size and modification time, read from the file system.
    fn identity(&self) -> io::Result<FileIdentity>;

    /// True when the file has no bytes.
    fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Fills `buf` completely, starting at `offset`.
    ///
    /// Fails with [`io::ErrorKind::UnexpectedEof`] when the file ends before
    /// `buf` is full.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let read = self.read_at(offset + done as u64, &mut buf[done..])?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected end of file",
                ));
            }
            // Defensive: never trust an implementation to stay within `buf`.
            done += read.min(buf.len() - done);
        }
        Ok(())
    }
}

/// Length in bytes of a leading UTF-8 byte order mark, or `0` if there is none.
///
/// Call this with the first bytes of a file. The returned value is the offset
/// of the first real byte.
pub fn utf8_bom_len(bytes: &[u8]) -> usize {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        3
    } else {
        0
    }
}

/// Opens a file for positional reading.
///
/// On Windows the file is opened with full share mode (read, write and
/// delete), so other programs are not blocked and the file is not locked.
/// Wrap the result in `Arc` to share it between threads:
///
/// ```ignore
/// let source = Arc::new(open_file(path)?);
/// ```
pub fn open_file(path: impl AsRef<Path>) -> io::Result<DiskFile> {
    DiskFile::open(path)
}

/// A file on disk opened for positional reading.
pub struct DiskFile {
    file: File,
}

impl DiskFile {
    /// Opens the file read-only and without locking it.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = platform::open_read_only(path.as_ref())?;
        Ok(Self { file })
    }

    /// The underlying file handle, for callers that need raw access.
    pub fn file(&self) -> &File {
        &self.file
    }
}

impl std::fmt::Debug for DiskFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiskFile").finish_non_exhaustive()
    }
}

impl FileSource for DiskFile {
    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        platform::read_at(&self.file, offset, buf)
    }

    fn identity(&self) -> io::Result<FileIdentity> {
        let metadata = self.file.metadata()?;
        Ok(FileIdentity {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

#[cfg(unix)]
mod platform {
    use std::fs::File;
    use std::io;
    use std::os::unix::fs::FileExt;
    use std::path::Path;

    pub(super) fn open_read_only(path: &Path) -> io::Result<File> {
        std::fs::OpenOptions::new().read(true).open(path)
    }

    pub(super) fn read_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        file.read_at(buf, offset)
    }
}

#[cfg(windows)]
mod platform {
    use std::fs::File;
    use std::io;
    use std::os::windows::fs::{FileExt, OpenOptionsExt};
    use std::path::Path;

    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_SHARE_DELETE: u32 = 0x0000_0004;

    pub(super) fn open_read_only(path: &Path) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(path)
    }

    pub(super) fn read_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        file.seek_read(buf, offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_bom_is_detected() {
        assert_eq!(utf8_bom_len(&[0xEF, 0xBB, 0xBF, b'{']), 3);
        assert_eq!(utf8_bom_len(b"[]"), 0);
        assert_eq!(utf8_bom_len(&[]), 0);
        assert_eq!(utf8_bom_len(&[0xEF, 0xBB]), 0);
    }

    #[test]
    fn read_exact_at_fills_the_buffer() {
        let source = crate::test_support::MemorySource::new(b"0123456789".to_vec());
        let mut buf = [0u8; 4];
        source.read_exact_at(3, &mut buf).unwrap();
        assert_eq!(&buf, b"3456");
    }

    #[test]
    fn read_exact_at_reports_eof() {
        let source = crate::test_support::MemorySource::new(b"abc".to_vec());
        let mut buf = [0u8; 4];
        let err = source.read_exact_at(1, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn reading_past_the_end_returns_zero() {
        let source = crate::test_support::MemorySource::new(b"abc".to_vec());
        let mut buf = [0u8; 4];
        assert_eq!(source.read_at(3, &mut buf).unwrap(), 0);
        assert_eq!(source.read_at(99, &mut buf).unwrap(), 0);
    }

    #[test]
    fn disk_file_reads_by_offset() {
        let path =
            std::env::temp_dir().join(format!("jstream-file-source-{}.bin", std::process::id()));
        std::fs::write(&path, b"0123456789").unwrap();

        let file = open_file(&path).unwrap();
        assert_eq!(file.len().unwrap(), 10);
        assert_eq!(file.identity().unwrap().len, 10);

        let mut buf = [0u8; 4];
        file.read_exact_at(2, &mut buf).unwrap();
        assert_eq!(&buf, b"2345");

        drop(file);
        let _ = std::fs::remove_file(&path);
    }
}
