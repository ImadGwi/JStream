//! User settings and the per-OS application data directory.
//!
//! Settings are stored as JSON in the standard per-user data directory. Every
//! value is clamped by [`Settings::sanitize`] so a hand-edited file cannot make
//! the viewer allocate an absurd amount of memory or start thousands of
//! threads.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// What the NDJSON converter does with a line that is not valid JSON.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvalidLinePolicy {
    /// Stop and report the line number.
    Stop,
    /// Keep the raw line as a JSON string value so no data is lost.
    #[default]
    KeepAsString,
    /// Skip the line and count it.
    Skip,
}

/// All user-configurable settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Total memory budget for the whole application, in bytes.
    pub total_memory_bytes: u64,
    /// Record cache budget for one active tab, in bytes.
    pub tab_cache_bytes: u64,
    /// Records prefetched ahead of the viewport.
    pub prefetch_ahead: usize,
    /// Records prefetched behind the viewport.
    pub prefetch_behind: usize,
    /// Records larger than this are collapsed, in bytes.
    pub large_record_threshold: u64,
    /// Records kept in the snapshot of an inactive tab.
    pub inactive_snapshot_records: usize,
    /// Records between two index checkpoints.
    pub checkpoint_interval: u64,
    /// Number of worker threads used by search.
    pub search_threads: usize,
    /// What to do with invalid NDJSON lines.
    pub invalid_ndjson: InvalidLinePolicy,
    /// Restore open tabs on the next start.
    pub remember_tabs: bool,
    /// Directory for converted files; `None` means next to the input file.
    pub convert_dir: Option<PathBuf>,
    /// Recently opened files, most recent first.
    pub recent_files: Vec<PathBuf>,
    /// Unix timestamp (seconds) of the last automatic update check.
    pub last_update_check: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            total_memory_bytes: 512 * 1024 * 1024,
            tab_cache_bytes: 256 * 1024 * 1024,
            prefetch_ahead: 64,
            prefetch_behind: 32,
            large_record_threshold: 1024 * 1024,
            inactive_snapshot_records: 200,
            checkpoint_interval: 1024,
            search_threads: 2,
            invalid_ndjson: InvalidLinePolicy::default(),
            remember_tabs: true,
            convert_dir: None,
            recent_files: Vec::new(),
            last_update_check: 0,
        }
    }
}

impl Settings {
    /// Smallest total memory budget accepted, in bytes (16 MiB).
    pub const MIN_TOTAL_MEMORY: u64 = 16 * 1024 * 1024;
    /// Smallest per-tab cache budget accepted, in bytes (1 MiB).
    pub const MIN_TAB_CACHE: u64 = 1024 * 1024;
    /// Smallest large-record threshold accepted, in bytes (1 KiB).
    pub const MIN_LARGE_RECORD: u64 = 1024;
    /// Number of recently opened files that are remembered.
    pub const MAX_RECENT_FILES: usize = 20;

    /// Clamps every value into a safe range and keeps the tab budget within the
    /// total budget.
    pub fn sanitize(&mut self) {
        self.total_memory_bytes = self.total_memory_bytes.max(Self::MIN_TOTAL_MEMORY);
        self.tab_cache_bytes = self
            .tab_cache_bytes
            .clamp(Self::MIN_TAB_CACHE, self.total_memory_bytes);
        self.prefetch_ahead = self.prefetch_ahead.min(10_000);
        self.prefetch_behind = self.prefetch_behind.min(10_000);
        self.large_record_threshold = self.large_record_threshold.max(Self::MIN_LARGE_RECORD);
        self.inactive_snapshot_records = self.inactive_snapshot_records.min(100_000);
        self.checkpoint_interval = self.checkpoint_interval.max(1);
        self.search_threads = self.search_threads.clamp(1, 64);

        let mut seen = std::collections::HashSet::new();
        self.recent_files
            .retain(|path| !path.as_os_str().is_empty() && seen.insert(path.clone()));
        self.recent_files.truncate(Self::MAX_RECENT_FILES);
    }

    /// Records a file as the most recently opened one.
    pub fn remember_recent(&mut self, path: &Path) {
        self.recent_files.retain(|recent| recent != path);
        self.recent_files.insert(0, path.to_path_buf());
        self.recent_files.truncate(Self::MAX_RECENT_FILES);
    }

    /// Loads settings from `path`, returning the defaults when the file does
    /// not exist yet.
    pub fn load(path: impl AsRef<Path>) -> io::Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => {
                let mut settings: Self = serde_json::from_str(&text).map_err(|error| {
                    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
                })?;
                settings.sanitize();
                Ok(settings)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    /// Saves settings as pretty JSON, creating the parent directory.
    pub fn save(&self, path: impl AsRef<Path>) -> io::Result<()> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        fs::write(path, text)
    }
}

/// Per-user directory for settings, index sidecars and converted files.
pub fn app_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(base) = std::env::var_os("APPDATA") {
            return PathBuf::from(base).join("JStream");
        }
    }

    #[cfg(unix)]
    {
        if let Some(base) = std::env::var_os("XDG_DATA_HOME") {
            return PathBuf::from(base).join("jstream");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("jstream");
        }
    }

    std::env::temp_dir().join("jstream")
}

/// Path of the settings file.
pub fn settings_path() -> PathBuf {
    app_data_dir().join("settings.json")
}

/// Directory for index sidecars.
pub fn index_dir() -> PathBuf {
    app_data_dir().join("indexes")
}

/// Directory for converted files.
pub fn converted_dir() -> PathBuf {
    app_data_dir().join("converted")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "jstream-settings-{}-{name}.json",
            std::process::id()
        ))
    }

    #[test]
    fn defaults_are_usable_and_sanitized() {
        let mut settings = Settings::default();
        settings.sanitize();
        assert_eq!(settings, Settings::default());
        assert!(settings.tab_cache_bytes <= settings.total_memory_bytes);
        assert_eq!(settings.large_record_threshold, 1024 * 1024);
        assert_eq!(settings.checkpoint_interval, 1024);
    }

    #[test]
    fn sanitize_clamps_hostile_values() {
        let mut settings = Settings {
            total_memory_bytes: 1,
            tab_cache_bytes: u64::MAX,
            prefetch_ahead: usize::MAX,
            prefetch_behind: usize::MAX,
            large_record_threshold: 0,
            inactive_snapshot_records: usize::MAX,
            checkpoint_interval: 0,
            search_threads: 0,
            invalid_ndjson: InvalidLinePolicy::Skip,
            remember_tabs: false,
            convert_dir: None,
            recent_files: Vec::new(),
            last_update_check: 0,
        };
        settings.sanitize();

        assert_eq!(settings.total_memory_bytes, Settings::MIN_TOTAL_MEMORY);
        assert_eq!(settings.tab_cache_bytes, Settings::MIN_TOTAL_MEMORY);
        assert_eq!(settings.prefetch_ahead, 10_000);
        assert_eq!(settings.prefetch_behind, 10_000);
        assert_eq!(settings.large_record_threshold, Settings::MIN_LARGE_RECORD);
        assert_eq!(settings.inactive_snapshot_records, 100_000);
        assert_eq!(settings.checkpoint_interval, 1);
        assert_eq!(settings.search_threads, 1);
    }

    #[test]
    fn settings_round_trip_through_json() {
        let path = temp_path("round-trip");
        let settings = Settings {
            total_memory_bytes: 128 * 1024 * 1024,
            tab_cache_bytes: 64 * 1024 * 1024,
            invalid_ndjson: InvalidLinePolicy::Skip,
            convert_dir: Some(PathBuf::from("C:/tmp/converted")),
            ..Settings::default()
        };
        settings.save(&path).unwrap();

        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded, settings);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn missing_file_yields_defaults() {
        let path = temp_path("missing");
        let _ = fs::remove_file(&path);
        assert_eq!(Settings::load(&path).unwrap(), Settings::default());
    }

    #[test]
    fn recent_files_are_deduplicated_and_capped() {
        let mut settings = Settings::default();
        for index in 0..30 {
            settings.remember_recent(Path::new(&format!("C:/data/{index}.json")));
        }
        settings.remember_recent(Path::new("C:/data/29.json"));
        settings.recent_files.push(PathBuf::new());
        settings.sanitize();

        assert_eq!(settings.recent_files.len(), Settings::MAX_RECENT_FILES);
        assert_eq!(
            settings.recent_files.first(),
            Some(&PathBuf::from("C:/data/29.json"))
        );
        assert!(!settings.recent_files.contains(&PathBuf::new()));

        let mut duplicate = settings.clone();
        duplicate
            .recent_files
            .push(PathBuf::from("C:/data/29.json"));
        duplicate.sanitize();
        assert_eq!(duplicate.recent_files.len(), Settings::MAX_RECENT_FILES);
    }

    #[test]
    fn app_data_dir_is_not_empty() {
        assert!(!app_data_dir().as_os_str().is_empty());
        assert!(settings_path().ends_with("settings.json"));
    }
}
