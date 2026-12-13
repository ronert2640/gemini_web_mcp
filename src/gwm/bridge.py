"""MCP stdio bridge, slot scheduler, and CLI for one-shot Gemini Web workers."""

from __future__ import annotations

import argparse
import asyncio
from contextlib import asynccontextmanager
import fcntl
import json
import os
from pathlib import Path
import signal
import stat
import sys
import time

from . import __version__
from .config import GwmConfig, ConfigError, MAX_SLOTS


MODELS = ("gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen")
EFFORTS = ("low", "medium", "high", "default")
MODES = ("chat", "task", "auto")
MAX_TIMEOUT = 7200
MAX_WORKERS = MAX_SLOTS
PROMPT_BYTES = 2 * 1024 * 1024
RESPONSE_BYTES = 512 * 1024
REQUEST_BYTES = 6 * PROMPT_BYTES + 4096
WORKER_BYTES = 6 * RESPONSE_BYTES + 4096
MCP_REPLY_BYTES = 12 * RESPONSE_BYTES + 8192
STDERR_BYTES = 65536
VERSION = "2025-06-18"
VERSIONS = ("2024-11-05", "2025-03-26", VERSION, "2025-11-25")

INVALID_REQUEST = "GW_INVALID_REQUEST"
INVALID_RESPONSE = "GW_INVALID_RESPONSE"
PROTOCOL_ERROR = "GW_PROTOCOL_ERROR"
WORKER_FAILED = "GW_WORKER_FAILED"
LIMIT = "GW_LIMIT"
TIMEOUT = "GW_TIMEOUT"
CANCELLED = "GW_CANCELLED"
BUSY = "GW_BUSY"
WORKER_TAGS = {
    tag: f"GW_{tag.upper()}" for tag in (
        "invalid_request", "browser_unavailable", "unsafe_page", "not_authenticated",
        "fresh_chat_required", "selection_unavailable", "selection_mismatch", "unsafe_ui",
        "prompt_mismatch", "web_error",
        "web_idle", "web_limit", "web_network", "web_blocked", "web_banner", "web_generation",
        "web_refusal", "response_incomplete", "fragment_unacknowledged",
        "timeout", "cancelled", "cleanup_failed", "internal_error", "temporary_unavailable",
        "task_unavailable", "task_incomplete", "task_permission",
    )
}
TOOL_ERRORS = frozenset({INVALID_RESPONSE, WORKER_FAILED, LIMIT, TIMEOUT, BUSY}).union(WORKER_TAGS.values())
TOOL = {
    "name": "gemini_ask",
    "description": "Ask Gemini in a temporary chat or an opt-in native task and return the visible response.",
    "inputSchema": {
        "type": "object",
        "properties": {
            "prompt": {"type": "string", "minLength": 1, "maxLength": PROMPT_BYTES},
            "model": {"type": "string", "enum": MODELS},
            "effort": {
                "type": "string",
                "enum": EFFORTS,
                "description": "Use default only to opt in to a native task with no thinking selector.",
            },
            "mode": {
                "type": "string",
                "enum": MODES,
                "default": "chat",
                "description": "Native tasks may persist in Gemini. Auto uses task only when the "
                               "prompt starts with [task] followed by whitespace and text.",
            },
            "timeout_sec": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT},
            "expect_json_object": {
                "type": "boolean",
                "default": False,
                "description": "When true, verify response parses as a single JSON object and retry transient failures in chat mode.",
            },
        },
        "required": ["prompt", "model", "effort", "timeout_sec"],
        "additionalProperties": False,
    },
}


class BridgeError(Exception):
    pass


def unique_object(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError
    return obj


def reject_constant(_value):
    raise ValueError


def decode(data):
    if isinstance(data, bytes):
        data = data.decode("utf-8")
    return json.loads(data, object_pairs_hook=unique_object, parse_constant=reject_constant)


def encode(data):
    return json.dumps(data, ensure_ascii=False, separators=(",", ":"), allow_nan=False)


def json_line(data):
    return encode(data).encode("utf-8") + b"\n"


def valid_text(value, max_bytes):
    return (isinstance(value, str) and len(value) <= max_bytes and bool(value.strip())
            and len(value.encode("utf-8")) <= max_bytes)


def validate_request(args):
    schema = TOOL["inputSchema"]
    if (not isinstance(args, dict) or not args.keys() <= schema["properties"].keys()
            or not args.keys() >= set(schema["required"])):
        raise BridgeError(INVALID_REQUEST)
    try:
        mode = args.get("mode", "chat")
        prompt = args["prompt"]
        expect_json = args.get("expect_json_object", False)
        if (valid_text(prompt, PROMPT_BYTES) and mode in MODES and args["model"] in MODELS
                and args["effort"] in EFFORTS and type(args["timeout_sec"]) is int
                and 1 <= args["timeout_sec"] <= MAX_TIMEOUT
                and type(expect_json) is bool):
            out = {
                "prompt": prompt,
                "model": args["model"],
                "effort": args["effort"],
                "timeout_sec": args["timeout_sec"],
            }
            if "expect_json_object" in args:
                out["expect_json_object"] = expect_json
            if mode == "task" or (mode == "auto" and prompt.startswith("[task]")
                                  and prompt[6:7].isspace() and prompt[6:].strip()):
                out["mode"] = "task"
                return out
            if args["effort"] != "default":
                return out
    except UnicodeError:
        pass
    raise BridgeError(INVALID_REQUEST)


def validate_envelope(result, request):
    try:
        if (isinstance(result, dict)
                and result.keys() == {"status", "model", "effort", "response", "usage"}
                and result["status"] == "SUCCESS" and result["model"] == request["model"]
                and result["effort"] == request["effort"] and result["usage"] is None
                and valid_text(result["response"], RESPONSE_BYTES)):
            return result
    except UnicodeError:
        pass
    raise BridgeError(INVALID_RESPONSE)


async def wait_fd(fd, writable):
    loop = asyncio.get_running_loop()
    ready = loop.create_future()
    register = loop.add_writer if writable else loop.add_reader
    unregister = loop.remove_writer if writable else loop.remove_reader

    def mark_ready():
        if not ready.done():
            ready.set_result(None)

    register(fd, mark_ready)
    try:
        await ready
    finally:
        unregister(fd)


async def read_fd(fd, size):
    while True:
        try:
            return os.read(fd, size)
        except BlockingIOError:
            await wait_fd(fd, writable=False)


async def write_fd(fd, data):
    remaining = memoryview(data)
    while remaining:
        try:
            remaining = remaining[os.write(fd, remaining):]
        except BlockingIOError:
            await wait_fd(fd, writable=True)


async def read_bounded(read, limit, *, discard_overflow=False):
    data = bytearray()
    overflow = False
    while chunk := await read(65536):
        room = limit - len(data)
        if len(chunk) > room:
            if not discard_overflow:
                raise BridgeError(LIMIT)
            overflow = True
        data.extend(chunk[:room])
    return b"" if overflow else bytes(data)


async def stop_process(proc, grace):
    if proc.stdin is not None and not proc.stdin.is_closing():
        proc.stdin.transport.abort()

    async def discard(reader):
        while await reader.read(65536):
            await asyncio.sleep(0)

    cleanup = [asyncio.create_task(proc.wait())]
    for reader in (proc.stdout, proc.stderr):
        if reader is not None and not reader.at_eof():
            cleanup.append(asyncio.create_task(discard(reader)))
    try:
        for sig in (None, signal.SIGTERM, signal.SIGKILL):
            if sig is not None:
                try:
                    os.killpg(proc.pid, sig)
                except ProcessLookupError:
                    pass
            _, pending = await asyncio.wait(cleanup, timeout=grace)
            if not pending:
                return
    finally:
        for task in cleanup:
            if not task.done():
                task.cancel()
        await asyncio.gather(*cleanup, return_exceptions=True)


# Cooperative launch pacing & error cooldowns (seconds).
COOLDOWN = {
    "GW_WEB_LIMIT": 60,
    "GW_WEB_NETWORK": 8,
    "GW_WEB_BANNER": 8,
    "GW_WEB_GENERATION": 8,
    "GW_WEB_ERROR": 8,
    BUSY: 2,
}


def pace_file_path():
    return os.getenv("GWM_PACE_FILE") or os.getenv("GW_PACE_FILE")


def admit(clock=time.monotonic, failure=None, path=None):
    target = path if path is not None else pace_file_path()
    if not target:
        return True
    fd = os.open(target, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    try:
        info = os.fstat(fd)
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid()
                or info.st_mode & 0o077 or info.st_nlink != 1):
            raise BridgeError(INVALID_REQUEST)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return False
        current = int(clock() * 1000)
        after = int(os.read(fd, 32) or b"0")
        if after > current + 60000:
            after = 0
        if not failure and current < after:
            return False
        delay = COOLDOWN[failure] if failure else 2
        stamp = str(max(after, current + delay * 1000)).encode()
        os.pwrite(fd, stamp, 0)
        os.ftruncate(fd, len(stamp))
        return True
    finally:
        os.close(fd)


@asynccontextmanager
async def worker_slot(paths):
    while True:
        for path in paths:
            fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC)
            try:
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    continue
                if not admit():
                    break
                try:
                    yield path
                except BridgeError as exc:
                    if str(exc) in COOLDOWN:
                        while not admit(failure=str(exc)):
                            await asyncio.sleep(0.01)
                    raise
                return
            finally:
                os.close(fd)
        await asyncio.sleep(0.05)


async def worker_call(path, args):
    proc = await asyncio.create_subprocess_exec(
        path, stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE, start_new_session=True,
    )

    async def submit():
        proc.stdin.write(json_line(args))
        await proc.stdin.drain()

    transfers = [
        asyncio.create_task(submit()),
        asyncio.create_task(read_bounded(proc.stdout.read, WORKER_BYTES)),
        asyncio.create_task(read_bounded(proc.stderr.read, STDERR_BYTES, discard_overflow=True)),
    ]
    try:
        _, stdout, stderr = await asyncio.gather(*transfers)
        exit_code = await proc.wait()
        if exit_code == 75:
            raise BridgeError(BUSY)
        if exit_code != 0:
            tags = WORKER_TAGS.keys() & stderr.decode("utf-8", errors="replace").splitlines()
            raise BridgeError(WORKER_TAGS[tags.pop()] if len(tags) == 1 else WORKER_FAILED)
        if b"\n" in stdout[:-1] or not stdout.endswith(b"\n"):
            raise BridgeError(INVALID_RESPONSE)
        try:
            return validate_envelope(decode(stdout), args)
        except (ValueError, RecursionError):
            raise BridgeError(INVALID_RESPONSE) from None
    finally:
        async def finish():
            for task in transfers:
                if not task.done():
                    task.cancel()
            await asyncio.gather(*transfers, return_exceptions=True)
            await stop_process(proc, grace=0.35)

        cleanup = asyncio.create_task(finish())
        try:
            await asyncio.shield(cleanup)
        except asyncio.CancelledError:
            await cleanup
            raise


def valid_id(value):
    if type(value) is int:
        return True
    if isinstance(value, str):
        try:
            value.encode("utf-8")
            return True
        except UnicodeError:
            pass
    return False


class Service:
    def __init__(self, worker_paths, jobs=None, agents=None):
        self.agents = agents
        self.tool = agents.tool if agents else TOOL
        self.jobs = jobs
        self.worker_paths = worker_paths
        self.state = "new"
        self.active = {}
        self.capacity = 8 if agents else max(8, len(worker_paths))
        self.replies = asyncio.Queue(maxsize=self.capacity)

    async def send(self, request_id, *, result=None, error=None):
        reply = {"jsonrpc": "2.0", "id": request_id}
        if error is not None:
            code, label = error
            reply["error"] = {"code": code, "message": label}
        else:
            reply["result"] = result
        await self.replies.put(reply)

    async def call(self, request_id, args, deadline):
        try:
            if self.agents:
                text = encode(await self.agents.execute(args, deadline))
                is_error = False
            else:
                async with asyncio.timeout_at(deadline), worker_slot(self.worker_paths) as path:
                    loop = asyncio.get_running_loop()
                    if loop.time() >= deadline:
                        raise TimeoutError
                    envelope = await worker_call(path, args)
                    text = encode(envelope)
                    if loop.time() >= deadline:
                        raise TimeoutError
                    is_error = False
        except TimeoutError:
            text, is_error = TIMEOUT, True
        except BridgeError as exc:
            text, is_error = str(exc), True
        except Exception:
            text, is_error = WORKER_FAILED, True
        result = {"content": [{"type": "text", "text": text}], "isError": is_error}
        await self.send(request_id, result=result)

    async def dispatch(self, message):
        if not isinstance(message, dict):
            await self.send(None, error=(-32600, INVALID_REQUEST))
            return
        notification = "id" not in message
        request_id = message.get("id")
        method = message.get("method")
        params = message.get("params", {})
        if (message.get("jsonrpc") != "2.0" or not isinstance(method, str)
                or (not notification and not valid_id(request_id))):
            await self.send(None, error=(-32600, INVALID_REQUEST))
            return
        valid_params = isinstance(params, dict) and isinstance(params.get("_meta", {}), dict)
        if notification:
            if not valid_params:
                return
            if method == "notifications/initialized" and self.state == "initializing":
                self.state = "ready"
            if method == "notifications/cancelled":
                target = params.get("requestId")
                task = self.active.get(target) if valid_id(target) else None
                if task is not None and not task.cancelling():
                    task.cancel()
            return
        if request_id in self.active:
            return
        if not valid_params:
            await self.send(request_id, error=(-32602, INVALID_REQUEST))
        elif method == "ping":
            await self.send(request_id, result={})
        elif method == "initialize" and self.state == "new":
            version = params.get("protocolVersion")
            client = params.get("clientInfo")
            if (not isinstance(version, str) or not version
                    or not isinstance(params.get("capabilities"), dict)
                    or not isinstance(client, dict)
                    or not all(isinstance(client.get(key), str) for key in ("name", "version"))):
                await self.send(request_id, error=(-32602, INVALID_REQUEST))
                return
            self.state = "initializing"
            await self.send(request_id, result={
                "protocolVersion": version if version in VERSIONS else VERSION,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "gwm-mcp", "version": __version__},
            })
        elif self.state != "ready" or method == "initialize":
            await self.send(request_id, error=(-32002, PROTOCOL_ERROR))
        elif method == "tools/list":
            if params.keys() - {"_meta"}:
                await self.send(request_id, error=(-32602, INVALID_REQUEST))
            else:
                await self.send(request_id, result={"tools": [self.tool] + (self.jobs.tools if self.jobs else [])})
        elif method == "tools/call":
            try:
                if params.keys() - {"name", "arguments", "_meta"}:
                    raise BridgeError(INVALID_REQUEST)
                if self.jobs and params.get("name") != TOOL["name"]:
                    try:
                        text = encode(self.jobs.call(params.get("name"), params.get("arguments")))
                        failed = False
                    except BridgeError as exc:
                        text, failed = str(exc), True
                    except Exception:
                        text, failed = WORKER_FAILED, True
                    await self.send(request_id, result={
                        "content": [{"type": "text", "text": text}], "isError": failed,
                    })
                    return
                if params.get("name") != self.tool["name"]:
                    raise BridgeError(INVALID_REQUEST)
                validate = self.agents.validate if self.agents else validate_request
                args = validate(params.get("arguments"))
            except BridgeError:
                await self.send(request_id, error=(-32602, INVALID_REQUEST))
                return
            if len(self.active) >= self.capacity:
                await self.send(request_id, error=(-32000, LIMIT))
                return
            deadline = asyncio.get_running_loop().time() + args["timeout_sec"]
            task = asyncio.create_task(self.call(request_id, args, deadline))
            self.active[request_id] = task
            task.add_done_callback(lambda _task: self.active.pop(request_id))
        else:
            await self.send(request_id, error=(-32601, PROTOCOL_ERROR))

    async def receive(self):
        limit = REQUEST_BYTES * (len(self.worker_paths) if self.agents else 1)
        frame = bytearray()
        while chunk := await read_fd(0, 65536):
            lines = chunk.split(b"\n")
            for line in lines[:-1]:
                if len(frame) + len(line) > limit:
                    raise BridgeError(LIMIT)
                frame.extend(line)
                try:
                    message = decode(bytes(frame))
                except (ValueError, RecursionError):
                    await self.send(None, error=(-32700, PROTOCOL_ERROR))
                else:
                    await self.dispatch(message)
                frame.clear()
                await asyncio.sleep(0)
            frame.extend(lines[-1])
            if len(frame) > limit:
                raise BridgeError(LIMIT)

    async def write(self):
        while True:
            await write_fd(1, json_line(await self.replies.get()))

    async def run(self):
        connection = (asyncio.create_task(self.receive()), asyncio.create_task(self.write()))
        try:
            done, _ = await asyncio.wait(connection, return_when=asyncio.FIRST_COMPLETED)
            for task in done:
                task.result()
        except BrokenPipeError:
            pass
        finally:
            pending = (*connection, *self.active.values())
            for task in pending:
                if not task.done() and not task.cancelling():
                    task.cancel()
            await asyncio.gather(*pending, return_exceptions=True)


async def rpc(proc, method, request_id=None, params=None):
    request = {"jsonrpc": "2.0", "method": method}
    if params is not None:
        request["params"] = params
    if request_id is not None:
        request["id"] = request_id
    proc.stdin.write(json_line(request))
    await proc.stdin.drain()
    if request_id is None:
        return None
    try:
        frame = await proc.stdout.readuntil(b"\n")
        reply = decode(frame)
        if (isinstance(reply, dict) and reply.keys() == {"jsonrpc", "id", "result"}
                and reply["jsonrpc"] == "2.0" and type(reply["id"]) is int
                and reply["id"] == request_id and isinstance(reply["result"], dict)):
            return reply["result"]
    except (ValueError, RecursionError, asyncio.IncompleteReadError, asyncio.LimitOverrunError):
        pass
    raise BridgeError(PROTOCOL_ERROR)


async def research_cli(options):
    if (options.model not in MODELS or options.effort not in EFFORTS
            or options.timeout_sec is None or not 1 <= options.timeout_sec <= MAX_TIMEOUT):
        raise BridgeError(INVALID_REQUEST)
    proc = None
    try:
        async with asyncio.timeout(options.timeout_sec) as budget:
            raw = await read_bounded(lambda size: read_fd(0, size), PROMPT_BYTES)
            try:
                prompt = raw.decode("utf-8")
            except UnicodeError:
                raise BridgeError(INVALID_REQUEST) from None
            req_payload = {
                "prompt": prompt,
                "model": options.model,
                "mode": options.mode or "chat",
                "effort": options.effort,
                "timeout_sec": options.timeout_sec,
            }
            if getattr(options, "expect_json_object", False):
                req_payload["expect_json_object"] = True
            args = validate_request(req_payload)
            launcher_args = [arg for path in options.worker for arg in ("--worker", path)]
            env = os.environ.copy()
            pkg_parent = str(Path(__file__).resolve().parent.parent)
            env["PYTHONPATH"] = f"{pkg_parent}:{env['PYTHONPATH']}" if env.get("PYTHONPATH") else pkg_parent
            proc = await asyncio.create_subprocess_exec(
                sys.executable, "-m", "gwm.bridge", "--serve", *launcher_args,
                stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.DEVNULL, start_new_session=True, limit=MCP_REPLY_BYTES,
                env=env,
            )
            init = await rpc(proc, "initialize", 1, {
                "protocolVersion": VERSION, "capabilities": {},
                "clientInfo": {"name": "gwm_cli", "version": __version__},
            })
            capabilities = init.get("capabilities")
            info = init.get("serverInfo")
            if (init.get("protocolVersion") != VERSION or not isinstance(capabilities, dict)
                    or not isinstance(capabilities.get("tools"), dict) or not isinstance(info, dict)
                    or not all(isinstance(info.get(key), str) for key in ("name", "version"))):
                raise BridgeError(PROTOCOL_ERROR)
            await rpc(proc, "notifications/initialized")
            reply = await rpc(proc, "tools/call", 2, {"name": TOOL["name"], "arguments": args})
            content = reply.get("content")
            if not isinstance(content, list) or len(content) != 1:
                raise BridgeError(PROTOCOL_ERROR)
            block = content[0]
            if (not isinstance(block, dict) or block.keys() != {"type", "text"}
                    or block["type"] != "text" or not isinstance(block["text"], str)):
                raise BridgeError(PROTOCOL_ERROR)
            if reply.get("isError") is True and block["text"] in TOOL_ERRORS:
                raise BridgeError(block["text"])
            if reply.get("isError") is not False:
                raise BridgeError(PROTOCOL_ERROR)
            try:
                envelope = validate_envelope(decode(block["text"]), args)
            except (ValueError, RecursionError):
                raise BridgeError(INVALID_RESPONSE) from None
            if asyncio.get_running_loop().time() >= budget.when():
                raise TimeoutError
            await write_fd(1, json_line(envelope))
    finally:
        if proc is not None:
            await stop_process(proc, grace=1.1)


class ArgumentParser(argparse.ArgumentParser):
    def error(self, _message):
        raise BridgeError(INVALID_REQUEST)


async def run(options):
    os.set_blocking(0, False)
    os.set_blocking(1, False)
    loop = asyncio.get_running_loop()
    task = asyncio.current_task()

    def cancel():
        if not task.cancelling():
            task.cancel()

    loop.add_signal_handler(signal.SIGTERM, cancel)
    loop.add_signal_handler(signal.SIGINT, cancel)
    if options.serve:
        jobs = agents = None
        if options.agent_dir is not None:
            from .agents import Agents
            agents = Agents(options.agent_dir, options.worker, sys.modules[__name__])
        if options.task_dir:
            from .durable_tasks import Jobs
            jobs = Jobs(options.task_dir, options.worker, sys.modules[__name__])
        await Service(options.worker, jobs, agents).run()
    else:
        await research_cli(options)


def validate_workers(paths):
    if not 1 <= len(paths) <= MAX_WORKERS:
        raise BridgeError(INVALID_REQUEST)
    identities = set()
    for path in paths:
        if not os.path.isabs(path) or not os.access(path, os.X_OK):
            raise BridgeError(INVALID_REQUEST)
        try:
            info = os.stat(path)
        except OSError:
            raise BridgeError(INVALID_REQUEST) from None
        identity = (info.st_dev, info.st_ino)
        if not stat.S_ISREG(info.st_mode) or identity in identities:
            raise BridgeError(INVALID_REQUEST)
        identities.add(identity)


def main(argv=None):
    parser = ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--worker", action="append", metavar="PATH",
                        help=f"trusted executable launcher, repeat for up to {MAX_WORKERS} independent slots")
    parser.add_argument("--serve", action="store_true")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--agent-dir", help="serve only gemini_delegate with a private local file root")
    mode.add_argument("--task-dir", help="opt in to private local async result storage (stdio only)")
    parser.add_argument("--mode", choices=MODES, help=TOOL["inputSchema"]["properties"]["mode"]["description"])
    parser.add_argument("--model")
    parser.add_argument("--effort")
    parser.add_argument("--timeout-sec", type=int)
    parser.add_argument("--expect-json-object", action="store_true")
    try:
        options = parser.parse_args(argv)
        if not options.worker:
            try:
                cfg = GwmConfig.from_env()
                options.worker = cfg.worker_paths()
            except ConfigError as exc:
                raise BridgeError(INVALID_REQUEST) from exc
        if (options.agent_dir is not None and (not options.serve or not options.agent_dir)
                or options.task_dir is not None and (not options.serve or not options.task_dir)
                or (options.serve and any(getattr(options, name) is not None
                                         for name in ("model", "effort", "timeout_sec", "mode")))):
            raise BridgeError(INVALID_REQUEST)
        validate_workers(options.worker)
        asyncio.run(run(options))
        return 0
    except BridgeError as exc:
        label = str(exc)
    except TimeoutError:
        label = TIMEOUT
    except (asyncio.CancelledError, KeyboardInterrupt):
        label = CANCELLED
    except Exception:
        label = PROTOCOL_ERROR
    print(label, file=sys.stderr)
    return 1


def agents_main(argv=None):
    """Console entrypoint for gwm-agents (MCP gemini_delegate server)."""
    extra = list(sys.argv[1:] if argv is None else argv)
    if "-h" in extra or "--help" in extra:
        return main(extra)
    try:
        cfg = GwmConfig.from_env()
    except ConfigError:
        print(INVALID_REQUEST, file=sys.stderr)
        return 1
    forwarded = ["--serve"]
    if "--agent-dir" not in extra:
        forwarded.extend(["--agent-dir", str(cfg.state_dir)])
    if "--worker" not in extra:
        for path in cfg.worker_paths():
            forwarded.extend(["--worker", path])
    forwarded.extend(extra)
    return main(forwarded)


if __name__ == "__main__":
    raise SystemExit(main())
