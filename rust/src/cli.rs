//! CLI entrypoints: `gwm gateway` and `gwm ask`.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};

use crate::gateway::{serve, GatewayConfig};
use crate::protocol::{
    validate_worker_request, GwError, CANCELLED, INVALID_REQUEST, LIMIT, MAX_TIMEOUT, MAX_WORKERS,
    PROMPT_BYTES,
};
use crate::routing::route_model;
use crate::slots::{default_pace_file, run_worker_call, SlotPool};

#[derive(Parser, Debug)]
#[command(
    name = "gwm",
    version,
    about = "High-performance Rust loopback gateway and CLI dispatcher for gemini-web-mcp"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Run the async loopback HTTP/SSE gateway
    Gateway {
        /// Trusted executable worker launcher (repeatable, 1..=12 distinct slots; falls back to GWM_STATE_DIR/GWM_SLOTS)
        #[arg(long = "worker")]
        workers: Vec<PathBuf>,

        /// Loopback bind address (default: GWM_GATEWAY_HOST or 127.0.0.1; accepts localhost)
        #[arg(long)]
        host: Option<String>,

        /// Loopback TCP port (0 for ephemeral; default: GWM_GATEWAY_PORT or 8765)
        #[arg(long)]
        port: Option<u16>,

        /// Maximum per-request timeout in seconds (1..=7200; default: GWM_TIMEOUT_SEC or 600)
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
    },

    /// Zero-overhead one-shot CLI dispatcher (reads UTF-8 prompt from stdin, writes JSON envelope to stdout)
    Ask {
        /// Trusted executable worker launcher (repeatable, 1..=12 distinct slots; falls back to GWM_STATE_DIR/GWM_SLOTS)
        #[arg(long = "worker")]
        workers: Vec<PathBuf>,

        /// Target model name (base or -task / -chat / -chat-high / -chat-med / -chat-low)
        #[arg(long)]
        model: String,

        /// Thinking effort: low, medium, high, or default
        #[arg(long)]
        effort: Option<String>,

        /// Execution mode: chat, task, or auto (inferred from -task suffix when omitted; otherwise defaults to chat)
        #[arg(long)]
        mode: Option<String>,

        /// Timeout in seconds (1..=7200)
        #[arg(long = "timeout-sec", default_value_t = 600)]
        timeout_sec: u64,

        /// Request strict JSON object validation + retry in worker
        #[arg(long = "expect-json", alias = "expect-json-object")]
        expect_json: bool,
    },
}

/// Resolve worker launcher paths from CLI flags or fallback to `GWM_STATE_DIR` / `GWM_SLOTS`.
pub fn resolve_workers_from_env(workers: Vec<PathBuf>) -> Result<Vec<PathBuf>, GwError> {
    if !workers.is_empty() {
        return Ok(workers);
    }
    let state_dir = if let Some(raw) = std::env::var_os("GWM_STATE_DIR").filter(|v| !v.is_empty())
    {
        PathBuf::from(raw)
    } else if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        PathBuf::from(xdg).join("gwm")
    } else if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        PathBuf::from(home).join(".local").join("state").join("gwm")
    } else {
        return Err(GwError::bad_request());
    };

    let slots: usize = match std::env::var("GWM_SLOTS") {
        Ok(raw) if !raw.trim().is_empty() => {
            let parsed = raw
                .trim()
                .parse::<usize>()
                .map_err(|_| GwError::bad_request())?;
            if !(1..=MAX_WORKERS).contains(&parsed) {
                return Err(GwError::bad_request());
            }
            parsed
        }
        _ => 5,
    };

    let workers_dir = state_dir.join("workers");
    let paths: Vec<PathBuf> = (1..=slots)
        .map(|i| workers_dir.join(format!("worker-{i}")))
        .collect();
    Ok(paths)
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
        _ => Ok(8765),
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
            _ => 600,
        }
    };
    if !(1..=MAX_TIMEOUT).contains(&val) {
        return Err(GwError::bad_request());
    }
    Ok(val)
}

fn resolve_prompt_ref_from_env(allow_prompt_ref: Option<PathBuf>) -> Option<PathBuf> {
    if allow_prompt_ref.is_some() {
        return allow_prompt_ref;
    }
    std::env::var_os("GWM_PROMPT_REF_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Parse CLI args synchronously and build the minimal Tokio runtime required by each subcommand:
/// - `gwm ask`: single-threaded `current_thread` runtime (zero worker-pool startup cost).
/// - `gwm gateway`: lean multi-threaded runtime (`--threads`, default 4) to avoid 32-arena RSS bloat.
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

    match cli.command {
        Commands::Gateway {
            workers,
            host,
            port,
            timeout_sec,
            allow_prompt_ref,
            dedup_window_sec,
            threads,
        } => {
            // Read token and immediately scrub it from our process env so children never inherit it.
            let token = std::env::var("GWM_GATEWAY_TOKEN")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    std::env::var("GEMINI_WEB_GATEWAY_TOKEN")
                        .ok()
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default();
            unsafe {
                std::env::remove_var("GWM_GATEWAY_TOKEN");
                std::env::remove_var("GEMINI_WEB_GATEWAY_TOKEN");
            }
            let workers = match resolve_workers_from_env(workers) {
                Ok(w) => w,
                Err(err) => {
                    eprintln!("{}", err.code);
                    return ExitCode::from(1);
                }
            };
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
            let cfg = GatewayConfig {
                workers,
                host,
                port,
                timeout_sec,
                token,
                pace_file: default_pace_file(),
                allow_prompt_ref,
                dedup_window_sec,
            };
            let n_threads = threads.clamp(1, 16);
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(n_threads)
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
        Commands::Ask {
            workers,
            model,
            effort,
            mode,
            timeout_sec,
            expect_json,
        } => {
            let workers = match resolve_workers_from_env(workers) {
                Ok(w) => w,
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
                workers,
                model,
                effort,
                mode,
                timeout_sec,
                expect_json,
            )) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("{}", err.code);
                    ExitCode::from(1)
                }
            }
        }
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

async fn run_ask(
    workers: Vec<PathBuf>,
    model: String,
    effort: Option<String>,
    mode: Option<String>,
    timeout_sec: u64,
    expect_json: bool,
) -> Result<(), GwError> {
    let pool = SlotPool::new(workers, default_pace_file())?;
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
            if model.ends_with("-task") {
                None
            } else {
                Some("chat")
            }
        }
    };

    let decision = route_model(&model, effective_mode, effort.as_deref())?;
    let worker_req = validate_worker_request(
        prompt,
        &decision.model,
        decision.effort,
        decision.mode,
        timeout_sec,
        expect_json,
    )?;

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

    let outcome = {
        let call_fut = run_worker_call(&pool, &worker_req, Duration::from_secs(timeout_sec));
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
    // Ensure any background child reaper spawned by ChildCleanupGuard completes
    // (killing & reaping the worker process group before releasing its flock lease)
    // BEFORE exiting the Tokio runtime!
    pool.drain_reapers().await;
    pool.begin_shutdown();

    let envelope = outcome?;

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
