import io
import sqlite3
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

from orch.cli import main
from orch.db import connect


class OrchTestCase(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.db = str(Path(self.tmp.name) / "test.db")
        self.run_cli("init")

    def tearDown(self):
        self.tmp.cleanup()

    def run_cli(self, *argv, expect_fail=False):
        stdout, stderr = io.StringIO(), io.StringIO()
        code = 0
        with redirect_stdout(stdout), redirect_stderr(stderr):
            try:
                main(["--db", self.db, *argv])
            except SystemExit as e:
                code = e.code or 0
        if expect_fail:
            self.assertNotEqual(code, 0, f"expected failure for {argv}")
        else:
            self.assertEqual(code, 0, f"{argv} failed: {stderr.getvalue()}")
        return stdout.getvalue()

    def register(self, agent_id, role):
        self.run_cli("agent", "register", "--id", agent_id, "--role", role)

    def test_full_orchestrator_developer_loop(self):
        self.register("orchestrator", "orchestrator")
        self.register("dev-1", "developer")

        self.run_cli("task", "create", "--title", "Implement login",
                     "--spec", "Add OAuth2 login", "--gitlab-issue",
                     "https://gitlab.com/example/proj/-/issues/1")
        self.run_cli("task", "create", "--title", "Write docs")

        out = self.run_cli("task", "claim", "--agent", "dev-1")
        self.assertIn("claimed task 1", out)
        out = self.run_cli("task", "claim", "--agent", "dev-1")
        self.assertIn("claimed task 2", out)
        out = self.run_cli("task", "claim", "--agent", "dev-1")
        self.assertIn("no open tasks", out)

        inbox = self.run_cli("message", "inbox", "--agent", "dev-1")
        self.assertIn("assign", inbox)
        self.assertIn("Add OAuth2 login", inbox)

        self.run_cli("message", "send", "--from", "dev-1", "--to", "orchestrator",
                     "--type", "question", "--task", "1",
                     "--body", "Which OAuth2 provider?",
                     "--idempotency-key", "q1")
        out = self.run_cli("message", "send", "--from", "dev-1", "--to", "orchestrator",
                           "--type", "question", "--task", "1",
                           "--body", "Which OAuth2 provider?",
                           "--idempotency-key", "q1")
        self.assertIn("duplicate suppressed", out)

        inbox = self.run_cli("message", "inbox", "--agent", "orchestrator")
        self.assertEqual(inbox.count("question"), 1)
        self.assertIn("Which OAuth2 provider?", inbox)

        self.run_cli("message", "ack", "--id", "3")
        inbox = self.run_cli("message", "inbox", "--agent", "orchestrator")
        self.assertIn("inbox empty", inbox)
        inbox = self.run_cli("message", "inbox", "--agent", "orchestrator", "--all")
        self.assertIn("ack question", inbox)

        events = self.run_cli("event", "list", "--task", "1")
        self.assertIn("task.created", events)
        self.assertIn("task.claimed", events)
        self.assertIn("message.sent", events)
        self.assertIn("message.ack", events)

    def test_expired_lease_is_requeued(self):
        self.register("orchestrator", "orchestrator")
        self.register("dev-1", "developer")
        self.register("dev-2", "developer")
        self.run_cli("task", "create", "--title", "Implement login")
        self.run_cli("task", "claim", "--agent", "dev-1")

        conn = connect(self.db)
        with conn:
            conn.execute(
                "UPDATE tasks SET lease_expires = '2000-01-01T00:00:00.000Z'"
            )
        conn.close()

        out = self.run_cli("task", "claim", "--agent", "dev-2")
        self.assertIn("claimed task 1", out)
        conn = connect(self.db)
        task = conn.execute("SELECT * FROM tasks WHERE id = 1").fetchone()
        conn.close()
        self.assertEqual(task["assignee"], "dev-2")

    def test_claim_requires_registered_agent(self):
        self.register("orchestrator", "orchestrator")
        self.run_cli("task", "create", "--title", "Implement login")
        self.run_cli("task", "claim", "--agent", "ghost", expect_fail=True)

    def test_duplicate_agent_registration_fails(self):
        self.register("dev-1", "developer")
        self.run_cli("agent", "register", "--id", "dev-1", "--role", "developer",
                     expect_fail=True)

    def test_send_validates_payload_and_agents(self):
        self.register("dev-1", "developer")
        self.run_cli("message", "send", "--from", "dev-1", "--to", "dev-1",
                     "--type", "question", "--payload", "{invalid",
                     expect_fail=True)
        self.run_cli("message", "send", "--from", "dev-1", "--to", "ghost",
                     "--type", "question", expect_fail=True)

    def test_ack_unknown_message_fails(self):
        self.run_cli("message", "ack", "--id", "99", expect_fail=True)

    def test_commands_fail_on_uninitialized_database(self):
        missing = str(Path(self.tmp.name) / "missing.db")
        stderr = io.StringIO()
        with redirect_stderr(stderr):
            with self.assertRaises(SystemExit):
                main(["--db", missing, "task", "list"])
        self.assertIn("does not exist", stderr.getvalue())

    def test_python_timestamps_match_sqlite_format(self):
        from orch.db import iso, utcnow

        conn = connect(self.db)
        sqlite_ts = conn.execute(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now') AS ts"
        ).fetchone()["ts"]
        conn.close()
        python_ts = iso(utcnow())
        self.assertRegex(python_ts, r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$")
        self.assertRegex(sqlite_ts, r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$")
        self.assertEqual(len(python_ts), len(sqlite_ts))

    def test_wal_mode_enabled(self):
        conn = sqlite3.connect(self.db)
        mode = conn.execute("PRAGMA journal_mode").fetchone()[0]
        conn.close()
        self.assertEqual(mode, "wal")


if __name__ == "__main__":
    unittest.main()
