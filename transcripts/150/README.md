# Transcripts 150: Dynamo streaming empty tool-call identity continuation

Verbatim captures from unmodified `ai-dynamo/dynamo` `main` commit
`3eb17bdf7c466d4e995bb732046d72e126347959` (2026-12-21 UTC) running
`dynamo_llm::http::service::service_v2::HttpService` on `127.0.0.1` with
`ScriptedChatEngine`, plus live consumer runs using `anthropic==0.125.0` and
`openai==2.48.0` on Python 3.9.6 (macOS arm64, CPU-only, no API keys).

## Directory layout

- `backend/`: deterministic OpenAI Chat Completions chunk streams fed into
  Dynamo's `ScriptedChatEngine`:
  - `empty-continuation.sse`: chunk 1 establishes `id: "call-1"`,
    `function.name: "get_weather"`; chunk 2 sends `id: ""`, `function.name: ""`
    with the closing argument fragment.
  - `trigger-removed.sse`: identical except chunk 2 omits `id` and `name`.
  - `split-identity-empty-id.sse`: chunk 1 carries `id: "call-1"` without
    `name`; chunk 2 carries `id: ""` and `name: "get_weather"`.
  - `custom-tool-empty-continuation.sse`: deferred custom tool `run_python`
    followed by `id: ""`, `function.name: ""`.
  - `conflicting-continuation.sse`: chunk 1 establishes `id: "call-1"`,
    `function.name: "get_weather"`; chunk 2 sends `id: "call-2"`,
    `function.name: "other_tool"`.
- `wire/`: verbatim HTTP/1.1 request and response wire bytes for run 1 of each
  case (`*-request.http`, `*-response.http`) plus `results.json` covering all
  5 runs per case (50 HTTP exchanges) and the 35 live SDK consumer runs.
- `consumer/consumer-ledger.jsonl`: per-run execution ledger from live
  `anthropic==0.125.0` and `openai==2.48.0` SDK calls against the same running
  Dynamo `HttpService`.
- `rig/capture_http.rs`: standalone Rust integration test that starts Dynamo's
  real `HttpService`, records all HTTP wire transcripts, and invokes
  `rig/consumer_sdk.py` live against it.
- `rig/consumer_sdk.py`: minimal Anthropic/OpenAI tool-dispatch agent consumer.

## Reproduce from a clean Dynamo checkout

```bash
git clone --depth 1 https://github.com/ai-dynamo/dynamo /tmp/dynamo-150
cd /tmp/dynamo-150
git fetch --depth 1 origin 3eb17bdf7c466d4e995bb732046d72e126347959
git checkout 3eb17bdf7c466d4e995bb732046d72e126347959
cp /path/to/kairo/transcripts/150/rig/capture_http.rs lib/frontend/llm/tests/kairo_150_capture.rs
KAIRO_150_DIR=/path/to/kairo/transcripts/150 \
  cargo test -p dynamo-llm --test kairo_150_capture -- --nocapture
rm -f lib/frontend/llm/tests/kairo_150_capture.rs
```
