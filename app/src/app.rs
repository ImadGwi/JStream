//! The application window: tabs, toolbar, record list, detail tree, search,
//! settings, converter and status bar.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui;
use large_json_core::{
    converted_dir, default_output_path, session_path, settings_path, ConvertConfig, ConvertEvent,
    ConvertEventReceiver, ConvertHandle, ConvertProgress, InvalidLinePolicy, MemoryManager,
    MemoryPlan, NodeSpan, Outline, RootKind, SearchConfig, SearchEvent, SearchEventReceiver,
    SearchHandle, SearchProgress, SearchQuery, Session, Settings, TabState, TabUsage, ValueKind,
};

use crate::document::{Document, EditPhase, ROW_HEIGHT};
use crate::update::{self, UpdateChecker};

/// Records larger than this are matched on raw bytes by search.
const SEARCH_IN_MEMORY_LIMIT: u64 = 16 * 1024 * 1024;

/// Top-level application state.
pub struct ViewerApp {
    settings: Settings,
    settings_draft: Settings,
    convert_dir_input: String,
    settings_open: bool,
    detail_visible: bool,
    tabs: Vec<Document>,
    active: usize,
    next_tab_id: u64,
    generation: u64,
    path_input: String,
    error: Option<String>,
    memory: MemoryManager,

    focus_search: bool,
    search_text: String,
    search_key: String,
    search_case: bool,
    search_exact: bool,
    search_key_only: bool,
    search_value_only: bool,
    search: Option<SearchHandle>,
    search_events: Option<SearchEventReceiver>,
    search_progress: Option<SearchProgress>,
    search_message: Option<String>,
    search_generation: u64,

    goto_input: String,

    convert_open: bool,
    convert_input: String,
    convert_output: String,
    convert_policy: InvalidLinePolicy,
    converter: Option<ConvertHandle>,
    convert_events: Option<ConvertEventReceiver>,
    convert_progress: Option<ConvertProgress>,
    convert_message: Option<String>,
    convert_error: Option<String>,
    convert_generation: u64,

    update: UpdateChecker,
    update_dismissed: Option<update::Version>,

    last_identity_check: Instant,
}

impl ViewerApp {
    /// Creates the app, restoring the remembered session when enabled.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());

        let settings = Settings::load(settings_path()).unwrap_or_default();
        let update = UpdateChecker::new(settings.last_update_check);
        let mut app = Self {
            memory: MemoryManager::new(settings.total_memory_bytes, settings.tab_cache_bytes),
            settings_draft: settings.clone(),
            convert_dir_input: settings
                .convert_dir
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            settings,
            settings_open: false,
            detail_visible: true,
            tabs: Vec::new(),
            active: 0,
            next_tab_id: 1,
            generation: 0,
            path_input: String::new(),
            error: None,
            focus_search: false,
            search_text: String::new(),
            search_key: String::new(),
            search_case: false,
            search_exact: false,
            search_key_only: false,
            search_value_only: false,
            search: None,
            search_events: None,
            search_progress: None,
            search_message: None,
            search_generation: 0,
            goto_input: String::new(),
            convert_open: false,
            convert_input: String::new(),
            convert_output: String::new(),
            convert_policy: InvalidLinePolicy::default(),
            converter: None,
            convert_events: None,
            convert_progress: None,
            convert_message: None,
            convert_error: None,
            convert_generation: 0,
            update,
            update_dismissed: None,
            last_identity_check: Instant::now(),
        };

        if app.settings.remember_tabs {
            let session = Session::load(session_path()).unwrap_or_default();
            app.restore_session(session);
        }
        app
    }

    fn restore_session(&mut self, session: Session) {
        let mut restored = Vec::new();
        for tab in session.tabs.into_iter().take(64) {
            if !tab.path.is_file() {
                continue;
            }
            let cursor = tab.cursor;
            let scroll = tab.scroll_offset;
            let id = self.next_tab_id();
            let generation = self.next_generation();
            match Document::open(tab.path, id, generation, &self.settings) {
                Ok(mut document) => {
                    document.scroll_offset = scroll;
                    document.pending_scroll_offset = Some(scroll);
                    if document.record_count() > 0 {
                        document.selected = Some(cursor.min(document.record_count() - 1));
                        document.selected_path =
                            Some(format!("$[{}]", document.selected.unwrap_or(0) + 1));
                    }
                    restored.push(document);
                }
                Err(error) => self.error = Some(format!("Could not reopen a tab: {error}")),
            }
        }

        if restored.is_empty() {
            return;
        }

        let active = session.active.min(restored.len() - 1);
        let settings = self.settings.clone();
        for (index, document) in restored.iter_mut().enumerate() {
            if index != active {
                document.deactivate(&settings);
            }
        }
        let cursor = restored[active].selected;
        restored[active].activate(&settings);
        if let Some(cursor) = cursor {
            restored[active].select(cursor);
        }

        self.tabs = restored;
        self.active = active;
    }

    fn next_tab_id(&mut self) -> u64 {
        let id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.wrapping_add(1);
        id
    }

    fn next_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    fn active_document_mut(&mut self) -> Option<&mut Document> {
        self.tabs.get_mut(self.active)
    }

    fn open_path_input(&mut self) {
        let path = PathBuf::from(self.path_input.trim());
        if path.as_os_str().is_empty() {
            self.error = Some("Choose a JSON file to open.".to_string());
            return;
        }
        self.open_path(path);
    }

    fn browse_open(&mut self) {
        let mut dialog = rfd::FileDialog::new()
            .add_filter("JSON", &["json"])
            .add_filter("NDJSON / JSONL", &["ndjson", "jsonl"])
            .add_filter("All files", &["*"]);
        if let Some(directory) = Path::new(self.path_input.trim()).parent() {
            if !directory.as_os_str().is_empty() {
                dialog = dialog.set_directory(directory);
            }
        }
        if let Some(path) = dialog.pick_file() {
            self.path_input = path.display().to_string();
            self.open_path(path);
        }
    }

    fn browse_convert_input(&mut self) {
        let mut dialog = rfd::FileDialog::new()
            .add_filter("NDJSON / JSONL", &["ndjson", "jsonl", "json"])
            .add_filter("All files", &["*"]);
        if let Some(directory) = Path::new(self.convert_input.trim()).parent() {
            if !directory.as_os_str().is_empty() {
                dialog = dialog.set_directory(directory);
            }
        }
        if let Some(path) = dialog.pick_file() {
            self.convert_input = path.display().to_string();
            self.convert_output.clear();
        }
    }

    fn browse_convert_output(&mut self) {
        let mut dialog = rfd::FileDialog::new().add_filter("JSON", &["json"]);
        let input = Path::new(self.convert_input.trim());
        if let Some(directory) = input.parent() {
            if !directory.as_os_str().is_empty() {
                dialog = dialog.set_directory(directory);
            }
        }
        let stem = input
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "converted".to_string());
        dialog = dialog.set_file_name(format!("{stem}.json"));
        if let Some(path) = dialog.save_file() {
            self.convert_output = path.display().to_string();
        }
    }

    fn browse_convert_dir(&mut self) {
        if let Some(path) = rfd::FileDialog::new().pick_folder() {
            self.convert_dir_input = path.display().to_string();
        }
    }

    fn open_path(&mut self, path: PathBuf) {
        if let Some(index) = self.tabs.iter().position(|tab| tab.path == path) {
            self.switch_to(index);
            self.remember_recent(&path);
            self.error = None;
            return;
        }
        self.add_path(path, 0.0);
    }

    fn add_path(&mut self, path: PathBuf, scroll: f32) {
        self.cancel_search();
        let id = self.next_tab_id();
        let generation = self.next_generation();
        let settings = self.settings.clone();
        match Document::open(path.clone(), id, generation, &settings) {
            Ok(mut document) => {
                document.scroll_offset = scroll;
                document.pending_scroll_offset = Some(scroll);
                if let Some(previous) = self.active_document_mut() {
                    previous.deactivate(&settings);
                }
                self.tabs.push(document);
                self.active = self.tabs.len() - 1;
                self.remember_recent(&path);
                self.error = None;
            }
            Err(error) => {
                self.error = Some(format!("Could not open file: {error}"));
            }
        }
    }

    fn remember_recent(&mut self, path: &Path) {
        self.settings.remember_recent(path);
        if self.settings_draft.recent_files != self.settings.recent_files {
            self.settings_draft.recent_files = self.settings.recent_files.clone();
        }
        if let Err(error) = self.settings.save(settings_path()) {
            self.error = Some(format!("Could not save settings: {error}"));
        }
    }

    fn switch_to(&mut self, index: usize) {
        if index >= self.tabs.len() || index == self.active {
            return;
        }
        self.cancel_search();
        let settings = self.settings.clone();
        if let Some(document) = self.tabs.get_mut(self.active) {
            document.deactivate(&settings);
        }
        self.active = index;
        if let Some(document) = self.tabs.get_mut(index) {
            document.activate(&settings);
        }
    }

    fn close_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.cancel_search();
        let settings = self.settings.clone();
        let was_active = index == self.active;
        if !was_active {
            if let Some(document) = self.tabs.get_mut(index) {
                document.deactivate(&settings);
            }
        }
        self.tabs.remove(index);

        if self.tabs.is_empty() {
            self.active = 0;
        } else if was_active {
            self.active = index.min(self.tabs.len() - 1);
            if let Some(document) = self.tabs.get_mut(self.active) {
                document.activate(&settings);
            }
        } else if index < self.active {
            self.active -= 1;
        }
    }

    fn reload_active(&mut self) {
        if self.active >= self.tabs.len() {
            return;
        }
        self.cancel_search();
        let document = &self.tabs[self.active];
        let id = document.id;
        let path = document.path.clone();
        let cursor = document.selected;
        let scroll = document.scroll_offset;
        let generation = self.next_generation();

        match Document::open(path, id, generation, &self.settings) {
            Ok(mut fresh) => {
                fresh.scroll_offset = scroll;
                fresh.pending_scroll_offset = Some(scroll);
                if let Some(cursor) = cursor {
                    fresh.selected = Some(cursor);
                    fresh.selected_path = Some(format!("$[{}]", cursor + 1));
                    fresh.request_summary(cursor);
                }
                self.tabs[self.active] = fresh;
                self.error = None;
            }
            Err(error) => self.error = Some(format!("Could not reload file: {error}")),
        }
    }

    fn poll_all(&mut self) {
        for document in &mut self.tabs {
            document.poll_events();
        }
        if self.search.is_some()
            && self
                .tabs
                .get(self.active)
                .is_some_and(|document| document.edit.is_some())
        {
            self.search_events = None;
            if let Some(mut handle) = self.search.take() {
                handle.cancel();
            }
            self.search_message =
                Some("Search cancelled: finish or cancel editing first.".to_string());
        }
        self.poll_search();
        self.poll_convert();
        self.enforce_memory();
        self.check_file_changes();
    }

    fn poll_update(&mut self, ctx: &egui::Context) {
        let now = update::now_secs();
        if self.update.due(now) {
            self.update.start(now);
            self.settings.last_update_check = self.update.last_check();
            let _ = self.settings.save(settings_path());
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        if self.update.poll() {
            ctx.request_repaint();
        } else if self.update.is_pending() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn update_banner(&mut self, ui: &mut egui::Ui) {
        let Some(entry) = self.update.available().cloned() else {
            return;
        };
        if self.update_dismissed == Some(entry.version) {
            return;
        }

        egui::Panel::top("update-banner").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(egui::Color32::from_rgb(90, 170, 255), "Update available");
                ui.label(format!(
                    "JStream {} is available. You are running {}.",
                    entry.version,
                    self.update.current()
                ));
                if ui.button("Get update on GitHub").clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(update::REPO_URL));
                }
                if ui.button("Later").clicked() {
                    self.update_dismissed = Some(entry.version);
                }
            });
            ui.add_space(4.0);
        });
    }

    fn check_file_changes(&mut self) {
        if self.last_identity_check.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_identity_check = Instant::now();
        for document in &mut self.tabs {
            if !document.active {
                continue;
            }
            if document.changed {
                continue;
            }
            if document.identity_changed() {
                document.changed = true;
            }
        }
    }

    fn enforce_memory(&mut self) {
        if self.tabs.is_empty() {
            return;
        }
        self.memory.set_limits(
            self.settings.total_memory_bytes,
            self.settings.tab_cache_bytes,
        );
        let active_used = self
            .tabs
            .get(self.active)
            .map(|document| document.used_bytes())
            .unwrap_or(0);
        let inactive: Vec<TabUsage> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != self.active)
            .map(|(_, document)| TabUsage {
                id: document.id,
                used: document.used_bytes(),
            })
            .collect();

        let plan: MemoryPlan = self.memory.plan(active_used, &inactive);
        for id in &plan.release_inactive {
            if let Some(document) = self.tabs.iter_mut().find(|document| document.id == *id) {
                document.release_cache();
            }
        }
        if let Some(document) = self.tabs.get_mut(self.active) {
            if document.budget_limit() != plan.active_limit {
                document.set_budget(plan.active_limit);
            }
        }
    }

    fn poll_search(&mut self) {
        let Some(events) = self.search_events.take() else {
            return;
        };
        let mut keep_events = true;
        for event in events.try_iter() {
            match event {
                SearchEvent::Started { .. } => {}
                SearchEvent::Progress(progress) => self.search_progress = Some(progress),
                SearchEvent::Hit(hit) => {
                    self.search_message = Some(format!(
                        "Match in record {}{}",
                        hit.record + 1,
                        if hit.raw_match { " (raw match)" } else { "" }
                    ));
                    if let Some(document) = self.active_document_mut() {
                        document.select_span(hit.record, hit.span);
                    }
                }
                SearchEvent::Finished(progress) => {
                    self.search_progress = Some(progress);
                    if progress.hits == 0 {
                        self.search_message = Some("No more matches.".to_string());
                    }
                    self.search = None;
                    keep_events = false;
                }
                SearchEvent::Cancelled { .. } => {
                    self.search_message = Some("Search cancelled.".to_string());
                    self.search = None;
                    keep_events = false;
                }
                SearchEvent::Failed { message, .. } => {
                    self.search_message = Some(format!("Search failed: {message}"));
                    self.search = None;
                    keep_events = false;
                }
            }
        }
        if keep_events {
            self.search_events = Some(events);
        }
    }

    fn cancel_search(&mut self) {
        if let Some(mut handle) = self.search.take() {
            handle.cancel();
        }
        self.search_events = None;
        self.search_progress = None;
    }

    fn start_search(&mut self, backward: bool) {
        self.cancel_search();
        if self
            .tabs
            .get(self.active)
            .is_some_and(|document| document.edit.is_some())
        {
            self.search_message = Some("Finish or cancel editing before searching.".to_string());
            return;
        }
        let Some(document) = self.tabs.get(self.active) else {
            return;
        };
        let key = self.search_key.trim();
        let query = SearchQuery {
            text: self.search_text.trim().to_string(),
            key: if key.is_empty() {
                None
            } else {
                Some(key.to_string())
            },
            case_sensitive: self.search_case,
            exact: self.search_exact,
            key_only: self.search_key_only,
            value_only: self.search_value_only,
        };
        if query.is_empty() {
            self.search_message = Some("Type something to find.".to_string());
            return;
        }

        let selected = document.selected;
        if backward && selected == Some(0) {
            self.search_message = Some("No previous matches.".to_string());
            return;
        }
        let start_record = if backward {
            selected
                .map(|selected| selected.saturating_sub(1))
                .unwrap_or_else(|| document.record_count().saturating_sub(1))
        } else {
            selected
                .map(|selected| selected.saturating_add(1))
                .unwrap_or(0)
        };

        self.search_generation = self.search_generation.wrapping_add(1);
        let config = SearchConfig {
            generation: self.search_generation,
            start_record,
            backward,
            max_in_memory_record: SEARCH_IN_MEMORY_LIMIT,
            threads: self.settings.search_threads,
            ..SearchConfig::default()
        };
        match SearchHandle::start(
            document.source.clone(),
            document.index_snapshot(),
            query,
            config,
        ) {
            Ok((handle, events)) => {
                self.search = Some(handle);
                self.search_events = Some(events);
                self.search_progress = None;
                self.search_message = Some(if backward {
                    "Searching previous…".to_string()
                } else {
                    "Searching…".to_string()
                });
            }
            Err(error) => self.search_message = Some(format!("Could not start search: {error}")),
        }
    }

    fn poll_convert(&mut self) {
        let Some(events) = self.convert_events.take() else {
            return;
        };
        let mut keep_events = true;
        for event in events.try_iter() {
            match event {
                ConvertEvent::Started { total_bytes, .. } => {
                    self.convert_progress = Some(ConvertProgress {
                        generation: self.convert_generation,
                        bytes_read: 0,
                        total_bytes,
                        lines: 0,
                        invalid_lines: 0,
                        written_bytes: 0,
                        elapsed: Duration::ZERO,
                    });
                }
                ConvertEvent::Progress(progress) => self.convert_progress = Some(progress),
                ConvertEvent::Finished(progress) => {
                    self.convert_progress = Some(progress);
                    self.convert_message = Some(format!(
                        "Converted {} lines ({} invalid) to {}.",
                        progress.lines, progress.invalid_lines, self.convert_output
                    ));
                    self.convert_error = None;
                    self.converter = None;
                    keep_events = false;
                }
                ConvertEvent::Cancelled { .. } => {
                    self.convert_message = Some("Conversion cancelled.".to_string());
                    self.converter = None;
                    keep_events = false;
                }
                ConvertEvent::Failed { message, .. } => {
                    self.convert_error = Some(format!("Conversion failed: {message}"));
                    self.converter = None;
                    keep_events = false;
                }
            }
        }
        if keep_events {
            self.convert_events = Some(events);
        }
    }

    fn start_convert(&mut self) {
        let input = PathBuf::from(self.convert_input.trim());
        if input.as_os_str().is_empty() {
            self.convert_error = Some("Choose a .ndjson file to convert.".to_string());
            return;
        }
        let directory = input
            .parent()
            .filter(|directory| !directory.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| self.settings.convert_dir.clone())
            .unwrap_or_else(converted_dir);
        let output = if self.convert_output.trim().is_empty() {
            let path = default_output_path(&input, &directory);
            self.convert_output = path.display().to_string();
            path
        } else {
            PathBuf::from(self.convert_output.trim())
        };

        let mut config = ConvertConfig::new(&input, &output);
        config.invalid = self.convert_policy;
        self.convert_generation = self.convert_generation.wrapping_add(1);
        config.generation = self.convert_generation;

        match ConvertHandle::start(config) {
            Ok((handle, events)) => {
                self.converter = Some(handle);
                self.convert_events = Some(events);
                self.convert_progress = None;
                self.convert_error = None;
                self.convert_message = Some("Converting…".to_string());
            }
            Err(error) => {
                self.convert_error = Some(format!("Could not start conversion: {error}"));
            }
        }
    }

    fn cancel_convert(&mut self) {
        self.convert_events = None;
        self.convert_progress = None;
        if let Some(mut handle) = self.converter.take() {
            handle.cancel();
        }
        self.convert_message = Some("Conversion cancelled.".to_string());
    }

    fn open_settings(&mut self) {
        self.settings_draft = self.settings.clone();
        self.convert_dir_input = self
            .settings
            .convert_dir
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        self.settings_open = true;
    }

    fn apply_settings(&mut self) {
        self.settings_draft.convert_dir = {
            let text = self.convert_dir_input.trim();
            if text.is_empty() {
                None
            } else {
                Some(PathBuf::from(text))
            }
        };
        self.settings_draft.recent_files = self.settings.recent_files.clone();
        self.settings_draft.last_update_check = self.settings.last_update_check;
        self.settings_draft.sanitize();
        if let Err(error) = self.settings_draft.save(settings_path()) {
            self.error = Some(format!("Could not save settings: {error}"));
        }
        self.settings = self.settings_draft.clone();
        self.memory.set_limits(
            self.settings.total_memory_bytes,
            self.settings.tab_cache_bytes,
        );
        for document in &mut self.tabs {
            document.update_settings(&self.settings);
        }
        self.settings_open = false;
    }

    fn accept_dropped_file(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|input| input.raw.dropped_files.clone());
        if let Some(path) = dropped
            .into_iter()
            .map(|file| file.path().to_path_buf())
            .next()
        {
            self.path_input = path.display().to_string();
            self.open_path(path);
        }
    }

    fn build_session(&self) -> Session {
        Session {
            tabs: self
                .tabs
                .iter()
                .map(|document| TabState {
                    path: document.path.clone(),
                    cursor: document.selected.unwrap_or(0),
                    scroll_offset: document.scroll_offset,
                })
                .collect(),
            active: self.active,
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let mut open = false;
        let mut browse = false;
        let mut open_settings = false;
        let mut open_convert = false;
        let mut switch_to = None;
        let mut close_tab = None;
        let mut reload = false;
        let mut dismiss = false;
        let mut close_current = false;
        let mut recent_open = None;
        let mut clear_recent = false;

        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.heading("JStream");
                ui.hyperlink_to("by imadGwi", "https://github.com/imadGWI");
                ui.separator();
                ui.label("File:");
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.path_input)
                        .hint_text("Path to a .json file")
                        .desired_width(420.0),
                );
                let enter =
                    edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                if ui.button("Open").clicked() || enter {
                    open = true;
                }
                if ui.button("Browse…").clicked() {
                    browse = true;
                }
                ui.menu_button("Recent", |ui| {
                    if self.settings.recent_files.is_empty() {
                        ui.weak("No recent files");
                    } else {
                        for path in &self.settings.recent_files {
                            let name = path
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_else(|| path.display().to_string());
                            if ui
                                .button(name)
                                .on_hover_text(path.display().to_string())
                                .clicked()
                            {
                                recent_open = Some(path.clone());
                                ui.close();
                            }
                        }
                        ui.separator();
                        if ui.button("Clear recent").clicked() {
                            clear_recent = true;
                            ui.close();
                        }
                    }
                });
                if ui.button("Settings").clicked() {
                    open_settings = true;
                }
                if ui.button("Convert NDJSON").clicked() {
                    open_convert = true;
                }
                ui.toggle_value(&mut self.detail_visible, "Details");
                if ui.button("Close tab").clicked() {
                    close_current = true;
                }
            });

            if !self.tabs.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    for (index, document) in self.tabs.iter().enumerate() {
                        let name = document
                            .path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| document.path.display().to_string());
                        let label = if document.is_indexing() {
                            format!("{name} *")
                        } else {
                            name
                        };
                        let selected = index == self.active;
                        if ui.selectable_label(selected, label).clicked() {
                            switch_to = Some(index);
                        }
                        if ui.small_button("×").clicked() {
                            close_tab = Some(index);
                        }
                    }
                });
            }

            if let Some(error) = &self.error {
                ui.colored_label(egui::Color32::RED, error);
            }

            if let Some(document) = self.tabs.get(self.active) {
                if document.changed && !document.change_dismissed {
                    ui.horizontal(|ui| {
                        ui.colored_label(
                            egui::Color32::from_rgb(230, 160, 40),
                            "This file changed on disk. The view may be out of date.",
                        );
                        if ui.button("Reload").clicked() {
                            reload = true;
                        }
                        if ui.button("Dismiss").clicked() {
                            dismiss = true;
                        }
                    });
                }
            }
            ui.add_space(4.0);
        });

        if let Some(index) = switch_to {
            self.switch_to(index);
        }
        if let Some(index) = close_tab {
            self.close_tab(index);
        }
        if close_current {
            self.close_tab(self.active);
        }
        if browse {
            self.browse_open();
        }
        if let Some(path) = recent_open {
            self.open_path(path);
        }
        if clear_recent {
            self.settings.recent_files.clear();
            self.settings_draft.recent_files.clear();
            if let Err(error) = self.settings.save(settings_path()) {
                self.error = Some(format!("Could not save settings: {error}"));
            }
        }
        if reload {
            self.reload_active();
        }
        if dismiss {
            if let Some(document) = self.active_document_mut() {
                document.change_dismissed = true;
            }
        }
        if open_settings {
            self.open_settings();
        }
        if open_convert {
            self.convert_open = true;
        }
        if open {
            self.open_path_input();
        }
    }

    fn search_bar(&mut self, ui: &mut egui::Ui) {
        let mut find = false;
        let mut find_previous = false;
        let mut cancel = false;

        ui.horizontal_wrapped(|ui| {
            ui.label("Find:");
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.search_text)
                    .hint_text("text")
                    .desired_width(220.0)
                    .id_salt("search-text"),
            );
            if self.focus_search {
                edit.request_focus();
                self.focus_search = false;
            }
            let enter = edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            let shift = ui.input(|input| input.modifiers.shift);
            ui.label("Key:");
            ui.add(
                egui::TextEdit::singleline(&mut self.search_key)
                    .hint_text("attribute (optional)")
                    .desired_width(150.0),
            );
            ui.checkbox(&mut self.search_case, "Case");
            ui.checkbox(&mut self.search_exact, "Whole");
            ui.checkbox(&mut self.search_key_only, "Keys");
            ui.checkbox(&mut self.search_value_only, "Values");

            if self.search.is_some() {
                if ui.button("Cancel").clicked() {
                    cancel = true;
                }
            } else {
                if ui.button("Find next").clicked() || (enter && !shift) {
                    find = true;
                }
                if ui.button("Find previous").clicked() || (enter && shift) {
                    find_previous = true;
                }
            }
        });

        if let Some(progress) = self.search_progress {
            if self.search.is_some() {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::ProgressBar::new(progress.fraction())
                            .desired_width(220.0)
                            .text(format!(
                                "{} / {} records",
                                format_count(progress.records_scanned),
                                format_count(progress.records_total)
                            )),
                    );
                    ui.label(format!(
                        "{} records/s",
                        format_count(progress.records_per_second() as u64)
                    ));
                });
            }
        }
        if let Some(message) = &self.search_message {
            ui.weak(message);
        }
        ui.separator();

        if cancel {
            self.cancel_search();
            self.search_message = Some("Search cancelled.".to_string());
        }
        if find {
            self.start_search(false);
        }
        if find_previous {
            self.start_search(true);
        }
    }

    fn record_list(&mut self, ui: &mut egui::Ui) {
        let Some(index) = self.tabs.get(self.active).map(|_| self.active) else {
            welcome(ui, &self.error);
            return;
        };
        let settings = self.settings.clone();
        let document = &mut self.tabs[index];
        let records = document.record_count();
        let blocks = build_table_blocks(document);
        let extra_rows: u64 = blocks.iter().map(|block| block.rows.len() as u64).sum();
        let rows = usize::try_from(records.saturating_add(extra_rows)).unwrap_or(usize::MAX);

        ui.horizontal_wrapped(|ui| {
            ui.strong("Records");
            ui.label(format!("({} known)", format_count(records)));
            ui.separator();
            ui.label("Go to record:");
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.goto_input)
                    .hint_text("number")
                    .desired_width(96.0),
            );
            let enter = edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            if ui.button("Go").clicked() || enter {
                if let Ok(number) = self.goto_input.trim().parse::<u64>() {
                    document.goto(number.saturating_sub(1));
                }
                self.goto_input.clear();
            }
            if document.progress.complete {
                ui.label(format!("{} total", format_count(document.record_count())));
            } else if document.progress.failed.is_some() {
                ui.colored_label(egui::Color32::RED, "indexing stopped");
            } else {
                ui.spinner();
                ui.label("indexing…");
            }
            if let Some(error) = &document.error {
                ui.colored_label(egui::Color32::RED, error);
            }
            if let Some(notice) = &document.edit_notice {
                ui.weak(notice);
            }
        });
        ui.separator();

        if rows == 0 {
            ui.label(if document.progress.complete {
                "This file has no records."
            } else {
                "Indexing… the first records appear as soon as they are found."
            });
            return;
        }

        let pending_record = document.pending_record.take();
        let pending_offset = document.pending_scroll_offset.take();
        let mut area = egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .id_salt(("records", document.id));
        if let Some(record) = pending_record {
            let display = display_row_for_record(&blocks, record);
            area = area.vertical_scroll_offset(display as f32 * ROW_HEIGHT);
        } else if let Some(offset) = pending_offset {
            area = area.vertical_scroll_offset(offset);
        }

        let mut visible = (0u64, 0u64);
        let mut visible_records: Vec<u64> = Vec::new();
        let output = area.show_rows(ui, ROW_HEIGHT, rows, |ui, range| {
            for display in range {
                let display = display as u64;
                match table_row_at(&blocks, display, records) {
                    Some(TableRowRef::Record(number)) => {
                        visible_records.push(number);
                        record_row(ui, document, number);
                    }
                    Some(TableRowRef::Extra(row)) => {
                        visible_records.push(row.number);
                        table_tree_row(ui, document, row);
                    }
                    None => {
                        ui.weak("…");
                    }
                }
            }
            if !visible_records.is_empty() {
                visible = (visible_records[0], visible_records[0]);
                for number in &visible_records {
                    visible.0 = visible.0.min(*number);
                    visible.1 = visible.1.max(*number);
                }
            }
            document.pin_visible(visible_records.clone());
        });
        document.scroll_offset = output.state.clamped_offset().y;
        if records > 0 && !visible_records.is_empty() {
            document.prefetch_around(visible.0, visible.1, &settings);
        }
    }

    fn detail_panel(&mut self, ui: &mut egui::Ui) {
        let Some(index) = self.tabs.get(self.active).map(|_| self.active) else {
            ui.label("Select a record to inspect it.");
            return;
        };
        let document = &mut self.tabs[index];

        if let Some(record) = document.edit.as_ref().map(|session| session.record) {
            ui.horizontal_wrapped(|ui| {
                ui.heading(format!("Edit record {}", record + 1));
                if let Some(session) = &document.edit {
                    ui.label(human_size(session.span.len()));
                }
            });
            ui.separator();
            show_edit_panel(ui, document);
            return;
        }

        let Some(number) = document.selected else {
            ui.label("Select a record to inspect it.");
            return;
        };
        let Some(span) = document.span(number) else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.weak("Reading record…");
            });
            return;
        };

        ui.horizontal_wrapped(|ui| {
            ui.heading(format!("Record {}", number + 1));
            ui.label(human_size(span.len()));
            if span.incomplete {
                ui.colored_label(egui::Color32::from_rgb(230, 160, 40), "incomplete");
            }
        });
        let mut edit_clicked = false;
        ui.horizontal_wrapped(|ui| {
            if ui.button("Copy value").clicked() {
                let node = document.root_node(number);
                document.request_copy(number, node);
            }
            if ui.button("Copy path").clicked() {
                let path = document
                    .selected_path
                    .clone()
                    .unwrap_or_else(|| format!("$[{}]", number + 1));
                ui.ctx().copy_text(path);
            }
            let can_edit = document.can_edit();
            let edit_hint = if document.changed {
                "Reload the file before editing; it changed on disk."
            } else if !document.progress.complete {
                "Wait for indexing to finish before editing."
            } else {
                "Edit this record's JSON, validate it, and save it in place"
            };
            if ui
                .add_enabled(can_edit, egui::Button::new("Edit"))
                .on_hover_text(edit_hint)
                .on_disabled_hover_text(edit_hint)
                .clicked()
            {
                edit_clicked = true;
            }
            ui.separator();
            ui.weak(
                document
                    .selected_path
                    .clone()
                    .unwrap_or_else(|| format!("$[{}]", number + 1)),
            );
        });
        if edit_clicked {
            document.start_edit();
        }
        ui.separator();

        if document.edit.is_some() {
            show_edit_panel(ui, document);
            return;
        }

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .id_salt(("detail", document.id))
            .show(ui, |ui| show_record(ui, document, number));
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        // Lay out from the right first so the version always sits in the
        // bottom-right corner, then use the remaining width for status text.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.weak(format!("JStream v{}", update::current_version()))
                .on_hover_text("Version of this JStream build");
            ui.separator();
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.horizontal_wrapped(|ui| {
                    let Some(document) = self.tabs.get(self.active) else {
                        ui.label("Ready");
                        return;
                    };
                    let progress = &document.progress;

                    if let Some(message) = &progress.failed {
                        ui.colored_label(egui::Color32::RED, message);
                    } else if progress.complete {
                        ui.label(format!(
                            "Indexed {} records",
                            format_count(progress.records)
                        ));
                    } else {
                        ui.add(
                            egui::ProgressBar::new(progress.fraction())
                                .desired_width(200.0)
                                .text(format!("{:.1}%", progress.fraction() * 100.0)),
                        );
                        ui.spinner();
                        ui.label(format!("{} records", format_count(progress.records)));
                        ui.label(format!(
                            "{}/s",
                            human_size(progress.bytes_per_second() as u64)
                        ));
                        if let Some(seconds) = progress.eta_seconds() {
                            ui.label(format!("~{} left", format_duration(seconds)));
                        }
                    }

                    ui.separator();
                    ui.label(format!(
                        "Memory {} / {}",
                        human_size(document.used_bytes()),
                        human_size(document.budget_limit())
                    ));
                    if !document.broken.is_empty() {
                        ui.separator();
                        ui.colored_label(
                            egui::Color32::from_rgb(230, 160, 40),
                            format!("{} broken", document.broken.len()),
                        );
                    }
                    ui.separator();
                    if document.snapshot.is_empty() {
                        ui.label(document.path.display().to_string());
                    } else {
                        ui.label(format!(
                            "{} ({} snapshotted)",
                            document.path.display(),
                            document.snapshot.len()
                        ));
                    }
                    ui.separator();
                    ui.hyperlink_to("Developed by imadGwi", "https://github.com/imadGWI");
                });
            });
        });
    }

    fn settings_window(&mut self, ui: &mut egui::Ui) {
        let mut apply = false;
        let mut cancel = false;

        ui.label("Changes apply immediately. Values are clamped to safe ranges.");
        ui.add_space(6.0);

        egui::Grid::new("settings-grid")
            .num_columns(2)
            .spacing([16.0, 8.0])
            .show(ui, |ui| {
                ui.label("JStream version");
                ui.label(format!("v{}", update::current_version()));
                ui.end_row();

                ui.label("Total memory budget");
                let mut total_mb = self.settings_draft.total_memory_bytes / (1024 * 1024);
                if ui
                    .add(
                        egui::DragValue::new(&mut total_mb)
                            .range(16..=1_048_576)
                            .suffix(" MiB"),
                    )
                    .changed()
                {
                    self.settings_draft.total_memory_bytes = total_mb * 1024 * 1024;
                }
                ui.end_row();

                ui.label("Cache per active tab");
                let mut tab_mb = self.settings_draft.tab_cache_bytes / (1024 * 1024);
                if ui
                    .add(
                        egui::DragValue::new(&mut tab_mb)
                            .range(1..=1_048_576)
                            .suffix(" MiB"),
                    )
                    .changed()
                {
                    self.settings_draft.tab_cache_bytes = tab_mb * 1024 * 1024;
                }
                ui.end_row();

                ui.label("Records prefetched ahead");
                ui.add(
                    egui::DragValue::new(&mut self.settings_draft.prefetch_ahead).range(0..=10_000),
                );
                ui.end_row();

                ui.label("Records prefetched behind");
                ui.add(
                    egui::DragValue::new(&mut self.settings_draft.prefetch_behind)
                        .range(0..=10_000),
                );
                ui.end_row();

                ui.label("Collapse records larger than");
                let mut threshold_kb = self.settings_draft.large_record_threshold / 1024;
                if ui
                    .add(
                        egui::DragValue::new(&mut threshold_kb)
                            .range(1..=1_048_576)
                            .suffix(" KiB"),
                    )
                    .changed()
                {
                    self.settings_draft.large_record_threshold = threshold_kb * 1024;
                }
                ui.end_row();

                ui.label("Snapshot records per inactive tab");
                ui.add(
                    egui::DragValue::new(&mut self.settings_draft.inactive_snapshot_records)
                        .range(0..=100_000),
                );
                ui.end_row();

                ui.label("Index checkpoint interval");
                ui.add(
                    egui::DragValue::new(&mut self.settings_draft.checkpoint_interval)
                        .range(1..=1_000_000)
                        .suffix(" records"),
                );
                ui.end_row();

                ui.label("Search threads");
                ui.add(egui::DragValue::new(&mut self.settings_draft.search_threads).range(1..=64));
                ui.end_row();

                ui.label("Invalid NDJSON lines");
                egui::ComboBox::from_label("")
                    .selected_text(policy_label(self.settings_draft.invalid_ndjson))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.settings_draft.invalid_ndjson,
                            InvalidLinePolicy::KeepAsString,
                            "Keep as string",
                        );
                        ui.selectable_value(
                            &mut self.settings_draft.invalid_ndjson,
                            InvalidLinePolicy::Skip,
                            "Skip",
                        );
                        ui.selectable_value(
                            &mut self.settings_draft.invalid_ndjson,
                            InvalidLinePolicy::Stop,
                            "Stop and report",
                        );
                    });
                ui.end_row();

                ui.label("Remember open tabs");
                ui.checkbox(&mut self.settings_draft.remember_tabs, "");
                ui.end_row();

                ui.label("Converted files folder");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.convert_dir_input)
                            .hint_text("Fallback when the input has no folder")
                            .desired_width(360.0),
                    );
                    if ui.button("Browse…").clicked() {
                        self.browse_convert_dir();
                    }
                });
                ui.end_row();
            });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("Apply").clicked() {
                apply = true;
            }
            if ui.button("Cancel").clicked() {
                cancel = true;
            }
        });

        if apply {
            self.apply_settings();
        }
        if cancel {
            self.settings_open = false;
        }
    }

    fn convert_window(&mut self, ui: &mut egui::Ui) {
        let running = self.converter.is_some();
        ui.label(
            "Converts one JSON object per line (NDJSON/JSONL) into a JSON array. \
             The input is never modified and a partial output is deleted on cancel.",
        );
        ui.add_space(6.0);

        egui::Grid::new("convert-grid")
            .num_columns(2)
            .spacing([12.0, 8.0])
            .show(ui, |ui| {
                ui.label("Input .ndjson");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.convert_input)
                            .hint_text("Path to a .ndjson or .jsonl file")
                            .desired_width(420.0),
                    );
                    if ui.button("Browse…").clicked() {
                        self.browse_convert_input();
                    }
                });
                ui.end_row();

                ui.label("Output .json");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.convert_output)
                            .hint_text("Leave empty to save next to the input file")
                            .desired_width(420.0),
                    );
                    if ui.button("Browse…").clicked() {
                        self.browse_convert_output();
                    }
                });
                ui.end_row();

                ui.label("Invalid lines");
                egui::ComboBox::from_label("")
                    .selected_text(policy_label(self.convert_policy))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.convert_policy,
                            InvalidLinePolicy::KeepAsString,
                            "Keep as string",
                        );
                        ui.selectable_value(
                            &mut self.convert_policy,
                            InvalidLinePolicy::Skip,
                            "Skip",
                        );
                        ui.selectable_value(
                            &mut self.convert_policy,
                            InvalidLinePolicy::Stop,
                            "Stop and report",
                        );
                    });
                ui.end_row();
            });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if running {
                if ui.button("Cancel").clicked() {
                    self.cancel_convert();
                }
            } else if ui.button("Convert").clicked() {
                self.start_convert();
            }
            if ui.button("Clear").clicked() {
                self.convert_message = None;
                self.convert_error = None;
                self.convert_progress = None;
            }
        });

        if let Some(progress) = self.convert_progress {
            ui.add_space(6.0);
            ui.add(
                egui::ProgressBar::new(progress.fraction())
                    .desired_width(420.0)
                    .text(format!("{:.1}%", progress.fraction() * 100.0)),
            );
            ui.label(format!(
                "{} lines, {} invalid, {}/s",
                format_count(progress.lines),
                format_count(progress.invalid_lines),
                human_size(progress.bytes_per_second() as u64)
            ));
        }
        if let Some(error) = &self.convert_error {
            ui.colored_label(egui::Color32::RED, error);
        }
        if let Some(message) = &self.convert_message {
            ui.weak(message);
        }
    }
}

impl eframe::App for ViewerApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.accept_dropped_file(&ctx);
        self.poll_all();
        self.poll_update(&ctx);
        if let Some(text) = self
            .tabs
            .get_mut(self.active)
            .and_then(|document| document.clipboard.take())
        {
            ctx.copy_text(text);
        }

        if ctx.input(|input| input.modifiers.command && input.key_pressed(egui::Key::F)) {
            self.focus_search = true;
        }

        self.toolbar(ui);
        self.update_banner(ui);

        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));

        let show_detail = self.detail_visible
            && self
                .tabs
                .get(self.active)
                .map(|document| document.selected.is_some())
                .unwrap_or(false);
        if show_detail {
            egui::Panel::right("detail")
                .default_size(520.0)
                .resizable(true)
                .show(ui, |ui| self.detail_panel(ui));
        }

        egui::CentralPanel::default().show(ui, |ui| {
            if self.tabs.is_empty() {
                welcome(ui, &self.error);
            } else {
                self.search_bar(ui);
                self.record_list(ui);
            }
        });

        let mut settings_open = self.settings_open;
        if settings_open {
            egui::Window::new("Settings")
                .open(&mut settings_open)
                .resizable(true)
                .default_size([520.0, 420.0])
                .show(&ctx, |ui| self.settings_window(ui));
            // `settings_window` may have applied or cancelled, in which case it
            // already closed the window.
            if self.settings_open {
                self.settings_open = settings_open;
            }
        }

        let mut convert_open = self.convert_open;
        if convert_open {
            egui::Window::new("Convert NDJSON")
                .open(&mut convert_open)
                .resizable(true)
                .default_size([560.0, 340.0])
                .show(&ctx, |ui| self.convert_window(ui));
        }
        self.convert_open = convert_open;

        let busy = self.tabs.iter().any(|document| document.is_indexing())
            || self.tabs.iter().any(|document| document.is_loading())
            || self.tabs.iter().any(|document| document.is_editing())
            || self.search.is_some()
            || self.converter.is_some();
        if busy {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }

    fn on_exit(&mut self) {
        let _ = self.settings.save(settings_path());
        if self.settings.remember_tabs {
            let _ = self.build_session().save(session_path());
        } else {
            let _ = std::fs::remove_file(session_path());
        }
    }
}

#[derive(Clone)]
struct TableTreeRow {
    number: u64,
    node: NodeSpan,
    depth: usize,
    key: String,
    path: String,
}

struct TableBlock {
    record: u64,
    before: u64,
    rows: Vec<TableTreeRow>,
}

enum TableRowRef<'a> {
    Record(u64),
    Extra(&'a TableTreeRow),
}

/// Builds the expanded part of the record table. Only records with an open
/// root are walked, so a file with millions of records still costs one pass
/// over the open branches.
fn build_table_blocks(document: &mut Document) -> Vec<TableBlock> {
    let mut records = document.expanded_records();
    records.sort_unstable();

    let mut blocks = Vec::new();
    let mut before = 0u64;
    for record in records {
        if record >= document.record_count() {
            continue;
        }
        let Some(root) = document.root_node(record) else {
            continue;
        };
        if !document.is_expanded(record, root) {
            continue;
        }

        let mut rows = Vec::new();
        collect_table_rows(
            document,
            record,
            root,
            1,
            format!("$[{}]", record + 1),
            &mut rows,
        );
        if rows.is_empty() {
            continue;
        }

        let len = rows.len() as u64;
        blocks.push(TableBlock {
            record,
            before,
            rows,
        });
        before = before.saturating_add(len);
    }
    blocks
}

fn collect_table_rows(
    document: &mut Document,
    number: u64,
    node: NodeSpan,
    depth: usize,
    base_path: String,
    out: &mut Vec<TableTreeRow>,
) {
    let Some(outline) = document.ensure_outline(number, node) else {
        return;
    };
    for (index, child) in outline.children.iter().enumerate() {
        let key = child.key.clone().unwrap_or_else(|| format!("[{index}]"));
        let path = child_path(&base_path, &key);
        out.push(TableTreeRow {
            number,
            node: child.span,
            depth,
            key,
            path: path.clone(),
        });
        if document.is_expanded(number, child.span) {
            collect_table_rows(document, number, child.span, depth + 1, path, out);
        }
    }
}

/// Display row of a record, after the extra rows of expanded records before it.
fn display_row_for_record(blocks: &[TableBlock], record: u64) -> u64 {
    let extras = blocks
        .iter()
        .take_while(|block| block.record < record)
        .map(|block| block.rows.len() as u64)
        .sum::<u64>();
    record.saturating_add(extras)
}

fn table_row_at<'a>(
    blocks: &'a [TableBlock],
    display: u64,
    record_count: u64,
) -> Option<TableRowRef<'a>> {
    let index = blocks.partition_point(|block| block.record + block.before < display);
    if index > 0 {
        let block = &blocks[index - 1];
        let start = block.record + block.before;
        if display > start && display <= start + block.rows.len() as u64 {
            let offset = usize::try_from(display - start - 1).ok()?;
            return block.rows.get(offset).map(TableRowRef::Extra);
        }
    }

    let extras_before = if index == 0 {
        0
    } else {
        let block = &blocks[index - 1];
        block.before + block.rows.len() as u64
    };
    let record = display.checked_sub(extras_before)?;
    (record < record_count).then_some(TableRowRef::Record(record))
}

fn record_row(ui: &mut egui::Ui, document: &mut Document, number: u64) {
    let Some(summary) = document.summary(number) else {
        ui.weak(format!("#{}  (not available yet)", number + 1));
        return;
    };

    let expanded = document.is_record_expanded(number);
    let response = ui
        .horizontal(|ui| {
            if summary.kind.is_container() {
                let arrow = if expanded { "▼" } else { "▶" };
                if ui
                    .add(egui::Button::new(arrow).frame(false).small())
                    .on_hover_text("Expand or collapse this record")
                    .clicked()
                {
                    document.toggle_record(number);
                }
            } else {
                ui.add_space(18.0);
            }

            let detail = if summary.kind.is_container() {
                if let Some(root) = document.root_node(number) {
                    match document.outline(number, root.start) {
                        Some(outline) => container_label(summary.kind, Some(&outline)),
                        None => summary.kind.label().to_string(),
                    }
                } else {
                    let _ = document.ensure_root(number);
                    format!("{} …", summary.kind.label())
                }
            } else {
                String::new()
            };

            let preview = if summary.collapsed {
                ""
            } else {
                summary.preview.as_str()
            };
            let mut text = format!("#{:<7}  {:>9}", number + 1, human_size(summary.size));
            if !detail.is_empty() {
                text.push_str("  ");
                text.push_str(&detail);
            }
            if !preview.is_empty() {
                text.push_str("  ");
                text.push_str(preview);
            }

            let selected = document.selected == Some(number);
            if summary.kind.is_container()
                && ui
                    .small_button("Copy")
                    .on_hover_text("Copy this object, including nested objects and arrays")
                    .clicked()
            {
                document.request_copy(number, None);
            }
            ui.selectable_label(selected, egui::RichText::new(text).monospace())
        })
        .inner;

    if response.clicked() {
        document.select(number);
    }
    if summary.broken {
        response.on_hover_text("This record does not look like valid JSON.");
    }
}

fn table_tree_row(ui: &mut egui::Ui, document: &mut Document, row: &TableTreeRow) {
    let selected = document.selected_path.as_deref() == Some(row.path.as_str());
    let mut clicked = false;

    ui.horizontal(|ui| {
        ui.add_space(18.0 + row.depth as f32 * 14.0);
        match document.node_info(row.number, row.node) {
            Some(value) if value.kind.is_container() => {
                let expanded = document.is_expanded(row.number, row.node);
                let arrow = if expanded { "▼" } else { "▶" };
                if ui
                    .add(egui::Button::new(arrow).frame(false).small())
                    .clicked()
                {
                    document.toggle_node(row.number, row.node);
                }
                let outline = document.ensure_outline(row.number, row.node);
                let text = format!(
                    "{}: {}",
                    row.key,
                    container_label(value.kind, outline.as_deref())
                );
                if ui
                    .small_button("Copy")
                    .on_hover_text("Copy this object, including nested objects and arrays")
                    .clicked()
                {
                    document.request_copy(row.number, Some(row.node));
                }
                if ui
                    .selectable_label(selected, egui::RichText::new(text).monospace())
                    .clicked()
                {
                    clicked = true;
                }
            }
            Some(value) => {
                ui.add_space(18.0);
                let text = format!("{}: {}", row.key, value.text);
                if ui
                    .selectable_label(selected, egui::RichText::new(text).monospace())
                    .clicked()
                {
                    clicked = true;
                }
            }
            None => {
                ui.add_space(18.0);
                ui.weak(format!("{}: …", row.key));
            }
        }
    });

    if clicked {
        document.select_path(row.number, row.path.clone());
    }
}

fn container_label(kind: ValueKind, outline: Option<&Outline>) -> String {
    let Some(outline) = outline else {
        return format!("{} …", kind.label());
    };
    let count = outline.children.len();
    let more = if outline.truncated { "+" } else { "" };
    let noun = if kind == ValueKind::Array {
        "item"
    } else {
        "attribute"
    };
    let plural = if count == 1 {
        noun.to_string()
    } else {
        format!("{noun}s")
    };
    format!("{} · {count}{more} {plural}", kind.label())
}

fn show_edit_panel(ui: &mut egui::Ui, document: &mut Document) {
    let mut confirm = false;
    let mut cancel = false;
    let root = document.progress.root;
    let amber = egui::Color32::from_rgb(230, 160, 40);

    {
        let Some(session) = document.edit.as_mut() else {
            return;
        };
        match session.phase {
            EditPhase::Loading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.weak("Loading record text…");
                });
                return;
            }
            EditPhase::Failed => {
                if let Some(error) = &session.error {
                    ui.colored_label(egui::Color32::RED, error);
                }
                ui.add_space(6.0);
                if ui.button("Close editor").clicked() {
                    cancel = true;
                }
            }
            EditPhase::Ready => {
                ui.label(
                    "Select and edit the JSON text below. Confirm save validates the record, \
                     writes a temporary copy in the same folder, then atomically replaces the \
                     original file.",
                );
                if root == RootKind::Object {
                    ui.colored_label(
                        amber,
                        "Object-root file: keep exactly one \"key\": value member.",
                    );
                }
                if let Some(error) = &session.error {
                    ui.colored_label(egui::Color32::RED, error);
                }
                if let Some(message) = &session.message {
                    ui.colored_label(amber, message);
                }
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Confirm save").clicked() {
                        confirm = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                    ui.weak(format!("{} bytes", session.text.len()));
                });
                ui.separator();

                let focus = session.focus_requested;
                session.focus_requested = false;
                let response = egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .id_salt(("edit-scroll", session.record))
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut session.text)
                                .code_editor()
                                .desired_width(f32::INFINITY)
                                .desired_rows(28),
                        )
                    })
                    .inner;
                if focus {
                    response.request_focus();
                }
            }
            EditPhase::Saving => {
                let (done, total) = session.progress.unwrap_or((0, 0));
                let fraction = if total > 0 {
                    (done as f32 / total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                if let Some(message) = &session.message {
                    ui.colored_label(amber, message);
                }
                ui.horizontal_wrapped(|ui| {
                    if session.cancelling {
                        ui.spinner();
                        ui.label("Cancelling the save…");
                    } else if ui.button("Cancel save").clicked() {
                        cancel = true;
                    }
                    ui.weak(
                        "The original file stays untouched until the temporary copy is complete.",
                    );
                });
                ui.add(
                    egui::ProgressBar::new(fraction)
                        .desired_width(ui.available_width())
                        .text(format!("Saving… {:.1}%", fraction * 100.0)),
                );
                ui.label(format!("{} of {}", human_size(done), human_size(total)));
                ui.separator();

                let record = session.record;
                let text = &mut session.text;
                ui.add_enabled_ui(false, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .id_salt(("edit-saving", record))
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(text)
                                    .code_editor()
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(24),
                            );
                        });
                });
            }
        }
    }

    if confirm {
        document.confirm_edit();
    }
    if cancel {
        document.cancel_edit();
    }
}

fn show_record(ui: &mut egui::Ui, document: &mut Document, number: u64) {
    if let Some(summary) = document.summary(number) {
        ui.horizontal_wrapped(|ui| {
            ui.strong(summary.kind.label());
            ui.label(format!(
                "{} · {}",
                human_size(summary.size),
                summary.preview
            ));
        });
        if summary.broken {
            ui.colored_label(
                egui::Color32::from_rgb(230, 160, 40),
                "This record does not look like valid JSON. Showing raw text.",
            );
        }
    } else {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.weak("Loading record…");
        });
    }
    ui.separator();

    let base_path = format!("$[{}]", number + 1);
    if !document.ensure_root(number) {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.weak("Reading record…");
        });
        return;
    }

    let Some(root_node) = document.root_node(number) else {
        return;
    };

    if let Some(outline) = document.outline(number, root_node.start) {
        if outline.is_empty() {
            ui.weak("(empty)");
        } else {
            show_outline(ui, document, number, outline, &base_path);
        }
    } else if let Some(value) = document.node_value(number, root_node.start) {
        if ui
            .add(
                egui::Label::new(egui::RichText::new(value.text).monospace())
                    .sense(egui::Sense::click()),
            )
            .clicked()
        {
            document.selected_path = Some(base_path);
        }
    } else {
        let _ = document.node_info(number, root_node);
        ui.horizontal(|ui| {
            ui.spinner();
            ui.weak("Reading value…");
        });
    }
}

fn show_outline(
    ui: &mut egui::Ui,
    document: &mut Document,
    number: u64,
    outline: std::sync::Arc<Outline>,
    base_path: &str,
) {
    for (index, child) in outline.children.iter().enumerate() {
        let key = child.key.clone().unwrap_or_else(|| format!("[{index}]"));
        show_node(ui, document, number, child.span, &key, base_path);
    }
    if outline.truncated {
        ui.weak("… more children not shown");
    }
}

fn show_node(
    ui: &mut egui::Ui,
    document: &mut Document,
    number: u64,
    node: NodeSpan,
    key: &str,
    base_path: &str,
) {
    let path = child_path(base_path, key);
    let label = key.to_string();

    let Some(value) = document.node_info(number, node) else {
        ui.horizontal(|ui| {
            ui.weak(format!("{label}:"));
            ui.spinner();
        });
        return;
    };

    if value.kind.is_container() {
        let outline = document.ensure_outline(number, node);
        let header = format!(
            "{label}  ({})",
            container_label(value.kind, outline.as_deref())
        );
        let id = ui.make_persistent_id((number, node.start, path.clone()));
        let expanded = document.is_expanded(number, node);
        let mut copy_clicked = false;
        let mut label_clicked = false;
        let mut state = egui::collapsing_header::CollapsingState::load_with_default_open(
            ui.ctx(),
            id,
            expanded,
        );
        state.set_open(expanded);
        let header_response = state.show_header(ui, |ui| {
            if ui
                .small_button("Copy")
                .on_hover_text("Copy this object, including nested objects and arrays")
                .clicked()
            {
                copy_clicked = true;
            }
            label_clicked = ui
                .add(
                    egui::Label::new(egui::RichText::new(header).monospace())
                        .sense(egui::Sense::click()),
                )
                .clicked();
        });
        let (toggle, row, _) = header_response.body(|ui| match &outline {
            Some(outline) => {
                if outline.is_empty() {
                    ui.weak("(empty)");
                } else {
                    show_outline(ui, document, number, outline.clone(), &path);
                }
            }
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.weak("Loading children…");
                });
            }
        });
        if copy_clicked {
            document.request_copy(number, Some(node));
        } else if label_clicked || row.response.clicked() || toggle.clicked() {
            document.selected_path = Some(path);
            document.toggle_node(number, node);
        }
    } else {
        ui.horizontal_wrapped(|ui| {
            let label_response = ui.add(
                egui::Label::new(egui::RichText::new(label).strong()).sense(egui::Sense::click()),
            );
            if label_response.clicked() {
                document.selected_path = Some(path.clone());
            }
            let value_response = ui.add(
                egui::Label::new(egui::RichText::new(value.text).monospace())
                    .sense(egui::Sense::click()),
            );
            if value_response.clicked() {
                document.selected_path = Some(path);
            }
        });
    }
}

fn child_path(base: &str, key: &str) -> String {
    if key.starts_with('[') {
        format!("{base}{key}")
    } else {
        format!("{base}.{key}")
    }
}

fn welcome(ui: &mut egui::Ui, error: &Option<String>) {
    ui.vertical_centered(|ui| {
        ui.add_space(110.0);
        ui.heading("Open a big JSON file in JStream");
        ui.label(
            "Pick a file above, browse with the system dialog, or drop one on the window.\n\
             The first record appears immediately while indexing continues in the background.\n\
             Ctrl+F searches the open file; Shift+Enter finds the previous match.",
        );
        if let Some(error) = error {
            ui.add_space(12.0);
            ui.colored_label(egui::Color32::RED, error);
        }
        ui.add_space(28.0);
        ui.hyperlink_to("Developed by imadGwi", "https://github.com/imadGWI");
    });
}

fn policy_label(policy: InvalidLinePolicy) -> &'static str {
    match policy {
        InvalidLinePolicy::KeepAsString => "Keep as string",
        InvalidLinePolicy::Skip => "Skip",
        InvalidLinePolicy::Stop => "Stop and report",
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn format_count(value: u64) -> String {
    let text = value.to_string();
    let mut out = String::with_capacity(text.len() + text.len() / 3);
    for (index, ch) in text.chars().enumerate() {
        if index > 0 && (text.len() - index).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

fn format_duration(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_paths_use_dots_for_keys_and_brackets_for_indices() {
        assert_eq!(child_path("$[3]", "user"), "$[3].user");
        assert_eq!(child_path("$[3].user", "[0]"), "$[3].user[0]");
        assert_eq!(child_path("$[3]", "[2]"), "$[3][2]");
    }

    #[test]
    fn sizes_use_binary_units() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1024 * 1024), "1.0 MB");
        assert_eq!(human_size(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn counts_are_grouped_in_threes() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1 000");
        assert_eq!(format_count(1_234_567), "1 234 567");
    }

    #[test]
    fn durations_switch_to_minutes_and_hours() {
        assert_eq!(format_duration(9.0), "9s");
        assert_eq!(format_duration(65.0), "1m 5s");
        assert_eq!(format_duration(3_700.0), "1h 1m");
    }

    #[test]
    fn display_rows_account_for_expanded_records() {
        fn row(number: u64) -> TableTreeRow {
            TableTreeRow {
                number,
                node: NodeSpan { start: 0, end: 0 },
                depth: 1,
                key: String::new(),
                path: String::new(),
            }
        }

        let blocks = vec![
            TableBlock {
                record: 1,
                before: 0,
                rows: vec![row(1), row(1)],
            },
            TableBlock {
                record: 4,
                before: 2,
                rows: vec![row(4)],
            },
        ];

        assert_eq!(display_row_for_record(&blocks, 0), 0);
        assert_eq!(display_row_for_record(&blocks, 1), 1);
        assert_eq!(display_row_for_record(&blocks, 2), 4);
        assert_eq!(display_row_for_record(&blocks, 4), 6);
        assert_eq!(display_row_for_record(&blocks, 5), 8);
    }

    #[test]
    fn policies_have_labels() {
        assert_eq!(policy_label(InvalidLinePolicy::Skip), "Skip");
        assert_eq!(
            policy_label(InvalidLinePolicy::KeepAsString),
            "Keep as string"
        );
        assert_eq!(policy_label(InvalidLinePolicy::Stop), "Stop and report");
    }
}
