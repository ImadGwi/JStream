//! Safe editing of one top-level record.
//!
//! An edit replaces exactly one record span and streams the rest of the file
//! around it into a temporary file in the same directory. The temporary file
//! is synced and then atomically renamed over the original, so a failed or
//! cancelled edit never leaves a half-written JSON file behind.
//!
//! Validation is deliberately strict: an array-root record must be one
//! complete JSON value, a scalar-root record must stay a scalar, and an
//! object-root record must be one `"key": value` member. That guarantees an
//! edit cannot split a record in two or change the top-level structure by
//! accident.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};

use crate::file_source::{open_file, FileIdentity, FileSource, SharedSource};
use crate::scanner::{RecordSpan, RootKind};

/// Default maximum size of one record that can be edited in the UI (4 MiB).
///
/// Loading a much larger value into a single text box would make the window
/// sluggish, so larger records are rejected with a clear message.
pub const EDIT_LIMIT: usize = 4 * 1024 * 1024;

/// Size of one streaming copy buffer.
const COPY_CHUNK: usize = 1024 * 1024;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Result of a completed file replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditWrite {
    /// Size of the file after the edit.
    pub new_total: u64,
    /// Identity of the replaced file.
    pub identity: FileIdentity,
}

/// A JSON object that must contain exactly one member.
///
/// `serde_json::Value` would merge duplicate keys, so `"a": 1, "a": 2` could
/// look like one member. This visitor counts raw map entries instead.
struct SingleMember;

impl<'de> Deserialize<'de> for SingleMember {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SingleMemberVisitor;

        impl<'de> Visitor<'de> for SingleMemberVisitor {
            type Value = SingleMember;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object with exactly one member")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut count = 0usize;
                while let Some((_key, _value)) = map.next_entry::<IgnoredAny, IgnoredAny>()? {
                    count += 1;
                    if count > 1 {
                        return Err(de::Error::custom(
                            "expected exactly one \"key\": value member",
                        ));
                    }
                }
                if count == 0 {
                    return Err(de::Error::custom(
                        "expected a \"key\": value member, not an empty object",
                    ));
                }
                Ok(SingleMember)
            }
        }

        deserializer.deserialize_map(SingleMemberVisitor)
    }
}

/// Validates edited record text and returns the exact bytes to write.
///
/// Surrounding whitespace is trimmed. For an object-root file the text is one
/// `"key": value` member, matching the record spans reported by the scanner.
/// For a scalar-root file the text must remain a single scalar so the file
/// keeps having exactly one record. `max_bytes` limits both the edited record
/// and the work done while parsing.
pub fn validate_record_text(
    root: RootKind,
    text: &str,
    max_bytes: usize,
) -> Result<String, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("the record cannot be empty".to_string());
    }
    if trimmed.len() > max_bytes {
        return Err(format!(
            "the edited record is too large ({} bytes, limit {max_bytes} bytes)",
            trimmed.len()
        ));
    }

    match root {
        RootKind::Object => {
            let wrapped = format!("{{{trimmed}}}");
            serde_json::from_str::<SingleMember>(&wrapped).map_err(|error| {
                format!("not valid JSON for an object member (expected \"key\": value): {error}")
            })?;
        }
        RootKind::Array => {
            serde_json::from_str::<IgnoredAny>(trimmed)
                .map_err(|error| format!("not valid JSON: {error}"))?;
        }
        RootKind::Scalar => {
            serde_json::from_str::<IgnoredAny>(trimmed)
                .map_err(|error| format!("not valid JSON: {error}"))?;
            if matches!(trimmed.as_bytes().first(), Some(b'{' | b'[')) {
                return Err(
                    "a scalar-root file must contain a single JSON string, number, boolean, or null"
                        .to_string(),
                );
            }
        }
        RootKind::Empty => {
            return Err("this file has no records to edit".to_string());
        }
    }

    Ok(trimmed.to_string())
}

fn changed_error(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "{} changed on disk while it was being edited; the original file was left untouched",
            path.display()
        ),
    )
}

fn disk_identity(path: &Path) -> io::Result<FileIdentity> {
    let metadata = fs::metadata(path)?;
    Ok(FileIdentity {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

fn ensure_unchanged(path: &Path, source: &SharedSource, expected: FileIdentity) -> io::Result<()> {
    let source_identity = source.identity()?;
    let path_identity = disk_identity(path)?;
    if source_identity != expected || path_identity != expected {
        return Err(changed_error(path));
    }
    Ok(())
}

/// Replaces one record span in `path` with `new_bytes`.
///
/// Bytes before and after the span are copied unchanged in bounded chunks.
/// Progress is reported as `(bytes_done, total_bytes)`. When `cancel` becomes
/// true the temporary file is removed and `Ok(None)` is returned; the original
/// file is untouched. Returns `Ok(Some(EditWrite))` after the atomic replace.
///
/// `expected` is the identity of the file when editing began. If the source
/// handle or the file on disk no longer matches it, the save is refused so an
/// external change is never silently overwritten.
pub fn write_edited_file<F>(
    path: &Path,
    source: &SharedSource,
    expected: FileIdentity,
    span: RecordSpan,
    new_bytes: &[u8],
    cancel: &AtomicBool,
    mut progress: F,
) -> io::Result<Option<EditWrite>>
where
    F: FnMut(u64, u64),
{
    ensure_unchanged(path, source, expected)?;
    let old_len = source.len()?;
    if span.start > span.end || span.end > old_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the record span is outside the file",
        ));
    }
    let new_total = old_len
        .checked_sub(span.len())
        .and_then(|rest| rest.checked_add(new_bytes.len() as u64))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "edited file size overflow"))?;

    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }

    let (temp_path, file) = create_temp_file(path)?;
    let result = (|| -> io::Result<Option<EditWrite>> {
        let mut file = file;
        let mut buffer = vec![0u8; COPY_CHUNK];
        let mut done = 0u64;
        progress(0, new_total);

        if !copy_range(
            source,
            0,
            span.start,
            &mut file,
            &mut buffer,
            cancel,
            &mut done,
            new_total,
            &mut progress,
        )? {
            return Ok(None);
        }

        if !new_bytes.is_empty() {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            file.write_all(new_bytes)?;
            done = done.saturating_add(new_bytes.len() as u64);
            progress(done, new_total);
        }

        if !copy_range(
            source,
            span.end,
            old_len.saturating_sub(span.end),
            &mut file,
            &mut buffer,
            cancel,
            &mut done,
            new_total,
            &mut progress,
        )? {
            return Ok(None);
        }

        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }

        file.flush()?;
        file.sync_all()?;
        drop(file);

        if let Ok(metadata) = fs::metadata(path) {
            let _ = fs::set_permissions(&temp_path, metadata.permissions());
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }

        // Check again right before replacing: a long copy can take minutes on a
        // huge file, and another program may have changed it in the meantime.
        ensure_unchanged(path, source, expected)?;

        fs::rename(&temp_path, path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("could not replace {}: {error}", path.display()),
            )
        })?;
        sync_parent(path);

        let reopened = open_file(path)?;
        let identity = reopened.identity()?;
        Ok(Some(EditWrite {
            new_total,
            identity,
        }))
    })();

    if !matches!(result, Ok(Some(_))) {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

#[cfg(unix)]
fn sync_parent(path: &Path) {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Ok(directory) = File::open(parent) {
        let _ = directory.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_parent(_path: &Path) {}

fn create_temp_file(path: &Path) -> io::Result<(PathBuf, File)> {
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no file name", path.display()),
        )
    })?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);

    for _ in 0..100 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut temp_name = OsString::from(name);
        temp_name.push(format!(
            ".jstream-edit-{}-{nanos}-{counter}.tmp",
            std::process::id()
        ));
        let candidate = parent.join(temp_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create a temporary edit file",
    ))
}

#[allow(clippy::too_many_arguments)]
fn copy_range<F>(
    source: &SharedSource,
    start: u64,
    len: u64,
    file: &mut File,
    buffer: &mut [u8],
    cancel: &AtomicBool,
    done: &mut u64,
    total: u64,
    progress: &mut F,
) -> io::Result<bool>
where
    F: FnMut(u64, u64),
{
    let end = start.saturating_add(len);
    let mut offset = start;
    while offset < end {
        if cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let take = usize::try_from(end - offset)
            .unwrap_or(usize::MAX)
            .min(buffer.len())
            .max(1);
        let mut filled = 0usize;
        while filled < take {
            let read = source.read_at(offset + filled as u64, &mut buffer[filled..take])?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the source file ended while copying the edit",
                ));
            }
            filled += read.min(take - filled);
        }
        file.write_all(&buffer[..take])?;
        offset += take as u64;
        *done = done.saturating_add(take as u64);
        progress(*done, total);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_source::open_file;
    use std::sync::Arc;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("jstream-editor-{}-{name}.json", std::process::id()))
    }

    #[test]
    fn validates_array_and_scalar_records() {
        assert_eq!(
            validate_record_text(RootKind::Array, "  {\"a\": [1, 2]}  ", 1024).unwrap(),
            "{\"a\": [1, 2]}"
        );
        assert_eq!(
            validate_record_text(RootKind::Array, "\"text\"", 1024).unwrap(),
            "\"text\""
        );
        assert!(validate_record_text(RootKind::Array, "{bad}", 1024).is_err());
        assert!(validate_record_text(RootKind::Array, "1 2", 1024).is_err());
        assert!(validate_record_text(RootKind::Array, "", 1024).is_err());
        assert!(validate_record_text(RootKind::Array, "12345", 4).is_err());

        assert!(validate_record_text(RootKind::Scalar, "true", 1024).is_ok());
        assert!(validate_record_text(RootKind::Scalar, "\"hello\"", 1024).is_ok());
        assert!(validate_record_text(RootKind::Scalar, "{\"replaced\": true}", 1024).is_err());
        assert!(validate_record_text(RootKind::Scalar, "[1, 2]", 1024).is_err());
    }

    #[test]
    fn validates_object_members() {
        assert_eq!(
            validate_record_text(RootKind::Object, "\"name\": \"Ada\"", 1024).unwrap(),
            "\"name\": \"Ada\""
        );
        assert!(
            validate_record_text(RootKind::Object, "\"name\": \"Ada\", \"x\": 1", 1024).is_err()
        );
        assert!(validate_record_text(RootKind::Object, "\"a\": 1, \"a\": 2", 1024).is_err());
        assert!(validate_record_text(RootKind::Object, "{}", 1024).is_err());
        assert!(validate_record_text(RootKind::Object, "{\"name\": \"Ada\"}", 1024).is_err());
        assert!(validate_record_text(RootKind::Object, "42", 1024).is_err());
        assert!(validate_record_text(RootKind::Object, "\"only-key\"", 1024).is_err());
        assert!(validate_record_text(RootKind::Object, "\"a\": 1,", 1024).is_err());
        assert!(validate_record_text(RootKind::Empty, "1", 1024).is_err());

        // Duplicate keys nested inside one value are still one member.
        assert!(
            validate_record_text(RootKind::Object, "\"outer\": {\"a\": 1, \"a\": 2}", 1024).is_ok()
        );
    }

    #[test]
    fn replaces_one_span_and_preserves_everything_else() {
        let path = temp_path("write");
        let original = br#"[{"a":1},  {"b":2},{"c":3}]"#;
        fs::write(&path, original).unwrap();
        let source: SharedSource = Arc::new(open_file(&path).unwrap());
        let expected = source.identity().unwrap();

        // Replace {"b":2} with a longer value.
        let start = original
            .windows(7)
            .position(|window| window == br#"{"b":2}"#)
            .unwrap() as u64;
        let span = RecordSpan {
            start,
            end: start + 7,
            incomplete: false,
        };
        let replacement = br#"{"b": [2, 2, 2]}"#;
        let cancel = AtomicBool::new(false);
        let mut reports = Vec::new();
        let outcome = write_edited_file(
            &path,
            &source,
            expected,
            span,
            replacement,
            &cancel,
            |done, total| {
                reports.push((done, total));
            },
        )
        .unwrap()
        .expect("edit should complete");

        let expected = br#"[{"a":1},  {"b": [2, 2, 2]},{"c":3}]"#;
        assert_eq!(fs::read(&path).unwrap(), expected);
        assert_eq!(outcome.new_total, expected.len() as u64);
        assert!(!reports.is_empty());
        assert_eq!(
            reports.last().copied(),
            Some((expected.len() as u64, expected.len() as u64))
        );

        let reopened = open_file(&path).unwrap();
        assert_eq!(reopened.len().unwrap(), expected.len() as u64);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_cancelled_edit_leaves_the_original_untouched() {
        let path = temp_path("cancel");
        let original = br#"[1,2,3]"#;
        fs::write(&path, original).unwrap();
        let source: SharedSource = Arc::new(open_file(&path).unwrap());
        let expected = source.identity().unwrap();
        let cancel = AtomicBool::new(true);
        let outcome = write_edited_file(
            &path,
            &source,
            expected,
            RecordSpan {
                start: 1,
                end: 2,
                incomplete: false,
            },
            b"99",
            &cancel,
            |_, _| {},
        )
        .unwrap();
        assert!(outcome.is_none());
        assert_eq!(fs::read(&path).unwrap(), original);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_file_changed_elsewhere_is_not_overwritten() {
        let path = temp_path("changed");
        fs::write(&path, br#"[1,2,3]"#).unwrap();
        let source: SharedSource = Arc::new(open_file(&path).unwrap());
        let expected = source.identity().unwrap();

        fs::write(&path, br#"[1,2,3,4,5]"#).unwrap();
        let cancel = AtomicBool::new(false);
        let error = write_edited_file(
            &path,
            &source,
            expected,
            RecordSpan {
                start: 1,
                end: 2,
                incomplete: false,
            },
            b"99",
            &cancel,
            |_, _| {},
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&path).unwrap(), br#"[1,2,3,4,5]"#);
        let _ = fs::remove_file(&path);
    }
}
