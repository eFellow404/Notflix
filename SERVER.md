# Notflix Server Guide (`notflix-server`)

`notflix-server` is a dedicated, headless multi-user web server executable built from the same codebase as Notflix. It leaves the normal local `notflix` player completely untouched while letting you host a private TV & Movie streaming website (for example on a Raspberry Pi or home server) that you and your friends can access from any browser with a username and password.

Once signed in, the web interface is **identical** to local Notflix—same layout, cinema player, subtitles, audio remuxing, and keyboard shortcuts—plus:

- **Per-user accounts & watch progress**: Everyone gets their own Continue Watching strip, resume timestamps, watched flags, and watch-history export/import.
- **Browser TV Show & Movie uploads**: Any authorized user can upload movies, episodes, subtitles (`.srt`/`.vtt`), posters, or entire TV show folders (`Season 1/`, `Subs/`, etc.) directly from their device using resumable 4 MiB chunked uploads.
- **Shared by default + Private toggle**: Uploaded TV shows and movies are shared with everyone on the server by default, or can be marked **Private** (visible only to the uploader). Only the uploader or an admin can edit, add episodes to, or delete an upload.
- **Shared server invite passcode**: Set one invite passcode so friends can register their own username and password without manual admin setup (and rotate or disable it anytime).

---

## 1. Getting `notflix-server`

### Option A: Download a Prebuilt Binary (Recommended)

Grab the matching binary from [GitHub Releases](../../releases/latest):

| Platform | Asset |
| --- | --- |
| **Raspberry Pi (64-bit OS / ARM64)** | `notflix-server-linux-aarch64` |
| **Linux (x86_64)** | `notflix-server-linux-x86_64` |
| **macOS (Apple Silicon)** | `notflix-server-macos-aarch64` |
| **macOS (Intel)** | `notflix-server-macos-x86_64` |
| **Windows (x86_64)** | `notflix-server-windows-x86_64.exe` |

Make it executable on Linux/macOS:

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
# Binary is at ./target/release/notflix-server
```

> **Tip (`ffmpeg`):** Installing system `ffmpeg` (e.g. `sudo apt install -y ffmpeg` on Raspberry Pi/Linux) enables instant audio track probing, on-the-fly AAC audio remuxing for DVD rips (AC3/DTS/TrueHD), episode thumbnails, and automatic server-side audio/visual intro & outro detection. If `ffmpeg` isn't installed, `notflix-server` will also attempt to download it automatically into `~/.notflix/bin/` (disable with `--no-ffmpeg-download`).

---

## 2. Quick Start & First-Run Setup

1. Create a folder for uploaded and server media (for example on an external USB drive or SSD):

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
   - Choose your **admin username** and **password** (at least 6 characters).
   - Set a **Server Invite Passcode** (optional—leave blank to disable self-registration, or set a passcode you can share with friends).
   - Click **Create Admin Account**—you are signed in automatically and taken straight into the Notflix library.

---

## 3. Raspberry Pi & University / Shared Wi-Fi Setup

If you are hosting `notflix-server` on a **Raspberry Pi on university Wi-Fi** (or any shared network):

- Campus Wi-Fi usually enables **client/AP isolation** (blocking direct local IP connections between devices) and shares the network with strangers.
- Always keep `notflix-server` bound to **`127.0.0.1`** and expose it over **HTTPS** with **Tailscale** so traffic is end-to-end encrypted and punches cleanly through campus Wi-Fi isolation.

### Step 1: Prepare the Raspberry Pi

1. Use **64-bit Raspberry Pi OS** (`aarch64`).
2. Mount your USB drive/SSD persistently in `/etc/fstab` (e.g. at `/mnt/shows`) and make sure your user owns it:
   ```bash
   sudo chown -R "$USER:$USER" /mnt/shows
   ```
3. Install `ffmpeg` (recommended) and `ufw`:
   ```bash
   sudo apt update && sudo apt install -y ffmpeg ufw
   ```

### Step 2: Install Tailscale & Lock Down the Firewall

Install Tailscale on the Raspberry Pi:

```bash
curl -fsSL https://tailscale.com/install.sh | sh
sudo tailscale up
```

Block all incoming connections on the campus Wi-Fi interface and allow traffic **only** over Tailscale:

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

Enable and start the service:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now notflix-server
sudo systemctl status notflix-server
```

View live logs anytime with:

```bash
journalctl -u notflix-server -f
```

### Step 4: Expose Over HTTPS with Tailscale

Choose one of two Tailscale options depending on who is connecting:

- **Option A — Private to your Tailnet (Recommended for personal use or friends in your Tailnet):**
  ```bash
  sudo tailscale serve --bg 8080
  ```
  Tailscale prints a private HTTPS URL like `https://raspberrypi.tailnet-xxxx.ts.net`. Only devices signed into your Tailscale network can reach it, and `--trust-proxy` ensures session cookies automatically get the `Secure` flag.

- **Option B — Public HTTPS URL (for friends who don't have Tailscale installed):**
  ```bash
  sudo tailscale funnel --bg 8080
  ```
  This gives you a standard HTTPS URL reachable from any browser on any device. Because `notflix-server` requires Argon2id passwords, enforces IP login/signup rate limiting, and jails uploads/browsing inside `--media-root`, use a strong admin password and a non-guessable invite passcode before enabling Funnel.

> **Alternative:** If you host on a VPS or home server with your own domain, put `notflix-server --host 127.0.0.1 --port 8080 --trust-proxy` behind **Caddy** or **Nginx** with TLS.

---

## 4. Using the Server (Daily Workflow)

### Signing Up & Logging In
- Share your server's HTTPS URL and **invite passcode** with friends.
- They open the URL in any browser, click **Create Account**, enter their chosen username, password, and the invite passcode, and they're in.
- Sessions stay signed in for **30 days** via an `HttpOnly; SameSite=Lax` cookie (`Secure` over HTTPS).

### Uploading TV Shows & Movies
1. Click **`+ Add Media`** in the top-right corner.
2. Choose **Movie** or **TV Show**:
   - **Movie:** Enter the title and drop/select your video file (plus optional `.srt`/`.vtt` subtitles and a poster image).
   - **TV Show (New):** Enter the show title (auto-filled when selecting a folder) and click **Choose Folder** to upload an entire show directory—`Season 1/`, `Disc 1/`, `Subs/`, and `poster.jpg` subfolders are preserved automatically for Notflix's episode sorter.
   - **TV Show (Add to Existing):** Pick any TV show you own to append new episodes or subtitles.
3. Choose visibility:
   - **Shared** (default) — everyone with an account on the server can watch it (each with their own progress).
   - **Private** — only visible to you (shown with a subtle lock badge on your library card).
4. Click **Start Upload**. Large files stream in 4 MiB chunks with automatic retries on Wi-Fi hiccups, live speed/ETA display, and a Cancel button.

> **Admins** also see a **Server Folder** tab inside `+ Add Media` to import existing folders already sitting on the Raspberry Pi inside `--media-root` without re-uploading them.

> **Automatic Intro & Outro Detection:** After a TV show is uploaded or added, intro & outro detection runs automatically in the background on the server (with zero browser video scanning), showing live progress in the player and enabling **Skip Intro** and **Up Next** for all viewers.

### Managing Your Uploads
- Click the **Rename / Edit** icon on any show or movie you own to rename it or switch its visibility between **Shared** and **Private**.
- Deleting a browser-uploaded show/movie removes both the database entry and its uploaded files under `--media-root/{tv|movies}/` so disk space is reclaimed automatically. Deleting an admin-imported server folder only removes it from the database and leaves the original folder untouched on disk.

### Account & Admin Panel
Click your **username** pill in the top-right corner to:
- View your storage usage & quota
- Change your password or sign out
- *(Admins only)* Open the **Admin** tab to:
  - Toggle self-registration on/off or rotate the shared invite passcode
  - Set a default per-user storage quota (in GiB) and view free server disk space
  - Create users, reset passwords, promote/demote roles, edit per-user quotas, or delete accounts

---

## 5. Headless CLI Administration

You can also manage accounts and the invite passcode directly from the terminal on your server (useful for headless setup or recovering a forgotten admin password):

```bash
# Create users (prompts for password if --password is omitted)
notflix-server user add alice --admin
notflix-server user add bob --quota-gb 50

# List all users, roles, storage usage, and quotas
notflix-server user list

# Reset a user's password
notflix-server user passwd alice

# Delete a user (cannot delete the last remaining admin)
notflix-server user delete bob

# Set/rotate or disable the shared signup invite passcode
notflix-server passcode set my-secret-invite-code
notflix-server passcode disable
```

> Pass `--db /path/to/notflix-server.db` before the subcommand if you run the server with a custom database path.

---

## 6. CLI Flags & Environment Variables Reference

### CLI Flags (`notflix-server --help`)

| Flag | Default | Description |
| --- | --- | --- |
| `--host <HOST>` | `127.0.0.1` | Bind address (keep `127.0.0.1` behind Tailscale Serve / reverse proxy) |
| `--port <PORT>` | `8080` | HTTP listen port |
| `--db <PATH>` | `~/.local/share/notflix/notflix-server.db` | SQLite database path (separate from local `notflix.db`) |
| `--media-root <DIR>` | `<db_dir>/media` | Root directory jailing all browser uploads and admin folder browsing |
| `--signup-passcode <CODE>` | *(unset)* | Sets and enables the shared invite passcode on startup |
| `--min-free-gb <N>` | `2.0` | Minimum free disk space (GiB) kept reserved; refuses uploads if below |
| `--default-quota-gb <N>` | *(unlimited)* | Default per-user upload quota in GiB (stored if no DB default is set) |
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
| `NOTFLIX_FFMPEG_DIR` | Override managed `ffmpeg`/`ffprobe` binary directory |

---

## 7. Storage Layout & Troubleshooting

### Directory Layout under `--media-root`

```text
<media-root>/
  .uploads/        # Temporary chunked .part files (stale files >24h auto-cleaned on startup)
  tv/              # Browser-uploaded TV shows (preserving Season/Disc/Subs subfolders)
  movies/          # Browser-uploaded movies (video + optional subtitles & poster)
```

### Troubleshooting

- **Uploads rejected with `507 Insufficient Storage`:** Free disk space on `--media-root` would drop below `--min-free-gb` (default `2 GiB`). Free up space or adjust `--min-free-gb`.
- **Uploads rejected with `413 Payload Too Large`:** The upload exceeds the user's configured storage quota. An admin can raise or clear the user's quota (`0` = unlimited) in **Account → Admin** or via CLI.
- **Slow streaming on university Wi-Fi:** Run `tailscale status` on your laptop while streaming. `direct` means traffic flows straight across campus Wi-Fi; `relay` means campus firewall blocked UDP hole-punching and Tailscale fell back to an encrypted DERP relay (normally fine for DVD rips and 1080p, slower for very high-bitrate files).
- **No audio on DVD rips (AC3/DTS/TrueHD):** Ensure `ffmpeg` and `ffprobe` are installed (`sudo apt install ffmpeg`). Notflix will detect incompatible audio codecs and offer **Fix Audio (Remux)**, copying video losslessly (`-c:v copy`) while transcoding only audio to stereo AAC—light enough for a Raspberry Pi 3/4/5.
- **Locked out of admin account:** Run `notflix-server user passwd <admin-username>` directly on the server machine to reset the password.
