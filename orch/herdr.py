import json
import subprocess


class HerdrError(RuntimeError):
    pass


class HerdrClient:
    """Thin wrapper around the herdr CLI (JSON output)."""

    def __init__(self, binary: str = "herdr"):
        self.binary = binary

    def _call(self, *args: str, allow_empty: bool = False):
        try:
            proc = subprocess.run(
                [self.binary, *args],
                capture_output=True,
                text=True,
                timeout=60,
            )
        except FileNotFoundError:
            raise HerdrError(f"herdr binary '{self.binary}' not found")
        if proc.returncode != 0:
            raise HerdrError(
                f"herdr {' '.join(args)} failed ({proc.returncode}):"
                f" {proc.stderr.strip()}"
            )
        if not proc.stdout.strip():
            if allow_empty:
                return {}
            raise HerdrError(f"herdr {' '.join(args)} returned empty output")
        try:
            return json.loads(proc.stdout)
        except json.JSONDecodeError:
            raise HerdrError(
                f"herdr {' '.join(args)} returned invalid JSON: {proc.stdout!r}"
            )

    def workspace_create(self, cwd: str, label: str | None = None,
                         env: dict | None = None, focus: bool = False) -> dict:
        args = ["workspace", "create", "--cwd", cwd,
                "--focus" if focus else "--no-focus"]
        if label:
            args += ["--label", label]
        for key, value in (env or {}).items():
            args += ["--env", f"{key}={value}"]
        data = self._call(*args)
        try:
            result = data["result"]
            return {
                "workspace_id": result["workspace"]["workspace_id"],
                "tab_id": result["tab"]["tab_id"],
                "pane_id": result["root_pane"]["pane_id"],
            }
        except KeyError:
            raise HerdrError(f"unexpected workspace create response: {data!r}")

    def pane_run(self, pane_id: str, command: str):
        # herdr acknowledges pane run with empty stdout on success.
        return self._call("pane", "run", pane_id, command, allow_empty=True)

    def pane_split(self, target_pane: str, direction: str = "right",
                   cwd: str | None = None, focus: bool = False) -> dict:
        args = ["pane", "split", target_pane, "--direction", direction,
                "--focus" if focus else "--no-focus"]
        if cwd:
            args += ["--cwd", cwd]
        data = self._call(*args)
        try:
            pane = data["result"]["pane"]
            return {"pane_id": pane["pane_id"], "raw": data}
        except KeyError:
            raise HerdrError(f"unexpected pane split response: {data!r}")

    def pane_get(self, pane_id: str):
        return self._call("pane", "get", pane_id)

    def tab_close(self, tab_id: str):
        return self._call("tab", "close", tab_id, allow_empty=True)

    def tab_create(self, workspace_id: str, cwd: str | None = None,
                   label: str | None = None, focus: bool = False) -> dict:
        args = ["tab", "create", "--workspace", workspace_id,
                "--focus" if focus else "--no-focus"]
        if cwd:
            args += ["--cwd", cwd]
        if label:
            args += ["--label", label]
        data = self._call(*args)
        try:
            result = data["result"]
            return {
                "tab_id": result["tab"]["tab_id"],
                "pane_id": result["root_pane"]["pane_id"],
            }
        except KeyError:
            raise HerdrError(f"unexpected tab create response: {data!r}")

    def workspace_close(self, workspace_id: str):
        return self._call("workspace", "close", workspace_id)
