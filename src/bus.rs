use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::db::now;

pub const BUS_VERSION: i64 = 1;
pub const SCHEMA_VERSION: i64 = 1;

pub fn annotate_outbox_event(
    conn: &rusqlite::Connection,
    event_id: i64,
    actor: &str,
    origin: &str,
    assignment_id: Option<i64>,
) -> Result<()> {
    let payload_json = conn.query_row(
        "SELECT payload_json FROM outbox WHERE id = ?",
        [event_id],
        |row| row.get::<_, String>(0),
    )?;
    let mut event = serde_json::from_str::<Value>(&payload_json)
        .with_context(|| format!("invalid outbox JSON at id {event_id}"))?;
    let object = event
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("outbox event {event_id} is not a JSON object"))?;
    let occurred_at = object.get("ts").cloned().unwrap_or_else(|| json!(now()));
    let data = object.get("data").cloned().unwrap_or_else(|| json!({}));
    object.insert("schema_version".into(), json!(SCHEMA_VERSION));
    object.insert("event_id".into(), json!(event_id));
    object.insert("actor".into(), json!(actor));
    object.insert("origin".into(), json!(origin));
    object.insert("occurred_at".into(), occurred_at);
    if let Some(assignment_id) = assignment_id {
        object.insert("assignment_id".into(), json!(assignment_id));
    }
    for key in ["from", "to"] {
        if let Some(value) = data.get(key) {
            object.insert(key.into(), value.clone());
        }
    }
    conn.execute(
        "UPDATE outbox SET payload_json = ? WHERE id = ?",
        (Value::Object(object.clone()).to_string(), event_id),
    )?;
    Ok(())
}

pub fn annotate_last_outbox(
    conn: &rusqlite::Connection,
    actor: &str,
    origin: &str,
    assignment_id: Option<i64>,
) -> Result<i64> {
    let event_id = conn
        .query_row("SELECT MAX(id) FROM outbox", [], |row| {
            row.get::<_, Option<i64>>(0)
        })?
        .ok_or_else(|| anyhow::anyhow!("no outbox event to annotate"))?;
    annotate_outbox_event(conn, event_id, actor, origin, assignment_id)?;
    Ok(event_id)
}

#[allow(clippy::too_many_arguments)]
pub fn emit_event(
    conn: &rusqlite::Connection,
    event_type: &str,
    source: &str,
    data: Value,
    task_id: Option<i64>,
    thread_id: Option<&str>,
    origin: &str,
    assignment_id: Option<i64>,
) -> Result<i64> {
    let mut payload = Map::new();
    payload.insert("v".into(), json!(BUS_VERSION));
    payload.insert("type".into(), json!(event_type));
    payload.insert("ts".into(), json!(now()));
    payload.insert("source".into(), json!(source));
    payload.insert("data".into(), data);
    if let Some(task_id) = task_id {
        payload.insert("task_id".into(), json!(task_id));
    }
    if let Some(thread_id) = thread_id {
        payload.insert("thread_id".into(), json!(thread_id));
    }
    conn.execute(
        "INSERT INTO outbox (event_type, payload_json) VALUES (?, ?)",
        (event_type, Value::Object(payload).to_string()),
    )?;
    let event_id = conn.last_insert_rowid();
    annotate_outbox_event(conn, event_id, source, origin, assignment_id)?;
    Ok(event_id)
}

pub fn decode_outbox_row(id: i64, event_type: &str, payload_json: &str) -> Result<Value> {
    let mut event = serde_json::from_str::<Value>(payload_json)
        .with_context(|| format!("invalid outbox JSON at id {id}"))?;
    let object = event
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("outbox event {id} is not a JSON object"))?;
    object.entry("v").or_insert_with(|| json!(BUS_VERSION));
    object.entry("id").or_insert_with(|| json!(id));
    object.entry("event_id").or_insert_with(|| json!(id));
    object
        .entry("schema_version")
        .or_insert_with(|| json!(SCHEMA_VERSION));
    object.entry("type").or_insert_with(|| json!(event_type));
    object.entry("data").or_insert_with(|| json!({}));
    if !object["data"].is_object() {
        bail!("outbox event {id} has non-object data");
    }
    let source = object
        .get("source")
        .cloned()
        .unwrap_or_else(|| json!("legacy"));
    let occurred_at = object.get("ts").cloned().unwrap_or_else(|| json!(now()));
    let data = object["data"].clone();
    object.entry("actor").or_insert_with(|| source.clone());
    object.entry("origin").or_insert_with(|| json!("legacy"));
    object.entry("occurred_at").or_insert_with(|| occurred_at);
    for key in ["from", "to"] {
        if let Some(value) = data.get(key) {
            object.entry(key).or_insert_with(|| value.clone());
        }
    }
    Ok(event)
}

pub fn bus_socket_path(db_path: &Path, explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Ok(path) = std::env::var("ORCH_BUS_SOCK") {
        return PathBuf::from(path);
    }
    let absolute = crate::db::absolute_path(db_path);
    let digest = Sha256::digest(absolute.to_string_lossy().as_bytes());
    let short = digest[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    Path::new(&home)
        .join(".orch")
        .join(format!("bus-{short}.sock"))
}

#[cfg(unix)]
pub fn send_wake(db_path: &Path, source: &str, socket_path: Option<&Path>) -> bool {
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let path = bus_socket_path(db_path, socket_path);
    if !path.exists() {
        return false;
    }
    let payload = json!({
        "v": BUS_VERSION,
        "type": "outbox.wake",
        "ts": now(),
        "source": source,
    });
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
    stream.write_all(format!("{payload}\n").as_bytes()).is_ok()
}

#[cfg(not(unix))]
pub fn send_wake(_db_path: &Path, _source: &str, _socket_path: Option<&Path>) -> bool {
    false
}

#[cfg(unix)]
pub fn bind_listener(path: &Path) -> Result<std::os::unix::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path.exists() {
        match UnixStream::connect(path) {
            Ok(_) => bail!("another watcher is listening on {}", path.display()),
            Err(_) => fs::remove_file(path)?,
        }
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}
