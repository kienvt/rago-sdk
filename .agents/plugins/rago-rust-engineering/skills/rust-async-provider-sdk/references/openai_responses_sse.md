# OpenAI Responses API (`/v1/responses`) — SSE & Mapping Reference

## Request Shape (`POST /v1/responses`)

```json
{
  "model": "gpt-5",
  "instructions": "System instructions here",
  "input": [
    { "role": "user", "content": [{ "type": "input_text", "text": "Hello" }] }
  ],
  "tools": [
    {
      "type": "function",
      "name": "read_file",
      "description": "Read a file inside workspace",
      "strict": true,
      "parameters": {
        "type": "object",
        "properties": {
          "path": { "type": "string" }
        },
        "required": ["path"],
        "additionalProperties": false
      }
    }
  ],
  "tool_choice": "auto",
  "stream": true
}
```

## Tool Result Follow-Up Item

```json
{
  "type": "function_call_output",
  "call_id": "call_abc123",
  "output": "{\"content\":\"...\"}"
}
```

## Structured Output Shape (`run_typed<T>`)

```json
{
  "text": {
    "format": {
      "type": "json_schema",
      "name": "TargetStruct",
      "strict": true,
      "schema": { "...": "..." }
    }
  }
}
```

## SSE Events State Machine

Handle both standard Responses API event names gracefully:
- `response.created`: capture internal response id (do not leak externally).
- `response.output_text.delta` / `response.text.delta`: emit `ModelStreamChunk::TextDelta(delta)`.
- `response.output_item.added` (`item.type == "function_call"`): initialize pending tool call buffer keyed by `output_index` or `item.id` (`call_id`, `name`, `args_buf`).
- `response.function_call_arguments.delta`: append `delta` to the active tool call's `args_buf`.
- `response.output_item.done` (`item.type == "function_call"`): finalize JSON arguments and emit `ModelStreamChunk::ToolCall(ToolCallRequest)`.
- `response.completed` / `response.done`: extract token usage (`input_tokens`, `output_tokens`) and emit `ModelStreamChunk::Usage` + finish stream.
- `response.failed` / `error`: map to scrubbed `RagoError::Provider` (strip vendor/model identifiers).

## `openai-compat` Driver Notes (vLLM / SGLang / Ollama / Azure)
- Support configurable `api_mode`: `Responses` (`/v1/responses`) or `ChatCompletions` (`/v1/chat/completions`), defaulting to `ChatCompletions` for maximum compatibility with local inference engines.
- Support custom TLS root CA certificates and `no_proxy` / allowlisted internal hosts for Air-Gapped deployments.
