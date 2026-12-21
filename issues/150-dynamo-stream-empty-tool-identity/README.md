# 150, Dynamo streaming `/v1/messages` and `/v1/responses` overwrite established tool-call identity on empty continuation chunks, dropping Anthropic `tool_use` as `end_turn` and blanking Responses `call_id` and `name`

- **Upstream**: [ai-dynamo/dynamo](https://github.com/ai-dynamo/dynamo), no matching issue or pull request. Classification: `novel` as of 2026-12-21. Search terms run on 2026-12-21 against open and closed issues and pull requests in `ai-dynamo/dynamo`: `AnthropicStreamConverter`, `ResponseStreamConverter`, `tool_call_merge`, `"empty" tool_call`, `"continuation" tool`, `stream_converter`, `stop_reason tool_use`. Closest related work is open PR [#20088](https://github.com/ai-dynamo/dynamo/pull/20088) (`allowed_tools.rs` ID change after approval on `/v1/chat/completions`), merged PR [#13986](https://github.com/ai-dynamo/dynamo/pull/13986) (which introduced `merge_tool_call_chunk`'s first-non-empty-wins rule for `DeltaAggregator` and `tool_call_dispatch`), and merged PR [#17068](https://github.com/ai-dynamo/dynamo/pull/17068) (which added `custom_tools.rs` empty-continuation guards). None of those touch `AnthropicStreamConverter` or `ResponseStreamConverter`.
- **Tool under test**: NVIDIA Dynamo frontend (`dynamo-llm` `HttpService`, `dynamo-frontend-protocols`), unmodified `main` at commit `3eb17bdf7c466d4e995bb732046d72e126347959` (2026-12-21 00:23:15 UTC).
- **Reproduced**: 2026-12-21 UTC, macOS arm64, CPU-only, Rust `1.96.0`, Python `3.9.6`, `anthropic==0.125.0`, `openai==2.48.0`. Real `dynamo_llm::http::service::service_v2::HttpService` listening on `127.0.0.1` with deterministic `ScriptedChatEngine` feeding OpenAI Chat Completions chunk streams.
- **Result**: **5/5** on every case across 10 HTTP cells (50 exchanges) and 7 live SDK cells (35 runs). On the exact same backend chunk stream carrying `id: ""` and `function.name: ""` on chunk 2:
  - Streaming `/v1/messages` drops the `tool_use` block completely and returns HTTP 200 with `stop_reason: "end_turn"` (**5/5**; `anthropic==0.125.0` executes **0/5** tools).
  - Non-streaming `/v1/messages` on the same server returns `tool_use` (`get_weather({"city":"NYC"})`) with `stop_reason: "tool_use"` (**5/5**; `anthropic==0.125.0` executes **5/5** tools).
  - Streaming `/v1/responses` announces `call_id: "call-1", name: "get_weather"` in `response.output_item.added`, then blanks `name: ""` in `response.function_call_arguments.done` and blanks both `call_id: ""` and `name: ""` in `response.output_item.done` and `response.completed` (**5/5**; `openai==2.48.0` executes **0/5** tools). Split-identity streams drop the call entirely (`output: []`, **5/5**; **0/5** tools). Deferred custom tools (`type: "custom"`) are corrupted into `function_call` with `call_id: ""`, `name: ""` (**5/5**).
  - Non-streaming `/v1/responses` and `/v1/chat/completions` on the same server preserve `call_id: "call-1"`, `name: "get_weather"`, and `arguments: "{\"city\":\"NYC\"}"` (**5/5**; `openai==2.48.0` executes **5/5** tools).
  - Removing only `"id": ""` and `"name": ""` from chunk 2 makes both streaming `/v1/messages` and streaming `/v1/responses` succeed **5/5** (and **5/5** SDK tool executions).

## What breaks

OpenAI-compatible streaming backends and custom `--dyn-chat-processor` / `ModelInput::Text` workers frequently emit empty string placeholders (`"id": ""`, `"function": {"name": ""}`) on tool-call continuation deltas instead of omitting those keys. Dynamo's own codebase already treats empty continuation fields as producer no-ops in four places:

- `lib/frontend/protocols/src/openai/chat_completions/tool_call_merge.rs:81-130` (`merge_tool_call_chunk`, used by `DeltaAggregator` for all non-streaming endpoints and by `tool_call_dispatch`)
- `lib/frontend/protocols/src/openai/chat_completions/custom_tools.rs:145-167` (`// Empty continuation fields must not erase a known identity.`)
- `lib/frontend/protocols/src/openai/chat_completions/allowed_tools.rs:235-239` (`.filter(|name| !name.is_empty())`)
- `components/src/dynamo/frontend/prepost.py:1779,1789` (`if incoming.id and not existing.id: ...`)

Neither `AnthropicStreamConverter` nor `ResponseStreamConverter` applies that rule. Both assign `id` and `name` unconditionally on `Some(...)`:

1. **Streaming `/v1/messages` (`AnthropicStreamConverter`)**: Chunk 2 overwrites `state.backend_id = ""` and `state.name = ""`. At finish, `ToolCallState::is_emit_ready()` (`!backend_id.is_empty() && !name.is_empty()`) evaluates to `false`, so `drain_buffered_tool_events` silently drops the entire `tool_use` block. Line 401 then sees zero emitted `tool_use` blocks and rewrites `stop_reason` from `tool_use` to `end_turn`. The client receives HTTP 200, zero content blocks, and `stop_reason: "end_turn"`. An Anthropic agent loop halts thinking the assistant returned an empty final message. If a continuation carries a conflicting non-empty `id`/`name`, the converter also uses last-wins instead of first-non-empty-wins, invoking the later name with earlier arguments and minting a different `toolu_` ID than unary aggregation and request traces.
2. **Streaming `/v1/responses` (`ResponseStreamConverter`)**: Chunk 1 emits `response.output_item.added` with `call_id: "call-1"` and `name: "get_weather"`. Chunk 2 overwrites `call_id = ""`, `backend_name = ""`, `name = ""`, `namespace = None`, `custom = false`, `search = false`, and `is_allowed`. Consequently `response.function_call_arguments.done` emits `"name":""`, and both `response.output_item.done` and `response.completed` emit `"call_id":"","name":""`. When identity is split across chunks (`id` on chunk 1, `id: ""` + `name` on chunk 2), `call_id` is erased before `has_identity()` ever becomes true, so `response.completed` emits `"output":[]`. When a deferred custom tool (`type: "custom"`) gets an empty continuation chunk, `custom` flips to `false` and the output item is emitted as a `function_call` with blank `call_id`/`name` and raw JSON wrapper arguments instead of `custom_tool_call`.
3. **Adjacent gap in `merge_tool_call_chunk`**: `tool_call_merge.rs:101-103` checks `if custom.name.is_none()` without filtering `Some("")` or reporting conflicts on `custom.name`, unlike `id` and `function.name` in the same function.

Who it hurts: any Anthropic or Responses streaming agent client (Claude Code, Anthropic SDK, OpenAI Responses SDK, Codex-style tool loops) connected to Dynamo's `/v1/messages` or `/v1/responses` endpoints when the underlying chat backend or custom chat processor emits empty-string placeholders on tool-call continuation chunks.

Measured versus inferred: all 50 HTTP wire exchanges across `/v1/messages`, `/v1/responses`, and `/v1/chat/completions`, plus all 35 live `anthropic==0.125.0` and `openai==2.48.0` SDK runs showing 0/5 tool executions on the streaming bug paths versus 5/5 on unary and trigger-removed controls, are **measured**. Frequency across specific external chat processors or third-party OpenAI-compatible workers is **inferred** from the producer behavior Dynamo's own `tool_call_merge.rs` and `custom_tools.rs` already guard against.

## Wire evidence

All raw captures are under `transcripts/150/`:

- `backend/empty-continuation.sse`: upstream chunk 1 establishes `id: "call-1"`, `name: "get_weather"`, `arguments: "{\"city\":"`; chunk 2 sends `id: ""`, `name: ""`, `arguments: "\"NYC\"}"`; chunk 3 finishes with `finish_reason: "tool_calls"`.
- `backend/trigger-removed.sse`: identical except chunk 2 omits `id` and `name`.
- `backend/split-identity-empty-id.sse`: chunk 1 carries `id: "call-1"` without `name`; chunk 2 carries `id: ""` and `name: "get_weather"`.
- `backend/custom-tool-empty-continuation.sse`: custom tool `run_python` followed by `id: ""`, `name: ""`.
- `backend/conflicting-continuation.sse`: chunk 1 establishes `id: "call-1"`, `name: "get_weather"`; chunk 2 sends `id: "call-2"`, `name: "other_tool"`.

### Bug case 1: Streaming `/v1/messages` (`wire/anthropic-stream-empty-continuation-response.http`)

```text
HTTP/1.1 200 OK
content-type: text/event-stream

event: message_start
data: {"type":"message_start","message":{"id":"msg_7ba60fae7e824dbd83de676440a8ec5b","type":"message","role":"assistant","content":[],"model":"harness-model","stop_reason":null,"stop_sequence":null,...}}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"input_tokens":24,"output_tokens":10,"cache_creation_input_tokens":0}}

event: message_stop
data: {"type":"message_stop"}
```

Zero `tool_use` blocks; `stop_reason` silently downgraded to `"end_turn"`.

### Control 1A: Non-streaming `/v1/messages` on the exact same chunk stream (`wire/anthropic-unary-empty-continuation-control-response.http`)

```json
{"id":"msg_a41f161f7b8f420d8f1b8987ff3adabe","type":"message","role":"assistant","content":[{"type":"tool_use","id":"toolu_bee077508b796eb69092da9b5ed0887f","name":"get_weather","input":{"city":"NYC"}}],"model":"harness-model","stop_reason":"tool_use","stop_sequence":null,"usage":{"input_tokens":24,"output_tokens":10,"cache_creation_input_tokens":0}}
```

### Bug case 2: Streaming `/v1/responses` (`wire/responses-stream-empty-continuation-response.http`)

```text
event: response.output_item.added
data: {"type":"response.output_item.added","sequence_number":2,"output_index":0,"item":{"type":"function_call","arguments":"","call_id":"call-1","name":"get_weather","id":"fc_7f88d05e9bda4290b66e798b5077e0be","status":"in_progress"}}

event: response.function_call_arguments.done
data: {"type":"response.function_call_arguments.done","name":"","sequence_number":5,"item_id":"fc_7f88d05e9bda4290b66e798b5077e0be","output_index":0,"arguments":"{\"city\":\"NYC\"}"}

event: response.output_item.done
data: {"type":"response.output_item.done","sequence_number":6,"output_index":0,"item":{"type":"function_call","arguments":"{\"city\":\"NYC\"}","call_id":"","name":"","id":"fc_7f88d05e9bda4290b66e798b5077e0be","status":"completed"}}

event: response.completed
data: {"type":"response.completed","sequence_number":7,"response":{...,"output":[{"type":"function_call","arguments":"{\"city\":\"NYC\"}","call_id":"","name":"","id":"fc_7f88d05e9bda4290b66e798b5077e0be","status":"completed"}],...}}
```

### Summary matrix (`wire/results.json` and `consumer/consumer-ledger.jsonl`)

| Case | Endpoint / mode | Backend script | Wire result (5/5) | Live SDK tool runs |
|---|---|---|---|---|
| Anthropic stream bug | `POST /v1/messages`, `stream: true` | `empty-continuation.sse` | 0 `tool_use`, `stop_reason: "end_turn"` | 0/5 (`anthropic==0.125.0`) |
| Anthropic conflict bug | `POST /v1/messages`, `stream: true` | `conflicting-continuation.sse` | `name: "other_tool"` (last-wins) | not run |
| Anthropic unary control | `POST /v1/messages`, `stream: false` | `empty-continuation.sse` | 1 `tool_use` `get_weather`, `stop_reason: "tool_use"` | 5/5 (`anthropic==0.125.0`) |
| Anthropic trigger-removed control | `POST /v1/messages`, `stream: true` | `trigger-removed.sse` | 1 `tool_use` `get_weather`, `stop_reason: "tool_use"` | 5/5 (`anthropic==0.125.0`) |
| Responses stream bug | `POST /v1/responses`, `stream: true` | `empty-continuation.sse` | `args.done` `name: ""`; `item.done` & `completed` `call_id: ""`, `name: ""` | 0/5 (`openai==2.48.0`) |
| Responses split-identity bug | `POST /v1/responses`, `stream: true` | `split-identity-empty-id.sse` | `completed.output: []` (dropped) | 0/5 (`openai==2.48.0`) |
| Responses custom-tool bug | `POST /v1/responses`, `stream: true` | `custom-tool-empty-continuation.sse` | `type: "function_call"`, `call_id: ""`, `name: ""` | not run |
| Responses unary control | `POST /v1/responses`, `stream: false` | `empty-continuation.sse` | `function_call`, `call_id: "call-1"`, `name: "get_weather"` | 5/5 (`openai==2.48.0`) |
| Responses trigger-removed control | `POST /v1/responses`, `stream: true` | `trigger-removed.sse` | all events carry `call_id: "call-1"`, `name: "get_weather"` | 5/5 (`openai==2.48.0`) |
| Chat Completions unary control | `POST /v1/chat/completions`, `stream: false` | `empty-continuation.sse` | `tool_calls[0]` `id: "call-1"`, `name: "get_weather"` | not run |

## Root cause

In unmodified `ai-dynamo/dynamo` at `3eb17bdf7c466d4e995bb732046d72e126347959`:

1. `lib/frontend/protocols/src/anthropic/stream_converter.rs:198-204` (`AnthropicStreamConverter::record_tool_call`):
   ```rust
   if let Some(id) = &tool_call.id {
       state.backend_id = id.clone();
   }
   if let Some(function) = &tool_call.function {
       if let Some(name) = &function.name {
           state.name = name.clone();
       }
   ```
   Unconditionally overwrites `backend_id` and `name` with `""` (or a later conflicting value), flipping `is_emit_ready()` (`!backend_id.is_empty() && !name.is_empty()`) to `false`, causing `drain_buffered_tool_events` to drop the call and line 401 to downgrade `stop_reason` to `EndTurn`.
2. `lib/frontend/protocols/src/openai/responses/stream_converter.rs:670-674` and `884-902` (`ResponseStreamConverter::append_chunk_events`):
   ```rust
   if let Some(id) = &tc.id {
       self.function_call_items[tc_index].call_id = id.clone();
   }
   if let Some(func) = &tc.function {
       if let Some(name) = &func.name {
           self.function_call_items[tc_index].is_allowed = ...;
           self.function_call_items[tc_index].backend_name = name.clone();
           self.function_call_items[tc_index].custom = self.params.tool_identity(name).2;
           ...
   ```
   Unconditionally overwrites `call_id`, `backend_name`, `name`, `namespace`, `custom`, `search`, and `is_allowed` (and line 673 does the same to `call_id` before boundary flushes).

By contrast, `DeltaAggregator` (which powers non-streaming `/v1/messages`, `/v1/responses`, and `/v1/chat/completions`) routes every chunk through `merge_tool_call_chunk` (`lib/frontend/protocols/src/openai/chat_completions/tool_call_merge.rs:85-130`), which implements first-non-empty-wins and explicitly treats `Some("")` as a producer no-op.

## Bug or not

- **Is the expected behavior really the spec?** Yes. Dynamo's own `tool_call_merge.rs` (lines 81-130 and tests `empty_later_identity_value_is_not_a_conflict`, `empty_established_identity_value_is_replaced_by_the_real_one`), `custom_tools.rs:145`, `allowed_tools.rs:235-239`, and `prepost.py:1779,1789` all specify that empty continuation fields must not erase established tool-call identity and that first non-empty identity wins. Non-streaming `/v1/messages` and `/v1/responses` on the exact same Dynamo binary preserve the tool call; streaming on the same binary destroys it.
- **Have maintainers already ruled on it?** No. Prior PRs (#13986, #17068, #20088) enforce this exact invariant on Chat Completions aggregation, `tool_call_dispatch`, `custom_tools`, and `allowed_tools`; no ruling excludes Anthropic or Responses stream converters.
- **Is the trigger supported usage?** Yes. Standard `POST /v1/messages` and `POST /v1/responses` requests with `stream: true` and ordinary function or custom tool definitions against default `HttpService` settings.
- **Is a real boundary crossed?** Not a disclosure claim; the violated contract is streaming-versus-unary tool-call preservation across `/v1/messages` and `/v1/responses`, with measured 0/5 vs 5/5 tool execution failure in the official Anthropic and OpenAI Python SDKs.
- **What fix would a maintainer ship?** Apply `merge_tool_call_chunk`'s first-non-empty-wins rule in `AnthropicStreamConverter::record_tool_call` and `ResponseStreamConverter::append_chunk_events` so empty or later continuation `id`/`name` values never overwrite an already-established identity (and mirror the empty/conflict check for `custom.name` in `merge_tool_call_chunk`).

Label: `bug`.

## Test

- Checker: `stream_tool_call_identity_preserved` in `crates/harness/src/checks.rs`. Reconstructs expected tool calls from any upstream OpenAI Chat Completions SSE stream using first-non-empty-wins for `id`/`name` and concatenated `arguments`, then verifies that an Anthropic Messages or OpenAI Responses output (JSON or SSE) preserves every tool call's identity, name, arguments, and terminal status (`tool_use` on Anthropic; non-empty matching `call_id` and `name` across `function_call_arguments.done`, `output_item.done`, and `response.completed` on Responses).
- Conformance tests in `crates/harness/tests/conformance.rs`:
  - `dynamo_anthropic_stream_empty_continuation_drops_tool_use_violation`
  - `dynamo_anthropic_stream_conflicting_continuation_overwrites_name_violation`
  - `dynamo_anthropic_unary_and_trigger_removed_controls_conformant`
  - `dynamo_responses_stream_empty_continuation_blanks_identity_violation`
  - `dynamo_responses_stream_split_identity_drops_call_violation`
  - `dynamo_responses_stream_custom_tool_empty_continuation_violation`
  - `dynamo_responses_unary_and_trigger_removed_controls_conformant`
  - `dynamo_stream_empty_tool_identity_matrix_and_sdk_consumer_5_of_5`

## Reproduce

See `transcripts/150/README.md` for clean-checkout commands. Short form against `ai-dynamo/dynamo` at `3eb17bdf7c466d4e995bb732046d72e126347959`:

```bash
cp transcripts/150/rig/capture_http.rs /path/to/dynamo/lib/frontend/llm/tests/kairo_150_capture.rs
cd /path/to/dynamo
KAIRO_150_DIR=/path/to/kairo/transcripts/150 \
  cargo test -p dynamo-llm --test kairo_150_capture -- --nocapture
rm -f lib/frontend/llm/tests/kairo_150_capture.rs
```

## What was not verified

- No live GPU model (vLLM, SGLang, or TRT-LLM) was run. The capture feeds deterministic OpenAI Chat Completions chunk streams through Dynamo's real `ScriptedChatEngine` and `HttpService`, isolating the frontend stream converters without model nondeterminism.
- Downstream multi-turn replay after the corrupted turn was not executed; first-turn SDK tool dispatch already fails 5/5 (0 tool executions) on the streaming bug paths and succeeds 5/5 on both controls.
