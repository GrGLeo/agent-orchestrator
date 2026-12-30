"""JSON event bus: transactional outbox plus a local Unix socket wakeup.

SQLite triggers write structured events to the outbox in the same transaction
as the mutation. Writers send a best-effort JSON wakeup after commit; the
watcher consumes outbox rows in order, so a missed wakeup is recovered by
replay or the fallback poll. No network listener is created.
"""

import hashlib
import json
import os
import socket
from pathlib import Path

from .db import iso, utcnow

BUS_VERSION = 1
MAX_WAKE_BYTES = 65536


class BusError(RuntimeError):
    pass


def bus_socket_path(db_path, explicit=None) -> Path:
    if explicit:
        return Path(explicit)
    if os.environ.get("ORCH_BUS_SOCK"):
        return Path(os.environ["ORCH_BUS_SOCK"])
    digest = hashlib.sha256(
        str(Path(db_path).resolve()).encode()
    ).hexdigest()[:12]
    return Path.home() / ".orch" / f"bus-{digest}.sock"


def emit_event(conn, event_type, source, data, task_id=None, thread_id=None):
    """Insert a structured event in the caller's transaction."""
    payload = {
        "v": BUS_VERSION,
        "type": event_type,
        "ts": iso(utcnow()),
        "source": source,
        "data": data,
    }
    if task_id is not None:
        payload["task_id"] = task_id
    if thread_id is not None:
        payload["thread_id"] = thread_id
    cur = conn.execute(
        "INSERT INTO outbox (event_type, payload_json) VALUES (?, ?)",
        (event_type, json.dumps(payload, separators=(",", ":"))),
    )
    return cur.lastrowid


def decode_outbox_row(row) -> dict:
    try:
        event = json.loads(row["payload_json"])
    except (TypeError, json.JSONDecodeError) as e:
        raise BusError(f"invalid outbox JSON at id {row['id']}: {e}")
    if not isinstance(event, dict):
        raise BusError(f"outbox event {row['id']} is not a JSON object")
    event.setdefault("v", BUS_VERSION)
    event.setdefault("id", row["id"])
    event.setdefault("type", row["event_type"])
    event.setdefault("data", {})
    if not isinstance(event["data"], dict):
        raise BusError(f"outbox event {row['id']} has non-object data")
    return event


def send_wake(db_path, source="orch", socket_path=None, timeout=0.25) -> bool:
    """Best-effort JSON wakeup; False means the watcher is unreachable."""
    path = bus_socket_path(db_path, socket_path)
    if not path.exists():
        return False
    payload = {
        "v": BUS_VERSION,
        "type": "outbox.wake",
        "ts": iso(utcnow()),
        "source": source,
    }
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(timeout)
            sock.connect(str(path))
            sock.sendall(
                (json.dumps(payload, separators=(",", ":")) + "\n").encode()
            )
        return True
    except OSError:
        return False


class BusListener:
    """Unix stream socket accepting newline-delimited JSON wakeups."""

    def __init__(self, path):
        self.path = Path(path)
        self.path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
        self._remove_stale_socket()
        self.socket = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            self.socket.bind(str(self.path))
            self.path.chmod(0o600)
            self.socket.listen(16)
            self.socket.setblocking(False)
        except Exception:
            self.socket.close()
            raise

    def _remove_stale_socket(self):
        if not self.path.exists():
            return
        probe = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            probe.settimeout(0.2)
            probe.connect(str(self.path))
        except (ConnectionRefusedError, FileNotFoundError):
            self.path.unlink(missing_ok=True)
        except OSError as e:
            raise BusError(f"cannot probe socket {self.path}: {e}")
        else:
            raise BusError(f"another watcher is listening on {self.path}")
        finally:
            probe.close()

    def fileno(self):
        return self.socket.fileno()

    def read_wakes(self, timeout=0.2) -> list[dict]:
        """Accept and parse all currently pending wakeup connections."""
        events = []
        while True:
            try:
                conn, _ = self.socket.accept()
            except BlockingIOError:
                break
            with conn:
                conn.settimeout(timeout)
                chunks = []
                size = 0
                while True:
                    try:
                        chunk = conn.recv(4096)
                    except socket.timeout:
                        break
                    if not chunk:
                        break
                    chunks.append(chunk)
                    size += len(chunk)
                    if size > MAX_WAKE_BYTES:
                        raise BusError("wakeup exceeds size limit")
                raw = b"".join(chunks).decode(errors="replace")
            for line in raw.splitlines():
                if not line.strip():
                    continue
                try:
                    event = json.loads(line)
                except json.JSONDecodeError as e:
                    raise BusError(f"invalid wakeup JSON: {e}")
                if not isinstance(event, dict):
                    raise BusError("wakeup is not a JSON object")
                events.append(event)
        return events

    def close(self):
        self.socket.close()
        self.path.unlink(missing_ok=True)
