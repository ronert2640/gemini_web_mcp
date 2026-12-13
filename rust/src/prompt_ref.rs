//! Opt-in `--allow-prompt-ref <dir>` secure sidecar prompt resolution.
//!
//! Resolves `GW_PROMPT_REF:<uuid>:<sha256>` (~80 bytes) on trusted loopback `/raw/`
//! requests using Linux `openat` + `O_NOFOLLOW`, UID ownership verification,
//! `<= 2 MiB` bounded reads, constant-time SHA-256 verification, and single-use `unlinkat`.

use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{FromRawFd, RawFd};
use std::path::Path;

use subtle::ConstantTimeEq;

use crate::protocol::{sha256_hex, valid_text, GwError, PROMPT_BYTES};

pub const PROMPT_REF_PREFIX: &str = "GW_PROMPT_REF:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPromptRef<'a> {
    pub id: &'a str,
    pub sha256: &'a str,
}

/// Parse a trimmed `GW_PROMPT_REF:<id>:<sha256>` token strictly.
///
/// Returns `Ok(None)` if `text` does not start with `GW_PROMPT_REF:`.
/// Returns `Err(400 GW_INVALID_REQUEST)` if it starts with the prefix but is malformed.
pub fn parse_prompt_ref(text: &str) -> Result<Option<ParsedPromptRef<'_>>, GwError> {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix(PROMPT_REF_PREFIX) else {
        return Ok(None);
    };
    let mut parts = rest.split(':');
    let Some(id) = parts.next() else {
        return Err(GwError::bad_request());
    };
    let Some(digest) = parts.next() else {
        return Err(GwError::bad_request());
    };
    if parts.next().is_some() {
        return Err(GwError::bad_request());
    }
    if !is_safe_ref_id(id) || !is_hex_sha256(digest) {
        return Err(GwError::bad_request());
    }
    Ok(Some(ParsedPromptRef { id, sha256: digest }))
}

fn is_safe_ref_id(id: &str) -> bool {
    if !(8..=64).contains(&id.len()) {
        return false;
    }
    if id.starts_with('-') || id.starts_with('.') {
        return false;
    }
    id.bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn is_hex_sha256(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

struct OwnedFd(RawFd);

impl Drop for OwnedFd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.0);
        }
    }
}

fn verify_dir_fd(fd: RawFd) -> Result<(), GwError> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(GwError::bad_request());
    }
    let uid = unsafe { libc::geteuid() };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || st.st_uid != uid
        || (st.st_mode & 0o077) != 0
    {
        return Err(GwError::bad_request());
    }
    Ok(())
}

/// Validate that the configured `--allow-prompt-ref <dir>` exists and is an owner-only (`0700`) directory.
pub fn validate_prompt_ref_dir(dir: &Path) -> Result<(), GwError> {
    if !dir.is_absolute() {
        return Err(GwError::bad_request());
    }
    let c_dir = CString::new(dir.as_os_str().as_bytes()).map_err(|_| GwError::bad_request())?;
    let fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(GwError::bad_request());
    }
    let _guard = OwnedFd(fd);
    verify_dir_fd(fd)
}

/// Resolve a pre-parsed `(id, sha256)` sidecar file inside `allowed_dir` and fail closed on `unlinkat`.
pub fn resolve_prompt_ref_parsed(
    id: &str,
    expected_sha256: &str,
    allowed_dir: &Path,
) -> Result<String, GwError> {
    if !is_safe_ref_id(id) || !is_hex_sha256(expected_sha256) {
        return Err(GwError::bad_request());
    }

    let c_dir =
        CString::new(allowed_dir.as_os_str().as_bytes()).map_err(|_| GwError::bad_request())?;
    let dirfd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dirfd < 0 {
        return Err(GwError::bad_request());
    }
    let _dir_guard = OwnedFd(dirfd);
    verify_dir_fd(dirfd)?;

    let mut c_name = CString::new(id).map_err(|_| GwError::bad_request())?;
    let mut fd = unsafe {
        libc::openat(
            dirfd,
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
        let alt = format!("{id}.prompt");
        c_name = CString::new(alt).map_err(|_| GwError::bad_request())?;
        fd = unsafe {
            libc::openat(
                dirfd,
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
    }
    if fd < 0 {
        return Err(GwError::bad_request());
    }

    // Wrap fd into File immediately so it closes on every exit path.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(GwError::bad_request());
    }
    let uid = unsafe { libc::geteuid() };
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || st.st_uid != uid || st.st_nlink != 1 {
        return Err(GwError::bad_request());
    }
    if st.st_size <= 0 {
        return Err(GwError::bad_request());
    }
    if (st.st_size as usize) > PROMPT_BYTES {
        return Err(GwError::payload_too_large());
    }

    let mut buf = Vec::with_capacity((st.st_size as usize).min(PROMPT_BYTES));
    let mut limited = (&mut file).take((PROMPT_BYTES + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .map_err(|_| GwError::bad_request())?;
    if buf.len() > PROMPT_BYTES {
        return Err(GwError::payload_too_large());
    }

    let actual_digest = sha256_hex(&buf);
    let digest_ok: bool = actual_digest
        .as_bytes()
        .ct_eq(expected_sha256.as_bytes())
        .into();
    if !digest_ok {
        return Err(GwError::bad_request());
    }

    let content = String::from_utf8(buf).map_err(|_| GwError::bad_request())?;
    if !valid_text(&content, PROMPT_BYTES) {
        return Err(GwError::bad_request());
    }

    // Drop file descriptor before unlinking, and fail closed if unlinkat fails
    // (prevents concurrent double-consumption and non-writable 0500 dir replay).
    drop(file);
    if unsafe { libc::unlinkat(dirfd, c_name.as_ptr(), 0) } != 0 {
        return Err(GwError::bad_request());
    }

    Ok(content)
}

/// Resolve a `GW_PROMPT_REF:<id>:<sha256>` sidecar file securely and unlink it on read.
///
/// Security invariants:
/// 1. Opens `allowed_dir` with `O_DIRECTORY | O_NOFOLLOW` and verifies `S_IFDIR`,
///    `st_uid == geteuid()`, and `(st_mode & 0o077) == 0` (owner-only, rejecting e.g. `/tmp` or `0755`).
/// 2. Only opens direct child inside `allowed_dir` using `openat` + `O_NOFOLLOW` (no symlinks, no traversal).
/// 3. Verifies via `fstat`: regular file (`S_ISREG`), `st_uid == geteuid()`, `st_nlink == 1`,
///    and `0 < st_size <= 2 MiB`.
/// 4. Reads at most `2 MiB + 1` bytes; rejects files exceeding `2 MiB` with `413 GW_LIMIT`.
/// 5. Verifies SHA-256 in constant time against `<sha256>`.
/// 6. Validates UTF-8 & non-whitespace.
/// 7. Unlinks the sidecar file via `unlinkat` and fails closed on error so each ref is strictly single-use.
pub fn resolve_prompt_ref(text: &str, allowed_dir: &Path) -> Result<Option<String>, GwError> {
    let Some(parsed) = parse_prompt_ref(text)? else {
        return Ok(None);
    };
    resolve_prompt_ref_parsed(parsed.id, parsed.sha256, allowed_dir).map(Some)
}
