# `agm` Rust Performance Core — Baseline Profile, Optimizations & Differential Parity Report

This report documents the measured before-and-after benchmarks, profiling-driven optimizations, theoretical ceilings, and differential parity verification for the `agm` Rust performance core (`agm/rust/`) against the Python reference implementation (`scripts/gemini_web_mcp/{gateway.py,bridge.py}`).

All measurements were executed **100% offline** against identical synthetic mock workers (`< 1 ms` compiled C stub for throughput/latency; deterministic Python echo/error/cancel worker for differential parity) — zero live Chromium or remote GCP browser calls were made.

---

## 1. Test Environment & Reproduction

| Parameter | Value |
|---|---|
| OS / Kernel | Linux `6.8.0-138-generic` (x86_64) |
| CPU / Memory | 32 logical cores / 94 GiB RAM |
| Rust toolchain | `rustc 1.96.1` / `cargo 1.96.1` (`--release`, LTO thin, `opt-level = 3`, stripped) |
| Binary size | `agm` release binary: **1.8 MiB** |
| Python baseline | Python `3.12.16` + `aiohttp` (`scripts/gemini_web_mcp/{gateway.py,bridge.py}`) |
| Synthetic fast worker floor | Compiled C stub (`cc -O2`), raw `subprocess.run` spawn floor: **0.725 ms p50** (0.880 ms p95) |
| Worker slots | 5 distinct launcher executables (`worker-1` .. `worker-5`, unique inodes) |
| Task dedup during throughput bench | Disabled (`--dedup-window-sec 0`) so every request executes the full worker path |

### Reproduction Commands

```bash
# 1. Build release binary & run all 22 Rust unit, property (proptest), and E2E tests
cd agm/rust
cargo build --release --offline
cargo test --release --offline

# 2. Run pure CPU microbenchmarks (Rust)
cargo run --release --offline --quiet --example microbench

# 3. Run side-by-side differential parity (29 checks) + full Python vs Rust benchmark
python3 agm/rust/scripts/bench_and_parity.py
```

---

## 2. Profiling Journey (Engineering Rule #1: Measure First, Fix Real Bottlenecks)

Initial profiling of the Python baseline (`gateway.py` + `bridge.py`) and our first Rust draft uncovered three concrete systems bottlenecks that drove the final design:

1. **CLI Double-Interpreter Cold Start (`bridge.py`)**: `bridge.py` starts a Python interpreter (~65 ms), spawns a second Python child (`bridge.py --serve`, ~65 ms) for stdio MCP JSON-RPC, and only then spawns the worker (`123–147 ms p50`). Switching `agm ask` to a single-threaded Tokio `current_thread` runtime (avoiding 32-thread pool startup) cut CLI latency from **139.2 ms → 3.09 ms (45.1× faster)** on 10 KB prompts.
2. **Multithreaded `fork()` Contention & Allocator Arena Bloat (First Rust Draft → Optimized Rust)**:
   - First Rust draft used `#[tokio::main]` (spawning 32 threads on a 32-core host → 32 glibc malloc arenas, `63.7 MiB` HWM) and `Command::pre_exec(setsid)` (which disables Linux `posix_spawn` and forces slow multi-threaded `fork()`). Under `c=5`, `10 KB` throughput was only `553 rps` (`8.24 ms p50`).
   - Replacing `pre_exec(setsid)` with direct Linux `libc::posix_spawn` + `POSIX_SPAWN_SETSID (0x80)` + `pidfd_open` (`AsyncFd` epoll wait) and capping the gateway Tokio runtime to 4 worker threads (`--threads 4`) jumped `10 KB c=5` throughput **4.96×** (`553 → 2,747 rps`, `p50: 8.24 ms → 1.33 ms`) and slashed peak HWM nearly in half (`63.7 MiB → 34.4 MiB`).
3. **Zero-Copy Framing & Template SSE Encoding**:
   - Moving `String` ownership out of `serde_json::Value` (`parse_openai_request` / `frame_messages_owned`) and dropping raw HTTP request bytes immediately after strict JSON parsing cut 1.5 MiB decode+frame from `3.97 ms → 0.47 ms` (**13.2× faster than Python's 6.20 ms**).
   - Replacing per-chunk `serde_json::Value` tree construction in SSE chunking with a pre-formatted template buffer cut 256 KB SSE chunking from `0.91 ms → 0.345 ms` (**7.0× faster than Python's 2.41 ms**).

---

## 3. Before vs. After Benchmark Results

### 3.1 Pure Host CPU Hot-Path Microbenchmarks (No Subprocess Spawn)

| Operation | Payload / Size | Python Baseline | Rust `agm` | Speedup | Notes |
|---|---|---:|---:|---:|---|
| Strict JSON decode (dup-key check) + multi-turn framing | 10 KB | `0.0407 ms` | `0.0042 ms` | **9.7×** | Zero-copy move + nonce framing |
| Strict JSON decode (dup-key check) + multi-turn framing | 256 KB | `1.0712 ms` | `0.0739 ms` | **14.5×** | Eliminates Python `object_pairs_hook` overhead |
| Strict JSON decode (dup-key check) + multi-turn framing | 1.5 MiB | `6.1963 ms` | `0.4700 ms` | **13.2×** | No JSON re-escaping of multi-turn text |
| SSE 512-char chunk encoding (`chat.completion.chunk`) | 64 KB response | `0.6235 ms` | `0.0855 ms` | **7.3×** | Template buffer, zero per-chunk `Value` maps |
| SSE 512-char chunk encoding (`chat.completion.chunk`) | 256 KB response | `2.4081 ms` | `0.3452 ms` | **7.0×** | 512 chunks formatted into single contiguous buffer |
| SHA-256 digest (`hashlib` OpenSSL vs Rust `sha2`) | 1.5 MiB | `0.7751 ms` | `0.7770 ms` | **1.0×** | Both hit native CPU SHA/AVX2 instructions (~2.0 GB/s) |
| Cooperative `flock` + `GW_PACE_FILE` `admit()` | 1,000 ops | `21.70 µs` | `17.41 µs` | **1.25×** | Dominated by Linux VFS syscalls (`open`/`fstat`/`flock`/`pwrite`/`ftruncate`/`close`) |

### 3.2 CLI Cold-Start & One-Shot Dispatch (`bridge.py` vs. `agm ask`)

| Prompt Size | Python `bridge.py` p50 (p95 / p99) | Rust `agm ask` p50 (p95 / p99) | Speedup (p50) |
|---|---:|---:|---:|
| **10 KB** | `139.225 ms` (`142.47` / `144.77`) | `3.085 ms` (`3.25` / `3.32`) | **45.1×** |
| **256 KB** | `122.824 ms` (`123.52` / `123.63`) | `3.838 ms` (`4.02` / `4.03`) | **32.0×** |
| **1.5 MiB** | `146.628 ms` (`151.08` / `151.72`) | `10.536 ms` (`11.38` / `11.77`) | **13.9×** |

### 3.3 Gateway Loopback HTTP/SSE Throughput, Latency & RSS Memory (5 Worker Slots)

| Workload | Python `gateway.py` RPS | Rust `agm gateway` RPS | Throughput Gain | Python p50 / p95 / p99 (ms) | Rust p50 / p95 / p99 (ms) | p50 Speedup | Python RSS / HWM | Rust RSS / HWM |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **Idle (startup)** | — | — | — | — | — | — | `36.3 / 36.3 MiB` | `3.65 / 3.65 MiB` (**9.95× less**) |
| **10 KB JSON (`c=1`)** | `704.3` | `846.7` | **1.20×** | `1.40 / 1.48 / 1.73` | `1.17 / 1.21 / 1.29` | **1.20×** | `37.1 / 37.1 MiB` | `5.95 / 5.95 MiB` |
| **10 KB JSON (`c=5`)** | `1,155.4` | `2,746.9` | **2.38×** | `4.20 / 4.88 / 5.06` | `1.33 / 2.22 / 7.38` | **3.15×** | `37.6 / 37.6 MiB` | `8.64 / 8.64 MiB` |
| **10 KB SSE (`c=1`)** | `538.4` | `852.9` | **1.58×** | `1.86 / 1.96 / 2.04` | `1.14 / 1.24 / 1.35` | **1.63×** | `37.6 / 37.6 MiB` | `8.91 / 8.91 MiB` |
| **256 KB JSON (`c=1`)** | `265.9` | `409.7` | **1.54×** | `3.71 / 4.13 / 4.30` | `2.37 / 2.83 / 3.37` | **1.57×** | `39.1 / 39.1 MiB` | `11.84 / 11.84 MiB` |
| **256 KB JSON (`c=5`)** | `415.1` | `1,761.3` | **4.24×** | `11.89 / 13.29 / 14.38` | `2.69 / 3.15 / 3.40` | **4.43×** | `40.6 / 40.6 MiB` | `12.92 / 12.92 MiB` |
| **256 KB SSE (`c=1`)** | `261.3` | `408.8` | **1.56×** | `3.80 / 4.14 / 4.25` | `2.41 / 2.62 / 2.67` | **1.58×** | `40.5 / 40.6 MiB` | `12.04 / 12.11 MiB` |
| **1.5 MiB JSON (`c=1`)** | `62.9` | `104.7` | **1.66×** | `15.39 / 18.45 / 19.31` | `9.34 / 10.90 / 11.69` | **1.65×** | `52.3 / 52.8 MiB` | `23.94 / 23.94 MiB` |
| **1.5 MiB JSON (`c=5`)** | `92.9` | `324.7` | **3.49×** | `52.62 / 69.68 / 72.57` | `14.42 / 17.05 / 17.15` | **3.65×** | `65.7 / 65.7 MiB` | `26.09 / 34.43 MiB` |
| **1.5 MiB SSE (`c=1`)** | `66.9` | `109.9` | **1.64×** | `14.63 / 17.25 / 17.88` | `8.94 / 9.73 / 10.81` | **1.64×** | `52.1 / 64.4 MiB` | `28.45 / 34.43 MiB` |
| **1.5 MiB HTTP parse (no spawn, `c=5`)** | `245.0` | `1,208.4` | **4.93×** | `19.71 / 23.36 / 24.14` | `3.08 / 4.34 / 4.41` | **6.39×** | `75.3 / 75.3 MiB` | `31.03 / 34.43 MiB` |
| **Loopback `/healthz` (`c=16`, aiohttp client)** | N/A | `11,874.7` | — | — | `0.93 / — / 3.21` | — | — | `3.65 MiB` |

---

## 4. Honest Bottleneck Attribution & Theoretical Ceiling

A core requirement of Engineering Rule #1 is separating **host/proxy-bound work** from **external/OS-bound ceilings**:

1. **Where Rust delivers massive real gains (10×–45× speedup, ~10× idle memory drop)**:
   - **CLI one-shot startup & dispatch (`agm ask`)**: **13.9×–45.1× faster** (eliminates double-Python interpreter boot + stdio MCP handshake).
   - **Strict JSON parsing + framing + SSE chunking on large (256 KB–1.5 MiB) prompts**: **7×–14.5× faster**, and **3.5×–6.4× faster** under 5-slot concurrency because Tokio distributes parsing/framing across cores with zero GIL stalls (Python `gateway.py` scales only `1.37×` from `c=1` to `c=5` at 1.5 MiB due to single-threaded asyncio + GIL).
   - **Always-on resident memory**: **3.65 MiB vs. 36.3 MiB idle RSS (9.95× reduction)**, and **2.2×–4.3× lower RSS** under active 256 KB–1.5 MiB bursts.
   - **Deterministic resource safety**: Kill-on-drop `ChildCleanupGuard` guarantees stdin EOF delivery and `SIGTERM` → `SIGKILL` process-group reaping *before* releasing the Linux `flock` slot lease.
2. **Where the OS kernel sets the floor in synthetic benchmarks**:
   - At `10 KB c=1`, the compiled C mock worker alone costs **0.725 ms** per `posix_spawn` + pipe I/O + `waitpid`, so Rust's `1.165 ms p50` is already within **0.44 ms** of the bare OS process-spawn floor (leaving a theoretical ceiling of ~1.4× over Python at `c=1`, vs. **2.4×–4.2×** under `c=5` concurrency).
   - On `flock + GW_PACE_FILE`, both Python and Rust execute 6 identical Linux VFS syscalls (~17–22 µs kernel floor).
   - On SHA-256, both Python `hashlib` (OpenSSL) and Rust `sha2` use hardware SHA/AVX2 instructions (~2.0 GB/s).
3. **Where Chromium / Gemini Web sets the production wall-clock ceiling**:
   - In live production against Gemini Web, a single inference turn takes **5,000–60,000 ms** (CDP editor injection, 24k fragment acknowledgements, model generation, and 12s tab cleanup), and `GW_PACE_FILE` enforces a **2,000 ms** global launch spacing (or **60,000 ms** on 429 cooldown).
   - Consequently, Rust will **not** speed up Gemini Web's model generation time. Its production value is:
     - **~10× smaller always-on memory footprint** (`3.65 MiB` daemon RSS),
     - **Zero GIL stalls** when multiple harnesses push 1.5 MiB prompts or stream SSE concurrently,
     - **Instant CLI dispatch** (`3 ms` vs `139 ms`), and
     - **Hardened loopback security & crash-safe process/slot cleanup** in a single `1.8 MiB` static-like binary with zero Python virtualenv dependency.

---

## 5. Verification & Differential Parity Proof

### 5.1 Rust Automated Test Suite (`cargo test --release --offline`)
- **22 / 22 tests passed in 0.29 s** (0 failures, 0 warnings):
  - **7 `proptest` property-based suites**:
    - `prop_route_model_invariant` — `(mode == "task") == (effort == "default")` across all model/suffix/mode/effort combinations and conflicts
    - `prop_single_user_verbatim_passthrough` — byte-for-byte verbatim single-user prompt preservation
    - `prop_raw_profile_strips_system_boilerplate_verbatim` — `/raw/` boilerplate stripping without escaping
    - `prop_multi_turn_nonce_framing_is_lossless_and_injection_safe` — collision-free 32-hex nonce delimiter framing against adversarial `<<<GW_END_...>>>` payloads
    - `prop_utf16_len_and_safe_splitting` — exact JS UTF-16 length parity and surrogate-pair-safe splitting
    - `prop_malformed_prompt_refs_never_panic` — traversal/malformed `GW_PROMPT_REF:*` fuzzing
    - `prop_sse_chat_responses_gemini_roundtrip` — exact multi-byte UTF-8/emoji SSE reconstruction, monotonic `sequence_number`, and `usage: null`
  - **12 deterministic unit & security tests**: `EXECUTABLE == false` invariant, strict duplicate-key & recursion-depth JSON rejection, token & envelope validation (`usage != null` rejected), `--allow-prompt-ref` (`O_NOFOLLOW` symlink rejection, hardlink `nlink > 1` rejection, SHA-256 mismatch rejection, `> 2 MiB` 413 rejection, single-use unlink), `GW_PACE_FILE` monotonic spacing/cooldown/stale-boot/permission (`0o644` rejected) checks, `SlotPool` mutual exclusion across concurrent tasks, and `TaskDedupGuard` in-flight coalescing + TTL replay.
  - **3 End-to-End process integration tests**: all HTTP routes/headers/auth/`/raw/`/prompt-ref/dedup/errors/MCP, both SSE and non-streaming HTTP disconnect cancellation + slot release, and `agm ask` CLI end-to-end.

### 5.2 Side-by-Side Differential Parity (`agm/rust/scripts/bench_and_parity.py`)
- **29 / 29 differential checks PASSED** comparing Python `gateway.py` vs. Rust `agm gateway` against the identical synthetic worker:
  - **18 payload checks**: `10 KB`, `256 KB`, and `1.5 MiB` (multi-byte CJK + emoji + quotes + newlines) across Chat JSON, Chat SSE, Responses JSON, Responses SSE, Vertex JSON, and Gemini SSE (`?alt=sse` + `x-goog-api-key`) — bit-exact content, `usage: null` (no `usageMetadata`), identical SSE event structure.
  - **8 error & security parity checks**: `401 GW_UNAUTHORIZED`, `403` bad `Host`, `403` `Origin`, `400` duplicate JSON key, `400` empty `reasoning_effort`, `429 GW_BUSY` (exit 75), `502 GW_SELECTION_MISMATCH`, `502 GW_WORKER_FAILED` (zero private diagnostic leakage, exact `X-GW-Error-Tag`).
  - **2 disconnect cancellation checks**: HTTP client disconnect triggers worker stdin EOF and immediate slot release on both Python and Rust gateways.
  - **1 Rust `/raw/` + `--allow-prompt-ref` 1.5 MiB check**: verifies end-to-end sidecar SHA-256 match, single-use unlink, and `X-GW-Mode`/`X-GW-Effort` response headers.
