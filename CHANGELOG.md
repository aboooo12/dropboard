# Changelog

## 1.0.0 — 2026-12-15

First public release.

### Features

- Single shared board (`default`) with a free canvas: drag files, archives or text anywhere; drag empty space to pan, scroll to zoom. Opening the page centers existing content, and `⤢` centers everything.
- Per-item retention time (1 / 3 / 7 / 30 days, forever, or custom hours/days); expired items are removed automatically (database row + file) by a background purge every 60 seconds, or immediately via `POST /api/purge`.
- Text items: create and edit `.txt` cards in the page; they are downloadable and editable, with their own retention time.
- Multi-device sync via 5-second polling with `ETag` / `If-None-Match` (304 when unchanged); polling pauses in background tabs. The item list returns a 500-character preview (`truncated=true`); full text is available via `GET /api/items/{board}/{id}/text`.
- Uploads stream to a temporary file and are atomically renamed into place; interrupted uploads clean up after themselves. Downloads stream in 64 KB chunks with `Content-Length`.
- Configurable limits: `MAX_UPLOAD_MB` (default 100), `MAX_TEXT_KB` (default 1024), `RUST_LOG`; limits are enforced in the UI and server-side (413).
- Response headers: `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, `X-Frame-Options: DENY` (only if not already set by a reverse proxy), plus CSP on the index page.
- Graceful shutdown on SIGTERM / Ctrl-C (`docker stop` returns in well under a second).
- 7 unit tests.

### Notes

- Non-ASCII filenames are sent using RFC 5987 `filename*`; long names are truncated on a UTF-8 character boundary.
- Files are stored on disk as `<DATA_DIR>/files/<board>/<id>`; the original name lives only in the database. On startup the server tidies `files/`: it renames old-format `<id>_<name>` files to `<id>`, removes leftover `.tmp` files, and deletes orphan files (16-character lowercase hex names only) not present in the database.
- There are no accounts: anyone with the URL can read, add, edit and delete individual items. No endpoint can wipe the whole board.
- Data lives in `DATA_DIR` (`dropboard.db` + `files/`); backup = copy the whole `data/` directory.
