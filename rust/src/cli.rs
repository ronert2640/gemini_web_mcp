//! Unified single-binary Rust CLI entrypoints for `gwm`.
//!
//! Subcommands:
//! - `gwm gateway`    — async loopback HTTP/SSE gateway (OpenAI/Responses/Anthropic/Gemini/MCP)
//! - `gwm worker`     — stdin/stdout one-shot native Rust CDP worker (drop-in for `worker.mjs`)
//! - `gwm ask`        — zero-cold-start one-shot CLI (supports streaming & thoughts)
//! - `gwm mcp`        — native Rust stdio MCP server (+ durable tasks & agents)
//! - `gwm agents`     — native Rust parallel `gemini_delegate` MCP server
//! - `gwm init`       — private `0700`/`0600` workspace & token bootstrap
//! - `gwm doctor`     — preflight config, permissions, Chrome & UI probe diagnostics
//! - `gwm up/down/status` — dedicated Chrome + gateway lifecycle manager
//! - `gwm login`      — cooperative login lease + interactive Chrome sign-in
//! - `gwm connect`    — non-destructive client config generator/writer (`codex`/`claude`/`pi`/`opencode`/`agy`/`mcp`)
//! - `gwm launch`     — zero-pollution ephemeral client launcher
//! - `gwm relay`      — lightweight `flash_lite`/`haiku` Subagent relay installer
//! - `gwm remote-mcp` — opt-in stealth Tailscale-ready remote HTTP MCP + HMAC token minter

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};

use crate::cdp::{run_worker_stdio, CdpStreamEvent};
use crate::cli_ops::{
    init_workspace_options, run_connect, run_doctor, run_down, run_launch, run_login, run_relay,
    run_status, run_up,
};
use crate::config::{
    default_config_dir, default_state_dir, load_merged_env, parse_cdp_url,
    resolve_token_with_fallback, DEFAULT_CDP_URL, DEFAULT_GATEWAY_PORT, DEFAULT_SLOTS,
    DEFAULT_TIMEOUT_SEC, CDP_TIMEOUT_ENV_KEYS,
};
use crate::gateway::{serve, GatewayConfig};
use crate::mcp::run_mcp_stdio;
use crate::protocol::{
    validate_worker_request, GwError, CANCELLED, INVALID_REQUEST, LIMIT, MAX_TIMEOUT, MAX_WORKERS,
    PROMPT_BYTES,
};
use crate::remote_mcp::{
    generate_stealth_secret, mint_scoped_token, serve_remote_mcp,
    RemoteMcpConfig,
};
use crate::routing::route_model;
use crate::slots::{
    default_pace_file, default_pace_file_for_local_cdp, LocalCdpPool, SlotPool, WorkerBackend,
};

#[derive(Parser, Debug)]
#[command(
    name = "gwm",
    version,
    about = "Single-binary Rust loopback gateway, native CDP driver, MCP bridge, and multi-agent orchestrator for Gemini Web"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Run the async loopback HTTP/SSE gateway (OpenAI Chat/Responses, Anthropic Messages, Gemini/Vertex, MCP)
    Gateway {
        /// Trusted executable worker launcher (repeatable, 1..=12 distinct slots; optional if using --cdp-url)
        #[arg(long = "worker")]
        workers: Vec<PathBuf>,

        /// Native in-process Chromium CDP loopback URL (e.g. http://127.0.0.1:29229; zero Node/Python needed)
        #[arg(long = "cdp-url")]
        cdp_url: Option<String>,

        /// Cooperative slot count when running native in-process CDP (1..=12)
        #[arg(long = "slots")]
        slots: Option<usize>,

        /// Pre-warm clean blank /app tabs per slot for near-instant startup (in-process CDP only)
        #[arg(long = "warm-pool")]
        warm_pool: bool,

        /// Opt-in client-approved XML tool-call bridge (never executes tools locally)
        #[arg(long = "tool-bridge")]
        tool_bridge: bool,

        /// Loopback bind address (default: GWM_GATEWAY_HOST or 127.0.0.1; accepts localhost)
        #[arg(long)]
        host: Option<String>,

        /// Loopback TCP port (0 for ephemeral; default: GWM_GATEWAY_PORT or 8765)
        #[arg(long)]
        port: Option<u16>,

        /// Per-request timeout cap in seconds (1..=7200; default: GWM_TIMEOUT_SEC or 3600)
        #[arg(long = "timeout-sec")]
        timeout_sec: Option<u64>,

        /// Opt-in directory for trusted loopback /raw/ GW_PROMPT_REF sidecar files (default: GWM_PROMPT_REF_DIR)
        #[arg(long = "allow-prompt-ref")]
        allow_prompt_ref: Option<PathBuf>,

        /// Short-window mode="task" duplicate-retry idempotency window in seconds (0 disables)
        #[arg(long = "dedup-window-sec", default_value_t = 30)]
        dedup_window_sec: u64,

        /// Tokio worker threads (default: 4; caps per-thread allocator arenas)
        #[arg(long = "threads", default_value_t = 4)]
        threads: usize,

        /// Sliding 60s account-level RPM cap (0 disables; default: GWM_MAX_RPM or 12)
        #[arg(long = "max-rpm")]
        max_rpm: Option<usize>,

        /// Max concurrent heavy (carbon-high) reasoning slots (0 disables; default: GWM_MAX_HEAVY_SLOTS or 3)
        #[arg(long = "max-heavy-slots")]
        max_heavy_slots: Option<usize>,

        /// UTF-16 threshold above which chat prompts upload as a single .txt attachment (0 forces chunking; default: 24000)
        #[arg(long = "upload-threshold-u16")]
        upload_threshold_u16: Option<usize>,

        /// Google multi-account index for `/u/<N>/app` (0..=9; default: GWM_AUTHUSER or /app)
        #[arg(long = "authuser")]
        authuser: Option<u8>,

        /// First-signal timeout in seconds (0 disables; 1..=7200; defaults to GWM_FIRST_SIGNAL_TIMEOUT_SEC or the request budget)
        #[arg(long = "first-signal-timeout-sec")]
        first_signal_timeout_sec: Option<u64>,

        /// Stalled-progress timeout in seconds (0 disables; 1..=7200; defaults to GWM_STALLED_PROGRESS_TIMEOUT_SEC or the request budget)
        #[arg(long = "stalled-progress-timeout-sec")]
        stalled_progress_timeout_sec: Option<u64>,

        /// Max internal retries on retryable failures (0..=5; default: GWM_MAX_RETRIES or 5)
        #[arg(long = "max-retries")]
        max_retries: Option<usize>,

        /// Minimum remaining budget in seconds required before starting a retry (0..=7200; default: GWM_RETRY_MIN_REMAINING_SEC or auto)
        #[arg(long = "retry-min-remaining-sec")]
        retry_min_remaining_sec: Option<u64>,
    },

    /// One-shot stdin/stdout native Rust CDP worker (drop-in replacement for worker.mjs on local or remote VPS)
    Worker {
        /// Loopback Chrome DevTools Protocol URL (default: GWM_CDP_URL or http://127.0.0.1:29229)
        #[arg(long = "cdp-url")]
        cdp_url: Option<String>,

        /// Active window slot index (1..=12; default: GWM_SLOT / GW_SLOT / 1)
        #[arg(long)]
        slot: Option<usize>,

        /// Google multi-account index for `/u/<N>/app` (0..=9; default: GWM_AUTHUSER or /app)
        #[arg(long = "authuser")]
        authuser: Option<u8>,
    },

    /// Zero-cold-start one-shot CLI dispatcher (reads UTF-8 prompt from stdin, writes envelope or live text to stdout)
    Ask {
        /// Trusted executable worker launcher (repeatable; optional if using --cdp-url)
        #[arg(long = "worker")]
        workers: Vec<PathBuf>,

        /// Native in-process Chromium CDP URL (used when --worker is omitted and no worker-N scripts exist)
        #[arg(long = "cdp-url")]
        cdp_url: Option<String>,

        /// Target model name (base or -task / -chat / -chat-high / -chat-med / -chat-low)
        #[arg(long)]
        model: String,

        /// Thinking effort: low, medium, high, default (task), or auto (gemini-auto)
        #[arg(long)]
        effort: Option<String>,

        /// Execution mode: chat (temporary), regular (new persisted chat), task, auto, or session
        #[arg(long)]
        mode: Option<String>,

        /// Optional Gemini thread ID or /app/<id> path for mode=session
        #[arg(long = "session-id")]
        session_id: Option<String>,

        /// Timeout in seconds (1..=7200)
        #[arg(long = "timeout-sec", default_value_t = DEFAULT_TIMEOUT_SEC)]
        timeout_sec: u64,

        /// Request strict JSON object validation + retry in worker
        #[arg(long = "expect-json", alias = "expect-json-object")]
        expect_json: bool,

        /// Extract model-thoughts reasoning alongside answer
        #[arg(long = "include-thoughts")]
        include_thoughts: bool,

        /// Stream text deltas live to stdout instead of buffered JSON envelope
        #[arg(long)]
        stream: bool,

        /// Google multi-account index for `/u/<N>/app` (0..=9; default: GWM_AUTHUSER or /app)
        #[arg(long = "authuser")]
        authuser: Option<u8>,
    },

    /// Native Rust Stdio MCP server (gemini_ask + optional durable tasks + optional gemini_delegate)
    Mcp {
        /// Trusted executable worker launcher(s); falls back to native CDP if omitted
        #[arg(long = "worker")]
        workers: Vec<PathBuf>,

        /// Native in-process Chromium CDP URL
        #[arg(long = "cdp-url")]
        cdp_url: Option<String>,

        /// Cooperative slot count for native CDP (1..=12)
        #[arg(long = "slots")]
        slots: Option<usize>,

        /// Opt-in private 0700 directory for durable async tasks (gemini_task_*)
        #[arg(long = "task-dir")]
        task_dir: Option<PathBuf>,

        /// Serve only gemini_delegate with a private local inbox/outbox directory
        #[arg(long = "agent-dir")]
        agent_dir: Option<PathBuf>,

        /// Google multi-account index for `/u/<N>/app` (0..=9; default: GWM_AUTHUSER or /app)
        #[arg(long = "authuser")]
        authuser: Option<u8>,
    },

    /// Dedicated multi-agent MCP server exposing parallel `gemini_delegate` (1..=12 roles)
    Agents {
        #[arg(long = "worker")]
        workers: Vec<PathBuf>,

        #[arg(long = "cdp-url")]
        cdp_url: Option<String>,

        #[arg(long = "slots")]
        slots: Option<usize>,

        /// Private 0700 root directory holding inbox/ and outbox/ (default: GWM_STATE_DIR)
        #[arg(long = "agent-dir")]
        agent_dir: Option<PathBuf>,
    },

    /// Bootstrap private 0700 state/config dirs, 0600 gateway token, and pace file
    Init {
        #[arg(long = "state-dir")]
        state_dir: Option<PathBuf>,
        #[arg(long = "config-dir")]
        config_dir: Option<PathBuf>,
        #[arg(long)]
        slots: Option<usize>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long = "cdp-url")]
        cdp_url: Option<String>,
        #[arg(long = "proxy-url")]
        proxy_url: Option<String>,
        #[arg(long)]
        force: bool,
    },

    /// Run pre-flight configuration, permissions, Chrome binary, and CDP diagnostics
    Doctor {
        #[arg(long = "state-dir")]
        state_dir: Option<PathBuf>,
        #[arg(long = "config-dir")]
        config_dir: Option<PathBuf>,
        #[arg(long)]
        slots: Option<usize>,
        #[arg(long = "cdp-url")]
        cdp_url: Option<String>,
        #[arg(long)]
        offline: bool,
        /// Probe live Gemini Web UI selectors & available models on the authenticated account
        #[arg(long = "probe-ui")]
        probe_ui: bool,
        #[arg(long)]
        json: bool,
        /// Google multi-account index for `/u/<N>/app` (0..=9; default: GWM_AUTHUSER or /app)
        #[arg(long = "authuser")]
        authuser: Option<u8>,
    },

    /// Start dedicated loopback Chromium and `gwm gateway` daemon in one command
    Up {
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        slots: Option<usize>,
        #[arg(long = "cdp-url")]
        cdp_url: Option<String>,
        #[arg(long = "warm-pool", default_value_t = true)]
        warm_pool: bool,
        #[arg(long = "tool-bridge")]
        tool_bridge: bool,
        /// Launch Chromium under xvfb-run when DISPLAY is unset (Linux headless servers)
        #[arg(long)]
        headless: bool,
    },

    /// Stop managed `gwm gateway` and dedicated Chromium daemons
    Down,

    /// Show live daemon, CDP, and login-lease status
    Status,

    /// Acquire cooperative login lease and sign in interactively (desktop Chrome or 1-click `--web` link, 15-min auto-expiry, zero device codes)
    Login {
        /// Auto-expire login lease after N seconds (default 900s = 15 minutes)
        #[arg(long = "timeout-sec", default_value_t = 900)]
        timeout_sec: u64,
        /// Optional loopback Chrome CDP URL override
        #[arg(long = "cdp-url")]
        cdp_url: Option<String>,
        /// Serve a built-in one-click temporary Web Login link (auto-enabled on headless Linux)
        #[arg(long)]
        web: bool,
        /// Explicit local/LAN login address (default: public HTTPS on headless Linux)
        #[arg(long = "web-host")]
        web_host: Option<String>,
        /// Bind port for temporary Web Login link (0 = auto ephemeral port)
        #[arg(long = "web-port", default_value_t = 0)]
        web_port: u16,
        /// Force opening the login window/link even if already signed in (e.g. to switch Google accounts)
        #[arg(long)]
        force: bool,
        /// Auto-expose temporary Web Login via an ephemeral Cloudflare Quick Tunnel (auto-downloads official cloudflared, prints phone-scannable QR code, kills tunnel immediately after login)
        #[arg(long)]
        tunnel: bool,
        /// Open Google AddSession directly to add another Google account without clearing existing accounts
        #[arg(long = "add-account")]
        add_account: bool,
        /// Google multi-account index for `/u/<N>/app` (0..=9; default: GWM_AUTHUSER or /app)
        #[arg(long = "authuser")]
        authuser: Option<u8>,
    },

    /// Print or non-destructively write client config (`codex`, `claude`, `pi`, `opencode`, `agy`, `mcp`)
    Connect {
        /// agy is preview-only. Use `gwm launch agy` to start a session.
        client: String,
        #[arg(long)]
        write: bool,
        #[arg(long)]
        remove: bool,
        #[arg(long = "show-secrets")]
        show_secrets: bool,
        #[arg(long, default_value = "gemini-4-carbon-chat-high")]
        model: String,
    },

    /// Launch an isolated client session routed to the local `gwm` gateway (`claude`, `codex`, `agy`, `pi`)
    Launch {
        client: String,
        #[arg(long, default_value = "gemini-4-carbon-chat-high")]
        model: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },

    /// Install/uninstall/check lightweight `flash_lite`/`haiku` Subagent relay plugin
    Relay {
        /// Action: install | uninstall | status
        action: String,
        #[arg(long = "dir")]
        dir: Option<PathBuf>,
    },

    /// Opt-in hardened remote HTTP MCP gateway & scoped HMAC token minter (for Tailscale Funnel)
    RemoteMcp {
        #[command(subcommand)]
        sub: RemoteMcpCmd,
    },
}

#[derive(Subcommand, Debug)]
pub enum RemoteMcpCmd {
    /// Start hardened stealth remote HTTP MCP on loopback (mount behind Tailscale Funnel)
    Start {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 18088)]
        port: u16,
        #[arg(long = "cdp-url")]
        cdp_url: Option<String>,
        #[arg(long = "worker")]
        workers: Vec<PathBuf>,
        #[arg(long = "slots")]
        slots: Option<usize>,
        /// Per-request timeout cap in seconds (1..=7200; default: GWM_TIMEOUT_SEC or 3600)
        #[arg(long = "timeout-sec")]
        timeout_sec: Option<u64>,
        /// Auto-shutdown after N minutes of inactivity (0 disables)
        #[arg(long = "idle-timeout", default_value_t = 60)]
        idle_timeout_min: u64,
        #[arg(long = "allow-query-token")]
        allow_query_token: bool,
        #[arg(long = "stealth-secret")]
        stealth_secret: Option<String>,
    },
    /// Mint a stateless HMAC-SHA256 TTL-scoped `gwm1.` Bearer token
    Token {
        /// Token lifetime in seconds (1..=86400, default 1800 = 30m)
        #[arg(long = "ttl-sec", default_value_t = 1800)]
        ttl_sec: u64,
        /// Scope: full | readonly
        #[arg(long, default_value = "full")]
        scope: String,
        /// Optional client IP binding
        #[arg(long = "ip")]
        ip: Option<String>,
    },
}

fn workers_dir() -> Option<PathBuf> {
    ["GWM_STATE_DIR", "XDG_STATE_HOME", "HOME"]
        .iter()
        .any(|key| std::env::var_os(key).is_some_and(|v| !v.is_empty()))
        .then(|| default_state_dir().join("workers"))
}

fn worker_paths(dir: &std::path::Path, slots: usize) -> Vec<PathBuf> {
    (1..=slots).map(|i| dir.join(format!("worker-{i}"))).collect()
}

/// Resolve worker launcher paths from CLI flags or fallback to `GWM_STATE_DIR` / `GWM_SLOTS`.
pub fn resolve_workers_from_env(workers: Vec<PathBuf>) -> Result<Vec<PathBuf>, GwError> {
    if !workers.is_empty() {
        return Ok(workers);
    }
    let dir = workers_dir().ok_or_else(GwError::bad_request)?;
    Ok(worker_paths(&dir, resolve_slots_from_env(None)?))
}

// init creates an empty workers directory and writes a default GWM_CDP_URL.
// Only an explicit --cdp-url bypasses discovery of a deployed worker set.
fn discover_workers(slots: usize) -> Result<Vec<PathBuf>, GwError> {
    let Some(dir) = workers_dir() else {
        return Ok(Vec::new());
    };
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !dir.is_symlink() => {
            return Ok(Vec::new());
        }
        Err(_) => return Err(GwError::bad_request()),
    };
    let mut count = 0;
    for entry in entries {
        let name = entry.map_err(|_| GwError::bad_request())?.file_name();
        if name.as_encoded_bytes().starts_with(b"worker-") {
            count += 1;
        }
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    if count != slots {
        return Err(GwError::bad_request());
    }
    crate::slots::validate_workers(&worker_paths(&dir, slots))
}

fn select_workers(
    workers: Vec<PathBuf>,
    cdp_url: Option<&str>,
    slots: usize,
) -> Result<Vec<PathBuf>, GwError> {
    if !workers.is_empty() || cdp_url.is_some() {
        return Ok(workers);
    }
    discover_workers(slots).inspect_err(|_| {
        eprintln!("Invalid workers: expected worker-1..{slots} as distinct executable files. Use --cdp-url for local CDP.");
    })
}

fn require_token() -> Option<String> {
    let token = resolve_token_with_fallback(None);
    // Before starting Tokio, keep both aliases out of child environments.
    unsafe {
        std::env::remove_var("GWM_GATEWAY_TOKEN");
        std::env::remove_var("GEMINI_WEB_GATEWAY_TOKEN");
    }
    if token.is_none() {
        eprintln!("{INVALID_REQUEST}: set GWM_GATEWAY_TOKEN or run gwm init");
    }
    token
}

fn resolve_slots_from_env(slots: Option<usize>) -> Result<usize, GwError> {
    if let Some(s) = slots {
        if !(1..=MAX_WORKERS).contains(&s) {
            return Err(GwError::bad_request());
        }
        return Ok(s);
    }
    match std::env::var("GWM_SLOTS") {
        Ok(raw) if !raw.trim().is_empty() => {
            let parsed = raw
                .trim()
                .parse::<usize>()
                .map_err(|_| GwError::bad_request())?;
            if !(1..=MAX_WORKERS).contains(&parsed) {
                return Err(GwError::bad_request());
            }
            Ok(parsed)
        }
        _ => Ok(DEFAULT_SLOTS),
    }
}

fn resolve_host_from_env(host: Option<String>) -> String {
    if let Some(h) = host {
        return h;
    }
    std::env::var("GWM_GATEWAY_HOST")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

fn resolve_port_from_env(port: Option<u16>) -> Result<u16, GwError> {
    if let Some(p) = port {
        return Ok(p);
    }
    match std::env::var("GWM_GATEWAY_PORT") {
        Ok(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse::<u16>()
            .map_err(|_| GwError::bad_request()),
        _ => Ok(DEFAULT_GATEWAY_PORT),
    }
}

fn resolve_timeout_from_env(timeout_sec: Option<u64>) -> Result<u64, GwError> {
    let val = if let Some(t) = timeout_sec {
        t
    } else {
        match std::env::var("GWM_TIMEOUT_SEC") {
            Ok(raw) if !raw.trim().is_empty() => raw
                .trim()
                .parse::<u64>()
                .map_err(|_| GwError::bad_request())?,
            _ => DEFAULT_TIMEOUT_SEC,
        }
    };
    if !(1..=MAX_TIMEOUT).contains(&val) {
        return Err(GwError::bad_request());
    }
    Ok(val)
}

fn apply_bounded_env_u64(var_name: &str, opt: Option<u64>, max_val: u64) -> Result<(), ExitCode> {
    if let Some(v) = opt {
        if v > max_val {
            eprintln!("{INVALID_REQUEST}");
            return Err(ExitCode::from(1));
        }
        unsafe {
            std::env::set_var(var_name, v.to_string());
        }
    }
    Ok(())
}

fn resolve_prompt_ref_from_env(allow_prompt_ref: Option<PathBuf>) -> Option<PathBuf> {
    if allow_prompt_ref.is_some() {
        return allow_prompt_ref;
    }
    std::env::var_os("GWM_PROMPT_REF_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn resolve_cdp_url_opt(cdp_url: Option<String>) -> Option<String> {
    if let Some(u) = cdp_url {
        return Some(u);
    }
    std::env::var("GWM_CDP_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn resolve_backend(
    workers: Vec<PathBuf>,
    cdp_url: Option<String>,
    slots: Option<usize>,
    warm_pool: bool,
) -> Result<WorkerBackend, GwError> {
    let slots = resolve_slots_from_env(slots)?;
    let workers = select_workers(workers, cdp_url.as_deref(), slots)?;
    if !workers.is_empty() {
        return Ok(WorkerBackend::ExternalWorkers(SlotPool::new(
            workers,
            default_pace_file(),
        )?));
    }
    Ok(WorkerBackend::LocalCdp(LocalCdpPool::new(
        resolve_cdp_url_opt(cdp_url).unwrap_or_else(|| DEFAULT_CDP_URL.to_string()),
        slots,
        default_pace_file_for_local_cdp(),
        None,
        warm_pool,
    )?))
}

/// Parse CLI args synchronously and build the minimal Tokio runtime required by each subcommand.
pub fn run_sync() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            if e.kind() == clap::error::ErrorKind::DisplayHelp
                || e.kind() == clap::error::ErrorKind::DisplayVersion
            {
                let _ = e.print();
                return ExitCode::SUCCESS;
            }
            eprintln!("{INVALID_REQUEST}");
            return ExitCode::from(1);
        }
    };

    if matches!(&cli.command, Commands::Gateway { .. } | Commands::Ask { .. } | Commands::Mcp { .. } | Commands::Agents { .. } | Commands::RemoteMcp { sub: RemoteMcpCmd::Start { .. } }) {
        let merged = load_merged_env(None);
        for key in CDP_TIMEOUT_ENV_KEYS.iter().copied().chain([
            "GWM_TIMEOUT_SEC", "GWM_DEFAULT_MODE", "GWM_PACE_MS",
            "GWM_SLOTS", "GWM_STATE_DIR", "GWM_CDP_URL", "GWM_GATEWAY_PORT", "GWM_GATEWAY_HOST",
        ]) {
            if std::env::var_os(key).is_none() {
                if let Some(value) = merged.get(key) {
                    // The process is still single threaded, before any Tokio runtime starts.
                    unsafe { std::env::set_var(key, value); }
                }
            }
        }
    }

    match cli.command {
        Commands::Gateway {
            workers,
            cdp_url,
            slots,
            warm_pool,
            tool_bridge,
            host,
            port,
            timeout_sec,
            allow_prompt_ref,
            dedup_window_sec,
            threads,
            max_rpm,
            max_heavy_slots,
            upload_threshold_u16,
            authuser,
            first_signal_timeout_sec,
            stalled_progress_timeout_sec,
            max_retries,
            retry_min_remaining_sec,
        } => {
            if let Some(v) = max_rpm {
                unsafe {
                    std::env::set_var("GWM_MAX_RPM", v.to_string());
                }
            }
            if let Some(v) = max_heavy_slots {
                unsafe {
                    std::env::set_var("GWM_MAX_HEAVY_SLOTS", v.to_string());
                }
            }
            if let Some(v) = upload_threshold_u16 {
                unsafe {
                    std::env::set_var("GWM_UPLOAD_THRESHOLD_U16", v.to_string());
                }
            }
            if let Some(v) = authuser {
                if v > 9 {
                    eprintln!("{INVALID_REQUEST}");
                    return ExitCode::from(1);
                }
                unsafe {
                    std::env::set_var("GWM_AUTHUSER", v.to_string());
                }
            }
            if let Err(code) = apply_bounded_env_u64(
                "GWM_FIRST_SIGNAL_TIMEOUT_SEC",
                first_signal_timeout_sec,
                MAX_TIMEOUT,
            ) {
                return code;
            }
            if let Err(code) = apply_bounded_env_u64(
                "GWM_STALLED_PROGRESS_TIMEOUT_SEC",
                stalled_progress_timeout_sec,
                MAX_TIMEOUT,
            ) {
                return code;
            }
            if let Err(code) = apply_bounded_env_u64(
                "GWM_MAX_RETRIES",
                max_retries.map(|v| u64::try_from(v).unwrap_or(u64::MAX)),
                5,
            ) {
                return code;
            }
            if let Err(code) = apply_bounded_env_u64(
                "GWM_RETRY_MIN_REMAINING_SEC",
                retry_min_remaining_sec,
                MAX_TIMEOUT,
            ) {
                return code;
            }
            let Some(token) = require_token() else {
                return ExitCode::from(1);
            };

            let resolved_slots = match resolve_slots_from_env(slots) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("{}", err.code);
                    return ExitCode::from(1);
                }
            };
            let final_workers = match select_workers(workers, cdp_url.as_deref(), resolved_slots) {
                Ok(paths) => paths,
                Err(err) => {
                    eprintln!("{}", err.code);
                    return ExitCode::from(1);
                }
            };
            let final_cdp = final_workers.is_empty().then(|| {
                resolve_cdp_url_opt(cdp_url).unwrap_or_else(|| DEFAULT_CDP_URL.to_string())
            });

            let host = resolve_host_from_env(host);
            let port = match resolve_port_from_env(port) {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("{}", err.code);
                    return ExitCode::from(1);
                }
            };
            let timeout_sec = match resolve_timeout_from_env(timeout_sec) {
                Ok(t) => t,
                Err(err) => {
                    eprintln!("{}", err.code);
                    return ExitCode::from(1);
                }
            };
            let allow_prompt_ref = resolve_prompt_ref_from_env(allow_prompt_ref);
            let pace_file = if final_workers.is_empty() {
                default_pace_file_for_local_cdp()
            } else {
                default_pace_file()
            };
            let cfg = GatewayConfig {
                workers: final_workers,
                cdp_url: final_cdp,
                slots: resolved_slots,
                warm_pool,
                tool_bridge,
                host,
                port,
                timeout_sec,
                token,
                pace_file,
                allow_prompt_ref,
                dedup_window_sec,
            };
            let n_threads = threads.clamp(1, 16);
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(n_threads)
                .thread_stack_size(8 * 1024 * 1024)
                .enable_all()
                .build()
                .expect("build tokio runtime");
            match rt.block_on(serve(cfg)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("{}", err.code);
                    ExitCode::from(1)
                }
            }
        }
        Commands::Worker {
            cdp_url,
            slot,
            authuser,
        } => {
            if let Some(v) = authuser {
                if v > 9 {
                    eprintln!("{INVALID_REQUEST}");
                    return ExitCode::from(1);
                }
                unsafe {
                    std::env::set_var("GWM_AUTHUSER", v.to_string());
                }
            }
            let url = resolve_cdp_url_opt(cdp_url).unwrap_or_else(|| DEFAULT_CDP_URL.to_string());
            if parse_cdp_url(&url).is_err() {
                eprintln!("invalid_request");
                return ExitCode::from(1);
            }
            let slot_n = slot.unwrap_or_else(|| {
                std::env::var("GWM_SLOT")
                    .or_else(|_| std::env::var("GW_SLOT"))
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(1)
            });
            if !(1..=MAX_WORKERS).contains(&slot_n) {
                eprintln!("invalid_request");
                return ExitCode::from(1);
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build current_thread runtime");
            match rt.block_on(run_worker_stdio(url, slot_n)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(label) => {
                    eprintln!("{label}");
                    ExitCode::from(1)
                }
            }
        }
        Commands::Ask {
            workers,
            cdp_url,
            model,
            effort,
            mode,
            session_id,
            timeout_sec,
            expect_json,
            include_thoughts,
            stream,
            authuser,
        } => {
            if let Some(v) = authuser {
                if v > 9 {
                    eprintln!("{INVALID_REQUEST}");
                    return ExitCode::from(1);
                }
                unsafe {
                    std::env::set_var("GWM_AUTHUSER", v.to_string());
                }
            }
            let backend = match resolve_backend(workers, cdp_url, None, false) {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("{}", err.code);
                    return ExitCode::from(1);
                }
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build current_thread runtime");
            match rt.block_on(run_ask(
                backend,
                model,
                effort,
                mode,
                session_id,
                timeout_sec,
                expect_json,
                include_thoughts,
                stream,
            )) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("{}", err.code);
                    ExitCode::from(1)
                }
            }
        }
        Commands::Mcp {
            workers,
            cdp_url,
            slots,
            task_dir,
            agent_dir,
            authuser,
        } => {
            if let Some(v) = authuser {
                if v > 9 {
                    eprintln!("{INVALID_REQUEST}");
                    return ExitCode::from(1);
                }
                unsafe {
                    std::env::set_var("GWM_AUTHUSER", v.to_string());
                }
            }
            let backend = match resolve_backend(workers, cdp_url, slots, false) {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("{}", err.code);
                    return ExitCode::from(1);
                }
            };
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("build mcp runtime");
            match rt.block_on(run_mcp_stdio(backend, task_dir, agent_dir)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("{}", err.code);
                    ExitCode::from(1)
                }
            }
        }
        Commands::Agents {
            workers,
            cdp_url,
            slots,
            agent_dir,
        } => {
            let backend = match resolve_backend(workers, cdp_url, slots, false) {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("{}", err.code);
                    return ExitCode::from(1);
                }
            };
            let dir = agent_dir.unwrap_or_else(default_state_dir);
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("build agents runtime");
            match rt.block_on(run_mcp_stdio(backend, None, Some(dir))) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("{}", err.code);
                    ExitCode::from(1)
                }
            }
        }
        Commands::Init {
            state_dir,
            config_dir,
            slots,
            port,
            cdp_url,
            proxy_url,
            force,
        } => {
            match init_workspace_options(
                state_dir,
                config_dir.unwrap_or_else(default_config_dir),
                slots,
                port,
                cdp_url.as_deref(),
                proxy_url.as_deref(),
                force,
            ) {
                Ok(summary) => {
                    println!("{}", serde_json::to_string_pretty(&summary).unwrap_or_default());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{}", e.code);
                    ExitCode::from(1)
                }
            }
        }
        Commands::Doctor {
            state_dir,
            config_dir,
            slots,
            cdp_url,
            offline,
            probe_ui,
            json: as_json,
            authuser,
        } => {
            if let Some(v) = authuser {
                if v > 9 {
                    eprintln!("{INVALID_REQUEST}");
                    return ExitCode::from(1);
                }
                unsafe {
                    std::env::set_var("GWM_AUTHUSER", v.to_string());
                }
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build doctor runtime");
            let report = rt.block_on(run_doctor(
                state_dir, config_dir, slots, cdp_url, offline, probe_ui,
            ));
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
            } else if let Some(checks) = report.get("checks").and_then(|v| v.as_array()) {
                for item in checks {
                    let ok = item.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                    let skip = item
                        .get("skipped")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let tag = if skip {
                        "SKIP"
                    } else if ok {
                        "PASS"
                    } else {
                        "FAIL"
                    };
                    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let detail = item.get("detail").and_then(|v| v.as_str()).unwrap_or("");
                    println!("[{tag}] {name}: {detail}");
                }
            }
            if report.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Commands::Up {
            port,
            slots,
            cdp_url,
            warm_pool,
            tool_bridge,
            headless,
        } => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build up runtime");
            match rt.block_on(run_up(port, slots, cdp_url, warm_pool, tool_bridge, headless)) {
                Ok(out) => {
                    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{}", e.code);
                    ExitCode::from(1)
                }
            }
        }
        Commands::Down => {
            let out = run_down();
            println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            if out["status"] == "down" { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        Commands::Status => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build status runtime");
            let out = rt.block_on(run_status());
            println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            ExitCode::SUCCESS
        }
        Commands::Login {
            timeout_sec,
            cdp_url,
            web,
            web_host,
            web_port,
            force,
            tunnel,
            add_account,
            authuser,
        } => {
            if let Some(v) = authuser {
                if v > 9 {
                    eprintln!("{INVALID_REQUEST}");
                    return ExitCode::from(1);
                }
                unsafe {
                    std::env::set_var("GWM_AUTHUSER", v.to_string());
                }
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build login runtime");
            let headless_linux = cfg!(target_os = "linux")
                && std::env::var_os("DISPLAY").is_none()
                && std::env::var_os("WAYLAND_DISPLAY").is_none();
            let tunnel = tunnel || (headless_linux && web_host.is_none());
            let web_host = web_host.unwrap_or_else(|| "127.0.0.1".into());
            match rt.block_on(run_login(
                timeout_sec,
                cdp_url,
                web,
                web_host,
                web_port,
                force,
                tunnel,
                add_account,
            )) {
                Ok(out) => {
                    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                    if out
                        .get("authenticated")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                    {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::from(1)
                    }
                }
                Err(e) => {
                    eprintln!("{}", e.code);
                    ExitCode::from(1)
                }
            }
        }
        Commands::Connect {
            client,
            write,
            remove,
            show_secrets,
            model,
        } => match run_connect(&client, write, remove, show_secrets, &model) {
            Ok(out) => {
                println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{}", e.code);
                ExitCode::from(1)
            }
        },
        Commands::Launch {
            client,
            model,
            extra_args,
        } => match run_launch(&client, &model, &extra_args) {
            Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
            Err(e) => {
                eprintln!("{}", e.code);
                ExitCode::from(1)
            }
        },
        Commands::Relay { action, dir } => match run_relay(&action, dir) {
            Ok(out) => {
                println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{}", e.code);
                ExitCode::from(1)
            }
        },
        Commands::RemoteMcp { sub } => match sub {
            RemoteMcpCmd::Start {
                host,
                port,
                cdp_url,
                workers,
                slots,
                timeout_sec,
                idle_timeout_min,
                allow_query_token,
                stealth_secret,
            } => {
                let Some(master_secret) = require_token() else {
                    return ExitCode::from(1);
                };
                let backend = match resolve_backend(workers, cdp_url, slots, false) {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("{}", e.code);
                        return ExitCode::from(1);
                    }
                };
                let max_timeout_sec = match resolve_timeout_from_env(timeout_sec) {
                    Ok(timeout) => timeout,
                    Err(e) => {
                        eprintln!("{}", e.code);
                        return ExitCode::from(1);
                    }
                };
                let cfg = RemoteMcpConfig {
                    host,
                    port,
                    stealth_secret: stealth_secret.unwrap_or_else(generate_stealth_secret),
                    master_secret,
                    idle_timeout_min,
                    allow_query_token,
                    max_timeout_sec,
                };
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("build remote-mcp runtime");
                match rt.block_on(serve_remote_mcp(backend, cfg)) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(e) => {
                        eprintln!("{}", e.code);
                        ExitCode::from(1)
                    }
                }
            }
            RemoteMcpCmd::Token { ttl_sec, scope, ip } => {
                let Some(master) = require_token() else {
                    return ExitCode::from(1);
                };
                match mint_scoped_token(&master, ttl_sec, &scope, ip) {
                    Ok((tok, claims)) => {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "token": tok,
                                "jti": claims.jti,
                                "exp": claims.exp,
                                "scope": claims.scope,
                                "ip": claims.ip,
                            }))
                            .unwrap_or_default()
                        );
                        ExitCode::SUCCESS
                    }
                    Err(e) => {
                        eprintln!("{}", e.code);
                        ExitCode::from(1)
                    }
                }
            }
        },
    }
}

fn read_stdin_bounded(limit: usize) -> Result<String, GwError> {
    let mut stdin = std::io::stdin().lock();
    let mut buf = Vec::with_capacity(16384);
    (&mut stdin)
        .take((limit + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|_| GwError::bad_request())?;
    if buf.len() > limit {
        return Err(GwError::new(413, LIMIT));
    }
    String::from_utf8(buf).map_err(|_| GwError::bad_request())
}

#[allow(clippy::too_many_arguments)]
async fn run_ask(
    backend: WorkerBackend,
    model: String,
    effort: Option<String>,
    mode: Option<String>,
    session_id: Option<String>,
    timeout_sec: u64,
    expect_json: bool,
    include_thoughts: bool,
    stream: bool,
) -> Result<(), GwError> {
    let prompt = read_stdin_bounded(PROMPT_BYTES)?;

    let effective_mode: Option<&str> = match mode.as_deref() {
        Some("auto") => {
            let is_auto_task = prompt.starts_with("[task]")
                && prompt[6..]
                    .chars()
                    .next()
                    .map(|c| c.is_whitespace())
                    .unwrap_or(false)
                && !prompt[6..].trim().is_empty();
            Some(if is_auto_task { "task" } else { "chat" })
        }
        Some(m) => Some(m),
        None => {
            if session_id.is_some() {
                Some("session")
            } else if model.ends_with("-task") || model.ends_with("-regular") {
                None
            } else {
                Some("chat")
            }
        }
    };

    let decision = route_model(&model, effective_mode, effort.as_deref())?;
    let mut worker_req = validate_worker_request(
        prompt,
        &decision.model,
        decision.effort,
        decision.mode,
        timeout_sec,
        expect_json,
    )?;
    if include_thoughts {
        worker_req.include_thoughts = Some(true);
    }
    if let Some(sid) = session_id {
        worker_req.session_id = Some(crate::cdp::normalize_session_path(&sid)?);
    }
    if (decision.mode == "session") != worker_req.session_id.is_some() {
        return Err(GwError::bad_request());
    }

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

    let (tx, mut rx) = if stream {
        let (t, r) = tokio::sync::mpsc::unbounded_channel::<CdpStreamEvent>();
        (Some(t), Some(r))
    } else {
        (None, None)
    };

    let printer = rx.take().map(|mut r| {
        tokio::spawn(async move {
            let mut stdout = std::io::stdout();
            let mut emitted = false;
            while let Some(ev) = r.recv().await {
                if let CdpStreamEvent::TextDelta(d) = ev {
                    if !d.is_empty() {
                        stdout.write_all(d.as_bytes()).and_then(|_| stdout.flush()).map_err(|_| GwError::bad_request())?;
                        emitted = true;
                    }
                }
            }
            Ok::<bool, GwError>(emitted)
        })
    });

    let outcome = {
        let call_fut = backend.execute(&worker_req, Duration::from_secs(timeout_sec), tx);
        tokio::select! {
            res = call_fut => res,
            _ = tokio::signal::ctrl_c() => Err(GwError::new(502, CANCELLED)),
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => Err(GwError::new(502, CANCELLED)),
        }
    };
    let emitted = match printer {
        Some(p) => p.await.unwrap_or_else(|_| Err(GwError::bad_request())),
        None => Ok(false),
    };
    backend.drain_and_shutdown().await;

    let envelope = outcome?;
    let emitted = emitted?;
    if stream {
        let mut stdout = std::io::stdout().lock();
        if !emitted {
            stdout.write_all(envelope.response.as_bytes()).map_err(|_| GwError::bad_request())?;
        }
        stdout.write_all(b"\n").and_then(|_| stdout.flush()).map_err(|_| GwError::bad_request())?;
        return Ok(());
    }

    let mut out =
        serde_json::to_vec(&envelope.to_json_value()).map_err(|_| GwError::bad_request())?;
    out.push(b'\n');
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(&out)
        .and_then(|_| stdout.flush())
        .map_err(|_| GwError::bad_request())?;
    Ok(())
}
