//! Pure CPU hot-path microbenchmark for `gwm` Rust core (apples-to-apples with Python baseline).

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::time::Instant;

use serde_json::json;
use tempfile::TempDir;

use gwm::framing::{frame_messages_owned, Message};
use gwm::protocol::{parse_strict_json, sha256_hex, WorkerEnvelope};
use gwm::slots::admit_pace_with_clock;
use gwm::sse::{encode_sse_blob, render_json, WireRoute};

fn main() {
    let mut results = serde_json::Map::new();

    for (label, size_bytes, iters) in [
        ("10KB", 10 * 1024usize, 500usize),
        ("256KB", 256 * 1024usize, 200usize),
        ("1.5MiB", (1.5 * 1024.0 * 1024.0) as usize, 60usize),
    ] {
        let text_payload = format!("{}\nmulti-line-end", "x".repeat(size_bytes - 32));
        let chat_json = serde_json::to_vec(&json!({
            "model": "gemini-4-carbon",
            "messages": [
                {"role": "system", "content": "You are a helpful assistant."},
                {"role": "user", "content": text_payload}
            ]
        }))
        .unwrap();

        // 1) strict JSON decode (with duplicate-key check) + zero-copy extract + nonce framing
        let t0 = Instant::now();
        let mut sink = 0usize;
        for _ in 0..iters {
            let mut v = parse_strict_json(&chat_json).unwrap();
            let arr = match v.as_object_mut().unwrap().remove("messages").unwrap() {
                serde_json::Value::Array(a) => a,
                _ => unreachable!(),
            };
            let msgs: Vec<Message> = arr
                .into_iter()
                .map(|m| {
                    let mut obj = match m {
                        serde_json::Value::Object(o) => o,
                        _ => unreachable!(),
                    };
                    let role = match obj.remove("role").unwrap() {
                        serde_json::Value::String(s) => s,
                        _ => unreachable!(),
                    };
                    let text = match obj.remove("content").unwrap() {
                        serde_json::Value::String(s) => s,
                        _ => unreachable!(),
                    };
                    Message { role, text }
                })
                .collect();
            let framed = frame_messages_owned(msgs, false).unwrap();
            sink ^= framed.len();
        }
        let decode_frame_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        // 2) SHA-256
        let raw_bytes = text_payload.as_bytes();
        let t0 = Instant::now();
        for _ in 0..iters {
            let d = sha256_hex(raw_bytes);
            sink ^= d.len();
        }
        let sha_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        // 3) SSE chunking (512-char chunks on 64KB or 256KB response)
        let resp_len = if label == "1.5MiB" {
            256 * 1024
        } else {
            64 * 1024
        };
        let env = WorkerEnvelope {
            model: "gemini-4-carbon".into(),
            effort: "default".into(),
            response: "R".repeat(resp_len),
            reasoning: None,
            session_id: None,
        };
        let sse_iters = 100usize;
        let t0 = Instant::now();
        for _ in 0..sse_iters {
            let rendered = render_json(WireRoute::Chat, &env);
            let blob = encode_sse_blob(WireRoute::Chat, &rendered);
            sink ^= blob.len();
        }
        let sse_ms = t0.elapsed().as_secs_f64() * 1000.0 / sse_iters as f64;

        std::hint::black_box(sink);
        results.insert(
            label.to_string(),
            json!({
                "decode_and_frame_ms": (decode_frame_ms * 10000.0).round() / 10000.0,
                "sha256_ms": (sha_ms * 10000.0).round() / 10000.0,
                "sse_chunk_ms": (sse_ms * 10000.0).round() / 10000.0,
                "sse_resp_bytes": resp_len
            }),
        );
    }

    // 4) flock + GW_PACE_FILE admit microbench (1000 ops)
    let tmp = TempDir::new().unwrap();
    let pace_file = tmp.path().join("pace");
    let slot_file = tmp.path().join("slot-lock");
    fs::write(&slot_file, "x").unwrap();
    let c_slot = CString::new(slot_file.as_os_str().as_bytes()).unwrap();

    let n_ops = 1000usize;
    let fake_t = std::cell::Cell::new(1_000_000u64);
    let t0 = Instant::now();
    for _ in 0..n_ops {
        let fd = unsafe { libc::open(c_slot.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        assert!(fd >= 0);
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(rc, 0);
        let ok = admit_pace_with_clock(Some(&pace_file), None, || {
            let next = fake_t.get() + 3000;
            fake_t.set(next);
            next
        })
        .unwrap();
        assert!(ok);
        unsafe { libc::close(fd) };
    }
    let flock_pace_us = t0.elapsed().as_secs_f64() * 1e6 / n_ops as f64;
    results.insert(
        "flock_plus_pace_admit_us".to_string(),
        json!((flock_pace_us * 100.0).round() / 100.0),
    );

    println!("{}", serde_json::to_string_pretty(&results).unwrap());
}
