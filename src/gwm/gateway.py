"""Loopback-only lossless HTTP/SSE gateway for OpenAI, Gemini, and MCP clients."""

from __future__ import annotations

import argparse
import asyncio
from copy import deepcopy
import hashlib
import hmac
import os
from pathlib import Path
import re
import secrets
import stat
import sys
import time

from aiohttp import web

from . import __version__, bridge as b
from .config import AgmConfig, ConfigError, is_loopback_host, resolve_gateway_token, validate_token


_UNSET = object()
PROMPT_REF_RE = re.compile(r"^GW_PROMPT_REF:([A-Za-z0-9_-]{32,64}):([0-9a-f]{64})$")
MODEL_CATALOG_SUFFIXES = ("", "-task", "-high", "-chat", "-chat-high", "-chat-med", "-chat-low")


def check(condition):
    if not condition:
        raise ValueError


def fields(obj, allowed):
    check(isinstance(obj, dict) and not obj.keys() - set(allowed))


def text(value):
    check(b.valid_text(value, b.PROMPT_BYTES))
    return value


def text_parts(value, kind):
    if kind is not None and isinstance(value, str):
        return text(value)
    check(isinstance(value, list) and value)
    parts = []
    for part in value:
        fields(part, ("text",) if kind is None else ("type", "text"))
        if kind is not None:
            check(part.get("type") == kind)
        check(isinstance(part.get("text"), str))
        parts.append(part["text"])
    return text("".join(parts))


def format_prompt(messages, *, raw_passthrough=False):
    """Format messages into a prompt string with lossless single-turn passthrough and nonce framing."""
    if raw_passthrough:
        user_only = [m for m in messages if m["role"] == "user"]
        non_sys = [m for m in messages if m["role"] not in ("system", "developer")]
        if len(user_only) == 1 and len(non_sys) == 1:
            return user_only[0]["text"]
    if len(messages) == 1 and messages[0]["role"] == "user":
        return messages[0]["text"]
    nonce = secrets.token_hex(8)
    blocks = [
        f"<<<GW_MSG_{nonce} role={m['role']}>>>\n{m['text']}\n<<<GW_END_{nonce}>>>"
        for m in messages
    ]
    return "\n".join(blocks)


def route_model(model, mode, effort):
    """Resolve model suffix, mode, and effort with AGY-safe explicit suffixes."""
    check(isinstance(model, str) and mode in (_UNSET, "chat", "task"))
    suffix_routes = (
        ("-chat-high", "chat", "high"),
        ("-chat-med", "chat", "medium"),
        ("-chat-low", "chat", "low"),
        ("-chat", "chat", "high"),
        ("-high", "chat", "high"),
        ("-task", "task", "default"),
    )
    for suffix, target_mode, target_effort in suffix_routes:
        if model.endswith(suffix):
            check(mode in (_UNSET, target_mode))
            check(effort in (_UNSET, target_effort))
            model, mode, effort = model[:-len(suffix)], target_mode, target_effort
            break
    if mode is _UNSET:
        mode = "task" if effort in (_UNSET, "default") else "chat"
    if effort is _UNSET:
        effort = "default" if mode == "task" else "high"
    check((mode == "task") == (effort == "default"))
    return dict(model=model, mode=mode, effort=effort)


def resolve_prompt_ref(content: str, prompt_ref_dir: Path | None) -> str:
    """Resolve GW_PROMPT_REF:<id>:<sha256> sidecar safely on trusted loopback /raw/ profile."""
    stripped = content.strip()
    match = PROMPT_REF_RE.fullmatch(stripped)
    if not match:
        return content
    if prompt_ref_dir is None:
        raise ValueError("prompt-ref disabled")
    ref_id, expected_sha = match.group(1), match.group(2)
    try:
        dir_fd = os.open(prompt_ref_dir, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError as exc:
        raise ValueError("invalid prompt-ref directory") from exc
    try:
        dir_info = os.fstat(dir_fd)
        check(dir_info.st_uid == os.getuid() and not (dir_info.st_mode & 0o077))
        try:
            fd = os.open(ref_id, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=dir_fd)
        except OSError as exc:
            raise ValueError("invalid prompt-ref target") from exc
        try:
            info = os.fstat(fd)
            check(
                stat.S_ISREG(info.st_mode)
                and info.st_uid == os.getuid()
                and info.st_nlink == 1
                and info.st_size <= b.PROMPT_BYTES
            )
            with os.fdopen(fd, "rb") as handle:
                fd = -1
                raw = handle.read(b.PROMPT_BYTES + 1)
            check(len(raw) <= b.PROMPT_BYTES)
            digest = hashlib.sha256(raw).hexdigest()
            check(hmac.compare_digest(digest, expected_sha))
            decoded = raw.decode("utf-8")
            check(b.valid_text(decoded, b.PROMPT_BYTES))
            os.unlink(ref_id, dir_fd=dir_fd)
            return decoded
        finally:
            if fd >= 0:
                os.close(fd)
    except OSError as exc:
        raise ValueError("invalid prompt-ref io") from exc
    finally:
        os.close(dir_fd)


def openai_request(data, responses, *, raw_passthrough=False):
    if responses:
        fields(data, ("model", "input", "instructions", "stream", "store", "reasoning"))
        check(data.get("store", False) is False)
        reasoning = data.get("reasoning", {})
        fields(reasoning, ("effort",))
        effort = reasoning.get("effort", _UNSET)
        source = data.get("input")
        kind = "input_text"
    else:
        fields(data, ("model", "messages", "stream", "reasoning_effort"))
        effort = data.get("reasoning_effort", _UNSET)
        source = data.get("messages")
        kind = "text"
    check(type(data.get("stream", False)) is bool)
    messages = []
    if responses and "instructions" in data:
        messages.append({"role": "system", "text": text(data["instructions"])})
    if responses and isinstance(source, str):
        source = [{"role": "user", "content": source}]
    check(isinstance(source, list) and source)
    for message in source:
        fields(message, ("role", "content", "type") if responses else ("role", "content"))
        check(message.get("type", "message") == "message")
        role = message.get("role")
        check(role in ("user", "assistant", "system", "developer"))
        messages.append({"role": role, "text": text_parts(message.get("content"), kind)})
    return data.get("model"), effort, format_prompt(messages, raw_passthrough=raw_passthrough)


def vertex_request(data, model, *, raw_passthrough=False):
    fields(data, ("contents", "systemInstruction"))
    source = data.get("contents")
    check(isinstance(source, list) and source)
    messages = []
    if "systemInstruction" in data:
        instruction = data["systemInstruction"]
        fields(instruction, ("parts",))
        messages.append({"role": "system", "text": text_parts(instruction.get("parts"), None)})
    for item in source:
        fields(item, ("role", "parts"))
        role = item.get("role", "user")
        check(role in ("user", "model"))
        messages.append({
            "role": "assistant" if role == "model" else role,
            "text": text_parts(item.get("parts"), None),
        })
    return model, _UNSET, format_prompt(messages, raw_passthrough=raw_passthrough)


def client_text(route, data):
    """Strip benign harness client fields while preserving thinking/reasoning effort."""
    check(isinstance(data, dict))
    data = data.copy()
    tools = data.pop("tools", [])
    check(isinstance(tools, list))
    if route == "gemini":
        options = data.pop("generationConfig", {})
        fields(options, ("maxOutputTokens", "thinkingConfig", "temperature", "topP", "topK"))
        thinking = options.get("thinkingConfig", {})
        fields(thinking, ("includeThoughts", "thinkingLevel", "thinkingBudget"))
        if "thinkingBudget" in thinking:
            check(type(thinking["thinkingBudget"]) is int and thinking["thinkingBudget"] == -1
                  and "thinkingLevel" not in thinking)
        effort = thinking.get("thinkingLevel", _UNSET)
        check(effort is _UNSET or isinstance(effort, str))
        if "systemInstruction" in data:
            instruction = data["systemInstruction"].copy()
            check(isinstance(instruction, dict))
            check(instruction.pop("role", "system") in ("system", "user", ""))
            data["systemInstruction"] = instruction
        return data, effort if effort is _UNSET else effort.lower()

    check(data.pop("tool_choice", "auto") in ("auto", "none"))
    check(data.pop("store", False) is False)
    data.pop("parallel_tool_calls", None)
    if route == "responses":
        for field in ("prompt_cache_key", "client_metadata", "include", "max_output_tokens"):
            data.pop(field, None)
        if "reasoning" in data:
            check(isinstance(data["reasoning"], dict))
            data["reasoning"] = data["reasoning"].copy()
            data["reasoning"].pop("summary", None)
        if isinstance(data.get("input"), list):
            cleaned_input = []
            for msg in data["input"]:
                check(isinstance(msg, dict))
                copy_msg = msg.copy()
                copy_msg.pop("id", None)
                cleaned_input.append(copy_msg)
            data["input"] = cleaned_input
        effort = data.get("reasoning", {}).get("effort", _UNSET)
    else:
        options = data.pop("stream_options", {})
        fields(options, ("include_usage",))
        data.pop("max_completion_tokens", None)
        data.pop("max_tokens", None)
        effort = data.get("reasoning_effort", _UNSET)
    return data, effort


def render(route, envelope, call=None):
    body = envelope["response"]
    model = envelope["model"]
    uid = secrets.token_hex(16)
    now = int(time.time())
    if route == "chat":
        message = dict(role="assistant", content=body)
        if call:
            message.update(content=None, tool_calls=[dict(
                id="call_" + uid,
                type="function",
                function=dict(name=call[0], arguments=call[1]),
            )])
        return dict(
            id="chatcmpl-" + uid,
            object="chat.completion",
            created=now,
            model=model,
            usage=None,
            choices=[dict(index=0, finish_reason="tool_calls" if call else "stop", message=message)],
        )
    if route == "responses":
        block = dict(type="output_text", text=body, annotations=[])
        message = dict(type="message", role="assistant", status="completed", id="msg_" + uid, content=[block])
        if call:
            message = dict(
                type="function_call",
                id="fc_" + uid,
                call_id="call_" + uid,
                status="completed",
                name=call[0],
                arguments=call[1],
            )
        return dict(
            id="resp_" + uid,
            object="response",
            created_at=now,
            model=model,
            status="completed",
            output=[message],
            usage=None,
            error=None,
        )
    return dict(
        candidates=[dict(index=0, content=dict(role="model", parts=[dict(text=body)]), finishReason="STOP")],
        modelVersion=model,
    )


def frames(route, result):
    if route == "gemini":
        yield result
        return
    if route == "chat":
        choice = result["choices"][0]
        message = choice["message"]

        def chunk(delta, reason=None):
            return dict(result, object="chat.completion.chunk",
                        choices=[dict(index=0, delta=delta, finish_reason=reason)])

        yield chunk({"role": "assistant"})
        if "tool_calls" in message:
            yield chunk({"tool_calls": [dict(message["tool_calls"][0], index=0)]})
        else:
            body = message["content"]
            for i in range(0, len(body), 512):
                yield chunk({"content": body[i:i + 512]})
        yield chunk({}, choice["finish_reason"])
        yield "[DONE]"
        return

    item = result["output"][0]
    pending = dict(result, output=[], status="in_progress")
    yield dict(type="response.created", response=pending)
    yield dict(type="response.in_progress", response=pending)
    tool = item["type"] == "function_call"
    opening = dict(item, status="in_progress", **({"arguments": ""} if tool else {"content": []}))
    yield dict(type="response.output_item.added", output_index=0, item=opening)
    ref = dict(output_index=0, item_id=item["id"])
    if tool:
        yield dict(type="response.function_call_arguments.delta", delta=item["arguments"], **ref)
        yield dict(type="response.function_call_arguments.done", arguments=item["arguments"], **ref)
    else:
        ref["content_index"] = 0
        part = item["content"][0]
        yield dict(type="response.content_part.added", part=dict(part, text=""), **ref)
        for i in range(0, len(part["text"]), 512):
            yield dict(type="response.output_text.delta", delta=part["text"][i:i + 512], **ref)
        yield dict(type="response.output_text.done", text=part["text"], **ref)
        yield dict(type="response.content_part.done", part=part, **ref)
    yield dict(type="response.output_item.done", output_index=0, item=item)
    yield dict(type="response.completed", response=result)


async def stream_response(request, route, generate, headers=None):
    resp_headers = {"Content-Type": "text/event-stream", "Cache-Control": "no-store"}
    if headers:
        resp_headers.update(headers)
    response = web.StreamResponse(headers=resp_headers)
    await response.prepare(request)
    job = asyncio.create_task(generate())
    try:
        while not job.done():
            if route != "gemini":
                await response.write(b": waiting\n\n")
            await asyncio.wait([job], timeout=10)
        try:
            events = frames(route, job.result())
        except Exception as exc:
            label = (str(exc) if isinstance(exc, b.BridgeError) else
                     b.TIMEOUT if isinstance(exc, TimeoutError) else b.WORKER_FAILED)
            events = ([dict(type="error", code=label, message=label, param=None)]
                      if route == "responses" else [{"error": dict(code=label, message=label)}])
        for seq, event in enumerate(events):
            prefix = ""
            if route == "responses":
                event["sequence_number"] = seq
                prefix = f"event: {event['type']}\n"
            data = event if isinstance(event, str) else b.encode(event)
            async with asyncio.timeout(10):
                await response.write(f"{prefix}data: {data}\n\n".encode())
    finally:
        job.cancel()
        await asyncio.gather(job, return_exceptions=True)
    return response


async def mcp(paths, body, timeout):
    fields(body, ("jsonrpc", "method", "params", "id"))
    method = body["method"]
    check(isinstance(method, str) and body.get("jsonrpc") == "2.0")
    if "id" not in body:
        check(method == "notifications/initialized")
        return web.Response(status=202)
    check(b.valid_id(body["id"]))
    service = b.Service(paths)
    if method != "initialize":
        service.state = "ready"
    if method == "tools/call":
        params = body.get("params")
        if isinstance(params, dict) and isinstance(params.get("arguments"), dict):
            args = params["arguments"]
            if params.get("name") == "gemini_ask":
                mode = args.get("mode", _UNSET)
                if mode == "auto":
                    mode = b.validate_request(dict(args, effort="high")).get("mode", "chat")
                args.update(route_model(args.get("model"), mode, args.get("effort", _UNSET)))
            budget = args.get("timeout_sec")
            if type(budget) is int and budget > timeout:
                raise ValueError
    try:
        await service.dispatch(body)
        reply = await service.replies.get()
        if method == "tools/list" and "result" in reply:
            reply = deepcopy(reply)
            tool = reply["result"]["tools"][0]
            tool["description"] = (
                "Default HTTP tasks may persist in Gemini history. Use mode=chat for a temporary conversation."
            )
            schema = tool["inputSchema"]
            schema["properties"]["effort"]["description"] = (
                "Tasks use default. Explicit low, medium or high selects temporary chat when mode is omitted."
            )
            schema["properties"]["timeout_sec"]["maximum"] = timeout
            schema["properties"]["mode"]["default"] = "task"
            schema["required"].remove("effort")
        return web.json_response(reply, dumps=b.encode)
    finally:
        tasks = list(service.active.values())
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)


def model_catalog():
    created = 1735689600
    items = []
    for base in b.MODELS:
        for suffix in MODEL_CATALOG_SUFFIXES:
            items.append({
                "id": f"{base}{suffix}",
                "object": "model",
                "created": created,
                "owned_by": "agm",
            })
    return {"object": "list", "data": items}


def application(
    paths,
    token,
    timeout,
    *,
    function_tools=False,
    prompt_ref_dir: str | Path | None = None,
    task_dedup_window_sec: float = 15.0,
):
    if function_tools:
        from . import functions
    else:
        functions = None
    validate_token(token)
    b.validate_workers(paths)
    check(1 <= timeout <= b.MAX_TIMEOUT)
    ref_dir = Path(prompt_ref_dir).resolve() if prompt_ref_dir else None
    if ref_dir is not None and not ref_dir.is_dir():
        raise ValueError("prompt_ref_dir must be an existing directory")
    capacity = asyncio.Semaphore(max(8, len(paths)))
    recent_tasks: dict[tuple[str, str], float] = {}

    def error(code, label):
        return web.json_response(
            {"error": {"message": label, "code": label}},
            status=code,
            headers={"X-GW-Error-Tag": label},
        )

    def check_loopback_headers(request):
        if "Origin" in request.headers:
            return False
        sockname = request.transport.get_extra_info("sockname")
        port = sockname[1] if sockname else None
        allowed = {f"127.0.0.1:{port}", f"localhost:{port}", f"[::1]:{port}"}
        return request.host in allowed

    def check_auth(request, route):
        auth = request.headers.getall("Authorization", [])
        if route == "gemini" and not auth:
            auth = ["Bearer " + key for key in request.headers.getall("x-goog-api-key", [])]
        return len(auth) == 1 and hmac.compare_digest(auth[0].encode(), ("Bearer " + token).encode())

    async def handle_healthz(request):
        if not check_loopback_headers(request):
            return error(403, b.INVALID_REQUEST)
        return web.json_response(
            {"status": "ok", "slots": len(paths), "version": __version__},
            dumps=b.encode,
        )

    async def handle_models(request):
        if not check_auth(request, "models"):
            return error(401, "GW_UNAUTHORIZED")
        if not check_loopback_headers(request):
            return error(403, b.INVALID_REQUEST)
        return web.json_response(model_catalog(), dumps=b.encode)

    async def handle(request):
        route_name = request.match_info.route.name
        is_raw = route_name.startswith("raw_")
        is_text = route_name.startswith("text_")
        route = route_name.removeprefix("raw_").removeprefix("text_")
        if not check_auth(request, route):
            return error(401, "GW_UNAUTHORIZED")
        if not check_loopback_headers(request):
            return error(403, b.INVALID_REQUEST)
        if request.content_length and request.content_length > b.REQUEST_BYTES:
            return error(413, b.LIMIT)
        if ((request.query_string and not (route == "gemini" and request.query_string == "alt=sse"))
                or request.content_type != "application/json"
                or "Content-Encoding" in request.headers):
            return error(400, b.INVALID_REQUEST)
        if capacity.locked():
            return error(429, b.LIMIT)
        async with capacity:
            try:
                async with asyncio.timeout(10):
                    body = b.decode(await request.read())
                if route == "mcp":
                    check("MCP-Session-Id" not in request.headers)
                    check(request.headers.get("MCP-Protocol-Version", b.VERSION) in b.VERSIONS)
                    return await mcp(paths, body, timeout)
                check(isinstance(body, dict))
                mode = body.pop("mode", _UNSET)
                spec = None
                if functions is not None and not (is_text or is_raw) and route in ("chat", "responses"):
                    body, spec = functions.prepare(body, route == "responses")
                requested_effort = _UNSET
                if is_text or is_raw:
                    body, requested_effort = client_text(route, body)
                if route in ("vertex", "gemini"):
                    model, effort, content = vertex_request(
                        body, request.match_info["model"], raw_passthrough=is_raw
                    )
                    if route == "gemini":
                        effort = requested_effort
                else:
                    model, effort, content = openai_request(
                        body, route == "responses", raw_passthrough=is_raw
                    )
                    if effort is _UNSET and requested_effort is not _UNSET:
                        effort = requested_effort
                if is_raw:
                    content = resolve_prompt_ref(content, ref_dir)

                req_timeout = timeout
                raw_timeout = request.headers.get("X-GW-Timeout-Sec")
                if raw_timeout is not None:
                    parsed_timeout = int(raw_timeout)
                    check(parsed_timeout >= 1)
                    req_timeout = min(parsed_timeout, timeout)

                expect_json = request.headers.get("X-GW-Expect-Json", "").strip().lower() in ("1", "true", "yes")
                routed = route_model(model, mode, effort)
                payload = dict(**routed, prompt=content, timeout_sec=req_timeout)
                if expect_json:
                    payload["expect_json_object"] = True
                args = b.validate_request(payload)

                dedup_key = None
                if routed["mode"] == "task" and task_dedup_window_sec > 0:
                    now_mono = time.monotonic()
                    expired = [k for k, ts in recent_tasks.items() if now_mono - ts > task_dedup_window_sec]
                    for k in expired:
                        recent_tasks.pop(k, None)
                    dedup_key = (routed["model"], hashlib.sha256(content.encode("utf-8")).hexdigest())
                    if dedup_key in recent_tasks:
                        return error(409, b.BUSY)
                    recent_tasks[dedup_key] = now_mono

                gw_headers = {
                    "X-GW-Model": routed["model"],
                    "X-GW-Mode": routed["mode"],
                    "X-GW-Effort": routed["effort"],
                }

                async def generate():
                    async with asyncio.timeout(req_timeout) as budget:
                        async with b.worker_slot(paths) as path:
                            loop = asyncio.get_running_loop()
                            if loop.time() >= budget.when():
                                raise TimeoutError
                            envelope = await b.worker_call(path, args)
                            if loop.time() >= budget.when():
                                raise TimeoutError
                    call = None
                    if spec is not None:
                        try:
                            call = functions.parse(envelope["response"], spec)
                        except (ValueError, RecursionError, TypeError):
                            raise b.BridgeError(b.INVALID_RESPONSE) from None
                    return render(route, envelope, call)

                if route == "gemini" or body.get("stream"):
                    return await stream_response(request, route, generate, headers=gw_headers)
                return web.json_response(await generate(), dumps=b.encode, headers=gw_headers)
            except web.HTTPRequestEntityTooLarge:
                return error(413, b.LIMIT)
            except (KeyError, TypeError, ValueError, RecursionError):
                return error(400, b.INVALID_REQUEST)
            except b.BridgeError as exc:
                if str(exc) == b.BUSY:
                    return error(429, b.BUSY)
                return error(400 if str(exc) == b.INVALID_REQUEST else 502, str(exc))
            except TimeoutError:
                return error(504, b.TIMEOUT)
            except Exception:
                return error(502, b.WORKER_FAILED)

    app = web.Application(client_max_size=b.REQUEST_BYTES, handler_args={"auto_decompress": False})
    app.router.add_get("/healthz", handle_healthz, name="healthz")
    app.router.add_get("/v1/models", handle_models, name="models")
    app.router.add_post("/v1/chat/completions", handle, name="chat")
    app.router.add_post("/v1/responses", handle, name="responses")
    app.router.add_post(
        "/v1/projects/{project}/locations/{location}/publishers/google/models/{model}:generateContent",
        handle,
        name="vertex",
    )
    app.router.add_post("/mcp", handle, name="mcp")
    app.router.add_post("/text/v1/chat/completions", handle, name="text_chat")
    app.router.add_post("/text/v1/responses", handle, name="text_responses")
    app.router.add_post("/text/v1beta/models/{model}:streamGenerateContent", handle, name="text_gemini")
    app.router.add_post("/raw/v1/chat/completions", handle, name="raw_chat")
    app.router.add_post("/raw/v1/responses", handle, name="raw_responses")
    app.router.add_post("/raw/v1beta/models/{model}:streamGenerateContent", handle, name="raw_gemini")
    return app


def main(argv=None):
    cfg = AgmConfig.from_env()
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--worker", action="append", help="executable worker slot path (defaults to AGM_STATE_DIR)")
    parser.add_argument("--host", default=cfg.gateway_host, help="loopback bind address (127.0.0.1 or ::1)")
    parser.add_argument("--port", type=int, default=cfg.gateway_port)
    parser.add_argument("--timeout-sec", type=int, default=cfg.timeout_sec)
    parser.add_argument(
        "--function-tools",
        action="store_true",
        help="allow validated function requests for client approval, never execute locally",
    )
    parser.add_argument(
        "--allow-prompt-ref",
        type=Path,
        default=cfg.prompt_ref_dir,
        help="opt-in private 0700 directory for /raw/ GW_PROMPT_REF sidecar payloads",
    )
    options = parser.parse_args(argv)
    try:
        check(is_loopback_host(options.host))
        check(0 <= options.port <= 65535)
        workers = options.worker or cfg.worker_paths()
        token = resolve_gateway_token(pop=True)
        server = application(
            workers,
            token,
            options.timeout_sec,
            function_tools=options.function_tools,
            prompt_ref_dir=options.allow_prompt_ref,
        )
    except (ValueError, ConfigError, b.BridgeError):
        sys.exit(b.INVALID_REQUEST)

    def report_address(message):
        print(next(part for part in message.split() if part.startswith("http://")), flush=True)

    web.run_app(
        server,
        host=options.host,
        port=options.port,
        access_log=None,
        print=report_address,
        handler_cancellation=True,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
