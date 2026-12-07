use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, anyhow};
use clap::{Parser, Subcommand};
use fathom_client::api::{FathomClient, wait_for_server};
use fathom_client::registry::{
    DEFAULT_LOCAL_LISTEN_ADDR, DEFAULT_LOCAL_SERVER_ID, LocalServerRecord, ServerOrigin,
    ServerTarget, discover_all_servers, load_local_server, next_available_local_port, parse_dotenv,
    resolve_fathom_home, save_local_server, server_db_path, server_dir, server_env_path,
    validate_server_id,
};
use fathom_client::server_ctl::{
    is_pid_alive, probe_server_health, start_local_server, stop_local_server,
};
use fathom_client::tui::{WorkbenchOptions, run_workbench};
use fathom_client::wizard::{WizardOutcome, run_setup_wizard_standalone};
use fathom_protocol::RoomId;
use fathom_server::ServerOptions;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "fathom")]
#[command(about = "Fathom v2 CLI server manager and multi-server TUI workbench")]
struct Cli {
    /// Skip auto-starting stopped local servers when opening the workbench.
    #[arg(long, global = true)]
    no_autostart: bool,

    /// Connect directly to a single Fathom server URL without touching ~/.fathom.
    #[arg(long, global = true)]
    server: Option<String>,

    /// Bearer token for --server direct connection (falls back to FATHOM_TOKEN).
    #[arg(long, global = true)]
    token: Option<String>,

    /// Initial room ID to focus on startup.
    #[arg(long, global = true)]
    room: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Launch the interactive Setup Wizard to add a local or remote server.
    Setup,
    /// Manage local Fathom server instances.
    Server {
        #[command(subcommand)]
        action: ServerCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ServerCommand {
    /// Start a managed local server in the background.
    Start {
        #[arg(long, default_value = DEFAULT_LOCAL_SERVER_ID)]
        id: String,
        #[arg(long)]
        addr: Option<SocketAddr>,
    },
    /// Run a Fathom server in the foreground.
    Serve {
        #[arg(long, default_value = DEFAULT_LOCAL_SERVER_ID)]
        id: String,
        #[arg(long)]
        addr: Option<SocketAddr>,
        /// Explicit SQLite DB path (unmanaged custom mode).
        #[arg(long)]
        db_path: Option<PathBuf>,
    },
    /// Stop a running managed local server gracefully.
    Stop {
        #[arg(long, default_value = DEFAULT_LOCAL_SERVER_ID)]
        id: String,
    },
    /// List all registered local and remote servers.
    List,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    // Load `.env` strictly on single-threaded startup before spawning Tokio worker threads.
    if let Some(Command::Server {
        action: ServerCommand::Serve {
            id, db_path: None, ..
        },
    }) = &cli.command
        && validate_server_id(id).is_ok()
        && let Ok(home) = resolve_fathom_home()
    {
        load_dotenv_if_present(&server_env_path(&home, id));
    }
    load_dotenv_if_present(Path::new(".env"));

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main(cli))
}

async fn async_main(cli: Cli) -> Result<()> {
    match cli.command {
        Some(Command::Server { action }) => run_server_command(action).await,
        Some(Command::Setup) => {
            let home = resolve_fathom_home()?;
            match run_setup_wizard_standalone(&home, true).await? {
                WizardOutcome::Added(_) => {
                    let targets = discover_all_servers(&home)?;
                    let targets = ensure_local_servers(&home, targets, !cli.no_autostart).await;
                    run_workbench(WorkbenchOptions {
                        home: Some(home),
                        initial_servers: targets,
                        initial_room: cli.room.map(RoomId::new),
                    })
                    .await
                }
                WizardOutcome::Cancelled => Ok(()),
            }
        }
        None => run_client_entry(cli).await,
    }
}

async fn run_client_entry(cli: Cli) -> Result<()> {
    if let Some(server_url) = cli.server {
        let token = cli
            .token
            .or_else(|| {
                std::env::var("FATHOM_TOKEN")
                    .ok()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
            })
            .ok_or_else(|| {
                anyhow!("--server mode requires --token or FATHOM_TOKEN environment variable")
            })?;
        wait_for_server(&server_url, Duration::from_secs(15)).await?;
        let target = ServerTarget {
            id: "direct".to_string(),
            server_url: server_url.trim_end_matches('/').to_string(),
            token,
            actor_id: None,
            origin: ServerOrigin::Remote,
        };
        return run_workbench(WorkbenchOptions {
            home: None,
            initial_servers: vec![target],
            initial_room: cli.room.map(RoomId::new),
        })
        .await;
    }

    let home = resolve_fathom_home()?;
    let mut targets = discover_all_servers(&home)?;
    if targets.is_empty() {
        match run_setup_wizard_standalone(&home, true).await? {
            WizardOutcome::Added(_) => {
                targets = discover_all_servers(&home)?;
            }
            WizardOutcome::Cancelled => return Ok(()),
        }
    }

    let targets = ensure_local_servers(&home, targets, !cli.no_autostart).await;
    run_workbench(WorkbenchOptions {
        home: Some(home),
        initial_servers: targets,
        initial_room: cli.room.map(RoomId::new),
    })
    .await
}

async fn ensure_local_servers(
    home: &Path,
    mut targets: Vec<ServerTarget>,
    autostart: bool,
) -> Vec<ServerTarget> {
    if !autostart {
        return targets;
    }
    for target in &mut targets {
        if !matches!(target.origin, ServerOrigin::Local { .. }) {
            continue;
        }
        if probe_server_health(&target.server_url).await {
            continue;
        }
        if let Ok(rec) = start_local_server(home, &target.id, None).await {
            target.server_url = format!("http://{}", rec.listen_addr);
            target.token = rec.admin_token;
            target.origin = ServerOrigin::Local {
                db_path: server_db_path(home, &rec.id),
                listen_addr: rec.listen_addr,
                pid: rec.pid,
            };
        }
    }
    targets
}

async fn run_server_command(action: ServerCommand) -> Result<()> {
    match action {
        ServerCommand::Serve { id, addr, db_path } => {
            tracing_subscriber::fmt()
                .with_env_filter(EnvFilter::from_default_env())
                .with_target(false)
                .compact()
                .init();

            if let Some(custom_db_path) = db_path {
                let listen_addr: SocketAddr = addr
                    .unwrap_or_else(|| DEFAULT_LOCAL_LISTEN_ADDR.parse().expect("valid default"));
                let started =
                    fathom_server::start_server(ServerOptions::new(custom_db_path, listen_addr))
                        .await?;
                if let Some(token) = &started.bootstrap_admin_token {
                    println!("Bootstrap admin token (save now, shown once): {token}");
                    let _ = std::io::stdout().flush();
                }
                return started.run_with_shutdown(shutdown_signal()).await;
            }

            let home = resolve_fathom_home()?;
            validate_server_id(&id)?;
            std::fs::create_dir_all(server_dir(&home, &id))?;

            let existing = load_local_server(&home, &id)?;
            let listen_addr: SocketAddr = match addr {
                Some(a) => a,
                None => match existing.as_ref() {
                    Some(rec) => rec.listen_addr.parse()?,
                    None if id == DEFAULT_LOCAL_SERVER_ID => {
                        DEFAULT_LOCAL_LISTEN_ADDR.parse().expect("valid default")
                    }
                    None => SocketAddr::from(([127, 0, 0, 1], next_available_local_port(&home))),
                },
            };

            let db_path = server_db_path(&home, &id);
            let started =
                fathom_server::start_server(ServerOptions::new(db_path, listen_addr)).await?;

            if let Some(token) = &started.bootstrap_admin_token {
                println!("Bootstrap admin token (save now, shown once): {token}");
                let _ = std::io::stdout().flush();
            }

            let admin_token = started
                .bootstrap_admin_token
                .clone()
                .or_else(|| existing.as_ref().map(|rec| rec.admin_token.clone()))
                .unwrap_or_default();
            let created_at = existing
                .as_ref()
                .map(|rec| rec.created_at_unix_ms)
                .unwrap_or_else(now_unix_ms);

            let mut record = LocalServerRecord {
                id: id.clone(),
                listen_addr: started.addr.to_string(),
                admin_token,
                pid: Some(std::process::id()),
                created_at_unix_ms: created_at,
            };
            save_local_server(&home, &record)?;

            let result = started.run_with_shutdown(shutdown_signal()).await;
            record.pid = None;
            let _ = save_local_server(&home, &record);
            result
        }
        ServerCommand::Start { id, addr } => {
            let home = resolve_fathom_home()?;
            let rec = start_local_server(&home, &id, addr).await?;
            println!(
                "Started local server `{}` on http://{} (pid={})",
                rec.id,
                rec.listen_addr,
                rec.pid.map_or_else(|| "-".to_string(), |p| p.to_string())
            );
            Ok(())
        }
        ServerCommand::Stop { id } => {
            let home = resolve_fathom_home()?;
            if stop_local_server(&home, &id).await? {
                println!("Stopped local server `{id}`.");
            } else {
                println!("Local server `{id}` is not running.");
            }
            Ok(())
        }
        ServerCommand::List => {
            let home = resolve_fathom_home()?;
            let targets = discover_all_servers(&home)?;
            if targets.is_empty() {
                println!("No registered servers in {}.", home.display());
                println!("Run `fathom setup` or `fathom server start`.");
                return Ok(());
            }
            println!(
                "{:<16} {:<8} {:<10} {:<8} URL / ACTOR",
                "ID", "TYPE", "STATUS", "PID"
            );
            for target in targets {
                let healthy = probe_server_health(&target.server_url).await;
                let (kind, pid_str, detail) = match &target.origin {
                    ServerOrigin::Local { pid, .. } => {
                        let pid_label = match pid {
                            Some(p) if is_pid_alive(*p) => p.to_string(),
                            _ => "-".to_string(),
                        };
                        ("local", pid_label, target.server_url.clone())
                    }
                    ServerOrigin::Remote => {
                        let actor = target
                            .actor_id
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| "?".to_string());
                        (
                            "remote",
                            "-".to_string(),
                            format!("{} (actor={actor})", target.server_url),
                        )
                    }
                };
                let status = if healthy {
                    "running"
                } else if kind == "local" {
                    "stopped"
                } else {
                    "offline"
                };
                if healthy {
                    let me_note = FathomClient::new(&target.server_url, &target.token)
                        .me()
                        .await
                        .ok()
                        .map(|m| format!("{} (actor={})", target.server_url, m.actor.id))
                        .unwrap_or(detail);
                    println!(
                        "{:<16} {:<8} {:<10} {:<8} {}",
                        target.id, kind, status, pid_str, me_note
                    );
                } else {
                    println!(
                        "{:<16} {:<8} {:<10} {:<8} {}",
                        target.id, kind, status, pid_str, detail
                    );
                }
            }
            Ok(())
        }
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn load_dotenv_if_present(path: &Path) {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return;
    };
    for (key, val) in parse_dotenv(&contents) {
        if std::env::var_os(&key).is_some() {
            continue;
        }
        // SAFETY: called once on the initial thread at the very start of `main()` before any
        // worker threads are spawned.
        unsafe {
            std::env::set_var(key, val);
        }
    }
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}
