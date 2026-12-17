# Release feed

`version.txt` is the machine-readable release feed used by JStream's automatic
update check. The app requests it once every 24 hours from:

```text
https://raw.githubusercontent.com/ImadGwi/JStream/main/versions/version.txt
```

Each release is one line:

```text
version=1.0.0,date=2026-12-12
```

Rules:

- Keep one line per release.
- `version` must be `major.minor.patch`.
- `date` is the release date in `YYYY-MM-DD`.
- Blank lines and lines beginning with `#` are ignored.
- Order does not matter; the app selects the highest version number.
- When the highest version is greater than the running build, JStream shows an
  **Update available** banner with a button that opens
  https://github.com/ImadGwi/JStream.

To publish a release:

1. Bump `version` in the workspace `Cargo.toml` and update `CHANGELOG.md`,
   `version.md`, and `README.md`.
2. Add a new `version=...,date=...` line to `versions/version.txt`.
3. Commit and push the changes.
4. Create and push a `v*` tag (for example `v1.1.0`). The GitHub Actions
   workflow tests both platforms, builds the release binaries, and publishes
   `jstream.exe`, `jstream-linux-x86_64.tar.gz`, and `SHA256SUMS.txt` to the
   GitHub Release for that tag.

The check is silent when the machine is offline or the feed is unavailable. A
failed check is retried on the next launch after the daily interval.
