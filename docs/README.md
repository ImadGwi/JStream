<p align="center">
  <img src="../assets/jstream-logo.png" alt="JStream logo" width="420">
</p>

# JStream

**JStream** is a native desktop viewer for very large JSON files — from a few
hundred megabytes to 50 GB and beyond. It opens a file, shows the first record
immediately, and keeps the interface responsive while the rest of the file is
indexed in the background.

JStream is written in Rust and runs on **Windows** and **Linux**. It uses a
native GPU-rendered UI (no web view, no browser runtime), reads the file with
positional I/O, and never loads the whole document into memory.

This is the full documentation for **JStream 1.1.0**. The repository landing page
is [`../README.md`](../README.md).

---

## Why JStream

Most JSON viewers try to parse the entire file before showing anything. That
works for a few megabytes and fails for a few gigabytes. JStream treats a JSON
file as a stream of bytes on disk:

- It scans the file with a small state machine and records where each top-level
  record starts and ends.
- It stores a **sparse index** (one checkpoint every 1,024 records by default)
  instead of an offset for every record.
- It reads only the records you can see, plus a small prefetch window, into a
  byte-budgeted cache.
- It runs indexing, record loading, search, conversion, atomic record editing,
  and sidecar writes on background threads, so the UI thread never waits on file
  I/O.

The result is a viewer that starts in milliseconds, uses a bounded amount of
memory, and stays smooth on files that would exhaust a normal editor.

---

## Feature guide

### Open a file

There are four ways to open a JSON file:

1. Type or paste a path into the **File** box and press **Enter** or click
   **Open**.
2. Click **Browse…** to use the operating system's native file picker.
3. Drag a file from Explorer or your Linux file manager and drop it on the
   window.
4. Click **Recent** and choose a file you opened before.

The **Recent** menu keeps up to 20 files, most recent first, and removes
duplicates. It is saved with your settings, so it survives restarts. Use
**Clear recent** to empty it.

JStream remembers recently opened paths even if the file has since moved or
been deleted; choosing a missing entry shows an error instead of crashing.

### Tabs

Every opened file gets its own tab. Tabs show a `*` while their index is still
being built. Switching tabs keeps:

- the sparse index,
- the selected record,
- the scroll position,
- a snapshot of the records that were visible,
- and the expansion state of the record tree.

Inactive tabs release their record cache so several large files can stay open
without multiplying memory use. Returning to a tab restores its position and
reloads only what is needed.

Use the **×** next to a tab, or **Close tab**, to close the active tab.

### The record list

The main list is virtualized: it draws only the rows that fit on screen, no
matter whether the file has ten thousand or ten billion records. Each row shows:

- the record number,
- the record size in a single human-readable unit (B, KB, MB, GB, or TB),
- the value type,
- for containers, the number of array items or object attributes,
- and a short preview of scalar content.

Container records have an expand arrow directly in the table. Click it to open
the record in place. Nested containers can be expanded or collapsed row by row.
Arrays report **items** and objects report **attributes**, so you can see the
shape of a record without opening the detail panel. A `+` after the count means
the outline was truncated for display.

Because the table is flattened only for the records you have expanded, opening
one record does not walk the other millions of records.

### Detail panel

Selecting a record opens it in the right-hand detail panel. The panel shows:

- the record number and size,
- whether the record is complete or truncated,
- the value type and a preview,
- a lazily loaded tree of children,
- the breadcrumb path, for example `$[1204].user.address.city`.

The tree is collapsible at every level, in both the table and the detail panel.
Containers show their item or attribute count in the header. Children are
loaded on demand, so opening a record with a huge nested object does not read
the whole object at once.

Use the **Details** button in the toolbar to show or hide the right panel. When
it is hidden, the record list uses the full window width.

Every object and array row has a **Copy** button next to it, in both the table
and the detail tree. It copies that value exactly as JSON, including all nested
objects and arrays. **Copy value** copies the selected record, and **Copy path**
copies the JSON-style breadcrumb path to the clipboard. Objects larger than
32 MiB are reported instead of being copied partially.

### Edit a record

When a record is selected in the detail panel, the **Edit** button opens its
exact JSON text in a selectable, editable text area. The editor is available
once indexing has finished and the file has not changed on disk.

- **Confirm save** validates the text, saves the file, and closes the editor.
- **Cancel** discards the edit without touching the file.
- While saving, a progress bar shows bytes copied and **Cancel save** stops the
  operation. A cancelled or failed save removes the temporary file and leaves
  the original untouched.
- **Selection is locked** while the editor is open so typed text can never be
  applied to a different record. Search and Go to record are also paused until
  the editor closes.

Validation rules keep the file's top-level structure intact:

| File root | What the edited text must be |
|---|---|
| Top-level array | One complete JSON value (object, array, string, number, boolean, or null). |
| Top-level object | One `"key": value` member, including the key. Duplicate members such as `"a": 1, "a": 2` are rejected. |
| Single scalar | One JSON string, number, boolean, or null; it cannot become an object or array. |

Records up to 4 MiB can be edited. Larger records, records that are not valid
UTF-8, and files that are still indexing or have changed on disk are refused
with a clear message instead of being partially loaded.

How saving works:

1. JStream copies the bytes before the record, writes the new record text, and
   copies the bytes after it into a temporary file in the same folder, in
   bounded chunks.
2. The temporary file is flushed and synced. Before replacing the original,
   JStream re-checks both its open handle and the on-disk file identity. If the
   file changed externally since the editor opened, the save is refused.
3. The temporary file is renamed over the original. On Unix the parent folder
   is also synced.
4. The sparse index is rewound to the nearest checkpoint at or before the
   edited record and the background indexer rescans only from that checkpoint
   to the end of the file. Earlier checkpoints are kept; records before that
   checkpoint are never scanned again. With the default interval of 1,024
   records, at most 1,023 records before the edited record are rescanned.
5. Record caches, expanded state, and old spans are cleared, the old sidecar is
   removed, and the selected record is reloaded at its new offset. A new
   sidecar is saved under the edited file's new identity.

A notice in the toolbar reports when the edit was saved and which record the
index resumed from. The running version is shown at the bottom right of the
status bar and as **JStream version** in **Settings**.

### Find next and Find previous

The search bar searches the open file without loading it all. Type a value in
**Find**, optionally add an attribute name in **Key**, then press:

- **Find next** or **Enter** to move forward to the next match,
- **Find previous** or **Shift+Enter** to move backward to the nearest earlier
  match.

Search options:

| Option | Effect |
|---|---|
| **Case** | Match case exactly. |
| **Whole** | Match the whole value, not a substring. |
| **Keys** | Search attribute names only. |
| **Values** | Search values only. |

With both **Keys** and **Values** off, JStream searches keys and values. If a
key is supplied, the value must belong to that attribute.

Search is parallel: candidate records are verified with a configurable number
of worker threads (2 by default, up to 64). Results are returned in file order,
so **Find next** always moves forward and **Find previous** always moves
backward, even when several matches are found at once. A running search shows
progress and can be cancelled; a new search cancels the old one automatically.

### Go to a record

Enter a record number in **Go to record** and press **Enter** or click **Go**.
JStream jumps to the nearest index checkpoint and scans forward, so jumping to
record 10,000,000 in a huge file does not read the whole file.

### Status and progress

The status bar shows:

- indexing progress as a percentage, with records found, throughput, and an
  estimated time remaining;
- search progress while a search runs;
- conversion progress while NDJSON conversion runs;
- memory used versus the current budget;
- the number of records that did not look like valid JSON;
- the file path, or how many records are snapshotted for an inactive tab;
- the running JStream version at the bottom right; the same version appears as
  **JStream version** in **Settings**.

### Memory settings

All limits are byte-based. You can change them in **Settings**:

| Setting | What it controls | Default |
|---|---|---|
| Total memory budget | Maximum memory for the whole application across all tabs | 512 MiB |
| Cache per active tab | Record cache for the active tab | 256 MiB |
| Records prefetched ahead | Rows loaded ahead of the viewport | 64 |
| Records prefetched behind | Rows loaded behind the viewport | 32 |
| Collapse records larger than | Records above this size stay collapsed until expanded | 1 MiB |
| Snapshot records per inactive tab | Summaries kept when a tab is inactive | 200 |
| Index checkpoint interval | Records between sparse-index checkpoints | 1,024 |
| Search threads | Worker threads used to verify search candidates | 2 |
| Invalid NDJSON lines | Keep as string, skip, or stop and report | Keep as string |
| Remember open tabs | Restore tabs and positions on the next start | On |

Settings are clamped to safe ranges, so a hand-edited settings file cannot make
the app allocate an absurd amount of memory or start thousands of threads.

### Large records

Records larger than the large-record threshold are collapsed by default. The
record row shows its type and size, and the detail panel loads its children on
demand instead of materialising the whole value. This keeps a single giant
record from freezing the interface or blowing the cache budget.

### Truncated or invalid data

JStream is deliberately tolerant. The scanner does not validate JSON as it
goes, so a truncated record, a bad escape, or a malformed line does not stop
indexing. Such records are marked **broken** or **incomplete**, shown with a
warning, and displayed as raw text where possible. The rest of the file remains
navigable.

### NDJSON conversion

JStream can convert newline-delimited JSON (NDJSON/JSONL, one JSON value per
line) into a standard JSON array file, which can then be opened like any other
file.

Open **Convert NDJSON**, choose an input file with **Browse…**, and leave the
output field empty to write the result beside the input using the same file
name and a `.json` extension. If that name already exists, JStream adds `-1`,
`-2`, and so on instead of overwriting it. You can also choose a different
output path or a fallback folder for inputs that have no directory component.

Invalid lines can be:

- **kept as strings** (default, no data lost),
- **skipped** and counted,
- or treated as an error that stops the conversion.

The input file is never modified. Cancelling a conversion removes the partial
output file. The converter checks free disk space before it starts and reports
progress while it runs.

### Sessions and file changes

With **Remember open tabs** on, JStream saves the open files, the active tab,
and each tab's cursor position. On the next start those tabs are restored.

If a file changes on disk while it is open, the tab shows a warning with
**Reload** and **Dismiss** buttons. The sparse index is cached in a sidecar
keyed by path, size, and modification time, so an unchanged file reopens without
re-indexing. A stale or corrupt sidecar is discarded automatically.

### Update check

JStream checks for a new release at most once every 24 hours. The check runs on
a background thread and never blocks the UI. It reads this plain-text feed:

```text
https://raw.githubusercontent.com/ImadGwi/JStream/main/versions/version.txt
```

Each release is one line:

```text
version=1.0.0,date=2026-12-12
version=1.1.0,date=2026-12-18
```

Blank lines and `#` comments are ignored. The app reads every line, selects the
highest version, and compares it with the version compiled into the running
build. When the feed is newer, an **Update available** banner appears with:

- **Get update on GitHub** — opens https://github.com/ImadGwi/JStream;
- **Later** — dismisses that version until the next check.

If the machine is offline, the request times out, or the feed is invalid, the
check fails silently and is retried on the next launch after the daily interval.
The last check time is stored in `settings.json` as `last_update_check`.
Maintainers update [`../versions/version.txt`](../versions/version.txt) for every
release; the format is documented in
[`../versions/README.md`](../versions/README.md).

### Native desktop integration

- Native file and folder pickers on Windows and Linux, provided by `rfd`.
- Native window, keyboard, mouse, and clipboard integration through
  `eframe`/`egui`.
- The JStream icon is embedded in the executable and used as the window icon.
- No web server, browser engine, or Electron runtime.

---

## Supported formats

| Format | Behavior |
|---|---|
| JSON with a top-level array | Each array element is one record. |
| JSON with a top-level object | Each top-level key/value pair is one record. |
| A single scalar JSON value | The whole file is one record. |
| NDJSON / JSONL | Convert to a JSON array first, then open normally. |
| Truncated or partly invalid JSON | Indexing continues; bad records are flagged. |

JStream does not modify the source file. It does not require the file to be
pretty-printed; compact and pretty JSON are both supported.

---

## Keyboard shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+F` | Focus the search box. |
| `Enter` in search | Find next. |
| `Shift+Enter` in search | Find previous. |
| `Enter` in the File box | Open the path. |
| `Enter` in Go to record | Jump to that record. |

---

## How it works

1. **Positional file access.** `FileSource` exposes `read_exact_at(offset, len)`
   over a 64-bit offset. Files are never memory-mapped. On Windows the file is
   opened with full sharing so other programs can still read or write it.
2. **Tolerant scanner.** A streaming state machine walks the bytes, tracks
   strings and escapes across chunk boundaries, and emits record spans. It
   understands array roots, object roots, and scalar roots, and it marks the
   final record incomplete if the file ends early.
3. **Sparse index.** Checkpoints are stored every N records and delta-encoded.
   To locate a record, JStream jumps to the nearest checkpoint and scans
   forward. The index is small enough to keep in memory and is also written to a
   sidecar for fast reopening.
4. **Record store.** Each active tab has a worker thread that owns every record
   read. The UI asks for summaries, outlines, and values through channels; the
   worker parses lazily and keeps results in a byte-budgeted LRU cache. Visible
   records are pinned so scrolling cannot evict what is on screen.
5. **Search.** A streaming job scans raw bytes for candidates, then verifies
   records in bounded parallel slices with `rayon`. Slices are checked in file
   order, so forward and backward searches both return the nearest hit. Records
   larger than the in-memory limit are matched on streamed raw bytes.
6. **Memory manager.** A global budget is divided across active and inactive
   tabs. When the budget is exceeded, the largest inactive tab releases its
   cache first.
7. **Background work.** Indexing, record loading, search, conversion, edit
   saves, and sidecar writes all run off the UI thread. The UI repaints only
   while something is in progress.
8. **Editing and partial re-indexing.** The editor validates one record with
   strict streaming JSON deserialization, copies the unchanged prefix and suffix
   into a temporary file in the same folder, syncs it, re-checks the file
   identity, and atomically renames it over the original. `SparseIndex` keeps a
   checkpoint every N records; after an edit it drops the checkpoint block
   containing the edited record and every later block, but keeps all earlier
   checkpoints. The indexer resumes from the retained checkpoint offset and
   scans only the suffix, so records before that checkpoint are not read again.
9. **Update check.** Once per day a background thread fetches the plain-text
   release feed, parses every line, and compares the highest version with the
   compiled version. The request has a timeout and failures are silent.

---

## Files JStream writes

Settings, the saved session, and index sidecars live in the per-user
application data directory:

- **Windows:** `%APPDATA%\JStream\`
- **Linux:** `$XDG_DATA_HOME/jstream/` or `~/.local/share/jstream/`

The same directory contains:

- `settings.json` — user settings and the recent-files list,
- the saved session file,
- cached sparse-index sidecars.

Converted NDJSON files are written beside the input by default. The app-data
directory is used only when an input has no directory component and no fallback
folder is configured.

A record save writes a temporary `*.jstream-edit-*.tmp` file in the source
file's folder. It is removed on failure or cancellation, or renamed over the
source after the new file is synced. The old sidecar is deleted and the rebuilt
index is cached under the new file identity.

The source JSON file is only modified by an explicit **Confirm save** in the
record editor.

---

## Build from source

### Prebuilt Linux package

Each `v*` tag builds and publishes `jstream-linux-x86_64.tar.gz` (built on
Ubuntu 24.04 x86_64) alongside `jstream.exe` for Windows. To install it:

1. Open the [latest release](https://github.com/ImadGwi/JStream/releases/latest)
   and download `jstream-linux-x86_64.tar.gz`.
2. Extract and run it:

   ```sh
   tar -xzf jstream-linux-x86_64.tar.gz
   chmod +x jstream
   ./jstream
   ```

3. Install the GTK 3 and X11/Wayland runtime libraries. On Ubuntu 24.04 or newer:

   ```sh
   sudo apt-get update
   sudo apt-get install -y libgtk-3-0t64 libxkbcommon-x11-0 \
     libwayland-client0 libx11-6 libxcursor1 libxi6 libxrandr2 \
     libxcb-render0 libxcb-shape0 libxcb-xfixes0
   ```

   On older Ubuntu/Debian releases use `libgtk-3-0` instead of
   `libgtk-3-0t64`. If your distribution uses different package names, install
   its GTK 3 runtime equivalent or build from source.

### Requirements

- Rust stable, version 1.95 or newer, installed with
  [rustup](https://rustup.rs).
- **Windows:** Visual Studio Build Tools with the **Desktop development with
  C++** workload.
- **Linux (Ubuntu/Debian):**

  ```sh
  sudo apt install -y build-essential pkg-config libclang-dev libgtk-3-dev \
    libx11-dev libxcursor-dev libxi-dev libxrandr-dev \
    libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
    libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libssl-dev
  ```

### Build and run

```sh
cargo build --release
cargo run --release -p jstream
```

Always use `--release`. Debug builds are dramatically slower when scanning
large files.

On Linux the executable is written to `target/release/jstream`. Pushing a `v*`
tag runs the Windows and Linux test/build matrix and publishes both
`jstream.exe` and `jstream-linux-x86_64.tar.gz` to the GitHub Release for that
tag through `.github/workflows/ci.yml`.

### Windows executable icon

The Windows icon is compiled into `jstream.exe` as a Win32 resource, so it
travels with the executable even when you copy only that file to another
machine. Explorer, the taskbar, Alt+Tab, and Task Manager all read the same
embedded icon.

`app/build.rs` embeds `assets/jstream-icon.ico` through the `winres` build
dependency and also sets the product name, company, description, original file
name, and version fields that Windows shows in file properties. The runtime
window icon is loaded from the embedded `assets/jstream-icon.png`.

The `.ico` is a multi-resolution icon generated from the PNG with Pillow:

```sh
python -c "from PIL import Image; Image.open('assets/jstream-icon.png').convert('RGBA').save('assets/jstream-icon.ico', format='ICO', sizes=[(16,16),(24,24),(32,32),(48,48),(64,64),(128,128),(256,256)], bitmap_format='bmp')"
```

### Tests and checks

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all
```

The test suite covers the file source, chunk reader, scanner, sparse index,
indexer, record store, atomic editor, partial re-indexing after edits,
value/outline handling, memory manager, search (forward and backward), settings,
session, sidecar, NDJSON converter, version-feed parsing, and the app's
formatting, document, and save-lifecycle helpers.

---

## Project structure

```
core/    file access, scanner, sparse index, record store, editor, search,
         memory manager, settings, session, sidecar, NDJSON converter
app/     native UI, tabs, per-tab store worker, editor panel, search UI,
         settings, converter UI, session restore, update checker, resources
assets/  JStream logo, window icon (PNG), and Windows executable icon (ICO)
docs/    public documentation
versions/ release feed read by the automatic update check
.github/  Windows/Linux CI tests and tag-driven release packaging
```

The `core` crate has no UI dependency and can be built and tested on its own.

---

## Feature-to-library map

The table is intentionally **feature first**: each row starts with a capability
and then lists the libraries that make it work. It covers every direct
dependency and the notable transitive crates in the `eframe`/`egui` stack.

| Feature | Libraries used |
|---|---|
| Native window, input, and GPU-rendered UI | `eframe`, `egui`, `egui-winit`, `egui-wgpu`, `wgpu`, `winit` |
| Window handles and platform event-loop glue | `raw-window-handle`, `pollster`, `web-time` |
| Windows-specific window and file APIs | `windows-sys` |
| Widget layout, text, scrolling, and virtualization | `egui`, `ahash` (UI data structures) |
| Text shaping, font rasterization, and painting | `epaint`, `emath`, `ecolor`, `epaint_default_fonts`, `harfrust`, `skrifa`, `vello_cpu` |
| Accessibility and UI utility data structures | `accesskit`, `smallvec`, `bitflags`, `itertools`, `nohash-hasher`, `unicode-segmentation`, `bytemuck` |
| System font discovery | `egui_system_font_provider` |
| Native file and folder dialogs | `rfd` |
| Daily update check over HTTPS | `ureq`, `rustls` (through `ureq`'s TLS feature) |
| Clipboard copy and paste | `arboard` (through `egui`) |
| Logo and window-icon decoding | `image` |
| Windows executable icon, taskbar icon, and file-properties metadata | `winres` (build dependency), embedded `.ico` resource |
| Core engine: scanner, sparse index, cache, search, converter | `large-json-core` (workspace crate) |
| Parallel record verification for search | `rayon` |
| Fast byte scanning for search candidates | `memchr` |
| Settings, session, JSON validation, and edit validation | `serde`, `serde_json` |
| Atomic record replacement and temporary edit files | `std::fs`, `std::ffi`, `std::io` |
| File locking and cross-platform file access | `fs2`, `std::fs`, `windows-sys` |
| Background workers and message passing | `std::thread`, `std::sync::mpsc`, `std::sync::atomic` |
| Shared-state locking | `parking_lot` (transitive) |
| Logging hooks | `log` |
| Profiling hooks | `profiling` |
| Compile-time layout assertions | `static_assertions` |
| Build-time feature documentation | `document-features` |
| Byte-budget memory accounting | Custom code in `core/src/memory.rs` (no external library) |

---

## Limitations and notes

- JStream is a focused record editor, not a full code editor or formatter. It
  edits one complete top-level record at a time (up to 4 MiB), preserves the
  top-level container type, and leaves surrounding whitespace and formatting of
  all other bytes untouched.
- If the file changes externally or in another tab while an editor is open, the
  save is refused rather than overwriting the change; reload the tab to pick up
  the new contents.
- Top-level arrays and objects are indexed as records. Nested data is explored
  lazily through the tree.
- Very large records stay collapsed until you expand them; this is intentional.
- Search reads the file again while it runs. It is fast, but on a slow disk a
  search over tens of gigabytes still takes time.
- Windows and Linux are the supported platforms. Other platforms fail at
  compile time with a clear message.

---

## Contributing

Issues and pull requests are welcome. Before submitting, run:

```sh
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test --all
```

---

## Author

Developed by [imadGwi](https://github.com/imadGWI).

---

## License

MIT OR Apache-2.0. See [`LICENSE-MIT`](../LICENSE-MIT) and
[`LICENSE-APACHE`](../LICENSE-APACHE).
