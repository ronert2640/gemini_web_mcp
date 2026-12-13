//! CLI entrypoints: `agm gateway` and `agm ask`.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};

use crate::gateway::{serve, GatewayConfig};
use crate::protocol::{
    validate_worker_request, GwError, CANCELLED, INVALID_REQUEST, LIMIT, PROMPT_BYTES,
};
use crate::routing::route_model;
use crate::slots::{default_pace_file, run_worker_call, SlotPool};

#[derive(Parser, Debug)]
#[command(
    name = "agm",
    version,
    about = "High-performance Rust loopback gateway and CLI dispatcher for antigravity-gemini-web"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Run the async loopback HTTP/SSE gateway
    Gateway {
        /// Trusted executable worker launcher (repeatable, 1..=12 distinct slots)
        #[arg(long = "worker", required = true)]
        workers: Vec<PathBuf>,

        /// Loopback bind address (default: 127.0.0.1)
        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        /// Loopback TCP port (0 for ephemeral)
        #[arg(long, default_value_t = 8765)]
        port: u16,

        /// Maximum per-request timeout in seconds (1..=7200)
        #[arg(long = "timeout-sec", default_value_t = 600)]
        timeout_sec: u64,

        /// Opt-in directory for trusted loopback /raw/ GW_PROMPT_REF sidecar files
        #[arg(long = "allow-prompt-ref")]
        allow_prompt_ref: Option<PathBuf>,

        /// Short-window mode="task" duplicate-retry idempotency window in seconds (0 disables)
        #[arg(long = "dedup-window-sec", default_value_t = 10)]
        dedup_window_sec: u64,

        /// Tokio worker threads (default: 4; caps per-thread allocator arenas)
        #[arg(long = "threads", default_value_t = 4)]
        threads: usize,
    },

    /// Zero-overhead one-shot CLI dispatcher (reads UTF-8 prompt from stdin, writes JSON envelope to stdout)
    Ask {
        /// Trusted executable worker launcher (repeatable, 1..=12 distinct slots)
        #[arg(long = "worker", required = true)]
        workers: Vec<PathBuf>,

        /// Target model name (base or -task / -chat / -chat-high / -chat-med / -chat-low)
        #[arg(long)]
        model: String,

        /// Thinking effort: low, medium, high, or default
        #[arg(long)]
        effort: Option<String>,

        /// Execution mode: chat, task, or auto
        #[arg(long, default_value = "chat")]
        mode: String,

        /// Timeout in seconds (1..=7200)
        #[arg(long = "timeout-sec", default_value_t = 600)]
        timeout_sec: u64,

        /// Request strict JSON object validation + retry in worker
        #[arg(long = "expect-json")]
        expect_json: bool,
    },
}

/// Parse CLI args synchronously and build the minimal Tokio runtime required by each subcommand:
/// - `agm ask`: single-threaded `current_thread` runtime (zero worker-pool startup cost).
/// - `agm gateway`: lean multi-threaded runtime (`--threads`, default 4) to avoid 32-arena RSS bloat.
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
            let token = std::env::var("GEMINI_WEB_GATEWAY_TOKEN")
                .or_else(|_| std::env::var("AGM_GATEWAY_TOKEN"))
                .unwrap_or_default();
            unsafe {
                std::env::remove_var("GEMINI_WEB_GATEWAY_TOKEN");
                std::env::remove_var("AGM_GATEWAY_TOKEN");
            }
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
    mode: String,
    timeout_sec: u64,
    expect_json: bool,
) -> Result<(), GwError> {
    let pool = SlotPool::new(workers, default_pace_file())?;
    let prompt = read_stdin_bounded(PROMPT_BYTES)?;

    let effective_mode = if mode == "auto" {
        let is_auto_task = prompt.starts_with("[task]")
            && prompt[6..]
                .chars()
                .next()
                .map(|c| c.is_whitespace())
                .unwrap_or(false)
            && !prompt[6..].trim().is_empty();
        if is_auto_task { "task" } else { "chat" }
    } else {
        mode.as_str()
    };

    let decision = route_model(&model, Some(effective_mode), effort.as_deref())?;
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

    let call_fut = run_worker_call(&pool, &worker_req, Duration::from_secs(timeout_sec));
    let envelope = tokio::select! {
        res = call_fut => res?,
        _ = tokio::signal::ctrl_c() => return Err(GwError::new(502, CANCELLED)),
        _ = async {
            if let Some(ref mut s) = sigterm {
                s.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => return Err(GwError::new(502, CANCELLED)),
    };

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
