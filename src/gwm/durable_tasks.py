"""Opt-in Linux MCP durable jobs. Only results persist; never replay an uncertain submission."""

from __future__ import annotations

import asyncio
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import sqlite3
import subprocess
import sys
import threading
import time

ACTIVE = ("queued", "running", "cancelling")
KEY = {"type": "string", "pattern": "^[0-9a-f]{32}$"}


def tool(action, description, properties, required):
    return {
        "name": "gemini_task_" + action,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": False,
        },
    }


class Jobs:
    def __init__(self, directory, paths, bridge, *, background=False):
        self.b = bridge
        self.directory = Path(directory)
        self.paths = paths
        if not self.directory.is_absolute():
            raise bridge.BridgeError(bridge.INVALID_REQUEST)
        self.directory.mkdir(mode=0o700, exist_ok=True)
        info = self.directory.lstat()
        if (self.directory.is_symlink() or not self.directory.is_dir()
                or info.st_uid != os.getuid() or info.st_mode & 0o077):
            raise bridge.BridgeError(bridge.INVALID_REQUEST)
        self.db = sqlite3.connect(self.directory / "tasks.sqlite3", timeout=4 if background else 0.5)
        self.db.row_factory = sqlite3.Row
        with self.db:
            self.db.execute(
                """CREATE TABLE IF NOT EXISTS jobs (
                  id TEXT PRIMARY KEY, request_key TEXT UNIQUE, digest TEXT, state TEXT,
                  deadline REAL, updated REAL, result TEXT, error TEXT)"""
            )
        schema = bridge.TOOL["inputSchema"]
        self.tools = [
            tool(
                "start",
                "Start an independent chat or native task. Optional request_key deduplicates "
                "retries. Set json_object for a strict JSON object. Results persist locally.",
                dict(schema["properties"], request_key=KEY, json_object={"type": "boolean"}),
                schema["required"],
            ),
            *[
                tool(action, description, {"task_id": KEY}, ["task_id"])
                for action, description in (
                    ("status", "Read state and complete result by task_id, including after reconnect."),
                    ("cancel", "Cancel local waiting. A submitted native task may continue remotely. Poll until terminal."),
                    ("forget", "Remove a terminal task and its deduplication key."),
                )
            ],
        ]

    def call(self, name, args):
        b = self.b
        if not isinstance(args, dict) or name not in [t["name"] for t in self.tools]:
            raise b.BridgeError(b.INVALID_REQUEST)
        now = time.time()
        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            self.db.execute(
                "UPDATE jobs SET state='failed',error=?,updated=? "
                "WHERE state IN (?,?,?) AND deadline+10<?",
                (b.TIMEOUT, now, *ACTIVE, now),
            )
            self.db.execute(
                "DELETE FROM jobs WHERE updated<? AND state NOT IN (?,?,?)",
                (now - 86400, *ACTIVE),
            )
        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            if name == "gemini_task_start":
                return self.start(args.copy(), now)
            task_id = args.get("task_id")
            if (set(args) != {"task_id"} or not isinstance(task_id, str)
                    or not re.fullmatch(KEY["pattern"], task_id)):
                raise b.BridgeError(b.INVALID_REQUEST)
            row = self.db.execute("SELECT * FROM jobs WHERE id=?", (task_id,)).fetchone()
            if row is None:
                raise b.BridgeError(b.INVALID_REQUEST)
            if name == "gemini_task_forget":
                if row["state"] in ACTIVE:
                    raise b.BridgeError(b.BUSY)
                self.db.execute("DELETE FROM jobs WHERE id=?", (task_id,))
                return {"task_id": task_id, "state": "forgotten"}
            if name == "gemini_task_cancel" and row["state"] in ACTIVE:
                self.db.execute("UPDATE jobs SET state='cancelling' WHERE id=?", (task_id,))
                return {"task_id": task_id, "state": "cancelling"}
            view = {"task_id": task_id, "state": row["state"]}
            if row["result"]:
                view["result"] = b.decode(row["result"])
            if row["error"]:
                view["error"] = row["error"]
            return view

    def start(self, args, now):
        b = self.b
        key = args.pop("request_key", secrets.token_hex(16))
        strict = args.pop("json_object", False)
        if (type(strict) is not bool or not isinstance(key, str)
                or not re.fullmatch(KEY["pattern"], key)):
            raise b.BridgeError(b.INVALID_REQUEST)
        args = b.validate_request(args)
        payload = json.dumps([args, strict], sort_keys=True, ensure_ascii=False).encode()
        digest = hashlib.sha256(payload).hexdigest()
        prev = self.db.execute("SELECT * FROM jobs WHERE request_key=?", (key,)).fetchone()
        if prev:
            if prev["digest"] != digest:
                raise b.BridgeError(b.INVALID_REQUEST)
            return {"task_id": prev["id"], "state": prev["state"]}
        count, active = self.db.execute("SELECT count(*),sum(state IN (?,?,?)) FROM jobs", ACTIVE).fetchone()
        if count >= 512 or (active or 0) >= 16:
            raise b.BridgeError(b.LIMIT)
        task_id = secrets.token_hex(16)
        self.db.execute(
            "INSERT INTO jobs VALUES (?,?,?,'queued',?,?,NULL,NULL)",
            (task_id, key, digest, now + args["timeout_sec"], now),
        )
        with os.fdopen(os.memfd_create("agm-prompt"), "w+b") as data:
            data.write(payload)
            data.seek(0)
            child = subprocess.Popen(
                [sys.executable, "-I", str(Path(__file__).resolve()), str(self.directory), task_id, *self.paths],
                stdin=data,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
            )
        threading.Thread(target=child.wait, daemon=True).start()
        return {"task_id": task_id, "state": "queued"}

    async def execute(self, task_id, args, strict):
        b = self.b
        with self.db:
            self.db.execute("BEGIN IMMEDIATE")
            row = self.db.execute("SELECT * FROM jobs WHERE id=?", (task_id,)).fetchone()
            if not row or row["state"] not in ACTIVE:
                return
            remaining = row["deadline"] - time.time()

        loop = asyncio.get_running_loop()
        deadline = loop.time() + remaining
        native_dispatched = False

        async def work():
            nonlocal native_dispatched
            if loop.time() >= deadline:
                raise TimeoutError
            async with b.worker_slot(self.paths) as path:
                with self.db:
                    if not self.db.execute(
                        "UPDATE jobs SET state='running' WHERE id=? AND state='queued'",
                        (task_id,),
                    ).rowcount:
                        raise b.BridgeError(b.CANCELLED)
                if loop.time() >= deadline:
                    raise TimeoutError
                native_dispatched = args.get("mode") == "task"
                envelope = await b.worker_call(path, args)
                if strict:
                    try:
                        obj = b.decode(envelope["response"])
                        if not isinstance(obj, dict):
                            raise ValueError
                        b.encode(obj).encode("utf-8")
                    except (ValueError, RecursionError):
                        raise b.BridgeError(b.INVALID_RESPONSE) from None
                return b.encode(envelope)

        result = error = None
        job = asyncio.create_task(work())
        try:
            async with asyncio.timeout_at(deadline):
                while not job.done():
                    state = self.db.execute("SELECT state FROM jobs WHERE id=?", (task_id,)).fetchone()
                    if not state or state[0] not in ("queued", "running"):
                        raise b.BridgeError(b.CANCELLED)
                    await asyncio.wait([job], timeout=0.2)
                if loop.time() >= deadline:
                    raise TimeoutError
                result = job.result()
        except TimeoutError:
            error = b.TIMEOUT
        except b.BridgeError as exc:
            error = str(exc)
        except Exception:
            error = b.WORKER_FAILED
        finally:
            job.cancel()
            await asyncio.gather(job, return_exceptions=True)
        self.db.execute("PRAGMA busy_timeout=5000")
        with self.db:
            cancelled = ("cancelled_local", "GW_TASK_REMOTE_UNKNOWN") if native_dispatched else ("cancelled", None)
            self.db.execute(
                "UPDATE jobs SET state=?,error=?,updated=? WHERE id=? AND state='cancelling'",
                (*cancelled, time.time(), task_id),
            )
            self.db.execute(
                "UPDATE jobs SET state=?,result=?,error=?,updated=? "
                "WHERE id=? AND state IN ('queued','running')",
                ("failed" if error else "completed", result, error, time.time(), task_id),
            )


if __name__ == "__main__":
    pkg_parent = str(Path(__file__).resolve().parent.parent)
    if pkg_parent not in sys.path:
        sys.path.insert(0, pkg_parent)
    from agm import bridge

    runner = Jobs(sys.argv[1], sys.argv[3:], bridge, background=True)
    with closing(runner.db):
        asyncio.run(runner.execute(sys.argv[2], *bridge.decode(sys.stdin.buffer.read())))
