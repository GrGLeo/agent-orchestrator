use rusqlite::Row;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: i64,
    pub gitlab_issue: Option<String>,
    pub title: String,
    pub spec: String,
    pub status: String,
    pub assignee: Option<String>,
    pub lease_expires: Option<String>,
    pub base_commit_override: Option<String>,
    pub merged_commit: Option<String>,
    pub merged_at: Option<String>,
    pub created_at: String,
}

impl Task {
    pub fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            gitlab_issue: row.get("gitlab_issue")?,
            title: row.get("title")?,
            spec: row.get("spec")?,
            status: row.get("status")?,
            assignee: row.get("assignee")?,
            lease_expires: row.get("lease_expires")?,
            base_commit_override: row.get("base_commit_override")?,
            merged_commit: row.get("merged_commit")?,
            merged_at: row.get("merged_at")?,
            created_at: row.get("created_at")?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: i64,
    pub thread_id: String,
    pub task_id: Option<i64>,
    pub from_agent: String,
    pub to_agent: String,
    #[serde(rename = "type")]
    pub message_type: String,
    pub body: String,
    pub payload_json: String,
    pub status: String,
    pub idempotency_key: Option<String>,
    pub created_at: String,
}

impl Message {
    pub fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            thread_id: row.get("thread_id")?,
            task_id: row.get("task_id")?,
            from_agent: row.get("from_agent")?,
            to_agent: row.get("to_agent")?,
            message_type: row.get("type")?,
            body: row.get("body")?,
            payload_json: row.get("payload_json")?,
            status: row.get("status")?,
            idempotency_key: row.get("idempotency_key")?,
            created_at: row.get("created_at")?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
    pub id: String,
    pub role: String,
    pub status: String,
    pub workspace: Option<String>,
    pub pid: Option<i64>,
    pub last_heartbeat: Option<String>,
}

impl Agent {
    pub fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            role: row.get("role")?,
            status: row.get("status")?,
            workspace: row.get("workspace")?,
            pid: row.get("pid")?,
            last_heartbeat: row.get("last_heartbeat")?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workspace {
    pub agent_id: String,
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
    pub cwd: String,
    pub created_at: String,
}

impl Workspace {
    pub fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            agent_id: row.get("agent_id")?,
            workspace_id: row.get("workspace_id")?,
            tab_id: row.get("tab_id")?,
            pane_id: row.get("pane_id")?,
            cwd: row.get("cwd")?,
            created_at: row.get("created_at")?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskWorkspace {
    pub task_id: i64,
    pub worktree_path: String,
    pub branch: String,
    pub base_commit: String,
    pub head_commit: Option<String>,
    pub state: String,
    pub created_at: String,
    pub updated_at: String,
}

impl TaskWorkspace {
    pub fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            task_id: row.get("task_id")?,
            worktree_path: row.get("worktree_path")?,
            branch: row.get("branch")?,
            base_commit: row.get("base_commit")?,
            head_commit: row.get("head_commit")?,
            state: row.get("state")?,
            created_at: row.get("created_at")?,
            updated_at: row.get("updated_at")?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewCandidate {
    pub review_message_id: i64,
    pub task_id: i64,
    pub reviewer_id: String,
    pub base_commit: String,
    pub head_commit: String,
    pub forge_pull_request_ref: Option<String>,
    pub state: String,
    pub created_at: String,
}

impl ReviewCandidate {
    pub fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            review_message_id: row.get("review_message_id")?,
            task_id: row.get("task_id")?,
            reviewer_id: row.get("reviewer_id")?,
            base_commit: row.get("base_commit")?,
            head_commit: row.get("head_commit")?,
            forge_pull_request_ref: row.get("forge_pull_request_ref")?,
            state: row.get("state")?,
            created_at: row.get("created_at")?,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: i64,
    pub task_id: Option<i64>,
    pub actor: String,
    pub action: String,
    pub detail: String,
    pub created_at: String,
}

impl Event {
    pub fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            task_id: row.get("task_id")?,
            actor: row.get("actor")?,
            action: row.get("action")?,
            detail: row.get("detail")?,
            created_at: row.get("created_at")?,
        })
    }
}
