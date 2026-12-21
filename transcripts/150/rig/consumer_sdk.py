#!/usr/bin/env python3
"""Consumer-boundary probe using official Anthropic and OpenAI Python SDKs.

Connects to a live Dynamo HttpService started by capture_http.rs and executes
the same minimal agent tool-dispatch loop across bug and control cases.
"""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path
from typing import Any

import anthropic
import openai

MODEL = "harness-model"

ANTHROPIC_TOOLS = [
    {
        "name": "get_weather",
        "description": "Look up the weather for a city",
        "input_schema": {
            "type": "object",
            "properties": {"city": {"type": "string"}},
            "required": ["city"],
        },
    }
]

RESPONSES_TOOLS = [
    {
        "type": "function",
        "name": "get_weather",
        "description": "Look up the weather for a city",
        "parameters": {
            "type": "object",
            "properties": {"city": {"type": "string"}},
            "required": ["city"],
        },
    }
]


def dispatch_tool(name: str, args: dict[str, Any], call_id: str) -> tuple[bool, str]:
    if not call_id:
        return False, "missing call_id"
    if name != "get_weather":
        return False, f"unknown tool {name!r}"
    city = args.get("city")
    if city != "NYC":
        return False, f"unexpected city {city!r}"
    return True, "sunny 72F"


def run_anthropic_case(client: anthropic.Anthropic, stream: bool) -> dict[str, Any]:
    kwargs = {
        "model": MODEL,
        "max_tokens": 128,
        "tools": ANTHROPIC_TOOLS,
        "messages": [{"role": "user", "content": "Weather in NYC?"}],
    }
    if stream:
        with client.messages.stream(**kwargs) as s:
            msg = s.get_final_message()
    else:
        msg = client.messages.create(**kwargs)

    tool_blocks = [b for b in msg.content if getattr(b, "type", None) == "tool_use"]
    executed = 0
    errors: list[str] = []
    dispatched_calls: list[dict[str, Any]] = []
    if msg.stop_reason == "tool_use":
        for block in tool_blocks:
            ok, detail = dispatch_tool(block.name, dict(block.input), block.id)
            dispatched_calls.append(
                {
                    "id": block.id,
                    "name": block.name,
                    "input": block.input,
                    "ok": ok,
                    "detail": detail,
                }
            )
            if ok:
                executed += 1
            else:
                errors.append(detail)
    else:
        errors.append(f"agent loop halted: stop_reason={msg.stop_reason!r}, tool_blocks={len(tool_blocks)}")

    return {
        "sdk": f"anthropic=={anthropic.__version__}",
        "stream": stream,
        "stop_reason": msg.stop_reason,
        "content_types": [getattr(b, "type", None) for b in msg.content],
        "tool_executions": executed,
        "dispatched_calls": dispatched_calls,
        "errors": errors,
    }


def run_responses_case(client: openai.OpenAI, stream: bool) -> dict[str, Any]:
    kwargs: dict[str, Any] = {
        "model": MODEL,
        "input": "Weather in NYC?",
        "tools": RESPONSES_TOOLS,
    }
    if stream:
        with client.responses.stream(**kwargs) as s:
            resp = s.get_final_response()
    else:
        resp = client.responses.create(**kwargs)

    fn_items = [item for item in resp.output if getattr(item, "type", None) == "function_call"]
    executed = 0
    errors: list[str] = []
    dispatched_calls: list[dict[str, Any]] = []
    if not fn_items:
        errors.append("agent loop halted: no function_call items in response.output")
    for item in fn_items:
        try:
            parsed_args = json.loads(item.arguments) if item.arguments else {}
        except json.JSONDecodeError as exc:
            parsed_args = {}
            errors.append(f"invalid json arguments: {exc}")
        ok, detail = dispatch_tool(item.name, parsed_args, item.call_id)
        dispatched_calls.append(
            {
                "call_id": item.call_id,
                "name": item.name,
                "arguments": item.arguments,
                "ok": ok,
                "detail": detail,
            }
        )
        if ok:
            executed += 1
        else:
            errors.append(detail)

    return {
        "sdk": f"openai=={openai.__version__}",
        "stream": stream,
        "status": resp.status,
        "output_types": [getattr(item, "type", None) for item in resp.output],
        "tool_executions": executed,
        "dispatched_calls": dispatched_calls,
        "errors": errors,
    }


def main() -> int:
    if len(sys.argv) != 4:
        print(
            f"usage: {sys.argv[0]} <base_url> <runs_per_case> <out_jsonl>",
            file=sys.stderr,
        )
        return 2

    base_url = sys.argv[1].rstrip("/")
    runs = int(sys.argv[2])
    out_path = Path(sys.argv[3])
    out_path.parent.mkdir(parents=True, exist_ok=True)

    # Clear proxy env vars so loopback traffic always reaches the local server directly.
    for key in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"):
        os.environ.pop(key, None)

    anthropic_client = anthropic.Anthropic(
        base_url=base_url,
        api_key="kairo-local-test",
        max_retries=0,
    )
    openai_client = openai.OpenAI(
        base_url=f"{base_url}/v1",
        api_key="kairo-local-test",
        max_retries=0,
    )

    # Order must match the scripts queued in capture_http.rs.
    schedule = [
        ("anthropic_stream_empty_continuation", "anthropic", True),
        ("anthropic_unary_empty_continuation_control", "anthropic", False),
        ("anthropic_stream_trigger_removed_control", "anthropic", True),
        ("responses_stream_empty_continuation", "responses", True),
        ("responses_stream_split_identity", "responses", True),
        ("responses_unary_empty_continuation_control", "responses", False),
        ("responses_stream_trigger_removed_control", "responses", True),
    ]

    records: list[dict[str, Any]] = []
    for run in range(1, runs + 1):
        for case_name, dialect, stream in schedule:
            if dialect == "anthropic":
                outcome = run_anthropic_case(anthropic_client, stream=stream)
            else:
                outcome = run_responses_case(openai_client, stream=stream)
            records.append({"run": run, "case": case_name, **outcome})

    with out_path.open("w", encoding="utf-8") as fh:
        for rec in records:
            fh.write(json.dumps(rec) + "\n")

    summary: dict[str, dict[str, int]] = {}
    for rec in records:
        bucket = summary.setdefault(rec["case"], {"runs": 0, "tool_executions": 0})
        bucket["runs"] += 1
        bucket["tool_executions"] += rec["tool_executions"]
    print(json.dumps(summary, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
