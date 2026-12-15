# Dropboard

A self-hosted **drop board**: open the URL and you get a blank canvas. Drag files, archives or text onto it and they stay on the board — every device opening the same URL sees the same board, with a click to download, rename or delete any card.

## Features

- **Just a board, no setup**: no boards or rooms to manage — one URL is one board.
- **Free canvas**: drop things wherever you like (the canvas has no bounds); drag empty space to pan, scroll to zoom.
- **Centers on open**: on load/refresh existing content is centered with room around it to drop new items; the `⤢` button centers everything (scales down to fit when there is a lot of content, never zooms in past 1x).
- **Per-item retention**: when dropping an item you pick `1 / 3 / 7 / 30 days`, `forever`, or a custom number of hours/days; change it later from the card's `⏱` menu. Expired items are deleted automatically (file + database row).
- **Text as files**: `📝 Text` opens a text document; saving turns it into a `.txt` card with its own retention, downloadable and editable.
- **Multi-device sync**: the same URL on phone/desktop shows the same board (5-second polling; next to no traffic when nothing changed; pauses while the tab is hidden).
- **Adjustable limits**: single file defaults to 100 MB, single text item to 1 MB; oversized items are rejected in the UI and on the server.
- **No accounts**: anyone with the URL gets in, and anyone can add, edit or delete individual items (by design). The board itself cannot be wiped through the API.
- **Single binary**: Rust + axum with the frontend embedded; scratch image is ~3.5 MB.

## Quick start

```bash
# The container runs as UID 65534, so prepare the data directory first
mkdir -p data && sudo chown -R 65534:65534 data
# The compose file joins a Docker network called homelab (shared with a
# reverse proxy); create it once if it does not exist yet
docker network create homelab 2>/dev/null || true
# Requires Docker with BuildKit (default since Docker 23)
docker compose up -d --build
```

Open `http://127.0.0.1:8080`.

## Configuration

| Variable | Default | Description |
|---|---|---|
| `DATA_DIR` | `/data` | Data directory: SQLite database and uploaded files |
| `PORT` | `8080` | Listen port |
| `MAX_UPLOAD_MB` | `100` | Max size per file (MB) |
| `MAX_TEXT_KB` | `1024` | Max size per text item (KB) |
| `RUST_LOG` | `info` | Log level |

Everything lives in `DATA_DIR`: `dropboard.db` (SQLite) + `files/`. Backup = copy the whole `data/` directory.

## Build

```bash
cargo test                           # unit tests
cargo build --release                # native
docker build -t dropboard:latest .   # container
```

## License

MIT
