# Notflix Server Guide (`notflix-server`)

`notflix-server` is a dedicated, headless multi-user web server executable built from the same codebase as [Notflix](README.md). It leaves the local single-user `notflix` player completely untouched while letting you host a private personal media library—such as on a Raspberry Pi or home server—accessible to authorized users from any browser.

Once signed in, the interface is **identical** to local Notflix (same layout, cinema player, hover scrub-bar previews, subtitles, audio remuxing, and keyboard shortcuts), plus:

- **Per-user accounts & watch progress**: Independent Continue Watching strip, resume timestamps, watched flags, and personal JSON watch-history export/import.
- **Browser TV Show & Movie uploads**: Any authorized user can upload movies, episodes, `.srt`/`.vtt` subtitles, posters, or full TV show folders (`Season 1/`, `Subs/`, etc.) straight from their device using resumable 4 MiB chunked streaming.
- **Shared by default + Private toggle**: Uploaded TV shows and movies are shared with everyone on the server by default, or can be set to **Private** (visible only to the uploader). Only the uploader or an admin can edit, append episodes to, or delete an upload.
- **Shared server invite passcode**: Set an optional invite passcode so authorized users can register their own username and password without manual admin provisioning.

**Jump to:** [Architecture](#architecture-overview) · [1. Install](#1-getting-notflix-server) · [2. Quick Start](#2-quick-start--first-run-setup) · [3. Raspberry Pi & Uni Wi-Fi](#3-raspberry-pi--university--shared-wi-fi-setup) · [4. Daily Usage](#4-using-the-server-daily-workflow) · [5. CLI Admin](#5-headless-cli-administration) · [6. Flags & Env Vars](#6-cli-flags--environment-variables-reference) · [7. Storage & Backups](#7-storage-layout-backups--upgrades) · [8. Troubleshooting](#8-troubleshooting)

---

## Architecture Overview

```mermaid
flowchart LR
    Browser["Browser Clients (Laptop / Phone / Tablet)"] -->|HTTPS| Proxy["Tailscale Serve / Funnel or Caddy / Nginx"]
    Proxy -->|"HTTP on 127.0.0.1:8080 (--trust-proxy)"| Server["notflix-server"]
    Server --> DB["SQLite WAL (notflix-server.db)"]
    Server --> Media["--media-root (tv / movies / .uploads)"]
    Server --> Workers["Bounded FFmpeg Workers (intros / sprites / previews / remux)"]
```

- **Resource-safe on Raspberry Pi**: Background `IntroJobManager` (1 show scan at a time), `StoryboardManager` (1 sprite sheet at a time), and on-demand frame previews (max 4 concurrent, cached in RAM) are semaphore-bounded so video playback never stalls.

---

## 1. Getting `notflix-server`

### Option A: Download a Prebuilt Binary (Recommended)

Grab the matching binary from [GitHub Releases](https://github.com/eFellow404/Notflix/releases/latest):

| Platform | Asset |
| --- | --- |
| **Raspberry Pi (64-bit OS / ARM64)** | `notflix-server-linux-aarch64` |
| **Linux (`x86_64`)** | `notflix-server-linux-x86_64` |
| **macOS (Apple Silicon)** | `notflix-server-macos-aarch64` |
| **macOS (Intel)** | `notflix-server-macos-x86_64` |
| **Windows (`x86_64`)** | `notflix-server-windows-x86_64.exe` |

Install on Linux / macOS:

```bash
chmod +x notflix-server-linux-aarch64
sudo mv notflix-server-linux-aarch64 /usr/local/bin/notflix-server
```

### Option B: Build from Source

Requires **Rust 1.80+** (`rustup` / `cargo`). No external database or OpenSSL library is needed.

```bash
git clone https://github.com/eFellow404/Notflix.git
cd Notflix
cargo build --release --bin notflix-server
# Output binary: ./target/release/notflix-server
```

> [!TIP]
> Installing system `ffmpeg` (e.g. `sudo apt install -y ffmpeg` on Raspberry Pi OS / Debian / Ubuntu) provides instant audio track probing, on-the-fly AAC audio remuxing for AC3/DTS/TrueHD tracks, episode thumbnails, hover scrub-bar previews, and server-side intro/outro detection. If `ffmpeg` isn't on `PATH`, `notflix-server` automatically downloads static binaries into `<db_dir>/bin` in the background (disable with `--no-ffmpeg-download`).

---

## 2. Quick Start & First-Run Setup

1. Create a folder for uploaded and server media (for example on an external USB SSD):

   ```bash
   mkdir -p /mnt/shows
   ```

2. Start `notflix-server`:

   ```bash
   notflix-server \
     --host 127.0.0.1 \
     --port 8080 \
     --media-root /mnt/shows \
     --min-free-gb 2
   ```

3. Open the server URL in your browser. On the very first visit (when no users exist yet), Notflix displays the **Set Up Server Admin** screen:
   - Choose your **admin username** (`2–32` chars: `a-z`, `0-9`, `_`, `-`, `.`) and **password** (`6–128` chars).
   - Set an optional **Server Invite Passcode** (leave blank to disable self-registration, or set a passcode for authorized users).
   - Click **Create Admin Account**—you are signed in immediately and taken to the library.

---

## 3. Raspberry Pi & University / Shared Wi-Fi Setup

On university Wi-Fi (or any shared network), client/AP isolation usually blocks direct local IP traffic between devices and unencrypted HTTP is unsafe on shared airwaves. Keeping `notflix-server` bound to `127.0.0.1` behind **Tailscale** gives you end-to-end encrypted HTTPS and punches cleanly through campus Wi-Fi isolation.

### Step 1: Prepare the Raspberry Pi

1. Flash **64-bit Raspberry Pi OS** (`aarch64`).
2. Mount your external drive persistently in `/etc/fstab` (e.g. at `/mnt/shows`) and ensure your user owns it:

   ```bash
   sudo chown -R "$USER:$USER" /mnt/shows
   ```

3. Install `ffmpeg` (recommended) and `ufw`:

   ```bash
   sudo apt update && sudo apt install -y ffmpeg ufw
   ```

### Step 2: Install Tailscale & Lock Down the Firewall

```bash
curl -fsSL https://tailscale.com/install.sh | sh
sudo tailscale up
```

Block all incoming traffic on campus Wi-Fi and allow incoming connections **only** over `tailscale0`:

```bash
sudo ufw default deny incoming
sudo ufw default allow outgoing
sudo ufw allow in on tailscale0
sudo ufw enable
```

### Step 3: Run `notflix-server` as a `systemd` Service

Create `/etc/systemd/system/notflix-server.service` (replace `pi` with your Linux username):

```ini
[Unit]
Description=Notflix Multi-User Media Server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=pi
ExecStart=/usr/local/bin/notflix-server \
  --host 127.0.0.1 \
  --port 8080 \
  --media-root /mnt/shows \
  --min-free-gb 2 \
  --trust-proxy
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
```

Enable, start, and inspect logs:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now notflix-server
sudo systemctl status notflix-server
journalctl -u notflix-server -f
```

### Step 4: Expose Over HTTPS with Tailscale

- **Option A — Private to your Tailnet (Recommended for personal use across your devices):**

  ```bash
  sudo tailscale serve --bg 8080
  ```

  Only devices logged into your Tailscale network can reach the printed `https://<host>.<tailnet>.ts.net` URL, and `--trust-proxy` ensures session cookies automatically receive the `Secure` attribute.

- **Option B — Public HTTPS URL (for access without Tailscale installed):**

  ```bash
  sudo tailscale funnel --bg 8080
  ```

> [!WARNING]
> `tailscale funnel` exposes the login page to the public internet. Although `notflix-server` uses Argon2id password hashing, IP rate limiting (8 failed attempts / 5 min), and `--media-root` jailing, always set a strong admin password and a high-entropy invite passcode (or disable public registration once accounts are created) before enabling Funnel.

> **Alternative:** On a VPS or home server with your own domain, put `notflix-server --host 127.0.0.1 --port 8080 --trust-proxy` behind **Caddy** or **Nginx** with TLS.

---

## 4. Using the Server (Daily Workflow)

### Signing Up & Logging In
- Provide your server's HTTPS URL and **invite passcode** to authorized users (or provision accounts directly via CLI / Admin settings).
- Users click **Create Account**, pick a username and password, enter the invite passcode, and access the library immediately.
- Sessions stay signed in for **30 days** via an `HttpOnly; SameSite=Lax` cookie (`Secure` automatically over HTTPS).

### Uploading TV Shows & Movies
1. Click **`+ Add Media`** in the top-right corner.
2. Choose **Movie** or **TV Show**:
   - **Movie:** Enter the title and drop/select your video file (plus optional `.srt`/`.vtt` subtitles and a poster image).
   - **TV Show (New):** Click **Choose Folder** (title auto-fills from folder name) to upload an entire directory—`Season 1/`, `Disc 1/`, `Subs/`, and `poster.jpg` are preserved automatically for Notflix's episode sorter.
   - **TV Show (Add to Existing):** Pick any TV show you own to append new episodes or subtitles.
3. Choose visibility:
   - **Shared** *(default)* — all authorized users can watch (each with independent resume progress).
   - **Private** — visible only to you (shown with a lock badge on your library card).
4. Click **Start Upload**. Files stream in 4 MiB chunks straight to disk with automatic retries, speed/ETA display, and cancellation.

> **Admins** also see a **Server Folder** tab inside `+ Add Media` to import folders already sitting inside `--media-root` without re-uploading them.

### Automatic Intros, Outros & Hover Previews
- When a TV show with 2+ episodes is uploaded, added, or rescanned—and proactively in the background even with no clients connected (`NOTFLIX_BACKGROUND_SCAN=0` to disable)—the server runs intro & outro detection (chapters → 8 kHz FFT spectral + Chroma audio → FFmpeg `16×12` visual fallback → silence & subtitle snapping) across all available CPU cores and pre-generates episode thumbnails and `240×135` sprite-sheet storyboards ahead of playback.

### Mobile App & Offline Downloads
- Install Notflix to your phone or tablet home screen as a PWA (`Add to Home Screen`) over HTTPS (such as `tailscale serve`).
- Tap **↓ Save Offline** or **↓ Season** to store videos and subtitles in browser storage for Offline Mode playback on flights/commutes, or **⤓ Download File** to save the video file directly to your device (with HTTP 206 resume support). Local watch progress automatically syncs back to your server account when you reconnect; signing out clears cached offline media for privacy.

### Managing Uploads & Account Settings
- **Rename / Change Visibility:** Click the edit icon on any show or movie you own to rename it or toggle **Shared** / **Private**.
- **Delete:** Deleting a browser-uploaded show/movie removes both the database entry and its files under `--media-root/{tv|movies}/` to reclaim disk space; deleting an admin-imported server folder only removes it from the database.
- **Account & Admin Panel:** Click your **username** pill in the top-right corner to view your storage usage/quota, change your password, sign out, or *(admins only)* open the **Admin** tab to manage users, per-user quotas, default quotas, and the invite passcode.

---

## 5. Headless CLI Administration

Manage accounts and the shared invite passcode directly on the server machine (helpful for headless provisioning or admin password recovery):

```bash
# Create accounts (prompts on stdin if --password is omitted)
notflix-server user add alice --admin
notflix-server user add bob --quota-gb 50

# List users, roles, used storage, and quotas
notflix-server user list

# Reset a user's password
notflix-server user passwd alice

# Delete an account (protected against deleting the last remaining admin)
notflix-server user delete bob

# Rotate or disable the shared signup invite passcode
notflix-server passcode set my-secret-invite-code
notflix-server passcode disable
```

> Pass `--db /path/to/notflix-server.db` before or after the subcommand (e.g. `notflix-server --db /mnt/notflix-server.db user list`) when using a custom database path.

---

## 6. CLI Flags & Environment Variables Reference

### CLI Flags (`notflix-server --help`)

| Flag | Default | Description |
| --- | --- | --- |
| `--host <HOST>` | `127.0.0.1` | Bind address (keep `127.0.0.1` behind Tailscale Serve / reverse proxy) |
| `--port <PORT>` | `8080` | HTTP listen port |
| `--db <PATH>` | `~/.local/share/notflix/notflix-server.db` *(Unix)* / `%LOCALAPPDATA%\notflix\notflix-server.db` *(Windows)* | SQLite database file path |
| `--media-root <DIR>` | `<db_dir>/media` | Root directory jailing all browser uploads and admin folder browsing |
| `--signup-passcode <CODE>` | *(unset)* | Sets and enables the shared invite passcode on startup |
| `--min-free-gb <N>` | `2.0` | Minimum free disk space (GiB) reserved on `--media-root` before refusing uploads |
| `--default-quota-gb <N>` | *(unlimited)* | Default per-user upload quota in GiB (stored if no DB default quota is set) |
| `--trust-proxy` | `false` | Honor `X-Forwarded-Proto`, `Forwarded`, and `X-Forwarded-For` from reverse proxies |
| `--static-dir <DIR>` | *(embedded)* | Serve frontend assets from disk instead of the embedded bundle |
| `--quiet` | `false` | Suppress HTTP request logs |
| `--no-ffmpeg-download` | `false` | Skip automatic background download of `ffmpeg`/`ffprobe` |

### Environment Variables

| Variable | Description |
| --- | --- |
| `NOTFLIX_SERVER_DB_PATH` | Override default `notflix-server.db` path |
| `NOTFLIX_SIGNUP_PASSCODE` | Set/update the shared signup invite passcode on startup |
| `NOTFLIX_AUTO_FFMPEG=0` | Disable automatic first-run `ffmpeg`/`ffprobe` download |
| `NOTFLIX_FFMPEG_PATH` / `NOTFLIX_FFPROBE_PATH` | Explicit paths to `ffmpeg` and `ffprobe` binaries |
| `NOTFLIX_FFMPEG_DIR` | Override managed `ffmpeg`/`ffprobe` binary directory (defaults to `<db_dir>/bin`) |
| `NOTFLIX_FFMPEG_BASE_URL` | Override base download URL for managed `ffmpeg`/`ffprobe` binaries |
| `NOTFLIX_BACKGROUND_SCAN=0` | Disable proactive idle background intro, poster, thumbnail, and storyboard pre-processing |
| `NOTFLIX_POSTER_FETCH=0` | Disable automatic online TVMaze / iTunes Search cover art fetching |

---

## 7. Storage Layout, Backups & Upgrades

### Directory Layout

```text
<media-root>/
  .uploads/        # Staging 4 MiB chunked .part files (stale files >24h cleaned on startup)
  tv/              # Uploaded TV shows (preserving Season/Disc/Subs subfolders)
  movies/          # Uploaded movies (video + optional subtitles & poster)

<db_dir>/
  notflix-server.db       # SQLite WAL database (users, sessions, shows, per-user progress)
  bin/                    # Managed ffmpeg/ffprobe binaries (if auto-downloaded)
  thumbs/                 # Cached episode thumbnails & thumbs/sprites/ hover storyboards
```

### Safe SQLite Backup & Binary Upgrade

Back up the live SQLite WAL database safely using SQLite's online `.backup` (or `sqlite3` CLI):

```bash
sqlite3 ~/.local/share/notflix/notflix-server.db ".backup '/mnt/shows/notflix-server.backup.db'"
```

To upgrade `notflix-server` on a Raspberry Pi, replace `/usr/local/bin/notflix-server` with the new release binary and restart the service:

```bash
sudo systemctl restart notflix-server
```

---

## 8. Troubleshooting

| Symptom | Cause & Fix |
| --- | --- |
| **Upload fails with `507 Insufficient Storage`** | Free space on `--media-root` would drop below `--min-free-gb` (default `2 GiB`). Free disk space or lower `--min-free-gb`. |
| **Upload fails with `413 Payload Too Large`** | Upload exceeds the user's storage quota. Raise or clear the quota (`0` = unlimited) in **Account → Admin** or with `notflix-server user add/admin`. |
| **Slow playback on university Wi-Fi** | Run `tailscale status` on your laptop while streaming. `direct` is peer-to-peer over campus Wi-Fi; `relay` means campus firewall blocked UDP hole-punching and Tailscale routed via an encrypted DERP relay. |
| **No audio on AC3 / DTS / TrueHD files** | Ensure `ffmpeg` and `ffprobe` are installed (`sudo apt install -y ffmpeg`). Notflix detects incompatible codecs and offers **Fix Audio (Remux)**, copying video losslessly (`-c:v copy`) while transcoding audio to stereo AAC. |
| **No hover scrub-bar previews** | Requires `ffmpeg` to extract frames and generate sprites. Install system `ffmpeg` or check `GET /api/health` for `ffmpeg_available: true`. |
| **Locked out of admin account** | Run `notflix-server user passwd <admin-username>` directly in the server's terminal to reset the password. |

---

## Content & Copyright Notice

`notflix-server` is a self-hosted media server intended for personal, DRM-free, or properly licensed media libraries. Server operators and users are solely responsible for ensuring they have the legal right to store, stream, and share any content hosted on their server under applicable copyright laws. See [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md) for open-source dependency notices and metadata API attributions.
