import pytest

from orch.herdr import HerdrClient, HerdrError


def write_exe(path, content):
    path.write_text(content)
    path.chmod(0o755)
    return str(path)


EMPTY_HERD = """#!/usr/bin/env python3
import sys
# pane run succeeds silently; everything else prints JSON
sys.exit(0)
"""


def test_pane_run_accepts_empty_success_output(tmp_path):
    binary = write_exe(tmp_path / "herdr", EMPTY_HERD)
    client = HerdrClient(binary)
    assert client.pane_run("w1:p1", "echo hi") == {}


def test_other_commands_still_require_json(tmp_path):
    binary = write_exe(tmp_path / "herdr", EMPTY_HERD)
    client = HerdrClient(binary)
    with pytest.raises(HerdrError, match="empty output"):
        client.pane_get("w1:p1")


def test_nonzero_exit_still_raises(tmp_path):
    binary = write_exe(
        tmp_path / "herdr",
        "#!/usr/bin/env python3\nimport sys\nsys.stderr.write('boom')\nsys.exit(1)\n",
    )
    client = HerdrClient(binary)
    with pytest.raises(HerdrError, match="boom"):
        client.pane_run("w1:p1", "echo hi")


def test_workspace_create_parses_ids(tmp_path):
    binary = write_exe(
        tmp_path / "herdr",
        "#!/usr/bin/env python3\n"
        "import json\n"
        "print(json.dumps({'result': {'workspace': {'workspace_id': 'wE'},"
        " 'tab': {'tab_id': 'wE:t1'}, 'root_pane': {'pane_id': 'wE:p1'}}}))\n",
    )
    client = HerdrClient(binary)
    ids = client.workspace_create("/tmp/project")
    assert ids == {"workspace_id": "wE", "tab_id": "wE:t1", "pane_id": "wE:p1"}


def test_tab_create_parses_ids(tmp_path):
    binary = write_exe(
        tmp_path / "herdr",
        "#!/usr/bin/env python3\n"
        "import json\n"
        "print(json.dumps({'result': {'tab': {'tab_id': 'wE:t2'},"
        " 'root_pane': {'pane_id': 'wE:p2'}}}))\n",
    )
    client = HerdrClient(binary)
    tab = client.tab_create("wE", cwd="/tmp/project", label="dev-1")
    assert tab == {"tab_id": "wE:t2", "pane_id": "wE:p2"}
