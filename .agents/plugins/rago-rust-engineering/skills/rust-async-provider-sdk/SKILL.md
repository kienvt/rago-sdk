---
name: rust-async-provider-sdk
description: >-
  Use when designing, implementing, or testing rago-provider, OpenAI Responses
  API (/v1/responses) non-stream and SSE streaming drivers, openai-compat local
  drivers (vLLM/SGLang/Ollama/Azure), strict schemars JSON Schema normalization,
  retry backoff, provider error scrubbing, or wiremock tests.
---

# Rust Async Provider SDK (`rago-provider`)

Use this runbook when building `rago-provider` and its drivers.

## 1. Architecture & Registry
- Expose `ProviderRegistry` mapping driver names (`"openai"`, `"openai-compat"`, plus extensible custom providers) to `Arc<dyn Model>` and `Arc<dyn EmbeddingModel>`.
- Gate drivers with Cargo features (`openai` enabled by default, `openai-compat` optional).
- Query `context7` MCP for current `reqwest`, `eventsource-stream`, and `schemars` APIs before writing code.

## 2. OpenAI Responses API (`/v1/responses`)
Read [openai_responses_sse.md](./references/openai_responses_sse.md) for the exact request/response payloads and SSE event state machine.

Key mapping rules:
- System prompt goes to top-level `instructions`; conversation items go to `input`.
- Tool declarations are flattened (`{ "type": "function", "name", "description", "parameters", "strict": true }`).
- Structured outputs (`run_typed<T>`) use `text.format = { "type": "json_schema", "name", "strict": true, "schema" }`.
- Respect `CancellationToken` on every SSE read so `GuardedStream` can abort upstream connections immediately.

## 3. Strict JSON Schema Normalizer
Before sending any `schemars` output to OpenAI strict mode:
1. Recursively set `"additionalProperties": false` on every object schema.
2. Put every key of `"properties"` into `"required"`.
3. Convert originally optional fields to nullable unions (`"type": ["<T>", "null"]` or `anyOf` with `{"type": "null"}`).
4. Strip unsupported meta keywords if the target endpoint rejects them (verify via `wiremock` snapshots).

## 4. Retry & Error Scrubbing (Mandatory Security Rule)
- Retry transient HTTP `429`, `500`, `502`, `503`, `504` and connection resets with exponential backoff + full jitter (honor `Retry-After` if bounded).
- **NEVER** propagate raw upstream response bodies, `openai-*` headers, model vendor names, or raw URLs into `RagoError::Provider`. Map every failure to a scrubbed error code (`RateLimited`, `UpstreamUnavailable`, `InvalidRequest`, `AuthFailed`, `Timeout`) and safe generic message.

## 5. Verification
Write deterministic `wiremock` integration tests covering:
1. Non-stream `/v1/responses` text + multi-tool calls.
2. SSE streaming with arbitrary mid-event and mid-UTF-8 chunk splits (Vietnamese diacritics + emoji).
3. Structured output strict schema normalization.
4. `429` retry + recovery.
5. Error scrubbing assertion (raw body containing `"OpenAI"` / `"gpt-5"` / `"x-request-id"` MUST NOT appear in returned `RagoError` string).
