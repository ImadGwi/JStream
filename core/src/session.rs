//! Saved session: open tabs, cursor and scroll position.
//!
//! The session is written as JSON when the app exits and restored on the next
//! start when the user enabled "remember tabs". Missing or corrupt state is
//! treated as an empty session.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::settings::app_data_dir;

/// One restored tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabState {
    /// File that was open.
    pub path: PathBuf,
    /// Selected record, counted from zero.
    pub cursor: u64,
    /// Vertical scroll offset of the record list.
    pub scroll_offset: f32,
}

impl TabState {
    /// Creates a tab state at the start of a file.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            cursor: 0,
            scroll_offset: 0.0,
        }
    }
}

/// All restored state.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    /// Open tabs, in tab order.
    pub tabs: Vec<TabState>,
    /// Index of the active tab.
    pub active: usize,
}

impl Session {
    /// Clamps the active tab into range.
    pub fn sanitize(&mut self) {
        if self.tabs.is_empty() {
            self.active = 0;
        } else {
            self.active = self.active.min(self.tabs.len() - 1);
        }
    }

    /// Loads a session, returning an empty one when the file is missing or
    /// cannot be parsed.
    pub fn load(path: impl AsRef<Path>) -> io::Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let mut session: Self = match serde_json::from_str(&text) {
            Ok(session) => session,
            Err(_) => return Ok(Self::default()),
        };
        session.sanitize();
        Ok(session)
    }

    /// Saves the session as pretty JSON, creating the parent directory.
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

/// Path of the session file.
pub fn session_path() -> PathBuf {
    app_data_dir().join("session.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "jstream-session-{}-{name}.json",
            std::process::id()
        ))
    }

    #[test]
    fn sessions_round_trip() {
        let path = temp_path("round-trip");
        let session = Session {
            tabs: vec![
                TabState {
                    path: PathBuf::from("C:/data/a.json"),
                    cursor: 42,
                    scroll_offset: 123.5,
                },
                TabState::new("C:/data/b.json"),
            ],
            active: 1,
        };
        session.save(&path).unwrap();
        assert_eq!(Session::load(&path).unwrap(), session);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn missing_or_corrupt_sessions_are_empty() {
        let path = temp_path("corrupt");
        let _ = fs::remove_file(&path);
        assert_eq!(Session::load(&path).unwrap(), Session::default());

        fs::write(&path, b"{not json").unwrap();
        assert_eq!(Session::load(&path).unwrap(), Session::default());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn sanitize_clamps_the_active_tab() {
        let mut session = Session {
            tabs: vec![TabState::new("a"), TabState::new("b")],
            active: 99,
        };
        session.sanitize();
        assert_eq!(session.active, 1);

        let mut empty = Session {
            tabs: Vec::new(),
            active: 5,
        };
        empty.sanitize();
        assert_eq!(empty.active, 0);
    }
}
