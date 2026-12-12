//! Dedicated multi-user server CLI binary for Notflix (`notflix-server`).

use std::io::{self, BufRead, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use tokio::net::TcpListener;

use notflix::ffmpeg_bin::{
    auto_ffmpeg_enabled, default_ffmpeg_dir, resolve_ffmpeg_in, resolve_ffprobe_in, FfmpegManager,
    DEFAULT_DOWNLOAD_TIMEOUT_SEC,
};
use notflix::server::{build_router, cleanup_stale_uploads, AppState, ServerConfig};
use notflix::storage::{default_server_db_path, NotflixStore, UserRecord, UserRole};
use notflix::util::{canonicalize_clean, env_var_trimmed, resolve_path};

const BYTES_PER_GIB: f64 = 1024.0 * 1024.0 * 1024.0;

#[derive(Debug, Parser)]
#[command(
    name = "notflix-server",
    version,
    about = "Notflix Server — Multi-user TV Show & Movie Media Server"
)]
struct Cli {
    /// Bind host (default: 127.0.0.1)
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// Bind port (default: 8080)
    #[arg(long, default_value_t = 8080)]
    port: u16,

    /// Optional path to SQLite database file (defaults to notflix-server.db)
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    /// Managed media root directory for uploads and admin browsing (defaults to <db_dir>/media)
    #[arg(long)]
    media_root: Option<PathBuf>,

    /// Set/update the shared signup invite passcode on startup (also reads NOTFLIX_SIGNUP_PASSCODE)
    #[arg(long)]
    signup_passcode: Option<String>,

    /// Minimum free disk space in GiB to keep reserved on the media root (default: 2.0)
    #[arg(long, default_value_t = 2.0)]
    min_free_gb: f64,

    /// Default per-user upload storage quota in GiB (stored if no DB default quota is set)
    #[arg(long)]
    default_quota_gb: Option<f64>,

    /// Trust X-Forwarded-For / X-Forwarded-Proto / Forwarded headers from a reverse proxy
    #[arg(long)]
    trust_proxy: bool,

    /// Optional override directory for static web assets (defaults to embedded assets)
    #[arg(long)]
    static_dir: Option<PathBuf>,

    /// Suppress HTTP access logs
    #[arg(long)]
    quiet: bool,

    /// Skip automatic download of ffmpeg/ffprobe binaries on startup
    #[arg(long)]
    no_ffmpeg_download: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Manage user accounts in the server database
    User {
        #[command(subcommand)]
        action: UserCommand,
    },
    /// Manage the shared signup invite passcode
    Passcode {
        #[command(subcommand)]
        action: PasscodeCommand,
    },
}

#[derive(Debug, Subcommand)]
enum UserCommand {
    /// Create a new user account
    Add {
        username: String,
        /// Account password (if omitted, reads from stdin)
        #[arg(long)]
        password: Option<String>,
        /// Grant administrator privileges
        #[arg(long)]
        admin: bool,
        /// Optional per-user storage quota in GiB
        #[arg(long)]
        quota_gb: Option<f64>,
    },
    /// List all user accounts
    List,
    /// Reset a user's password
    Passwd {
        username: String,
        /// New password (if omitted, reads from stdin)
        #[arg(long)]
        password: Option<String>,
    },
    /// Delete a user account
    Delete { username: String },
}

#[derive(Debug, Subcommand)]
enum PasscodeCommand {
    /// Set the shared invite passcode and enable self-registration
    Set { passcode: String },
    /// Disable self-registration
    Disable,
}

fn init_tracing(quiet: bool) {
    if quiet {
        return;
    }
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_target(false)
        .with_env_filter(filter)
        .try_init();
}

fn gib_to_bytes_u64(gb: f64, flag_name: &str) -> Result<u64, String> {
    if !gb.is_finite() || gb < 0.0 {
        return Err(format!("{flag_name} must be a finite non-negative number"));
    }
    let scaled = gb * BYTES_PER_GIB;
    Ok(if scaled >= u64::MAX as f64 {
        u64::MAX
    } else {
        scaled.round() as u64
    })
}

fn read_password_from_stdin(prompt: &str) -> Result<String, String> {
    eprint!("{prompt}");
    let _ = io::stderr().flush();
    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| format!("Failed to read password from stdin: {e}"))?;
    let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_string();
    if trimmed.is_empty() {
        return Err("Password cannot be empty".to_string());
    }
    Ok(trimmed)
}

fn resolve_password(password: Option<String>, prompt: &str) -> Result<String, String> {
    match password {
        Some(p) => Ok(p),
        None => read_password_from_stdin(prompt),
    }
}

fn find_user(store: &NotflixStore, username: &str) -> Result<UserRecord, String> {
    store
        .get_user_by_username(username)
        .map_err(|e| format!("Database error: {e}"))?
        .ok_or_else(|| format!("User '{username}' not found."))
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn handle_subcommand(store: &NotflixStore, command: Command) -> Result<(), String> {
    match command {
        Command::User { action } => match action {
            UserCommand::Add {
                username,
                password,
                admin,
                quota_gb,
            } => {
                let pw = resolve_password(password, &format!("Password for {username}: "))?;
                let quota_bytes = quota_gb
                    .map(|gb| gib_to_bytes_u64(gb, "--quota-gb"))
                    .transpose()?
                    .map(|b| b.min(i64::MAX as u64) as i64);
                let role = if admin {
                    UserRole::Admin
                } else {
                    UserRole::User
                };
                let user = store
                    .create_user(&username, &pw, role, quota_bytes)
                    .map_err(|e| format!("Failed to create user: {e}"))?;
                println!(
                    "Created {} user '{}' (id: {})",
                    user.role, user.username, user.id
                );
            }
            UserCommand::List => {
                let users = store
                    .list_users()
                    .map_err(|e| format!("Failed to list users: {e}"))?;
                if users.is_empty() {
                    println!("No users registered yet.");
                    return Ok(());
                }
                println!(
                    "{:<20} {:<8} {:<16} {:<16} ID",
                    "USERNAME", "ROLE", "USED", "QUOTA"
                );
                for u in users {
                    let used = format_bytes(u.storage_used_bytes);
                    let quota = match u.quota_bytes {
                        Some(q) => format_bytes(q.max(0) as u64),
                        None => "unlimited".to_string(),
                    };
                    println!(
                        "{:<20} {:<8} {:<16} {:<16} {}",
                        u.username, u.role, used, quota, u.id
                    );
                }
            }
            UserCommand::Passwd { username, password } => {
                let user = find_user(store, &username)?;
                let pw =
                    resolve_password(password, &format!("New password for {}: ", user.username))?;
                let updated = store
                    .update_user_password(&user.id, &pw)
                    .map_err(|e| format!("Failed to update password: {e}"))?;
                if !updated {
                    return Err(format!("User '{}' not found.", user.username));
                }
                println!("Updated password for '{}'.", user.username);
            }
            UserCommand::Delete { username } => {
                let user = find_user(store, &username)?;
                let deleted = store
                    .delete_user(&user.id)
                    .map_err(|e| format!("Failed to delete user: {e}"))?;
                if !deleted {
                    return Err(format!("User '{}' not found.", user.username));
                }
                println!("Deleted user '{}'.", user.username);
            }
        },
        Command::Passcode { action } => match action {
            PasscodeCommand::Set { passcode } => {
                store
                    .set_signup_passcode(&passcode)
                    .map_err(|e| format!("Failed to set signup passcode: {e}"))?;
                println!("Signup invite passcode updated and self-registration enabled.");
            }
            PasscodeCommand::Disable => {
                store
                    .set_signup_enabled(false)
                    .map_err(|e| format!("Failed to disable self-registration: {e}"))?;
                println!("Self-registration disabled.");
            }
        },
    }
    Ok(())
}

fn init_ffmpeg_manager(no_ffmpeg_download: bool) -> Arc<FfmpegManager> {
    if !auto_ffmpeg_enabled(no_ffmpeg_download) {
        return Arc::new(FfmpegManager::new_disabled());
    }
    let manager = Arc::new(FfmpegManager::new());
    let dir = default_ffmpeg_dir();
    if resolve_ffmpeg_in(&dir).is_none() || resolve_ffprobe_in(&dir).is_none() {
        manager.mark_downloading("Downloading ffmpeg/ffprobe...");
        let bg_ffmpeg = Arc::clone(&manager);
        tokio::task::spawn_blocking(move || {
            let _ = bg_ffmpeg.ensure_binaries(None, None, DEFAULT_DOWNLOAD_TIMEOUT_SEC);
        });
    }
    manager
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                let _ = sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

async fn run_server(cli: Cli, store: NotflixStore) -> Result<(), String> {
    init_tracing(cli.quiet);

    let min_free_bytes = gib_to_bytes_u64(cli.min_free_gb, "--min-free-gb")?;
    let default_quota_bytes = cli
        .default_quota_gb
        .map(|gb| gib_to_bytes_u64(gb, "--default-quota-gb"))
        .transpose()?;

    let raw_media_root = cli
        .media_root
        .map(|p| resolve_path(&p))
        .unwrap_or_else(|| store.db_dir().join("media"));
    for sub in [".uploads", "tv", "movies"] {
        let dir = raw_media_root.join(sub);
        std::fs::create_dir_all(&dir).map_err(|e| {
            format!(
                "Failed to initialize media directory {}: {e}",
                dir.display()
            )
        })?;
    }
    let media_root = canonicalize_clean(&raw_media_root).unwrap_or(raw_media_root);

    let _ = store.prune_expired_sessions();
    let stale_cleaned = cleanup_stale_uploads(&store, &media_root);
    if stale_cleaned > 0 {
        tracing::info!("Cleaned up {stale_cleaned} stale upload session(s)");
    }

    let signup_passcode = cli
        .signup_passcode
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env_var_trimmed("NOTFLIX_SIGNUP_PASSCODE"));
    if let Some(code) = signup_passcode {
        store
            .set_signup_passcode(&code)
            .map_err(|e| format!("Failed to configure signup passcode: {e}"))?;
    }

    if let Some(quota) = default_quota_bytes {
        if store
            .get_default_quota_bytes()
            .map_err(|e| format!("Failed to read default quota: {e}"))?
            .is_none()
        {
            store
                .set_default_quota_bytes(Some(quota))
                .map_err(|e| format!("Failed to store default quota: {e}"))?;
        }
    }

    let listener = TcpListener::bind((cli.host.as_str(), cli.port))
        .await
        .map_err(|e| format!("Failed to bind to {}:{}: {e}", cli.host, cli.port))?;
    let actual_addr: SocketAddr = listener
        .local_addr()
        .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], cli.port)));
    let url = format!("http://{actual_addr}");

    let user_count = store.user_count().unwrap_or(0);
    let signup_enabled = store.is_signup_enabled().unwrap_or(false);

    println!("Notflix Server v{} is running at {url}", notflix::VERSION);
    println!("Database:   {}", store.db_path().display());
    println!("Media root: {}", media_root.display());
    println!("Auth:       enabled ({user_count} registered user(s))");
    if user_count == 0 {
        println!(
            "Setup:      first-run setup required — open {url} to create the admin account, or run `notflix-server user add <name> --admin`"
        );
    }
    println!(
        "Signup:     {}",
        if signup_enabled {
            "enabled (invite passcode required)"
        } else {
            "disabled"
        }
    );
    if cli.trust_proxy {
        println!("Proxy:      trusting X-Forwarded-For / X-Forwarded-Proto headers");
    }
    println!("Press Ctrl+C to stop.");

    let ffmpeg_manager = init_ffmpeg_manager(cli.no_ffmpeg_download);
    let server_config = ServerConfig {
        auth_enabled: true,
        media_root: Some(media_root),
        min_free_bytes,
        default_quota_bytes: None,
        trust_proxy: cli.trust_proxy,
    };

    let state = AppState::new(store, cli.static_dir, None, None, cli.quiet)
        .with_ffmpeg_manager(ffmpeg_manager)
        .with_server_config(server_config);
    let bg_processor = state.start_background_processor();
    let app = build_router(state);

    let serve_res = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await;
    bg_processor.abort();
    serve_res.map_err(|e| format!("Server error: {e}"))?;

    println!("\nShutting down Notflix Server...");
    Ok(())
}

async fn run() -> Result<(), String> {
    let mut cli = Cli::parse();
    let resolved_db = cli.db.clone().unwrap_or_else(default_server_db_path);
    let store = NotflixStore::new(Some(resolved_db))
        .map_err(|e| format!("Failed to initialize database: {e}"))?;
    match cli.command.take() {
        Some(command) => handle_subcommand(&store, command),
        None => run_server(cli, store).await,
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}
