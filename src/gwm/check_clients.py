"""Run isolated prompts or smoke checks through Codex, Pi, or AGY harnesses."""

from __future__ import annotations

import argparse
from contextlib import suppress
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import stat
import subprocess
import sys
import tempfile
import time

from . import bridge as _bridge
from .config import ConfigError, GwmConfig, MAX_SLOTS, resolve_gateway_token, validate_token


GW_ERROR_TAGS = frozenset(_bridge.TOOL_ERRORS | {
    _bridge.INVALID_REQUEST,
    _bridge.PROTOCOL_ERROR,
    _bridge.CANCELLED,
    "GW_UNAUTHORIZED",
    "GW_TASK_REMOTE_UNKNOWN",
})
GW_TAG_RE = re.compile(r"\b(GW_[A-Z0-9_]+)\b")
AGY_INLINE_BYTE_LIMIT = 180_000


def agy_inline_wire_bytes(prompt: str) -> int:
    """Return serialized UTF-8 JSON wire byte length for an AGY inline prompt string."""
    return len(json.dumps(prompt, ensure_ascii=False).encode("utf-8"))


def _normalize_slot_token(word: str, slot_str: str) -> str:
    """Replace only exact slot bindings or trailing remote slot args without corrupting IPs/ports."""
    if word == slot_str:
        return "{slot}"
    if word == f"GWM_SLOT={slot_str}":
        return "GWM_SLOT={slot}"
    if word == f"GW_SLOT={slot_str}":
        return "GW_SLOT={slot}"
    if " " in word:
        try:
            sub = shlex.split(word)
        except ValueError:
            sub = []
        if len(sub) >= 2 and sub[-1] == slot_str:
            return " ".join(sub[:-1] + ["{slot}"])
    return word


def verify_slots(directory: Path, *, slots: int = 5):
    """Check installed worker launchers without executing or printing secrets."""
    if not 1 <= slots <= MAX_SLOTS:
        raise ValueError("slots out of range")
    template = None
    inodes = set()
    for i in range(1, slots + 1):
        worker_file = directory / f"worker-{i}"
        if not worker_file.is_file() or not os.access(worker_file, os.X_OK):
            raise ValueError(f"worker-{i} is missing or not executable")
        info = worker_file.stat()
        identity = (info.st_dev, info.st_ino)
        if identity in inodes:
            raise ValueError(f"worker-{i} does not have a unique inode")
        inodes.add(identity)
        words = shlex.split(worker_file.read_text(encoding="utf-8"), comments=True)
        if len(words) < 2:
            raise ValueError(f"worker-{i} has invalid launcher contents")
        slot_str = str(i)
        normalized = [_normalize_slot_token(w, slot_str) for w in words]
        if template is not None and normalized != template:
            raise ValueError(f"worker-{i} launcher structure differs from worker-1")
        template = normalized


def extract_gw_error_tag(stdout_text: str, stderr_text: str, *, client: str | None = None) -> str | None:
    """Extract the last closed-allowlist GW_* error tag without leaking raw diagnostics."""
    candidates: list[str] = []
    if client == "agy" and stdout_text:
        for line in stdout_text.splitlines():
            line = line.strip()
            if not line.startswith("{"):
                continue
            try:
                event = json.loads(line)
            except ValueError:
                continue
            if isinstance(event, dict) and event.get("event") in ("result", "error"):
                for tag in GW_TAG_RE.findall(json.dumps(event)):
                    if tag in GW_ERROR_TAGS:
                        candidates.append(tag)
    if candidates:
        return candidates[-1]
    for source in (stderr_text, stdout_text):
        if not source:
            continue
        for tag in GW_TAG_RE.findall(source):
            if tag in GW_ERROR_TAGS:
                candidates.append(tag)
    return candidates[-1] if candidates else None


def _write_prompt_ref_fd(prompt_ref_dir: Path, prompt: str) -> tuple[int, str, str]:
    """Write prompt to a private 0700 prompt-ref dir and return (dir_fd, ref_id, token)."""
    data = prompt.encode("utf-8")
    if not prompt.strip() or len(data) > _bridge.PROMPT_BYTES:
        raise ValueError("prompt exceeds sidecar limit")
    path = Path(prompt_ref_dir)
    if not path.is_absolute():
        raise ValueError("prompt-ref directory must be absolute")
    dir_fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        info = os.fstat(dir_fd)
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or (info.st_mode & 0o077):
            raise ValueError("prompt-ref directory must be private (0700) and owned by current uid")
        ref_id = secrets.token_hex(16)
        fd = os.open(ref_id, os.O_CREAT | os.O_EXCL | os.O_WRONLY | os.O_NOFOLLOW, 0o600, dir_fd=dir_fd)
        try:
            with os.fdopen(fd, "wb") as handle:
                handle.write(data)
        except Exception:
            with suppress(OSError):
                os.unlink(ref_id, dir_fd=dir_fd)
            raise
        digest = hashlib.sha256(data).hexdigest()
        return dir_fd, ref_id, f"GW_PROMPT_REF:{ref_id}:{digest}"
    except Exception:
        os.close(dir_fd)
        raise


def write_prompt_ref(prompt_ref_dir: Path, prompt: str) -> str:
    """Write a prompt to a 0600 sidecar file and return GW_PROMPT_REF:<id>:<sha256>."""
    dir_fd, _ref_id, token = _write_prompt_ref_fd(prompt_ref_dir, prompt)
    os.close(dir_fd)
    return token


def _pi_thinking_for_model(model: str) -> str:
    if model.endswith("-task"):
        return "off"
    if model.endswith("-chat-low"):
        return "low"
    if model.endswith("-chat-med"):
        return "medium"
    return "high"


def normalize_agy_model(model: str) -> str:
    """AGY strips trailing -high before sending the Gemini model path; keep -chat-high intact."""
    if model.endswith("-high") and not model.endswith("-chat-high"):
        return model[:-5] + "-chat"
    return model


def build_pi_provider(base_url: str, token: str, model: str) -> dict:
    return {
        "api": "openai-completions",
        "baseUrl": base_url + "/v1",
        "apiKey": token,
        "models": [
            {
                "id": model,
                "name": model,
                "reasoning": True,
                "contextWindow": 1000000,
                "maxTokens": 65536,
                "compat": {"supportsReasoningEffort": True},
            }
        ],
    }


def build_codex_command(base_url: str, model: str, *, instructions_path: Path | None = None) -> list[str]:
    provider = (
        'model_providers.gw={name="GWM",base_url="' + base_url + '/v1",wire_api="responses",'
        'request_max_retries=0,stream_max_retries=0,env_key="GWM_GATEWAY_TOKEN"}'
    )
    cmd = [
        "codex", "exec", "--skip-git-repo-check", "--ephemeral", "--sandbox", "read-only",
        "-c", 'model_provider="gw"',
        "-c", provider,
        "-c", "model_context_window=1000000",
        "-c", "model_auto_compact_token_limit=900000",
    ]
    if instructions_path is not None:
        cmd.extend(["-c", f"model_instructions_file={json.dumps(str(instructions_path))}"])
    cmd.extend(["-m", model, "-"])
    return cmd


def check(
    client: str,
    port: int,
    token: str,
    model: str,
    question: str | None = None,
    *,
    profile: str = "raw",
    prompt_ref_dir: Path | None = None,
) -> bool:
    if not model.endswith(("-task", "-high", "-chat", "-chat-high", "-chat-med", "-chat-low")):
        model += "-task"
    base = f"http://127.0.0.1:{port}/{profile}"
    number = secrets.randbelow(40) + 20
    prompt = question or f"Do not use any tools. Answer with only the integer result of {number}+17."
    ref_dir_fd = None
    ref_id = None
    start = time.monotonic()
    err_tag = None
    output = ""
    ok = False
    try:
        with tempfile.TemporaryDirectory(prefix="gwm-client-") as directory:
            home = Path(directory)
            cwd = home / "empty"
            cwd.mkdir()
            env = dict(
                PATH=os.environ.get("PATH", "/usr/bin:/bin"),
                HOME=directory,
                LANG="C.UTF-8",
                NO_PROXY="127.0.0.1,localhost,::1",
            )
            if client == "codex":
                env.update(CODEX_HOME=directory, GWM_GATEWAY_TOKEN=token, GEMINI_WEB_GATEWAY_TOKEN=token)
                instructions_path = home / "instructions.md"
                with os.fdopen(os.open(instructions_path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w") as handle:
                    handle.write("Follow the user prompt directly.\n")
                cmd = build_codex_command(base, model, instructions_path=instructions_path)
                wire_prompt = prompt
            elif client == "pi":
                env.update(PI_CODING_AGENT_DIR=directory)
                provider = build_pi_provider(base, token, model)
                with os.fdopen(os.open(home / "models.json", os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w") as handle:
                    json.dump({"providers": {"gw": provider}}, handle)
                cmd = [
                    "pi", "--no-extensions", "--no-skills", "--no-mcp", "--no-session",
                    "--no-context-files", "--no-tools", "--system-prompt", " ",
                    "--thinking", _pi_thinking_for_model(model),
                    "--model", "gw/" + model, "-p",
                ]
                wire_prompt = prompt
            else:
                model = normalize_agy_model(model)
                env.update(GEMINI_API_KEY=token, GOOGLE_GEMINI_BASE_URL=base)
                config = dict(apiProvider="API_PROVIDER_GOOGLE_GEMINI", modelName=model, label=model)
                settings = home / "settings.json"
                settings.write_text(
                    json.dumps(dict(
                        modelProvider="gemini",
                        model=model,
                        customModelsConfig=dict(customModels={model: config}),
                    )),
                    encoding="utf-8",
                )
                cmd = [
                    "agy", "--settings", str(settings), "--mode", "plan",
                    "--model", model, "--output-format", "stream-json",
                    "--input-format", "stream-json", "--print-timeout", "7250s", "--disable-slash-commands",
                ]
                payload = prompt
                if (
                    prompt_ref_dir is not None
                    and profile == "raw"
                    and agy_inline_wire_bytes(prompt) > AGY_INLINE_BYTE_LIMIT
                ):
                    ref_dir_fd, ref_id, payload = _write_prompt_ref_fd(prompt_ref_dir, prompt)
                wire_prompt = json.dumps({"event": "user", "message": {"content": payload}}, ensure_ascii=False) + "\n"

            start = time.monotonic()
            stdout_raw = ""
            stderr_raw = ""
            try:
                proc = subprocess.run(
                    cmd,
                    env=env,
                    cwd=cwd,
                    timeout=7300,
                    input=wire_prompt.encode("utf-8"),
                    capture_output=True,
                )
                stdout_raw = proc.stdout.decode("utf-8", errors="replace") if proc.stdout else ""
                stderr_raw = proc.stderr.decode("utf-8", errors="replace") if proc.stderr else ""
                output = stdout_raw.strip()
                if client == "agy":
                    output = ""
                    if stdout_raw.strip():
                        for line in reversed(stdout_raw.strip().splitlines()):
                            line = line.strip()
                            if not line.startswith("{"):
                                continue
                            try:
                                result = json.loads(line)
                            except ValueError:
                                continue
                            if (
                                isinstance(result, dict)
                                and result.get("event") == "result"
                                and isinstance(result.get("result"), dict)
                                and result["result"].get("status") == "SUCCESS"
                                and isinstance(result["result"].get("response"), str)
                            ):
                                output = result["result"]["response"].strip()
                            break
                ok = proc.returncode == 0 and bool(output)
                if question is None:
                    ok = ok and output == str(number + 17)
                if not ok:
                    err_tag = extract_gw_error_tag(stdout_raw, stderr_raw, client=client)
            except subprocess.TimeoutExpired:
                ok = False
                err_tag = _bridge.TIMEOUT
            except (OSError, ValueError, TypeError, KeyError, IndexError, AttributeError):
                ok = False
                err_tag = extract_gw_error_tag(stdout_raw, stderr_raw, client=client)
    except (OSError, ValueError):
        ok = False
        err_tag = _bridge.INVALID_REQUEST
    finally:
        if ref_dir_fd is not None:
            if ref_id is not None:
                with suppress(OSError):
                    os.unlink(ref_id, dir_fd=ref_dir_fd)
            os.close(ref_dir_fd)

    if question is not None:
        if ok:
            print(output)
        else:
            suffix = f" ({err_tag})" if err_tag else ""
            print(f"{client}: Gemini request failed{suffix}", file=sys.stderr)
        return ok
    summary = dict(client=client, ok=ok, error=err_tag, elapsed=round(time.monotonic() - start, 2))
    print(json.dumps(summary), flush=True)
    return ok


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("clients", choices=("pi", "codex", "agy"), nargs="+")
    parser.add_argument("--ask", action="store_true", help="read a single text prompt from stdin")
    parser.add_argument("--verify-slots", type=Path, help="verify installed worker launchers before use")
    parser.add_argument("--slots", type=int, default=None)
    parser.add_argument("--port", type=int, default=None)
    parser.add_argument("--profile", choices=("raw", "text"), default="raw")
    parser.add_argument("--prompt-ref-dir", type=Path, default=None)
    parser.add_argument(
        "--model",
        choices=[
            m + s
            for m in ("gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen")
            for s in ("", "-task", "-high", "-chat", "-chat-high", "-chat-med", "-chat-low")
        ],
        default="gemini-4-carbon",
    )
    args = parser.parse_args(argv)
    try:
        cfg = GwmConfig.from_env()
    except ConfigError as exc:
        parser.error(f"invalid configuration: {exc}")
    slots = args.slots if args.slots is not None else cfg.slots
    port = args.port if args.port is not None else cfg.gateway_port
    prompt_ref_dir = args.prompt_ref_dir if args.prompt_ref_dir is not None else cfg.prompt_ref_dir
    key = resolve_gateway_token(pop=True)
    try:
        if not 1 <= port <= 65535:
            raise ValueError("port out of range")
        validate_token(key)
    except ValueError:
        parser.error("require a loopback port and a 32+ character ASCII gateway token")
    if args.verify_slots:
        try:
            verify_slots(args.verify_slots, slots=slots)
        except (ValueError, OSError) as exc:
            parser.error(f"inconsistent or missing worker launchers: {exc}")
    question = None
    if args.ask:
        if len(args.clients) != 1:
            parser.error("--ask requires exactly one client")
        question = sys.stdin.read()
        if not question.strip():
            parser.error("expected prompt on stdin")
    results = [
        check(
            client,
            port,
            key,
            args.model,
            question,
            profile=args.profile,
            prompt_ref_dir=prompt_ref_dir,
        )
        for client in args.clients
    ]
    return 0 if all(results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
