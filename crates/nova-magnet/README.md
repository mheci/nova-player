# nova-magnet

Magnet playback for the Rust engine. Resolves metadata through a local rqbit
HTTP API (`POST /torrents`), requires the caller to pick a file, then streams
that file into a `nova-source` `GrowingFileSource`. `nova-media` demuxes and
decodes the growing file and `nova-media-playback` provides audio/video handles;
seeks go through the same demuxer and wait for bytes that have not arrived yet.

The caller owns the rqbit process and passes its loopback API port. Tests use a
mock backend and a local growing-file writer; no network or real swarm is
needed. Magnets, trackers, and URLs are redacted from logs.
