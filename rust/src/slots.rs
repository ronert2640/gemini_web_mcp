//! Cooperative Linux `flock` slot pool, `GW_PACE_FILE` monotonic pacing & 429 cooldown,
//! and fast `posix_spawn` (`POSIX_SPAWN_SETSID`) worker dispatch with disconnect cancellation & kill-on-drop.

use std::collections::{HashSet, VecDeque};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::sync::{mpsc, Mutex, Notify, Semaphore};

use crate::cdp::{
    configured_timeout_override_sec, default_upload_threshold_u16, emit_diag, execute_cdp_request_with_budget, probe_cdp_version,
    CdpRunOptions, CdpStreamEvent, RateLimitHook, WarmTabPool,
};
use crate::config::{
    default_login_lease_path, default_runtime_lock_dir, ensure_private_dir, parse_cdp_url,
};
use crate::protocol::{
    cooldown_seconds, lookup_worker_tag, parse_strict_json, validate_envelope, GwError,
    WorkerEnvelope, WorkerRequest, BROWSER_UNAVAILABLE, BUSY, INVALID_RESPONSE, LIMIT, MAX_WORKERS,
    STDERR_BYTES, WORKER_BYTES, WORKER_FAILED,
};
use crate::selectors::load_selectors;

/// glibc `POSIX_SPAWN_SETSID` (available on Linux/glibc >= 2.26; avoids slow multi-thread `fork()`).
#[cfg(target_os = "linux")]
const POSIX_SPAWN_SETSID: libc::c_short = 0x80;

/// Validate worker launcher paths: 1..=12, absolute, regular file, executable, unique inode.
pub fn validate_workers(paths: &[PathBuf]) -> Result<Vec<PathBuf>, GwError> {
    if paths.is_empty() || paths.len() > MAX_WORKERS {
        return Err(GwError::bad_request());
    }
    let mut identities: HashSet<(u64, u64)> = HashSet::with_capacity(paths.len());
    for path in paths {
        if !path.is_absolute() {
            return Err(GwError::bad_request());
        }
        let c_path =
            CString::new(path.as_os_str().as_bytes()).map_err(|_| GwError::bad_request())?;
        if unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } != 0 {
            return Err(GwError::bad_request());
        }
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::stat(c_path.as_ptr(), &mut st) } != 0 {
            return Err(GwError::bad_request());
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(GwError::bad_request());
        }
        let identity = (st.st_dev as u64, st.st_ino as u64);
        if !identities.insert(identity) {
            return Err(GwError::bad_request());
        }
    }
    Ok(paths.to_vec())
}

/// Monotonic clock in milliseconds (matches Linux `CLOCK_MONOTONIC` / Python `time.monotonic() * 1000`).
pub fn monotonic_ms() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as u64)
        .saturating_mul(1000)
        .saturating_add((ts.tv_nsec as u64) / 1_000_000)
}

fn random_jitter_ms(max_ms: u64) -> u64 {
    if max_ms == 0 {
        return 0;
    }
    let mut bytes = [0u8; 8];
    if getrandom::getrandom(&mut bytes).is_err() {
        return 0;
    }
    u64::from_le_bytes(bytes) % (max_ms + 1)
}

fn parse_pace_record(raw: &str) -> (u64, u32, u32) {
    let mut parts = raw.split_whitespace();
    let after = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    let consec_limits = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let consec_ok = parts.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    (after, consec_limits, consec_ok)
}

/// Escalating 429 cooldown schedule: 60s -> 180s -> 600s (`/sorry/` -> 1800s).
pub fn escalated_limit_cooldown_sec(consec_limits: u32) -> u64 {
    match consec_limits {
        0 | 1 => 60,
        2 => 180,
        _ => 600,
    }
}

/// Cooperative `GW_PACE_FILE` monotonic pacing & exponential 429 cooldown admission check.
pub fn admit_pace_with_clock<F: Fn() -> u64>(
    pace_path: Option<&Path>,
    failure: Option<&str>,
    clock_ms: F,
) -> Result<bool, GwError> {
    admit_pace_jittered(pace_path, failure, 0, clock_ms)
}

/// Jittered cooperative `GW_PACE_FILE` admission & exponential circuit breaker (`60s -> 180s -> 600s`, `/sorry/` -> `1800s`).
pub fn admit_pace_jittered<F: Fn() -> u64>(
    pace_path: Option<&Path>,
    failure: Option<&str>,
    jitter_max_ms: u64,
    clock_ms: F,
) -> Result<bool, GwError> {
    let Some(path) = pace_path else {
        return Ok(true);
    };
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| GwError::bad_request())?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(GwError::bad_request());
    }

    struct FdGuard(RawFd);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.0);
            }
        }
    }
    let _guard = FdGuard(fd);

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(GwError::bad_request());
    }
    let uid = unsafe { libc::geteuid() };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG
        || st.st_uid != uid
        || (st.st_mode & 0o077) != 0
        || st.st_nlink != 1
    {
        return Err(GwError::bad_request());
    }

    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK)
            || err.raw_os_error() == Some(libc::EAGAIN)
        {
            return Ok(false);
        }
        return Err(GwError::bad_request());
    }

    let current = clock_ms();
    let mut buf = [0u8; 64];
    let n = unsafe { libc::pread(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
    let (mut after, mut consec_limits, mut consec_ok) = if n > 0 {
        let s = std::str::from_utf8(&buf[..n as usize]).unwrap_or("0").trim();
        parse_pace_record(s)
    } else {
        (0, 0, 0)
    };
    // Allow up to 1,900s (covering 1800s /sorry/ circuit breaker) before treating stamp as corrupt/clock-jump.
    if after > current.saturating_add(1_900_000) {
        after = 0;
        consec_limits = 0;
    }
    if failure.is_none() && current < after {
        return Ok(false);
    }

    let delay_ms = match failure {
        Some("GW_WEB_SORRY") => {
            consec_limits = consec_limits.saturating_add(1).max(3);
            consec_ok = 0;
            1_800_000
        }
        Some("GW_WEB_LIMIT") => {
            consec_limits = consec_limits.saturating_add(1);
            consec_ok = 0;
            escalated_limit_cooldown_sec(consec_limits).saturating_mul(1000)
        }
        Some(tag) => {
            consec_ok = 0;
            cooldown_seconds(tag).unwrap_or(2).saturating_mul(1000)
        }
        None => std::env::var("GWM_PACE_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|ms| (2_000..=120_000).contains(ms))
            .unwrap_or(2_000)
            .saturating_add(random_jitter_ms(jitter_max_ms)),
    };
    let next_stamp = after.max(current.saturating_add(delay_ms));
    let stamp_str = if consec_limits == 0 && consec_ok == 0 {
        next_stamp.to_string()
    } else {
        format!("{next_stamp} {consec_limits} {consec_ok}")
    };
    let stamp_bytes = stamp_str.as_bytes();
    let written = unsafe {
        libc::pwrite(
            fd,
            stamp_bytes.as_ptr() as *const libc::c_void,
            stamp_bytes.len(),
            0,
        )
    };
    if written != stamp_bytes.len() as isize {
        return Err(GwError::bad_gateway(WORKER_FAILED));
    }
    if unsafe { libc::ftruncate(fd, stamp_bytes.len() as libc::off_t) } != 0 {
        return Err(GwError::bad_gateway(WORKER_FAILED));
    }
    Ok(true)
}

/// Record a successful completion in `pace_path`; after 3 consecutive successes, resets `consecutive_limits`.
pub fn record_pace_success(pace_path: Option<&Path>) {
    let Some(path) = pace_path else {
        return;
    };
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return;
    }
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        let mut buf = [0u8; 64];
        let n = unsafe { libc::pread(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
        if n > 0 {
            let s = std::str::from_utf8(&buf[..n as usize]).unwrap_or("0").trim();
            let (after, mut consec_limits, mut consec_ok) = parse_pace_record(s);
            if consec_limits > 0 {
                consec_ok = consec_ok.saturating_add(1);
                if consec_ok >= 3 {
                    consec_limits = 0;
                    consec_ok = 0;
                }
                let out = if consec_limits == 0 && consec_ok == 0 {
                    after.to_string()
                } else {
                    format!("{after} {consec_limits} {consec_ok}")
                };
                let bytes = out.as_bytes();
                let _ = unsafe {
                    libc::pwrite(fd, bytes.as_ptr() as *const libc::c_void, bytes.len(), 0)
                };
                let _ = unsafe { libc::ftruncate(fd, bytes.len() as libc::off_t) };
            }
        }
    }
    unsafe {
        libc::close(fd);
    }
}

/// Read-only check for whether global pace/cooldown is currently active.
pub fn is_pace_cooling_down<F: Fn() -> u64>(pace_path: Option<&Path>, clock_ms: F) -> bool {
    let Some(path) = pace_path else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let current = clock_ms();
    let (after, _, _) = parse_pace_record(text.trim());
    after <= current.saturating_add(1_900_000) && current < after
}

/// Returns remaining cooldown in ms when an active 429/`/sorry/` circuit breaker (`consec_limits > 0`) is in effect.
pub fn active_limit_cooldown_remaining_ms<F: Fn() -> u64>(
    pace_path: Option<&Path>,
    clock_ms: F,
) -> Option<u64> {
    let path = pace_path?;
    let text = std::fs::read_to_string(path).ok()?;
    let current = clock_ms();
    let (after, consec_limits, _) = parse_pace_record(text.trim());
    if consec_limits > 0 && after <= current.saturating_add(1_900_000) && current < after {
        Some(after - current)
    } else {
        None
    }
}

pub fn default_pace_file() -> Option<PathBuf> {
    let val = std::env::var_os("GWM_PACE_FILE")
        .or_else(|| std::env::var_os("GW_PACE_FILE"))?;
    if val.is_empty() {
        return None;
    }
    let s = val.to_string_lossy();
    if s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("none") {
        return None;
    }
    Some(PathBuf::from(val))
}

/// Default pace file for native `LocalCdpPool`: uses `GWM_PACE_FILE`/`GW_PACE_FILE` if set,
/// otherwise automatically falls back to `$GWM_STATE_DIR/pace` (unless explicitly `off`/`none`)
/// so parallel local CLI invocations always stagger by 2s and share 60s 429 cooldowns.
pub fn default_pace_file_for_local_cdp() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("GWM_PACE_FILE").or_else(|| std::env::var_os("GW_PACE_FILE")) {
        if raw.is_empty() {
            return None;
        }
        let s = raw.to_string_lossy();
        if s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("none") {
            return None;
        }
        return Some(PathBuf::from(raw));
    }
    let state_dir = crate::config::default_state_dir();
    if ensure_private_dir(&state_dir).is_ok() {
        Some(state_dir.join("pace"))
    } else {
        None
    }
}

/// Cooperative multi-slot worker pool coordinated via Linux `flock` on launcher inodes.
#[derive(Clone)]
pub struct SlotPool {
    workers: Arc<Vec<PathBuf>>,
    pace_file: Option<PathBuf>,
    busy: Arc<AtomicUsize>,
    active_reapers: Arc<AtomicUsize>,
    reaper_done: Arc<Notify>,
    shutting_down: Arc<AtomicBool>,
}

impl SlotPool {
    pub fn new(workers: Vec<PathBuf>, pace_file: Option<PathBuf>) -> Result<Self, GwError> {
        let validated = validate_workers(&workers)?;
        Ok(Self {
            workers: Arc::new(validated),
            pace_file,
            busy: Arc::new(AtomicUsize::new(0)),
            active_reapers: Arc::new(AtomicUsize::new(0)),
            reaper_done: Arc::new(Notify::new()),
            shutting_down: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    pub fn busy_count(&self) -> usize {
        self.busy.load(Ordering::Relaxed)
    }

    pub fn active_reaper_count(&self) -> usize {
        self.active_reapers.load(Ordering::SeqCst)
    }

    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    /// Wait until every in-flight background child reaper has finished killing/reaping
    /// its worker process group and releasing its `flock` slot lease.
    pub async fn drain_reapers(&self) {
        loop {
            let notified = self.reaper_done.notified();
            if self.active_reapers.load(Ordering::SeqCst) == 0 {
                break;
            }
            notified.await;
        }
    }

    /// Acquire an exclusive `flock` lease on the first available worker slot + pace admission.
    pub async fn acquire(&self) -> Result<SlotLease, GwError> {
        loop {
            for path in self.workers.iter() {
                let c_path =
                    CString::new(path.as_os_str().as_bytes()).map_err(|_| GwError::bad_request())?;
                let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
                if fd < 0 {
                    return Err(GwError::bad_gateway(WORKER_FAILED));
                }
                let locked = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0;
                if !locked {
                    unsafe {
                        libc::close(fd);
                    }
                    continue;
                }
                match admit_pace_with_clock(self.pace_file.as_deref(), None, monotonic_ms) {
                    Ok(true) => {
                        self.busy.fetch_add(1, Ordering::Relaxed);
                        return Ok(SlotLease {
                            path: path.clone(),
                            fd,
                            busy: self.busy.clone(),
                        });
                    }
                    Ok(false) => {
                        unsafe {
                            libc::close(fd);
                        }
                        break;
                    }
                    Err(e) => {
                        unsafe {
                            libc::close(fd);
                        }
                        return Err(e);
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Record a cooldown-worthy worker failure in `GW_PACE_FILE`.
    pub async fn record_failure(&self, tag: &str) {
        if cooldown_seconds(tag).is_none() || self.pace_file.is_none() {
            return;
        }
        loop {
            match admit_pace_with_clock(self.pace_file.as_deref(), Some(tag), monotonic_ms) {
                Ok(true) | Err(_) => return,
                Ok(false) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    }
}

/// Exclusive `flock` lease on a worker slot; releases lock on Drop.
pub struct SlotLease {
    pub path: PathBuf,
    fd: RawFd,
    busy: Arc<AtomicUsize>,
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        self.busy.fetch_sub(1, Ordering::Relaxed);
        unsafe {
            libc::close(self.fd);
        }
    }
}

fn move_fd_above_stdio(fd: RawFd) -> Result<RawFd, GwError> {
    if fd >= 3 {
        return Ok(fd);
    }
    let new_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    unsafe {
        libc::close(fd);
    }
    if new_fd < 0 {
        return Err(GwError::bad_gateway(WORKER_FAILED));
    }
    Ok(new_fd)
}

fn make_pipe() -> Result<(OwnedFd, OwnedFd), GwError> {
    let mut fds = [0 as RawFd; 2];
    #[cfg(target_os = "linux")]
    {
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(GwError::bad_gateway(WORKER_FAILED));
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(GwError::bad_gateway(WORKER_FAILED));
        }
        for &fd in &fds {
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
                unsafe {
                    libc::close(fds[0]);
                    libc::close(fds[1]);
                }
                return Err(GwError::bad_gateway(WORKER_FAILED));
            }
        }
    }
    let r = move_fd_above_stdio(fds[0])?;
    let w = match move_fd_above_stdio(fds[1]) {
        Ok(fd) => fd,
        Err(e) => {
            unsafe {
                libc::close(r);
            }
            return Err(e);
        }
    };
    unsafe { Ok((OwnedFd::from_raw_fd(r), OwnedFd::from_raw_fd(w))) }
}

fn set_nonblocking(fd: RawFd) -> Result<(), GwError> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err(GwError::bad_gateway(WORKER_FAILED));
    }
    Ok(())
}

/// Spawn worker via Linux `posix_spawn` + `POSIX_SPAWN_SETSID` (uses `vfork`/`clone`
/// inside glibc with zero page-table duplication and zero multi-thread fork lock stalls!).
fn spawn_worker_posix(
    worker_path: &Path,
) -> Result<(libc::pid_t, pipe::Sender, pipe::Receiver, pipe::Receiver), GwError> {
    let (in_r, in_w) = make_pipe()?;
    let (out_r, out_w) = make_pipe()?;
    let (err_r, err_w) = make_pipe()?;

    // Parent ends must be non-blocking for Tokio Async pipe IO.
    use std::os::unix::io::AsRawFd;
    set_nonblocking(in_w.as_raw_fd())?;
    set_nonblocking(out_r.as_raw_fd())?;
    set_nonblocking(err_r.as_raw_fd())?;

    let c_path =
        CString::new(worker_path.as_os_str().as_bytes()).map_err(|_| GwError::bad_request())?;
    let argv: [*mut libc::c_char; 2] = [c_path.as_ptr() as *mut libc::c_char, std::ptr::null_mut()];

    // Build scrubbed environment (never leak GEMINI_WEB_GATEWAY_TOKEN or GWM_GATEWAY_TOKEN).
    let env_cstrings: Vec<CString> = std::env::vars_os()
        .filter(|(k, _)| k != "GEMINI_WEB_GATEWAY_TOKEN" && k != "GWM_GATEWAY_TOKEN")
        .filter_map(|(k, v)| {
            let mut bytes = Vec::with_capacity(k.len() + v.len() + 1);
            bytes.extend_from_slice(k.as_bytes());
            bytes.push(b'=');
            bytes.extend_from_slice(v.as_bytes());
            CString::new(bytes).ok()
        })
        .collect();
    let mut envp: Vec<*mut libc::c_char> = env_cstrings
        .iter()
        .map(|s| s.as_ptr() as *mut libc::c_char)
        .collect();
    envp.push(std::ptr::null_mut());

    let mut actions: libc::posix_spawn_file_actions_t = unsafe { std::mem::zeroed() };
    let mut attr: libc::posix_spawnattr_t = unsafe { std::mem::zeroed() };
    let mut pid: libc::pid_t = 0;

    let rc = unsafe {
        if libc::posix_spawn_file_actions_init(&mut actions) != 0 {
            return Err(GwError::bad_gateway(WORKER_FAILED));
        }
        if libc::posix_spawnattr_init(&mut attr) != 0 {
            libc::posix_spawn_file_actions_destroy(&mut actions);
            return Err(GwError::bad_gateway(WORKER_FAILED));
        }
        // dup2 clears FD_CLOEXEC on the target fds (0, 1, 2); all other O_CLOEXEC fds auto-close on exec.
        let mut setup_err = false;
        setup_err |= libc::posix_spawn_file_actions_adddup2(&mut actions, in_r.as_raw_fd(), 0) != 0;
        setup_err |= libc::posix_spawn_file_actions_adddup2(&mut actions, out_w.as_raw_fd(), 1) != 0;
        setup_err |= libc::posix_spawn_file_actions_adddup2(&mut actions, err_w.as_raw_fd(), 2) != 0;
        #[cfg(target_os = "linux")]
        {
            setup_err |= libc::posix_spawnattr_setflags(&mut attr, POSIX_SPAWN_SETSID) != 0;
        }
        #[cfg(not(target_os = "linux"))]
        {
            setup_err |= libc::posix_spawnattr_setflags(
                &mut attr,
                libc::POSIX_SPAWN_SETPGROUP as libc::c_short,
            ) != 0;
            setup_err |= libc::posix_spawnattr_setpgroup(&mut attr, 0) != 0;
        }
        let r = if setup_err {
            -1
        } else {
            libc::posix_spawn(
                &mut pid,
                c_path.as_ptr(),
                &actions,
                &attr,
                argv.as_ptr(),
                envp.as_ptr(),
            )
        };
        libc::posix_spawnattr_destroy(&mut attr);
        libc::posix_spawn_file_actions_destroy(&mut actions);
        r
    };

    // Close child ends in parent immediately.
    drop(in_r);
    drop(out_w);
    drop(err_w);

    if rc != 0 || pid <= 0 {
        return Err(GwError::bad_gateway(WORKER_FAILED));
    }

    let stdin = pipe::Sender::from_owned_fd(in_w).map_err(|_| GwError::bad_gateway(WORKER_FAILED))?;
    let stdout =
        pipe::Receiver::from_owned_fd(out_r).map_err(|_| GwError::bad_gateway(WORKER_FAILED))?;
    let stderr =
        pipe::Receiver::from_owned_fd(err_r).map_err(|_| GwError::bad_gateway(WORKER_FAILED))?;

    Ok((pid, stdin, stdout, stderr))
}

#[cfg(target_os = "linux")]
fn try_open_pidfd(pid: libc::pid_t) -> Option<OwnedFd> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) } as RawFd;
    if fd >= 0 {
        let _ = set_nonblocking(fd);
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    } else {
        None
    }
}

#[cfg(not(target_os = "linux"))]
fn try_open_pidfd(_pid: libc::pid_t) -> Option<OwnedFd> {
    None
}

/// Non-blocking `waitpid(WNOHANG)` retrying `EINTR`.
/// Returns `None` if child is still running, `Some(exit_code)` if reaped or already gone.
fn waitpid_nohang(pid: libc::pid_t) -> Option<Option<i32>> {
    loop {
        let mut status: libc::c_int = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if waited == pid {
            return Some(if libc::WIFEXITED(status) {
                Some(libc::WEXITSTATUS(status))
            } else {
                None
            });
        }
        if waited == 0 {
            return None;
        }
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Some(None);
    }
}

/// Blocking `waitpid(0)` retrying `EINTR`.
fn waitpid_blocking_eintr(pid: libc::pid_t) -> Option<i32> {
    loop {
        let mut status: libc::c_int = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        if waited == pid {
            return if libc::WIFEXITED(status) {
                Some(libc::WEXITSTATUS(status))
            } else {
                None
            };
        }
        if waited < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return None;
    }
}

/// Synchronous blocking fallback: `killpg(SIGTERM)` -> brief poll -> `killpg(SIGKILL)` + `waitpid`.
fn sync_reap_process_group(pid: libc::pid_t) {
    if waitpid_nohang(pid).is_some() {
        return;
    }
    unsafe {
        libc::killpg(pid, libc::SIGTERM);
    }
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(10));
        if waitpid_nohang(pid).is_some() {
            return;
        }
    }
    unsafe {
        libc::killpg(pid, libc::SIGKILL);
    }
    let _ = waitpid_blocking_eintr(pid);
}

/// Wait for `pid` to exit using Linux `pidfd` + Tokio epoll (zero thread blocking, zero SIGCHLD lock).
/// Loops with `WNOHANG` + `clear_ready()` to guard against spurious epoll readiness, and retries `EINTR`.
async fn wait_pid_async(pid: libc::pid_t, pidfd: Option<OwnedFd>) -> Option<i32> {
    #[cfg(target_os = "linux")]
    if let Some(pfd) = pidfd {
        if let Ok(async_fd) = unsafe { AsyncFd::register(pfd) } {
            loop {
                if let Some(code) = waitpid_nohang(pid) {
                    return code;
                }
                match async_fd.readable().await {
                    Ok(mut ready) => {
                        if let Some(code) = waitpid_nohang(pid) {
                            return code;
                        }
                        ready.clear_ready();
                    }
                    Err(_) => break,
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = pidfd;
    // Fallback if pidfd unavailable.
    tokio::task::spawn_blocking(move || waitpid_blocking_eintr(pid))
        .await
        .ok()
        .flatten()
}

/// Wait for `pid` to become reapable via `async_fd` within `budget`, guarding against spurious readiness.
#[cfg(target_os = "linux")]
async fn wait_pidfd_timeout(
    pid: libc::pid_t,
    async_fd: &AsyncFd<OwnedFd>,
    budget: Duration,
) -> bool {
    let fut = async {
        loop {
            if waitpid_nohang(pid).is_some() {
                return true;
            }
            match async_fd.readable().await {
                Ok(mut ready) => {
                    if waitpid_nohang(pid).is_some() {
                        return true;
                    }
                    ready.clear_ready();
                }
                Err(_) => return waitpid_nohang(pid).is_some(),
            }
        }
    };
    tokio::time::timeout(budget, fut).await.unwrap_or(false)
}

/// Inner guard held inside async reaper tasks: if the async reaper itself is aborted
/// during Tokio runtime drop, this synchronously kills & reaps the process group
/// BEFORE dropping `lease` (closing `lease.fd` and unlocking `flock`).
struct SyncReapGuard {
    pid: Option<libc::pid_t>,
    lease: Option<SlotLease>,
}

impl Drop for SyncReapGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            sync_reap_process_group(pid);
        }
        drop(self.lease.take());
    }
}

struct ReaperCounterGuard {
    active_reapers: Arc<AtomicUsize>,
    reaper_done: Arc<Notify>,
}

impl Drop for ReaperCounterGuard {
    fn drop(&mut self) {
        if self.active_reapers.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.reaper_done.notify_waiters();
        }
    }
}

/// Ensures that if the worker future is cancelled (client disconnect or timeout),
/// stdin is closed immediately (delivering EOF to the worker) and the child's
/// process group is terminated & reaped BEFORE releasing the `SlotLease`.
struct ChildCleanupGuard {
    pid: Option<libc::pid_t>,
    pidfd: Option<OwnedFd>,
    stdin: Option<pipe::Sender>,
    lease: Option<SlotLease>,
    active_reapers: Arc<AtomicUsize>,
    reaper_done: Arc<Notify>,
    shutting_down: Arc<AtomicBool>,
}

impl ChildCleanupGuard {
    fn disarm(&mut self) {
        self.pid = None;
        self.pidfd = None;
        self.stdin = None;
        self.lease = None;
    }
}

impl Drop for ChildCleanupGuard {
    fn drop(&mut self) {
        // 1. Immediately close stdin so the child receives EOF (worker.mjs treats EOF as cancel).
        drop(self.stdin.take());

        let pid = self.pid.take();
        let pidfd = self.pidfd.take();
        let lease = self.lease.take();

        if let Some(pid) = pid {
            // Fast path: already exited.
            if waitpid_nohang(pid).is_some() {
                drop(lease);
                return;
            }

            if !self.shutting_down.load(Ordering::SeqCst) {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let active_reapers = self.active_reapers.clone();
                    let reaper_done = self.reaper_done.clone();
                    active_reapers.fetch_add(1, Ordering::SeqCst);
                    handle.spawn(async move {
                        let _counter = ReaperCounterGuard {
                            active_reapers,
                            reaper_done,
                        };
                        let mut sync_guard = SyncReapGuard {
                            pid: Some(pid),
                            lease,
                        };
                        if waitpid_nohang(pid).is_some() {
                            sync_guard.pid = None;
                            return;
                        }
                        // Give child a brief window to react cleanly to stdin EOF.
                        #[cfg(target_os = "linux")]
                        if let Some(pfd) = pidfd {
                            if let Ok(async_fd) = unsafe { AsyncFd::register(pfd) } {
                                if wait_pidfd_timeout(pid, &async_fd, Duration::from_millis(200))
                                    .await
                                {
                                    sync_guard.pid = None;
                                    return;
                                }
                                unsafe {
                                    libc::killpg(pid, libc::SIGTERM);
                                }
                                if wait_pidfd_timeout(pid, &async_fd, Duration::from_millis(350))
                                    .await
                                {
                                    sync_guard.pid = None;
                                    return;
                                }
                                unsafe {
                                    libc::killpg(pid, libc::SIGKILL);
                                }
                                let _ = wait_pidfd_timeout(pid, &async_fd, Duration::from_secs(5))
                                    .await;
                                if waitpid_nohang(pid).is_some() {
                                    sync_guard.pid = None;
                                    return;
                                }
                                // Fall through to sync_guard drop if still unreaped.
                                return;
                            }
                        }
                        #[cfg(not(target_os = "linux"))]
                        let _ = pidfd;
                        // Non-pidfd async fallback: EOF grace -> SIGTERM -> SIGKILL.
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        if waitpid_nohang(pid).is_some() {
                            sync_guard.pid = None;
                            return;
                        }
                        unsafe {
                            libc::killpg(pid, libc::SIGTERM);
                        }
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        if waitpid_nohang(pid).is_some() {
                            sync_guard.pid = None;
                            return;
                        }
                        unsafe {
                            libc::killpg(pid, libc::SIGKILL);
                        }
                        let _ = tokio::task::spawn_blocking(move || waitpid_blocking_eintr(pid))
                            .await;
                        sync_guard.pid = None;
                    });
                    return;
                }
            }

            // Synchronous blocking fallback when runtime is unavailable or shutting down:
            // killpg(SIGTERM) -> poll -> killpg(SIGKILL) + waitpid BEFORE releasing flock lease.
            sync_reap_process_group(pid);
            drop(lease);
        }
    }
}

async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
    discard_overflow: bool,
) -> Result<Vec<u8>, GwError> {
    let mut data = Vec::with_capacity(limit.min(8192));
    let mut buf = [0u8; 65536];
    let mut overflow = false;
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .map_err(|_| GwError::bad_gateway(WORKER_FAILED))?;
        if n == 0 {
            break;
        }
        let room = limit.saturating_sub(data.len());
        if n > room {
            if !discard_overflow {
                return Err(GwError::new(502, LIMIT));
            }
            overflow = true;
            data.extend_from_slice(&buf[..room]);
        } else {
            data.extend_from_slice(&buf[..n]);
        }
    }
    if overflow {
        Ok(Vec::new())
    } else {
        Ok(data)
    }
}

/// Execute one worker request within an acquired slot lease and deadline.
pub async fn run_worker_call(
    pool: &SlotPool,
    req: &WorkerRequest,
    timeout: Duration,
) -> Result<WorkerEnvelope, GwError> {
    let result = tokio::time::timeout(timeout, async {
        let lease = pool.acquire().await?;
        let (pid, mut stdin, stdout, stderr) = spawn_worker_posix(&lease.path)?;
        let pidfd = try_open_pidfd(pid);

        let mut payload = serde_json::to_vec(req).map_err(|_| GwError::bad_request())?;
        payload.push(b'\n');

        let mut guard = ChildCleanupGuard {
            pid: Some(pid),
            pidfd,
            stdin: None,
            lease: Some(lease),
            active_reapers: pool.active_reapers.clone(),
            reaper_done: pool.reaper_done.clone(),
            shutting_down: pool.shutting_down.clone(),
        };

        // Write request line and read stdout/stderr concurrently to avoid pipe deadlocks
        // on 1.5 MiB prompts! Keep stdin open after writing (worker.mjs treats EOF as cancel).
        // Short-circuit immediately if stdout exceeds WORKER_BYTES (Err(502 GW_LIMIT)).
        let write_fut = async move {
            let res = async {
                stdin.write_all(&payload).await?;
                stdin.flush().await
            }
            .await;
            (stdin, res)
        };
        let stdout_fut = read_bounded(stdout, WORKER_BYTES, false);
        let stderr_fut = read_bounded(stderr, STDERR_BYTES, true);
        tokio::pin!(write_fut, stdout_fut, stderr_fut);

        let mut write_res: Option<std::io::Result<()>> = None;
        let mut stdout_res: Option<Result<Vec<u8>, GwError>> = None;
        let mut stderr_res: Option<Result<Vec<u8>, GwError>> = None;

        while write_res.is_none() || stdout_res.is_none() || stderr_res.is_none() {
            tokio::select! {
                (stdin_kept, r) = &mut write_fut, if write_res.is_none() => {
                    guard.stdin = Some(stdin_kept);
                    write_res = Some(r);
                }
                r = &mut stdout_fut, if stdout_res.is_none() => {
                    if let Err(e) = r {
                        // Drop guard on return -> closes stdin + kills/reaps worker + releases slot.
                        return Err(e);
                    }
                    stdout_res = Some(r);
                }
                r = &mut stderr_fut, if stderr_res.is_none() => {
                    stderr_res = Some(r);
                }
            }
        }
        let write_res = write_res.unwrap();
        let stdout_res = stdout_res.unwrap();
        let stderr_res = stderr_res.unwrap();

        let exit_code = wait_pid_async(pid, guard.pidfd.take()).await;

        if exit_code == Some(75) {
            // Write backoff cooldown BEFORE releasing SlotLease so concurrent waiters observe it.
            pool.record_failure(BUSY).await;
            guard.disarm();
            return Err(GwError::rate_limited(BUSY));
        }
        if exit_code != Some(0) {
            let stderr_bytes = stderr_res.unwrap_or_default();
            let stderr_text = String::from_utf8_lossy(&stderr_bytes);
            let mut matched: HashSet<&'static str> = HashSet::new();
            for line in stderr_text.lines() {
                if let Some(tag) = lookup_worker_tag(line) {
                    matched.insert(tag);
                }
            }
            let err = if matched.len() == 1 {
                let tag = *matched.iter().next().unwrap();
                pool.record_failure(tag).await;
                GwError::from_worker_tag(tag)
            } else {
                GwError::bad_gateway(WORKER_FAILED)
            };
            guard.disarm();
            return Err(err);
        }
        // Child exited cleanly; disarm guard to close stdin and release slot lease.
        guard.disarm();

        if write_res.is_err() {
            return Err(GwError::bad_gateway(WORKER_FAILED));
        }

        let stdout_bytes = stdout_res?;
        if stdout_bytes.is_empty()
            || !stdout_bytes.ends_with(b"\n")
            || stdout_bytes[..stdout_bytes.len() - 1].contains(&b'\n')
        {
            return Err(GwError::bad_gateway(INVALID_RESPONSE));
        }

        let parsed = parse_strict_json(&stdout_bytes[..stdout_bytes.len() - 1])
            .map_err(|_| GwError::bad_gateway(INVALID_RESPONSE))?;
        let env = validate_envelope(parsed, req)?;
        record_pace_success(pool.pace_file.as_deref());
        Ok(env)
    })
    .await;

    match result {
        Ok(inner) => inner,
        Err(_) => Err(GwError::timeout()),
    }
}

// =============================================================================
// In-process Native Rust CDP Cooperative Slot Pool & Unified WorkerBackend
// =============================================================================

fn open_flock_file(path: &Path, shared: bool) -> Result<Option<FlockFdGuard>, GwError> {
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| GwError::bad_request())?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(GwError::bad_gateway(BROWSER_UNAVAILABLE));
    }
    let guard = FlockFdGuard(fd);
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(guard.0, &mut st) } != 0 || (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(GwError::bad_request());
    }
    let op = if shared {
        libc::LOCK_SH | libc::LOCK_NB
    } else {
        libc::LOCK_EX | libc::LOCK_NB
    };
    if unsafe { libc::flock(guard.0, op) } != 0 {
        let err = std::io::Error::last_os_error().raw_os_error();
        if err == Some(libc::EWOULDBLOCK) || err == Some(libc::EAGAIN) {
            return Ok(None);
        }
        return Err(GwError::bad_gateway(BROWSER_UNAVAILABLE));
    }
    Ok(Some(guard))
}

pub(crate) struct FlockFdGuard(RawFd);

/// A saved conversation is an exclusive writer across slots and native worker processes.
/// Keep the lock file for the lifetime of the runtime directory; unlinking a held flock
/// would permit another process to lock a different inode for the same conversation.
pub(crate) fn lock_session(canonical_path: &str) -> Result<FlockFdGuard, GwError> {
    let dir = default_runtime_lock_dir().join("gwm-sessions");
    ensure_private_dir(&dir).map_err(|_| GwError::bad_gateway(BROWSER_UNAVAILABLE))?;
    let name = crate::protocol::sha256_hex(canonical_path.as_bytes());
    open_flock_file(&dir.join(name), false)?.ok_or_else(|| GwError::rate_limited(BUSY))
}

impl Drop for FlockFdGuard {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

pub struct CdpSlotLease {
    pub slot: usize,
    _slot_fd: FlockFdGuard,
    _global_fd: FlockFdGuard,
    busy: Arc<AtomicUsize>,
}

impl Drop for CdpSlotLease {
    fn drop(&mut self) {
        self.busy.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Default account-level sliding 60s RPM cap (`GWM_MAX_RPM`, 0 disables).
pub fn default_max_rpm() -> usize {
    std::env::var("GWM_MAX_RPM")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(12)
}

/// Default concurrent heavy (`carbon` + `high`) reasoning slot cap (`GWM_MAX_HEAVY_SLOTS`, 0 disables).
pub fn default_max_heavy_slots() -> usize {
    std::env::var("GWM_MAX_HEAVY_SLOTS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(3)
}

/// Cooperative in-process Rust CDP slot pool sharing `alpha-mcp*.lock`, jittered `GWM_PACE_FILE`,
/// `/run/gemini-console/approved` login lease, sliding RPM limiter, heavy-slot cap, short UI mutex,
/// and hardened optional `WarmTabPool`.
#[derive(Clone)]
pub struct LocalCdpPool {
    pub cdp_url: String,
    pub slots: usize,
    pub runtime_dir: PathBuf,
    pub lock_prefix: String,
    pub login_lease_path: PathBuf,
    pub pace_file: Option<PathBuf>,
    pub selectors: serde_json::Value,
    pub warm_pool: Option<WarmTabPool>,
    pub max_rpm: usize,
    pub upload_threshold_u16: usize,
    ui_op_lock: Arc<Mutex<()>>,
    rpm_window: Arc<Mutex<VecDeque<Instant>>>,
    heavy_sem: Option<Arc<Semaphore>>,
    carbon_upgrade_until_ms: Arc<std::sync::atomic::AtomicU64>,
    busy: Arc<AtomicUsize>,
    cursor: Arc<AtomicUsize>,
}

pub(crate) fn lease_active(path: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    use std::io::Read;
    let Ok(mut file) = std::fs::OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) else { return false; };
    let mut buf = [0; 256];
    let n = file.read(&mut buf).unwrap_or(0);
    let text = String::from_utf8_lossy(&buf[..n]);
    let expiry = text.split_once("expires_at=").and_then(|(_, tail)| {
        tail.split(|c: char| !c.is_ascii_digit()).next()?.parse::<u64>().ok()
    });
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_secs();
    expiry.is_none_or(|exp| now <= exp)
}

// Size once from total memory, independent of transient free memory.
#[cfg(target_os = "linux")]
fn local_slots(configured: usize, read: impl Fn(&Path) -> Option<String>) -> usize {
    let mut bytes = read(Path::new("/proc/meminfo"))
        .and_then(|text| {
            let total = text.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
            let kib = total.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?;
            kib.checked_mul(1024)
        })
        .unwrap_or(u64::MAX);

    // Parent slices can impose tighter limits than the process's own cgroup.
    let groups = read(Path::new("/proc/self/cgroup")).unwrap_or_default();
    for (controller, root, file) in [
        ("", "/sys/fs/cgroup", "memory.max"),
        ("memory", "/sys/fs/cgroup/memory", "memory.limit_in_bytes"),
    ] {
        let group = groups.lines().find_map(|line| {
            let (_, rest) = line.split_once(':')?;
            let (controllers, path) = rest.split_once(':')?;
            controllers.split(',').any(|c| c == controller).then_some(path)
        });
        let relative = group.and_then(|p| p.strip_prefix('/')).unwrap_or("");
        for dir in Path::new(relative).ancestors() {
            if dir.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
                continue;
            }
            let limit = Path::new(root).join(dir).join(file);
            if let Some(n) = read(&limit).and_then(|s| s.trim().parse::<u64>().ok()) {
                bytes = bytes.min(n);
            }
        }
    }

    // One tab per 2 GiB, allowing 256 MiB for reserved RAM on nominal 4 GiB hosts.
    let tabs = bytes.saturating_add(256 << 20) / (2 << 30);
    tabs.clamp(1, configured as u64) as usize
}

impl LocalCdpPool {
    pub fn new(
        cdp_url: String,
        slots: usize,
        pace_file: Option<PathBuf>,
        selectors_path: Option<&Path>,
        enable_warm_pool: bool,
    ) -> Result<Self, GwError> {
        Self::new_with_limits(
            cdp_url,
            slots,
            pace_file,
            selectors_path,
            enable_warm_pool,
            default_max_rpm(),
            default_max_heavy_slots(),
            default_upload_threshold_u16(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_limits(
        cdp_url: String,
        slots: usize,
        pace_file: Option<PathBuf>,
        selectors_path: Option<&Path>,
        enable_warm_pool: bool,
        max_rpm: usize,
        max_heavy_slots: usize,
        upload_threshold_u16: usize,
    ) -> Result<Self, GwError> {
        let ep = parse_cdp_url(&cdp_url)?;
        if !(1..=MAX_WORKERS).contains(&slots) {
            return Err(GwError::bad_request());
        }
        #[cfg(target_os = "linux")]
        let slots = local_slots(slots, |path| std::fs::read_to_string(path).ok());
        let runtime_dir = default_runtime_lock_dir();
        let _ = ensure_private_dir(&runtime_dir);
        let selectors = load_selectors(selectors_path)?;
        let warm_pool = if enable_warm_pool {
            Some(WarmTabPool::new(Duration::from_secs(300)))
        } else {
            None
        };
        let heavy_sem = if max_heavy_slots > 0 {
            Some(Arc::new(Semaphore::new(max_heavy_slots.min(slots))))
        } else {
            None
        };
        Ok(Self {
            cdp_url: ep.http_base,
            slots,
            runtime_dir,
            lock_prefix: "alpha-mcp".to_string(),
            login_lease_path: default_login_lease_path(),
            pace_file,
            selectors,
            warm_pool,
            max_rpm,
            upload_threshold_u16,
            ui_op_lock: Arc::new(Mutex::new(())),
            rpm_window: Arc::new(Mutex::new(VecDeque::new())),
            heavy_sem,
            carbon_upgrade_until_ms: Arc::default(),
            busy: Arc::new(AtomicUsize::new(0)),
            cursor: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn worker_count(&self) -> usize {
        self.slots
    }

    pub fn busy_count(&self) -> usize {
        self.busy.load(Ordering::Relaxed)
    }

    pub fn global_lock_path(&self) -> PathBuf {
        self.runtime_dir.join(format!("{}.lock", self.lock_prefix))
    }

    pub fn slot_lock_path(&self, slot: usize) -> PathBuf {
        self.runtime_dir
            .join(format!("{}-{slot}.lock", self.lock_prefix))
    }

    pub fn is_login_lease_active(&self) -> bool {
        lease_active(&self.login_lease_path)
    }

    async fn admit_rpm_budget(&self, deadline: Instant) -> Result<(), GwError> {
        if self.max_rpm == 0 {
            return Ok(());
        }
        loop {
            if Instant::now() >= deadline {
                return Err(GwError::rate_limited(BUSY));
            }
            let wait_for = {
                let mut q = self.rpm_window.lock().await;
                let now = Instant::now();
                while let Some(&front) = q.front() {
                    if now.duration_since(front) >= Duration::from_secs(60) {
                        q.pop_front();
                    } else {
                        break;
                    }
                }
                if q.len() < self.max_rpm {
                    q.push_back(now);
                    None
                } else {
                    let oldest = *q.front().unwrap();
                    Some(
                        Duration::from_secs(60)
                            .saturating_sub(now.duration_since(oldest))
                            .min(Duration::from_millis(250)),
                    )
                }
            };
            match wait_for {
                None => return Ok(()),
                Some(d) => tokio::time::sleep(d.max(Duration::from_millis(25))).await,
            }
        }
    }

    pub async fn acquire_slot(&self, timeout: Duration) -> Result<CdpSlotLease, GwError> {
        let _ = ensure_private_dir(&self.runtime_dir);
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(if self.is_login_lease_active() {
                    GwError::rate_limited(BUSY)
                } else {
                    GwError::timeout()
                });
            }
            if self.is_login_lease_active() {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            let rem_ms = deadline.saturating_duration_since(now).as_millis() as u64;
            if let Some(cool_rem_ms) =
                active_limit_cooldown_remaining_ms(self.pace_file.as_deref(), monotonic_ms)
            {
                if cool_rem_ms > rem_ms {
                    return Err(GwError::rate_limited(crate::protocol::WEB_LIMIT));
                }
            }
            let Some(global_fd) = open_flock_file(&self.global_lock_path(), true)? else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            let start = self.cursor.fetch_add(1, Ordering::Relaxed) % self.slots;
            let mut chosen: Option<(usize, FlockFdGuard)> = None;
            for i in 0..self.slots {
                let slot = ((start + i) % self.slots) + 1;
                if let Some(sfd) = open_flock_file(&self.slot_lock_path(slot), false)? {
                    chosen = Some((slot, sfd));
                    break;
                }
            }
            let Some((slot, slot_fd)) = chosen else {
                drop(global_fd);
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            // Add up to 1.5s of jitter on top of the configured interval (minimum 2s).
            if admit_pace_jittered(self.pace_file.as_deref(), None, 1500, monotonic_ms)? {
                if self.is_login_lease_active() {
                    drop(slot_fd);
                    drop(global_fd);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
                self.admit_rpm_budget(deadline).await?;
                self.busy.fetch_add(1, Ordering::Relaxed);
                return Ok(CdpSlotLease {
                    slot,
                    _slot_fd: slot_fd,
                    _global_fd: global_fd,
                    busy: self.busy.clone(),
                });
            }
            drop(slot_fd);
            drop(global_fd);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn record_failure(&self, tag: &str) {
        if cooldown_seconds(tag).is_none() || self.pace_file.is_none() {
            return;
        }
        for _ in 0..100 {
            match admit_pace_jittered(self.pace_file.as_deref(), Some(tag), 0, monotonic_ms) {
                Ok(true) | Err(_) => return,
                Ok(false) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    }

    fn build_rate_limit_hook(
        &self,
        slot: usize,
        recorded: Arc<AtomicBool>,
    ) -> Option<RateLimitHook> {
        let pace_file = self.pace_file.clone()?;
        Some(RateLimitHook(Arc::new(move |is_sorry: bool| {
            let tag = if is_sorry {
                "GW_WEB_SORRY"
            } else {
                "GW_WEB_LIMIT"
            };
            emit_diag(
                "rate_limit",
                serde_json::json!({
                    "slot": slot,
                    "sorry": is_sorry,
                    "tag": tag,
                }),
            );
            // Immediate synchronous atomic cooldown write (< 5ms, before waiting for tab close).
            for _ in 0..20 {
                match admit_pace_jittered(Some(&pace_file), Some(tag), 0, monotonic_ms) {
                    Ok(true) => {
                        recorded.store(true, Ordering::SeqCst);
                        break;
                    }
                    Err(_) => break,
                    Ok(false) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        })))
    }

    const UPGRADE_REQUIRED: &'static str = "GW_MODEL_UPGRADE_REQUIRED";

    fn record_model_error(&self, model: &str, err: &GwError) {
        if model == "gemini-4-carbon" && err.code == Self::UPGRADE_REQUIRED {
            self.carbon_upgrade_until_ms
                .fetch_max(monotonic_ms() + 60_000, Ordering::Relaxed);
        }
    }

    pub async fn run_call(
        &self,
        req: &WorkerRequest,
        timeout: Duration,
        stream_tx: Option<mpsc::UnboundedSender<CdpStreamEvent>>,
    ) -> Result<WorkerEnvelope, GwError> {
        let start = std::time::Instant::now();
        let carbon = req.model == "gemini-4-carbon";
        let check_upgrade = || {
            if carbon && monotonic_ms() < self.carbon_upgrade_until_ms.load(Ordering::Relaxed) {
                return Err(GwError::from_worker_tag(Self::UPGRADE_REQUIRED));
            }
            Ok(())
        };
        check_upgrade()?;
        let is_heavy = req.effort == "high"
            && (carbon || crate::framing::utf16_len(&req.prompt) > 50_000);
        let _heavy_permit = if is_heavy {
            if let Some(ref sem) = self.heavy_sem {
                match tokio::time::timeout(timeout, sem.clone().acquire_owned()).await {
                    Ok(Ok(p)) => {
                        check_upgrade()?;
                        Some(p)
                    }
                    _ => return Err(GwError::timeout()),
                }
            } else {
                None
            }
        } else {
            None
        };
        let remaining_after_heavy = timeout.saturating_sub(start.elapsed());
        if remaining_after_heavy.is_zero() {
            return Err(GwError::timeout());
        }
        let lease = self.acquire_slot(remaining_after_heavy).await?;
        check_upgrade()?;
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(GwError::timeout());
        }
        let rate_limit_recorded = Arc::new(AtomicBool::new(false));
        let mut opts =
            CdpRunOptions::default_for(self.cdp_url.clone(), lease.slot, self.selectors.clone());
        opts.upload_threshold_u16 = self.upload_threshold_u16;
        opts.pace_file = self.pace_file.clone();
        opts.ui_op_lock = Some(self.ui_op_lock.clone());
        opts.rpm_window = (self.max_rpm > 0).then(|| (self.rpm_window.clone(), self.max_rpm));
        opts.on_rate_limit = self.build_rate_limit_hook(lease.slot, rate_limit_recorded.clone());

        let res = Box::pin(execute_cdp_request_with_budget(
            req,
            &opts,
            self.warm_pool.as_ref(),
            stream_tx,
            remaining,
        ))
        .await;
        match &res {
            Ok(_) => record_pace_success(self.pace_file.as_deref()),
            Err(err) => {
                self.record_model_error(&req.model, err);
                // Skip duplicate cooldown write if on_rate_limit already wrote it for this request.
                if !rate_limit_recorded.load(Ordering::SeqCst) {
                    self.record_failure(err.code).await;
                }
            }
        }
        let slot_for_warm = lease.slot;
        let ok_to_warm = res.is_ok();
        drop(lease);

        // Hardened WarmTabPool invariant: NEVER warm after any error, during login-lease,
        // or during global cooldown; and always acquire slot lock + jittered pace first!
        if ok_to_warm {
            if let Some(ref wp) = self.warm_pool {
                if !self.is_login_lease_active()
                    && !is_pace_cooling_down(self.pace_file.as_deref(), monotonic_ms)
                {
                    let pool_c = self.clone();
                    let wp_c = wp.clone();
                    tokio::spawn(async move {
                        if pool_c.is_login_lease_active()
                            || is_pace_cooling_down(pool_c.pace_file.as_deref(), monotonic_ms)
                        {
                            return;
                        }
                        let Ok(Some(_gfd_guard)) = open_flock_file(&pool_c.global_lock_path(), true)
                        else {
                            return;
                        };
                        let Ok(Some(_sfd_guard)) =
                            open_flock_file(&pool_c.slot_lock_path(slot_for_warm), false)
                        else {
                            return;
                        };
                        let pace_ok = matches!(
                            admit_pace_jittered(
                                pool_c.pace_file.as_deref(),
                                None,
                                1500,
                                monotonic_ms
                            ),
                            Ok(true)
                        );
                        if pace_ok && !pool_c.is_login_lease_active() {
                            let warm_recorded = Arc::new(AtomicBool::new(false));
                            let mut opts_c = CdpRunOptions::default_for(
                                pool_c.cdp_url.clone(),
                                slot_for_warm,
                                pool_c.selectors.clone(),
                            );
                            opts_c.pace_file = pool_c.pace_file.clone();
                            opts_c.on_rate_limit =
                                pool_c.build_rate_limit_hook(slot_for_warm, warm_recorded);
                            wp_c.warm_slot(opts_c).await;
                        }
                    });
                }
            }
        }
        res
    }

    /// Strict GW-MCP-03 read-only health probe: `/json/version` + read-only `/proc/locks` (Linux).
    pub async fn probe_health(&self) -> serde_json::Value {
        let (cdp_reachable, browser, protocol_version, cdp_error) =
            match probe_cdp_version(&self.cdp_url, Duration::from_millis(1500)).await {
                Ok(v) => (
                    true,
                    v.get("Browser").and_then(|x| x.as_str()).map(String::from),
                    v.get("Protocol-Version")
                        .and_then(|x| x.as_str())
                        .map(String::from),
                    None,
                ),
                Err(e) => (false, None, None, Some(e.code.to_string())),
            };
        let login_lease = self.is_login_lease_active();
        let (global_locked, slot_statuses) = self.probe_locks_readonly();
        let free_slots = if login_lease || global_locked {
            0
        } else {
            slot_statuses.iter().filter(|(_, busy)| !*busy).count()
        };
        let slots_json: Vec<serde_json::Value> = slot_statuses
            .into_iter()
            .map(|(slot, busy)| serde_json::json!({"slot": slot, "busy": busy}))
            .collect();
        serde_json::json!({
            "cdpUrl": self.cdp_url,
            "cdpReachable": cdp_reachable,
            "browser": browser,
            "protocolVersion": protocol_version,
            "cdpError": cdp_error,
            "loginLeaseActive": login_lease,
            "globalExclusiveLocked": global_locked,
            "totalSlots": self.slots,
            "freeSlots": free_slots,
            "busySlots": self.slots.saturating_sub(free_slots),
            "slots": slots_json,
        })
    }

    fn probe_locks_readonly(&self) -> (bool, Vec<(usize, bool)>) {
        #[cfg(target_os = "linux")]
        if let Ok(text) = std::fs::read_to_string("/proc/locks") {
            let mut writes = HashSet::new();
            let mut all_locks = HashSet::new();
            for line in text.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 6
                    && parts[1] == "FLOCK"
                    && parts[2] == "ADVISORY"
                    && (parts[3] == "WRITE" || parts[3] == "READ")
                {
                    let key = parts[5].to_ascii_lowercase();
                    all_locks.insert(key.clone());
                    if parts[3] == "WRITE" {
                        writes.insert(key);
                    }
                }
            }
            let fmt_key = |p: &Path| -> Option<String> {
                let c = CString::new(p.as_os_str().as_bytes()).ok()?;
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                if unsafe { libc::lstat(c.as_ptr(), &mut st) } != 0 {
                    return None;
                }
                let d = st.st_dev as u64;
                let major = ((d >> 8) & 0xfff) | ((d >> 32) & !0xfff);
                let minor = (d & 0xff) | ((d >> 12) & 0xffff_ff00);
                Some(format!("{major:02x}:{minor:02x}:{}", st.st_ino))
            };
            let global_locked = fmt_key(&self.global_lock_path())
                .map(|k| writes.contains(&k))
                .unwrap_or(false);
            let mut statuses = Vec::with_capacity(self.slots);
            for slot in 1..=self.slots {
                let busy = fmt_key(&self.slot_lock_path(slot))
                    .map(|k| all_locks.contains(&k))
                    .unwrap_or(false);
                statuses.push((slot, busy));
            }
            return (global_locked, statuses);
        }
        // Fallback (macOS or /proc/locks unavailable): report based on in-process busy count.
        let busy_n = self.busy_count();
        let statuses = (1..=self.slots).map(|s| (s, s <= busy_n)).collect();
        (false, statuses)
    }

    pub async fn shutdown(&self) {
        if let Some(ref wp) = self.warm_pool {
            wp.close_all().await;
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn carbon_negative_cache() {
    use crate::protocol::validate_worker_request;
    let make_pool = || {
        LocalCdpPool::new("http://127.0.0.1:9222".into(), 1, None, None, false).unwrap()
    };
    let mut pool = make_pool();
    let dir = tempfile::tempdir().unwrap();
    pool.runtime_dir = dir.path().into();
    pool.login_lease_path = dir.path().join("login");
    pool.cdp_url.clear();
    let request = |model| {
        validate_worker_request("test".into(), model, "high", "chat", 30, false).unwrap()
    };
    let carbon = request("gemini-4-carbon");
    let neon = request("gemini-4-neon");
    let upgrade = GwError::from_worker_tag(lookup_worker_tag("model_upgrade_required").unwrap());
    let probe = async |p: &LocalCdpPool, req: &WorkerRequest| {
        p.run_call(req, Duration::ZERO, None).await.unwrap_err()
    };
    pool.record_model_error(&neon.model, &upgrade);
    pool.record_model_error(&carbon.model, &GwError::bad_gateway("GW_SELECTION_UNAVAILABLE"));
    assert_eq!(probe(&pool, &carbon).await, GwError::timeout());

    let budget = Duration::from_secs(2);
    let lease = pool.acquire_slot(budget).await.unwrap();
    let mut queued = Box::pin(pool.run_call(&carbon, budget, None));
    assert!(futures_util::poll!(&mut queued).is_pending());
    assert_eq!(pool.cursor.load(Ordering::Relaxed), 2);
    pool.record_model_error(&carbon.model, &upgrade);
    assert_eq!(probe(&pool.clone(), &carbon).await, upgrade);
    assert_eq!(probe(&pool, &neon).await, GwError::timeout());
    assert_eq!(probe(&make_pool(), &carbon).await, GwError::timeout());
    drop(lease);
    assert_eq!(queued.await.unwrap_err(), upgrade);
    assert_eq!(pool.busy_count(), 0);
    assert!(pool.carbon_upgrade_until_ms.load(Ordering::Relaxed) <= monotonic_ms() + 60_000);
    pool.carbon_upgrade_until_ms.store(monotonic_ms(), Ordering::Relaxed);
    assert_eq!(probe(&pool, &carbon).await, GwError::timeout());

    // While a heavy request waits for capacity another tab can discover the paywall.
    let heavy = Arc::new(Semaphore::new(1));
    let held = heavy.clone().acquire_owned().await.unwrap();
    pool.heavy_sem = Some(heavy.clone());
    let cursor = pool.cursor.load(Ordering::Relaxed);
    let mut pending = Box::pin(pool.run_call(&carbon, budget, None));
    assert!(futures_util::poll!(&mut pending).is_pending());
    pool.record_model_error(&carbon.model, &upgrade);
    drop(held);
    assert_eq!(pending.await.unwrap_err(), upgrade);
    assert_eq!(pool.cursor.load(Ordering::Relaxed), cursor);
    assert_eq!(heavy.available_permits(), 1);
}

/// Unified worker backend: either native in-process Rust CDP or external/SSH worker executables.
#[derive(Clone)]
pub enum WorkerBackend {
    LocalCdp(LocalCdpPool),
    ExternalWorkers(SlotPool),
}

impl WorkerBackend {
    pub fn worker_count(&self) -> usize {
        match self {
            Self::LocalCdp(p) => p.worker_count(),
            Self::ExternalWorkers(p) => p.worker_count(),
        }
    }

    pub fn busy_count(&self) -> usize {
        match self {
            Self::LocalCdp(p) => p.busy_count(),
            Self::ExternalWorkers(p) => p.busy_count(),
        }
    }

    pub fn supports_live_streaming(&self) -> bool {
        matches!(self, Self::LocalCdp(_))
    }

    pub async fn execute(
        &self,
        req: &WorkerRequest,
        timeout: Duration,
        stream_tx: Option<mpsc::UnboundedSender<CdpStreamEvent>>,
    ) -> Result<WorkerEnvelope, GwError> {
        match self {
            Self::LocalCdp(pool) => Box::pin(pool.run_call(req, timeout, stream_tx)).await,
            Self::ExternalWorkers(pool) => {
                // Send the watchdog policy in the validated request; SSH worker launchers
                // intentionally scrub their environment.
                let mut request = req.clone();
                if request.first_signal_timeout_sec.is_none() {
                    request.first_signal_timeout_sec = configured_timeout_override_sec("GWM_FIRST_SIGNAL_TIMEOUT_SEC", true);
                }
                if request.stalled_progress_timeout_sec.is_none() {
                    request.stalled_progress_timeout_sec = configured_timeout_override_sec("GWM_STALLED_PROGRESS_TIMEOUT_SEC", true);
                }
                let env = run_worker_call(pool, &request, timeout).await?;
                if let Some(tx) = stream_tx {
                    let _ = tx.send(CdpStreamEvent::Complete(env.clone()));
                }
                Ok(env)
            }
        }
    }

    pub async fn drain_and_shutdown(&self) {
        match self {
            Self::LocalCdp(p) => p.shutdown().await,
            Self::ExternalWorkers(p) => {
                p.begin_shutdown();
                p.drain_reapers().await;
            }
        }
    }

    pub async fn probe_health(&self) -> Option<serde_json::Value> {
        match self {
            Self::LocalCdp(p) => Some(p.probe_health().await),
            Self::ExternalWorkers(_) => None,
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn local_memory_ceiling() {
    for (mib, expected) in [(3919, 2), (1024, 1), (4096, 2), (6144, 3), (8192, 4), (16384, 8)] {
        for configured in 1..=MAX_WORKERS {
            let actual = local_slots(configured, |path| {
                (path == Path::new("/proc/meminfo"))
                    .then(|| format!("MemTotal: {} kB\nMemFree: 62464 kB", mib * 1024))
            });
            assert_eq!(actual, configured.min(expected), "{mib} MiB");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn local_memory_cgroup_limits() {
    assert_eq!(local_slots(5, |_| None), 5);
    assert_eq!(local_slots(5, |_| Some("max".into())), 5);
    for (group, limit) in [
        ("0::/a/b", "/sys/fs/cgroup/a/memory.max"),
        ("3:memory:/a/b", "/sys/fs/cgroup/memory/a/b/memory.limit_in_bytes"),
        ("0::/", "/sys/fs/cgroup/memory.max"),
    ] {
        let actual = local_slots(5, |path| match path.to_str()? {
            "/proc/meminfo" => Some("MemTotal: 33554432 kB".into()),
            "/proc/self/cgroup" => Some(group.into()),
            p if p == limit => Some("4294967296\n".into()),
            "/sys/fs/cgroup/a/b/memory.max" => Some("8589934592".into()),
            _ => Some("max".into()),
        });
        assert_eq!(actual, 2, "{group}");
    }
}
