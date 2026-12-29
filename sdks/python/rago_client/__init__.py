"""Official lightweight Python REST, SSE, and AG-UI 1.0 client for rago-server."""

from .client import (
    AsyncRagoClient,
    RagoApiError,
    RagoClient,
    SseEvent,
    build_agui_payload,
    parse_sse_lines,
)

__version__ = "0.1.0"

__all__ = [
    "AsyncRagoClient",
    "RagoApiError",
    "RagoClient",
    "SseEvent",
    "build_agui_payload",
    "parse_sse_lines",
    "__version__",
]
