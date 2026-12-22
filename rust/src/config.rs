//! Cross-platform (Linux & macOS) runtime configuration, loopback validation, and `gateway.env` I/O.

use std::collections::BTreeMap;
use std::fs;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::protocol::{
    random_hex_16, validate_token, GwError, MAX_TIMEOUT, MAX_WORKERS,
};

pub const DEFAULT_CDP_URL: &str = "http://127.0.0.1:29229";
pub const DEFAULT_GATEWAY_HOST: &str = "127.0.0.1";
pub const DEFAULT_GATEWAY_PORT: u16 = 8765;
pub const DEFAULT_SLOTS: usize = 5;
pub const DEFAULT_TIMEOUT_SEC: u64 = 3600;
pub const DEFAULT_LOGIN_LEASE_FILE: &str = "/run/gemini-console/approved";
pub const CDP_TIMEOUT_ENV_KEYS: &[&str] = &[
    "GWM_FIRST_SIGNAL_TIMEOUT_SEC", "GWM_STALLED_PROGRESS_TIMEOUT_SEC",
    "GWM_ACK_FIRST_SIGNAL_TIMEOUT_SEC", "GWM_ACK_TURN_TIMEOUT_SEC", "GWM_UI_IDLE_TIMEOUT_SEC",
    "GWM_STARTUP_TIMEOUT_SEC", "GWM_MODE_SETTLE_TIMEOUT_SEC", "GWM_UPLOAD_TIMEOUT_SEC",
    "GWM_SEND_TIMEOUT_SEC", "GWM_RECOVERY_RESERVE_SEC", "GWM_RECOVERY_PROBE_TIMEOUT_SEC",
    "GWM_RETRY_MIN_REMAINING_SEC", "GWM_MAX_RETRIES",
];

/// The default request budget can be lower than a server's configured maximum.
pub fn default_request_timeout(max_timeout: u64) -> u64 {
    DEFAULT_TIMEOUT_SEC.min(max_timeout)
}

/// Accept an omitted timeout, but reject malformed or out-of-range explicit values.
pub fn parse_tool_timeout(value: Option<&serde_json::Value>, default: u64, max_timeout: u64) -> Result<u64, GwError> {
    let timeout = match value {
        None => default,
        Some(value) => value.as_u64().ok_or_else(GwError::bad_request)?,
    };
    if !(1..=max_timeout.min(MAX_TIMEOUT)).contains(&timeout) {
        return Err(GwError::bad_request());
    }
    Ok(timeout)
}

#[cfg(test)]
mod timeout_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_timeout_never_overrides_the_cap_or_an_explicit_budget() {
        for cap in 1..=MAX_TIMEOUT {
            let default = default_request_timeout(cap);
            assert_eq!(default, 3600.min(cap));
            assert_eq!(parse_tool_timeout(None, default, cap).unwrap(), default);
            assert_eq!(parse_tool_timeout(Some(&json!(cap)), default, cap).unwrap(), cap);
            assert!(parse_tool_timeout(Some(&json!(cap + 1)), default, cap).is_err());
        }
        for invalid in [json!(0), json!(-1), json!("3600"), json!(null), json!(1.5)] {
            assert!(parse_tool_timeout(Some(&invalid), 3600, MAX_TIMEOUT).is_err());
        }
    }
}

const SHELL_META: &[u8] = b";|&$`()<>\\\"'{}";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpEndpoint {
    pub http_base: String,
    pub ws_host: String,
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone)]
pub struct GwmConfig {
    pub cdp_url: String,
    pub state_dir: PathBuf,
    pub config_dir: PathBuf,
    pub gateway_host: String,
    pub gateway_port: u16,
    pub slots: usize,
    pub pace_file: PathBuf,
    pub proxy_url: String,
    pub timeout_sec: u64,
    pub prompt_ref_dir: Option<PathBuf>,
    pub selectors_file: Option<PathBuf>,
}

pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return false;
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if unbracketed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    unbracketed
        .parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Strictly validate that `raw` is an `http://<loopback>:<port>` CDP URL with no path/query/credentials.
pub fn parse_cdp_url(raw: &str) -> Result<CdpEndpoint, GwError> {
    let cleaned = raw.trim();
    if cleaned.is_empty()
        || cleaned
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b < 0x20 || b == 0x7f)
    {
        return Err(GwError::bad_request());
    }
    let rest = cleaned
        .strip_prefix("http://")
        .ok_or_else(GwError::bad_request)?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.contains('/') || rest.contains('?') || rest.contains('#') || rest.contains('@') {
        return Err(GwError::bad_request());
    }

    let (host, port_str) = if let Some(after_open) = rest.strip_prefix('[') {
        let (ipv6, after_close) = after_open
            .split_once("]:")
            .ok_or_else(GwError::bad_request)?;
        (ipv6, after_close)
    } else {
        let (h, p) = rest.rsplit_once(':').ok_or_else(GwError::bad_request)?;
        if h.contains(':') {
            return Err(GwError::bad_request());
        }
        (h, p)
    };

    if !is_loopback_host(host) {
        return Err(GwError::bad_request());
    }
    let port: u16 = port_str.parse().map_err(|_| GwError::bad_request())?;
    if port == 0 {
        return Err(GwError::bad_request());
    }

    let formatted_host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let ws_host = format!("{formatted_host}:{port}");
    Ok(CdpEndpoint {
        http_base: format!("http://{ws_host}"),
        ws_host,
        host: host.to_string(),
        port,
    })
}

/// Validate optional Chromium proxy URL (rejects whitespace, control chars, shell metacharacters).
pub fn validate_proxy_url(raw: &str) -> Result<String, GwError> {
    let cleaned = raw.trim();
    if cleaned.is_empty() {
        return Ok(String::new());
    }
    if cleaned
        .bytes()
        .any(|b| b.is_ascii_whitespace() || b < 0x20 || b == 0x7f || SHELL_META.contains(&b))
    {
        return Err(GwError::bad_request());
    }
    let rest = cleaned
        .strip_prefix("http://")
        .or_else(|| cleaned.strip_prefix("https://"))
        .or_else(|| cleaned.strip_prefix("socks5://"))
        .or_else(|| cleaned.strip_prefix("socks5h://"))
        .ok_or_else(GwError::bad_request)?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.contains('/') || rest.contains('?') || rest.contains('#') {
        return Err(GwError::bad_request());
    }
    let host_port = rest.rsplit_once('@').map(|(_, hp)| hp).unwrap_or(rest);
    let (host, port_str) = if let Some(after_open) = host_port.strip_prefix('[') {
        after_open
            .split_once("]:")
            .ok_or_else(GwError::bad_request)?
    } else {
        host_port.rsplit_once(':').ok_or_else(GwError::bad_request)?
    };
    if host.is_empty() {
        return Err(GwError::bad_request());
    }
    let port: u16 = port_str.parse().map_err(|_| GwError::bad_request())?;
    if port == 0 {
        return Err(GwError::bad_request());
    }
    Ok(cleaned.to_string())
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn default_state_dir() -> PathBuf {
    if let Some(v) = std::env::var_os("GWM_STATE_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(v);
    }
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("gwm");
    }
    home_dir().join(".local").join("state").join("gwm")
}

pub fn default_config_dir() -> PathBuf {
    if let Some(v) = std::env::var_os("GWM_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(v);
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("gwm");
    }
    home_dir().join(".config").join("gwm")
}

pub fn default_runtime_lock_dir() -> PathBuf {
    for var in ["GWM_LOCK_DIR", "GWM_RUNTIME_DIR", "XDG_RUNTIME_DIR"] {
        if let Some(v) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let p = PathBuf::from(v);
            if p.is_absolute() {
                return p;
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let uid = unsafe { libc::geteuid() };
        let run_user = PathBuf::from(format!("/run/user/{uid}"));
        if run_user.is_dir() {
            return run_user;
        }
    }
    default_state_dir().join("locks")
}

pub fn default_login_lease_path() -> PathBuf {
    if let Some(v) = std::env::var_os("GWM_LOGIN_LEASE_FILE").filter(|v| !v.is_empty()) {
        return PathBuf::from(v);
    }
    #[cfg(target_os = "linux")]
    {
        PathBuf::from(DEFAULT_LOGIN_LEASE_FILE)
    }
    #[cfg(not(target_os = "linux"))]
    {
        default_state_dir().join("login-lease.approved")
    }
}

/// Parse `KEY=VALUE` lines from a `gateway.env` file, unquoting simple single/double quotes.
pub fn parse_env_file(path: &Path) -> Result<BTreeMap<String, String>, GwError> {
    let raw = fs::read_to_string(path).map_err(|_| GwError::bad_request())?;
    let mut map = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        let unquoted = if val.len() >= 2
            && ((val.starts_with('\'') && val.ends_with('\''))
                || (val.starts_with('"') && val.ends_with('"')))
        {
            val[1..val.len() - 1].to_string()
        } else {
            val.to_string()
        };
        map.insert(key.to_string(), unquoted);
    }
    Ok(map)
}

/// Merge `gateway.env` defaults underneath current process environment variables.
pub fn load_merged_env(config_dir_override: Option<&Path>) -> BTreeMap<String, String> {
    let cfg_dir = config_dir_override
        .map(Path::to_path_buf)
        .unwrap_or_else(default_config_dir);
    let mut merged = BTreeMap::new();
    let env_file = cfg_dir.join("gateway.env");
    if let Ok(meta) = fs::symlink_metadata(&env_file) {
        let mode = meta.permissions().mode() & 0o777;
        let uid_ok = std::os::unix::fs::MetadataExt::uid(&meta) == unsafe { libc::geteuid() };
        if meta.file_type().is_file() && uid_ok && (mode & 0o077) == 0 {
            if let Ok(file_map) = parse_env_file(&env_file) {
                merged.extend(file_map);
            }
        }
    }
    for (k, v) in std::env::vars() {
        merged.insert(k, v);
    }
    merged
}

impl GwmConfig {
    pub fn from_env_map(env: &BTreeMap<String, String>) -> Result<Self, GwError> {
        let cdp_raw = env
            .get("GWM_CDP_URL")
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_CDP_URL);
        let cdp_ep = parse_cdp_url(cdp_raw)?;

        let state_dir = env
            .get("GWM_STATE_DIR")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_state_dir);

        let config_dir = env
            .get("GWM_CONFIG_DIR")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_config_dir);

        let gateway_host = env
            .get("GWM_GATEWAY_HOST")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_GATEWAY_HOST.to_string());
        if !is_loopback_host(&gateway_host) {
            return Err(GwError::bad_request());
        }

        let gateway_port: u16 = match env.get("GWM_GATEWAY_PORT").map(|s| s.trim()) {
            Some(s) if !s.is_empty() => {
                let p: u16 = s.parse().map_err(|_| GwError::bad_request())?;
                if p == 0 {
                    return Err(GwError::bad_request());
                }
                p
            }
            _ => DEFAULT_GATEWAY_PORT,
        };

        let slots: usize = match env.get("GWM_SLOTS").map(|s| s.trim()) {
            Some(s) if !s.is_empty() => {
                let n: usize = s.parse().map_err(|_| GwError::bad_request())?;
                if !(1..=MAX_WORKERS).contains(&n) {
                    return Err(GwError::bad_request());
                }
                n
            }
            _ => DEFAULT_SLOTS,
        };

        let timeout_sec: u64 = match env.get("GWM_TIMEOUT_SEC").map(|s| s.trim()) {
            Some(s) if !s.is_empty() => {
                let n: u64 = s.parse().map_err(|_| GwError::bad_request())?;
                if !(1..=MAX_TIMEOUT).contains(&n) {
                    return Err(GwError::bad_request());
                }
                n
            }
            _ => DEFAULT_TIMEOUT_SEC,
        };

        let pace_file = env
            .get("GWM_PACE_FILE")
            .or_else(|| env.get("GW_PACE_FILE"))
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| state_dir.join("pace"));

        let proxy_url = validate_proxy_url(env.get("GWM_PROXY_URL").map(String::as_str).unwrap_or(""))?;

        let prompt_ref_dir = env
            .get("GWM_PROMPT_REF_DIR")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);

        let selectors_file = env
            .get("GWM_SELECTORS_FILE")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);

        Ok(Self {
            cdp_url: cdp_ep.http_base,
            state_dir,
            config_dir,
            gateway_host,
            gateway_port,
            slots,
            pace_file,
            proxy_url,
            timeout_sec,
            prompt_ref_dir,
            selectors_file,
        })
    }

    pub fn from_env() -> Result<Self, GwError> {
        let map: BTreeMap<String, String> = std::env::vars().collect();
        Self::from_env_map(&map)
    }

    pub fn gateway_env_file(&self) -> PathBuf {
        self.config_dir.join("gateway.env")
    }

    pub fn worker_paths(&self) -> Vec<PathBuf> {
        let dir = self.state_dir.join("workers");
        (1..=self.slots)
            .map(|i| dir.join(format!("worker-{i}")))
            .collect()
    }
}

/// Ensure a directory exists with `0700` owner-only permissions (rejecting symlinks).
pub fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "private dir must not be a symlink",
            ));
        }
    } else {
        fs::create_dir_all(path)?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Atomically write a private file with specified mode (`0600` or `0700`) via temp+rename.
pub fn write_private_file(path: &Path, content: &[u8], mode: u32) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_private_dir(parent)?;
        }
    }
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("gwm"),
        random_hex_16()
    ));
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    let write_res = f
        .set_permissions(fs::Permissions::from_mode(mode))
        .and_then(|_| f.write_all(content))
        .and_then(|_| f.sync_all());
    drop(f);
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Generate a 48-character ASCII alphanumeric gateway token.
pub fn generate_gateway_token() -> String {
    const ALNUM: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut raw = [0u8; 48];
    getrandom::getrandom(&mut raw).expect("OS CSPRNG unavailable");
    raw.iter()
        .map(|b| ALNUM[(*b as usize) % ALNUM.len()] as char)
        .collect()
}

/// Resolve gateway token from env or `gateway.env` fallback.
pub fn resolve_token_with_fallback(config_dir: Option<&Path>) -> Option<String> {
    for var in ["GWM_GATEWAY_TOKEN", "GEMINI_WEB_GATEWAY_TOKEN"] {
        if let Ok(v) = std::env::var(var) {
            if validate_token(&v) {
                return Some(v);
            }
        }
    }
    let env = load_merged_env(config_dir);
    for key in ["GWM_GATEWAY_TOKEN", "GEMINI_WEB_GATEWAY_TOKEN"] {
        if let Some(v) = env.get(key) {
            if validate_token(v) {
                return Some(v.clone());
            }
        }
    }
    None
}

/// Discover a usable Chromium / Google Chrome executable on Linux or macOS.
pub fn discover_chrome_binary() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("GWM_CHROME_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(v);
        if p.is_file() {
            return Some(p);
        }
        if let Some(found) = which_in_path(&p.to_string_lossy()) {
            return Some(found);
        }
    }

    #[cfg(target_os = "macos")]
    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    ];
    #[cfg(not(target_os = "macos"))]
    let candidates = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ];

    for c in candidates {
        let p = PathBuf::from(c);
        if p.is_absolute() {
            if p.is_file() {
                return Some(p);
            }
        } else if let Some(found) = which_in_path(c) {
            return Some(found);
        }
    }
    None
}

pub fn which_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            if let Ok(meta) = fs::metadata(&cand) {
                if (meta.permissions().mode() & 0o111) != 0 {
                    return Some(cand);
                }
            }
        }
    }
    None
}
