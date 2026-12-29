# `rago-client` — Official Python Client for Rago SDK

Lightweight, zero-bloat Python REST, SSE, and AG-UI 1.0 client for talking to `rago-server` (built on `httpx`, supporting both sync and async Python services).

## Installation

```bash
pip install -e ./sdks/python
```

## Quickstart (Sync)

```python
from rago_client import RagoClient

with RagoClient("http://127.0.0.1:8080", api_key="sk-rago-...") as client:
    print(client.health())

    # 1. Standard run
    run = client.create_run(
        agent_id="assistant",
        message="Tóm tắt quy định về bảo vệ dữ liệu cá nhân.",
        session_id="sess-001",
    )
    print(run["text"])

    # 2. Query persisted run history & metrics
    history = client.list_runs(session_id="sess-001", limit=10)
    print(history["runs"])
```

## AG-UI 1.0 Streaming (Async, CopilotKit-compatible)

```python
import asyncio
from rago_client import AsyncRagoClient

async def main() -> None:
    async with AsyncRagoClient("http://127.0.0.1:8080", api_key="sk-rago-...") as client:
        async for event in client.stream_agui(
            messages=[{"id": "m1", "role": "user", "content": "Phân tích doanh thu Q1"}],
            agent_id="analyst",
            tools=[
                {
                    "name": "open_chart",
                    "description": "Render interactive chart in UI",
                    "parameters": {"type": "object", "properties": {"metric": {"type": "string"}}},
                }
            ],
        ):
            if event.get("type") == "TEXT_MESSAGE_CONTENT":
                print(event["delta"], end="", flush=True)
            elif event.get("type") == "TOOL_CALL_START":
                print(f"\n[frontend tool] {event['toolCallName']}")

asyncio.run(main())
```

## Human-in-the-Loop (HITL) Approval

```python
res = client.approve_run(
    run_id=run["run_id"],
    checkpoint_id=run["checkpoint_id"],
    decision="approve_once",
    feedback="Approved by operator",
)
```

## License

Apache-2.0 — see root [LICENSE](../../LICENSE).
