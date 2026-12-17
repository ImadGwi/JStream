# JStream version

Current release: **1.1.0** (2026-12-18)

The running application, the GitHub release, and the update feed must agree.

| Item | Location |
|---|---|
| Version compiled into the app | workspace `Cargo.toml` |
| Machine-readable update feed | [`versions/version.txt`](versions/version.txt) |
| Release notes | [`CHANGELOG.md`](CHANGELOG.md) |
| Feed format and publishing steps | [`versions/README.md`](versions/README.md) |

The automatic update check reads `versions/version.txt` once every 24 hours from:

```text
https://raw.githubusercontent.com/ImadGwi/JStream/main/versions/version.txt
```

Each line in that feed has the form:

```text
version=1.0.0,date=2026-12-12
version=1.1.0,date=2026-12-18
```

When the highest version in the feed is newer than the running build, JStream
shows an **Update available** banner that links to
https://github.com/ImadGwi/JStream. This file is the human-readable summary; the
application does not fetch it.
