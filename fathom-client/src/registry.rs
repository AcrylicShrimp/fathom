use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use fathom_protocol::{ActorId, RoomId};
use serde::{Deserialize, Serialize};

use crate::util::now_unix_ms;

pub const DEFAULT_LOCAL_SERVER_ID: &str = "local";
pub const DEFAULT_LOCAL_PORT_START: u16 = 7700;
pub const DEFAULT_LOCAL_LISTEN_ADDR: &str = "127.0.0.1:7700";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalServerRecord {
    pub id: String,
    pub listen_addr: String,
    pub admin_token: String,
    #[serde(default)]
    pub pid: Option<u32>,
    pub created_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteServerProfile {
    pub id: String,
    pub server_url: String,
    pub token: String,
    pub actor_id: ActorId,
    pub created_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTarget {
    pub server_id: String,
    pub room_id: RoomId,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRegistry {
    #[serde(default)]
    pub remotes: BTreeMap<String, RemoteServerProfile>,
    #[serde(default)]
    pub last_active: Option<ActiveTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerOrigin {
    Local {
        db_path: PathBuf,
        listen_addr: String,
        pid: Option<u32>,
    },
    Remote,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerTarget {
    pub id: String,
    pub server_url: String,
    pub token: String,
    pub actor_id: Option<ActorId>,
    pub origin: ServerOrigin,
}

pub fn resolve_fathom_home() -> Result<PathBuf> {
    if let Ok(raw) = std::env::var("FATHOM_HOME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let home = std::env::var("HOME")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow!("cannot determine home directory (set HOME or FATHOM_HOME)"))?;
    Ok(PathBuf::from(home).join(".fathom"))
}

pub fn validate_server_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 48 {
        bail!("server id must be 1..=48 characters");
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("server id `{id}` must contain only ASCII letters, digits, `-`, or `_`");
    }
    Ok(())
}

pub fn servers_dir(home: &Path) -> PathBuf {
    home.join("servers")
}

pub fn server_dir(home: &Path, id: &str) -> PathBuf {
    servers_dir(home).join(id)
}

pub fn server_db_path(home: &Path, id: &str) -> PathBuf {
    server_dir(home, id).join("fathom.db")
}

pub fn server_meta_path(home: &Path, id: &str) -> PathBuf {
    server_dir(home, id).join("server.json")
}

pub fn server_env_path(home: &Path, id: &str) -> PathBuf {
    server_dir(home, id).join(".env")
}

pub fn server_log_path(home: &Path, id: &str) -> PathBuf {
    server_dir(home, id).join("server.log")
}

pub fn client_config_path(home: &Path) -> PathBuf {
    home.join("client.json")
}

pub fn load_local_server(home: &Path, id: &str) -> Result<Option<LocalServerRecord>> {
    validate_server_id(id)?;
    let path = server_meta_path(home, id);
    if !path.exists() {
        return Ok(None);
    }
    let raw =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let rec: LocalServerRecord = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    Ok(Some(rec))
}

pub fn save_local_server(home: &Path, record: &LocalServerRecord) -> Result<()> {
    validate_server_id(&record.id)?;
    let path = server_meta_path(home, &record.id);
    let encoded = serde_json::to_string_pretty(record)?;
    write_secret_file(&path, format!("{encoded}\n").as_bytes())
}

pub fn list_local_servers(home: &Path) -> Result<Vec<LocalServerRecord>> {
    let dir = servers_dir(home);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut records = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let meta_path = entry.path().join("server.json");
        if !meta_path.exists() {
            continue;
        }
        let raw = fs::read_to_string(&meta_path)
            .with_context(|| format!("failed to read {}", meta_path.display()))?;
        let rec: LocalServerRecord = serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in {}", meta_path.display()))?;
        records.push(rec);
    }
    records.sort_by(|a, b| {
        (a.id != DEFAULT_LOCAL_SERVER_ID, &a.id).cmp(&(b.id != DEFAULT_LOCAL_SERVER_ID, &b.id))
    });
    Ok(records)
}

pub fn load_client_registry(home: &Path) -> Result<ClientRegistry> {
    let path = client_config_path(home);
    if !path.exists() {
        return Ok(ClientRegistry::default());
    }
    let raw =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("invalid JSON in {}", path.display()))
}

pub fn save_client_registry(home: &Path, registry: &ClientRegistry) -> Result<()> {
    let path = client_config_path(home);
    let encoded = serde_json::to_string_pretty(registry)?;
    write_secret_file(&path, format!("{encoded}\n").as_bytes())
}

pub fn upsert_remote_server(home: &Path, profile: RemoteServerProfile) -> Result<()> {
    validate_server_id(&profile.id)?;
    let mut reg = load_client_registry(home)?;
    reg.remotes.insert(profile.id.clone(), profile);
    save_client_registry(home, &reg)
}

pub fn save_last_active(home: &Path, server_id: &str, room_id: &RoomId) -> Result<()> {
    let mut reg = load_client_registry(home)?;
    reg.last_active = Some(ActiveTarget {
        server_id: server_id.to_string(),
        room_id: room_id.clone(),
    });
    save_client_registry(home, &reg)
}

pub fn discover_all_servers(home: &Path) -> Result<Vec<ServerTarget>> {
    let locals = list_local_servers(home)?;
    let registry = load_client_registry(home)?;
    let mut out = Vec::new();
    let mut seen_ids = BTreeSet::new();

    for rec in locals {
        seen_ids.insert(rec.id.clone());
        let db_path = server_db_path(home, &rec.id);
        let server_url = format!("http://{}", rec.listen_addr);
        out.push(ServerTarget {
            id: rec.id,
            server_url,
            token: rec.admin_token,
            actor_id: Some(ActorId::new("admin")),
            origin: ServerOrigin::Local {
                db_path,
                listen_addr: rec.listen_addr,
                pid: rec.pid,
            },
        });
    }

    for (id, remote) in registry.remotes {
        if seen_ids.contains(&id) {
            continue;
        }
        out.push(ServerTarget {
            id,
            server_url: remote.server_url,
            token: remote.token,
            actor_id: Some(remote.actor_id),
            origin: ServerOrigin::Remote,
        });
    }

    Ok(out)
}

pub fn next_available_local_server_id(home: &Path) -> Result<String> {
    let existing_local: BTreeSet<String> = list_local_servers(home)?
        .into_iter()
        .map(|r| r.id)
        .collect();
    let existing_remote: BTreeSet<String> =
        load_client_registry(home)?.remotes.into_keys().collect();
    if !existing_local.contains(DEFAULT_LOCAL_SERVER_ID)
        && !existing_remote.contains(DEFAULT_LOCAL_SERVER_ID)
    {
        return Ok(DEFAULT_LOCAL_SERVER_ID.to_string());
    }
    for idx in 2..=999 {
        let candidate = format!("{DEFAULT_LOCAL_SERVER_ID}-{idx}");
        if !existing_local.contains(&candidate) && !existing_remote.contains(&candidate) {
            return Ok(candidate);
        }
    }
    Ok(format!("local-{}", now_unix_ms()))
}

pub fn next_available_local_port(home: &Path) -> u16 {
    let mut used = BTreeSet::new();
    if let Ok(locals) = list_local_servers(home) {
        for rec in locals {
            if let Ok(addr) = rec.listen_addr.parse::<SocketAddr>() {
                used.insert(addr.port());
            }
        }
    }

    for port in DEFAULT_LOCAL_PORT_START..=65000 {
        if used.contains(&port) {
            continue;
        }
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    0
}

pub fn parse_dotenv(contents: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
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
        let val = decode_dotenv_value(raw_val.trim());
        pairs.push((key.to_string(), val));
    }
    pairs
}

pub fn upsert_dotenv_var(path: &Path, key: &str, value: &str) -> Result<()> {
    let trimmed_key = key.trim();
    if trimmed_key.is_empty()
        || !trimmed_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        bail!("environment variable name `{key}` must use only ASCII letters, digits, and `_`");
    }
    if value.contains('\n') || value.contains('\r') {
        bail!("environment variable value must be single-line");
    }

    let formatted_val = encode_dotenv_value(value);
    let new_line = format!("{trimmed_key}={formatted_val}");
    let existing = fs::read_to_string(path).unwrap_or_default();
    let mut out_lines = Vec::new();
    let mut replaced = false;

    for raw_line in existing.lines() {
        let trimmed = raw_line.trim();
        let without_export = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        if let Some((line_key, _)) = without_export.split_once('=')
            && line_key.trim() == trimmed_key
        {
            if !replaced {
                out_lines.push(new_line.clone());
                replaced = true;
            }
            continue;
        }
        out_lines.push(raw_line.to_string());
    }
    if !replaced {
        out_lines.push(new_line);
    }

    let mut content = out_lines.join("\n");
    if !content.is_empty() {
        content.push('\n');
    }
    write_secret_file(path, content.as_bytes())
}

fn decode_dotenv_value(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        return unescape_double_quoted(&raw[1..raw.len() - 1]);
    }
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return raw[1..raw.len() - 1].to_string();
    }
    raw.to_string()
}

fn unescape_double_quoted(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else {
            out.push(ch);
        }
    }
    if escaped {
        out.push('\\');
    }
    out
}

fn encode_dotenv_value(value: &str) -> String {
    if value.is_empty()
        || value
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'#' | b'"' | b'\'' | b'\\' | b'$'))
    {
        let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        value.to_string()
    }
}

pub fn write_secret_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("missing parent directory for {}", path.display()))?;
    fs::create_dir_all(parent)?;
    let tmp_name = format!(
        ".tmp-{}-{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        now_unix_ms()
    );
    let tmp_path = parent.join(tmp_name);

    {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("failed to create {}", tmp_path.display()))?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    }

    fs::rename(&tmp_path, path).with_context(|| format!("failed to persist {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn validates_server_ids() {
        assert!(validate_server_id("local").is_ok());
        assert!(validate_server_id("work_mac-01").is_ok());
        assert!(validate_server_id("").is_err());
        assert!(validate_server_id("../evil").is_err());
        assert!(validate_server_id("bad id").is_err());
        assert!(validate_server_id("a/b").is_err());
    }

    #[test]
    fn roundtrips_local_and_remote_registry_with_0600_perms() {
        let dir = tempdir().expect("tempdir");
        let home = dir.path();

        let rec_b = LocalServerRecord {
            id: "work".to_string(),
            listen_addr: "127.0.0.1:7701".to_string(),
            admin_token: "tok_work".to_string(),
            pid: Some(42),
            created_at_unix_ms: 20,
        };
        let rec_a = LocalServerRecord {
            id: "local".to_string(),
            listen_addr: "127.0.0.1:7700".to_string(),
            admin_token: "tok_local".to_string(),
            pid: None,
            created_at_unix_ms: 10,
        };
        save_local_server(home, &rec_b).expect("save work");
        save_local_server(home, &rec_a).expect("save local");

        upsert_remote_server(
            home,
            RemoteServerProfile {
                id: "prod".to_string(),
                server_url: "https://fathom.example.com".to_string(),
                token: "tok_remote".to_string(),
                actor_id: ActorId::new("alice"),
                created_at_unix_ms: 30,
            },
        )
        .expect("save remote");
        save_last_active(home, "prod", &RoomId::new("ops")).expect("save active");

        let targets = discover_all_servers(home).expect("discover");
        let ids: Vec<&str> = targets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["local", "work", "prod"]);

        let reg = load_client_registry(home).expect("load client reg");
        assert_eq!(
            reg.last_active,
            Some(ActiveTarget {
                server_id: "prod".to_string(),
                room_id: RoomId::new("ops")
            })
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta_mode = fs::metadata(server_meta_path(home, "local"))
                .expect("meta stat")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(meta_mode, 0o600);
            let client_mode = fs::metadata(client_config_path(home))
                .expect("client stat")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(client_mode, 0o600);
        }

        assert_eq!(
            next_available_local_server_id(home).expect("next id"),
            "local-2"
        );
    }

    #[test]
    fn dotenv_upsert_preserves_comments_and_quotes_values() {
        let dir = tempdir().expect("tempdir");
        let env_path = dir.path().join(".env");
        fs::write(&env_path, "# comment\nFOO=bar\n").expect("seed");
        upsert_dotenv_var(&env_path, "OPENAI_API_KEY", "sk-test-123#45").expect("insert");
        upsert_dotenv_var(&env_path, "FOO", "updated").expect("update");

        let parsed = parse_dotenv(&fs::read_to_string(&env_path).expect("read"));
        assert_eq!(
            parsed,
            vec![
                ("FOO".to_string(), "updated".to_string()),
                ("OPENAI_API_KEY".to_string(), "sk-test-123#45".to_string()),
            ]
        );
    }
}
