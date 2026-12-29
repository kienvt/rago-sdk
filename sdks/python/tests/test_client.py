"""Unit tests for `rago_client` (pure-Python SSE/payload + httpx MockTransport)."""

from __future__ import annotations

import asyncio
import json
import unittest

from rago_client import (
    AsyncRagoClient,
    RagoApiError,
    RagoClient,
    build_agui_payload,
    parse_sse_lines,
)

try:
    import httpx  # type: ignore[import-not-found]

    HAS_HTTPX = True
except ImportError:
    HAS_HTTPX = False


class PurePythonHelpersTests(unittest.TestCase):
    def test_parse_sse_lines_json_and_multiline_and_done(self) -> None:
        lines = [
            ": keep-alive comment",
            "event: text_delta",
            'data: {"delta": "Xin chào "}',
            "",
            "event: text_delta",
            'data: {"delta": "Việt Nam"}',
            "",
            "data: [DONE]",
            "",
        ]
        events = list(parse_sse_lines(lines))
        self.assertEqual(len(events), 2)
        self.assertEqual(events[0].event, "text_delta")
        self.assertEqual(events[0].data["delta"], "Xin chào ")
        self.assertEqual(events[1].data["delta"], "Việt Nam")

    def test_build_agui_payload_sets_agent_id_and_defaults(self) -> None:
        payload = build_agui_payload(
            messages=[{"id": "u1", "role": "user", "content": "hello"}],
            agent_id="analyst",
            tools=[{"name": "open_modal", "description": "ui", "parameters": {}}],
        )
        self.assertTrue(payload["threadId"].startswith("thread-"))
        self.assertTrue(payload["runId"].startswith("run-"))
        self.assertEqual(payload["forwardedProps"]["agentId"], "analyst")
        self.assertEqual(len(payload["tools"]), 1)
        self.assertEqual(payload["messages"][0]["content"], "hello")


@unittest.skipUnless(HAS_HTTPX, "httpx not installed in current Python environment")
class HttpxTransportTests(unittest.TestCase):
    def _make_handler(self):
        def handler(request: "httpx.Request") -> "httpx.Response":
            if request.url.path == "/healthz":
                return httpx.Response(
                    200, json={"status": "ok", "profile": "standard", "agents_loaded": 2}
                )
            if request.headers.get("authorization") != "Bearer test-secret":
                return httpx.Response(
                    401, json={"code": "UNAUTHORIZED", "message": "missing api key"}
                )
            if request.method == "POST" and request.url.path == "/v1/runs":
                body = json.loads(request.content.decode())
                return httpx.Response(
                    200,
                    json={
                        "run_id": "run-123",
                        "session_id": body.get("session_id") or "sess-1",
                        "status": "completed",
                        "text": f"echo:{body['message']}",
                    },
                )
            if request.method == "GET" and request.url.path == "/v1/runs":
                return httpx.Response(
                    200, json={"count": 1, "runs": [{"run_id": "run-123", "status": "completed"}]}
                )
            if request.method == "POST" and request.url.path == "/v1/ag-ui/demo":
                sse = (
                    'data: {"type":"RUN_STARTED","threadId":"t1","runId":"r1"}\n\n'
                    'data: {"type":"TEXT_MESSAGE_CONTENT","messageId":"m1","delta":"Chào bạn"}\n\n'
                    'data: {"type":"RUN_FINISHED","threadId":"t1","runId":"r1"}\n\n'
                )
                return httpx.Response(
                    200,
                    content=sse.encode("utf-8"),
                    headers={"content-type": "text/event-stream"},
                )
            return httpx.Response(404, json={"code": "NOT_FOUND", "message": "unknown route"})

        return handler

    def test_sync_client_runs_agui_and_errors(self) -> None:
        transport = httpx.MockTransport(self._make_handler())
        with RagoClient("http://rago.local", api_key="test-secret", transport=transport) as cli:
            self.assertEqual(cli.health()["status"], "ok")
            run = cli.create_run("demo", "hello", session_id="s1")
            self.assertEqual(run["text"], "echo:hello")
            self.assertEqual(cli.list_runs(session_id="s1")["count"], 1)

            events = list(
                cli.stream_agui(
                    messages=[{"id": "m1", "role": "user", "content": "hi"}],
                    target_id="demo",
                )
            )
            self.assertEqual([e["type"] for e in events], ["RUN_STARTED", "TEXT_MESSAGE_CONTENT", "RUN_FINISHED"])
            self.assertEqual(events[1]["delta"], "Chào bạn")

        with RagoClient("http://rago.local", api_key="wrong", transport=transport) as unauth:
            with self.assertRaises(RagoApiError) as ctx:
                unauth.list_runs()
            self.assertEqual(ctx.exception.status_code, 401)
            self.assertEqual(ctx.exception.code, "UNAUTHORIZED")

    def test_async_client_agui_stream(self) -> None:
        async def _run() -> list[dict]:
            transport = httpx.MockTransport(self._make_handler())
            async with AsyncRagoClient(
                "http://rago.local", api_key="test-secret", transport=transport
            ) as cli:
                out = []
                async for ev in cli.stream_agui(
                    messages=[{"id": "m1", "role": "user", "content": "hi"}],
                    target_id="demo",
                ):
                    out.append(ev)
                return out

        events = asyncio.run(_run())
        self.assertEqual(len(events), 3)
        self.assertEqual(events[1]["delta"], "Chào bạn")


if __name__ == "__main__":
    unittest.main()
