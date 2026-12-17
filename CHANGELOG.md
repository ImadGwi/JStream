# Changelog

All notable changes to JStream are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[semantic versioning](https://semver.org/).

## [1.1.0] - 2026-12-18

### Added

- In-panel record editing: **Edit** opens the selected record's exact JSON text
  in a selectable text area, with validation, **Confirm save**, **Cancel**, and
  a cancellable background save with progress. Records up to 4 MiB can be
  edited; array-root, object-root, and scalar-root structure is preserved and
  invalid JSON is rejected before writing.
- Atomic, copy-on-write file replacement: unchanged prefix and suffix bytes are
  streamed to a temporary file in the same folder, synced, re-checked against
  the file identity, and renamed over the original, so a failed or cancelled
  save leaves the original untouched and external changes are never overwritten.
- Partial sparse-index rebuild after an edit. The index keeps every checkpoint
  before the edited record, rewinds to the nearest checkpoint at or before it,
  and re-indexes only that checkpoint block and the following suffix. Record
  caches, spans, and sidecars are refreshed for the new file identity.
- App version shown at the bottom right of the status bar and as **JStream
  version** in **Settings**.
- Linux release packaging: a `v*` tag runs the Windows and Linux test/build
  matrix in GitHub Actions and publishes `jstream.exe` plus
  `jstream-linux-x86_64.tar.gz` and `SHA256SUMS.txt` to the GitHub Release.
- Linux installation instructions for the prebuilt archive in the README and
  full documentation.

### Changed

- Scanner resume now preserves scalar-root record spans, allowing a scalar
  record to be re-indexed correctly after editing.
- Documentation and release notes describe the edit workflow, index rewind
  behavior, version display, and Linux packages.

## [1.0.0] - 2026-12-12

The first public release.

### Added

- Native Windows and Linux desktop application built with Rust, `eframe`, and
  `egui` — no web view and no Electron runtime.
- Instant opening and background indexing for JSON files from 1 GB to 50 GB and
  beyond, using positional 64-bit reads and no memory mapping.
- Tolerant streaming scanner for top-level arrays, top-level objects, scalar
  roots, truncated files, and partially invalid JSON.
- Sparse index with 1,024-record checkpoints, delta encoding, and sidecar
  caching keyed by path, size, and modification time.
- Virtualized record list showing record number, size in one unit, value type,
  item or attribute counts, and scalar previews.
- Inline collapsible table tree and a lazy detail tree with breadcrumbs and
  per-container counts.
- Per-object **Copy** buttons that copy complete JSON, including all nested
  objects and arrays, with a 32 MiB safety limit.
- Forward and backward search with **Find next** and **Find previous**, key and
  value filters, case and whole-value options, parallel verification, progress,
  and cancellation.
- Go to record, with checkpoint-based seeking.
- Tabs that preserve the index, selection, scroll position, visible-record
  snapshot, and expansion state while inactive tabs release their caches.
- Recent-files menu with up to 20 deduplicated entries.
- Native file and folder pickers, drag and drop, and clipboard integration.
- Byte-budgeted memory manager shared across tabs and a full settings panel with
  safe clamping.
- Session restore, file-change detection, and reload or dismiss actions.
- NDJSON/JSONL to JSON conversion with overwrite avoidance, invalid-line
  policies, free-space checking, progress, and cancellation.
- Embedded Windows executable icon and file-properties metadata, including
  product name, description, company, original file name, and version.
- Automatic daily update check against `versions/version.txt`, with a background
  request and an in-app banner linking to the GitHub repository.
- Public documentation, feature-to-library map, tests for every module, and
  MIT OR Apache-2.0 licensing.

[1.0.0]: https://github.com/ImadGwi/JStream/releases/tag/v1.0.0
[1.1.0]: https://github.com/ImadGwi/JStream/releases/tag/v1.1.0
