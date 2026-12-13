"""antigravity-gemini-web (agm): loopback MCP bridge, gateway, and Chromium worker."""

from .config import AgmConfig, load_config, load_selectors

__all__ = ["AgmConfig", "__version__", "load_config", "load_selectors"]
__version__ = "0.1.0"
