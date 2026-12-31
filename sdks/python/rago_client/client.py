"""Sync and async HTTP/SSE/AG-UI clients for `rago-server`."""

from __future__ import annotations

import json
import uuid
from dataclasses import dataclass
from typing import Any, AsyncIterator, Iterable, Iterator, Mapping, Optional, Sequence
from urllib.parse import quote


class RagoApiError(Exception):
    """Structured error raised when `rago-server` returns a non-2xx HTTP status."""

    def __init__(self, status_code: int, code: str, message: str) -> None:
        super().__init__(f"HTTP {status_code} [{code}]: {message}")
        self.status_code = status_code
        self.code = code
        self.message = message


@dataclass(frozen=True)
class SseEvent:
    """Single Server-Sent Event frame emitted by `/v1/runs/{id}/stream` or `/v1/ag-ui`."""

    event: str
    data: Any
    raw_data: str


def parse_sse_lines(lines: Iterable[str]) -> Iterator[SseEvent]:
    """Incrementally parses an SSE byte/text line iterator into `SseEvent` frames."""
    event_name: str = "message"
    data_lines: list[str] = []

    def _flush() -> Optional[SseEvent]:
        nonlocal event_name, data_lines
        if not data_lines:
            event_name = "message"
            return None
        raw = "\n".join(data_lines)
        name = event_name
        event_name = "message"
        data_lines = []
        if raw == "[DONE]":
            return None
        try:
            parsed: Any = json.loads(raw)
        except json.JSONDecodeError:
            parsed = raw
        return SseEvent(event=name, data=parsed, raw_data=raw)

    for raw_line in lines:
        line = raw_line.rstrip("\r\n")
        if line == "":
            ev = _flush()
            if ev is not None:
                yield ev
            continue
        if line.startswith(":"):
            continue
        if line.startswith("event:"):
            event_name = line[6:].strip() or "message"
        elif line.startswith("data:"):
            data_lines.append(line[5:].lstrip(" "))

    tail = _flush()
    if tail is not None:
        yield tail


def build_agui_payload(
    messages: Sequence[Mapping[str, Any]],
    *,
    thread_id: Optional[str] = None,
    run_id: Optional[str] = None,
    agent_id: Optional[str] = None,
    tools: Optional[Sequence[Mapping[str, Any]]] = None,
    state: Optional[Mapping[str, Any]] = None,
    context: Optional[Sequence[Mapping[str, Any]]] = None,
    forwarded_props: Optional[Mapping[str, Any]] = None,
) -> dict[str, Any]:
    """Builds a CopilotKit / AG-UI 1.0 `RunAgentInput` request payload."""
    props: dict[str, Any] = dict(forwarded_props or {})
    if agent_id and "agentId" not in props:
        props["agentId"] = agent_id

    payload: dict[str, Any] = {
        "threadId": thread_id or f"thread-{uuid.uuid4().hex}",
        "runId": run_id or f"run-{uuid.uuid4().hex}",
        "messages": [dict(m) for m in messages],
        "tools": [dict(t) for t in (tools or [])],
        "context": [dict(c) for c in (context or [])],
        "state": dict(state or {}),
        "forwardedProps": props,
    }
    return payload


def _build_default_headers(
    api_key: Optional[str],
    extra_headers: Optional[Mapping[str, str]],
) -> dict[str, str]:
    headers: dict[str, str] = {"Accept": "application/json"}
    if api_key:
        headers["Authorization"] = f"Bearer {api_key}"
    if extra_headers:
        headers.update(extra_headers)
    return headers


def _drop_none(**params: Any) -> dict[str, Any]:
    return {name: value for name, value in params.items() if value is not None}


def _raise_for_error(response: Any) -> None:
    if 200 <= response.status_code < 300:
        return
    code = f"HTTP_{response.status_code}"
    message = response.text or response.reason_phrase or "request failed"
    try:
        body = response.json()
        if isinstance(body, dict):
            code = str(body.get("code") or code)
            message = str(body.get("message") or message)
    except Exception:
        pass
    raise RagoApiError(response.status_code, code, message)


def _import_httpx() -> Any:
    try:
        import httpx  # type: ignore[import-not-found]
    except ImportError as exc:  # pragma: no cover - surfaced only when httpx is missing
        raise ImportError(
            "rago-client requires `httpx>=0.27.0`. Install with `pip install rago-client`."
        ) from exc
    return httpx


class RagoClient:
    """Synchronous HTTP/SSE/AG-UI client for `rago-server`."""

    def __init__(
        self,
        base_url: str,
        *,
        api_key: Optional[str] = None,
        timeout: float = 60.0,
        stream_idle_timeout: Optional[float] = 120.0,
        headers: Optional[Mapping[str, str]] = None,
        transport: Any = None,
        client: Any = None,
    ) -> None:
        httpx = _import_httpx()
        self.base_url = base_url.rstrip("/")
        self._stream_timeout = httpx.Timeout(
            connect=min(timeout, 30.0),
            read=stream_idle_timeout,
            write=timeout,
            pool=timeout,
        )
        self._owns_client = client is None
        self._client = client or httpx.Client(
            base_url=self.base_url,
            headers=_build_default_headers(api_key, headers),
            timeout=timeout,
            follow_redirects=False,
            transport=transport,
        )

    def close(self) -> None:
        if self._owns_client:
            self._client.close()

    def __enter__(self) -> "RagoClient":
        return self

    def __exit__(self, *_exc: Any) -> None:
        self.close()

    def _request_json(
        self,
        method: str,
        path: str,
        *,
        params: Optional[Mapping[str, Any]] = None,
        json_body: Optional[Mapping[str, Any]] = None,
    ) -> Any:
        resp = self._client.request(method, path, params=params, json=json_body)
        _raise_for_error(resp)
        return resp.json() if resp.content else None

    # ── Health & Agents ──────────────────────────────────────────────

    def health(self) -> dict[str, Any]:
        return self._request_json("GET", "/healthz")

    def ready(self) -> dict[str, Any]:
        return self._request_json("GET", "/readyz")

    def list_agents(self) -> list[dict[str, Any]]:
        return self._request_json("GET", "/v1/agents")

    def upsert_agent(self, spec: Mapping[str, Any]) -> dict[str, Any]:
        return self._request_json("POST", "/v1/agents", json_body=spec)

    def delete_agent(self, agent_id: str) -> None:
        self._request_json("DELETE", f"/v1/agents/{quote(agent_id, safe='')}")

    # ── Runs & Sessions ──────────────────────────────────────────────

    def create_run(
        self,
        agent_id: str,
        message: str,
        *,
        session_id: Optional[str] = None,
        stream: bool = False,
    ) -> dict[str, Any]:
        body: dict[str, Any] = {
            "agent_id": agent_id,
            "message": message,
            "stream": stream,
        }
        if session_id is not None:
            body["session_id"] = session_id
        return self._request_json("POST", "/v1/runs", json_body=body)

    def list_runs(
        self,
        *,
        session_id: Optional[str] = None,
        limit: int = 50,
        offset: int = 0,
        subject_id: Optional[str] = None,
        agent_id: Optional[str] = None,
        status: Optional[str] = None,
        created_from: Optional[str] = None,
        created_to: Optional[str] = None,
    ) -> dict[str, Any]:
        """``created_from`` (inclusive) and ``created_to`` (exclusive) are RFC 3339 times."""
        params = _drop_none(
            session_id=session_id,
            limit=limit,
            offset=offset,
            subject_id=subject_id,
            agent_id=agent_id,
            status=status,
            created_from=created_from,
            created_to=created_to,
        )
        return self._request_json("GET", "/v1/runs", params=params)

    def list_run_messages(self, run_id: str) -> dict[str, Any]:
        return self._request_json(
            "GET", f"/v1/runs/{quote(run_id, safe='')}/messages"
        )

    def list_sessions(
        self,
        *,
        subject_id: Optional[str] = None,
        limit: int = 50,
        offset: int = 0,
    ) -> dict[str, Any]:
        params = _drop_none(subject_id=subject_id, limit=limit, offset=offset)
        return self._request_json("GET", "/v1/sessions", params=params)

    def delete_session(self, session_id: str) -> None:
        self._request_json("DELETE", f"/v1/sessions/{quote(session_id, safe='')}")

    def get_run(self, run_id: str) -> dict[str, Any]:
        return self._request_json("GET", f"/v1/runs/{quote(run_id, safe='')}")

    def stream_run(self, run_id: str) -> Iterator[SseEvent]:
        path = f"/v1/runs/{quote(run_id, safe='')}/stream"
        with self._client.stream(
            "GET",
            path,
            headers={"Accept": "text/event-stream"},
            timeout=self._stream_timeout,
        ) as resp:
            _raise_for_error(resp)
            yield from parse_sse_lines(resp.iter_lines())

    def approve_run(
        self,
        run_id: str,
        checkpoint_id: str,
        decision: str,
        *,
        feedback: Optional[str] = None,
    ) -> dict[str, Any]:
        body: dict[str, Any] = {
            "checkpoint_id": checkpoint_id,
            "decision": decision,
        }
        if feedback is not None:
            body["feedback"] = feedback
        return self._request_json(
            "POST", f"/v1/runs/{quote(run_id, safe='')}/approve", json_body=body
        )

    def cancel_run(self, run_id: str) -> dict[str, Any]:
        return self._request_json("POST", f"/v1/runs/{quote(run_id, safe='')}/cancel")

    def list_session_messages(
        self,
        session_id: str,
        *,
        limit: int = 50,
    ) -> dict[str, Any]:
        return self._request_json(
            "GET",
            f"/v1/sessions/{quote(session_id, safe='')}/messages",
            params={"limit": limit},
        )

    # ── AG-UI 1.0 Streaming ──────────────────────────────────────────

    def stream_agui(
        self,
        messages: Sequence[Mapping[str, Any]],
        *,
        thread_id: Optional[str] = None,
        run_id: Optional[str] = None,
        target_id: Optional[str] = None,
        agent_id: Optional[str] = None,
        tools: Optional[Sequence[Mapping[str, Any]]] = None,
        state: Optional[Mapping[str, Any]] = None,
        context: Optional[Sequence[Mapping[str, Any]]] = None,
        forwarded_props: Optional[Mapping[str, Any]] = None,
    ) -> Iterator[dict[str, Any]]:
        path = (
            f"/v1/ag-ui/{quote(target_id, safe='')}"
            if target_id
            else "/v1/ag-ui"
        )
        payload = build_agui_payload(
            messages,
            thread_id=thread_id,
            run_id=run_id,
            agent_id=agent_id,
            tools=tools,
            state=state,
            context=context,
            forwarded_props=forwarded_props,
        )
        with self._client.stream(
            "POST",
            path,
            json=payload,
            headers={"Accept": "text/event-stream"},
            timeout=self._stream_timeout,
        ) as resp:
            _raise_for_error(resp)
            for ev in parse_sse_lines(resp.iter_lines()):
                if isinstance(ev.data, dict):
                    yield ev.data

    # ── Knowledge / Graph / Compliance ───────────────────────────────

    def ingest_knowledge(
        self,
        doc_id: str,
        title: str,
        content: str,
        *,
        metadata: Optional[Mapping[str, Any]] = None,
    ) -> dict[str, Any]:
        body: dict[str, Any] = {
            "doc_id": doc_id,
            "title": title,
            "content": content,
            "metadata": dict(metadata or {}),
        }
        return self._request_json("POST", "/v1/knowledge/ingest", json_body=body)

    def get_knowledge_toc(self, doc_id: str) -> dict[str, Any]:
        return self._request_json(
            "GET", f"/v1/knowledge/docs/{quote(doc_id, safe='')}/toc"
        )

    def search_knowledge(
        self,
        query: str,
        *,
        top_k: int = 5,
        mode: Optional[str] = None,
        namespace: Optional[str] = None,
    ) -> dict[str, Any]:
        body: dict[str, Any] = {"query": query, "top_k": top_k}
        if mode is not None:
            body["mode"] = mode
        if namespace is not None:
            body["namespace"] = namespace
        return self._request_json("POST", "/v1/knowledge/search", json_body=body)

    def query_knowledge_graph(
        self,
        mode: str,
        query: str,
        *,
        target: Optional[str] = None,
        max_hops: int = 2,
        limit: int = 25,
    ) -> dict[str, Any]:
        body: dict[str, Any] = {
            "mode": mode,
            "query": query,
            "max_hops": max_hops,
            "limit": limit,
        }
        if target is not None:
            body["target"] = target
        return self._request_json("POST", "/v1/knowledge/graph/query", json_body=body)

    def erase_subject(self, subject_id: str) -> dict[str, Any]:
        return self._request_json(
            "DELETE", f"/v1/subjects/{quote(subject_id, safe='')}"
        )


class AsyncRagoClient:
    """Asynchronous HTTP/SSE/AG-UI client for `rago-server`."""

    def __init__(
        self,
        base_url: str,
        *,
        api_key: Optional[str] = None,
        timeout: float = 60.0,
        stream_idle_timeout: Optional[float] = 120.0,
        headers: Optional[Mapping[str, str]] = None,
        transport: Any = None,
        client: Any = None,
    ) -> None:
        httpx = _import_httpx()
        self.base_url = base_url.rstrip("/")
        self._stream_timeout = httpx.Timeout(
            connect=min(timeout, 30.0),
            read=stream_idle_timeout,
            write=timeout,
            pool=timeout,
        )
        self._owns_client = client is None
        self._client = client or httpx.AsyncClient(
            base_url=self.base_url,
            headers=_build_default_headers(api_key, headers),
            timeout=timeout,
            follow_redirects=False,
            transport=transport,
        )

    async def aclose(self) -> None:
        if self._owns_client:
            await self._client.aclose()

    async def __aenter__(self) -> "AsyncRagoClient":
        return self

    async def __aexit__(self, *_exc: Any) -> None:
        await self.aclose()

    async def _request_json(
        self,
        method: str,
        path: str,
        *,
        params: Optional[Mapping[str, Any]] = None,
        json_body: Optional[Mapping[str, Any]] = None,
    ) -> Any:
        resp = await self._client.request(method, path, params=params, json=json_body)
        _raise_for_error(resp)
        return resp.json() if resp.content else None

    async def health(self) -> dict[str, Any]:
        return await self._request_json("GET", "/healthz")

    async def ready(self) -> dict[str, Any]:
        return await self._request_json("GET", "/readyz")

    async def list_agents(self) -> list[dict[str, Any]]:
        return await self._request_json("GET", "/v1/agents")

    async def upsert_agent(self, spec: Mapping[str, Any]) -> dict[str, Any]:
        return await self._request_json("POST", "/v1/agents", json_body=spec)

    async def delete_agent(self, agent_id: str) -> None:
        await self._request_json("DELETE", f"/v1/agents/{quote(agent_id, safe='')}")

    async def create_run(
        self,
        agent_id: str,
        message: str,
        *,
        session_id: Optional[str] = None,
        stream: bool = False,
    ) -> dict[str, Any]:
        body: dict[str, Any] = {
            "agent_id": agent_id,
            "message": message,
            "stream": stream,
        }
        if session_id is not None:
            body["session_id"] = session_id
        return await self._request_json("POST", "/v1/runs", json_body=body)

    async def list_runs(
        self,
        *,
        session_id: Optional[str] = None,
        limit: int = 50,
        offset: int = 0,
        subject_id: Optional[str] = None,
        agent_id: Optional[str] = None,
        status: Optional[str] = None,
        created_from: Optional[str] = None,
        created_to: Optional[str] = None,
    ) -> dict[str, Any]:
        """``created_from`` (inclusive) and ``created_to`` (exclusive) are RFC 3339 times."""
        params = _drop_none(
            session_id=session_id,
            limit=limit,
            offset=offset,
            subject_id=subject_id,
            agent_id=agent_id,
            status=status,
            created_from=created_from,
            created_to=created_to,
        )
        return await self._request_json("GET", "/v1/runs", params=params)

    async def list_run_messages(self, run_id: str) -> dict[str, Any]:
        return await self._request_json(
            "GET", f"/v1/runs/{quote(run_id, safe='')}/messages"
        )

    async def list_sessions(
        self,
        *,
        subject_id: Optional[str] = None,
        limit: int = 50,
        offset: int = 0,
    ) -> dict[str, Any]:
        params = _drop_none(subject_id=subject_id, limit=limit, offset=offset)
        return await self._request_json("GET", "/v1/sessions", params=params)

    async def delete_session(self, session_id: str) -> None:
        await self._request_json("DELETE", f"/v1/sessions/{quote(session_id, safe='')}")

    async def get_run(self, run_id: str) -> dict[str, Any]:
        return await self._request_json("GET", f"/v1/runs/{quote(run_id, safe='')}")

    async def stream_run(self, run_id: str) -> AsyncIterator[SseEvent]:
        path = f"/v1/runs/{quote(run_id, safe='')}/stream"
        async with self._client.stream(
            "GET",
            path,
            headers={"Accept": "text/event-stream"},
            timeout=self._stream_timeout,
        ) as resp:
            _raise_for_error(resp)
            event_name = "message"
            data_lines: list[str] = []
            async for raw_line in resp.aiter_lines():
                line = raw_line.rstrip("\r\n")
                if line == "":
                    if data_lines:
                        raw = "\n".join(data_lines)
                        name = event_name
                        event_name = "message"
                        data_lines = []
                        if raw != "[DONE]":
                            try:
                                parsed: Any = json.loads(raw)
                            except json.JSONDecodeError:
                                parsed = raw
                            yield SseEvent(event=name, data=parsed, raw_data=raw)
                    else:
                        event_name = "message"
                    continue
                if line.startswith(":"):
                    continue
                if line.startswith("event:"):
                    event_name = line[6:].strip() or "message"
                elif line.startswith("data:"):
                    data_lines.append(line[5:].lstrip(" "))
            if data_lines:
                raw = "\n".join(data_lines)
                if raw != "[DONE]":
                    try:
                        parsed = json.loads(raw)
                    except json.JSONDecodeError:
                        parsed = raw
                    yield SseEvent(event=event_name, data=parsed, raw_data=raw)

    async def approve_run(
        self,
        run_id: str,
        checkpoint_id: str,
        decision: str,
        *,
        feedback: Optional[str] = None,
    ) -> dict[str, Any]:
        body: dict[str, Any] = {
            "checkpoint_id": checkpoint_id,
            "decision": decision,
        }
        if feedback is not None:
            body["feedback"] = feedback
        return await self._request_json(
            "POST", f"/v1/runs/{quote(run_id, safe='')}/approve", json_body=body
        )

    async def cancel_run(self, run_id: str) -> dict[str, Any]:
        return await self._request_json(
            "POST", f"/v1/runs/{quote(run_id, safe='')}/cancel"
        )

    async def list_session_messages(
        self,
        session_id: str,
        *,
        limit: int = 50,
    ) -> dict[str, Any]:
        return await self._request_json(
            "GET",
            f"/v1/sessions/{quote(session_id, safe='')}/messages",
            params={"limit": limit},
        )

    async def stream_agui(
        self,
        messages: Sequence[Mapping[str, Any]],
        *,
        thread_id: Optional[str] = None,
        run_id: Optional[str] = None,
        target_id: Optional[str] = None,
        agent_id: Optional[str] = None,
        tools: Optional[Sequence[Mapping[str, Any]]] = None,
        state: Optional[Mapping[str, Any]] = None,
        context: Optional[Sequence[Mapping[str, Any]]] = None,
        forwarded_props: Optional[Mapping[str, Any]] = None,
    ) -> AsyncIterator[dict[str, Any]]:
        path = (
            f"/v1/ag-ui/{quote(target_id, safe='')}"
            if target_id
            else "/v1/ag-ui"
        )
        payload = build_agui_payload(
            messages,
            thread_id=thread_id,
            run_id=run_id,
            agent_id=agent_id,
            tools=tools,
            state=state,
            context=context,
            forwarded_props=forwarded_props,
        )
        async with self._client.stream(
            "POST",
            path,
            json=payload,
            headers={"Accept": "text/event-stream"},
            timeout=self._stream_timeout,
        ) as resp:
            _raise_for_error(resp)
            data_lines: list[str] = []
            async for raw_line in resp.aiter_lines():
                line = raw_line.rstrip("\r\n")
                if line == "":
                    if data_lines:
                        raw = "\n".join(data_lines)
                        data_lines = []
                        if raw != "[DONE]":
                            try:
                                parsed = json.loads(raw)
                            except json.JSONDecodeError:
                                continue
                            if isinstance(parsed, dict):
                                yield parsed
                    continue
                if line.startswith("data:"):
                    data_lines.append(line[5:].lstrip(" "))
            if data_lines:
                raw = "\n".join(data_lines)
                if raw != "[DONE]":
                    try:
                        parsed = json.loads(raw)
                    except json.JSONDecodeError:
                        return
                    if isinstance(parsed, dict):
                        yield parsed

    async def ingest_knowledge(
        self,
        doc_id: str,
        title: str,
        content: str,
        *,
        metadata: Optional[Mapping[str, Any]] = None,
    ) -> dict[str, Any]:
        body: dict[str, Any] = {
            "doc_id": doc_id,
            "title": title,
            "content": content,
            "metadata": dict(metadata or {}),
        }
        return await self._request_json("POST", "/v1/knowledge/ingest", json_body=body)

    async def get_knowledge_toc(self, doc_id: str) -> dict[str, Any]:
        return await self._request_json(
            "GET", f"/v1/knowledge/docs/{quote(doc_id, safe='')}/toc"
        )

    async def search_knowledge(
        self,
        query: str,
        *,
        top_k: int = 5,
        mode: Optional[str] = None,
        namespace: Optional[str] = None,
    ) -> dict[str, Any]:
        body: dict[str, Any] = {"query": query, "top_k": top_k}
        if mode is not None:
            body["mode"] = mode
        if namespace is not None:
            body["namespace"] = namespace
        return await self._request_json("POST", "/v1/knowledge/search", json_body=body)

    async def query_knowledge_graph(
        self,
        mode: str,
        query: str,
        *,
        target: Optional[str] = None,
        max_hops: int = 2,
        limit: int = 25,
    ) -> dict[str, Any]:
        body: dict[str, Any] = {
            "mode": mode,
            "query": query,
            "max_hops": max_hops,
            "limit": limit,
        }
        if target is not None:
            body["target"] = target
        return await self._request_json(
            "POST", "/v1/knowledge/graph/query", json_body=body
        )

    async def erase_subject(self, subject_id: str) -> dict[str, Any]:
        return await self._request_json(
            "DELETE", f"/v1/subjects/{quote(subject_id, safe='')}"
        )
