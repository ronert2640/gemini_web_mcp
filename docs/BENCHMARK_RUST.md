# `gwm` Rust Performance Core — Baseline Profile, Optimizations & Differential Parity Report

This report documents the measured before-and-after benchmarks, profiling-driven optimizations, theoretical ceilings, and differential parity verification for the `gwm` Rust performance core (`gwm/rust/`) against the Python reference implementation (`scripts/gemini_web_mcp/{gateway.py,bridge.py}`).

All measurements were executed **100% offline** against identical synthetic mock workers (`< 1 ms` compiled C stub for throughput/latency; deterministic Python echo/error/cancel worker for differential parity) — zero live Chromium or remote GCP browser calls were made.

---

## 1. Test Environment & Reproduction

| Parameter | Value |
|---|---|
| OS / Kernel | Linux `6.8.0-138-generic` (x86_64) |
| CPU / Memory | 32 logical cores / 94 GiB RAM |
| Rust toolchain | `rustc 1.96.1` / `cargo 1.96.1` (`--release`, LTO thin, `opt-level = 3`, stripped) |
| Binary size | `gwm` release binary: **1.8 MiB** |
| Python baseline | Python `3.12.16` + `aiohttp` (`scripts/gemini_web_mcp/{gateway.py,bridge.py}`) |
| Synthetic fast worker floor | Compiled C stub (`cc -O2`), raw `subprocess.run` spawn floor: **0.725 ms p50** (0.880 ms p95) |
| Worker slots | 5 distinct launcher executables (`worker-1` .. `worker-5`, unique inodes) |
| Task dedup during throughput bench | Disabled on **both** gateways (`--task-dedup-sec 0` on Python; `--dedup-window-sec 0` on Rust) so every request executes the full worker path |

### Reproduction Commands (from Repository Root)

```bash
# 1. Build release binary & run all 34 Rust unit, property (proptest), and E2E tests
cargo build --manifest-path gwm/rust/Cargo.toml --release --offline
cargo test --manifest-path gwm/rust/Cargo.toml --release --offline

# 2. Run pure CPU microbenchmarks (Rust)
cargo run --manifest-path gwm/rust/Cargo.toml --release --offline --quiet --example microbench

# 3. Run side-by-side differential parity (35 checks) + fair Python vs Rust benchmark
env -u GWM_BENCH_OUT python3 gwm/rust/scripts/bench_and_parity.py
```

---

## 2. Profiling Journey (Engineering Rule #1: Measure First, Fix Real Bottlenecks)

Initial profiling of the Python baseline (`gateway.py` + `bridge.py`) and our first Rust draft uncovered three concrete systems bottlenecks that drove the final design:

1. **CLI Double-Interpreter Cold Start (`bridge.py`)**: `bridge.py` starts a Python interpreter (~60 ms), spawns a second Python child (`bridge.py --serve`, ~60 ms) for stdio MCP JSON-RPC, and only then spawns the worker (`120–167 ms p50`). Switching `gwm ask` to a single-threaded Tokio `current_thread` runtime (avoiding 32-thread pool startup) cut CLI latency from **120.3 ms → 2.71 ms (44.4× faster)** on 10 KB prompts.
2. **Multithreaded `fork()` Contention & Allocator Arena Bloat (First Rust Draft → Optimized Rust)**:
   - First Rust draft used `#[tokio::main]` (spawning 32 threads on a 32-core host → 32 glibc malloc arenas, `63.7 MiB` HWM) and `Command::pre_exec(setsid)` (which disables Linux `posix_spawn` and forces slow multi-threaded `fork()`). Under `c=5`, `10 KB` throughput was only `553 rps` (`8.24 ms p50`).
   - Replacing `pre_exec(setsid)` with direct Linux `libc::posix_spawn` + `POSIX_SPAWN_SETSID (0x80)` + `pidfd_open` (`AsyncFd` epoll wait with `WNOHANG`/`EINTR` loop) and capping the gateway Tokio runtime to 4 worker threads (`--threads 4`) jumped `10 KB c=5` throughput **5.5×** (`553 → 3,052 rps`, `p50: 8.24 ms → 1.38 ms`) and slashed peak HWM nearly in half (`63.7 MiB → 39.4 MiB`).
3. **Zero-Copy Framing & Template SSE Encoding**:
   - Moving `String` ownership out of `serde_json::Value` (`parse_openai_request` / `frame_messages_with_options`) and dropping raw HTTP request bytes immediately after strict JSON parsing cut 1.5 MiB decode+frame from `3.97 ms → 0.54 ms` (**13.7× faster than Python's 7.43 ms**).
   - Replacing per-chunk `serde_json::Value` tree construction in SSE chunking with a pre-formatted template buffer cut 256 KB SSE chunking from `0.91 ms → 0.396 ms` (**7.2× faster than Python's 2.86 ms**).

---

## 3. Before vs. After Benchmark Results

### 3.1 Pure Host CPU Hot-Path Microbenchmarks (No Subprocess Spawn)

| Operation | Payload / Size | Python Baseline | Rust `gwm` | Speedup | Notes |
|---|---|---:|---:|---:|---|
| Strict JSON decode (dup-key check) + multi-turn framing | 10 KB | `0.0435 ms` | `0.0049 ms` | **8.9×** | Zero-copy move + 16-hex nonce framing |
| Strict JSON decode (dup-key check) + multi-turn framing | 256 KB | `1.2351 ms` | `0.0856 ms` | **14.4×** | Eliminates Python `object_pairs_hook` overhead |
| Strict JSON decode (dup-key check) + multi-turn framing | 1.5 MiB | `7.4254 ms` | `0.5420 ms` | **13.7×** | No JSON re-escaping of multi-turn text |
| SSE 512-char chunk encoding (`chat.completion.chunk`) | 64 KB response | `0.7488 ms` | `0.0998 ms` | **7.5×** | Template buffer, zero per-chunk `Value` maps |
| SSE 512-char chunk encoding (`chat.completion.chunk`) | 256 KB response | `2.8646 ms` | `0.3962 ms` | **7.2×** | 512 chunks formatted into single contiguous buffer |
| SHA-256 digest (`hashlib` OpenSSL vs Rust `sha2`) | 1.5 MiB | `0.9269 ms` | `0.9119 ms` | **1.02×** | Both hit native CPU SHA/AVX2 instructions (~1.7 GB/s) |
| Cooperative `flock` + `GW_PACE_FILE` `admit()` | 1,000 ops | `25.38 µs` | `20.07 µs` | **1.26×** | Dominated by Linux VFS syscalls (`open`/`fstat`/`flock`/`pwrite`/`ftruncate`/`close`) |

### 3.2 CLI Cold-Start & One-Shot Dispatch (`bridge.py` vs. `gwm ask`)

| Prompt Size | Python `bridge.py` p50 (p95 / p99) | Rust `gwm ask` p50 (p95 / p99) | Speedup (p50) |
|---|---:|---:|---:|
| **10 KB** | `120.282 ms` (`123.76` / `125.69`) | `2.707 ms` (`2.82` / `2.87`) | **44.4×** |
| **256 KB** | `123.984 ms` (`124.99` / `125.03`) | `3.840 ms` (`4.04` / `4.09`) | **32.3×** |
| **1.5 MiB** | `167.192 ms` (`170.27` / `170.57`) | `11.865 ms` (`12.16` / `12.73`) | **14.1×** |

### 3.3 Gateway Loopback HTTP/SSE Throughput, Latency & RSS Memory (5 Worker Slots, Dedup Disabled on Both)

| Workload | Python `gateway.py` RPS | Rust `gwm gateway` RPS | Throughput Gain | Python p50 / p95 / p99 (ms) | Rust p50 / p95 / p99 (ms) | p50 Speedup | Python RSS / HWM | Rust RSS / HWM |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **Idle (startup)** | — | — | — | — | — | — | `37.2 / 37.2 MiB` | `3.73 / 3.73 MiB` (**9.98× less**) |
| **10 KB JSON (`c=1`)** | `601.6` | `859.4` | **1.43×** | `1.64 / 1.71 / 1.94` | `1.14 / 1.21 / 1.41` | **1.44×** | `38.1 / 38.1 MiB` | `6.47 / 6.47 MiB` |
| **10 KB JSON (`c=5`)** | `2,519.5` | `3,051.8` | **1.21×** | `1.91 / 2.05 / 2.34` | `1.38 / 2.20 / 6.80` | **1.38×** | `38.4 / 38.4 MiB` | `9.67 / 9.67 MiB` |
| **10 KB SSE (`c=1`)** | `527.8` | `851.5` | **1.61×** | `1.88 / 1.99 / 2.09` | `1.16 / 1.20 / 1.21` | **1.62×** | `38.4 / 38.4 MiB` | `9.94 / 9.94 MiB` |
| **256 KB JSON (`c=1`)** | `258.6` | `433.9` | **1.68×** | `3.77 / 4.14 / 5.06` | `2.25 / 2.55 / 2.75` | **1.68×** | `39.8 / 39.8 MiB` | `11.91 / 11.91 MiB` |
| **256 KB JSON (`c=5`)** | `699.4` | `1,687.8` | **2.41×** | `6.93 / 7.73 / 8.25` | `2.79 / 3.44 / 3.72` | **2.49×** | `41.6 / 41.6 MiB` | `14.99 / 14.99 MiB` |
| **256 KB SSE (`c=1`)** | `249.4` | `436.2` | **1.75×** | `4.04 / 4.24 / 4.35` | `2.24 / 2.46 / 2.61` | **1.80×** | `40.1 / 41.3 MiB` | `13.87 / 13.87 MiB` |
| **1.5 MiB JSON (`c=1`)** | `59.3` | `106.9` | **1.80×** | `16.67 / 17.97 / 19.39` | `8.78 / 11.27 / 13.04` | **1.90×** | `49.0 / 54.0 MiB` | `22.57 / 22.57 MiB` |
| **1.5 MiB JSON (`c=5`)** | `133.4` | `359.2` | **2.69×** | `36.81 / 40.95 / 41.39` | `13.10 / 15.11 / 16.93` | **2.81×** | `60.1 / 61.2 MiB` | `21.76 / 39.42 MiB` |
| **1.5 MiB SSE (`c=1`)** | `61.2` | `106.3` | **1.74×** | `15.56 / 19.76 / 22.90` | `8.87 / 11.12 / 12.34` | **1.75×** | `53.2 / 61.2 MiB` | `20.72 / 39.42 MiB` |
| **1.5 MiB HTTP parse (no spawn, `c=5`)** | `255.1` | `1,472.9` | **5.77×** | `18.23 / 22.12 / 24.24` | `2.54 / 3.51 / 3.71` | **7.17×** | `77.0 / 77.0 MiB` | `33.04 / 39.42 MiB` |
| **Loopback `/healthz` (`c=16`, aiohttp client)** | N/A | `11,862.7` | — | — | `0.94 / — / 3.24` | — | — | `3.73 MiB` |

---

## 4. Honest Bottleneck Attribution & Theoretical Ceiling

A core requirement of Engineering Rule #1 is separating **host/proxy-bound work** from **external/OS-bound ceilings**:

1. **Where Rust delivers massive real gains (7×–44× speedup, ~10× idle memory drop)**:
   - **CLI one-shot startup & dispatch (`gwm ask`)**: **14.1×–44.4× faster** (eliminates double-Python interpreter boot + stdio MCP handshake).
   - **Strict JSON parsing + framing + SSE chunking on large (256 KB–1.5 MiB) prompts**: **7.2×–14.4× faster**, and **2.4×–7.2× faster** under 5-slot concurrency because Tokio distributes parsing/framing across cores with zero GIL stalls.
   - **Always-on resident memory**: **3.73 MiB vs. 37.2 MiB idle RSS (9.98× reduction)**, and **2.2×–3.3× lower active RSS** under 256 KB–1.5 MiB bursts.
   - **Deterministic resource safety**: Tracked background reapers (`SlotPool::drain_reapers`) + synchronous `killpg(SIGTERM)` → poll → `killpg(SIGKILL)` + `waitpid` fallback inside `ChildCleanupGuard::drop` and `SyncReapGuard::drop` guarantee stdin EOF delivery and full process-group reaping *before* releasing the Linux `flock` slot lease on timeout, disconnect, or `SIGINT`/`SIGTERM` shutdown.
2. **Where the OS kernel sets the floor in synthetic benchmarks**:
   - At `10 KB c=1`, the compiled C mock worker alone costs **0.725 ms** per `posix_spawn` + pipe I/O + `waitpid`, so Rust's `1.14 ms p50` is already within **0.41 ms** of the bare OS process-spawn floor (vs. **2.4×–2.8×** under `c=5` on 256 KB–1.5 MiB payloads).
   - On `flock + GW_PACE_FILE`, both Python and Rust execute 6 identical Linux VFS syscalls (~20–25 µs kernel floor).
   - On SHA-256, both Python `hashlib` (OpenSSL) and Rust `sha2` use hardware SHA/AVX2 instructions (~1.7 GB/s).
3. **Where Chromium / Gemini Web sets the production wall-clock ceiling**:
   - In live production against Gemini Web, a single inference turn takes **5,000–60,000 ms** (CDP editor injection, 24k fragment acknowledgements, model generation, and 12s tab cleanup), and `GWM_PACE_FILE` / `GW_PACE_FILE` enforces a **2,000 ms** global launch spacing (or **60,000 ms** on 429 cooldown).
   - Consequently, Rust will **not** speed up Gemini Web's model generation time. Its production value is:
     - **~10× smaller always-on memory footprint** (`3.73 MiB` daemon RSS),
     - **Zero GIL stalls** when multiple harnesses push 1.5 MiB prompts or stream SSE concurrently,
     - **Instant CLI dispatch** (`2.7 ms` vs `120 ms`), and
     - **Hardened loopback security & crash-safe process/slot cleanup** in a single `1.8 MiB` static-like binary with zero Python virtualenv dependency.

---

## 5. Verification & Differential Parity Proof

### 5.1 Rust Automated Test Suite (`cargo test --manifest-path gwm/rust/Cargo.toml --release --offline`)
- **34 / 34 tests passed in 1.74 s** (0 failures, 0 warnings):
  - **9 `proptest` property-based suites**:
    - `prop_route_model_invariant` — `(mode == "task") == (effort == "default")` and exact suffix contracts (including bare `-chat` locking `effort="high"` and rejecting `low`/`medium`/`default`/`""`) across all model/suffix/mode/effort combinations
    - `prop_single_user_verbatim_passthrough` — byte-for-byte verbatim single-user prompt preservation
    - `prop_raw_profile_strips_system_boilerplate_verbatim` — `/raw/` boilerplate stripping without escaping
    - `prop_agy_wrapper_unwraps_verbatim_even_with_nested_closing_tag` — greedy `<USER_REQUEST>` unwrapping preserving nested `</USER_REQUEST>` + trailing `<ADDITIONAL_METADATA>` / `<USER_SETTINGS_CHANGE>`
    - `prop_codex_env_blocks_stripped_on_raw_responses` — leading Codex `<environment_context>` & `<permissions instructions>` stripping on `/raw/v1/responses`
    - `prop_multi_turn_nonce_framing_is_lossless_and_injection_safe` — collision-free 16-hex nonce delimiter framing against adversarial `<<<GW_END_...>>>` payloads
    - `prop_utf16_len_and_safe_splitting` — exact JS UTF-16 length parity and surrogate-pair-safe splitting
    - `prop_malformed_prompt_refs_never_panic` — traversal/malformed `GW_PROMPT_REF:*` fuzzing
    - `prop_sse_chat_responses_gemini_roundtrip` — exact multi-byte UTF-8/emoji SSE reconstruction, monotonic `sequence_number`, and `usage: null`
  - **17 deterministic unit & security tests**: `EXECUTABLE == false` invariant, 21-model catalog (`-high` included), CLI defaults (`--dedup-window-sec 30`, optional `gwm ask --mode`), loopback/localhost validation, blank system stripping, strict duplicate-key & recursion-depth JSON rejection, token & envelope validation (`usage != null` rejected), `--allow-prompt-ref` (`O_NOFOLLOW` symlink rejection, hardlink `nlink > 1` rejection, `0700` dir `fstat` enforcement, `.prompt` suffix fallback, `0500` `unlinkat` fail-closed, SHA-256 mismatch rejection, `> 2 MiB` 413 rejection, single-use unlink), `GWM_PACE_FILE`/`GW_PACE_FILE` monotonic spacing/cooldown/stale-boot/permission (`0o644` rejected) checks, `SlotPool` mutual exclusion across concurrent tasks, `stdout > WORKER_BYTES` short-circuit (`502 GW_LIMIT` on SIGPIPE-ignoring worker), and `TaskDedupGuard` detached-spawn refcounting, per-waiter timeout, owner cancel survival, `expect_json` validation gating, and `MAX_CACHE_ENTRIES` earliest-expiring eviction.
  - **8 End-to-End process integration tests**: all HTTP routes/headers/auth/`/raw/`/prompt-ref/dedup/errors/MCP (including post-routing `X-GW-Model`/`X-GW-Mode`/`X-GW-Effort` error headers, duplicate `Host` 403, non-UTF-8 `Authorization` 401, `/mcp` `expect_json_object` & JSON-RPC `-32602`), Pi/Codex/AGY `/raw/` & `/text/` parity + `mode="task"` consumed `GW_PROMPT_REF` coalescing, both SSE and non-streaming HTTP disconnect cancellation + slot release, empirical `gwm ask --timeout-sec 1` child-process-group reap & `flock` release test, empirical `gwm gateway` `SIGTERM` child-reap test, `gwm ask --expect-json-object` CLI test, `gwm ask --model gemini-4-carbon-task` (no `--mode`) + `-chat` effort-conflict & empty-effort rejection test, and `GWM_STATE_DIR`/`GWM_SLOTS`/`--host localhost` worker discovery fallback test.

### 5.2 Side-by-Side Differential Parity (`gwm/rust/scripts/bench_and_parity.py`)
- **35 / 35 differential checks PASSED** comparing Python `gateway.py` vs. Rust `gwm gateway` against the identical synthetic worker (works both in monorepo and standalone `gwm/` checkouts):
  - **18 payload checks**: `10 KB`, `256 KB`, and `1.5 MiB` (multi-byte CJK + emoji + quotes + newlines) across Chat JSON, Chat SSE, Responses JSON, Responses SSE, Vertex JSON, and Gemini SSE (`?alt=sse` + `x-goog-api-key`) — bit-exact content, `usage: null` (no `usageMetadata`), identical SSE event structure.
  - **10 error & security parity checks**: `401 GW_UNAUTHORIZED`, `403` bad `Host`, `403` `Origin`, `400` duplicate JSON key, `400` empty `reasoning_effort`, `400` `-chat` + `low`/`medium` effort conflicts, `429 GW_BUSY` (exit 75), `502 GW_SELECTION_MISMATCH`, `502 GW_WORKER_FAILED` (zero private diagnostic leakage, exact `X-GW-Error-Tag`, plus `X-GW-Model`/`X-GW-Mode`/`X-GW-Effort` on post-routing errors).
  - **2 disconnect cancellation checks**: HTTP client disconnect triggers worker stdin EOF and immediate slot release on both Python and Rust gateways.
  - **4 Harness=MCP `/raw/` & `/text/` parity checks**: 21-model `/v1/models` + `/text/v1/models` + `/raw/v1/models` catalog parity, Pi blank `system` + `max_tokens` on both `/text/` and `/raw/`, Codex `<environment_context>` stripping on `/raw/v1/responses`, and AGY `<USER_REQUEST>` unwrapping (with nested `</USER_REQUEST>`) on `/raw/v1beta/models/...:streamGenerateContent`.
  - **1 Rust `/raw/` + `--allow-prompt-ref` 1.5 MiB check**: verifies end-to-end sidecar SHA-256 match, single-use unlink, and `X-GW-Mode`/`X-GW-Effort` response headers.
