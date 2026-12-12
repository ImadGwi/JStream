//! Index sidecar files.
//!
//! The sparse index is small, so it can be saved next to the app's data and
//! loaded the next time the same unchanged file is opened. The sidecar name is
//! derived from the file path, its size and its modification time, so a changed
//! file simply gets a different name and never loads a stale index.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::file_source::FileIdentity;
use crate::index::SparseIndex;
use crate::settings::index_dir;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn hash_bytes(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(FNV_PRIME);
    }
}

/// Stable hash of a file path and identity.
///
/// The value is used only to name a sidecar; it is not a security hash.
pub fn identity_hash(path: &Path, identity: FileIdentity) -> u64 {
    let mut hash = FNV_OFFSET;
    hash_bytes(&mut hash, path.to_string_lossy().as_bytes());
    hash_bytes(&mut hash, &identity.len.to_le_bytes());
    let modified = identity
        .modified
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    hash_bytes(&mut hash, &modified.to_le_bytes());
    hash
}

/// Path of the sidecar for `path` with the given identity.
pub fn sidecar_path(path: &Path, identity: FileIdentity) -> PathBuf {
    index_dir().join(format!("{:016x}.idx", identity_hash(path, identity)))
}

/// Saves the index, replacing any previous sidecar for the same identity.
pub fn save(path: &Path, identity: FileIdentity, index: &SparseIndex) -> io::Result<PathBuf> {
    let sidecar = sidecar_path(path, identity);
    if let Some(parent) = sidecar.parent() {
        fs::create_dir_all(parent)?;
    }

    let temporary = sidecar.with_extension("tmp");
    fs::write(&temporary, index.to_bytes())?;
    if sidecar.exists() {
        let _ = fs::remove_file(&sidecar);
    }
    fs::rename(&temporary, &sidecar)?;
    Ok(sidecar)
}

/// Loads a sidecar for an unchanged file.
///
/// Returns `Ok(None)` when there is no sidecar. A corrupt sidecar is removed
/// and treated as missing, because the file can always be indexed again.
pub fn load(path: &Path, identity: FileIdentity) -> io::Result<Option<SparseIndex>> {
    let sidecar = sidecar_path(path, identity);
    let bytes = match fs::read(&sidecar) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };

    match SparseIndex::from_bytes(&bytes) {
        Ok(index) => Ok(Some(index)),
        Err(_) => {
            let _ = fs::remove_file(&sidecar);
            Ok(None)
        }
    }
}

/// Deletes the sidecar for `path`, if one exists.
pub fn remove(path: &Path, identity: FileIdentity) -> io::Result<()> {
    match fs::remove_file(sidecar_path(path, identity)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::Scanner;
    use std::time::Duration;

    fn sample_index(json: &[u8]) -> SparseIndex {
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
        index
    }

    fn identity(len: u64, seconds: u64) -> FileIdentity {
        FileIdentity {
            len,
            modified: Some(UNIX_EPOCH + Duration::from_secs(seconds)),
        }
    }

    #[test]
    fn identity_hash_changes_with_size_and_time() {
        let path = Path::new("C:/data/file.json");
        let base = identity(100, 10);
        assert_eq!(identity_hash(path, base), identity_hash(path, base));
        assert_ne!(
            identity_hash(path, base),
            identity_hash(path, identity(101, 10))
        );
        assert_ne!(
            identity_hash(path, base),
            identity_hash(path, identity(100, 11))
        );
        assert_ne!(
            identity_hash(path, base),
            identity_hash(Path::new("C:/data/other.json"), base)
        );
    }

    #[test]
    fn sidecars_round_trip() {
        let index = sample_index(br#"[{"a":1},{"b":2},{"c":3}]"#);
        let path = Path::new("C:/data/round-trip.json");
        let id = identity(20, 12345);

        let saved = save(path, id, &index).unwrap();
        let loaded = load(path, id).unwrap().expect("sidecar should load");
        assert_eq!(loaded.record_count(), index.record_count());
        assert_eq!(loaded.bytes_scanned(), index.bytes_scanned());
        assert_eq!(loaded.last_record_end(), index.last_record_end());
        assert_eq!(loaded.root_kind(), index.root_kind());

        remove(path, id).unwrap();
        assert!(!saved.exists());
        assert!(load(path, id).unwrap().is_none());
    }

    #[test]
    fn a_different_identity_does_not_load_the_old_index() {
        let index = sample_index(br#"[1,2,3]"#);
        let path = Path::new("C:/data/changed.json");
        let old = identity(5, 100);
        let new = identity(6, 100);

        save(path, old, &index).unwrap();
        assert!(load(path, new).unwrap().is_none());
        remove(path, old).unwrap();
    }

    #[test]
    fn a_corrupt_sidecar_is_removed_and_ignored() {
        let path = Path::new("C:/data/corrupt.json");
        let id = identity(5, 100);
        let sidecar = sidecar_path(path, id);
        if let Some(parent) = sidecar.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&sidecar, b"not an index").unwrap();

        assert!(load(path, id).unwrap().is_none());
        assert!(!sidecar.exists());
    }
}
