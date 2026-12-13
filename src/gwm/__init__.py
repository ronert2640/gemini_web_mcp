"""gemini-web-mcp (gwm): loopback MCP bridge, gateway, and Chromium worker."""

from .config import GwmConfig, load_config, load_selectors

__all__ = ["GwmConfig", "__version__", "load_config", "load_selectors"]
__version__ = "0.1.0"
