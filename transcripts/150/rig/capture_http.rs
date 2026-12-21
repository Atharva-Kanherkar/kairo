// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Standalone Kairo capture probe for finding 150.
//!
//! Copy this file into `lib/frontend/llm/tests/kairo_150_capture.rs` on a clean
//! `ai-dynamo/dynamo` checkout (tested at `3eb17bdf7c466d4e995bb732046d72e126347959`)
//! and run:
//!
//! ```text
//! KAIRO_150_DIR=/path/to/kairo/transcripts/150 \
//!   cargo test -p dynamo-llm --test kairo_150_capture -- --nocapture
//! ```
//!
//! It starts Dynamo's real `HttpService` on `127.0.0.1`, sends 5 full rounds
//! of raw HTTP requests across `/v1/messages`, `/v1/responses`, and
//! `/v1/chat/completions`, records verbatim HTTP wire bytes and summary results,
//! and runs `rig/consumer_sdk.py` against the live server with the official
//! Anthropic and OpenAI Python SDKs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use dynamo_frontend_protocols::{
    Annotated,
    openai::chat_completions::NvCreateChatCompletionStreamResponse,
};
use dynamo_runtime::config::environment_names::llm::DYN_HTTP_GRACEFUL_SHUTDOWN_TIMEOUT_SECS;
use serde_json::{Value, json};
use serial_test::serial;

#[path = "common/http_harness.rs"]
mod http_harness;
#[path = "common/ports.rs"]
mod ports;
#[path = "common/scripted_chat_engine.rs"]
mod scripted_chat_engine;

use http_harness::{HarnessService, MODEL};
use scripted_chat_engine::Script;

const ENV: [(&str, Option<&str>); 1] = [(DYN_HTTP_GRACEFUL_SHUTDOWN_TIMEOUT_SECS, Some("0"))];
const RUNS: usize = 5;

fn load_sse_script(path: &Path) -> Script {
    let raw = fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let mut chunks = Vec::new();
    for line in raw.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        if data == "[DONE]" {
            continue;
        }
        let parsed: NvCreateChatCompletionStreamResponse = serde_json::from_str(data)
            .unwrap_or_else(|e| panic!("invalid chunk JSON in {}: {e}\n{data}", path.display()));
        chunks.push(Annotated::from_data(parsed));
    }
    chunks
}

fn anthropic_request(stream: bool) -> Value {
    json!({
        "model": MODEL,
        "max_tokens": 128,
        "stream": stream,
        "tools": [{
            "name": "get_weather",
            "description": "Look up the weather for a city",
            "input_schema": {
                "type": "object",
                "properties": {"city": {"type": "string"}},
                "required": ["city"]
            }
        }],
        "messages": [{"role": "user", "content": "Weather in NYC?"}]
    })
}

fn responses_request(stream: bool) -> Value {
    json!({
        "model": MODEL,
        "stream": stream,
        "tools": [{
            "type": "function",
            "name": "get_weather",
            "description": "Look up the weather for a city",
            "parameters": {
                "type": "object",
                "properties": {"city": {"type": "string"}},
                "required": ["city"]
            }
        }],
        "input": "Weather in NYC?"
    })
}

fn responses_custom_tool_request(stream: bool) -> Value {
    json!({
        "model": MODEL,
        "stream": stream,
        "tools": [{
            "type": "custom",
            "name": "run_python",
            "description": "Run Python code",
            "format": {"type": "text"}
        }],
        "input": "Print 1"
    })
}

fn chat_request(stream: bool) -> Value {
    json!({
        "model": MODEL,
        "stream": stream,
        "tools": [{
            "type": "function",
            "function": {
                "name": "get_weather",
                "description": "Look up the weather for a city",
                "parameters": {
                    "type": "object",
                    "properties": {"city": {"type": "string"}},
                    "required": ["city"]
                }
            }
        }],
        "messages": [{"role": "user", "content": "Weather in NYC?"}]
    })
}

fn format_raw_http_request(path: &str, body_bytes: &[u8]) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body_bytes.len(),
        String::from_utf8_lossy(body_bytes)
    )
}

async fn send_and_record(
    svc: &HarnessService,
    path: &str,
    body: &Value,
) -> (String, String, u16, String) {
    let body_str = serde_json::to_string(body).unwrap();
    let req_http = format_raw_http_request(path, body_str.as_bytes());
    let resp = svc
        .client
        .post(format!("{}{path}", svc.base_url))
        .header("content-type", "application/json")
        .body(body_str)
        .send()
        .await
        .unwrap_or_else(|e| panic!("POST {path} failed: {e}"));
    let status = resp.status();
    let mut header_lines = Vec::new();
    for (name, value) in resp.headers() {
        let name_str = name.as_str();
        // Keep response headers deterministic across runs; omit dynamic date if present.
        if name_str.eq_ignore_ascii_case("date") {
            continue;
        }
        header_lines.push(format!(
            "{name_str}: {}",
            value.to_str().unwrap_or("<non-utf8>")
        ));
    }
    header_lines.sort();
    let resp_body = resp.text().await.unwrap();
    let resp_http = format!(
        "HTTP/1.1 {} {}\r\n{}\r\n\r\n{}",
        status.as_u16(),
        status.canonical_reason().unwrap_or(""),
        header_lines.join("\r\n"),
        resp_body
    );
    (req_http, resp_http, status.as_u16(), resp_body)
}

fn parse_sse_json(body: &str) -> Vec<Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .collect()
}

struct CaseSpec {
    name: &'static str,
    endpoint: &'static str,
    backend_file: &'static str,
    body: Value,
    is_stream: bool,
}

#[tokio::test]
#[serial]
async fn capture_finding_150_wire_and_sdk_evidence() {
    let out_root = PathBuf::from(
        std::env::var("KAIRO_150_DIR")
            .expect("set KAIRO_150_DIR to /path/to/kairo/transcripts/150"),
    );
    let backend_dir = out_root.join("backend");
    let wire_dir = out_root.join("wire");
    let consumer_dir = out_root.join("consumer");
    fs::create_dir_all(&wire_dir).unwrap();
    fs::create_dir_all(&consumer_dir).unwrap();

    let empty_cont = load_sse_script(&backend_dir.join("empty-continuation.sse"));
    let trigger_removed = load_sse_script(&backend_dir.join("trigger-removed.sse"));
    let split_id = load_sse_script(&backend_dir.join("split-identity-empty-id.sse"));
    let custom_cont = load_sse_script(&backend_dir.join("custom-tool-empty-continuation.sse"));
    let conflicting_cont = load_sse_script(&backend_dir.join("conflicting-continuation.sse"));

    let cases = vec![
        CaseSpec {
            name: "anthropic-stream-empty-continuation",
            endpoint: "/v1/messages",
            backend_file: "empty-continuation.sse",
            body: anthropic_request(true),
            is_stream: true,
        },
        CaseSpec {
            name: "anthropic-stream-conflicting-continuation",
            endpoint: "/v1/messages",
            backend_file: "conflicting-continuation.sse",
            body: anthropic_request(true),
            is_stream: true,
        },
        CaseSpec {
            name: "anthropic-unary-empty-continuation-control",
            endpoint: "/v1/messages",
            backend_file: "empty-continuation.sse",
            body: anthropic_request(false),
            is_stream: false,
        },
        CaseSpec {
            name: "anthropic-stream-trigger-removed-control",
            endpoint: "/v1/messages",
            backend_file: "trigger-removed.sse",
            body: anthropic_request(true),
            is_stream: true,
        },
        CaseSpec {
            name: "responses-stream-empty-continuation",
            endpoint: "/v1/responses",
            backend_file: "empty-continuation.sse",
            body: responses_request(true),
            is_stream: true,
        },
        CaseSpec {
            name: "responses-stream-split-identity",
            endpoint: "/v1/responses",
            backend_file: "split-identity-empty-id.sse",
            body: responses_request(true),
            is_stream: true,
        },
        CaseSpec {
            name: "responses-stream-custom-tool-empty-continuation",
            endpoint: "/v1/responses",
            backend_file: "custom-tool-empty-continuation.sse",
            body: responses_custom_tool_request(true),
            is_stream: true,
        },
        CaseSpec {
            name: "responses-unary-empty-continuation-control",
            endpoint: "/v1/responses",
            backend_file: "empty-continuation.sse",
            body: responses_request(false),
            is_stream: false,
        },
        CaseSpec {
            name: "responses-stream-trigger-removed-control",
            endpoint: "/v1/responses",
            backend_file: "trigger-removed.sse",
            body: responses_request(true),
            is_stream: true,
        },
        CaseSpec {
            name: "chat-unary-empty-continuation-control",
            endpoint: "/v1/chat/completions",
            backend_file: "empty-continuation.sse",
            body: chat_request(false),
            is_stream: false,
        },
    ];

    let script_for = |backend_file: &str| -> Script {
        match backend_file {
            "empty-continuation.sse" => empty_cont.clone(),
            "trigger-removed.sse" => trigger_removed.clone(),
            "split-identity-empty-id.sse" => split_id.clone(),
            "custom-tool-empty-continuation.sse" => custom_cont.clone(),
            "conflicting-continuation.sse" => conflicting_cont.clone(),
            other => panic!("unknown backend script {other}"),
        }
    };

    // Queue 5 rounds of HTTP wire cases + 5 rounds of Python SDK consumer cases.
    let mut queued: Vec<Script> = Vec::new();
    for _ in 0..RUNS {
        for case in &cases {
            queued.push(script_for(case.backend_file));
        }
    }
    let sdk_schedule = [
        "empty-continuation.sse",
        "empty-continuation.sse",
        "trigger-removed.sse",
        "empty-continuation.sse",
        "split-identity-empty-id.sse",
        "empty-continuation.sse",
        "trigger-removed.sse",
    ];
    for _ in 0..RUNS {
        for backend_file in sdk_schedule {
            queued.push(script_for(backend_file));
        }
    }

    temp_env::async_with_vars(ENV, async {
        let svc = HarnessService::start(queued).await;

        let mut run_summaries = Vec::new();
        for run in 1..=RUNS {
            let mut per_case = serde_json::Map::new();
            for case in &cases {
                let (req_http, resp_http, status, body) =
                    send_and_record(&svc, case.endpoint, &case.body).await;
                assert_eq!(status, 200, "case {} returned {status}", case.name);
                if run == 1 {
                    fs::write(wire_dir.join(format!("{}-request.http", case.name)), &req_http)
                        .unwrap();
                    fs::write(
                        wire_dir.join(format!("{}-response.http", case.name)),
                        &resp_http,
                    )
                    .unwrap();
                }

                let summary = if case.endpoint == "/v1/messages" && case.is_stream {
                    let events = parse_sse_json(&body);
                    let tool_starts: Vec<Value> = events
                        .iter()
                        .filter(|e| {
                            e["type"] == "content_block_start"
                                && e["content_block"]["type"] == "tool_use"
                        })
                        .map(|e| e["content_block"].clone())
                        .collect();
                    let stop_reason = events
                        .iter()
                        .find(|e| e["type"] == "message_delta")
                        .and_then(|e| e["delta"]["stop_reason"].as_str())
                        .map(str::to_owned);
                    json!({
                        "status": status,
                        "tool_use_count": tool_starts.len(),
                        "tool_names": tool_starts.iter().filter_map(|b| b["name"].as_str()).collect::<Vec<_>>(),
                        "stop_reason": stop_reason,
                    })
                } else if case.endpoint == "/v1/messages" {
                    let parsed: Value = serde_json::from_str(&body).unwrap();
                    let tool_blocks: Vec<&Value> = parsed["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|b| b["type"] == "tool_use")
                        .collect();
                    json!({
                        "status": status,
                        "tool_use_count": tool_blocks.len(),
                        "tool_names": tool_blocks.iter().filter_map(|b| b["name"].as_str()).collect::<Vec<_>>(),
                        "stop_reason": parsed["stop_reason"],
                    })
                } else if case.endpoint == "/v1/responses" && case.is_stream {
                    let events = parse_sse_json(&body);
                    let added = events
                        .iter()
                        .find(|e| e["type"] == "response.output_item.added")
                        .map(|e| e["item"].clone());
                    let args_done = events
                        .iter()
                        .find(|e| e["type"] == "response.function_call_arguments.done")
                        .cloned();
                    let item_done = events
                        .iter()
                        .find(|e| e["type"] == "response.output_item.done")
                        .map(|e| e["item"].clone());
                    let completed_output = events
                        .iter()
                        .find(|e| e["type"] == "response.completed")
                        .and_then(|e| e["response"]["output"].as_array())
                        .cloned()
                        .unwrap_or_default();
                    json!({
                        "status": status,
                        "added_call_id": added.as_ref().and_then(|i| i["call_id"].as_str()),
                        "added_name": added.as_ref().and_then(|i| i["name"].as_str()),
                        "args_done_name": args_done.as_ref().and_then(|e| e["name"].as_str()),
                        "item_done_type": item_done.as_ref().and_then(|i| i["type"].as_str()),
                        "item_done_call_id": item_done.as_ref().and_then(|i| i["call_id"].as_str()),
                        "item_done_name": item_done.as_ref().and_then(|i| i["name"].as_str()),
                        "completed_output_count": completed_output.len(),
                        "completed_first_type": completed_output.first().and_then(|i| i["type"].as_str()),
                        "completed_first_call_id": completed_output.first().and_then(|i| i["call_id"].as_str()),
                        "completed_first_name": completed_output.first().and_then(|i| i["name"].as_str()),
                    })
                } else if case.endpoint == "/v1/responses" {
                    let parsed: Value = serde_json::from_str(&body).unwrap();
                    let output = parsed["output"].as_array().cloned().unwrap_or_default();
                    json!({
                        "status": status,
                        "output_count": output.len(),
                        "first_type": output.first().and_then(|i| i["type"].as_str()),
                        "first_call_id": output.first().and_then(|i| i["call_id"].as_str()),
                        "first_name": output.first().and_then(|i| i["name"].as_str()),
                        "first_arguments": output.first().and_then(|i| i["arguments"].as_str()),
                    })
                } else {
                    let parsed: Value = serde_json::from_str(&body).unwrap();
                    let call = &parsed["choices"][0]["message"]["tool_calls"][0];
                    json!({
                        "status": status,
                        "finish_reason": parsed["choices"][0]["finish_reason"],
                        "call_id": call["id"],
                        "name": call["function"]["name"],
                        "arguments": call["function"]["arguments"],
                    })
                };
                per_case.insert(case.name.to_string(), summary);
            }
            run_summaries.push(json!({"run": run, "cases": per_case}));
        }

        // Run the official Anthropic and OpenAI Python SDK consumer probe live against this server.
        let consumer_script = out_root.join("rig/consumer_sdk.py");
        let ledger_path = consumer_dir.join("consumer-ledger.jsonl");
        let base_url = svc.base_url.clone();
        let sdk_output = tokio::task::spawn_blocking(move || {
            Command::new("python3")
                .arg(&consumer_script)
                .arg(&base_url)
                .arg(RUNS.to_string())
                .arg(&ledger_path)
                .output()
                .expect("failed to execute consumer_sdk.py")
        })
        .await
        .unwrap();
        assert!(
            sdk_output.status.success(),
            "consumer_sdk.py failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&sdk_output.stdout),
            String::from_utf8_lossy(&sdk_output.stderr)
        );
        let sdk_summary: Value = serde_json::from_slice(&sdk_output.stdout)
            .expect("consumer_sdk.py printed invalid JSON");

        let results = json!({
            "runs_per_case": RUNS,
            "runs": run_summaries,
            "sdk_consumer_summary": sdk_summary,
        });
        fs::write(
            wire_dir.join("results.json"),
            serde_json::to_string_pretty(&results).unwrap() + "\n",
        )
        .unwrap();

        assert_eq!(svc.engine.remaining_scripts().await, 0);
        println!(
            "{}",
            serde_json::to_string_pretty(&results["sdk_consumer_summary"]).unwrap()
        );
        svc.shutdown().await;
    })
    .await;
}
