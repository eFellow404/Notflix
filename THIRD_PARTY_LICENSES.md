# Third-Party Licenses & Attributions

Notflix itself is licensed under the [MIT License](LICENSE). Prebuilt Notflix binaries statically compile the open-source libraries listed below and may optionally interact with third-party tools and metadata APIs at runtime.

---

## Direct Rust Dependencies (`notflix`, `notflix-core`, `notflix-wasm`)

| Crate | Version | License | Source |
| --- | --- | --- | --- |
| `argon2` | 0.5.3 | MIT OR Apache-2.0 | https://github.com/RustCrypto/password-hashes |
| `axum` | 0.8.9 | MIT | https://github.com/tokio-rs/axum |
| `base64` | 0.22.1 | MIT OR Apache-2.0 | https://github.com/marshallpierce/rust-base64 |
| `chrono` | 0.4.45 | MIT OR Apache-2.0 | https://github.com/chronotope/chrono |
| `clap` | 4.6.10 | MIT OR Apache-2.0 | https://github.com/clap-rs/clap |
| `dirs` | 6.0.0 | MIT OR Apache-2.0 | https://github.com/soc/dirs-rs |
| `fs4` | 0.12.0 | MIT OR Apache-2.0 | https://github.com/al8n/fs4-rs |
| `getrandom` | 0.2.17 | MIT OR Apache-2.0 | https://github.com/rust-random/getrandom |
| `hkdf` | 0.12.4 | MIT OR Apache-2.0 | https://github.com/RustCrypto/KDFs |
| `mime_guess` | 2.0.5 | MIT | https://github.com/abonander/mime_guess |
| `ml-kem` | 0.2.3 | Apache-2.0 OR MIT | https://github.com/RustCrypto/KEMs |
| `rand` | 0.8.8 | MIT OR Apache-2.0 | https://github.com/rust-random/rand |
| `rand_core` | 0.6.4 | MIT OR Apache-2.0 | https://github.com/rust-random/rand |
| `regex` | 1.13.2 | MIT OR Apache-2.0 | https://github.com/rust-lang/regex |
| `rusqlite` | 0.32.1 | MIT | https://github.com/rusqlite/rusqlite |
| `rust-embed` | 8.14.0 | MIT | https://github.com/pyros2097/rust-embed |
| `serde` | 1.0.229 | MIT OR Apache-2.0 | https://github.com/serde-rs/serde |
| `serde_json` | 1.0.154 | MIT OR Apache-2.0 | https://github.com/serde-rs/json |
| `sha2` | 0.10.9 | MIT OR Apache-2.0 | https://github.com/RustCrypto/hashes |
| `subtle` | 2.6.1 | BSD-3-Clause | https://github.com/dalek-cryptography/subtle |
| `thiserror` | 2.0.21 | MIT OR Apache-2.0 | https://github.com/dtolnay/thiserror |
| `tokio` | 1.54.1 | MIT | https://github.com/tokio-rs/tokio |
| `tokio-util` | 0.7.20 | MIT | https://github.com/tokio-rs/tokio |
| `tracing` | 0.1.44 | MIT | https://github.com/tokio-rs/tracing |
| `tracing-subscriber` | 0.3.23 | MIT | https://github.com/tokio-rs/tracing |
| `ureq` | 2.12.1 | MIT OR Apache-2.0 | https://github.com/algesten/ureq |
| `uuid` | 1.29.3 | Apache-2.0 OR MIT | https://github.com/uuid-rs/uuid |
| `walkdir` | 2.5.1 | Unlicense OR MIT | https://github.com/BurntSushi/walkdir |
| `wasm-bindgen` | 0.2.100 | MIT OR Apache-2.0 | https://github.com/rustwasm/wasm-bindgen |
| `which` | 7.0.3 | MIT | https://github.com/harryfei/which-rs |
| `x25519-dalek` | 2.0.1 | BSD-3-Clause | https://github.com/dalek-cryptography/curve25519-dalek |
| `zeroize` | 1.9.2 | Apache-2.0 OR MIT | https://github.com/RustCrypto/utils |

### Notable Transitive & Bundled Components

- **SQLite** (compiled via `rusqlite`'s `bundled` feature): Public Domain — https://www.sqlite.org/copyright.html
- **`curve25519-dalek`** (via `x25519-dalek`): BSD-3-Clause — https://github.com/dalek-cryptography/curve25519-dalek
- **`kem`** (via `ml-kem`): Apache-2.0 OR MIT — https://github.com/RustCrypto/traits
- **`webpki-roots`**: CDLA-Permissive-2.0 (Mozilla CA root certificates) — https://github.com/rustls/webpki-roots
- **`option-ext`** (via `dirs`): MPL-2.0 — https://github.com/soc/option-ext
- **`icu_*` / `unicode-ident`** (via `url`/`ureq`): Unicode-3.0 — https://github.com/unicode-org/icu4x
- **`ring` / `rustls`** (via `ureq` TLS): ISC / Apache-2.0 / MIT — https://github.com/rustls/rustls

Full transitive dependency versions are pinned in [Cargo.lock](Cargo.lock).

---

## Embedded Browser WebAssembly Components

- **`@ffmpeg/core@0.12.6` (single-threaded ESM)** (`static/wasm/ffmpeg/ffmpeg-core.js`, `static/wasm/ffmpeg/ffmpeg-core.wasm`): Embedded directly via `rust-embed` for client-side audio remuxing, PCM/frame extraction, thumbnails, and storyboard generation in `notflix-server` E2EE mode with zero runtime CDN requests. Upstream source: https://github.com/ffmpegwasm/ffmpeg.wasm (FFmpeg core subject to its upstream LGPL-2.1-or-later / GPL license terms; JavaScript wrapper MIT).
- **`notflix-wasm`** (`static/wasm/notflix_wasm.js`, `static/wasm/notflix_wasm_bg.wasm`): Built from this repository's `crates/notflix-wasm` crate using `wasm-bindgen 0.2.100` (MIT).

---

## Optional Runtime External Binaries

- **FFmpeg & FFprobe** (https://ffmpeg.org/): Notflix does **not** bundle native `ffmpeg`/`ffprobe` binaries. When running local `notflix` and neither binary is found on `PATH`, Notflix can optionally download precompiled static binaries on the user's machine from [eugeneware/ffmpeg-static](https://github.com/eugeneware/ffmpeg-static) (disable with `--no-ffmpeg-download` or `NOTFLIX_AUTO_FFMPEG=0`). Those binaries are executed as separate subprocesses and are subject to their respective upstream FFmpeg licenses (LGPL/GPL). `notflix-server` does not invoke or download native `ffmpeg`/`ffprobe` in E2EE mode.

---

## Metadata & Cover Art Attribution

When online cover art lookup is enabled (disable with `NOTFLIX_POSTER_FETCH=0`) and no local poster file exists in a media folder, Notflix may query public metadata APIs on the user's machine:

- **TVMaze API**: TV show poster metadata is sourced from [TVMaze](https://www.tvmaze.com/api), licensed under [Creative Commons Attribution-ShareAlike 4.0 International (CC BY-SA 4.0)](https://creativecommons.org/licenses/by-sa/4.0/).
- **Apple iTunes Search API**: Movie and fallback TV artwork metadata is queried from the public iTunes Search API. All poster artwork remains the property of its respective copyright holders.
