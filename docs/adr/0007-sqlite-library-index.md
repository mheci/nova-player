# The library index lives in SQLite

A metadata-rich library needs joins, search, incremental scans, moves and watch
state. A JSON file would force whole-file rewrites and in-memory filtering, and
the existing settings file is already reserved for preferences. The index will
use bundled SQLite at `%APPDATA%\nova-player\library.sqlite3`, with a
single-owner database worker and WAL concurrency.

**Status:** accepted

## Implementation status

The SQLite index and single-owner worker are wired into the GPUI shell at
`%APPDATA%\nova-player\library.sqlite3`. Portable data mode resolves alternate
paths but is not consumed by the app, so the database does not move into the
portable `data/` root.

**Consequences:**
- `rusqlite` with `bundled` increases the binary size but removes a system
  SQLite dependency.
- Schema migrations use `PRAGMA user_version` and transactional embedded SQL.
- Playback and scanning never run SQL on the UI/playback thread; they send
  coalesced updates to the database worker.
- Watch state and manual matches survive moves; missing files are marked, not
  deleted, after an incomplete scan.
- Provider keys stay in Credential Manager, never in the database.
