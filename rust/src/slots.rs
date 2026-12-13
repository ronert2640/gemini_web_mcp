//! Cooperative Linux `flock` slot pool, `GW_PACE_FILE` monotonic pacing & 429 cooldown,
//! and fast `posix_spawn` (`POSIX_SPAWN_SETSID`) worker dispatch with disconnect cancellation & kill-on-drop.

use std::collections::HashSet;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;

use crate::protocol::{
    cooldown_seconds, lookup_worker_tag, parse_strict_json, validate_envelope, GwError,
    WorkerEnvelope, WorkerRequest, BUSY, INVALID_RESPONSE, LIMIT, MAX_WORKERS, STDERR_BYTES,
    WORKER_BYTES, WORKER_FAILED,
};

/// glibc `POSIX_SPAWN_SETSID` (available on Linux/glibc >= 2.26; avoids slow multi-thread `fork()`).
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

/// Cooperative `GW_PACE_FILE` monotonic pacing & 429 cooldown admission check.
pub fn admit_pace_with_clock<F: Fn() -> u64>(
    pace_path: Option<&Path>,
    failure: Option<&str>,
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
    let mut buf = [0u8; 32];
    let n = unsafe { libc::pread(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
    let mut after: u64 = if n > 0 {
        let s = std::str::from_utf8(&buf[..n as usize]).unwrap_or("0").trim();
        s.parse::<u64>().unwrap_or(0)
    } else {
        0
    };
    if after > current.saturating_add(60_000) {
        after = 0;
    }
    if failure.is_none() && current < after {
        return Ok(false);
    }

    let delay_sec = match failure {
        Some(tag) => cooldown_seconds(tag).unwrap_or(2),
        None => 2,
    };
    let next_stamp = after.max(current.saturating_add(delay_sec.saturating_mul(1000)));
    let stamp_str = next_stamp.to_string();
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

pub fn default_pace_file() -> Option<PathBuf> {
    std::env::var_os("GW_PACE_FILE")
        .or_else(|| std::env::var_os("AGM_PACE_FILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Cooperative multi-slot worker pool coordinated via Linux `flock` on launcher inodes.
#[derive(Clone)]
pub struct SlotPool {
    workers: Arc<Vec<PathBuf>>,
    pace_file: Option<PathBuf>,
    busy: Arc<AtomicUsize>,
}

impl SlotPool {
    pub fn new(workers: Vec<PathBuf>, pace_file: Option<PathBuf>) -> Result<Self, GwError> {
        let validated = validate_workers(&workers)?;
        Ok(Self {
            workers: Arc::new(validated),
            pace_file,
            busy: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    pub fn busy_count(&self) -> usize {
        self.busy.load(Ordering::Relaxed)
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

fn make_pipe() -> Result<(OwnedFd, OwnedFd), GwError> {
    let mut fds = [0 as RawFd; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(GwError::bad_gateway(WORKER_FAILED));
    }
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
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

    // Build scrubbed environment (never leak GEMINI_WEB_GATEWAY_TOKEN or AGM_GATEWAY_TOKEN).
    let env_cstrings: Vec<CString> = std::env::vars_os()
        .filter(|(k, _)| k != "GEMINI_WEB_GATEWAY_TOKEN" && k != "AGM_GATEWAY_TOKEN")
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
        let _ = libc::posix_spawn_file_actions_adddup2(&mut actions, in_r.as_raw_fd(), 0);
        let _ = libc::posix_spawn_file_actions_adddup2(&mut actions, out_w.as_raw_fd(), 1);
        let _ = libc::posix_spawn_file_actions_adddup2(&mut actions, err_w.as_raw_fd(), 2);
        let _ = libc::posix_spawnattr_setflags(&mut attr, POSIX_SPAWN_SETSID);

        let r = libc::posix_spawn(
            &mut pid,
            c_path.as_ptr(),
            &actions,
            &attr,
            argv.as_ptr(),
            envp.as_ptr(),
        );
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

fn try_open_pidfd(pid: libc::pid_t) -> Option<OwnedFd> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) } as RawFd;
    if fd >= 0 {
        // Set O_NONBLOCK so AsyncFd can poll it via epoll.
        let _ = set_nonblocking(fd);
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    } else {
        None
    }
}

/// Wait for `pid` to exit using Linux `pidfd` + Tokio epoll (zero thread blocking, zero SIGCHLD lock).
async fn wait_pid_async(pid: libc::pid_t, pidfd: Option<OwnedFd>) -> Option<i32> {
    if let Some(pfd) = pidfd {
        if let Ok(async_fd) = unsafe { AsyncFd::register(pfd) } {
            let _ = async_fd.readable().await;
            let mut status: libc::c_int = 0;
            let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
            if waited == pid {
                return if libc::WIFEXITED(status) {
                    Some(libc::WEXITSTATUS(status))
                } else {
                    None
                };
            }
        }
    }
    // Fallback if pidfd unavailable.
    tokio::task::spawn_blocking(move || {
        let mut status: libc::c_int = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        if waited == pid && libc::WIFEXITED(status) {
            Some(libc::WEXITSTATUS(status))
        } else {
            None
        }
    })
    .await
    .ok()
    .flatten()
}

/// Ensures that if the worker future is cancelled (client disconnect or timeout),
/// stdin is closed immediately (delivering EOF to the worker) and the child's
/// process group is terminated & reaped BEFORE releasing the `SlotLease`.
struct ChildCleanupGuard {
    pid: Option<libc::pid_t>,
    pidfd: Option<OwnedFd>,
    stdin: Option<pipe::Sender>,
    lease: Option<SlotLease>,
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
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _lease_hold = lease;
                    // Fast non-blocking check.
                    let mut status: libc::c_int = 0;
                    if unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } == pid {
                        return;
                    }
                    // Give child a brief window to react cleanly to stdin EOF.
                    if let Some(pfd) = pidfd {
                        if let Ok(async_fd) = unsafe { AsyncFd::register(pfd) } {
                            if tokio::time::timeout(Duration::from_millis(200), async_fd.readable())
                                .await
                                .is_ok()
                            {
                                unsafe {
                                    libc::waitpid(pid, &mut status, 0);
                                }
                                return;
                            }
                            unsafe {
                                libc::killpg(pid, libc::SIGTERM);
                            }
                            if tokio::time::timeout(Duration::from_millis(350), async_fd.readable())
                                .await
                                .is_ok()
                            {
                                unsafe {
                                    libc::waitpid(pid, &mut status, 0);
                                }
                                return;
                            }
                            unsafe {
                                libc::killpg(pid, libc::SIGKILL);
                            }
                            let _ = async_fd.readable().await;
                            unsafe {
                                libc::waitpid(pid, &mut status, 0);
                            }
                            return;
                        }
                    }
                    unsafe {
                        libc::killpg(pid, libc::SIGTERM);
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    if unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } != pid {
                        unsafe {
                            libc::killpg(pid, libc::SIGKILL);
                            libc::waitpid(pid, &mut status, 0);
                        }
                    }
                });
            } else {
                unsafe {
                    libc::killpg(pid, libc::SIGKILL);
                    let mut status: libc::c_int = 0;
                    libc::waitpid(pid, &mut status, 0);
                }
                drop(lease);
            }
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
        };

        // Write request line and read stdout/stderr concurrently to avoid pipe deadlocks
        // on 1.5 MiB prompts! Keep stdin open after writing (worker.mjs treats EOF as cancel).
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

        let ((stdin_kept, write_res), stdout_res, stderr_res) =
            tokio::join!(write_fut, stdout_fut, stderr_fut);
        guard.stdin = Some(stdin_kept);

        let exit_code = wait_pid_async(pid, guard.pidfd.take()).await;
        // Child has exited and been reaped; disarm guard to close stdin and release slot lease.
        guard.disarm();

        if exit_code == Some(75) {
            pool.record_failure(BUSY).await;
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
            return Err(err);
        }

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
        validate_envelope(parsed, req)
    })
    .await;

    match result {
        Ok(inner) => inner,
        Err(_) => Err(GwError::timeout()),
    }
}
