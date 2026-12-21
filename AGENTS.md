# Notflix — Agent Guide & Technical Reference

Authoritative reference for AI agents and contributors working on **Notflix** — a lightweight Rust TV show & movie player (`notflix`) and dedicated multi-user web server (`notflix-server`).

---

## 1. Architecture & Tech Stack

- **Language & MSRV**: Rust 2021 edition, **MSRV 1.80** (`Cargo.toml`). Avoid post-1.80 std APIs (e.g., `Option::is_none_or`). **Zero `unsafe` code** across `src/` and `crates/`.
- **Workspace Layout**: Root crate (`notflix` & `notflix-server`) + `crates/notflix-core` (pure-Rust, zero-OS-I/O media intelligence, chapters, audio codec inspection, subtitles, intro/outro FFT/Chroma/visual engine, poster matching) + `crates/notflix-wasm` (post-quantum E2EE crypto + media intelligence `wasm-bindgen` bindings, built via `scripts/build-wasm.sh` into `static/wasm/`).
- **Backend**: `axum 0.8` + `tokio` async HTTP server, bundled SQLite via `rusqlite` (WAL mode, no system SQLite needed), pure-Rust TLS client via `ureq` (`rustls` + `webpki-roots`), Argon2id (`argon2`) password/passcode hashing, `base64`, `fs4` disk-space checks.
- **Frontend**: Vanilla HTML/CSS/ES modules in `static/`, embedded directly into both release binaries via `rust-embed` (with `--static-dir ./static` override for live dev), including `static/wasm/notflix_wasm_bg.wasm` and embedded single-threaded `@ffmpeg/core@0.12.6` (`static/wasm/ffmpeg/ffmpeg-core.{js,wasm}`). Zero JS build step or npm dependencies.
- **Cross-Platform**: Builds natively and passes CI on **Linux** (`x86_64` & `aarch64` server), **macOS** (`aarch64` & `x86_64`), and **Windows** (`x86_64-pc-windows-msvc`).
- **Build Metadata**: `build.rs` embeds 7-char `NOTFLIX_BUILD_SHA` (from `GITHUB_SHA` or `git rev-parse --short=7 HEAD`, fallback `"dev"`) exposed as `notflix::BUILD_SHA`.

### Module Map

| Path | Responsibility |
| --- | --- |
| `build.rs` | Embeds `NOTFLIX_BUILD_SHA` at compile time |
| `src/lib.rs` | Crate exports (`VERSION`, `BUILD_SHA`, `open_browser`, `strip_windows_verbatim_prefix`) |
| `src/main.rs` | Local `notflix` CLI (`clap`), `.old` artifact cleanup, startup auto-update + seamless self-relaunch, shared `init_tracing`/`init_ffmpeg_manager` helpers, proactive background processor (`NOTFLIX_BACKGROUND_SCAN=0` to disable), auto-open browser, Axum bootstrap *(keep local parity)* |
| `crates/notflix-core/` | Pure-Rust, zero-OS-I/O shared crate: `chapters` (MKV/MP4 `Read + Seek` + `audio_codec.rs`), `intelligence` (`RelativeFileEntry`, `analyze_and_order_relative_paths`), `subtitles/{mod,matching,vtt}.rs` (SRT→VTT, tags, relative matching), `intro_detector` (`audio_core/{mod,fft}.rs`, `visual_core.rs`, `matching/{mod,primitives,pairwise,consensus,consensus_align,template}.rs`, `refine_core.rs`, `season_orchestrator.rs`), `poster_match/{mod,query,similarity,providers,tests}.rs` |
| `crates/notflix-wasm/` | `wasm-bindgen =0.2.100` crate (`src/{lib,crypto,media,tests}.rs`) exporting hybrid `ML-KEM-1024 + X25519` KEM, `HKDF-SHA-512`, `Argon2id` split-KDF, `zeroize`, and `notflix-core` media intelligence exports |
| `scripts/build-wasm.sh` | Builds `crates/notflix-wasm` for `wasm32-unknown-unknown` and outputs `static/wasm/notflix_wasm.{js,bg.wasm}` |
| `src/bin/notflix-server.rs` | Dedicated headless multi-user zero-knowledge E2EE `notflix-server` CLI (`--host`, `--port`, `--media-root`, `--db`, `--signup-passcode`, `--min-free-gb`, `--default-quota-gb`, `--trust-proxy`, plus `user list\|delete` & `passcode set\|disable` — no `user add`/`passwd`) |
| `src/util.rs` | Path canonicalization, Windows `\\?\` stripping, `~` expansion, timeout-safe subprocess runner, cross-platform `open_browser` |
| `src/error.rs` | `NotflixError` & HTTP JSON error mapping (`400`, `401`, `403`, `404`, `409`, `413`, `429`, `500`, `507`) |
| `src/intelligence/` | Recursive folder scanner & DVD-rip episode sorter (`mod.rs`, `patterns.rs`, `consensus.rs`) |
| `src/linked_list/` | Arena-backed `EpisodeLinkedList` doubly linked list (`mod.rs`, `node.rs`, `iter.rs`, `tests.rs` — `head`, `tail`, `current`, `prev`/`next`, `free_list` $O(1)$ reuse) |
| `src/storage/` | SQLite WAL persistence (`mod.rs`, `schema/{mod,ddl,mappers,linked_list_io}.rs`, `users/{mod,accounts,e2ee,sessions}.rs`, `uploads.rs`, `vault/{mod,uploads,items,keys_state}.rs`, `shows/{mod,sync}.rs`, `episodes/{mod,state}.rs`, `history.rs`): non-destructive `ALTER TABLE` migrations, multi-user accounts/sessions/passcodes, E2EE key bundles & opaque vault tables, `UserScope` per-user watch state & visibility filtering, lock-free rescanning, portable JSON export/import |
| `src/ffmpeg_bin/` | Managed `ffmpeg`/`ffprobe` resolution (`mod.rs`, `resolve.rs`, `download.rs`, `manager.rs`): `NOTFLIX_FFMPEG_PATH`/`NOTFLIX_FFPROBE_PATH` → `PATH` → `<db_dir>/bin`, background first-run downloader with ELF/Mach-O/PE magic-byte validation, atomic `.part` staging, and offline-safe status tracking |
| `src/media/` | Media delivery & inspection (`mod.rs`, `streaming.rs`, `probe.rs`, `artwork.rs`, `poster.rs`, `preview.rs`): HTTP 206 byte-range streaming (256 KiB chunks), `ffprobe` audio stream probing, on-the-fly `ffmpeg` fMP4 audio remuxing, local show posters + automatic TVMaze/iTunes online poster fetching (`<db_dir>/thumbs/posters/` cache + `ffmpeg` frame fallback), episode thumbnails, seek-bar hover frame previews & `240×135` storyboard sprites |
| `src/subtitles.rs` | `.srt`/`.vtt` discovery (same folder + `Subs/`/`Subtitles/` + nested stem folders), language/tag parsing, pure-Rust SRT→WebVTT conversion (UTF-8 & Latin-1) |
| `src/chapters/` | Pure-Rust MKV (EBML) and MP4 (`chpl`/`trak`) chapter parser + intro & outro classifiers (`mod.rs`, `mkv.rs`, `mp4.rs`) |
| `src/intro_detector/` | Server-side intro & outro fingerprinting (`mod.rs`, `pipeline/{mod,common,intros,outros}.rs`, `audio.rs`, `visual.rs`, `refine.rs`): per-season grouping, Radix-2 FFT 8 kHz / 0.5s 24-band spectral + 12-bin Chroma + CMN + windowed matching, keyframe-only (`-skip_frame nokey`) `ffmpeg` `16×12` RGB24 visual fallback, ±1.5s silence-dip & subtitle boundary snapping, consensus boundary refinement, `IntroTemplate` extrapolation, and reference-sampled outro matching |
| `src/updater/` | Dual-mode offline-safe updater (`mod.rs`, `backup.rs`, `git/{mod,repo}.rs`, `release/{mod,install}.rs`, `startup.rs`): Git fast-forward & GitHub Releases updaters, WAL-safe SQLite backups, magic-byte validation, atomic swap & `.old` cleanup |
| `src/server/` | Modular Axum router (`mod.rs`, `router.rs`, `http.rs`, `upload_common.rs`, `auth/{mod,handlers,admin}.rs`, `uploads/{mod,paths,handlers}.rs`, `vault/{mod,uploads,items,state_stream}.rs`, `shows/{mod,browse,navigation}.rs`, `intros/{mod,manager,worker}.rs`, `episodes/{mod,previews,streaming}.rs`, `assets.rs`, `system.rs`, `worker.rs`): mounts `/api/vault/*` and unmounts plaintext media routes when `e2ee_enabled` is `true` |
| `static/` | Embedded web UI, PWA & WASM (`index.html`, `css/{tokens,base,library,player,sidebar,modals,auth,mobile}.css`, `app.js`, `manifest.json`, `sw.js`, `icon.svg`, `wasm/{notflix_wasm.js,notflix_wasm_bg.wasm,ffmpeg/ffmpeg-core.{js,wasm}}`, flat `js/` domain modules + sub-modules for `provider{,-local,-e2ee,-offline}`, `types`, `auth*`, `upload{,-e2ee,-files,-transport,-ui}`, `vault*`, `crypto*`, `wasm-worker`, `ffmpeg-{worker,vfs}`, `container-probe`, `client-media*`, `client-remux`, `library*`, `offline{,-download,-export,-playback,-store}`, `sidebar*`, `seasons`, `player*`, `intro*`, `state`, `utils`, `updater`) |

---

## 2. Feature Architecture Summary

### A. Plain-Folder Library & Intelligent Ordering (`src/intelligence/`)
- Adds local folders via `/api/fs/browse` or `POST /api/shows`; supports flat folders and nested `Season` / `Disc` / `Bonus` layouts.
- Handles `S01E02`, `1x02`, `Season 1 Episode 2`, `Ep 02`, `Part 2`, MakeMKV (`Disc 1/title_t00.mkv`, `D1_T02`), `VTS_01_1.VOB`, 3-digit `SEE` codes via sibling consensus, arbitrary-length natural numeric sort, constant show-title number suppression (`24`, `The 100`), Roman numerals, `Pilot` priority, and `Extras`/`Bonus` separation.
- Non-destructive rescans (`POST /api/shows/{id}/rescan`) walk disk lock-free outside the DB lock and preserve progress, watched flags, manual ordering, and intro/outro markers.

### B. Persisted Doubly Linked List (`src/linked_list.rs`)
- Maintains episode sequences in `EpisodeLinkedList` (`head_id`, `tail_id`, `current_id`, `prev_id`, `next_id`) persisted in SQLite for $O(1)$ traversal (`next`/`prev`/`select`), drag-and-drop reordering, and smart-order reset.

### C. Streaming, Audio Tracks & On-the-Fly Remuxing (`src/media/{streaming,probe}.rs`)
- HTTP 206 byte-range streaming (`GET/HEAD /api/episodes/{id}/stream`) in 256 KiB chunks.
- `ffprobe` audio stream probing (`GET /api/episodes/{id}/tracks`) flags browser-incompatible DVD codecs (`AC3`, `EAC3`, `DTS`, `TrueHD`, `MLP`).
- On-the-fly fragmented-MP4 remuxing (`?remux=1&start=<sec>&audio=<idx>`) copies video (`-c:v copy`) and transcodes audio to stereo AAC (`-c:a aac -ac 2 -b:a 192k`) via `tokio::process::Command::kill_on_drop(true)`.

### D. Subtitles (`src/subtitles.rs`)
- Discovers `.srt`/`.vtt` beside video files, in `Subs/`/`Subtitles/`/`Sub/`/`CC/`, and nested `<sub_dir>/<video_stem>/` folders with English-first deterministic sorting and `(SDH)` / `(Forced)` / `(Commentary)` labels.
- Pure-Rust SRT→WebVTT conversion with UTF-8 BOM stripping and ISO-8859-1 fallback.

### E. 100% Server-Side Intro & Outro Detection (`src/intro_detector/`, `src/server/intros.rs`)
1. **Stage 1 — Chapters**: Pure-Rust MKV/MP4 chapter parsing (`Opening`, `Intro`, `OP`, `Theme Song`; `End Credits`, `Credits`, `Outro`, `ED`).
2. **Stage 2 — 8 kHz Spectral + Chroma Audio**: Single-threaded `ffmpeg` (`-threads 1`) 8 kHz mono PCM → pure-Rust Radix-2 Cooley-Tukey FFT (`512`/`1024`-pt Hann-windowed) 24-band spectral + 12-bin Chroma + CMN vectors (`0.5s` step), plus a `0.1s` RMS envelope; silent frames skip FFT via `i64` energy pre-check, and once a template is found, remaining episodes use a fast ±75s windowed audio scan around the median intro start before falling back to full scan.
3. **Stage 3 — Server Visual Fallback**: `ffmpeg` (`-threads 1 -skip_frame nokey`, with full-decode fallback if too few keyframes) `16×12` RGB24 (`8×6` Luma + `4×3` Cb/Cr) extraction when chapters + audio find no intro in a season (zero browser decoding).
4. **Stage 4 — Reference-Sampled Outros & Boundary Snapping**: Seasons with >6 episodes sample up to 5 reference episodes for `discover_outro_template` before scanning the rest (aborting early when no shared outro exists, and probing missing durations via `ffprobe`); ±1.5s silence-dip snapping (`snap_span_to_silence`, offset-aware for windowed scans) and `.srt`/`.vtt` dialogue-cue protection (`guard_span_with_subtitles`).
- **Per-Season Grouping & Incremental Persistence**: Episodes group by `season`; partial-chapter seasons continue scanning unmatched episodes and lone 1-episode seasons / remaining unmatched episodes match against discovered cross-season templates. `IntroJobManager` (1 concurrent show job, single `jobs` map with monotonic generation IDs, using all available CPU cores, precomputed chapter reuse) saves detected spans per-season via `detect_show_server_with_callbacks` so UI `pollIntroStatus` updates Skip Intro live, tracks `rescan_pending` for mid-scan additions, and waits for active `FfmpegManager` downloads before running FFmpeg stages. `rescan_show` clears `intro_scanned_at` whenever new episodes are added so they are automatically scanned.
- **Proactive Idle Background Processing (`src/server/worker.rs`)**: Both `notflix` and `notflix-server` run a background library sweep even with zero connected clients (`NOTFLIX_BACKGROUND_SCAN=0` to disable) that detects intros/outros on unscanned shows, fetches missing show posters (`NOTFLIX_POSTER_FETCH=0` to disable), and pre-generates missing episode thumbnails and `-threads 0` storyboard sprites across all CPU cores.

### F. Hover Scrub-Bar Previews & Storyboards (`src/media/preview.rs`, `static/js/player-{controls,preview}.js`)
- **3-Tier Instant Client Preview**:
  1. **Sprite Sheet (0ms)**: Percentage-positioned `240×135` tiled JPEG storyboard once ready (scales cleanly to responsive & fullscreen sizes with zero layout reads).
  2. **Hidden `<video>` `fastSeek` Queue**: Lazily attaches `/api/episodes/{id}/stream` (when not remuxing) with a non-canceling single-flight `fastSeek` queue so scrubbing responds immediately via browser hardware decoding before the sprite finishes, and detaches as soon as the sprite loads.
  3. **Non-Aborting Server Frame Queue**: `GET /api/episodes/{id}/preview?t=<sec>` extracts a `320px`-wide JPEG frame via `ffmpeg -noaccurate_seek -ss` (capped by `preview_semaphore` scaled to all CPU cores, backed by a 256-entry in-memory `PreviewFrameCache`).
- **Cached Storyboard Sprites & Throttled Thumbnails**: `GET /api/episodes/{id}/storyboard` returns cached metadata or triggers deduplicated background `240×135` sprite-sheet generation (up to 240 frames) in `<db_dir>/thumbs/sprites/` (`StoryboardManager`, 1 permit, `-threads 0` multi-core FFmpeg, `Uuid::new_v4()` `.part` staging, `-skip_frame nokey` with fallback), served via `GET /api/episodes/{id}/storyboard/image`; `GET /api/episodes/{id}/thumbnail` serves sidecars/cached JPEGs lock-free and caps cache-miss `ffmpeg -noaccurate_seek -threads 1` extractions via `thumbnail_semaphore` (sized to all CPU cores).
- **60fps Zero-Reflow Frontend**: `player-controls.js` caches `seekBar.getBoundingClientRect()`, measures `#seekHoverTip` via `ResizeObserver`, and `player-preview.js` short-circuits unchanged sprite tiles or LRU-cached fallback buckets (`frameCache`, max 60 object URLs).

### G. Playback UX, Mobile PWA, Offline Downloads & History (`src/media/{artwork,poster,streaming}.rs`, `static/js/offline.js`, `static/sw.js`)
- Silently auto-saves progress in the background (periodically, on pause/seek/switch, and via `navigator.sendBeacon`); supports keyboard shortcuts (`Space`/`K`, `←`/`→`, `S`, `C`, `M`, `N`, `P`, `F`), fullscreen `#playerStage` overlays, and mobile/touch cinema gestures (center touch play/±10s controls, double-tap left/right ±10s seek, iOS `webkitEnterFullscreen` fallback, bottom-sheet modals, 2/3-col touch poster grid with `⋯` actions).
- **Direct File Downloads & In-App Offline Mode**: `GET/HEAD /api/episodes/{id}/download` (`Range` HTTP 206 resume, clean RFC 6266/5987 `Content-Disposition: attachment`, optional `?remux=1`) and `GET /api/episodes/{id}/subtitles/{index}?download=1` download files directly (`offline-export.js` handles resilient chunked range downloads and plaintext/E2EE export); `offline.js` + `/sw.js` + `/manifest.json` stream episodes, movies, or full seasons with subtitles/posters into browser Cache Storage (`notflix-offline-media-v1`) + IndexedDB (`notflix-offline-v1`) with user-scoped isolation, offline `cryptoBundle` persistence (enabling password unlock of cached E2EE media with zero network), Service Worker `206` range playback from `/offline-media/<id>`, automatic Offline Mode on launch when unreachable, and background progress sync on reconnect.
- Discovers local show posters (`poster`/`folder`/`cover`/`show`/`fanart`/`backdrop`, always overriding cache), automatically fetches high-res cover art via multi-candidate TVMaze `/search/shows` + iTunes fuzzy/similar-title matching (Damerau-Levenshtein, diacritic/apostrophe/article/country/year scoring) into `<db_dir>/thumbs/posters/` with an `ffmpeg` frame fallback (`NOTFLIX_POSTER_FETCH=0` to disable), serves/generates episode thumbnails in `<db_dir>/thumbs/`, presents a simplified poster-first homepage with a single Continue Watching strip, exports/imports portable JSON watch history, and auto-opens the browser on launch in local `notflix`.

### H. Auto-Updater & First-Run `ffmpeg` (`src/updater/`, `src/ffmpeg_bin.rs`)
- `notflix` checks Git fast-forwards or GitHub Releases on startup (offline-safe, WAL-safe SQLite backups in `<db_dir>/backups/`, magic-byte checks, atomic swap + `.old` cleanup + seamless self-relaunch with `NOTFLIX_SKIP_AUTO_UPDATE=1`).
- `FfmpegManager` resolves `NOTFLIX_FFMPEG_PATH` / `NOTFLIX_FFPROBE_PATH` → `PATH` → `<db_dir>/bin` (`NOTFLIX_FFMPEG_DIR`), downloading missing platform binaries asynchronously in the background with magic-byte validation and `.part.` cleanup.

### I. Multi-User Zero-Knowledge E2EE Server (`notflix-server`) & Browser Uploads (`src/bin/notflix-server.rs`, `src/server/{auth,vault}.rs`, `src/storage/{users,vault}.rs`)
- Dedicated headless server executable with **mandatory hybrid post-quantum E2EE** (`ServerConfig::e2ee_enabled = true`; local `notflix` stays `false` and plaintext).
- **Cryptography (`crates/notflix-wasm`, `static/js/crypto.js`)**: Argon2id split-KDF derives separate `auth_secret` (sent to server for Argon2id verification) and `master_key` (never leaves browser). Per-user identity keypair combines `ML-KEM-1024 + X25519` (`HKDF-SHA-512`), encrypted at rest with `master_key` (`encrypted_private_key`, AAD `"notflix-privkey-v1"`). Media blobs use `NFV1` 1 MiB chunked AES-256-GCM (64B header, per-chunk nonce XOR, AAD `"NFV1" || blob_id || chunk_idx || is_final`); metadata/state use `notflix-meta-v1` and `notflix-state-v1` AADs; item keys are wrapped per recipient via hybrid KEM (`notflix-wrap-v1` / `notflix-itemkey-v1`). All binary API fields use unpadded base64url.
- **Strict Zero-Recovery Policy**: No recovery key, no admin password reset (`403`), no CLI `user add`/`user passwd`; signup passcode is burned if omitted/blank on first setup; forgotten password = permanent data loss. Server refuses startup if `has_legacy_plaintext_data()` is true.
- **Opaque Vault & Client-Side Media Pipeline**: Server stores only opaque ciphertext in `vault_items`, `vault_blobs`, `vault_item_keys`, `vault_user_state`, `vault_upload_sessions`, and `<media-root>/vault/`. Plaintext `/api/fs/browse`, `/api/library/*`, `/api/shows*`, `/api/episodes*`, `/api/uploads*` are **unmounted (`404`)** when `e2ee_enabled` is `true`. `notflix-server` skips native `ffmpeg` auto-download and background scanning; the frontend routes library/playback operations through a unified Media Provider layer (`provider.js` → `provider-local.js`, `provider-e2ee.js`, `provider-offline.js`) backed by canonical JSDoc types & normalizer factories (`types.js`), with `upload-ui.js` handling upload modal controls/pickers. All intro/outro detection, sorting, subtitle conversion, container chapter/codec probing (`container-probe.js`, handling tail MP4 `moov` and MKV EBML `SeekHead`), fuzzy poster search, thumbnails, storyboards, and audio remuxing run in the browser via `notflix-wasm` and embedded single-threaded `@ffmpeg/core@0.12.6` (`static/wasm/ffmpeg/`). `ffmpeg-worker.js` + `ffmpeg-vfs.js` mount zero-copy `BLOBFS` (`FileReaderSync`) and `RANGEFS` (aligned 1 MiB LRU sync-XHR range cache matching `NFV1` chunks) virtual filesystems for low-memory E2EE audio + visual intro/outro extraction and remuxing.
- **SW Streaming Decryption**: `static/sw.js` holds E2EE blob keys in RAM only (`SET_E2EE_KEY` / `REMOVE_E2EE_KEY` / `CLEAR_E2EE_KEYS`), recovers dropped keys after SW idle restarts via `REQUEST_E2EE_KEY` `MessageChannel` queries to open window clients (with offline `cryptoBundle` persistence in IndexedDB supporting offline unlock), and serves HTTP `206` decrypted playback from `/e2ee-media/<blobId>` using a demand-driven `ReadableStream` `pull()`/`cancel()` pipeline with per-chunk `AbortController` cancellation (backing store: Cache Storage/IndexedDB `/offline-media/<blobId>` or `/api/vault/blobs/<blobId>/stream`).
- **Hardening**: SHA-256-hashed 30-day `HttpOnly; SameSite=Lax` cookies (auto-`Secure` behind TLS/`--trust-proxy`), sliding-window IP rate limiting (8 failed attempts / 5 min), per-user storage quotas (`413`), and free disk floor (`507` via `fs4`).

---

## 3. CLI Flags & Environment Variables

### Local CLI (`notflix`)

| Flag | Default | Description |
| --- | --- | --- |
| `--host <HOST>` | `127.0.0.1` | Bind host |
| `--port <PORT>` | `8080` | Bind port |
| `--db <PATH>` | `~/.local/share/notflix/notflix.db` *(Unix)* / `%LOCALAPPDATA%\notflix\notflix.db` *(Windows)* | SQLite DB path |
| `--static-dir <DIR>` | *(embedded)* | Serve `static/` from disk in dev mode |
| `--no-open` | `false` | Suppress opening default browser |
| `--quiet` | `false` | Suppress HTTP access logs |
| `--no-auto-update` | `false` | Skip startup update check |
| `--no-ffmpeg-download` | `false` | Skip background `ffmpeg`/`ffprobe` download |
| `--check-update` | `false` | Print remote update status and exit |
| `--update-timeout <SEC>` | `5` | Remote update timeout in seconds |

### Server CLI (`notflix-server`)

| Flag / Subcommand | Default | Description |
| --- | --- | --- |
| `--host <HOST>` | `127.0.0.1` | Bind host |
| `--port <PORT>` | `8080` | Bind port |
| `--db <PATH>` | `notflix-server.db` alongside default local DB | SQLite DB path (global flag) |
| `--media-root <DIR>` | `<db_dir>/media` | Jailed root for uploads and admin folder browsing |
| `--signup-passcode <CODE>` | *(unset)* | Set/enable shared invite passcode on startup |
| `--min-free-gb <N>` | `2.0` | Reserved free disk floor (GiB) |
| `--default-quota-gb <N>` | *(unlimited)* | Default per-user upload quota (GiB) |
| `--trust-proxy` | `false` | Honor `X-Forwarded-Proto`, `Forwarded`, `X-Forwarded-For` |
| `--static-dir <DIR>` | *(embedded)* | Serve `static/` from disk |
| `--quiet` / `--no-ffmpeg-download` | `false` | Suppress logs / skip `ffmpeg` download |
| `user list\|delete` | — | Headless account list/delete (`user add` & `user passwd` removed under zero-recovery E2EE) |
| `passcode set <CODE> \| disable` | — | Manage shared signup invite passcode |

### Environment Variables

| Variable | Binary | Purpose |
| --- | --- | --- |
| `NOTFLIX_DB_PATH` | `notflix` | Override local SQLite DB path |
| `NOTFLIX_SERVER_DB_PATH` | `notflix-server` | Override server SQLite DB path |
| `NOTFLIX_SIGNUP_PASSCODE` | `notflix-server` | Initial/override shared invite passcode |
| `NOTFLIX_NO_OPEN=1` | `notflix` | Suppress auto-opening browser |
| `NOTFLIX_AUTO_UPDATE=0\|false\|no\|off` | `notflix` | Disable startup auto-update |
| `NOTFLIX_SKIP_AUTO_UPDATE=1` | `notflix` | Skip startup auto-update (set during relaunch) |
| `NOTFLIX_UPDATE_MODE=auto\|git\|release` | `notflix` | Force Git or GitHub Releases updater |
| `NOTFLIX_RELEASE_REPO=owner/repo` | `notflix` | Override GitHub Releases repo (default `eFellow404/Notflix`) |
| `NOTFLIX_RELAUNCHED=1` | `notflix` | Internal relaunch loop guard |
| `NOTFLIX_AUTO_FFMPEG=0\|false\|no\|off` | Both | Disable automatic first-run `ffmpeg`/`ffprobe` download |
| `NOTFLIX_FFMPEG_DIR` | Both | Override managed `ffmpeg`/`ffprobe` dir (default `<db_dir>/bin`) |
| `NOTFLIX_FFMPEG_PATH` / `NOTFLIX_FFPROBE_PATH` | Both | Explicit binary path overrides |
| `NOTFLIX_FFMPEG_BASE_URL` | Both | Override download base URL for managed binaries |
| `NOTFLIX_BACKGROUND_SCAN=0\|false\|no\|off` | Both | Disable proactive idle background scanning (intros, posters, thumbnails, storyboards) |
| `NOTFLIX_POSTER_FETCH=0\|false\|no\|off` | Both | Disable automatic online TVMaze/iTunes show poster fetching |

---

## 4. Complete REST API Route Map

| Domain | Routes | Notes |
| --- | --- | --- |
| **System & Updates** | `GET /api/health`<br>`GET /api/update/status`, `POST /api/update/check`, `POST /api/update/apply` | Health includes `auth_enabled`, `e2ee_enabled`, & `ffmpeg_*`; update routes require admin in server mode |
| **Auth & Admin** | `GET /api/auth/status`, `GET /api/auth/kdf-params`, `POST /api/auth/setup`, `POST /api/auth/register`, `POST /api/auth/login`, `POST /api/auth/logout`, `POST /api/auth/password`<br>`GET/POST /api/admin/users`, `PATCH/DELETE /api/admin/users/{id}`, `GET/PUT /api/admin/settings` | Cookie `notflix_session` + `Bearer` fallback; admin routes `404` when `!auth_enabled`; `POST /api/admin/users` and password reset `403` in E2EE mode |
| **E2EE Vault (`e2ee_enabled`)** | `GET /api/vault/users/keys`<br>`POST /api/vault/uploads/init`, `PUT /api/vault/uploads/{id}/chunk`, `POST /api/vault/uploads/{id}/complete`, `DELETE /api/vault/uploads/{id}`<br>`GET/POST /api/vault/items`, `GET /api/vault/items/missing-recipients`, `GET/PATCH/DELETE /api/vault/items/{id}`, `POST /api/vault/items/{id}/keys`<br>`GET/PUT/POST /api/vault/items/{id}/state`, `GET/HEAD /api/vault/blobs/{blob_id}/stream` | Mounted when `e2ee_enabled && media_root.is_some()`; unpadded base64url; `NFV1` header check, quota `413`, disk floor `507`; `POST /state` supports `sendBeacon` |
| **Chunked Uploads (`!e2ee_enabled`)** | `POST /api/uploads/init`, `PUT /api/uploads/{id}/chunk?offset=<bytes>`, `POST /api/uploads/{id}/complete`, `POST /api/uploads/finalize`, `DELETE /api/uploads/{id}` | Mounted only when `auth_enabled && !e2ee_enabled && media_root.is_some()` (10 MiB chunk body cap) |
| **Library & Shows (`!e2ee_enabled`)** | `GET /api/fs/browse?path=...`<br>`GET /api/library/export`, `POST /api/library/import`<br>`GET/POST /api/shows`, `GET/PATCH/POST/DELETE /api/shows/{id}`, `GET /api/shows/{id}/poster`<br>`POST /api/shows/{id}/rescan`, `POST /api/shows/{id}/next`, `POST /api/shows/{id}/prev`, `POST /api/shows/{id}/select`, `POST /api/shows/{id}/reorder`, `POST /api/shows/{id}/watched` | Unmounted (`404`) when `e2ee_enabled`; mutations gated by `can_manage_show` |
| **Intros & Outros (`!e2ee_enabled`)** | `POST /api/shows/{id}/detect-intros` (`{ force? }`)<br>`GET /api/shows/{id}/intro-status`<br>`PATCH/POST /api/episodes/{id}/intro` | Unmounted (`404`) when `e2ee_enabled`; E2EE mode runs intro detection in browser WASM |
| **Episodes & Media (`!e2ee_enabled`)** | `PATCH/POST /api/episodes/{id}/progress`<br>`GET /api/episodes/{id}/tracks`, `GET /api/episodes/{id}/subtitles/{index}` (`?download=1`)<br>`GET /api/episodes/{id}/thumbnail`, `GET /api/episodes/{id}/preview?t=<sec>`, `GET /api/episodes/{id}/storyboard?duration=<sec>`, `GET /api/episodes/{id}/storyboard/image`<br>`GET/HEAD /api/episodes/{id}/stream` (`?remux=1&start=<sec>&audio=<idx>`)<br>`GET/HEAD /api/episodes/{id}/download` (`?remux=1&audio=<idx>`) | Unmounted (`404`) when `e2ee_enabled` |
| **Static Assets & PWA** | `GET/HEAD /`, `GET/HEAD /sw.js`, `GET/HEAD /manifest.json`, `GET/HEAD /static/{*path}` | Embedded via `rust-embed` (or disk via `--static-dir`); serves `.wasm` as `application/wasm`; `/sw.js` sets `Service-Worker-Allowed: /` |

---

## 5. Development, Testing & Invariants

### Verification Commands

```bash
# JavaScript ES-module syntax check (Node 18+ requires stdin redirection) & zero-npm frontend tests
for f in static/app.js static/js/*.js; do node --input-type=module --check < "$f" || exit 1; done && node --check static/sw.js
node --test tests/frontend/*.test.mjs

# Formatting, Clippy, and full workspace test suite
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Rebuild WASM module (requires wasm32-unknown-unknown + wasm-bindgen 0.2.100)
./scripts/build-wasm.sh

# Release build for both binaries (embeds static/ via rust-embed)
cargo build --release --bins
cp ./target/release/notflix ./notflix
```

### Integration & Frontend Test Suites (`tests/`)
- `frontend/*.test.mjs` — zero-npm Node (`node --test`) frontend unit & contract tests (also run in CI `frontend-tests` job on Node 20)
- `ffmpeg_bin.rs` — managed download, magic-byte validation, stale `.part.` cleanup
- `intelligence.rs` — folder scanning, MakeMKV/VOB/SEE/Roman/natural ordering
- `intro_detector.rs` — chapters, 8 kHz spectral+Chroma, `16×12` visual, silence/subtitle snapping, per-season grouping, matcher edge cases
- `linked_list.rs` — arena doubly linked list invariants
- `server.rs`, `server_multiuser.rs`, & `server_e2ee.rs` — REST API, streaming, previews/storyboards, auth, quotas, chunked uploads, visibility isolation, and zero-knowledge E2EE vault audits
- `storage.rs` & `storage_users.rs` — SQLite migrations, multi-user watch isolation, rescan, export/import
- `subtitles_media.rs` — SRT→VTT, posters, thumbnails, storyboard layout & cache validation
- `updater.rs` — Git & GitHub Releases updaters, SQLite backups, offline safety

### Critical Invariants for Future Agents
1. **Static Embedding**: Always rebuild `--release --bins` and update tracked `./notflix` after editing any file in `static/`.
2. **Local Binary Parity**: Keep `src/main.rs` behavior unchanged for single-user local playback; server-only features live behind `ServerConfig::auth_enabled` and `src/bin/notflix-server.rs`.
3. **Schema Backwards Compatibility**: Never drop/recreate SQLite tables destructively; add columns via `MIGRATIONS` (`ALTER TABLE`) in `src/storage/schema.rs` with sensible defaults.
4. **Subprocess Timeout Safety**: `run_command_with_timeout` in `src/util.rs` intentionally avoids joining pipe reader threads on timeout so grandchild processes cannot hang cleanup.
5. **Keep Documentation Current**: Whenever you add or change a feature, route, flag, or env var, update `AGENTS.md` (and `README.md`/`SERVER.md` if user-facing).
