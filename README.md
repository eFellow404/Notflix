# Notflix

A lightweight, single-binary TV show & movie player written in **Rust**, built for plain folders of personal, DRM-free video files—with an optional multi-user self-hosted server executable for streaming your media library across your devices.

[Features](#features) · [Quickstart](#quickstart) · [Keyboard Shortcuts](#keyboard-shortcuts-watch-view) · [Server Guide (`notflix-server`)](SERVER.md) · [Development](#development--testing)

---

## Two Executables, One Codebase

| Executable | Best For | Auth & Storage | Highlights |
| --- | --- | --- | --- |
| **`notflix`** | Personal local playback on your computer | Single-user, zero-login (`127.0.0.1:8080`) | Auto-opens browser, instant folder browser, automatic self-updates |
| **`notflix-server`** | Hosting on a Raspberry Pi or home server | Mandatory zero-knowledge post-quantum E2EE (`ML-KEM-1024 + X25519`), Argon2id split-KDF, `HttpOnly` cookies, invite passcode | Client-encrypted TV & Movie uploads (`NFV1`), in-browser WASM intro detection & `ffmpeg.wasm`, Shared/Private vaults — see **[SERVER.md](SERVER.md)** |

Both binaries embed the exact same web UI (`rust-embed`) and SQLite engine (`rusqlite`), so once signed in on `notflix-server`, the interface and player feel identical to local `notflix`.

---

## Features

### Smart Folder Library
- **Zero-Config Folder Scanning**: Point Notflix at any local folder (flat folders or nested `Season` / `Disc` / `Bonus` subfolders) via the built-in folder picker or by pasting a path.
- **Intelligent Episode Ordering**: Handles `S01E02`, `1x02`, `Season 1 Episode 2`, `Disc 1/title_t00.mkv`, `VTS_01_1.VOB`, 3-digit `101/201` codes via sibling consensus, natural numeric sorting (`ep2` before `ep10`), constant show-title number suppression (`24`, `The 100`), `Pilot` priority, and `Extras`/`Bonus` separation.
- **Persisted Doubly Linked List**: Maintains episode playback order in `EpisodeLinkedList` (`head`, `tail`, `current`, `prev`/`next` pointers) in SQLite for $O(1)$ Next/Previous navigation and drag-and-drop manual reordering.
- **Non-Destructive Rescans**: Pick up newly added or removed episodes anytime without losing watch progress, intro/outro markers, or manual ordering.
- **Cover Art, Thumbnails & Continue Watching**: Prefers local show artwork (`poster.jpg`, `folder.png`, `cover.webp`, etc.), automatically fetches cover art via TVMaze / iTunes Search into `<db_dir>/thumbs/posters/` (`NOTFLIX_POSTER_FETCH=0` to disable) with an `ffmpeg` frame fallback, caches episode thumbnails, and presents a clean poster-first homepage with a single **Continue Watching** strip.

### Cinema Playback & Hover Previews
- **Async HTTP 206 Video Streaming**: Powered by `tokio` + `axum` with 256 KiB chunked byte-range streaming, instant scrubbing, and silent disconnect handling.
- **Seek-Bar Hover Frame Previews**: Hovering over the progress bar displays a crisp preview frame box (instant hardware `<video>` `fastSeek` + cached server frames while a `240×135` sprite-sheet storyboard generates in the background for 60fps scrubbing).
- **Automatic Timeplace Saving**: Persists playback position periodically, on pause/seek/episode switch, and on tab close (`navigator.sendBeacon`), resuming right where you stopped.
- **Automatic Subtitles (`.srt` & `.vtt`)**: Discovers subtitle tracks alongside video files or inside `Subs/` / `Subtitles/` subfolders, converts `.srt` (UTF-8 & Latin-1) to WebVTT in pure Rust, and provides a fullscreen **CC** toggle (`C`).
- **On-the-Fly Audio Track Switching & Remuxing**: Uses `ffprobe` to detect browser-incompatible surround/media audio codecs (AC3, EAC3, DTS, TrueHD) and streams lossless video + stereo AAC audio via `ffmpeg` (`-c:v copy`) with a one-click **Fix Audio (Remux)** fallback.
- **Mobile-Friendly PWA & Offline Downloads**: Designed for phones and tablets (touch player overlay, double-tap ±10s seek, edge-to-edge player, installable PWA). Save individual episodes, movies, or full seasons inside Notflix for Offline Mode playback (with cached subtitles, Skip Intro, and automatic progress sync on reconnect), or download original files straight to your device (`?remux=1` optional).

### 100% Server-Side Intro & Outro Detection
- **4-Stage Automated Pipeline** (zero browser video scanning):
  1. **Embedded Chapters**: Pure-Rust MKV (EBML) and MP4 (`chpl`/`trak`) chapter parsing.
  2. **Acoustic + Chroma Fingerprinting**: `ffmpeg` 8 kHz / 0.5s 24-band spectral + 12-bin Pitch-Class Chroma matching with Cepstral Mean Normalization (CMN).
  3. **Visual Fallback**: Server-side `ffmpeg` `16×12` RGB24 frame matching when audio matching misses (e.g. silent title cards or dubbed tracks).
  4. **Precision Boundary Snapping**: ±1.5s silence-dip alignment plus `.srt`/`.vtt` dialogue-cue protection.
- **Per-Season Grouping & Background Auto-Scan**: Detects distinct theme songs per season in the background whenever TV shows are added, uploaded, or rescanned—powering fullscreen **Skip Intro** (`S`) and smart **Up Next** when closing credits begin.

### Zero-Setup Distribution & Multi-User Server
- **Single Standalone Binary**: Zero Python, Node, or external database installation required; `ffmpeg`/`ffprobe` are resolved from `PATH` or downloaded automatically in the background into `<db_dir>/bin` on first run.
- **Portable Watch-History Export / Import**: Back up and restore watch positions, watched flags, and intro/outro markers across machines and OSes via JSON.
- **Offline-Safe Auto-Updater (`notflix`)**: Checks Git fast-forwards or GitHub Releases on launch with WAL-safe SQLite backups, executable magic-byte checks, and automatic `.old` cleanup on Windows.
- **Multi-User Web Hosting (`notflix-server`)**: Host on a Raspberry Pi or home server with invite-passcode self-signup, per-user progress, and resumable chunked browser uploads for TV shows and movies—see **[SERVER.md](SERVER.md)**.

---

## Quickstart

### Prebuilt Binaries

Download precompiled executables for Linux (`x86_64` & `aarch64` server), macOS (Apple Silicon & Intel), and Windows from [GitHub Releases](https://github.com/eFellow404/Notflix/releases/latest).

### Build & Run from Source

Requires **Rust 1.80+** (`rustup` / `cargo`). No system SQLite or OpenSSL library installation is needed.

```bash
# Run local Notflix directly
cargo run --release --bin notflix
```

Or compile both binaries (`notflix` and `notflix-server`):

```bash
cargo build --release --bins
./target/release/notflix
```

Notflix opens **http://127.0.0.1:8080** automatically in your default browser.

### Multi-User Server Quickstart (`notflix-server`)

To host Notflix on a Raspberry Pi or home server so authorized users on your private server can sign in from any browser and stream your personal media library:

```bash
./target/release/notflix-server \
  --host 127.0.0.1 \
  --port 8080 \
  --media-root /mnt/shows \
  --trust-proxy
```

See **[SERVER.md](SERVER.md)** for Raspberry Pi setup, `systemd`, HTTPS over Tailscale on university/shared Wi-Fi, invite passcodes, and headless CLI user management.

### Local CLI Options (`notflix`)

| Flag | Default | Description |
| --- | --- | --- |
| `--host <HOST>` | `127.0.0.1` | HTTP bind address |
| `--port <PORT>` | `8080` | HTTP listen port |
| `--db <PATH>` | `~/.local/share/notflix/notflix.db` *(Unix)* / `%LOCALAPPDATA%\notflix\notflix.db` *(Windows)* | SQLite database path (or `NOTFLIX_DB_PATH`) |
| `--static-dir <DIR>` | *(embedded)* | Serve live `static/` files from disk (dev mode) |
| `--no-open` | `false` | Do not auto-open browser on launch (or `NOTFLIX_NO_OPEN=1`) |
| `--quiet` | `false` | Suppress HTTP access logs |
| `--no-auto-update` | `false` | Skip startup update check (or `NOTFLIX_AUTO_UPDATE=0`) |
| `--check-update` | `false` | Check remote update status, print result, and exit |
| `--update-timeout <SEC>` | `5` | Network timeout for update checks (seconds) |
| `--no-ffmpeg-download` | `false` | Skip background download of `ffmpeg`/`ffprobe` (or `NOTFLIX_AUTO_FFMPEG=0`) |

---

## Cross-Platform Builds

Notflix builds natively and is verified in CI across:

- **Linux**: `x86_64` (`notflix` & `notflix-server`) and `aarch64` / 64-bit Raspberry Pi (`notflix-server`)
- **macOS**: Apple Silicon `aarch64` and Intel `x86_64` (`notflix` & `notflix-server`)
- **Windows**: `x86_64-pc-windows-msvc` (`notflix.exe` & `notflix-server.exe`)

GitHub Actions (`.github/workflows/ci.yml` and `.github/workflows/release.yml`) runs formatting, Clippy, tests, and publishes a new GitHub Release on every push to `main` and on `v*` tags.

---

## Keyboard Shortcuts (Watch View)

| Key | Action |
| --- | --- |
| <kbd>Space</kbd> / <kbd>K</kbd> | Play / Pause |
| <kbd>←</kbd> / <kbd>→</kbd> | Seek backward / forward 10 seconds |
| <kbd>S</kbd> | Skip Intro (when active) |
| <kbd>C</kbd> | Cycle Subtitles / Off |
| <kbd>M</kbd> | Mute / Unmute |
| <kbd>N</kbd> | Next episode (`current.next`) |
| <kbd>P</kbd> | Previous episode (`current.prev`) |
| <kbd>F</kbd> | Toggle fullscreen (keeps Skip Intro & Up Next visible) |

---

## Development & Testing

```bash
# JavaScript ES-module syntax check
for f in static/app.js static/js/*.js; do node --input-type=module --check < "$f" || exit 1; done

# Formatting, lints, and full workspace test suite
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

See **[AGENTS.md](AGENTS.md)** for the full architecture map, REST API reference, and contributor invariants.

---

## Security Note

- **`notflix`** is a **local personal media player** bound to `127.0.0.1` by default without authentication. Never expose `notflix --host 0.0.0.0` directly on an untrusted network.
- **`notflix-server`** enforces **mandatory zero-knowledge hybrid post-quantum E2EE** (`ML-KEM-1024 + X25519`, Argon2id split-KDF, `NFV1` AES-256-GCM chunked blobs, strict zero-recovery policy), `HttpOnly; SameSite=Lax` session cookies, and IP login/signup rate limiting. Plaintext media endpoints are unmounted in E2EE mode. Always serve it over HTTPS (required for browser WebCrypto; e.g., Tailscale Serve/Funnel or a TLS reverse proxy with `--trust-proxy`); see **[SERVER.md](SERVER.md)**.

## Legal, Content & Attribution

- **Personal, DRM-Free Media Only**: Notflix is a general-purpose local media player and self-hosted library manager. It does not provide media content, rip discs, or circumvent DRM/copy protection. Users are solely responsible for ensuring they have the legal right to store, stream, and share any media files they add to Notflix under the copyright laws of their jurisdiction.
- **Metadata & Cover Art Attribution**: When online poster lookup is enabled (`NOTFLIX_POSTER_FETCH=0` to disable), TV show poster metadata is provided by the [TVMaze API](https://www.tvmaze.com/api) under [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/), and movie / fallback TV poster metadata is queried from the Apple iTunes Search API. All artwork remains the property of its respective copyright holders.

## License

MIT — see [LICENSE](LICENSE) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md) for open-source dependency notices.
