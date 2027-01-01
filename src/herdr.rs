use std::process::Command;

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceIds {
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TabIds {
    pub tab_id: String,
    pub pane_id: String,
}

pub struct HerdrClient {
    binary: String,
}

impl HerdrClient {
    pub fn new(binary: &str) -> Self {
        Self {
            binary: binary.to_string(),
        }
    }

    pub fn binary(&self) -> &str {
        &self.binary
    }

    fn call(&self, args: &[String], allow_empty: bool) -> Result<Value> {
        let output = Command::new(&self.binary)
            .args(args)
            .output()
            .with_context(|| format!("herdr binary '{}' not found", self.binary))?;
        if !output.status.success() {
            bail!(
                "herdr {} failed ({}): {}",
                args.join(" "),
                output.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.trim().is_empty() {
            if allow_empty {
                return Ok(Value::Object(Default::default()));
            }
            bail!("herdr {} returned empty output", args.join(" "));
        }
        serde_json::from_str(&stdout)
            .with_context(|| format!("herdr {} returned invalid JSON", args.join(" ")))
    }

    pub fn workspace_create(
        &self,
        cwd: &str,
        label: Option<&str>,
        env: &[(String, String)],
        focus: bool,
    ) -> Result<WorkspaceIds> {
        let mut args = vec![
            "workspace".into(),
            "create".into(),
            "--cwd".into(),
            cwd.into(),
            if focus {
                "--focus".into()
            } else {
                "--no-focus".into()
            },
        ];
        if let Some(label) = label {
            args.extend(["--label".into(), label.into()]);
        }
        for (key, value) in env {
            args.extend(["--env".into(), format!("{key}={value}")]);
        }
        let data = self.call(&args, false)?;
        Ok(WorkspaceIds {
            workspace_id: data["result"]["workspace"]["workspace_id"]
                .as_str()
                .context("unexpected workspace create response")?
                .into(),
            tab_id: data["result"]["tab"]["tab_id"]
                .as_str()
                .context("unexpected workspace create response")?
                .into(),
            pane_id: data["result"]["root_pane"]["pane_id"]
                .as_str()
                .context("unexpected workspace create response")?
                .into(),
        })
    }

    pub fn tab_create(
        &self,
        workspace_id: &str,
        cwd: Option<&str>,
        label: Option<&str>,
        focus: bool,
    ) -> Result<TabIds> {
        let mut args = vec![
            "tab".into(),
            "create".into(),
            "--workspace".into(),
            workspace_id.into(),
            if focus {
                "--focus".into()
            } else {
                "--no-focus".into()
            },
        ];
        if let Some(cwd) = cwd {
            args.extend(["--cwd".into(), cwd.into()]);
        }
        if let Some(label) = label {
            args.extend(["--label".into(), label.into()]);
        }
        let data = self.call(&args, false)?;
        Ok(TabIds {
            tab_id: data["result"]["tab"]["tab_id"]
                .as_str()
                .context("unexpected tab create response")?
                .into(),
            pane_id: data["result"]["root_pane"]["pane_id"]
                .as_str()
                .context("unexpected tab create response")?
                .into(),
        })
    }

    pub fn pane_run(&self, pane_id: &str, command: &str) -> Result<()> {
        self.call(
            &["pane".into(), "run".into(), pane_id.into(), command.into()],
            true,
        )?;
        Ok(())
    }

    pub fn pane_get(&self, pane_id: &str) -> Result<Value> {
        self.call(&["pane".into(), "get".into(), pane_id.into()], false)
    }

    pub fn tab_close(&self, tab_id: &str) -> Result<()> {
        self.call(&["tab".into(), "close".into(), tab_id.into()], true)?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn workspace_close(&self, workspace_id: &str) -> Result<Value> {
        self.call(
            &["workspace".into(), "close".into(), workspace_id.into()],
            false,
        )
    }
}
