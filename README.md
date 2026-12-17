<p align="center">
  <img src="assets/jstream-logo.png" alt="JStream logo" width="440">
</p>

<h1 align="center">JStream</h1>

<p align="center">
  <strong>A native desktop viewer for very large JSON files.</strong><br>
  Open multi-gigabyte JSON instantly, explore it smoothly, and never load the
  whole file into memory.
</p>

<p align="center">
  <a href="https://github.com/ImadGwi/JStream/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/ImadGwi/JStream?display_name=tag&sort=semver"></a>
  <a href="https://github.com/ImadGwi/JStream/actions"><img alt="Build status" src="https://img.shields.io/github/actions/workflow/status/ImadGwi/JStream/ci.yml?branch=main"></a>
  <a href="LICENSE-MIT"><img alt="License" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Windows%20%7C%20Linux-lightgrey">
  <img alt="Rust" src="https://img.shields.io/badge/rust-1.95%2B-orange">
</p>

---

JStream is a Windows and Linux desktop application for reading JSON files that
are far too large for a normal editor: 1 GB, 10 GB, 50 GB, or more. It uses
positional 64-bit file reads, a tolerant streaming scanner, a sparse index, and
a virtualized native UI. Indexing, record loading, search, conversion, atomic
record editing, and sidecar writes all happen on background threads, so the
window stays responsive.

There is no web view, no browser runtime, and no Electron bundle. JStream is
written in Rust with `eframe`/`egui`, renders on the GPU, and needs only a single
`jstream.exe` on Windows. The application icon and version metadata are embedded
in that executable, so it keeps its Explorer, taskbar, Alt+Tab, and Task Manager
icon when copied to another machine.

> **Version 1.1.0** — record editing with partial index rebuilds, a visible app
> version, and Linux release packages. See [`version.md`](version.md) for the
> version summary and [`CHANGELOG.md`](CHANGELOG.md) for the full release notes.

## Why JStream

Most JSON viewers parse the entire document before showing anything. That is
fine for a few megabytes and impractical for a few gigabytes. JStream treats the
file as a stream of bytes on disk:

- It scans with a small state machine and records where each top-level record
  starts and ends.
- It keeps a **sparse index** — one checkpoint every 1,024 records by default —
  instead of an offset for every record.
- It reads only the records visible on screen, plus a small prefetch window,
  into a byte-budgeted cache.
- It runs index building, record loading, search, NDJSON conversion, settings,
  session, and sidecar writes off the UI thread.
- It never memory-maps the file and never loads the whole document.

The result is a viewer that starts in milliseconds, uses a bounded amount of RAM,
and stays smooth on files that would exhaust a conventional editor.

## Quick start

### Windows

1. Open the [latest release](https://github.com/ImadGwi/JStream/releases/latest).
2. Download `jstream.exe`.
3. Run it. No installer and no runtime are required.

The executable is self-contained. You can copy `jstream.exe` anywhere and it
still runs, with its embedded icon and file-properties metadata intact.

### Linux

1. Open the [latest release](https://github.com/ImadGwi/JStream/releases/latest).
2. Download `jstream-linux-x86_64.tar.gz` (built on Ubuntu 24.04 x86_64).
3. Extract it, make the binary executable, and run it:

   ```sh
   tar -xzf jstream-linux-x86_64.tar.gz
   chmod +x jstream
   ./jstream
   ```

4. The release binary needs GTK 3 and the usual X11/Wayland client libraries. On
   Ubuntu 24.04 or newer:

   ```sh
   sudo apt-get update
   sudo apt-get install -y libgtk-3-0t64 libxkbcommon-x11-0 \
     libwayland-client0 libx11-6 libxcursor1 libxi6 libxrandr2 \
     libxcb-render0 libxcb-shape0 libxcb-xfixes0
   ```

   Older Ubuntu/Debian releases use `libgtk-3-0` instead of `libgtk-3-0t64`.
   Other distributions can install their GTK 3 runtime equivalent, or build
   from source with the instructions in [Build from source](#build-from-source).
   GitHub Actions builds and uploads both the Windows and Linux packages for
   every `v*` version tag.

### Open a file

Use any of these:

- type or paste a path into the **File** box and press **Enter** or **Open**;
- click **Browse…** for the native system file picker;
- drag a JSON file from Explorer or your Linux file manager and drop it on the
  window;
- choose a file from the **Recent** menu.

## Features

### Opening files and recent files

- **Native file picker** on Windows and Linux, plus a typed path box.
- **Drag and drop** from the desktop or a file manager.
- **Recent files** menu with up to 20 entries, most recent first, deduplicated
  and saved between runs. Missing entries show a clear error instead of
  crashing. **Clear recent** empties the list.

### Tabs

Every opened file gets its own tab. A tab shows `*` while its index is still
being built. Switching tabs preserves:

- the sparse index;
- the selected record;
- the scroll position;
- a snapshot of the visible records;
- and the expansion state of the inline tree.

Inactive tabs release their record cache, so several giant files can stay open
without multiplying memory use. Returning to a tab restores its position and
reloads only what it needs. Close a tab with **×** or **Close tab**.

### Virtualized record list

The main list draws only the rows that fit on screen, whether the file has ten
thousand records or ten billion. Each row shows:

- the record number;
- the size in one human-readable unit (B, KB, MB, GB, or TB);
- the value type;
- for containers, the number of array items or object attributes;
- and a short preview of scalar content.

The list is flattened only for records you expand, so opening one giant record
does not walk every other record.

### Inline collapsible tree

Container records have an expand arrow directly in the table. Click it to open
the record in place. Nested containers can be expanded or collapsed row by row.
Arrays report **items** and objects report **attributes**, so the shape of a
record is visible without opening the detail panel. A `+` after a count means the
outline was truncated for display.

### Detail panel

Selecting a record opens it on the right. The panel shows:

- the record number and size;
- whether the record is complete or truncated;
- the value type and a preview;
- a lazily loaded, collapsible tree of children;
- the breadcrumb path, for example `$[1204].user.address.city`.

Children load on demand, so a record with a huge nested object does not read the
whole object at once. The **Details** button shows or hides the panel; when
hidden, the record list uses the full window width.

### Editing a record

JStream can edit one complete top-level record at a time without loading the
rest of the file into memory:

1. Select a record and click **Edit** in the detail panel. The record's exact
   JSON text opens in a selectable, scrollable editor.
2. Edit the text and click **Confirm save**. Invalid JSON is rejected in the
   editor so you can fix it. For an array-root file the text must be one JSON
   value; for an object-root file it must stay one `"key": value` member; a
   scalar-root file stays a single scalar. Records up to 4 MiB can be edited.
3. Saving streams the unchanged bytes before and after the record into a
   temporary file beside the original, writes the new record, syncs it, and
   atomically replaces the original file. Progress is shown and a save can be
   cancelled; the original file is untouched until the replace step.

Before replacing the file, JStream checks that it has not changed on disk since
the editor opened, so an external change is never silently overwritten.
Selection is locked while the editor is open, and saving is offered only after
indexing has finished.

After a successful save, the sparse index keeps every checkpoint before the
edited record and drops the ones from the nearest checkpoint at or before it.
Re-indexing then resumes from that checkpoint and scans only the changed suffix,
not records 1 through N-1. With the default 1,024-record interval, at most 1,023
records before the edited record are rescanned along with the suffix. The editor
then reloads the selected record at its new offset.

### Copy anything

Every object and array row has a **Copy** button in both the table and the detail
tree. It copies that value exactly as JSON, including all nested objects and
arrays. **Copy value** copies the selected record and **Copy path** copies the
JSON-style breadcrumb.

A value above the 32 MiB copy limit is reported instead of being copied
partially, so a clipboard operation never silently loses data.

### Search: next and previous

The search bar searches the open file without loading it all. Enter a value in
**Find**, optionally an attribute name in **Key**, then:

- **Find next** or **Enter** moves forward to the next match;
- **Find previous** or **Shift+Enter** moves backward to the nearest earlier
  match.

Search options:

| Option | Effect |
|---|---|
| **Case** | Match case exactly. |
| **Whole** | Match the whole value, not a substring. |
| **Keys** | Search attribute names only. |
| **Values** | Search values only. |

With both **Keys** and **Values** off, JStream searches keys and values. If a key
is supplied, the value must belong to that attribute.

Search is parallel. Candidate records are verified by a configurable number of
worker threads — 2 by default, up to 64. Results are returned in file order, so
**Find next** always moves forward and **Find previous** always moves backward,
even when several matches are found at once. A running search shows progress and
can be cancelled; starting a new search cancels the old one.

### Go to a record

Enter a record number in **Go to record** and press **Enter** or **Go**. JStream
jumps to the nearest index checkpoint and scans forward, so jumping to record
10,000,000 does not read the whole file.

### Status and progress

The status bar reports:

- indexing progress as a percentage, with records found, throughput, and an
  estimated time remaining;
- search progress while a search runs;
- conversion progress while NDJSON conversion runs;
- memory used versus the current budget;
- the number of records that did not look like valid JSON;
- the current file path, or how many records are snapshotted for an inactive tab;
- the running JStream version at the bottom right (`JStream v1.1.0`).

The running version is also shown as **JStream version** in **Settings**.

### Memory settings

All limits are byte-based and can be changed in **Settings**:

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

Settings are clamped to safe ranges. A hand-edited settings file cannot make the
app allocate an absurd amount of memory or start thousands of threads.

### Large records

Records larger than the large-record threshold are collapsed by default. The row
shows the type and size, and the detail panel loads children on demand instead of
materialising the whole value. One giant record cannot freeze the interface or
exhaust the cache.

### Truncated and invalid data

JStream is deliberately tolerant. The scanner does not validate JSON while it
indexes, so a truncated record, a bad escape, or a malformed line does not stop
the rest of the file from being navigable. Such records are marked **broken** or
**incomplete**, shown with a warning, and displayed as raw text where possible.

### NDJSON / JSONL conversion

JStream converts newline-delimited JSON (NDJSON/JSONL, one JSON value per line)
into a standard JSON array file, which can then be opened normally.

Open **Convert NDJSON**, choose an input with **Browse…**, and leave the output
empty to write beside the input with the same name and a `.json` extension. If
that file exists, JStream adds `-1`, `-2`, and so on instead of overwriting it.
You can also choose another output path or a fallback folder.

Invalid lines can be:

- **kept as strings** (default, no data lost);
- **skipped** and counted;
- or treated as an error that stops the conversion.

The input is never modified. Cancelling removes the partial output file. The
converter checks free disk space before starting and reports progress while it
runs.

### Sessions and file-change detection

With **Remember open tabs** on, JStream saves the open files, the active tab, and
each tab's cursor position, and restores them on the next start.

If a file changes on disk while it is open, the tab shows a warning with
**Reload** and **Dismiss**. Sparse indexes are cached in sidecars keyed by path,
size, and modification time, so an unchanged file reopens without re-indexing. A
stale or corrupt sidecar is discarded automatically.

### Native desktop integration

- Native file and folder pickers on Windows and Linux through `rfd`.
- Native window, keyboard, mouse, and clipboard integration through
  `eframe`/`egui`.
- A GPU-rendered UI with no browser engine or web server.
- The icon is embedded in `jstream.exe` and also used as the window icon.
- Windows file properties show the product name, description, company, original
  file name, and version.

### Automatic update check

JStream checks for a new release at most once every 24 hours. The check runs on a
background thread and never blocks the UI. It reads this plain-text feed:

```text
https://raw.githubusercontent.com/ImadGwi/JStream/main/versions/version.txt
```

The feed contains one release per line:

```text
version=1.0.0,date=2026-12-12
version=1.1.0,date=2026-12-18
```

Blank lines and `#` comments are ignored. The app reads every line, selects the
highest version, and compares it with its own compiled version. If the feed has
a newer version, JStream shows an **Update available** banner with a **Get update
on GitHub** button that goes to https://github.com/ImadGwi/JStream and a
**Later** button to dismiss the notice.

If the machine is offline, the feed is unreachable, or the response is invalid,
the check fails silently and is retried on the next launch after the daily
interval. The last check time is stored in `settings.json`. The request sends no
personal data and the app never downloads or installs anything automatically.
Release maintainers can follow [versions/README.md](versions/README.md) when
publishing. The feed URL assumes the `main` branch; if the branch is renamed,
update `VERSIONS_URL` in `app/src/update.rs`.

## Supported formats

| Format | Behavior |
|---|---|
| JSON with a top-level array | Each array element is one record. |
| JSON with a top-level object | Each top-level key/value pair is one record. |
| A single scalar JSON value | The whole file is one record. |
| NDJSON / JSONL | Convert to a JSON array first, then open normally. |
| Truncated or partly invalid JSON | Indexing continues; bad records are flagged. |

JStream only rewrites the source file when you explicitly use **Edit** and
**Confirm save**. Compact and pretty-printed JSON are both supported.

## Keyboard shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+F` | Focus the search box. |
| `Enter` in search | Find next. |
| `Shift+Enter` in search | Find previous. |
| `Enter` in the File box | Open the path. |
| `Enter` in Go to record | Jump to that record. |

## How it works

1. **Positional file access.** `FileSource` exposes `read_exact_at(offset, len)`
   over a 64-bit offset. Files are never memory-mapped. On Windows the file is
   opened with full sharing so other programs can still read or write it.
2. **Tolerant scanner.** A streaming state machine walks the bytes, tracks
   strings and escapes across chunk boundaries, and emits record spans. It
   understands array roots, object roots, and scalar roots, and marks the final
   record incomplete if the file ends early.
3. **Sparse index.** Checkpoints are stored every N records and delta-encoded.
   To locate a record, JStream jumps to the nearest checkpoint and scans forward.
   The index is small enough to keep in memory and is also written to a sidecar
   for fast reopening.
4. **Record store.** Each active tab has a worker thread that owns every record
   read. The UI asks for summaries, outlines, and values through channels; the
   worker parses lazily and keeps results in a byte-budgeted LRU cache. Visible
   records are pinned so scrolling cannot evict what is on screen.
5. **Search.** A streaming job scans raw bytes for candidates, then verifies
   records in bounded parallel slices with `rayon`. Slices are checked in file
   order, so forward and backward searches both return the nearest hit. Records
   larger than the in-memory limit are matched on streamed raw bytes.
6. **Memory manager.** A global budget is divided across active and inactive
   tabs. When the budget is exceeded, the largest inactive tab releases its cache
   first.
7. **Background work.** Indexing, record loading, search, conversion, sidecar
   writes, and the update check all run off the UI thread. The UI repaints only
   while something is in progress.
8. **Editing.** Validation uses strict streaming JSON deserialization (checking
   one object member without merging duplicate keys). The file rewrite copies
   the prefix and suffix in bounded chunks into a temporary file in the same
   folder, syncs it, re-checks the original's identity, and renames it over the
   original. The sparse index is rewound to the nearest checkpoint at or before
   the edited record, so only that record's checkpoint block and the following
   records are scanned again.
9. **Update check.** Once per day the app fetches the small plain-text release
   feed, parses every line, and compares the highest version with the compiled
   version. The request is bounded by a timeout and failures are silent.

## Files JStream writes

Settings, the saved session, and sparse-index sidecars live in the per-user
application data directory:

- **Windows:** `%APPDATA%\JStream\`
- **Linux:** `$XDG_DATA_HOME/jstream/` or `~/.local/share/jstream/`

That directory contains:

- `settings.json` — user settings, the recent-files list, and the last update
  check time;
- the saved session file;
- cached sparse-index sidecars.

Converted NDJSON files are written beside the input by default. The app-data
directory is used only when an input has no directory component and no fallback
folder is configured.

A save writes a temporary `*.jstream-edit-*.tmp` file in the source file's
folder and removes it if the save fails or is cancelled. After a successful
save the original is replaced by that temporary file, the old cached sidecar is
removed, and the rebuilt index is cached under the new file identity.

The source JSON file is only modified by an explicit **Confirm save** in the
record editor.

## Build from source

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
git clone https://github.com/ImadGwi/JStream.git
cd JStream
cargo build --release
cargo run --release -p jstream
```

Always use `--release`. Debug builds are dramatically slower when scanning large
files.

The Linux executable is written to `target/release/jstream`. Pushing a `v*` tag
runs the test matrix on Windows and Linux, builds both release packages, and
publishes `jstream.exe` plus `jstream-linux-x86_64.tar.gz` to the GitHub
Release for that tag.

### Tests and checks

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all
```

The suite covers the file source, chunk reader, scanner, sparse index, indexer,
record store, value and outline handling, memory manager, search (forward and
backward), settings, session, sidecar, NDJSON converter, atomic record editor,
partial re-indexing after edits, update feed parsing, and the app's formatting,
document, and save-lifecycle helpers.

## Project structure

```text
core/      file access, scanner, sparse index, record store, editor, search,
           memory manager, settings, session, sidecar, NDJSON converter
app/       native UI, tabs, per-tab store worker, editor panel, search UI,
           settings, converter UI, session restore, update checker, resources
.github/   Windows/Linux CI tests and tag-driven release packaging
assets/    JStream logo, window icon (PNG), Windows executable icon (ICO)
docs/      full user guide and build documentation
versions/  release feed read by the automatic update check
```

The `core` crate has no UI dependency and can be built and tested on its own.
See [`docs/README.md`](docs/README.md) for the complete feature guide,
feature-to-library map, Windows icon-embedding details, and deeper build notes.

## Limitations

- JStream is a focused record editor, not a full code editor or formatter. It
  edits one complete top-level record at a time (up to 4 MiB), preserves the
  top-level container type, and leaves surrounding whitespace and formatting of
  all other bytes untouched.
- A save is refused if the file changed externally or in another tab; reload
  the tab to pick up the new contents.
- Top-level arrays and objects are indexed as records. Nested data is explored
  lazily through the tree.
- Very large records stay collapsed until expanded; this is intentional.
- Search reads the file again while it runs. It is fast, but on a slow disk a
  search over tens of gigabytes still takes time.
- Windows and Linux are supported. Other platforms fail at compile time with a
  clear message.
- An object or array larger than 32 MiB is not copied to the clipboard; the app
  reports the limit instead of copying partial JSON.

## Contributing

Issues and pull requests are welcome. Before submitting, run:

```sh
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test --all
```

Please keep the core engine free of UI dependencies and add a test for every
new behavior.

## Author

Developed by [imadGwi](https://github.com/imadGWI).

## License

MIT OR Apache-2.0. See [`LICENSE-MIT`](LICENSE-MIT) and
[`LICENSE-APACHE`](LICENSE-APACHE).
