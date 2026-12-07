use std::fs::{self, OpenOptions};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use crate::api::FathomClient;
use crate::registry::{
    DEFAULT_LOCAL_LISTEN_ADDR, DEFAULT_LOCAL_SERVER_ID, LocalServerRecord, load_local_server,
    next_available_local_port, save_local_server, server_dir, server_log_path, validate_server_id,
};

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

fn read_log_tail(path: &Path, lines: usize) -> String {
    let Ok(raw) = fs::read_to_string(path) else {
        return "(no log output)".to_string();
    };
    let all: Vec<&str> = raw.lines().collect();
    let start = all.len().saturating_sub(lines);
    all[start..].join("\n")
}
