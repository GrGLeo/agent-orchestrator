import shlex
from pathlib import Path

TEMPLATES_DIR = Path(__file__).with_name("templates")
ROLES = ("orchestrator", "developer", "reviewer", "architect")
DEFAULT_AGENTS_DIR = Path.home() / ".vibe" / "agents"
DEFAULT_PROMPTS_DIR = Path.home() / ".vibe" / "prompts"


class InteractiveError(RuntimeError):
    pass


def install_templates(agents_dir: Path, prompts_dir: Path, force: bool = False) -> list[str]:
    """Copy role agent TOMLs and prompt Markdown files into vibe's dirs."""
    installed = []
    for role in ROLES:
        for src, dst_dir, suffix in (
            (TEMPLATES_DIR / "agents" / f"{role}.toml", agents_dir, ".toml"),
            (TEMPLATES_DIR / "prompts" / f"{role}.md", prompts_dir, ".md"),
        ):
            dst_dir.mkdir(parents=True, exist_ok=True)
            dst = dst_dir / f"{role}{suffix}"
            if dst.exists() and not force:
                installed.append(f"skipped {dst} (exists; use --force to overwrite)")
                continue
            dst.write_text(src.read_text())
            installed.append(f"installed {dst}")
    return installed


def check_templates(agents_dir: Path, prompts_dir: Path, roles) -> None:
    missing = [
        str(dir_ / f"{role}{suffix}")
        for role in roles
        for dir_, suffix in ((agents_dir, ".toml"), (prompts_dir, ".md"))
        if not (dir_ / f"{role}{suffix}").is_file()
    ]
    if missing:
        raise InteractiveError(
            "missing vibe role templates: " + ", ".join(missing)
            + "; run 'orch agent install-templates' first"
        )


def default_bin_dir() -> Path:
    return Path(__file__).resolve().parent.parent / ".venv" / "bin"


def build_launch_command(db_path, agent_id, role, cwd, initial_prompt,
                         vibe_binary="vibe", bin_dir=None) -> str:
    """Shell command that starts an interactive vibe TUI in a herdr pane.

    The pane shell gets ORCH_DB and the orch CLI on PATH so the agent can
    coordinate through SQLite from inside vibe.
    """
    bin_dir = Path(bin_dir) if bin_dir else default_bin_dir()
    db_path = str(Path(db_path).resolve())
    env = (
        f"export ORCH_DB={shlex.quote(db_path)}; "
        f"export PATH={shlex.quote(str(bin_dir))}:$PATH; "
    )
    vibe = (
        f"{shlex.quote(vibe_binary)} --agent {shlex.quote(role)}"
        f" --workdir {shlex.quote(str(cwd))} --trust"
        f" {shlex.quote(initial_prompt)}"
    )
    return env + vibe


def build_initial_prompt(agent_id, role, task_id=None, task_title=None) -> str:
    lines = [
        f"You are '{agent_id}', a {role} agent coordinated through the orch CLI.",
        f"Start by reading your inbox: orch message inbox --agent {agent_id}",
    ]
    if task_id is not None:
        lines.append(
            f"Task {task_id}{f' ({task_title})' if task_title else ''} has just"
            " been assigned to you. Follow your role instructions to handle it."
        )
    return " ".join(lines)
