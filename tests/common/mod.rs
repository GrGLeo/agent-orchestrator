#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub fn command(db: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_orch"));
    command.arg("--db").arg(db);
    command
}

pub fn ok(output: Output) -> String {
    assert!(
        output.status.success(),
        "command failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn run_ok(command: &mut Command) -> String {
    ok(command.output().expect("failed to run orch"))
}

pub fn err(output: Output) -> String {
    assert!(
        !output.status.success(),
        "command unexpectedly succeeded\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

pub fn run_err(command: &mut Command) -> String {
    err(command.output().expect("failed to run orch"))
}

pub fn scalar(db: &Path, query: &str) -> String {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row(query, [], |row| row.get::<_, String>(0))
        .unwrap()
}

pub fn scalar_i64(db: &Path, query: &str) -> i64 {
    let conn = rusqlite::Connection::open(db).unwrap();
    conn.query_row(query, [], |row| row.get::<_, i64>(0))
        .unwrap()
}

#[cfg(unix)]
pub struct FakeHerdr {
    pub binary: PathBuf,
    pub log: PathBuf,
    pub counter: PathBuf,
}

#[cfg(unix)]
impl FakeHerdr {
    pub fn new(directory: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let binary = directory.join("herdr");
        let log = directory.join("herdr.log");
        let counter = directory.join("counter");
        std::fs::write(&counter, "1").unwrap();
        std::fs::write(
            &binary,
            r#"#!/bin/sh
case "$1 $2" in
  "workspace create")
    printf '%s\n' '{"result":{"workspace":{"workspace_id":"w1"},"tab":{"tab_id":"w1:t1"},"root_pane":{"pane_id":"w1:p1"}}}'
    ;;
  "tab create")
    n=$(cat "$FAKE_HERD_COUNTER")
    n=$((n + 1))
    echo "$n" > "$FAKE_HERD_COUNTER"
    printf 'tab create n=%s\n' "$n" >> "$FAKE_HERD_LOG"
    printf '{"result":{"tab":{"tab_id":"w1:t%s"},"root_pane":{"pane_id":"w1:p%s"}}}\n' "$n" "$n"
    ;;
  "tab close")
    printf 'tab close %s\n' "$3" >> "$FAKE_HERD_LOG"
    printf '%s\n' '{"result":{}}'
    ;;
  "pane get")
    printf '{"result":{"pane":{"pane_id":"%s"}}}\n' "$3"
    ;;
  "pane run")
    printf 'pane run %s :: %s\n' "$3" "$4" >> "$FAKE_HERD_LOG"
    printf '{"result":{"pane_id":"%s"}}\n' "$3"
    ;;
  *)
    printf '{"error":"unknown command"}\n' >&2
    exit 1
    ;;
esac
"#,
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&binary).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&binary, permissions).unwrap();
        Self {
            binary,
            log,
            counter,
        }
    }

    pub fn configure(&self, command: &mut Command) {
        command
            .env("FAKE_HERD_LOG", &self.log)
            .env("FAKE_HERD_COUNTER", &self.counter);
    }

    pub fn binary(&self) -> &str {
        self.binary.to_str().unwrap()
    }
}
