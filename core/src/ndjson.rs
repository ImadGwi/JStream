//! Streaming NDJSON to JSON converter.
//!
//! The converter reads the input in chunks, splits it into lines and writes a
//! normal JSON array to a new file. It never holds more than one line and one
//! read chunk in memory, never modifies the input, and deletes the partial
//! output when it is cancelled or fails.
//!
//! Invalid lines are handled according to [`InvalidLinePolicy`]: stop with the
//! line number, keep the raw line as a JSON string, or skip it and count it.

use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use memchr::memchr;

use crate::settings::InvalidLinePolicy;

/// Default read chunk size: 1 MiB.
pub const DEFAULT_CONVERT_CHUNK: usize = 1024 * 1024;

/// Settings for one conversion.
#[derive(Debug, Clone)]
pub struct ConvertConfig {
    /// Source NDJSON file.
    pub input: PathBuf,
    /// Destination JSON file. It must not be the input path.
    pub output: PathBuf,
    /// What to do with invalid lines.
    pub invalid: InvalidLinePolicy,
    /// Bytes read per chunk.
    pub chunk_size: usize,
    /// Minimum time between progress events.
    pub progress_interval: Duration,
    /// Generation ID, used to drop stale events.
    pub generation: u64,
    /// Check free disk space before starting.
    pub check_space: bool,
}

impl ConvertConfig {
    /// Creates a config with the default policy and chunk size.
    pub fn new(input: impl Into<PathBuf>, output: impl Into<PathBuf>) -> Self {
        Self {
            input: input.into(),
            output: output.into(),
            invalid: InvalidLinePolicy::default(),
            chunk_size: DEFAULT_CONVERT_CHUNK,
            progress_interval: Duration::from_millis(200),
            generation: 0,
            check_space: true,
        }
    }
}

/// Progress of one conversion.
#[derive(Debug, Clone, Copy)]
pub struct ConvertProgress {
    /// Generation of the run.
    pub generation: u64,
    /// Input bytes read so far.
    pub bytes_read: u64,
    /// Input size in bytes.
    pub total_bytes: u64,
    /// Lines read so far (valid and invalid).
    pub lines: u64,
    /// Lines that were not valid JSON.
    pub invalid_lines: u64,
    /// Output bytes written so far.
    pub written_bytes: u64,
    /// Time spent since the run started.
    pub elapsed: Duration,
}

impl ConvertProgress {
    /// Fraction of the input read, between 0 and 1.
    pub fn fraction(&self) -> f32 {
        if self.total_bytes == 0 {
            1.0
        } else {
            (self.bytes_read as f32 / self.total_bytes as f32).clamp(0.0, 1.0)
        }
    }

    /// Input bytes per second.
    pub fn bytes_per_second(&self) -> f64 {
        let seconds = self.elapsed.as_secs_f64();
        if seconds > 0.0 {
            self.bytes_read as f64 / seconds
        } else {
            0.0
        }
    }
}

/// Events sent by a conversion run.
#[derive(Debug, Clone)]
pub enum ConvertEvent {
    /// The run started.
    Started {
        /// Generation of the run.
        generation: u64,
        /// Input size in bytes.
        total_bytes: u64,
    },
    /// Periodic progress report.
    Progress(ConvertProgress),
    /// The output file is complete.
    Finished(ConvertProgress),
    /// The run was cancelled and the partial output was deleted.
    Cancelled {
        /// Generation of the run.
        generation: u64,
    },
    /// The run failed and the partial output was deleted.
    Failed {
        /// Generation of the run.
        generation: u64,
        /// Human-readable error message.
        message: String,
    },
}

/// Channel through which a conversion reports events.
pub type ConvertEventReceiver = Receiver<ConvertEvent>;

/// Handle to a running conversion.
///
/// Dropping the handle cancels the run and waits for the thread to stop.
pub struct ConvertHandle {
    generation: u64,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for ConvertHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConvertHandle")
            .field("generation", &self.generation)
            .field("running", &self.is_running())
            .finish_non_exhaustive()
    }
}

impl ConvertHandle {
    /// Starts a conversion on a new thread.
    pub fn start(config: ConvertConfig) -> io::Result<(Self, ConvertEventReceiver)> {
        if config.input == config.output {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the output file must be different from the input file",
            ));
        }

        let total_bytes = fs::metadata(&config.input)?.len();
        if config.check_space {
            check_free_space(&config.output, total_bytes)?;
        }
        if let Some(parent) = config.output.parent() {
            fs::create_dir_all(parent)?;
        }

        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&cancel);
        let generation = config.generation;

        let handle = thread::Builder::new()
            .name("json-converter".to_string())
            .spawn(move || run(config, total_bytes, sender, thread_cancel))?;

        Ok((
            Self {
                generation,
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

impl Drop for ConvertHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn check_free_space(output: &Path, input_bytes: u64) -> io::Result<()> {
    let directory = output.parent().unwrap_or_else(|| Path::new("."));
    let available = fs2::available_space(directory)?;
    // The array adds one byte per element plus the brackets. Leave a little
    // headroom for the file system and for the invalid-line escaping.
    let needed = input_bytes
        .saturating_add(input_bytes / 8)
        .saturating_add(1024);
    if available < needed {
        return Err(io::Error::other(format!(
            "not enough free disk space: need about {} bytes, {} available",
            needed, available
        )));
    }
    Ok(())
}

fn run(
    config: ConvertConfig,
    total_bytes: u64,
    events: Sender<ConvertEvent>,
    cancel: Arc<AtomicBool>,
) {
    let generation = config.generation;
    let _ = events.send(ConvertEvent::Started {
        generation,
        total_bytes,
    });

    let started = Instant::now();
    let mut progress = ConvertProgress {
        generation,
        bytes_read: 0,
        total_bytes,
        lines: 0,
        invalid_lines: 0,
        written_bytes: 0,
        elapsed: Duration::ZERO,
    };

    let result = convert(&config, &events, &cancel, started, &mut progress);

    match result {
        Ok(()) => {
            if cancel.load(Ordering::Relaxed) {
                let _ = fs::remove_file(&config.output);
                let _ = events.send(ConvertEvent::Cancelled { generation });
            } else {
                let _ = events.send(ConvertEvent::Finished(progress));
            }
        }
        Err(error) => {
            let _ = fs::remove_file(&config.output);
            if cancel.load(Ordering::Relaxed) {
                let _ = events.send(ConvertEvent::Cancelled { generation });
            } else {
                let _ = events.send(ConvertEvent::Failed {
                    generation,
                    message: error.to_string(),
                });
            }
        }
    }
}

fn convert(
    config: &ConvertConfig,
    events: &Sender<ConvertEvent>,
    cancel: &AtomicBool,
    started: Instant,
    progress: &mut ConvertProgress,
) -> io::Result<()> {
    let mut input = File::open(&config.input)?;
    let output = File::create(&config.output)?;
    let mut writer = BufWriter::with_capacity(1024 * 1024, output);

    writer.write_all(b"[")?;
    progress.written_bytes = 1;

    let mut splitter = LineSplitter::default();
    let mut buffer = vec![0u8; config.chunk_size.max(1)];
    let mut first = true;
    let mut last_progress = Instant::now();
    let mut line_number = 0u64;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }

        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        progress.bytes_read = progress.bytes_read.saturating_add(read as u64);

        splitter.push(&buffer[..read], &mut |line| {
            line_number = line_number.saturating_add(1);
            progress.lines = progress.lines.saturating_add(1);
            write_line(
                &mut writer,
                line,
                line_number,
                config.invalid,
                &mut first,
                progress,
            )
        })?;

        if last_progress.elapsed() >= config.progress_interval {
            last_progress = Instant::now();
            progress.elapsed = started.elapsed();
            let _ = events.send(ConvertEvent::Progress(*progress));
        }
    }

    splitter.finish(&mut |line| {
        line_number = line_number.saturating_add(1);
        progress.lines = progress.lines.saturating_add(1);
        write_line(
            &mut writer,
            line,
            line_number,
            config.invalid,
            &mut first,
            progress,
        )
    })?;

    writer.write_all(b"\n]\n")?;
    progress.written_bytes = progress.written_bytes.saturating_add(3);
    writer.flush()?;
    progress.elapsed = started.elapsed();
    Ok(())
}

fn write_line<W: Write>(
    writer: &mut W,
    line: &[u8],
    line_number: u64,
    policy: InvalidLinePolicy,
    first: &mut bool,
    progress: &mut ConvertProgress,
) -> io::Result<()> {
    let trimmed = trim(line);
    if trimmed.is_empty() {
        return Ok(());
    }

    let valid = serde_json::from_slice::<serde_json::Value>(trimmed).is_ok();
    if !valid {
        progress.invalid_lines = progress.invalid_lines.saturating_add(1);
        match policy {
            InvalidLinePolicy::Stop => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("line {line_number} is not valid JSON"),
                ));
            }
            InvalidLinePolicy::Skip => return Ok(()),
            InvalidLinePolicy::KeepAsString => {
                let text = String::from_utf8_lossy(trimmed);
                let encoded = serde_json::to_vec(&text).map_err(|error| {
                    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
                })?;
                return write_element(writer, &encoded, first, progress);
            }
        }
    }

    write_element(writer, trimmed, first, progress)
}

fn write_element<W: Write>(
    writer: &mut W,
    element: &[u8],
    first: &mut bool,
    progress: &mut ConvertProgress,
) -> io::Result<()> {
    if *first {
        *first = false;
        writer.write_all(b"\n")?;
        progress.written_bytes = progress.written_bytes.saturating_add(1);
    } else {
        writer.write_all(b",\n")?;
        progress.written_bytes = progress.written_bytes.saturating_add(2);
    }
    writer.write_all(element)?;
    progress.written_bytes = progress.written_bytes.saturating_add(element.len() as u64);
    Ok(())
}

fn trim(bytes: &[u8]) -> &[u8] {
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &bytes[start..end]
}

/// Splits a byte stream into lines without loading the whole file.
#[derive(Debug, Default)]
struct LineSplitter {
    buffer: Vec<u8>,
}

impl LineSplitter {
    fn push<F>(&mut self, chunk: &[u8], on_line: &mut F) -> io::Result<()>
    where
        F: FnMut(&[u8]) -> io::Result<()>,
    {
        let mut rest = chunk;
        while let Some(position) = memchr(b'\n', rest) {
            self.buffer.extend_from_slice(&rest[..position]);
            let line = std::mem::take(&mut self.buffer);
            on_line(&line)?;
            rest = &rest[position + 1..];
        }
        self.buffer.extend_from_slice(rest);
        Ok(())
    }

    fn finish<F>(&mut self, on_line: &mut F) -> io::Result<()>
    where
        F: FnMut(&[u8]) -> io::Result<()>,
    {
        if !self.buffer.is_empty() {
            let line = std::mem::take(&mut self.buffer);
            on_line(&line)?;
        }
        Ok(())
    }
}

/// Suggested output path for an NDJSON file in `directory`.
///
/// `data.ndjson` becomes `data.json`; if that exists, a numbered name is used
/// so an existing file is never overwritten.
pub fn default_output_path(input: &Path, directory: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "converted".to_string());
    let mut candidate = directory.join(format!("{stem}.json"));
    let mut counter = 1u32;
    while candidate.exists() {
        candidate = directory.join(format!("{stem}-{counter}.json"));
        counter += 1;
    }
    candidate
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("jstream-ndjson-{}-{name}", std::process::id()))
    }

    fn convert_bytes(input: &[u8], policy: InvalidLinePolicy) -> (PathBuf, Vec<ConvertEvent>) {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let source = temp_path(&format!("input-{id}.ndjson"));
        let output = temp_path(&format!("output-{id}.json"));
        let _ = fs::remove_file(&output);
        fs::write(&source, input).unwrap();

        let mut config = ConvertConfig::new(&source, &output);
        config.invalid = policy;
        config.chunk_size = 3;
        config.progress_interval = Duration::from_millis(1);
        config.check_space = false;

        let (handle, events) = ConvertHandle::start(config).unwrap();
        let mut collected = Vec::new();
        for _ in 0..10_000 {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(event) => {
                    let done = matches!(
                        event,
                        ConvertEvent::Finished(_)
                            | ConvertEvent::Failed { .. }
                            | ConvertEvent::Cancelled { .. }
                    );
                    collected.push(event);
                    if done {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        drop(handle);
        let _ = fs::remove_file(&source);
        (output, collected)
    }

    fn finished(events: &[ConvertEvent]) -> &ConvertProgress {
        events
            .iter()
            .find_map(|event| match event {
                ConvertEvent::Finished(progress) => Some(progress),
                _ => None,
            })
            .expect("conversion should finish")
    }

    #[test]
    fn converts_valid_lines_to_a_json_array() {
        let input = b"{\"a\":1}\n{\"b\":2}\r\n\n[1,2]\n\"text\"\n";
        let (output, events) = convert_bytes(input, InvalidLinePolicy::KeepAsString);
        let progress = finished(&events);

        assert_eq!(progress.lines, 5);
        assert_eq!(progress.invalid_lines, 0);
        assert!(progress.bytes_read > 0);

        let text = fs::read_to_string(&output).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            value,
            serde_json::json!([{"a": 1}, {"b": 2}, [1, 2], "text"])
        );
        let _ = fs::remove_file(&output);
    }

    #[test]
    fn invalid_lines_can_be_kept_as_strings() {
        let input = b"{\"a\":1}\nnot json\n";
        let (output, events) = convert_bytes(input, InvalidLinePolicy::KeepAsString);
        let progress = finished(&events);
        assert_eq!(progress.invalid_lines, 1);

        let text = fs::read_to_string(&output).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value, serde_json::json!([{"a": 1}, "not json"]));
        let _ = fs::remove_file(&output);
    }

    #[test]
    fn invalid_lines_can_be_skipped() {
        let input = b"{\"a\":1}\nnot json\n{\"b\":2}\n";
        let (output, events) = convert_bytes(input, InvalidLinePolicy::Skip);
        let progress = finished(&events);
        assert_eq!(progress.invalid_lines, 1);

        let text = fs::read_to_string(&output).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value, serde_json::json!([{"a": 1}, {"b": 2}]));
        let _ = fs::remove_file(&output);
    }

    #[test]
    fn stopping_on_an_invalid_line_removes_the_partial_output() {
        let input = b"{\"a\":1}\nnot json\n{\"b\":2}\n";
        let (output, events) = convert_bytes(input, InvalidLinePolicy::Stop);

        let failed = events.iter().any(|event| {
            matches!(event, ConvertEvent::Failed { message, .. } if message.contains("line 2"))
        });
        assert!(failed);
        assert!(!output.exists());
    }

    #[test]
    fn an_empty_input_becomes_an_empty_array() {
        let (output, events) = convert_bytes(b"", InvalidLinePolicy::KeepAsString);
        finished(&events);
        let text = fs::read_to_string(&output).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value, serde_json::json!([]));
        let _ = fs::remove_file(&output);
    }

    #[test]
    fn default_output_path_avoids_overwriting() {
        let directory = temp_path("dir");
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();

        let input = directory.join("data.ndjson");
        let first = default_output_path(&input, &directory);
        assert_eq!(first, directory.join("data.json"));
        fs::write(&first, b"[]").unwrap();

        let second = default_output_path(&input, &directory);
        assert_eq!(second, directory.join("data-1.json"));
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn the_splitter_handles_lines_across_chunks() {
        let mut splitter = LineSplitter::default();
        let mut lines = Vec::new();
        for chunk in [b"ab".as_slice(), b"c\nde".as_slice(), b"f\n".as_slice()] {
            splitter
                .push(chunk, &mut |line| {
                    lines.push(String::from_utf8(line.to_vec()).unwrap());
                    Ok(())
                })
                .unwrap();
        }
        splitter
            .finish(&mut |line| {
                lines.push(String::from_utf8(line.to_vec()).unwrap());
                Ok(())
            })
            .unwrap();
        assert_eq!(lines, vec!["abc", "def"]);
    }
}
