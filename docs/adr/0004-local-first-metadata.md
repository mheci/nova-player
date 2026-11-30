# Library metadata is local-first with optional user keys

A metadata-rich library needs movie/TV data and artwork, but shipping a shared
TMDB/TVDB key in a desktop binary exposes the key and may violate provider
terms. Nova will read local NFO/artwork and embedded tags first, then enrich
from TMDB/TVDB only when the user supplies their own key in Settings.

**Status:** accepted

## Implementation status

Local NFO/artwork and filename metadata are indexed and browsable. The optional
TMDB adapter and key handling are merged in standalone modules but are not
host-wired, so online enrichment is not yet reachable from the app.

**Consequences:**
- The library works offline and without an account; online enrichment is
  opt-in.
- API keys must be stored securely and never written to logs or crash reports.
- Matching must handle missing metadata, ambiguous titles and manual overrides.
- Provider outages never block local playback or browsing.
