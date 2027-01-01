use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};

use crate::agents::{self, default_agents_dir, default_prompts_dir, InteractiveOptions};
use crate::bus::send_wake;
use crate::core::{
    ack_message, create_task, list_messages, list_tasks, request_review, send_message,
    set_task_status, TaskDraft,
};
use crate::db::{absolute_path, connect, init_db};
use crate::workflow::{self, ContractError};

pub const CONFIG_BEGIN: &str = "# BEGIN agent-orchestrator MCP";
pub const CONFIG_END: &str = "# END agent-orchestrator MCP";

fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
    })
}

pub fn tool_list() -> Value {
    let string = || json!({"type": "string"});
    let boolean = || json!({"type": "boolean"});
    let integer = || json!({"type": "integer"});
    let tools = vec![
        json!({
            "name": "spawn_agent",
            "description": "Open an interactive vibe agent tab and optionally hand it a ticket",
            "inputSchema": object_schema(json!({
                "agent_id": string(), "role": string(), "task_id": integer(),
                "prompt": string(), "label": string(), "focus": boolean(),
                "auto_approve": boolean(), "herdr_binary": string(),
                "vibe_binary": string(), "agents_dir": string(), "prompts_dir": string(),
                "worktree_root": string(), "force": boolean(), "reason": string(),
            }), &["agent_id"]),
        }),
        json!({
            "name": "stop_agent",
            "description": "Close an agent's herdr tab and mark it stopped",
            "inputSchema": object_schema(json!({
                "agent_id": string(), "force": boolean(), "reason": string(),
                "herdr_binary": string(),
            }), &["agent_id"]),
        }),
        json!({
            "name": "create_task",
            "description": "Create a task in the shared queue",
            "inputSchema": object_schema(json!({
                "title": string(), "spec": string(), "gitlab_issue": string(),
                "base_commit": string(),
                "depends_on": json!({"type": "array", "items": {"type": "integer"}}),
            }), &["title"]),
        }),
        json!({
            "name": "send_message",
            "description": "Send a message to another agent",
            "inputSchema": object_schema(json!({
                "from_agent": string(), "to_agent": string(), "type": string(),
                "body": string(), "task_id": integer(), "idempotency_key": string(),
                "payload": string(), "force": boolean(), "reason": string(),
            }), &["from_agent", "to_agent", "type", "body"]),
        }),
        json!({
            "name": "read_inbox",
            "description": "List messages sent to an agent",
            "inputSchema": object_schema(json!({
                "agent_id": string(), "include_all": boolean(),
            }), &["agent_id"]),
        }),
        json!({
            "name": "ack_message",
            "description": "Acknowledge a message",
            "inputSchema": object_schema(json!({
                "message_id": integer(), "done": boolean(),
            }), &["message_id"]),
        }),
        json!({
            "name": "list_tasks",
            "description": "List tasks, optionally filtered by status",
            "inputSchema": object_schema(json!({"status": string()}), &[]),
        }),
        json!({
            "name": "set_task_status",
            "description": "Set a task status",
            "inputSchema": object_schema(json!({
                "task_id": integer(), "status": string(), "actor": string(),
                "force": boolean(), "reason": string(),
            }), &["task_id", "status"]),
        }),
        json!({
            "name": "request_review",
            "description": "Send an implemented task to review",
            "inputSchema": object_schema(json!({
                "task_id": integer(), "reviewer_id": string(), "body": string(),
                "force": boolean(), "reason": string(),
            }), &["task_id"]),
        }),
        json!({
            "name": "list_agents",
            "description": "List registered agents and their workspaces/panes",
            "inputSchema": object_schema(json!({}), &[]),
        }),
    ];
    json!({"tools": tools})
}

fn string_arg<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing string argument '{key}'"))
}

fn optional_string<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn bool_arg(args: &Map<String, Value>, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn id_arg(args: &Map<String, Value>, key: &str) -> Result<i64> {
    args.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow::anyhow!("missing integer argument '{key}'"))
}

fn optional_id(args: &Map<String, Value>, key: &str) -> Option<i64> {
    args.get(key).and_then(Value::as_i64)
}

fn id_list_arg(args: &Map<String, Value>, key: &str) -> Result<Vec<i64>> {
    let Some(value) = args.get(key) else {
        return Ok(Vec::new());
    };
    let values = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("argument '{key}' must be an array of integers"))?;
    values
        .iter()
        .map(|value| {
            value
                .as_i64()
                .ok_or_else(|| anyhow::anyhow!("argument '{key}' must be an array of integers"))
        })
        .collect()
}

pub fn call_tool(
    db_path: &Path,
    worktree_root: Option<&Path>,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value> {
    init_db(db_path)?;
    if name == "spawn_agent" {
        let spawn_root = optional_string(args, "worktree_root")
            .map(PathBuf::from)
            .or_else(|| worktree_root.map(Path::to_path_buf));
        let options = InteractiveOptions {
            herdr_binary: optional_string(args, "herdr_binary")
                .unwrap_or("herdr")
                .into(),
            vibe_binary: optional_string(args, "vibe_binary")
                .unwrap_or("vibe")
                .into(),
            bin_dir: None,
            agents_dir: optional_string(args, "agents_dir")
                .map(PathBuf::from)
                .unwrap_or_else(default_agents_dir),
            prompts_dir: optional_string(args, "prompts_dir")
                .map(PathBuf::from)
                .unwrap_or_else(default_prompts_dir),
            auto_approve: bool_arg(args, "auto_approve"),
            worktree_root: spawn_root.clone(),
        };
        let result = agents::spawn_agent(
            db_path,
            string_arg(args, "agent_id")?,
            optional_string(args, "role").unwrap_or("developer"),
            optional_id(args, "task_id"),
            optional_string(args, "prompt"),
            None,
            spawn_root.as_deref(),
            bool_arg(args, "focus"),
            optional_string(args, "label"),
            &options,
            workflow::origin::MCP,
            bool_arg(args, "force"),
            optional_string(args, "reason"),
        )?;
        send_wake(db_path, "mcp:spawn_agent", None);
        return Ok(serde_json::to_value(result)?);
    }
    if name == "stop_agent" {
        let result = agents::stop_agent(
            db_path,
            string_arg(args, "agent_id")?,
            optional_string(args, "herdr_binary").unwrap_or("herdr"),
            bool_arg(args, "force"),
            workflow::origin::MCP,
            optional_string(args, "reason"),
        )?;
        send_wake(db_path, "mcp:stop_agent", None);
        return Ok(serde_json::to_value(result)?);
    }

    let conn = connect(db_path)?;
    let result = match name {
        "create_task" => {
            let dependencies = id_list_arg(args, "depends_on")?;
            let task_id = create_task(
                &conn,
                TaskDraft {
                    title: string_arg(args, "title")?,
                    spec: optional_string(args, "spec").unwrap_or(""),
                    gitlab_issue: optional_string(args, "gitlab_issue"),
                    base_commit_override: optional_string(args, "base_commit"),
                    dependencies: &dependencies,
                },
                "orchestrator",
                workflow::origin::MCP,
            )?;
            json!({"task_id": task_id, "title": string_arg(args, "title")?, "status": "open"})
        }
        "send_message" => {
            let outcome = send_message(
                &conn,
                string_arg(args, "from_agent")?,
                string_arg(args, "to_agent")?,
                string_arg(args, "type")?,
                string_arg(args, "body")?,
                optional_id(args, "task_id"),
                None,
                optional_string(args, "payload").unwrap_or("{}"),
                optional_string(args, "idempotency_key"),
                bool_arg(args, "force"),
                optional_string(args, "reason"),
                workflow::origin::MCP,
                worktree_root,
            )?;
            serde_json::to_value(outcome)?
        }
        "read_inbox" => {
            let messages = list_messages(
                &conn,
                string_arg(args, "agent_id")?,
                bool_arg(args, "include_all"),
            )?;
            json!({"messages": messages})
        }
        "ack_message" => {
            let message = ack_message(&conn, id_arg(args, "message_id")?, bool_arg(args, "done"))?;
            json!(format!("message {} marked {}", message.id, message.status))
        }
        "list_tasks" => {
            let tasks = list_tasks(&conn, optional_string(args, "status"))?;
            json!({"tasks": tasks})
        }
        "set_task_status" => {
            let task_id = id_arg(args, "task_id")?;
            let status = string_arg(args, "status")?;
            set_task_status(
                &conn,
                task_id,
                status,
                optional_string(args, "actor").unwrap_or("orchestrator"),
                workflow::origin::MCP,
                bool_arg(args, "force"),
                optional_string(args, "reason"),
            )?;
            json!(format!("task {task_id} -> {status}"))
        }
        "request_review" => {
            let review = request_review(
                &conn,
                id_arg(args, "task_id")?,
                optional_string(args, "reviewer_id"),
                "orchestrator",
                optional_string(args, "body"),
                workflow::origin::MCP,
                bool_arg(args, "force"),
                optional_string(args, "reason"),
            )?;
            serde_json::to_value(review)?
        }
        "list_agents" => json!({"agents": agents::list_agents(&conn)?}),
        _ => bail!("unknown tool '{name}'"),
    };
    if matches!(
        name,
        "create_task" | "send_message" | "ack_message" | "set_task_status" | "request_review"
    ) {
        send_wake(db_path, &format!("mcp:{name}"), None);
    }
    Ok(result)
}

fn response(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": code, "message": message},
    })
}

fn tool_error(error: &anyhow::Error) -> (String, Option<Value>) {
    if let Some(contract) = error.downcast_ref::<ContractError>() {
        let data = serde_json::to_value(contract)
            .unwrap_or_else(|_| json!({"code": contract.code, "message": &contract.message}));
        return (data.to_string(), Some(data));
    }
    (error.to_string(), None)
}

pub fn serve(db_path: &Path, worktree_root: Option<&Path>) -> Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request = match serde_json::from_str::<Value>(&line) {
            Ok(request) => request,
            Err(error) => {
                writeln!(
                    stdout,
                    "{}",
                    error_response(Value::Null, -32700, &error.to_string())
                )?;
                stdout.flush()?;
                continue;
            }
        };
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request["method"].as_str().unwrap_or("");
        if request.get("id").is_none() || method.starts_with("notifications/") {
            continue;
        }
        let output = match method {
            "initialize" => {
                let version = request["params"]["protocolVersion"]
                    .as_str()
                    .unwrap_or("2024-11-05");
                response(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {"tools": {"listChanged": false}},
                        "serverInfo": {"name": "agent-orchestrator", "version": env!("CARGO_PKG_VERSION")},
                    }),
                )
            }
            "ping" => response(id, json!({})),
            "tools/list" => response(id, tool_list()),
            "tools/call" => {
                let name = request["params"]["name"].as_str().unwrap_or("");
                let empty = Map::new();
                let args = request["params"]["arguments"].as_object().unwrap_or(&empty);
                match call_tool(db_path, worktree_root, name, args) {
                    Ok(value) => {
                        let text = match value {
                            Value::String(text) => text,
                            other => other.to_string(),
                        };
                        response(
                            id,
                            json!({
                                "content": [{"type": "text", "text": text}],
                                "isError": false,
                            }),
                        )
                    }
                    Err(error) => {
                        let (text, data) = tool_error(&error);
                        let mut result = json!({
                            "content": [{"type": "text", "text": text}],
                            "isError": true,
                        });
                        if let Some(data) = data {
                            result["data"] = data;
                        }
                        response(id, result)
                    }
                }
            }
            _ => error_response(id, -32601, &format!("method '{method}' not found")),
        };
        writeln!(stdout, "{output}")?;
        stdout.flush()?;
    }
    Ok(())
}

pub fn mcp_config_block(db_path: &Path, bin_dir: Option<&Path>) -> Result<String> {
    let orch = match bin_dir {
        Some(directory) => directory.join("orch"),
        None => std::env::current_exe()?,
    };
    let db_path = absolute_path(db_path);
    Ok(format!(
        "{CONFIG_BEGIN}\n[[mcp_servers]]\nname = \"agent-orchestrator\"\ntransport = \"stdio\"\ncommand = {}\nargs = [\"mcp\", \"serve\"]\nenv = {{ ORCH_DB = {} }}\n{CONFIG_END}\n",
        serde_json::to_string(&orch.to_string_lossy())?,
        serde_json::to_string(&db_path.to_string_lossy())?,
    ))
}

fn remove_managed_block(text: &str) -> String {
    let Some(start) = text.find(CONFIG_BEGIN) else {
        return text.to_string();
    };
    let Some(relative_end) = text[start..].find(CONFIG_END) else {
        return text.to_string();
    };
    let end = start + relative_end + CONFIG_END.len();
    let end = text[end..]
        .find('\n')
        .map(|offset| end + offset + 1)
        .unwrap_or(end);
    format!("{}\n{}", &text[..start], &text[end..])
}

pub fn install_mcp_config(
    config_path: &Path,
    db_path: &Path,
    bin_dir: Option<&Path>,
) -> Result<(String, Vec<String>)> {
    let original = if config_path.exists() {
        fs::read_to_string(config_path)?
    } else {
        String::new()
    };
    let mut text = remove_managed_block(&original);
    let mut notes = Vec::new();
    let has_inline = text.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("mcp_servers") && line.contains('=')
    });
    if has_inline {
        let parsed = text
            .parse::<toml::Value>()
            .context("existing config is invalid TOML")?;
        match parsed.get("mcp_servers") {
            Some(toml::Value::Array(servers)) if servers.is_empty() => {
                text = text
                    .lines()
                    .filter(|line| {
                        let line = line.trim_start();
                        !(line.starts_with("mcp_servers") && line.contains("= []"))
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                notes.push(
                    "removed empty inline 'mcp_servers = []' key (TOML forbids combining it with [[mcp_servers]] blocks)".into(),
                );
            }
            _ => bail!(
                "{} defines 'mcp_servers' as a non-empty inline key; merge servers into array-of-tables form manually",
                config_path.display()
            ),
        }
    }
    if text.lines().any(|line| line.trim() == "[mcp_servers]") {
        bail!(
            "{} defines '[mcp_servers]' as a table, not an array of tables; nothing was written",
            config_path.display()
        );
    }
    if !text.trim().is_empty() {
        text.parse::<toml::Value>()
            .context("existing config is invalid TOML")?;
    }
    let block = mcp_config_block(db_path, bin_dir)?;
    let separator = if text.trim().is_empty() { "" } else { "\n\n" };
    let new_text = format!("{}{separator}{block}", text.trim_end());
    new_text
        .parse::<toml::Value>()
        .context("refusing to write an invalid config; original file left unchanged")?;
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(config_path, new_text)?;
    Ok((block, notes))
}
