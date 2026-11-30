# Metadata enrichment uses TMDB v3 and Windows Credential Manager

Local NFO/artwork and filename parsing are authoritative. Online enrichment is
opt-in and uses one TMDB v3 key per user, stored in Windows Credential Manager
rather than `settings.json`, because corrupt-settings backups and logs must
never contain a provider secret. A missing key or provider outage leaves the
library local-only.

**Status:** accepted

## Implementation status

The TMDB v3 adapter (`enrichment_prod` + `enrichment_service`) is merged but not
host-wired: the shell ignores `LibraryWorkerEvent::ItemEnriched`, so no online
metadata is applied from the library UI yet.

**Consequences:**
- Add one blocking HTTP client (ureq + rustls) behind a worker, with timeouts,
  rate limiting, retry/backoff and response-size caps.
- Store only booleans/flags in settings; key CRUD uses the Credential Manager.
- TMDB IDs take precedence over fuzzy matching; ambiguous matches surface as
  “needs match” instead of silently choosing a title.
- Artwork is cached under `%APPDATA%\nova-player\artwork` with ETag/size limits;
  only TMDB configuration base URLs are fetched (no arbitrary NFO URLs).
