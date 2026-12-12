//! Daily update check against the version feed published with the repository.
//!
//! The feed is a plain-text file at
//! `https://raw.githubusercontent.com/ImadGwi/JStream/main/versions/version.txt`.
//! Each non-empty line has the form:
//!
//! ```text
//! version=1.0.0,date=2026-12-12
//! ```
//!
//! The checker reads every line, picks the highest version, and compares it
//! with the version compiled into this build. Network access happens on a
//! background thread so the UI never waits for it.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Public repository.
pub const REPO_URL: &str = "https://github.com/ImadGwi/JStream";

/// Machine-readable version feed used by the update checker.
pub const VERSIONS_URL: &str =
    "https://raw.githubusercontent.com/ImadGwi/JStream/main/versions/version.txt";

/// How often the app checks for a new version.
pub const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

/// Network timeout for one update check.
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// A `major.minor.patch` version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    /// Major number.
    pub major: u64,
    /// Minor number.
    pub minor: u64,
    /// Patch number.
    pub patch: u64,
}

impl Version {
    /// Creates a version from its three numeric components.
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Parses `1.2.3`, `v1.2.3`, or `1.2` (missing components become zero).
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let text = text.trim_start_matches(['v', 'V']);
        let mut parts = text.split('.');
        let major = parts.next()?.trim().parse().ok()?;
        let minor = parts.next().unwrap_or("0").trim().parse().ok()?;
        let patch_text = parts.next().unwrap_or("0").trim();
        let digits: String = patch_text
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect();
        let patch = if digits.is_empty() {
            0
        } else {
            digits.parse().ok()?
        };
        Some(Self::new(major, minor, patch))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// One line of the version feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionEntry {
    /// Version number.
    pub version: Version,
    /// Release date as written in the feed.
    pub date: String,
}

impl VersionEntry {
    /// Parses one `version=...,date=...` line. Blank lines and comments return
    /// `None`.
    pub fn parse(line: &str) -> Option<Self> {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }

        let mut version = None;
        let mut date = None;
        for field in line.split(',') {
            let Some((key, value)) = field.split_once('=') else {
                continue;
            };
            match key.trim() {
                "version" => version = Version::parse(value),
                "date" => date = Some(value.trim().to_string()),
                _ => {}
            }
        }

        Some(Self {
            version: version?,
            date: date.unwrap_or_default(),
        })
    }
}

/// Parses every valid version line in a feed.
pub fn parse_feed(text: &str) -> Vec<VersionEntry> {
    text.lines().filter_map(VersionEntry::parse).collect()
}

/// Returns the highest version in a feed.
pub fn newest_entry(entries: Vec<VersionEntry>) -> Option<VersionEntry> {
    entries.into_iter().max_by_key(|entry| entry.version)
}

/// The version compiled into this executable.
pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version::new(0, 0, 0))
}

/// Seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn fetch_versions() -> Result<Vec<VersionEntry>, String> {
    let response = ureq::get(VERSIONS_URL)
        .set("User-Agent", "JStream update check")
        .timeout(FETCH_TIMEOUT)
        .call()
        .map_err(|error| error.to_string())?;
    let text = response.into_string().map_err(|error| error.to_string())?;
    let entries = parse_feed(&text);
    if entries.is_empty() {
        return Err("the version feed did not contain any valid version lines".to_string());
    }
    Ok(entries)
}

/// Coordinates the daily background check.
pub struct UpdateChecker {
    current: Version,
    receiver: Option<Receiver<Result<Vec<VersionEntry>, String>>>,
    latest: Option<VersionEntry>,
    last_check: u64,
}

impl UpdateChecker {
    /// Creates a checker that remembers when the last check happened.
    pub fn new(last_check: u64) -> Self {
        Self {
            current: current_version(),
            receiver: None,
            latest: None,
            last_check,
        }
    }

    /// The version of this running build.
    pub fn current(&self) -> Version {
        self.current
    }

    /// Unix timestamp of the last attempted check.
    pub fn last_check(&self) -> u64 {
        self.last_check
    }

    /// True when no check is running and the daily interval has elapsed.
    pub fn due(&self, now: u64) -> bool {
        self.receiver.is_none() && now.saturating_sub(self.last_check) >= CHECK_INTERVAL_SECS
    }

    /// True while a background request is still running.
    pub fn is_pending(&self) -> bool {
        self.receiver.is_some()
    }

    /// Starts one background check. The timestamp is recorded immediately so a
    /// second check cannot start before the next day.
    pub fn start(&mut self, now: u64) {
        if self.receiver.is_some() {
            return;
        }
        self.last_check = now;
        let (sender, receiver) = mpsc::channel();
        self.receiver = Some(receiver);
        thread::spawn(move || {
            let _ = sender.send(fetch_versions());
        });
    }

    /// Collects a finished check. Returns `true` when a result arrived.
    ///
    /// Failures are intentionally silent: the app simply tries again the next
    /// day when the machine is online.
    pub fn poll(&mut self) -> bool {
        let Some(receiver) = self.receiver.take() else {
            return false;
        };
        match receiver.try_recv() {
            Ok(Ok(entries)) => {
                self.latest = newest_entry(entries);
                true
            }
            Ok(Err(_)) => true,
            Err(TryRecvError::Empty) => {
                self.receiver = Some(receiver);
                false
            }
            Err(TryRecvError::Disconnected) => true,
        }
    }

    /// Newer version from the feed, if one was found.
    pub fn available(&self) -> Option<&VersionEntry> {
        self.latest
            .as_ref()
            .filter(|entry| entry.version > self.current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_feed_lines_and_ignores_comments() {
        let feed = "\
# JStream versions
version=1.0.0,date=2026-12-12
version=1.2.3,date=2027-01-01

";
        let entries = parse_feed(feed);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].version, Version::new(1, 0, 0));
        assert_eq!(entries[0].date, "2026-12-12");
        assert_eq!(entries[1].version, Version::new(1, 2, 3));
    }

    #[test]
    fn newest_version_wins_even_when_the_feed_is_out_of_order() {
        let entries = parse_feed("version=2.0.0,date=2027-02-01\nversion=1.0.0,date=2026-12-12\n");
        let newest = newest_entry(entries).unwrap();
        assert_eq!(newest.version, Version::new(2, 0, 0));
    }

    #[test]
    fn version_parsing_accepts_short_and_prefixed_versions() {
        assert_eq!(Version::parse("v1.2.3"), Some(Version::new(1, 2, 3)));
        assert_eq!(Version::parse("1.2"), Some(Version::new(1, 2, 0)));
        assert_eq!(Version::parse("1"), Some(Version::new(1, 0, 0)));
        assert_eq!(Version::parse("not a version"), None);
    }

    #[test]
    fn checker_is_due_once_per_day() {
        let checker = UpdateChecker::new(1_000);
        assert!(!checker.due(1_000 + CHECK_INTERVAL_SECS - 1));
        assert!(checker.due(1_000 + CHECK_INTERVAL_SECS));
    }

    #[test]
    fn only_newer_versions_are_reported() {
        let mut checker = UpdateChecker::new(0);
        checker.latest = Some(VersionEntry {
            version: Version::new(0, 9, 0),
            date: String::new(),
        });
        assert!(checker.available().is_none());

        checker.latest = Some(VersionEntry {
            version: Version::new(99, 0, 0),
            date: String::new(),
        });
        assert_eq!(
            checker.available().map(|entry| entry.version),
            Some(Version::new(99, 0, 0))
        );
    }
}
