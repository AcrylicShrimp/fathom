use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use fathom_protocol::{
    Actor, ActorId, CommitConfigGenerationRequest, ModelApi, ModelProfile, Room, RoomEventKind,
    RoomId,
};

use crate::api::FathomClient;
use crate::registry::{
    DEFAULT_LOCAL_LISTEN_ADDR, DEFAULT_LOCAL_SERVER_ID, LocalServerRecord, load_local_server,
    next_available_local_port, save_local_server, server_dir, server_log_path, validate_server_id,
};
use crate::util::now_unix_ms;

pub const STARTER_AGENT_ID: &str = "fathom";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalModelBootstrap {
    pub api: ModelApi,
    pub base_url: String,
    pub model: String,
    pub api_key_env: Option<String>,
    pub context_window: Option<u32>,
    pub reasoning_effort: Option<String>,
}

pub fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

pub async fn probe_server_health(server_url: &str) -> bool {
    let client = FathomClient::new(server_url, "");
    tokio::time::timeout(Duration::from_millis(1200), client.health())
        .await
        .is_ok_and(|res| res.is_ok())
}

pub async fn start_local_server(
    home: &Path,
    id: &str,
    addr_override: Option<SocketAddr>,
) -> Result<LocalServerRecord> {
    validate_server_id(id)?;

    let existing = load_local_server(home, id)?;
    if let Some(rec) = existing.as_ref()
        && probe_server_health(&format!("http://{}", rec.listen_addr)).await
    {
        return Ok(rec.clone());
    }

    let listen_addr = match addr_override {
        Some(addr) => addr.to_string(),
        None => match existing.as_ref() {
            Some(rec) => rec.listen_addr.clone(),
            None if id == DEFAULT_LOCAL_SERVER_ID => DEFAULT_LOCAL_LISTEN_ADDR.to_string(),
            None => format!("127.0.0.1:{}", next_available_local_port(home)),
        },
    };

    let dir = server_dir(home, id);
    fs::create_dir_all(&dir)?;
    let log_path = server_log_path(home, id);
    let stdout_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open {}", log_path.display()))?;
    let stderr_file = stdout_file.try_clone()?;

    let exe = std::env::current_exe().context("failed to locate current executable")?;
    let mut cmd = Command::new(exe);
    cmd.args(["server", "serve", "--id", id, "--addr", &listen_addr])
        .env("FATHOM_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn local server `{id}`"))?;

    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            let tail = read_log_tail(&log_path, 25);
            bail!(
                "local server `{id}` exited early ({status}). log {}:\n{tail}",
                log_path.display()
            );
        }

        if let Ok(Some(rec)) = load_local_server(home, id)
            && !rec.admin_token.is_empty()
            && probe_server_health(&format!("http://{}", rec.listen_addr)).await
        {
            return Ok(rec);
        }

        if Instant::now() >= deadline {
            let tail = read_log_tail(&log_path, 25);
            bail!(
                "timed out waiting for local server `{id}` on {listen_addr}. log {}:\n{tail}",
                log_path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub async fn stop_local_server(home: &Path, id: &str) -> Result<bool> {
    validate_server_id(id)?;
    let Some(mut rec) = load_local_server(home, id)? else {
        bail!(
            "local server `{id}` is not registered in {}",
            home.display()
        );
    };

    let Some(pid) = rec.pid else {
        return Ok(false);
    };
    if !is_pid_alive(pid) {
        rec.pid = None;
        save_local_server(home, &rec)?;
        return Ok(false);
    }

    #[cfg(unix)]
    {
        let status = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("failed to invoke kill -TERM")?;
        if !status.success() {
            bail!("failed to send SIGTERM to pid {pid}");
        }
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    while is_pid_alive(pid) {
        if Instant::now() >= deadline {
            return Err(anyhow!(
                "timed out waiting for local server `{id}` (pid {pid}) to exit"
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    rec.pid = None;
    save_local_server(home, &rec)?;
    Ok(true)
}

pub async fn bootstrap_local_server_with_starter_agent(
    client: &FathomClient,
    cfg: &LocalModelBootstrap,
) -> Result<Room> {
    let exported = client.export_config().await?;
    let mut payload = exported.generation.payload;
    let gen_id = exported.generation.gen_id;

    let default_context_window = cfg.context_window.or(Some(match cfg.api {
        ModelApi::Gemini => 1_048_576,
        ModelApi::OpenResponses => 32_768,
    }));
    let api_key_env = cfg
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let make_profile = |id: &str,
                        temp: Option<f32>,
                        max_tokens: Option<u32>,
                        effort: Option<String>| ModelProfile {
        id: id.to_string(),
        api: cfg.api,
        base_url: cfg.base_url.trim().to_string(),
        model: cfg.model.trim().to_string(),
        api_key_env: api_key_env.clone(),
        temperature: temp,
        max_tokens,
        context_window: default_context_window,
        reasoning_effort: effort,
    };

    let mut model_profiles = BTreeMap::new();
    model_profiles.insert(
        "default".to_string(),
        make_profile("default", Some(0.2), None, cfg.reasoning_effort.clone()),
    );
    model_profiles.insert(
        "router".to_string(),
        make_profile("router", Some(0.0), Some(512), Some("low".to_string())),
    );
    if cfg.api == ModelApi::Gemini {
        let (med_id, low_id) = if cfg.model.trim() == "gemini-4-hydrogen" {
            ("hydrogen-medium", "hydrogen-low")
        } else {
            ("medium", "low")
        };
        model_profiles.insert(
            med_id.to_string(),
            make_profile(med_id, Some(0.2), None, Some("medium".to_string())),
        );
        model_profiles.insert(
            low_id.to_string(),
            make_profile(low_id, Some(0.2), None, Some("low".to_string())),
        );
    }

    payload.global.default_model_profile_id = "default".to_string();
    payload.global.router_model_profile_id = Some("router".to_string());
    payload.global.model_profiles = model_profiles;

    let starter_id = ActorId::new(STARTER_AGENT_ID);
    let starter_soul = concat!(
        "You are `@fathom`, the user's primary coordinator and assistant in `#lobby`.\n",
        "- You have `harness`, `history`, `memory`, `filesystem`, and `shell` domains.\n",
        "- Before creating teammates or rooms for a multi-room workflow, design the room topology, static vs mutable state boundaries (`soul` vs scoped `MemoryStore`s using `only_in_rooms` with clear key/reset conventions in `purpose`), and required `capability_domains` (`memory`, `history`, etc.).\n",
        "- Help the user directly OR use `harness__*` tools and `room__post_message` (optional `room_id` for rooms you participate in) to orchestrate workflows, attach workspaces (`workspace://...`), schedule tasks/curators, or adjust prompts and models.\n",
        "- Always confirm with concrete tool outputs before claiming state changed, and keep replies concise."
    )
    .to_string();

    if !payload.actors.contains_key(&starter_id) {
        payload.actors.insert(
            starter_id.clone(),
            Actor {
                id: starter_id.clone(),
                display_name: "Fathom".to_string(),
                profile: "Harness coordinator and general assistant".to_string(),
                debounce_ms: 0,
                disabled: false,
                created_at_unix_ms: now_unix_ms(),
            },
        );
    }
    payload.managed_agents.insert(
        starter_id.clone(),
        fathom_protocol::ManagedAgent {
            actor_id: starter_id.clone(),
            soul: starter_soul,
            model_profile_id: None,
            capability_domains: BTreeSet::from([
                "filesystem".to_string(),
                "harness".to_string(),
                "history".to_string(),
                "memory".to_string(),
                "shell".to_string(),
            ]),
        },
    );

    let _ = client
        .commit_config_generation(&CommitConfigGenerationRequest {
            parent_gen_id: gen_id,
            reason: "setup wizard: configure model profiles and starter @fathom agent".to_string(),
            payload,
        })
        .await?;

    let lobby_id = RoomId::new("lobby");
    let room = match client.get_room(&lobby_id).await? {
        Some(existing) => existing,
        None => client.create_room(Some(lobby_id.clone()), "Lobby").await?,
    };

    let admin_id = ActorId::new("admin");
    let mut additions = Vec::new();
    if !room.participants.contains(&admin_id) {
        additions.push(RoomEventKind::ParticipantAdded {
            target_actor_id: admin_id,
        });
    }
    if !room.participants.contains(&starter_id) {
        additions.push(RoomEventKind::ParticipantAdded {
            target_actor_id: starter_id,
        });
    }
    if !additions.is_empty() {
        let _ = client.append_room_events(&room.id, additions).await?;
    }

    let refreshed = client.get_room(&room.id).await?.unwrap_or(room);
    Ok(refreshed)
}

fn read_log_tail(path: &Path, lines: usize) -> String {
    let Ok(raw) = fs::read_to_string(path) else {
        return "(no log output)".to_string();
    };
    let all: Vec<&str> = raw.lines().collect();
    let start = all.len().saturating_sub(lines);
    all[start..].join("\n")
}
