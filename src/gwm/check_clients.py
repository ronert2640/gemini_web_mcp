"""Run isolated prompts or smoke checks through Codex, Pi, or AGY harnesses."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import subprocess
import sys
import tempfile
import time

from .config import AgmConfig, MAX_SLOTS, resolve_gateway_token, validate_token


GW_TAG_RE = re.compile(r"\bGW_[A-Z0-9_]+\b")
AGY_INLINE_LIMIT = 180_000


def verify_slots(directory: Path, *, slots: int = 5):
    """Check installed worker launchers without executing or printing secrets."""
    if not 1 <= slots <= MAX_SLOTS:
        raise ValueError("slots out of range")
    template = None
    for i in range(1, slots + 1):
        worker_file = directory / f"worker-{i}"
        if not worker_file.is_file() or not os.access(worker_file, os.X_OK):
            raise ValueError(f"worker-{i} is missing or not executable")
        words = shlex.split(worker_file.read_text(encoding="utf-8"), comments=True)
        if len(words) < 2:
            raise ValueError(f"worker-{i} has invalid launcher contents")
        normalized = [w.replace(str(i), "{slot}") for w in words]
        if template is not None and normalized != template:
            raise ValueError(f"worker-{i} launcher structure differs from worker-1")
        template = normalized


def write_prompt_ref(prompt_ref_dir: Path, prompt: str) -> str:
    """Write a prompt to a 0600 sidecar file and return GW_PROMPT_REF:<id>:<sha256>."""
    data = prompt.encode("utf-8")
    digest = hashlib.sha256(data).hexdigest()
    ref_id = secrets.token_hex(16)
    dir_fd = os.open(prompt_ref_dir, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fd = os.open(ref_id, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600, dir_fd=dir_fd)
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
    finally:
        os.close(dir_fd)
    return f"GW_PROMPT_REF:{ref_id}:{digest}"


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


def build_codex_command(base_url: str, model: str) -> list[str]:
    provider = (
        'model_providers.gw={name="AGM",base_url="' + base_url + '/v1",wire_api="responses",'
        'request_max_retries=0,stream_max_retries=0,env_key="AGM_GATEWAY_TOKEN"}'
    )
    return [
        "codex", "exec", "--skip-git-repo-check", "--ephemeral", "--sandbox", "read-only",
        "-c", 'model_provider="gw"',
        "-c", provider,
        "-c", "model_context_window=1000000",
        "-c", "model_auto_compact_token_limit=900000",
        "-m", model, "-",
    ]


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
    with tempfile.TemporaryDirectory(prefix="agm-client-") as directory:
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
            env.update(CODEX_HOME=directory, AGM_GATEWAY_TOKEN=token, GEMINI_WEB_GATEWAY_TOKEN=token)
            cmd = build_codex_command(base, model)
        elif client == "pi":
            env.update(PI_CODING_AGENT_DIR=directory)
            provider = build_pi_provider(base, token, model)
            with os.fdopen(os.open(home / "models.json", os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w") as handle:
                json.dump({"providers": {"gw": provider}}, handle)
            cmd = [
                "pi", "--no-extensions", "--no-skills", "--no-mcp", "--no-session",
                "--no-context-files", "--no-tools", "--system-prompt", " ",
                "--model", "gw/" + model, "-p",
            ]
        else:
            if model.endswith("-high"):
                model = model[:-5] + "-chat-high"
            env.update(GEMINI_API_KEY=token, GOOGLE_GEMINI_BASE_URL=base)
            config = dict(apiProvider="API_PROVIDER_GOOGLE_GEMINI", modelName=model, label=model)
            settings = home / "settings.json"
            settings.write_text(json.dumps(dict(
                modelProvider="gemini",
                model=model,
                customModelsConfig=dict(customModels={model: config}),
            )), encoding="utf-8")
            cmd = [
                "agy", "--settings", str(settings), "--mode", "plan",
                "--model", model, "--output-format", "stream-json",
                "--input-format", "stream-json", "--print-timeout", "7250s", "--disable-slash-commands",
            ]
            payload = prompt
            if prompt_ref_dir is not None and profile == "raw" and len(prompt) > AGY_INLINE_LIMIT:
                payload = write_prompt_ref(prompt_ref_dir, prompt)
            prompt = json.dumps({"event": "user", "message": {"content": payload}}) + "\n"

        start = time.monotonic()
        err_tag = None
        try:
            proc = subprocess.run(cmd, env=env, cwd=cwd, timeout=7300, input=prompt.encode("utf-8"), capture_output=True)
            output = proc.stdout.decode("utf-8", errors="replace").strip()
            stderr_text = proc.stderr.decode("utf-8", errors="replace")
            if client == "agy" and output:
                result = json.loads(output.splitlines()[-1])
                output = (
                    result["result"]["response"].strip()
                    if result.get("event") == "result" and result.get("result", {}).get("status") == "SUCCESS"
                    else ""
                )
            ok = proc.returncode == 0 and bool(output)
            if not ok:
                match = GW_TAG_RE.search(stderr_text + "\n" + output)
                if match:
                    err_tag = match.group(0)
            if question is None:
                ok = ok and output == str(number + 17)
        except (OSError, subprocess.TimeoutExpired, ValueError, TypeError, KeyError, IndexError, AttributeError):
            ok = False

        if question is not None:
            if ok:
                print(output)
            else:
                suffix = f" ({err_tag})" if err_tag else ""
                print(f"{client}: Gemini request failed{suffix}", file=sys.stderr)
            return ok
        print(json.dumps(dict(client=client, ok=ok, error=err_tag, elapsed=round(time.monotonic() - start, 2))), flush=True)
        return ok


def main(argv=None):
    cfg = AgmConfig.from_env()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("clients", choices=("pi", "codex", "agy"), nargs="+")
    parser.add_argument("--ask", action="store_true", help="read a single text prompt from stdin")
    parser.add_argument("--verify-slots", type=Path, help="verify installed worker launchers before use")
    parser.add_argument("--slots", type=int, default=cfg.slots)
    parser.add_argument("--port", type=int, default=cfg.gateway_port)
    parser.add_argument("--profile", choices=("raw", "text"), default="raw")
    parser.add_argument("--prompt-ref-dir", type=Path, default=cfg.prompt_ref_dir)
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
    key = resolve_gateway_token(pop=True)
    try:
        if not 1 <= args.port <= 65535:
            raise ValueError("port out of range")
        validate_token(key)
    except ValueError:
        parser.error("require a loopback port and a 32+ character ASCII gateway token")
    if args.verify_slots:
        try:
            verify_slots(args.verify_slots, slots=args.slots)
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
            args.port,
            key,
            args.model,
            question,
            profile=args.profile,
            prompt_ref_dir=args.prompt_ref_dir,
        )
        for client in args.clients
    ]
    return 0 if all(results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
