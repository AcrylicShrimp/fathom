use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, anyhow};
use clap::{Parser, Subcommand};
use fathom_client::ClientConfig;
use fathom_protocol::{ActorId, RoomId};
use fathom_server::ServerOptions;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "fathom")]
#[command(about = "Fathom v2 control plane and multi-actor room TUI")]
struct Cli {
    #[arg(long, global = true, default_value = "127.0.0.1:7700")]
    addr: SocketAddr,

    #[arg(long, global = true, default_value = "http://127.0.0.1:7700")]
    server: String,

    #[arg(long, global = true, default_value = ".fathom/fathom.db")]
    db_path: PathBuf,

    #[arg(long, global = true)]
    token: Option<String>,

    #[arg(long, global = true, default_value = "admin")]
    actor: String,

    #[arg(long, global = true)]
    room: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    Server,
    Client,
    Both,
}

fn main() -> Result<()> {
    // Load `.env` strictly on single-threaded startup before spawning the async runtime.
    load_dotenv_if_present(Path::new(".env"));

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main())
}

async fn async_main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_target(false)
        .compact()
        .init();

    let cli = Cli::parse();
    let room_id = cli.room.map(RoomId::new);
    let actor_id = ActorId::new(cli.actor);
    let configured_token = cli.token.or_else(|| {
        std::env::var("FATHOM_TOKEN")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    });

    match cli.command {
        Some(Command::Server) => {
            fathom_server::serve(ServerOptions::new(cli.db_path, cli.addr)).await
        }
        Some(Command::Client) => {
            let token = configured_token.ok_or_else(|| {
                anyhow!("client mode requires --token or FATHOM_TOKEN environment variable")
            })?;
            fathom_client::wait_for_server(&cli.server, Duration::from_secs(15)).await?;
            fathom_client::run_tui(ClientConfig {
                server_url: cli.server,
                token,
                actor_id,
                room_id,
            })
            .await
        }
        Some(Command::Both) | None => {
            let started =
                fathom_server::start_server(ServerOptions::new(cli.db_path, cli.addr)).await?;
            let server_url = format!("http://{}", started.addr);
            let token = configured_token
                .or_else(|| started.bootstrap_admin_token.clone())
                .ok_or_else(|| {
                    anyhow!(
                        "existing database requires --token or FATHOM_TOKEN to launch the TUI client"
                    )
                })?;

            let server_task = tokio::spawn(async move { started.run().await });
            fathom_client::wait_for_server(&server_url, Duration::from_secs(15)).await?;
            let client_result = fathom_client::run_tui(ClientConfig {
                server_url,
                token,
                actor_id,
                room_id,
            })
            .await;
            server_task.abort();
            let _ = server_task.await;
            client_result
        }
    }
}

fn load_dotenv_if_present(path: &Path) {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return;
    };
    for raw_line in contents.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let without_export = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        let Some((raw_key, raw_val)) = without_export.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() || key.contains(char::is_whitespace) {
            continue;
        }
        if std::env::var_os(key).is_some() {
            continue;
        }
        let val = strip_optional_quotes(raw_val.trim());
        // SAFETY: called once on the initial thread at the very start of `main()` before any
        // worker threads are spawned.
        unsafe {
            std::env::set_var(key, val);
        }
    }
}

fn strip_optional_quotes(value: &str) -> &str {
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}
