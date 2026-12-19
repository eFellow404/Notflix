//! Dedicated multi-user server CLI binary for Notflix (`notflix-server`).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tokio::net::TcpListener;

use notflix::server::{build_router, cleanup_stale_vault_uploads, AppState, ServerConfig};
use notflix::storage::{default_server_db_path, NotflixStore, UserRecord};
use notflix::util::{canonicalize_clean, env_var_trimmed, init_tracing, resolve_path};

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

    /// Retained for CLI compatibility (no-op in E2EE mode; media processing runs in the browser)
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
    /// List all user accounts
    List,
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

fn init_media_root(
    media_root_arg: Option<PathBuf>,
    store: &NotflixStore,
) -> Result<PathBuf, String> {
    let raw_media_root = media_root_arg
        .map(|p| resolve_path(&p))
        .unwrap_or_else(|| store.db_dir().join("media"));
    for sub in [".uploads", "vault"] {
        let dir = raw_media_root.join(sub);
        std::fs::create_dir_all(&dir).map_err(|e| {
            format!(
                "Failed to initialize vault directory {}: {e}",
                dir.display()
            )
        })?;
    }
    Ok(canonicalize_clean(&raw_media_root).unwrap_or(raw_media_root))
}

fn apply_startup_settings(
    store: &NotflixStore,
    signup_passcode_arg: Option<String>,
    default_quota_bytes: Option<u64>,
) -> Result<(), String> {
    let signup_passcode = signup_passcode_arg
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
    Ok(())
}

fn print_startup_banner(
    store: &NotflixStore,
    media_root: &std::path::Path,
    url: &str,
    trust_proxy: bool,
) {
    let user_count = store.user_count().unwrap_or(0);
    let signup_enabled = store.is_signup_enabled().unwrap_or(false);

    println!("Notflix Server v{} is running at {url}", notflix::VERSION);
    println!("Database:   {}", store.db_path().display());
    println!("Media root: {}", media_root.display());
    println!("Auth:       enabled ({user_count} registered user(s))");
    println!("E2EE Vault: mandatory zero-knowledge post-quantum mode");
    if user_count == 0 {
        println!(
            "Setup:      first-run setup required — open {url} in a browser to generate the admin PQ keypair"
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
    if trust_proxy {
        println!("Proxy:      trusting X-Forwarded-For / X-Forwarded-Proto headers");
    }
    println!("Press Ctrl+C to stop.");
}

async fn run_server(cli: Cli, store: NotflixStore) -> Result<(), String> {
    init_tracing(cli.quiet);

    let min_free_bytes = gib_to_bytes_u64(cli.min_free_gb, "--min-free-gb")?;
    let default_quota_bytes = cli
        .default_quota_gb
        .map(|gb| gib_to_bytes_u64(gb, "--default-quota-gb"))
        .transpose()?;

    let media_root = init_media_root(cli.media_root, &store)?;

    let _ = store.prune_expired_sessions();
    let stale_cleaned = cleanup_stale_vault_uploads(&store, &media_root);
    if stale_cleaned > 0 {
        tracing::info!("Cleaned up {stale_cleaned} stale vault upload session(s)");
    }

    apply_startup_settings(&store, cli.signup_passcode, default_quota_bytes)?;

    let listener = TcpListener::bind((cli.host.as_str(), cli.port))
        .await
        .map_err(|e| format!("Failed to bind to {}:{}: {e}", cli.host, cli.port))?;
    let actual_addr: SocketAddr = listener
        .local_addr()
        .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], cli.port)));
    let url = format!("http://{actual_addr}");

    print_startup_banner(&store, &media_root, &url, cli.trust_proxy);

    let server_config = ServerConfig {
        auth_enabled: true,
        e2ee_enabled: true,
        media_root: Some(media_root),
        min_free_bytes,
        default_quota_bytes: None,
        trust_proxy: cli.trust_proxy,
    };

    let state = AppState::new(store, cli.static_dir, None, None, cli.quiet)
        .with_server_config(server_config);
    let app = build_router(state);

    let serve_res = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await;
    serve_res.map_err(|e| format!("Server error: {e}"))?;

    println!("\nShutting down Notflix Server...");
    Ok(())
}

async fn run() -> Result<(), String> {
    let mut cli = Cli::parse();
    let resolved_db = cli.db.clone().unwrap_or_else(default_server_db_path);
    let store = NotflixStore::new(Some(resolved_db))
        .map_err(|e| format!("Failed to initialize database: {e}"))?;
    if store
        .has_legacy_plaintext_data()
        .map_err(|e| format!("Failed to inspect database schema: {e}"))?
    {
        return Err(
            "Refusing to start notflix-server: this database contains legacy plaintext shows or non-E2EE user accounts. Mandatory zero-knowledge E2EE requires a fresh server database (pass --db <new-path>); local `notflix` databases remain fully supported by the desktop binary.".to_string(),
        );
    }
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
