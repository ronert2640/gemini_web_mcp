"""Configuration, environment loading, and loopback safety checks for gwm."""

from __future__ import annotations

from dataclasses import dataclass
import ipaddress
import json
import os
from pathlib import Path
import shlex
from typing import Mapping
from urllib.parse import urlparse


DEFAULT_CDP_URL = "http://127.0.0.1:29229"
DEFAULT_GATEWAY_HOST = "127.0.0.1"
DEFAULT_GATEWAY_PORT = 8765
DEFAULT_SLOTS = 5
MAX_SLOTS = 12
DEFAULT_TIMEOUT_SEC = 600
MAX_TIMEOUT_SEC = 7200
LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})
_SHELL_META_CHARS = frozenset(";|&$`()<>\\\"'{}")


class ConfigError(ValueError):
    """Raised when configuration values violate safety or format constraints."""


def is_loopback_host(host: str) -> bool:
    """Return True only if host is an explicit loopback address or localhost."""
    if not isinstance(host, str) or not host:
        return False
    normalized = host.strip().lower()
    if normalized.startswith("[") and normalized.endswith("]"):
        normalized = normalized[1:-1]
    if normalized == "localhost":
        return True
    try:
        return ipaddress.ip_address(normalized).is_loopback
    except ValueError:
        return False


def validate_cdp_url(url: str) -> str:
    """Validate that a Chrome DevTools Protocol URL is HTTP and strictly loopback."""
    if not isinstance(url, str) or not url.strip():
        raise ConfigError("GWM_CDP_URL must be a non-empty loopback http:// URL")
    cleaned = url.strip()
    if any(ch.isspace() or ord(ch) < 32 or ord(ch) == 127 for ch in cleaned):
        raise ConfigError(f"GWM_CDP_URL must not contain whitespace or control characters: {url!r}")
    parsed = urlparse(cleaned)
    try:
        port = parsed.port
    except ValueError as exc:
        raise ConfigError(f"GWM_CDP_URL has invalid port: {url!r}") from exc
    if parsed.scheme != "http" or not parsed.hostname or port is None:
        raise ConfigError(f"GWM_CDP_URL must be http://<loopback>:<port>, got: {url!r}")
    if not is_loopback_host(parsed.hostname):
        raise ConfigError(f"GWM_CDP_URL must target loopback only, got host: {parsed.hostname!r}")
    if not 1 <= port <= 65535:
        raise ConfigError(f"GWM_CDP_URL port out of range: {port}")
    if parsed.path not in ("", "/") or parsed.query or parsed.fragment or parsed.username or parsed.password:
        raise ConfigError("GWM_CDP_URL must not include path, credentials, query, or fragment")
    host = f"[{parsed.hostname}]" if ":" in parsed.hostname else parsed.hostname
    return f"http://{host}:{port}"


def validate_token(token: str) -> str:
    """Validate gateway bearer token strength (32+ ASCII printable, non-whitespace)."""
    if (not isinstance(token, str) or len(token) < 32 or not token.isascii()
            or not token.isprintable() or any(ch.isspace() for ch in token)):
        raise ConfigError("Gateway token must be at least 32 printable non-whitespace ASCII characters")
    return token


def validate_proxy_url(url: str) -> str:
    """Validate optional Chromium proxy URL (empty string disables proxy)."""
    if not isinstance(url, str):
        raise ConfigError("GWM_PROXY_URL must be a string")
    cleaned = url.strip()
    if not cleaned:
        return ""
    if any(ch.isspace() or ord(ch) < 32 or ord(ch) == 127 or ch in _SHELL_META_CHARS for ch in cleaned):
        raise ConfigError("GWM_PROXY_URL must not contain whitespace, control characters, or shell metacharacters")
    parsed = urlparse(cleaned)
    try:
        port = parsed.port
    except ValueError as exc:
        raise ConfigError("GWM_PROXY_URL has an invalid port") from exc
    if parsed.scheme not in ("http", "https", "socks5", "socks5h") or not parsed.hostname or port is None:
        raise ConfigError("GWM_PROXY_URL must use http, https, socks5, or socks5h with host and port")
    if not 1 <= port <= 65535:
        raise ConfigError(f"GWM_PROXY_URL port out of range: {port}")
    if parsed.path not in ("", "/") or parsed.query or parsed.fragment:
        raise ConfigError("GWM_PROXY_URL must not include path, query, or fragment")
    return cleaned


def parse_env_file(path: Path) -> dict[str, str]:
    """Parse KEY=VALUE lines from a gateway.env file, safely unquoting shell-quoted values."""
    values: dict[str, str] = {}
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, value = line.split("=", 1)
        key = key.strip()
        value = value.strip()
        if not value:
            values[key] = ""
            continue
        if value[0] in ("'", '"'):
            try:
                parts = shlex.split(value, posix=True)
                values[key] = parts[0] if len(parts) == 1 else value
            except ValueError:
                values[key] = value
        else:
            values[key] = value
    return values


def default_state_dir(env: Mapping[str, str] | None = None) -> Path:
    source = os.environ if env is None else env
    xdg = source.get("XDG_STATE_HOME", "").strip()
    if xdg:
        return Path(xdg).expanduser() / "gwm"
    home = source.get("HOME", "").strip()
    base = Path(home) if home else Path.home()
    return base / ".local" / "state" / "gwm"


def default_config_dir(env: Mapping[str, str] | None = None) -> Path:
    source = os.environ if env is None else env
    xdg = source.get("XDG_CONFIG_HOME", "").strip()
    if xdg:
        return Path(xdg).expanduser() / "gwm"
    home = source.get("HOME", "").strip()
    base = Path(home) if home else Path.home()
    return base / ".config" / "gwm"


def package_data_path(filename: str) -> Path:
    """Return the absolute path to a bundled data file inside the gwm package."""
    return Path(__file__).resolve().parent / filename


def load_selectors(path: str | Path | None = None) -> dict:
    """Load and validate the versioned EN + zh-CN UI selectors manifest."""
    target = Path(path) if path else package_data_path("selectors.json")
    data = json.loads(target.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or not isinstance(data.get("selectors"), dict) or not isinstance(data.get("regex"), dict):
        raise ConfigError(f"Invalid selectors manifest at {target}")
    return data


def _parse_int(raw: str | None, default: int, name: str, *, minimum: int, maximum: int) -> int:
    if raw is None or not str(raw).strip():
        return default
    try:
        value = int(str(raw).strip())
    except ValueError as exc:
        raise ConfigError(f"{name} must be an integer, got: {raw!r}") from exc
    if not minimum <= value <= maximum:
        raise ConfigError(f"{name} must be between {minimum} and {maximum}, got: {value}")
    return value


@dataclass(frozen=True)
class GwmConfig:
    """Immutable runtime configuration for gwm components."""

    cdp_url: str = DEFAULT_CDP_URL
    state_dir: Path = Path.home() / ".local" / "state" / "gwm"
    config_dir: Path = Path.home() / ".config" / "gwm"
    gateway_host: str = DEFAULT_GATEWAY_HOST
    gateway_port: int = DEFAULT_GATEWAY_PORT
    slots: int = DEFAULT_SLOTS
    pace_file: Path | None = None
    proxy_url: str = ""
    timeout_sec: int = DEFAULT_TIMEOUT_SEC
    prompt_ref_dir: Path | None = None
    selectors_file: Path | None = None
    node_bin: str = "node"

    @classmethod
    def from_env(cls, env: Mapping[str, str] | None = None) -> "GwmConfig":
        source = os.environ if env is None else env
        cdp_url = validate_cdp_url(source.get("GWM_CDP_URL", DEFAULT_CDP_URL))
        raw_state = source.get("GWM_STATE_DIR", "").strip()
        state_dir = Path(raw_state).expanduser() if raw_state else default_state_dir(source)
        raw_config = source.get("GWM_CONFIG_DIR", "").strip()
        config_dir = Path(raw_config).expanduser() if raw_config else default_config_dir(source)

        gateway_host = source.get("GWM_GATEWAY_HOST", DEFAULT_GATEWAY_HOST).strip() or DEFAULT_GATEWAY_HOST
        if not is_loopback_host(gateway_host):
            raise ConfigError(f"GWM_GATEWAY_HOST must be loopback-only, got: {gateway_host!r}")

        gateway_port = _parse_int(
            source.get("GWM_GATEWAY_PORT"), DEFAULT_GATEWAY_PORT, "GWM_GATEWAY_PORT", minimum=0, maximum=65535
        )
        slots = _parse_int(source.get("GWM_SLOTS"), DEFAULT_SLOTS, "GWM_SLOTS", minimum=1, maximum=MAX_SLOTS)
        timeout_sec = _parse_int(
            source.get("GWM_TIMEOUT_SEC"), DEFAULT_TIMEOUT_SEC, "GWM_TIMEOUT_SEC", minimum=1, maximum=MAX_TIMEOUT_SEC
        )

        raw_pace = (source.get("GWM_PACE_FILE") or source.get("GW_PACE_FILE") or "").strip()
        pace_file = Path(raw_pace).expanduser() if raw_pace else (state_dir / "pace")

        proxy_url = validate_proxy_url(source.get("GWM_PROXY_URL", ""))

        raw_prompt_ref = source.get("GWM_PROMPT_REF_DIR", "").strip()
        prompt_ref_dir = Path(raw_prompt_ref).expanduser() if raw_prompt_ref else None

        raw_selectors = source.get("GWM_SELECTORS_FILE", "").strip()
        selectors_file = Path(raw_selectors).expanduser() if raw_selectors else None

        node_bin = source.get("GWM_NODE_BIN", "node").strip() or "node"

        return cls(
            cdp_url=cdp_url,
            state_dir=state_dir,
            config_dir=config_dir,
            gateway_host=gateway_host,
            gateway_port=gateway_port,
            slots=slots,
            pace_file=pace_file,
            proxy_url=proxy_url,
            timeout_sec=timeout_sec,
            prompt_ref_dir=prompt_ref_dir,
            selectors_file=selectors_file,
            node_bin=node_bin,
        )

    @property
    def workers_dir(self) -> Path:
        return self.state_dir / "workers"

    @property
    def gateway_env_file(self) -> Path:
        return self.config_dir / "gateway.env"

    def worker_paths(self) -> list[str]:
        return [str(self.workers_dir / f"worker-{i}") for i in range(1, self.slots + 1)]

    def to_public_dict(self) -> dict:
        return {
            "cdp_url": self.cdp_url,
            "state_dir": str(self.state_dir),
            "config_dir": str(self.config_dir),
            "gateway_host": self.gateway_host,
            "gateway_port": self.gateway_port,
            "slots": self.slots,
            "pace_file": str(self.pace_file) if self.pace_file else None,
            "proxy_url": self.proxy_url,
            "timeout_sec": self.timeout_sec,
            "prompt_ref_dir": str(self.prompt_ref_dir) if self.prompt_ref_dir else None,
            "selectors_file": str(self.selectors_file) if self.selectors_file else str(package_data_path("selectors.json")),
            "node_bin": self.node_bin,
        }


def resolve_gateway_token(env: Mapping[str, str] | None = None, *, pop: bool = False) -> str:
    """Read gateway token from GWM_GATEWAY_TOKEN or fallback GEMINI_WEB_GATEWAY_TOKEN."""
    if pop and env is None:
        token = os.environ.pop("GWM_GATEWAY_TOKEN", "")
        legacy = os.environ.pop("GEMINI_WEB_GATEWAY_TOKEN", "")
        return token or legacy
    source = os.environ if env is None else env
    return source.get("GWM_GATEWAY_TOKEN", "") or source.get("GEMINI_WEB_GATEWAY_TOKEN", "")


def load_config(env: Mapping[str, str] | None = None) -> GwmConfig:
    """Load a GwmConfig instance from environment variables."""
    return GwmConfig.from_env(env)
