# Changelog

All notable changes to JStream are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[semantic versioning](https://semver.org/).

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
