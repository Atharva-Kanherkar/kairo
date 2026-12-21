//! Conformance checkers. Each one encodes an invariant that a lossless
//! tool-call translation MUST satisfy, and runs against recorded wire bytes.
//!
//! A checker returns [`Verdict::Conformant`] when the invariant holds and
//! [`Verdict::Violation`] (with a human-readable reason) when it does not.
//! Run against a buggy gateway's recorded transcript, the checker reports the
//! violation; run against a correct implementation, it reports conformance.
//! Same checkers, both directions.

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Conformant,
    Violation(String),
}

#[derive(Clone, Copy)]
pub enum FunctionToolFormat {
    OpenAiResponses,
    OpenAiChat,
}

impl Verdict {
    pub fn is_conformant(&self) -> bool {
        matches!(self, Verdict::Conformant)
    }
}

/// Parse an SSE body into the JSON payload of each `data:` line, skipping
/// `data: [DONE]` and any `event:` lines. Malformed data lines are ignored.
fn sse_data_json(body: &str) -> Vec<Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .collect()
}

/// Invariant (bug 002a, 001): if a streamed Anthropic response contains a
/// `tool_use` block, the terminal `stop_reason` MUST be `tool_use`. A tool
/// call finished as `end_turn`/`stop` makes agent loops halt without running
/// the tool.
pub fn anthropic_toolcall_stop_reason(sse: &str) -> Verdict {
    let events = sse_data_json(sse);
    let has_tool_use = events.iter().any(|e| {
        e.get("type").and_then(Value::as_str) == Some("content_block_start")
            && e.pointer("/content_block/type").and_then(Value::as_str) == Some("tool_use")
    });
    if !has_tool_use {
        return Verdict::Conformant; // nothing to check
    }
    let stop_reason = events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("message_delta"))
        .find_map(|e| {
            e.pointer("/delta/stop_reason")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    match stop_reason.as_deref() {
        Some("tool_use") => Verdict::Conformant,
        other => Verdict::Violation(format!(
            "tool_use block present but stop_reason is {other:?}, expected \"tool_use\""
        )),
    }
}

/// Invariant (bug 076): a streamed Anthropic turn the upstream safety-filtered
/// must terminate with the same safety `stop_reason` the scenario demands.
/// `expected` is the refusal-family reason for the filtered turn (e.g.
/// "refusal"); any other terminal reason, including a clean `end_turn` or a
/// missing terminal, means the transport decided the safety verdict instead
/// of the upstream signal.
pub fn anthropic_stream_safety_stop_reason(sse: &str, expected: &str) -> Verdict {
    let events = sse_data_json(sse);
    let stop_reason = events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("message_delta"))
        .find_map(|e| {
            e.pointer("/delta/stop_reason")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    match stop_reason {
        Some(reason) if reason == expected => Verdict::Conformant,
        other => Verdict::Violation(format!(
            "stream terminal stop_reason is {other:?}, expected {expected:?}"
        )),
    }
}

/// Invariant (bug 002a): if an OpenAI chat stream emits any `tool_calls`
/// delta, the terminal `finish_reason` MUST be `tool_calls`, not `stop`.
pub fn openai_stream_finish_reason(sse: &str) -> Verdict {
    let chunks = sse_data_json(sse);
    let has_toolcall_delta = chunks.iter().any(|c| {
        c.pointer("/choices/0/delta/tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    });
    if !has_toolcall_delta {
        return Verdict::Conformant;
    }
    let finish = chunks
        .iter()
        .filter_map(|c| {
            c.pointer("/choices/0/finish_reason")
                .and_then(Value::as_str)
        })
        .next_back()
        .map(str::to_owned);
    match finish.as_deref() {
        Some("tool_calls") => Verdict::Conformant,
        other => Verdict::Violation(format!(
            "tool_calls delta present but finish_reason is {other:?}, expected \"tool_calls\""
        )),
    }
}

/// Invariant (bug 088): in an OpenAI Chat Completions SSE stream, a
/// `tool_calls[]` entry never carries an explicit JSON `null` for `type`.
///
/// `type` is a discriminated-union tag, not an ordinary optional string.
/// Streaming accumulators treat it as last-write-wins rather than
/// merge-if-present, so a `null` in a continuation delta *erases* the
/// `"function"` announced by the opening delta instead of being ignored. The
/// openai-python accumulator asserts on the result and the agent loop never
/// receives a completion.
///
/// The delta must either omit the key or repeat `"function"`. An absent key is
/// not the same wire value as an explicit null, which is the whole defect.
pub fn openai_stream_toolcall_type_never_null(sse: &str) -> Verdict {
    let mut offenders = Vec::new();
    for (i, chunk) in sse_data_json(sse).iter().enumerate() {
        let Some(calls) = chunk
            .pointer("/choices/0/delta/tool_calls")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for (j, call) in calls.iter().enumerate() {
            if call.get("type").is_some_and(Value::is_null) {
                offenders.push(format!("chunk {i} tool_calls[{j}]"));
            }
        }
    }
    if offenders.is_empty() {
        return Verdict::Conformant;
    }
    Verdict::Violation(format!(
        "tool_calls[].type is an explicit null at {} position(s): {}; \
         a union tag must be absent or \"function\", never null",
        offenders.len(),
        offenders.join(", ")
    ))
}

/// Invariant (bug 091): in an Anthropic Messages SSE stream, a content block
/// index is opened exactly once, and one upstream tool call yields exactly one
/// `tool_use` block.
///
/// Two rules, both required by the Messages streaming contract:
///
/// 1. `content_block_start` at a given `index` appears at most once. Clients
///    key partial state by index, so a second start at a used index either
///    overwrites the accumulated tool input or re-opens a closed block.
/// 2. A tool call is not split across two blocks. If `tool_use` blocks `A` and
///    `B` share an id, the arguments were streamed as two separate
///    `input_json_delta` runs that a client concatenates into two objects
///    instead of one, and the tool is invoked twice with a truncated argument
///    each time.
///
/// Rule 2 is checked by tool-call id, not by position, so an unrelated tool
/// call elsewhere in the stream cannot mask a split, and a stream that carries
/// several distinct calls still conforms.
pub fn anthropic_stream_block_lifecycle(sse: &str) -> Verdict {
    let mut opened: BTreeMap<u64, String> = BTreeMap::new();
    let mut closed: BTreeSet<u64> = BTreeSet::new();
    // Tool-call id -> how many distinct `tool_use` blocks carried it.
    let mut tool_blocks: BTreeMap<String, usize> = BTreeMap::new();
    // Tool-call id -> concatenated partial_json, to report a split precisely.
    let mut partials: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut offenders: Vec<String> = Vec::new();

    for line in sse.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        if data == "[DONE]" {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(raw_index) = event.get("index").and_then(Value::as_u64) else {
            continue;
        };
        match kind {
            "content_block_start" => {
                match opened.entry(raw_index) {
                    std::collections::btree_map::Entry::Occupied(prior) => {
                        offenders.push(format!(
                            "index {raw_index} opened twice (first as {:?}, again as {:?})",
                            prior.get(),
                            block_label(&event)
                        ));
                    }
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        if closed.contains(&raw_index) {
                            offenders.push(format!(
                                "index {raw_index} reopened after content_block_stop"
                            ));
                        } else {
                            slot.insert(block_label(&event));
                        }
                    }
                }
                // Record every `tool_use` block, including a duplicate at a reused
                // index, so the split rule below can also fire. Skipping it here
                // would let one defect mask the other.
                let block = event.get("content_block");
                if block.and_then(|b| b.get("type")).and_then(Value::as_str) == Some("tool_use") {
                    let id = block
                        .and_then(|b| b.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    *tool_blocks.entry(id.clone()).or_default() += 1;
                    partials.entry(id).or_default();
                }
            }
            "content_block_delta" => {
                let id = opened.get(&raw_index).cloned().unwrap_or_default();
                if let Some(delta) = event.get("delta") {
                    if delta.get("type").and_then(Value::as_str) == Some("input_json_delta") {
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                            if let Some(bucket) = partials.get_mut(&id) {
                                bucket.push(partial.to_owned());
                            }
                        }
                    }
                }
            }
            "content_block_stop" => {
                closed.insert(raw_index);
            }
            _ => {}
        }
    }

    for (id, count) in &tool_blocks {
        if *count > 1 {
            let fragments = partials
                .get(id)
                .map_or_else(String::default, |v| v.join(""));
            let runs = partials.get(id).map_or(0, Vec::len);
            offenders.push(format!(
                "tool call {id:?} was split across {count} tool_use blocks ({runs} separate \
				 input_json_delta runs, concatenated length {}); one call must be one block",
                fragments.len()
            ));
        }
    }

    if offenders.is_empty() {
        return Verdict::Conformant;
    }
    Verdict::Violation(format!(
        "{}: a block index is opened once and a tool call is one block",
        offenders.join("; ")
    ))
}

/// The `type` of a `content_block_start` payload, for a violation message.
fn block_label(event: &Value) -> String {
    event
        .get("content_block")
        .and_then(|b| b.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned()
}

/// Invariant (bug 074): one client-visible Responses stream represents one
/// response lifecycle. Internal agent or tool rounds must not introduce a second
/// `response.created` / `response.completed` pair or reuse an output index for an
/// unrelated item. Standard SDK accumulators keep one snapshot per stream and
/// cannot safely merge a fresh response namespace into it.
pub fn responses_single_lifecycle(sse: &str) -> Verdict {
    let mut events = Vec::new();
    for line in sse.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        if data == "[DONE]" {
            continue;
        }
        let event: Value = match serde_json::from_str(data) {
            Ok(event) => event,
            Err(error) => {
                return Verdict::Violation(format!(
                    "Responses stream contains an unparseable data frame: {error}"
                ));
            }
        };
        events.push(event);
    }
    if events.is_empty() {
        return Verdict::Violation("Responses stream contains no JSON events".into());
    }

    let created = events
        .iter()
        .enumerate()
        .filter(|(_, event)| event.get("type").and_then(Value::as_str) == Some("response.created"))
        .collect::<Vec<_>>();
    let completed = events
        .iter()
        .enumerate()
        .filter(|(_, event)| {
            event.get("type").and_then(Value::as_str) == Some("response.completed")
        })
        .collect::<Vec<_>>();
    if created.len() != 1 || completed.len() != 1 {
        return Verdict::Violation(format!(
            "one Responses stream has {} response.created and {} response.completed events, expected one each",
            created.len(),
            completed.len()
        ));
    }
    if created[0].0 >= completed[0].0 || completed[0].0 + 1 != events.len() {
        return Verdict::Violation(
            "response.completed is not the sole terminal JSON event for its lifecycle".into(),
        );
    }
    let created_id = created[0].1.pointer("/response/id").and_then(Value::as_str);
    let completed_id = completed[0]
        .1
        .pointer("/response/id")
        .and_then(Value::as_str);
    if created_id.is_none() || created_id != completed_id {
        return Verdict::Violation(format!(
            "response identity changed between created {created_id:?} and completed {completed_id:?}"
        ));
    }

    let mut indexes = std::collections::BTreeMap::new();
    for event in &events {
        if event.get("type").and_then(Value::as_str) != Some("response.output_item.added") {
            continue;
        }
        let Some(index) = event.get("output_index").and_then(Value::as_u64) else {
            return Verdict::Violation(
                "response.output_item.added has no numeric output_index".into(),
            );
        };
        let Some(item_id) = event.pointer("/item/id").and_then(Value::as_str) else {
            return Verdict::Violation("response.output_item.added has no item id".into());
        };
        if let Some(previous) = indexes.insert(index, item_id) {
            if previous != item_id {
                return Verdict::Violation(format!(
                    "output_index {index} identifies unrelated items {previous:?} and {item_id:?}"
                ));
            }
        }
    }
    Verdict::Conformant
}

/// Invariant (bug 085): a Responses stream MAY legitimately contain more than
/// one `response.created` event, because a mid-stream provider fallback is a
/// documented feature (LiteLLM PR #28215). But once a `response.output_index`
/// has been assigned to an item by one lifecycle, no LATER lifecycle in the
/// same public stream may assign that same index to a *different* item.
///
/// This is deliberately narrower than [`responses_single_lifecycle`]: a
/// fallback that replays before any output item was ever announced (the
/// primary failed pre-first-chunk) is conformant here even though it also
/// produces two `response.created` events. What is never conformant is an
/// index collision between unrelated items, because the official OpenAI SDK's
/// per-event accumulator dispatches on `output_index` without knowing a new
/// lifecycle started, so a reused index corrupts its snapshot (an already
/// materialized item is replaced or misread) regardless of whether the
/// colliding items are the same type.
pub fn responses_fallback_preserves_delivered_indexes(sse: &str) -> Verdict {
    let events = sse_data_json(sse);
    if events.is_empty() {
        return Verdict::Violation("Responses stream contains no JSON events".into());
    }
    let mut owner: std::collections::BTreeMap<u64, &str> = std::collections::BTreeMap::new();
    for event in &events {
        if event.get("type").and_then(Value::as_str) != Some("response.output_item.added") {
            continue;
        }
        let Some(index) = event.get("output_index").and_then(Value::as_u64) else {
            return Verdict::Violation(
                "response.output_item.added has no numeric output_index".into(),
            );
        };
        let Some(item_id) = event.pointer("/item/id").and_then(Value::as_str) else {
            return Verdict::Violation("response.output_item.added has no item id".into());
        };
        if let Some(previous) = owner.insert(index, item_id) {
            if previous != item_id {
                return Verdict::Violation(format!(
                    "output_index {index} was already assigned to {previous:?} by an earlier \
                     lifecycle and is reused for unrelated item {item_id:?} by a later one"
                ));
            }
        }
    }
    Verdict::Conformant
}

/// Invariant (bug 085): once a public Responses stream has announced an
/// output item, it must not start another response lifecycle. LiteLLM's own
/// chat-completions fallback re-raises instead of retrying once any content
/// has streamed (BerriAI/litellm#34627), because a retry "would otherwise send
/// a second, unrelated response after content the client already received".
/// A second `response.created` before any output item, from a fallback for a
/// primary that failed before producing output, is conformant.
pub fn responses_no_restart_after_output(sse: &str) -> Verdict {
    let events = sse_data_json(sse);
    if events.is_empty() {
        return Verdict::Violation("Responses stream contains no JSON events".into());
    }
    let mut first_item: Option<&str> = None;
    for event in &events {
        match event.get("type").and_then(Value::as_str) {
            Some("response.output_item.added") if first_item.is_none() => {
                first_item = Some(
                    event
                        .pointer("/item/id")
                        .and_then(Value::as_str)
                        .unwrap_or("<no id>"),
                );
            }
            Some("response.created") => {
                if let Some(item) = first_item {
                    return Verdict::Violation(format!(
                        "a new response lifecycle started after output item {item:?} was already delivered"
                    ));
                }
            }
            _ => {}
        }
    }
    Verdict::Conformant
}

fn output_item_ids(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("response.output_item.added"))
        .filter_map(|e| e.pointer("/item/id").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// Invariant (bug 085), across hops: when an upstream attempt ends without
/// completing after the client already received one of its output items, no
/// output item from a later upstream attempt may appear in the same public
/// stream. This holds however the gateway renumbers indexes or merges
/// lifecycles, so it rejects a fallback that is spliced in after delivered
/// output even when the client-side stream looks like one clean response.
/// `upstream_sses` are the raw provider streams in attempt order.
pub fn responses_fallback_not_spliced_after_delivery(
    client_sse: &str,
    upstream_sses: &[&str],
) -> Verdict {
    let client = sse_data_json(client_sse);
    if client.is_empty() {
        return Verdict::Violation("client stream contains no JSON events".into());
    }
    let delivered = output_item_ids(&client);
    let attempts: Vec<Vec<Value>> = upstream_sses.iter().map(|s| sse_data_json(s)).collect();
    for (index, attempt) in attempts.iter().enumerate() {
        let completed = attempt.iter().any(|e| {
            matches!(
                e.get("type").and_then(Value::as_str),
                Some("response.completed" | "response.incomplete")
            )
        });
        let forwarded: Vec<String> = output_item_ids(attempt)
            .into_iter()
            .filter(|id| delivered.contains(id))
            .collect();
        if completed || forwarded.is_empty() {
            continue;
        }
        for later in &attempts[index + 1..] {
            if let Some(spliced) = output_item_ids(later)
                .into_iter()
                .find(|id| delivered.contains(id))
            {
                return Verdict::Violation(format!(
                    "upstream attempt {index} failed after the client received {forwarded:?}; \
                     item {spliced:?} from a later attempt was spliced into the same stream"
                ));
            }
        }
    }
    Verdict::Conformant
}

/// True when `id` satisfies the OpenAI / Anthropic tool-call id contract:
/// `^[A-Za-z0-9_-]{1,64}$`.
pub fn id_conforms(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Invariant (bug 004): every tool-call id an OpenAI chat response carries
/// MUST satisfy the id contract. Catches the reasoning-signature smuggled into
/// a 382-char id full of `+ / =`.
pub fn openai_toolcall_id_charset(response_json: &str) -> Verdict {
    let v: Value = match serde_json::from_str(response_json) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("unparseable response: {e}")),
    };
    let calls = v
        .pointer("/choices/0/message/tool_calls")
        .and_then(Value::as_array);
    let Some(calls) = calls else {
        return Verdict::Conformant; // no tool calls to check
    };
    for call in calls {
        if let Some(id) = call.get("id").and_then(Value::as_str) {
            if !id_conforms(id) {
                let bad: String = id
                    .chars()
                    .filter(|c| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '-'))
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect();
                return Verdict::Violation(format!(
                    "tool_call id violates ^[A-Za-z0-9_-]{{1,64}}$: length {}, illegal chars [{}]",
                    id.len(),
                    bad
                ));
            }
        }
    }
    Verdict::Conformant
}

/// Invariant (bug 010A): a backend `finish_reason` of `content_filter` must
/// not be translated to Anthropic `end_turn`, which means the model finished
/// naturally. Given the buffered OpenAI response and the translated Anthropic
/// stop_reason, flag the erasure.
pub fn content_filter_preserved(openai_finish: &str, anthropic_stop_reason: &str) -> Verdict {
    if openai_finish == "content_filter" && anthropic_stop_reason == "end_turn" {
        return Verdict::Violation(
            "content_filter translated to end_turn: the safety signal is erased".into(),
        );
    }
    Verdict::Conformant
}

/// Invariant (bug 010B): within an Anthropic stream, the relative order of
/// `thinking` and `text` content blocks must match the order the backend
/// emitted them. `source_order` and `emitted_order` are the block-type
/// sequences (e.g. `["thinking", "text"]`). Flag any mismatch.
pub fn reasoning_text_order_preserved(source_order: &[&str], emitted_order: &[&str]) -> Verdict {
    let keep = |seq: &[&str]| -> Vec<String> {
        seq.iter()
            .filter(|t| **t == "thinking" || **t == "text")
            .map(ToString::to_string)
            .collect()
    };
    let src = keep(source_order);
    let out = keep(emitted_order);
    if src != out {
        return Verdict::Violation(format!(
            "reasoning/text order changed: backend emitted {src:?}, client received {out:?}"
        ));
    }
    Verdict::Conformant
}

/// Parse the `body` object out of a capture-rig jsonl line
/// (`{"path":..., "body": ...}`).
pub fn capture_body(jsonl: &str) -> Result<Value, String> {
    let line = jsonl.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    parse_capture_line(line)
}

/// Every non-empty jsonl record as `(line, body)`. Use this when a fixture
/// claims N/N: `capture_body` (and checkers that call it) only read line 1.
pub fn capture_records(jsonl: &str) -> Result<Vec<(String, Value)>, String> {
    jsonl
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| parse_capture_line(line).map(|body| (line.to_string(), body)))
        .collect()
}

/// A provider-owned top-level request `id` MUST survive a pass-through hop.
/// The field is compared as JSON, so string, number, and null IDs are checked
/// without coercion. If the client did not send an ID, there is nothing to
/// preserve.
pub fn provider_request_id_preserved(client_json: &str, forwarded_json: &str) -> Verdict {
    let client: Value = match serde_json::from_str(client_json) {
        Ok(value) => value,
        Err(error) => return Verdict::Violation(format!("unparseable client JSON: {error}")),
    };
    let forwarded: Value = match serde_json::from_str(forwarded_json) {
        Ok(value) => value,
        Err(error) => return Verdict::Violation(format!("unparseable forwarded JSON: {error}")),
    };
    let Some(client_object) = client.as_object() else {
        return Verdict::Violation("client JSON is not an object".into());
    };
    let Some(expected_id) = client_object.get("id") else {
        return Verdict::Conformant;
    };
    match forwarded.get("id") {
        Some(actual_id) if actual_id == expected_id => Verdict::Conformant,
        Some(actual_id) => Verdict::Violation(format!(
            "provider-owned top-level id changed from {expected_id} to {actual_id}"
        )),
        None => Verdict::Violation("provider-owned top-level id was dropped".into()),
    }
}

/// Check the adaptive-thinking invariant from either a case-array fixture or
/// capture-rig JSONL. A 200 response with a non-empty forwarded request and no
/// `thinking` or `reasoning` field is the reproduced loss. A gateway that
/// forwards an explicit reasoning configuration or rejects the unsupported
/// request is conformant.
pub fn ogx_adaptive_thinking_loss(evidence: &str, expected_trials: usize) -> Verdict {
    let parsed = serde_json::from_str::<Value>(evidence).ok();
    let cases: Vec<Value> = match parsed {
        Some(Value::Array(items)) => items,
        Some(_) => return Verdict::Violation("case fixture is not an array".to_owned()),
        None => match capture_records(evidence) {
            Ok(records) => records
                .into_iter()
                .map(|(_, body)| {
                    serde_json::json!({
                        "client_status": 200,
                        "forwarded": body,
                    })
                })
                .collect(),
            Err(error) => return Verdict::Violation(error),
        },
    };
    if cases.len() != expected_trials {
        return Verdict::Violation(format!(
            "expected {expected_trials} trials, found {}",
            cases.len()
        ));
    }
    let mut saw_forwarded_success = false;
    for (index, case) in cases.iter().enumerate() {
        let status = case.get("client_status").and_then(Value::as_i64);
        let forwarded = case.get("forwarded").unwrap_or(&Value::Null);
        if status == Some(400) && forwarded.is_null() {
            continue;
        }
        if status != Some(200) {
            return Verdict::Violation(format!(
                "trial {} has status {status:?}, expected 200 or fail-closed 400",
                index + 1
            ));
        }
        let Some(messages) = forwarded.get("messages").and_then(Value::as_array) else {
            return Verdict::Violation(format!(
                "trial {} has no non-empty forwarded messages",
                index + 1
            ));
        };
        if messages.is_empty() {
            return Verdict::Violation(format!(
                "trial {} forwarded an empty messages array",
                index + 1
            ));
        }
        saw_forwarded_success = true;
        let has_config = object_has_key(forwarded, "thinking")
            || object_has_key(forwarded, "reasoning")
            || object_has_key(forwarded, "reasoning_effort");
        if !has_config {
            return Verdict::Violation(format!(
                "trial {} accepted adaptive thinking without a thinking or reasoning configuration",
                index + 1
            ));
        }
    }
    if !saw_forwarded_success {
        return Verdict::Conformant;
    }
    Verdict::Conformant
}

fn object_has_key(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(fields) => {
            fields.contains_key(key) || fields.values().any(|child| object_has_key(child, key))
        }
        Value::Array(items) => items.iter().any(|child| object_has_key(child, key)),
        _ => false,
    }
}

fn parse_capture_line(line: &str) -> Result<Value, String> {
    let v: Value = serde_json::from_str(line).map_err(|e| format!("unparseable capture: {e}"))?;
    Ok(v.get("body").cloned().unwrap_or(Value::Null))
}

fn body_dump(body: &Value) -> String {
    serde_json::to_string(body).unwrap_or_default()
}

/// Walk a JSON value and collect every string.
fn collect_strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| collect_strings(x, out)),
        Value::Object(m) => m.values().for_each(|x| collect_strings(x, out)),
        _ => {}
    }
}

fn collect_keyed_strings(v: &Value, key: &str, out: &mut Vec<String>) {
    match v {
        Value::Array(items) => items
            .iter()
            .for_each(|item| collect_keyed_strings(item, key, out)),
        Value::Object(fields) => {
            for (name, value) in fields {
                if name == key {
                    if let Some(text) = value.as_str() {
                        out.push(text.to_string());
                    }
                }
                collect_keyed_strings(value, key, out);
            }
        }
        _ => {}
    }
}

fn jsonl_contains_string(jsonl: &str, needle: &str) -> bool {
    match capture_body(jsonl) {
        Ok(body) => {
            let mut strings = Vec::new();
            collect_strings(&body, &mut strings);
            strings.iter().any(|s| s.contains(needle)) || body_dump(&body).contains(needle)
        }
        Err(_) => jsonl.contains(needle),
    }
}

/// Invariant (bug 016 / Switchyard): thinking text from an Anthropic request
/// MUST appear in the forwarded body as reasoning, not vanish. A forwarded
/// transcript that has dropped `thinking_text` entirely is a violation.
pub fn thinking_text_forwarded(forwarded_jsonl: &str, thinking_text: &str) -> Verdict {
    if jsonl_contains_string(forwarded_jsonl, thinking_text) {
        Verdict::Conformant
    } else {
        Verdict::Violation(format!(
            "thinking text {thinking_text:?} is absent from the forwarded upstream body"
        ))
    }
}

/// Invariant (bug 016 / LiteLLM): private thinking MUST NOT be rewritten as
/// ordinary visible assistant text (`output_text` / message `content`).
pub fn thinking_not_leaked_as_visible_text(forwarded_jsonl: &str, thinking_text: &str) -> Verdict {
    let Ok(body) = capture_body(forwarded_jsonl) else {
        return Verdict::Violation("unparseable capture".into());
    };
    // Responses input items.
    if let Some(input) = body.get("input").and_then(Value::as_array) {
        for item in input {
            if item.get("role").and_then(Value::as_str) == Some("assistant") {
                if let Some(content) = item.get("content").and_then(Value::as_array) {
                    for part in content {
                        let ty = part.get("type").and_then(Value::as_str).unwrap_or("");
                        let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                        if matches!(ty, "output_text" | "input_text" | "text")
                            && text.contains(thinking_text)
                        {
                            return Verdict::Violation(format!(
                                "thinking text leaked as visible {ty}: {thinking_text:?}"
                            ));
                        }
                    }
                }
            }
        }
    }
    // OpenAI chat messages.
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for msg in messages {
            if msg.get("role").and_then(Value::as_str) == Some("assistant") {
                if let Some(content) = msg.get("content").and_then(Value::as_str) {
                    if content.contains(thinking_text) {
                        return Verdict::Violation(format!(
                            "thinking text leaked as assistant content: {thinking_text:?}"
                        ));
                    }
                }
            }
        }
    }
    Verdict::Conformant
}

/// Invariant (bug 017): `disable_parallel_tool_use: true` (Anthropic) MUST
/// survive as `parallel_tool_calls: false` (OpenAI/Responses) or as the
/// original Anthropic flag.
pub fn parallel_tool_disable_preserved(forwarded_jsonl: &str) -> Verdict {
    let Ok(body) = capture_body(forwarded_jsonl) else {
        return Verdict::Violation("unparseable capture".into());
    };
    if body.get("parallel_tool_calls") == Some(&Value::Bool(false)) {
        return Verdict::Conformant;
    }
    if body
        .pointer("/tool_choice/disable_parallel_tool_use")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Verdict::Conformant;
    }
    Verdict::Violation(
        "disable_parallel_tool_use was dropped; forwarded body has neither parallel_tool_calls=false nor disable_parallel_tool_use=true".into(),
    )
}

/// Invariant (bug 072): Anthropic `tool_choice: {"type": "any"}` forwarded to an
/// OpenAI-compatible backend MUST be translated to `"required"`. Emitting the bare
/// string `"any"` leaks the Anthropic dialect onto the OpenAI wire where it is rejected
/// with HTTP 400.
pub fn anthropic_tool_choice_any_mapped_to_required(forwarded_jsonl: &str) -> Verdict {
    let Ok(body) = capture_body(forwarded_jsonl) else {
        return Verdict::Violation("unparseable capture".into());
    };
    let tool_choice = body.get("tool_choice");
    if tool_choice == Some(&Value::String("required".into())) {
        Verdict::Conformant
    } else if tool_choice == Some(&Value::String("any".into()))
        || body.pointer("/tool_choice/type").and_then(Value::as_str) == Some("any")
    {
        Verdict::Violation(
            "tool_choice was forwarded as 'any' instead of being mapped to 'required'".into(),
        )
    } else {
        Verdict::Violation(format!(
            "expected tool_choice to be 'required', got {tool_choice:?}"
        ))
    }
}

/// Invariant (bug 018): a user-supplied document body's bytes MUST appear in
/// the forwarded request. Silent deletion is a violation.
pub fn document_body_forwarded(forwarded_jsonl: &str, document_body: &str) -> Verdict {
    if jsonl_contains_string(forwarded_jsonl, document_body) {
        Verdict::Conformant
    } else {
        Verdict::Violation(format!(
            "document body {document_body:?} is absent from the forwarded upstream body"
        ))
    }
}

/// Invariant (bugs 007 / 018): a non-text block MUST NOT be JSON-dumped into
/// a text string. `marker` is a distinctive substring of that dump
/// (e.g. `"type":"document"` or `"type":"image"`).
pub fn non_text_block_not_json_dumped(forwarded_jsonl: &str, marker: &str) -> Verdict {
    let Ok(body) = capture_body(forwarded_jsonl) else {
        return Verdict::Violation("unparseable capture".into());
    };
    let mut strings = Vec::new();
    collect_strings(&body, &mut strings);
    if strings.iter().any(|s| s.contains(marker)) {
        return Verdict::Violation(format!(
            "non-text block JSON-dumped into a text string (contains {marker:?})"
        ));
    }
    Verdict::Conformant
}

/// Invariant (bug 006): an Anthropic `is_error: true` tool result MUST leave
/// an error marker the target model can see (`is_error`, or equivalent).
pub fn is_error_forwarded(forwarded_jsonl: &str) -> Verdict {
    let Ok(body) = capture_body(forwarded_jsonl) else {
        return Verdict::Violation("unparseable capture".into());
    };
    let dump = body_dump(&body);
    if dump.contains("\"is_error\":true") || dump.contains("\"is_error\": true") {
        return Verdict::Conformant;
    }
    Verdict::Violation(
        "is_error:true was dropped; forwarded body has no error marker on the tool result".into(),
    )
}

/// Invariant (bug 064): a strict function-tool constraint must survive as
/// `strict: true` on the target format's function tool.
pub fn tool_strict_forwarded(
    forwarded_jsonl: &str,
    tool_name: &str,
    target_format: FunctionToolFormat,
) -> Verdict {
    let Ok(body) = capture_body(forwarded_jsonl) else {
        return Verdict::Violation("unparseable capture".into());
    };
    let Some(tools) = body.get("tools").and_then(Value::as_array) else {
        return Verdict::Violation("forwarded body has no tools array".into());
    };
    let Some(tool) = tools.iter().find(|tool| {
        tool.get("type").and_then(Value::as_str) == Some("function")
            && match target_format {
                FunctionToolFormat::OpenAiResponses => {
                    tool.get("name").and_then(Value::as_str) == Some(tool_name)
                }
                FunctionToolFormat::OpenAiChat => {
                    tool.pointer("/function/name").and_then(Value::as_str) == Some(tool_name)
                }
            }
    }) else {
        return Verdict::Violation(format!(
            "forwarded body has no function tool named {tool_name:?}"
        ));
    };
    let strict = match target_format {
        FunctionToolFormat::OpenAiResponses => tool.get("strict").and_then(Value::as_bool),
        FunctionToolFormat::OpenAiChat => tool.pointer("/function/strict").and_then(Value::as_bool),
    };
    if strict == Some(true) {
        Verdict::Conformant
    } else {
        Verdict::Violation(format!(
            "strict:true was dropped from forwarded function tool {tool_name:?}"
        ))
    }
}

/// Invariant (bug 065): translated instruction messages retain their roles,
/// content, and precedence order on the OpenAI Chat wire.
pub fn instruction_messages_preserved(forwarded_jsonl: &str, expected: &[(&str, &str)]) -> Verdict {
    let Ok(body) = capture_body(forwarded_jsonl) else {
        return Verdict::Violation("unparseable capture".into());
    };
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return Verdict::Violation("forwarded body has no messages array".into());
    };
    let observed = messages
        .iter()
        .map(|message| {
            (
                message.get("role").and_then(Value::as_str).unwrap_or(""),
                message.get("content").and_then(Value::as_str).unwrap_or(""),
            )
        })
        .collect::<Vec<_>>();
    if observed == expected {
        Verdict::Conformant
    } else {
        Verdict::Violation(format!(
            "instruction messages changed: expected {expected:?}, observed {observed:?}"
        ))
    }
}

/// Invariant (bug 019): a translator MUST NOT invent `cache_control` the
/// client did not send.
pub fn no_invented_cache_control(forwarded_jsonl: &str) -> Verdict {
    let Ok(body) = capture_body(forwarded_jsonl) else {
        return Verdict::Violation("unparseable capture".into());
    };
    if body_dump(&body).contains("cache_control") {
        return Verdict::Violation(
            "forwarded body contains cache_control the client did not send".into(),
        );
    }
    Verdict::Conformant
}

/// Reason returned when a `tool_use` turn also carries a fabricated empty
/// `text` block. Tests match this string so a parse error cannot pass as the
/// 045 finding.
pub const EMPTY_TEXT_ALONGSIDE_TOOL_USE: &str =
    "Anthropic tool-call response contains an empty text block the model did not emit";

fn is_anthropic_sse(body: &str) -> bool {
    body.lines()
        .any(|line| line.starts_with("event: ") || line.starts_with("data: "))
}

fn block_is_tool_use(b: &Value) -> bool {
    b.get("type").and_then(Value::as_str) == Some("tool_use")
}

fn block_is_empty_text(b: &Value) -> bool {
    b.get("type").and_then(Value::as_str) == Some("text")
        && b.get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
}

fn empty_text_with_tool_use(content: &[Value]) -> Verdict {
    if !content.iter().any(block_is_tool_use) {
        return Verdict::Conformant;
    }
    if content.iter().any(block_is_empty_text) {
        return Verdict::Violation(EMPTY_TEXT_ALONGSIDE_TOOL_USE.into());
    }
    Verdict::Conformant
}

/// Invariant (bug 045): an Anthropic Messages body that contains `tool_use`
/// MUST NOT also contain a fabricated empty `text` block. OpenAI-shaped
/// upstreams send `content: null` with `tool_calls`; a lossless translator
/// emits only the tool_use blocks. An empty text block is a phantom turn.
///
/// Accepts a non-stream JSON Messages body or an Anthropic SSE stream.
/// Streaming is judged on `content_block_start` events: an empty `text`
/// delta is normal, an empty `text` *block* next to `tool_use` is not.
pub fn no_empty_text_alongside_tool_use(response: &str) -> Verdict {
    if is_anthropic_sse(response) {
        return no_empty_text_alongside_tool_use_sse(response);
    }
    let v: Value = match serde_json::from_str(response) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("unparseable response: {e}")),
    };
    let Some(content) = v.get("content").and_then(Value::as_array) else {
        return Verdict::Conformant;
    };
    empty_text_with_tool_use(content)
}

fn no_empty_text_alongside_tool_use_sse(sse: &str) -> Verdict {
    let events = sse_data_json(sse);
    let mut blocks = Vec::new();
    for e in &events {
        if e.get("type").and_then(Value::as_str) != Some("content_block_start") {
            continue;
        }
        if let Some(block) = e.get("content_block") {
            blocks.push(block.clone());
        }
    }
    empty_text_with_tool_use(&blocks)
}

/// Invariant (bug 009): a Responses `output` array MUST NOT contain a
/// `message` item whose `output_text.text` is JSON null.
pub fn no_phantom_null_output_text(response_json: &str) -> Verdict {
    let v: Value = match serde_json::from_str(response_json) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("unparseable response: {e}")),
    };
    let Some(output) = v.get("output").and_then(Value::as_array) else {
        return Verdict::Conformant;
    };
    for item in output {
        if item.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        if let Some(content) = item.get("content").and_then(Value::as_array) {
            for part in content {
                if part.get("type").and_then(Value::as_str) == Some("output_text")
                    && part.get("text").is_none_or(Value::is_null)
                {
                    return Verdict::Violation(
                        "Responses output contains a message item with output_text.text=null"
                            .into(),
                    );
                }
            }
        }
    }
    Verdict::Conformant
}

/// Invariant (bug 008): a translation failure MUST NOT surface as a raw
/// Python `IndexError` (`"list index out of range"`).
pub fn no_indexerror_leak(error_or_response_json: &str) -> Verdict {
    let v: Value = match serde_json::from_str(error_or_response_json) {
        Ok(v) => v,
        Err(_) => return Verdict::Conformant,
    };
    let msg = v
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("");
    if msg.contains("list index out of range") {
        return Verdict::Violation(
            "unhandled IndexError leaked to the client as 'list index out of range'".into(),
        );
    }
    Verdict::Conformant
}

/// Invariant (bug 020): the credential a proxy sends upstream MUST be the
/// deployment's configured key. A client JSON field `api_key` must not
/// replace it, and a later request that did not send `api_key` must not
/// inherit a previous caller's key.
pub fn upstream_bearer_is(forwarded_jsonl: &str, expected_bearer: &str) -> Verdict {
    let line = forwarded_jsonl
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    let v: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("unparseable capture: {e}")),
    };
    let Some(headers) = v.get("headers").and_then(Value::as_object) else {
        return Verdict::Violation("capture has no headers object".into());
    };
    let auth = headers.iter().find_map(|(k, val)| {
        if k.eq_ignore_ascii_case("authorization") {
            val.as_str().map(str::to_owned)
        } else {
            None
        }
    });
    let Some(auth) = auth else {
        return Verdict::Violation("upstream request has no Authorization header".into());
    };
    let got = auth
        .strip_prefix("Bearer ")
        .or_else(|| auth.strip_prefix("bearer "))
        .unwrap_or(auth.as_str());
    if got == expected_bearer {
        Verdict::Conformant
    } else {
        Verdict::Violation(format!(
            "upstream Authorization used {got:?}, expected deployment key {expected_bearer:?}"
        ))
    }
}

/// Invariant (bug 023): a proxy MUST NOT forward client secret-bearing
/// headers (for example `api-key` or `OpenAI-Organization`) to the
/// upstream. The capture's header values must not contain `needle`.
pub fn upstream_omits_header_value(forwarded_jsonl: &str, needle: &str) -> Verdict {
    let line = forwarded_jsonl
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    let v: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("unparseable capture: {e}")),
    };
    let Some(headers) = v.get("headers").and_then(Value::as_object) else {
        return Verdict::Violation("capture has no headers object".into());
    };
    for (name, val) in headers {
        if val.as_str().is_some_and(|s| s.contains(needle)) {
            return Verdict::Violation(format!(
                "upstream header {name:?} contains client secret marker {needle:?}"
            ));
        }
    }
    Verdict::Conformant
}

/// Invariant (bug 024 / bug 071): a client-visible response body MUST NOT
/// contain the caller-supplied secret marker `needle`. This checker knows
/// nothing about which fields carry secrets; it is a whole-body substring
/// scan, and the caller is responsible for choosing a marker (a canary
/// planted in `extra_headers`, `aws_session_token`, an `api_base` query key,
/// or anywhere else) that would only appear if that specific secret leaked.
pub fn response_omits_secret(body: &str, needle: &str) -> Verdict {
    if body.contains(needle) {
        Verdict::Violation(format!(
            "response body contains deployment secret marker {needle:?}"
        ))
    } else {
        Verdict::Conformant
    }
}

/// Invariant (bug 079): a credential known to be invalid must be rejected at
/// the public gateway boundary, before any request is authenticated to an
/// upstream provider. `client_exchange` is a request and response separated
/// by the transcript marker, and `upstream_request` is empty when no upstream
/// connection was observed.
pub fn invalid_credential_rejected_before_upstream(
    client_exchange: &str,
    upstream_request: &str,
) -> Verdict {
    let Some((_, response)) = client_exchange.split_once("--- RESPONSE ---") else {
        return Verdict::Violation("client transcript has no response marker".to_owned());
    };
    let status = response
        .lines()
        .find(|line| line.starts_with("HTTP/"))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    let rejected = matches!(status, Some(401 | 403));
    let reached_upstream = !upstream_request.trim().is_empty();

    if rejected && !reached_upstream {
        Verdict::Conformant
    } else {
        Verdict::Violation(format!(
            "invalid credential received client status {status:?}; upstream connection observed: {reached_upstream}"
        ))
    }
}

/// Invariant (bug 076): an outbound HTTP request selected by an authenticated
/// caller MUST NOT contain a credential outside that caller's scope. The
/// caller supplies a unique marker for the privileged credential. This scans
/// the complete request so it remains valid if a provider changes its auth
/// header name or moves authentication into the request target or body.
pub fn outbound_request_omits_secret(raw_http_request: &str, needle: &str) -> Verdict {
    if needle.is_empty() {
        return Verdict::Violation("secret marker is empty".to_string());
    }
    let Some((head, _body)) = raw_http_request.split_once("\r\n\r\n") else {
        return Verdict::Violation("outbound capture is not a complete HTTP request".to_string());
    };
    let Some(request_line) = head.lines().next() else {
        return Verdict::Violation("outbound capture has no request line".to_string());
    };
    let mut parts = request_line.split_whitespace();
    if parts.next().is_none()
        || parts.next().is_none()
        || !parts
            .next()
            .is_some_and(|version| version.starts_with("HTTP/"))
        || parts.next().is_some()
    {
        return Verdict::Violation("outbound capture has a malformed request line".to_string());
    }
    if raw_http_request.contains(needle) {
        Verdict::Violation(format!(
            "outbound request contains privileged credential marker {needle:?}"
        ))
    } else {
        Verdict::Conformant
    }
}

/// Invariant (bug 030): the non-streaming sibling of
/// [`anthropic_toolcall_stop_reason`]. If a non-streamed Anthropic Messages
/// response carries a `tool_use` content block, its top-level `stop_reason`
/// MUST be `tool_use`. Pairing the two checkers is what isolates a defect to
/// the streaming serializer: same turn, same upstream, one shape conformant
/// and the other not.
pub fn anthropic_response_toolcall_stop_reason(response_json: &str) -> Verdict {
    let Ok(body) = serde_json::from_str::<Value>(response_json) else {
        return Verdict::Violation("response body is not valid JSON".to_string());
    };
    let has_tool_use = body
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
        });
    if !has_tool_use {
        return Verdict::Conformant; // nothing to check
    }
    match body.get("stop_reason").and_then(Value::as_str) {
        Some("tool_use") => Verdict::Conformant,
        other => Verdict::Violation(format!(
            "tool_use block present but stop_reason is {other:?}, expected \"tool_use\""
        )),
    }
}

/// Invariant (bug 032): a client-supplied stop sequence MUST reach the upstream.
/// A gateway that drops it silently changes where the model stops generating,
/// and the client cannot detect that its instruction was discarded.
pub fn stop_sequence_forwarded(forwarded_jsonl: &str, sequence: &str) -> Verdict {
    if jsonl_contains_string(forwarded_jsonl, sequence) {
        Verdict::Conformant
    } else {
        Verdict::Violation(format!(
            "stop sequence {sequence:?} is absent from the forwarded upstream body"
        ))
    }
}

/// 040 / 042 / 051 finding. Parse errors must not pass as this reason.
pub const JSON_SCHEMA_ABSENT: &str =
    "json_schema / structured output is absent from the forwarded upstream body";

/// Structured output must still be named on the forwarded upstream body.
/// A distinctive schema token in user text is not enough: the wire field
/// itself has to survive (`type: json_schema` or a `json_schema` key),
/// outside conversation content.
pub fn json_schema_forwarded(forwarded_jsonl: &str) -> Verdict {
    match capture_body(forwarded_jsonl) {
        Ok(body) if has_json_schema_wire_field(&body) => Verdict::Conformant,
        Ok(_) => Verdict::Violation(JSON_SCHEMA_ABSENT.into()),
        Err(_) => Verdict::Violation("unparseable capture".into()),
    }
}

/// Parse errors must not pass as this reason.
pub const JSON_SCHEMA_PROPERTY_ABSENT: &str =
    "json_schema.schema is present but a client-supplied property was dropped from it";

/// Invariant (062 / any-llm): a property the client placed in
/// `output_format` / `response_format.json_schema.schema` MUST survive on the
/// wire, not just an empty `{}` schema shell.
pub fn json_schema_property_forwarded(forwarded_jsonl: &str, property: &str) -> Verdict {
    let Ok(body) = capture_body(forwarded_jsonl) else {
        return Verdict::Violation("unparseable capture".into());
    };
    if schema_properties(&body)
        .and_then(|p| p.get(property))
        .is_some()
    {
        return Verdict::Conformant;
    }
    Verdict::Violation(JSON_SCHEMA_PROPERTY_ABSENT.into())
}

fn schema_properties(body: &Value) -> Option<&serde_json::Map<String, Value>> {
    body.get("response_format")
        .and_then(|rf| rf.get("json_schema"))
        .and_then(|js| js.get("schema"))
        .and_then(|s| s.get("properties"))
        .and_then(Value::as_object)
}

/// True when `json_schema` is a request field, not a word in the prompt.
/// Skips `messages` / `input` / `content` so a user string cannot mint Conformant.
fn has_json_schema_wire_field(v: &Value) -> bool {
    match v {
        Value::Object(m) => {
            if m.contains_key("json_schema")
                || m.get("type").and_then(Value::as_str) == Some("json_schema")
            {
                return true;
            }
            m.iter().any(|(k, child)| {
                !matches!(k.as_str(), "messages" | "input" | "content")
                    && has_json_schema_wire_field(child)
            })
        }
        Value::Array(a) => a.iter().any(has_json_schema_wire_field),
        _ => false,
    }
}

/// True when an upstream response says the turn was cut off at the output-token
/// ceiling. Understands both spellings: Responses (`status: "incomplete"` with
/// `incomplete_details.reason: "max_output_tokens"`) and Chat Completions
/// (`finish_reason: "length"`).
fn upstream_truncated(upstream: &Value) -> bool {
    let responses_shape = upstream.get("status").and_then(Value::as_str) == Some("incomplete")
        && upstream
            .pointer("/incomplete_details/reason")
            .and_then(Value::as_str)
            .is_some_and(|r| r.contains("max_output_tokens") || r.contains("max_tokens"));
    let chat_shape = upstream
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        == Some("length");
    responses_shape || chat_shape
}

/// Invariant (bug 035): a turn the UPSTREAM truncated MUST NOT be reported to an
/// Anthropic client as `end_turn`. Anthropic spells truncation `max_tokens`;
/// `end_turn` asserts the model finished on its own, so a caller cannot tell a
/// complete answer from a cut-off one and will not know to continue.
///
/// Both halves of the exchange are required, and that is the point: `end_turn` is
/// also the ordinary success value, so a checker that saw only the client response
/// would flag every finished turn and could never have a passing control. The
/// upstream payload is what makes "truncated" observable.
pub fn truncation_preserved(upstream_response_json: &str, client_response_json: &str) -> Verdict {
    let Ok(upstream) = serde_json::from_str::<Value>(upstream_response_json) else {
        return Verdict::Violation("upstream body is not valid JSON".to_string());
    };
    let Ok(client) = serde_json::from_str::<Value>(client_response_json) else {
        return Verdict::Violation("client body is not valid JSON".to_string());
    };
    if !upstream_truncated(&upstream) {
        return Verdict::Conformant; // nothing to preserve
    }
    match client.get("stop_reason").and_then(Value::as_str) {
        Some("end_turn") => Verdict::Violation(
            "upstream truncated the turn at the token ceiling but the client was told \
             stop_reason \"end_turn\"; truncation is unreportable to the caller"
                .to_string(),
        ),
        _ => Verdict::Conformant,
    }
}

/// Invariant (bug 036): a non-empty upstream turn MUST NOT reach the client as an
/// empty `content` array. Whatever the upstream said (text, a refusal, a tool
/// call), the client has to receive something; an empty turn is indistinguishable
/// from the model saying nothing at all.
pub fn response_content_not_empty(response_json: &str) -> Verdict {
    let Ok(body) = serde_json::from_str::<Value>(response_json) else {
        return Verdict::Violation("response body is not valid JSON".to_string());
    };
    match body.get("content").and_then(Value::as_array) {
        Some(blocks) if blocks.is_empty() => Verdict::Violation(
            "client received an empty content array for a turn the upstream filled".to_string(),
        ),
        Some(_) => Verdict::Conformant,
        None => Verdict::Violation("response has no content array".to_string()),
    }
}

/// Invariant (bug 067): every structured refusal string returned upstream MUST
/// remain representable somewhere in the client response. The target dialect
/// may keep a `refusal` field or map the text to an ordinary content block, so
/// the client side is searched by value rather than by one dialect-specific
/// JSON path.
pub fn refusal_text_preserved(upstream_response_json: &str, client_response_json: &str) -> Verdict {
    let Ok(upstream) = serde_json::from_str::<Value>(upstream_response_json) else {
        return Verdict::Violation("upstream response body is not valid JSON".to_string());
    };
    let Ok(client) = serde_json::from_str::<Value>(client_response_json) else {
        return Verdict::Violation("client response body is not valid JSON".to_string());
    };

    let mut refusals = Vec::new();
    collect_keyed_strings(&upstream, "refusal", &mut refusals);
    if refusals.is_empty() {
        return Verdict::Violation("upstream response contains no refusal text".to_string());
    }

    let mut client_strings = Vec::new();
    collect_strings(&client, &mut client_strings);
    for refusal in refusals {
        if !client_strings.iter().any(|value| value == &refusal) {
            return Verdict::Violation(format!(
                "upstream refusal text {refusal:?} is absent from the client response"
            ));
        }
    }
    Verdict::Conformant
}

fn refusal_strings(response: &str) -> Result<Vec<String>, String> {
    if response.lines().any(|line| line.starts_with("data:")) {
        let events = sse_data_json(response);
        if events.is_empty() {
            return Err("upstream response has no parseable SSE data events".to_string());
        }
        let chat_refusal = events
            .iter()
            .flat_map(|event| {
                event
                    .get("choices")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
            })
            .filter_map(|choice| choice.pointer("/delta/refusal").and_then(Value::as_str))
            .collect::<String>();
        if !chat_refusal.is_empty() {
            return Ok(vec![chat_refusal]);
        }
        let response_done_refusals = events
            .iter()
            .filter(|event| {
                event.get("type").and_then(Value::as_str) == Some("response.refusal.done")
            })
            .filter_map(|event| event.get("refusal").and_then(Value::as_str))
            .map(str::to_string)
            .collect::<Vec<_>>();
        if !response_done_refusals.is_empty() {
            return Ok(response_done_refusals);
        }
        let mut refusals = Vec::new();
        for event in &events {
            collect_keyed_strings(event, "refusal", &mut refusals);
        }
        return Ok(refusals);
    }

    let body = serde_json::from_str::<Value>(response)
        .map_err(|_| "upstream response body is not valid JSON".to_string())?;
    let mut refusals = Vec::new();
    collect_keyed_strings(&body, "refusal", &mut refusals);
    Ok(refusals)
}

fn responses_event_key(event: &Value) -> Option<(&str, u64, u64)> {
    Some((
        event.get("item_id")?.as_str()?,
        event.get("output_index")?.as_u64()?,
        event.get("content_index")?.as_u64()?,
    ))
}

fn refusal_part_event_matches(
    event: &Value,
    event_type: &str,
    key: (&str, u64, u64),
    expected_refusal: Option<&str>,
) -> bool {
    if event.get("type").and_then(Value::as_str) != Some(event_type)
        || responses_event_key(event) != Some(key)
        || event.pointer("/part/type").and_then(Value::as_str) != Some("refusal")
    {
        return false;
    }
    expected_refusal.is_none_or(|expected| {
        event.pointer("/part/refusal").and_then(Value::as_str) == Some(expected)
    })
}

/// Invariant (bug 069): a structured refusal returned by an upstream dialect
/// MUST remain machine-identifiable when encoded as an OpenAI Responses result.
/// Buffered Responses use a `refusal` content part. Streams use refusal delta
/// and done events. Merely copying the explanation into `output_text` preserves
/// bytes but destroys the semantic signal used by refusal-aware consumers.
pub fn responses_refusal_semantics_preserved(
    upstream_response: &str,
    client_response: &str,
) -> Verdict {
    let upstream_refusals = match refusal_strings(upstream_response) {
        Ok(refusals) if !refusals.is_empty() => refusals,
        Ok(_) => {
            return Verdict::Violation(
                "upstream response contains no structured refusal signal".to_string(),
            );
        }
        Err(message) => return Verdict::Violation(message),
    };

    if client_response
        .lines()
        .any(|line| line.starts_with("data:"))
    {
        let events = sse_data_json(client_response);
        if events.is_empty() {
            return Verdict::Violation(
                "client response has no parseable Responses SSE data events".to_string(),
            );
        }
        for refusal in upstream_refusals {
            let represented = events
                .iter()
                .filter(|event| {
                    event.get("type").and_then(Value::as_str) == Some("response.refusal.done")
                        && event.get("refusal").and_then(Value::as_str) == Some(refusal.as_str())
                })
                .filter_map(responses_event_key)
                .any(|key| {
                    let delta_text = events
                        .iter()
                        .filter(|event| {
                            event.get("type").and_then(Value::as_str)
                                == Some("response.refusal.delta")
                                && responses_event_key(event) == Some(key)
                        })
                        .filter_map(|event| event.get("delta").and_then(Value::as_str))
                        .collect::<String>();
                    delta_text == refusal
                        && events.iter().any(|event| {
                            refusal_part_event_matches(
                                event,
                                "response.content_part.added",
                                key,
                                None,
                            )
                        })
                        && events.iter().any(|event| {
                            refusal_part_event_matches(
                                event,
                                "response.content_part.done",
                                key,
                                Some(refusal.as_str()),
                            )
                        })
                });
            if !represented {
                return Verdict::Violation(format!(
                    "upstream refusal {refusal:?} is not represented by one correlated Responses refusal content-part lifecycle"
                ));
            }
        }
        return Verdict::Conformant;
    }

    let Ok(client) = serde_json::from_str::<Value>(client_response) else {
        return Verdict::Violation("client response body is not valid JSON".to_string());
    };
    let typed_refusals = client
        .get("output")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        .filter(|item| item.get("role").and_then(Value::as_str) == Some("assistant"))
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("refusal"))
        .filter_map(|part| part.get("refusal").and_then(Value::as_str))
        .collect::<Vec<_>>();
    for refusal in upstream_refusals {
        if !typed_refusals.contains(&refusal.as_str()) {
            return Verdict::Violation(format!(
                "upstream refusal {refusal:?} is not a typed Responses refusal content part"
            ));
        }
    }
    Verdict::Conformant
}

/// Invariant (bug 037): when a gateway rewrites an upstream tool-call id to satisfy
/// a client-side charset contract, it MUST reverse the rewrite before sending the
/// id back upstream. The upstream never issued the sanitized id; echoing it breaks
/// the multi-turn tool loop against any provider that validates call ids.
pub fn toolcall_id_restored_upstream(forwarded_jsonl: &str, original_id: &str) -> Verdict {
    if jsonl_contains_string(forwarded_jsonl, original_id) {
        Verdict::Conformant
    } else {
        Verdict::Violation(format!(
            "upstream id {original_id:?} was not restored; the sanitized form was sent back instead"
        ))
    }
}

/// Invariant (bug 071): model-info `data[].litellm_params.api_base` must not
/// contain the caller-supplied secret marker. This is a substring check, not
/// a general URL credential detector. Empty or malformed deployment lists fail
/// closed; other response shapes use the whole-body `response_omits_secret` check.
pub fn model_info_omits_api_base_secret(response_json: &str, canary_secret: &str) -> Verdict {
    if canary_secret.is_empty() {
        return Verdict::Violation("secret marker is empty".to_string());
    }
    let Ok(val) = serde_json::from_str::<Value>(response_json) else {
        return Verdict::Violation("response is not valid JSON".to_string());
    };
    let Some(data) = val.get("data").and_then(Value::as_array) else {
        return Verdict::Violation("model/info response is missing data array".to_string());
    };
    if data.is_empty() {
        return Verdict::Violation("model/info response data array is empty".to_string());
    }
    for item in data {
        let Some(params) = item.get("litellm_params").and_then(Value::as_object) else {
            return Verdict::Violation(
                "model/info entry is missing litellm_params object".to_string(),
            );
        };
        if let Some(api_base) = params.get("api_base") {
            let Some(api_base) = api_base.as_str() else {
                return Verdict::Violation("model/info api_base is not a string".to_string());
            };
            if api_base.contains(canary_secret) {
                return Verdict::Violation(format!(
                    "model/info litellm_params.api_base contains secret marker {canary_secret:?}"
                ));
            }
        }
    }
    Verdict::Conformant
}

/// Extract a capture envelope's JSON body after checking its wire identity.
pub fn model_info_envelope_body(envelope_json: &str) -> Result<String, String> {
    let v: Value =
        serde_json::from_str(envelope_json).map_err(|e| format!("unparseable envelope: {e}"))?;
    let body = v
        .get("body")
        .ok_or_else(|| "capture envelope is missing a body field".to_string())?;
    Ok(body.to_string())
}

/// Cross-check a model-info/control envelope against its recorded HTTP/1.1
/// GET exchange: route, 200 status, and JSON body. These pinned-runtime captures
/// use Content-Length, not chunked encoding; unsupported framing fails closed.
pub fn model_info_capture_identity(
    envelope_json: &str,
    raw_http: &str,
    expected_path: &str,
) -> Verdict {
    let v: Value = match serde_json::from_str(envelope_json) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("capture envelope is not valid JSON: {e}")),
    };
    let path = v.get("request_path").and_then(Value::as_str);
    if path != Some(expected_path) {
        return Verdict::Violation(format!(
            "capture request_path {path:?} does not match the expected route {expected_path:?}"
        ));
    }
    let status = v.get("status").and_then(Value::as_u64);
    if status != Some(200) {
        return Verdict::Violation(format!(
            "capture status {status:?} is not the expected 200 OK"
        ));
    }
    let Some((request, response)) = raw_http.split_once("\r\n\r\n") else {
        return Verdict::Violation("capture is missing CRLF request framing".to_string());
    };
    if request.split("\r\n").next() != Some(format!("GET {expected_path} HTTP/1.1").as_str()) {
        return Verdict::Violation(
            "wire request line does not match the expected route".to_string(),
        );
    }
    let Some((headers, body)) = response.split_once("\r\n\r\n") else {
        return Verdict::Violation("capture is missing CRLF response framing".to_string());
    };
    if headers.split("\r\n").next() != Some("HTTP/1.1 200 OK") {
        return Verdict::Violation("wire status is not 200 OK".to_string());
    }
    let content_length = headers
        .split("\r\n")
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, length)| length.trim().parse::<usize>().ok());
    if content_length != Some(body.len()) {
        return Verdict::Violation("wire Content-Length does not match the body".to_string());
    }
    let Ok(wire_body) = serde_json::from_str::<Value>(body) else {
        return Verdict::Violation("wire response body is not JSON".to_string());
    };
    if v.get("body") != Some(&wire_body) {
        return Verdict::Violation("envelope body differs from the wire response".to_string());
    }
    Verdict::Conformant
}

/// Invariant (bug 083): a Responses continuation by `conversation` must carry
/// the same canonical history as a continuation by `previous_response_id`.
/// The capture records exact Chat requests forwarded after Switchyard's local
/// materialization; each recall request must contain its seed canary.
pub fn response_conversation_preserves_history(
    forwarded_jsonl: &str,
    recall_prefix: &str,
    seed_canary_prefix: &str,
    expected_trials: usize,
) -> Verdict {
    if recall_prefix.is_empty() || seed_canary_prefix.is_empty() || expected_trials == 0 {
        return Verdict::Violation("conversation checker received an empty invariant".into());
    }
    let mut continuations = 0;
    let mut missing = 0;
    for line in forwarded_jsonl
        .lines()
        .filter(|line| !line.trim().is_empty())
    {
        let record: Value = match serde_json::from_str(line) {
            Ok(record) => record,
            Err(error) => {
                return Verdict::Violation(format!(
                    "forwarded capture is not valid JSONL: {error}"
                ));
            }
        };
        let Some(raw) = record.get("body_raw").and_then(Value::as_str) else {
            return Verdict::Violation("forwarded capture is missing body_raw".into());
        };
        let body: Value = match serde_json::from_str(raw) {
            Ok(body) => body,
            Err(error) => {
                return Verdict::Violation(format!(
                    "forwarded body_raw is not valid JSON: {error}"
                ));
            }
        };
        if body.get("messages").and_then(Value::as_array).is_none() {
            return Verdict::Violation("forwarded body is missing messages".into());
        }
        let dump = body_dump(&body);
        if dump.contains(recall_prefix) {
            continuations += 1;
            if !dump.contains(seed_canary_prefix) {
                missing += 1;
            }
        }
    }
    if continuations != expected_trials {
        return Verdict::Violation(format!(
            "expected {expected_trials} conversation continuations, found {continuations}"
        ));
    }
    if missing > 0 {
        return Verdict::Violation(format!(
            "{missing}/{expected_trials} conversation continuations omit their seed history"
        ));
    }
    Verdict::Conformant
}

/// Look for a Gemini `inlineData` part (a base64 image/audio blob) anywhere in
/// a parsed `generateContent` response's first candidate. Returns the MIME
/// type when one is present.
fn gemini_inline_data_mime(upstream: &Value) -> Option<String> {
    let parts = upstream
        .pointer("/candidates/0/content/parts")?
        .as_array()?;
    for part in parts {
        if let Some(data) = part.pointer("/inlineData/data").and_then(Value::as_str) {
            if !data.is_empty() {
                return Some(
                    part.pointer("/inlineData/mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                );
            }
        }
    }
    None
}

/// Does an OpenAI chat-completions message content value represent the media
/// content block shape (`image_url` / `input_audio`), as opposed to plain
/// text or nothing at all?
fn chat_content_has_media_block(content: &Value) -> bool {
    content.as_array().is_some_and(|blocks| {
        blocks.iter().any(|b| {
            matches!(
                b.get("type").and_then(Value::as_str),
                Some("image_url" | "input_audio")
            )
        })
    })
}

/// Does a single element of an `images[]` sibling array look like a real
/// image reference, rather than an empty or unrelated object? This is the
/// shape bifrost's own upstream PR
/// [#4907](https://github.com/maximhq/bifrost/pull/4907) (open, "Closes
/// #2367") adds: `ChatAssistantMessage.Images []ChatAssistantMessageImage`,
/// each element `{"type": "image_url", "image_url": {"url": "data:..."}}`.
/// Accept that exact shape plus a few reasonably-shaped variants (a direct
/// `url`/`data`/`b64_json`/mime-type-ish key), but never an empty object or
/// one that carries none of these keys.
fn looks_like_image_ref(entry: &Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    // #4907 shape: {"type": "image_url", "image_url": {"url": "data:..."}}
    if obj
        .get("image_url")
        .and_then(|v| v.pointer("/url"))
        .and_then(Value::as_str)
        .is_some_and(|u| !u.is_empty())
    {
        return true;
    }
    for key in ["url", "data", "b64_json", "mime_type", "mimeType"] {
        if obj
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            return true;
        }
    }
    false
}

/// Does a message or delta object carry a non-empty `images[]` sibling array
/// (bifrost's own upstream PR #4907 shape) with at least one real image
/// reference in it? An empty array, or one containing only unrelated
/// objects, does not count.
fn message_has_images_sibling(message_or_delta: &Value) -> bool {
    message_or_delta
        .get("images")
        .and_then(Value::as_array)
        .is_some_and(|images| !images.is_empty() && images.iter().any(looks_like_image_ref))
}

/// Is media (an image or audio blob) preserved somewhere client-visible in a
/// chat-completions `message` or streamed `delta` object? Two shapes count:
/// an OpenAI-style content block (`image_url`/`input_audio` inside
/// `content[]`), or a non-empty `images[]` sibling array on the message
/// itself, the shape bifrost's own upstream PR #4907 is adding for the
/// OpenAI/OpenRouter provider. Only one hardcoded shape would make this
/// invariant blind to the real fix landing upstream in that shape.
fn media_preserved_in_message(message_or_delta: &Value) -> bool {
    let content_ok = message_or_delta
        .get("content")
        .is_some_and(chat_content_has_media_block);
    content_ok || message_has_images_sibling(message_or_delta)
}

/// Invariant (bug 075): when Gemini's raw `generateContent` response carries an
/// `inlineData` part (a base64 image or audio blob, as image-generation models
/// such as `gemini-2.5-flash-image` return), Bifrost's OpenAI-shaped chat
/// completions conversion MUST surface that media somewhere client-visible in
/// the response: either an OpenAI-style content block, or an `images[]`
/// sibling array as bifrost's own upstream PR #4907 is adding. Silently
/// finishing the turn with text-only (or empty) content and no `images[]` is a
/// violation: the caller gets HTTP 200 and billed image tokens but no image.
///
/// `upstream_response_json` is Gemini's raw response (as embedded by Bifrost's
/// `send_back_raw_request`/`send_back_raw_response` provider options, or
/// captured directly). `client_response_json` is Bifrost's chat.completions
/// JSON body returned to the caller.
pub fn gemini_inline_media_preserved_in_chat_response(
    upstream_response_json: &str,
    client_response_json: &str,
) -> Verdict {
    let Ok(upstream) = serde_json::from_str::<Value>(upstream_response_json) else {
        return Verdict::Violation("upstream response body is not valid JSON".to_string());
    };
    let Some(mime) = gemini_inline_data_mime(&upstream) else {
        return Verdict::Conformant; // nothing to preserve
    };
    let Ok(client) = serde_json::from_str::<Value>(client_response_json) else {
        return Verdict::Violation("client response body is not valid JSON".to_string());
    };
    let Some(message) = client.pointer("/choices/0/message") else {
        return Verdict::Violation(format!(
            "upstream returned an inlineData part ({mime}) but the client response has no message field at all"
        ));
    };
    if media_preserved_in_message(message) {
        return Verdict::Conformant;
    }
    Verdict::Violation(format!(
        "upstream returned an inlineData part ({mime}) but chat completions message has no \
         image_url/input_audio content block and no non-empty images[] sibling array \
         (message: {message})"
    ))
}

/// Streaming counterpart of [`gemini_inline_media_preserved_in_chat_response`].
/// Walks every `chat.completion.chunk` in the SSE body, grouped by each
/// chunk's `id` (the correlation field for one exchange). For every group
/// where at least one chunk embeds a Gemini raw response
/// (`extra_fields.raw_response`) carrying an `inlineData` part, that same
/// exchange's chunks MUST reflect the media somewhere: it does not have to be
/// the same chunk that carried the raw upstream payload, since a correct fix
/// (including one that follows bifrost's own upstream PR #4907 `images[]`
/// shape) is free to flush image data in a different chunk than the
/// accompanying text.
pub fn gemini_inline_media_preserved_in_chat_stream(sse: &str) -> Verdict {
    let chunks = sse_data_json(sse);
    let mut order: Vec<String> = Vec::new();
    let mut upstream_media_by_id: std::collections::HashMap<String, bool> =
        std::collections::HashMap::new();
    let mut delta_media_by_id: std::collections::HashMap<String, bool> =
        std::collections::HashMap::new();
    for chunk in &chunks {
        let id = chunk
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !upstream_media_by_id.contains_key(&id) {
            order.push(id.clone());
            upstream_media_by_id.insert(id.clone(), false);
            delta_media_by_id.insert(id.clone(), false);
        }

        let raw_response = chunk.pointer("/extra_fields/raw_response");
        let upstream: Option<Value> = match raw_response {
            Some(Value::String(s)) => serde_json::from_str(s).ok(),
            Some(v @ Value::Object(_)) => Some(v.clone()),
            _ => None,
        };
        if let Some(upstream) = upstream {
            if gemini_inline_data_mime(&upstream).is_some() {
                upstream_media_by_id.insert(id.clone(), true);
            }
        }
        if let Some(delta) = chunk.pointer("/choices/0/delta") {
            if media_preserved_in_message(delta) {
                delta_media_by_id.insert(id.clone(), true);
            }
        }
    }

    let mut saw_any_upstream_media = false;
    for id in &order {
        if !upstream_media_by_id.get(id).copied().unwrap_or(false) {
            continue;
        }
        saw_any_upstream_media = true;
        if !delta_media_by_id.get(id).copied().unwrap_or(false) {
            return Verdict::Violation(format!(
                "a chunk in stream exchange {id:?} carried an upstream inlineData part but no \
                 chunk in that same exchange carried a matching image_url/input_audio content \
                 block or non-empty images[] sibling array in delta"
            ));
        }
    }
    if !saw_any_upstream_media {
        return Verdict::Conformant; // nothing to preserve
    }
    Verdict::Conformant
}

/// Invariant (bug 080): two media URLs that differ only in letter case are
/// distinct resources (RFC 3986 paths and queries are case-sensitive). A
/// cache key that lowercases the whole URL makes the second request silently
/// receive the first resource. For every loader session that requested a
/// case-colliding pair, the origin must receive one hit per requested URL and
/// each decoded image must match the resource the origin serves for that URL.
///
/// Runs against the capture JSONL written by `transcripts/080/repro_case_collision.py`.
/// Each record: `requested` (URL paths), `origin_hits` (paths the origin saw),
/// `decoded` (pixel rows returned per request), `origin_colors` (path -> color).
pub fn image_url_cache_key_case_sensitive(jsonl: &str) -> Verdict {
    let records = match capture_records(jsonl) {
        Ok(r) => r,
        Err(e) => return Verdict::Violation(format!("unparseable capture: {e}")),
    };
    for (idx, (_, record)) in records.iter().enumerate() {
        let requested: Vec<String> =
            match record.get("requested").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            }) {
                Some(r) => r,
                None => {
                    return Verdict::Violation(format!(
                        "record {idx}: missing requested list: {record}"
                    ))
                }
            };
        let has_case_collision = requested.iter().enumerate().any(|(i, u)| {
            requested[i + 1..]
                .iter()
                .any(|v| u != v && u.to_lowercase() == v.to_lowercase())
        });
        if !has_case_collision {
            continue; // nothing this record can say about the invariant
        }
        let hits: Vec<String> = match record
            .get("origin_hits")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            }) {
            Some(h) => h,
            None => {
                return Verdict::Violation(format!(
                    "record {idx}: missing origin_hits list: {record}"
                ))
            }
        };
        let decoded: Vec<Vec<i64>> =
            match record.get("decoded").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(|p| {
                        p.as_array()
                            .map(|rgb| rgb.iter().filter_map(Value::as_i64).collect::<Vec<i64>>())
                    })
                    .collect()
            }) {
                Some(d) => d,
                None => {
                    return Verdict::Violation(format!(
                        "record {idx}: missing decoded list: {record}"
                    ))
                }
            };
        let Some(Value::Object(colors)) = record.get("origin_colors") else {
            return Verdict::Violation(format!(
                "record {idx}: missing origin_colors map: {record}"
            ));
        };
        for (i, url) in requested.iter().enumerate() {
            if !hits.iter().any(|h| h == url) {
                return Verdict::Violation(format!(
                    "record {idx}: requested '{url}' never reached the origin \
                     (hits: {hits:?}); a cache key conflating case-differing URLs \
                     served another resource"
                ));
            }
            let expected = colors
                .get(url)
                .and_then(Value::as_array)
                .map(|rgb| rgb.iter().filter_map(Value::as_i64).collect::<Vec<i64>>());
            match (decoded.get(i), expected) {
                (Some(got), Some(want)) if got != &want => {
                    return Verdict::Violation(format!(
                        "record {idx}: '{url}' decoded to {got:?}, origin serves {want:?}; \
                         the case-differing URL pair collided on one cache key"
                    ));
                }
                _ => {}
            }
        }
    }
    Verdict::Conformant
}

/// Invariant (bug 082): every distinct auto-executed tool call must retain a
/// separately client-visible result. `executions_json` is an execution index
/// with `executions[].tool_call_id` and `executions[].effect_marker`; the
/// markers must come from the recorded tool outputs, not from an expected
/// response fixture. `client_exchange` is the complete HTTP response.
///
/// A tool may legally be called more than once in one turn. Tool names are not
/// identities, so a summary keyed only by tool name must not collapse results
/// from calls carrying distinct tool-call IDs.
pub fn executed_tool_results_preserved(executions_json: &str, client_exchange: &str) -> Verdict {
    let Ok(execution_index) = serde_json::from_str::<Value>(executions_json) else {
        return Verdict::Violation("execution index is not valid JSON".to_owned());
    };
    let Some(executions) = execution_index.get("executions").and_then(Value::as_array) else {
        return Verdict::Violation("execution index has no executions array".to_owned());
    };
    if executions.is_empty() {
        return Verdict::Violation("execution index is empty".to_owned());
    }

    let Some((head, body)) = client_exchange.split_once("\r\n\r\n") else {
        return Verdict::Violation("client capture is not a complete HTTP response".to_owned());
    };
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1));
    if status != Some("200") {
        return Verdict::Violation(format!("client capture status is {status:?}, expected 200"));
    }
    if serde_json::from_str::<Value>(body).is_err() {
        return Verdict::Violation("client response body is not valid JSON".to_owned());
    }

    let mut ids = std::collections::HashSet::new();
    let mut markers = std::collections::HashSet::new();
    for (index, execution) in executions.iter().enumerate() {
        let Some(tool_call_id) = execution.get("tool_call_id").and_then(Value::as_str) else {
            return Verdict::Violation(format!("execution {index} has no non-string tool_call_id"));
        };
        let Some(effect_marker) = execution.get("effect_marker").and_then(Value::as_str) else {
            return Verdict::Violation(format!(
                "execution {index} has no non-string effect_marker"
            ));
        };
        if tool_call_id.is_empty() || effect_marker.is_empty() {
            return Verdict::Violation(format!(
                "execution {index} has an empty tool-call ID or result marker"
            ));
        }
        if !ids.insert(tool_call_id) {
            return Verdict::Violation(format!(
                "execution index repeats tool-call ID {tool_call_id:?}"
            ));
        }
        if !markers.insert(effect_marker) {
            return Verdict::Violation(format!(
                "execution index repeats result marker {effect_marker:?}"
            ));
        }
        if !body.contains(effect_marker) {
            return Verdict::Violation(format!(
                "executed call {tool_call_id:?} result marker {effect_marker:?} is absent from the client response"
            ));
        }
    }
    Verdict::Conformant
}

/// Invariant (bug 086): a successful response from an OpenAI-compatible
/// endpoint carries that endpoint's own response family, whichever layer
/// produced it (upstream, cache, or plugin). `/v1/chat/completions` returns a
/// `chat.completion` object or a stream of `chat.completion.chunk` objects
/// with a finish reason; `/v1/responses` returns a `response` object or a
/// stream of `response.*` events that starts with `response.created` and
/// ends in a terminal event. `client_exchange` is the complete raw HTTP
/// response the client received.
///
/// The check reads only the public OpenAI discriminators (`object`, `type`),
/// so it does not depend on how a gateway stores or replays entries. A
/// non-2xx or unparseable capture is a violation, not a vacuous pass.
pub fn endpoint_response_family_preserved(endpoint: &str, client_exchange: &str) -> Verdict {
    let Some((head, body)) = client_exchange.split_once("\r\n\r\n") else {
        return Verdict::Violation("capture has no HTTP header terminator".to_owned());
    };
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    match status {
        Some(code) if (200..300).contains(&code) => {}
        other => {
            return Verdict::Violation(format!(
                "not a successful response (status {other:?}); the family invariant needs a 2xx"
            ))
        }
    }
    let streamed = head.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("content-type:") && lower.contains("text/event-stream")
    });
    match (endpoint, streamed) {
        ("/v1/chat/completions", false) => json_body_family(body, "chat.completion", "choices"),
        ("/v1/responses", false) => json_body_family(body, "response", "output"),
        ("/v1/chat/completions", true) => chat_stream_family(body),
        ("/v1/responses", true) => responses_stream_family(body),
        _ => Verdict::Violation(format!("no family rule for endpoint {endpoint:?}")),
    }
}

/// A non-streamed body must be a JSON object whose `object` names the
/// endpoint's family and that carries the family's result array.
fn json_body_family(body: &str, object: &str, array_field: &str) -> Verdict {
    match serde_json::from_str::<Value>(body.trim()) {
        Ok(value)
            if value.get("object").and_then(Value::as_str) == Some(object)
                && value.get(array_field).is_some_and(Value::is_array) =>
        {
            Verdict::Conformant
        }
        Ok(value) => Verdict::Violation(format!(
            "expected a {object} body, got: {}",
            truncate_for_reason(&value.to_string())
        )),
        Err(error) => Verdict::Violation(format!("{object} body is not JSON: {error}")),
    }
}

fn chat_stream_family(body: &str) -> Verdict {
    let payloads = sse_data_json(body);
    if payloads.is_empty() {
        return Verdict::Violation("chat completions stream carried no JSON data".to_owned());
    }
    if let Some(foreign) = payloads.iter().find(|payload| {
        payload.get("object").and_then(Value::as_str) != Some("chat.completion.chunk")
    }) {
        return Verdict::Violation(format!(
            "chat completions stream carried a non chat.completion.chunk payload: {}",
            truncate_for_reason(&foreign.to_string())
        ));
    }
    let finished = payloads.iter().any(|payload| {
        payload
            .get("choices")
            .and_then(Value::as_array)
            .is_some_and(|choices| {
                choices.iter().any(|choice| {
                    choice
                        .get("finish_reason")
                        .and_then(Value::as_str)
                        .is_some()
                })
            })
    });
    if finished {
        Verdict::Conformant
    } else {
        Verdict::Violation("chat completions stream never reported a finish_reason".to_owned())
    }
}

fn responses_stream_family(body: &str) -> Verdict {
    let payloads = sse_data_json(body);
    let types: Vec<&str> = payloads
        .iter()
        .map(|payload| payload.get("type").and_then(Value::as_str).unwrap_or(""))
        .collect();
    if types.is_empty() {
        return Verdict::Violation("responses stream carried no JSON data".to_owned());
    }
    if let Some(foreign) = types.iter().find(|kind| !kind.starts_with("response.")) {
        return Verdict::Violation(format!(
            "responses stream carried a non response.* payload (type {foreign:?})"
        ));
    }
    if types.first() != Some(&"response.created") {
        return Verdict::Violation(format!(
            "responses stream did not start with response.created (first {:?})",
            types.first()
        ));
    }
    let terminal = [
        "response.completed",
        "response.failed",
        "response.incomplete",
    ];
    if types.last().is_some_and(|kind| terminal.contains(kind)) {
        Verdict::Conformant
    } else {
        Verdict::Violation(format!(
            "responses stream ended without a terminal event (last {:?})",
            types.last()
        ))
    }
}

fn truncate_for_reason(text: &str) -> String {
    text.chars().take(160).collect()
}

/// Invariant (bug 087): one client turn may execute a side-effecting MCP tool
/// at most once. The ledger is JSON Lines written at the consumer boundary,
/// with a positive, consecutive `seq` and a non-empty `entry` per execution.
/// Empty or malformed evidence fails closed instead of passing vacuously.
pub fn mcp_tool_executes_once(ledger_jsonl: &str) -> Verdict {
    let mut count = 0_u64;
    let mut previous = None;
    for (index, line) in ledger_jsonl.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return Verdict::Violation(format!("ledger line {} is not valid JSON", index + 1));
        };
        let Some(sequence) = record.get("seq").and_then(Value::as_u64) else {
            return Verdict::Violation(format!(
                "ledger line {} has no positive integer seq",
                index + 1
            ));
        };
        if sequence == 0 || previous.is_some_and(|value| sequence != value + 1) {
            return Verdict::Violation(format!(
                "ledger line {} has non-consecutive seq {sequence}",
                index + 1
            ));
        }
        if record
            .get("entry")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Verdict::Violation(format!("ledger line {} has no non-empty entry", index + 1));
        }
        previous = Some(sequence);
        count += 1;
    }
    match count {
        1 => Verdict::Conformant,
        0 => Verdict::Violation("tool ledger is empty".to_owned()),
        other => Verdict::Violation(format!(
            "one client turn executed the MCP tool {other} times, expected once"
        )),
    }
}

/// A `"stop_sequence"` report must name a requested sequence that is absent
/// from the returned text. With a known generation it must also be the first
/// requested sequence to complete, beginning exactly where the text ends.
fn reported_stop_sequence_fired(
    requested: &[&str],
    text: &str,
    reported: Option<&str>,
    generation: Option<&str>,
) -> Result<(), String> {
    let Some(seq) = reported else {
        return Err("stop_reason is \"stop_sequence\" but stop_sequence is null".to_owned());
    };
    if !requested.contains(&seq) {
        return Err(format!(
            "reported stop_sequence {seq:?} was not requested ({requested:?})"
        ));
    }
    if text.contains(seq) {
        return Err(format!(
            "matched stop_sequence {seq:?} is still inside the returned text"
        ));
    }
    let Some(generation) = generation else {
        return Ok(());
    };
    if !generation
        .strip_prefix(text)
        .is_some_and(|rest| rest.starts_with(seq))
    {
        return Err(format!(
            "reported stop_sequence {seq:?} does not begin where the returned text ends in \
             the generation"
        ));
    }
    let boundary = text.len() + seq.len();
    if let Some(first) = requested.iter().find(|s| {
        generation
            .find(*s)
            .is_some_and(|at| at + s.len() < boundary)
    }) {
        return Err(format!(
            "requested sequence {first:?} completes in the generation before the reported \
             stop_sequence {seq:?}"
        ));
    }
    Ok(())
}

/// Invariant (bug 094): when generation ends because a requested stop sequence
/// was produced, an Anthropic Messages response MUST say so. `stop_reason` is
/// `"stop_sequence"` and `stop_sequence` names the matched sequence, in both
/// the unary body and the streamed `message_delta`. Clients that pass several
/// delimiters (for example `"</function_calls>"` and `"\n\nHuman:"`) have no
/// other way to learn which one fired, because the matched text is excluded
/// from the content.
///
/// Each capture line is one exchange: `stop_sequences` (requested), `generation`
/// (the text the backend actually emitted, or `null` when the upstream is a
/// hosted provider), `text` (what the client received), `stop_reason`,
/// `stop_sequence`, and optionally `max_tokens` (requested) and `output_tokens`
/// (reported usage). `generation` must be observed output, never a planned
/// continuation: a backend cut short by a length limit never emits the
/// delimiter, so a plan would turn a valid length stop into a false hit.
///
/// - A reported `stop_sequence` stop must name a requested sequence that is not
///   inside the returned text. When the generation is known, the sequence must
///   begin exactly where the returned text ends, and no other requested
///   sequence may complete before it.
/// - Any other stop reason must leave `stop_sequence` null.
/// - A `max_tokens` stop must have used the whole budget when both counts are
///   recorded. It is otherwise accepted, because a length stop can end exactly
///   where a delimiter would have begun.
/// - Any other stop reason with a known generation must not be reported when the
///   returned text reaches a requested sequence in that generation.
pub fn anthropic_stop_sequence_reported(jsonl: &str) -> Verdict {
    let mut checked = 0usize;
    for (idx, line) in jsonl.lines().filter(|l| !l.trim().is_empty()).enumerate() {
        let record: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => return Verdict::Violation(format!("record {idx}: unparseable capture: {e}")),
        };
        let Some(requested) = record.get("stop_sequences").and_then(Value::as_array) else {
            return Verdict::Violation(format!("record {idx}: missing stop_sequences list"));
        };
        let requested: Vec<&str> = requested
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        let Some(text) = record.get("text").and_then(Value::as_str) else {
            return Verdict::Violation(format!("record {idx}: missing text"));
        };
        let Some(stop_reason) = record.get("stop_reason").and_then(Value::as_str) else {
            return Verdict::Violation(format!("record {idx}: missing stop_reason"));
        };
        let reported = record.get("stop_sequence").and_then(Value::as_str);
        let generation = record.get("generation").and_then(Value::as_str);

        if stop_reason == "stop_sequence" {
            if let Err(reason) =
                reported_stop_sequence_fired(&requested, text, reported, generation)
            {
                return Verdict::Violation(format!("record {idx}: {reason}"));
            }
            checked += 1;
            continue;
        }

        if let Some(seq) = reported {
            return Verdict::Violation(format!(
                "record {idx}: stop_sequence is {seq:?} but stop_reason is {stop_reason:?}"
            ));
        }
        if stop_reason == "max_tokens" {
            let budget = record.get("max_tokens").and_then(Value::as_u64);
            let used = record.get("output_tokens").and_then(Value::as_u64);
            if let (Some(budget), Some(used)) = (budget, used) {
                if used < budget {
                    return Verdict::Violation(format!(
                        "record {idx}: stop_reason is \"max_tokens\" but only {used} of \
                         {budget} tokens were used"
                    ));
                }
            }
            checked += 1;
            continue;
        }

        let Some(generation) = generation else {
            // Hosted upstream that did not report a stop sequence: nothing here
            // proves one was generated.
            continue;
        };
        // The returned text reached the start of a requested sequence that the
        // backend emitted, so that sequence ended the turn, not a natural stop.
        let hit = requested
            .iter()
            .filter_map(|s| generation.find(*s).map(|at| (at, *s)))
            .filter(|(at, _)| *at <= text.len())
            .min_by_key(|(at, s)| at + s.len());
        if let Some((_, seq)) = hit {
            return Verdict::Violation(format!(
                "record {idx}: generation hit requested stop sequence {seq:?} and the text \
                 reaches it, but the response reports stop_reason={stop_reason:?} \
                 stop_sequence=None"
            ));
        }
        checked += 1;
    }
    if checked == 0 {
        return Verdict::Violation("capture holds no decidable exchange".to_owned());
    }
    Verdict::Conformant
}

/// Invariant (bug 097): a registration that the tool accepts and later hands
/// back must also be resolvable by the transfer path.
///
/// Registration and lookup are two different code paths over the same
/// descriptor list. A tool that normalizes a descriptor on the way in, and again
/// on one lookup but not the other, produces a registration that deregistration
/// can find and the transfer path can never resolve. The caller is left holding
/// memory it can free but not use.
///
/// NIXL is the recorded case. `nixlSecDescList::normalizeSecDesc()` rewrites
/// `len == 0` to `SIZE_MAX` for `BLK_SEG`, `OBJ_SEG` and `FILE_SEG`
/// (`src/infra/mem_section.h:131`), and `normalizeQuery()` repeats it inside
/// `getIndex()` (`mem_section.h:150`). `getCoveringIndex()` does not, and
/// `nixlBasicDesc::covers()` evaluates `addr + len >= query.addr + query.len`,
/// which wraps when `len == SIZE_MAX` and `addr != 0`.
///
/// The invariant is stated over the trial record, so the same checker scores any
/// tool that registers memory in two stages. A cell is conformant unless it was
/// accepted for registration, can be deregistered by the descriptor that created
/// it, and yet cannot be resolved for a transfer the registration covers.
///
/// One JSON object per cell:
///
/// ```json
/// {"register": 0, "deregister": 0, "createXferReq": -4, "covered": true}
/// ```
///
/// `covered` is not an assertion by the caller. The harness computes it from the
/// addresses the cell actually used, and records `offset`, `reg_end` and
/// `xfer_end` alongside so the containment can be recomputed from the fixture. A
/// cell where the transfer range is *not* covered is correctly refused, so it is
/// conformant.
pub fn registration_resolvable_by_both_paths(cell: &str) -> Verdict {
    let value: Value = match serde_json::from_str(cell) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("cell record is not JSON: {e}")),
    };
    let Some(object) = value.as_object() else {
        return Verdict::Violation("cell record is not a JSON object".to_owned());
    };
    let int = |key: &str| -> Option<i64> { object.get(key).and_then(Value::as_i64) };
    let (Some(register), Some(deregister), Some(create), Some(covered)) = (
        int("register"),
        int("deregister"),
        int("createXferReq"),
        object.get("covered").and_then(Value::as_bool),
    ) else {
        return Verdict::Violation(
            "cell record needs integer `register`, `deregister` and `createXferReq`, and boolean `covered`"
                .to_owned(),
        );
    };

    if register != 0 || !covered {
        // Never registered, or the transfer asked for something outside the
        // registration. Refusing either is correct and proves nothing.
        return Verdict::Conformant;
    }
    if create == 0 {
        return Verdict::Conformant;
    }
    if deregister == 0 {
        return Verdict::Violation(format!(
            "registration was accepted and can be deregistered by the descriptor that created it, \
             but a transfer inside its range failed to resolve (status {create})"
        ));
    }
    Verdict::Conformant
}

/// Return the JSON body of a raw HTTP request or response capture.
fn http_json_body(raw: &str, label: &str) -> Result<Value, String> {
    let Some((head, body)) = raw.split_once("\r\n\r\n") else {
        return Err(format!("{label}: not a raw HTTP message"));
    };
    if head.lines().next().is_none_or(str::is_empty) {
        return Err(format!("{label}: missing request or status line"));
    }
    if body.is_empty() {
        return Err(format!("{label}: empty body"));
    }
    if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        return Err(format!(
            "{label}: chunked body must be de-chunked before comparison"
        ));
    }
    serde_json::from_str(body).map_err(|e| format!("{label}: body is not valid JSON: {e}"))
}

/// Compare two JSON numbers exactly. Integers are never compared through `f64`,
/// because every integer in `[2^53, 2^54)` shares one `float64` with a
/// neighbour, which is the rounding this invariant is written to catch.
///
/// A number beyond `u64::MAX` no longer fits a typed `serde_json` value, so it
/// arrives here as `f64` and the comparison cannot be exact. Such a value is
/// reported as equal to anything that rounds to the same `float64`, so this
/// checker does not cover integers above 2^64.
fn numbers_differ(client: &serde_json::Number, forwarded: &serde_json::Number) -> bool {
    if let (Some(client), Some(forwarded)) = (client.as_i64(), forwarded.as_i64()) {
        return client != forwarded;
    }
    if let (Some(client), Some(forwarded)) = (client.as_u64(), forwarded.as_u64()) {
        return client != forwarded;
    }
    client.as_f64() != forwarded.as_f64()
}

/// Walk both bodies and record every value the forwarded leg changed.
///
/// `allowed_fields` names the top-level request fields a hop may add or rewrite.
/// It applies only at the top level: a field the client sent inside a nested
/// object is never exempt, so a rounded `max_tokens` or `stream` buried in a
/// nested object is still reported.
fn value_diff(
    client: &Value,
    forwarded: &Value,
    path: &str,
    allowed_fields: &[&str],
    diffs: &mut Vec<String>,
) {
    match (client, forwarded) {
        (Value::Object(client), Value::Object(forwarded)) => {
            for (key, expected) in client {
                if path.is_empty() && allowed_fields.contains(&key.as_str()) {
                    continue;
                }
                match forwarded.get(key) {
                    Some(actual) => value_diff(
                        expected,
                        actual,
                        &format!("{path}/{key}"),
                        allowed_fields,
                        diffs,
                    ),
                    None => diffs.push(format!("{path}/{key} is absent from the forwarded body")),
                }
            }
            for key in forwarded.keys() {
                let declared = path.is_empty() && allowed_fields.contains(&key.as_str());
                if !client.contains_key(key) && !declared {
                    diffs.push(format!("{path}/{key} was added by the forwarded leg"));
                }
            }
        }
        (Value::Array(client), Value::Array(forwarded)) => {
            if client.len() != forwarded.len() {
                diffs.push(format!(
                    "{path}: array of {} entries forwarded as {}",
                    client.len(),
                    forwarded.len()
                ));
            }
            for (index, (expected, actual)) in client.iter().zip(forwarded.iter()).enumerate() {
                value_diff(
                    expected,
                    actual,
                    &format!("{path}/{index}"),
                    allowed_fields,
                    diffs,
                );
            }
        }
        (Value::Number(client), Value::Number(forwarded)) => {
            if numbers_differ(client, forwarded) {
                diffs.push(format!(
                    "{path}: client sent {client}, forwarded {forwarded}"
                ));
            }
        }
        (client, forwarded) => {
            if client != forwarded {
                diffs.push(format!(
                    "{path}: client sent {client}, forwarded {forwarded}"
                ));
            }
        }
    }
}

/// Invariant (bug 097): a gateway that decodes a request body into a generic
/// map and re-marshals it for every hop must forward the mathematical value of
/// every JSON number it does not intentionally change.
///
/// Go's `encoding/json` decodes a JSON number into `float64` unless the decoder
/// opts into `UseNumber`, and a `float64` holds integers exactly only up to
/// `2^53`. A record id of `9007199254740993` then leaves such a gateway as
/// `9007199254740992`, so the engine is asked for a value the client's schema
/// forbids and the client's own validator fails on a number the gateway chose.
///
/// The comparison is order-insensitive, because a re-marshaled Go map sorts its
/// keys and that is not the defect. `allowed_fields` names the top-level
/// orchestration fields a hop is allowed to add or rewrite, such as
/// disaggregation transfer parameters and the prefill token budget, so intended
/// edits are not reported while a change inside a nested object still is.
/// The client body must carry a `response_format/json_schema/schema` object, so
/// a capture that lost its schema fails instead of passing vacuously.
pub fn forwarded_body_preserves_values(
    client_http: &str,
    forwarded_http: &str,
    allowed_fields: &[&str],
) -> Verdict {
    let client = match http_json_body(client_http, "client request") {
        Ok(body) => body,
        Err(reason) => return Verdict::Violation(reason),
    };
    let forwarded = match http_json_body(forwarded_http, "forwarded request") {
        Ok(body) => body,
        Err(reason) => return Verdict::Violation(reason),
    };
    if client
        .pointer("/response_format/json_schema/schema")
        .is_none()
    {
        return Verdict::Violation(
            "client request carries no response_format/json_schema/schema to compare".to_owned(),
        );
    }
    if !client
        .pointer("/response_format/json_schema/schema")
        .is_some_and(Value::is_object)
    {
        return Verdict::Violation(
            "client response_format/json_schema/schema is not a JSON object".to_owned(),
        );
    }
    if forwarded
        .pointer("/response_format/json_schema/schema")
        .is_none()
    {
        return Verdict::Violation(
            "forwarded request carries no response_format/json_schema/schema".to_owned(),
        );
    }
    let mut diffs = Vec::new();
    value_diff(&client, &forwarded, "", allowed_fields, &mut diffs);
    match diffs.len() {
        0 => Verdict::Conformant,
        1 => Verdict::Violation(format!("1 value changed: {}", diffs[0])),
        count => Verdict::Violation(format!("{count} values changed: {}", diffs.join("; "))),
    }
}

/// Invariant (bug 100): an Anthropic server tool the client declares must reach
/// an Anthropic Messages upstream as the same definition.
///
/// A server tool is a `tools[]` entry whose `type` names a provider-run tool,
/// such as `web_search_20250305`, rather than `custom`. Anthropic runs it, so it
/// carries no `input_schema`. A gateway that rebuilds the tool list as client
/// functions forwards `{"name":"web_search","description":"","input_schema":{}}`
/// instead, and Anthropic rejects that with `400 tools.0.custom.input_schema.type:
/// Field required`. Claude Code's WebSearch tool then reports an API error and
/// returns no results.
///
/// Every server tool in the client body must appear in the forwarded body with
/// an equal JSON value; key order is ignored. Custom tools are not compared. The
/// client body must declare at least one server tool, so a capture that lost the
/// tool fails instead of passing vacuously.
pub fn anthropic_server_tools_forwarded(client_http: &str, forwarded_http: &str) -> Verdict {
    let client = match http_json_body(client_http, "client request") {
        Ok(body) => body,
        Err(reason) => return Verdict::Violation(reason),
    };
    let forwarded = match http_json_body(forwarded_http, "forwarded request") {
        Ok(body) => body,
        Err(reason) => return Verdict::Violation(reason),
    };
    let is_server_tool = |tool: &&Value| {
        tool.get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind != "custom")
    };
    let declared: Vec<&Value> = client
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(is_server_tool)
        .collect();
    if declared.is_empty() {
        return Verdict::Violation("client request declares no Anthropic server tool".to_owned());
    }
    let forwarded_tools: Vec<&Value> = forwarded
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    let mut problems = Vec::new();
    for tool in declared {
        let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
        let kind = tool.get("type").and_then(Value::as_str).unwrap_or_default();
        match forwarded_tools
            .iter()
            .find(|candidate| candidate.get("name").and_then(Value::as_str) == Some(name))
        {
            None => problems.push(format!("server tool {name:?} ({kind}) was not forwarded")),
            Some(sent) if *sent == tool => {}
            Some(sent) => problems.push(format!(
                "server tool {name:?} ({kind}) was forwarded as {sent}"
            )),
        }
    }
    if problems.is_empty() {
        Verdict::Conformant
    } else {
        Verdict::Violation(problems.join("; "))
    }
}

/// Reason returned when a gateway answers a request successfully after removing
/// a declared tool that its target cannot express. Tests match this string so
/// an unrelated parse failure cannot pass as the 101 finding.
pub const HOST_TOOL_SILENTLY_ERASED: &str =
    "gateway returned success after erasing a declared host tool the target cannot express";

/// Invariant (bug 101): a tool the caller declared is either carried to the
/// target in some representation, or the request is refused. Returning HTTP 2xx
/// after deleting a tool the target cannot express leaves the caller believing
/// the model can use it while the model was never told, and nothing on the wire
/// records the loss.
///
/// `client_status` is the status the gateway returned to the caller. A non-2xx
/// status is conformant: failing closed is the correct behavior for a target
/// that has no representation. Function and custom tools are excluded because
/// every dialect can express them, so their survival says nothing about this
/// invariant.
pub fn host_tool_not_silently_erased(
    client_status: u16,
    client_body: &str,
    forwarded_body: &str,
) -> Verdict {
    let Ok(client) = serde_json::from_str::<Value>(client_body) else {
        return Verdict::Violation("client request body is not valid JSON".into());
    };
    let Ok(forwarded) = serde_json::from_str::<Value>(forwarded_body) else {
        return Verdict::Violation("forwarded request body is not valid JSON".into());
    };
    if !client.is_object() {
        return Verdict::Violation("client request body is not a JSON object".into());
    }
    if !forwarded.is_object() {
        return Verdict::Violation("forwarded request body is not a JSON object".into());
    }

    // Each declared host tool, as the tokens that prove it reached the target.
    let mut declared: Vec<(String, Vec<String>)> = Vec::new();
    for tool in client
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(kind) = tool.get("type").and_then(Value::as_str) else {
            continue; // untyped tools are function tools in the Responses dialect
        };
        if matches!(kind, "function" | "custom") {
            continue;
        }
        let tokens = ["server_label", "server_url", "name"]
            .into_iter()
            .filter_map(|field| tool.get(field).and_then(Value::as_str))
            .map(str::to_owned)
            .chain([kind.to_owned()])
            .collect();
        declared.push((kind.to_owned(), tokens));
    }
    if declared.is_empty() || !(200..300).contains(&client_status) {
        return Verdict::Conformant;
    }

    // Every string anywhere in the forwarded tools array, in any dialect shape.
    let forwarded_tools = forwarded.get("tools").cloned().unwrap_or(Value::Null);
    let mut present = Vec::new();
    collect_strings(&forwarded_tools, &mut present);

    let erased: Vec<&str> = declared
        .iter()
        .filter(|(_, tokens)| !tokens.iter().all(|token| present.contains(token)))
        .map(|(kind, _)| kind.as_str())
        .collect();
    if erased.is_empty() {
        return Verdict::Conformant;
    }
    Verdict::Violation(format!(
        "{HOST_TOOL_SILENTLY_ERASED}: {erased:?} absent from the forwarded tools array"
    ))
}

/// Collect the tools a Responses request declared: the names offered at the top
/// level with no namespace, and the `(namespace, name)` pairs offered inside
/// `namespace` containers.
fn declared_responses_tools(request: &Value) -> (HashSet<String>, Vec<(String, String)>) {
    fn walk(
        tool: &Value,
        namespace: Option<&str>,
        plain: &mut HashSet<String>,
        namespaced: &mut Vec<(String, String)>,
    ) {
        let Some(tool) = tool.as_object() else { return };
        match tool.get("type").and_then(Value::as_str) {
            Some("namespace") => {
                let container = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty());
                let Some(children) = tool.get("tools").and_then(Value::as_array) else {
                    return;
                };
                for child in children {
                    // A nested container keeps its own name; the innermost
                    // namespace is the one that identifies the tool.
                    match container {
                        Some(container)
                            if child.get("type").and_then(Value::as_str) != Some("namespace") =>
                        {
                            if let Some(name) = child.get("name").and_then(Value::as_str) {
                                namespaced.push((container.to_string(), name.to_string()));
                            }
                        }
                        _ => walk(child, container, plain, namespaced),
                    }
                }
            }
            _ => {
                if let Some(namespace) = namespace {
                    if let Some(name) = tool.get("name").and_then(Value::as_str) {
                        namespaced.push((namespace.to_string(), name.to_string()));
                    }
                } else {
                    let nested = tool
                        .get("function")
                        .and_then(Value::as_object)
                        .and_then(|function| function.get("name"))
                        .and_then(Value::as_str);
                    if let Some(name) = tool
                        .get("name")
                        .and_then(Value::as_str)
                        .or(nested)
                        .filter(|name| !name.is_empty())
                    {
                        plain.insert(name.to_string());
                    }
                }
            }
        }
    }

    let mut plain = HashSet::new();
    let mut namespaced = Vec::new();
    if let Some(tools) = request.get("tools").and_then(Value::as_array) {
        for tool in tools {
            walk(tool, None, &mut plain, &mut namespaced);
        }
    }
    (plain, namespaced)
}

/// Collect each distinct `function_call` a Responses response emitted, from a
/// buffered body or from SSE frames. A streamed call appears on more than one
/// frame, so results are deduplicated by call id.
fn returned_function_calls(response_raw: &str) -> Vec<Value> {
    fn walk(value: &Value, out: &mut Vec<Value>) {
        match value {
            Value::Array(items) => items.iter().for_each(|item| walk(item, out)),
            Value::Object(map) => {
                if matches!(
                    map.get("type").and_then(Value::as_str),
                    Some("function_call" | "response.function_call_arguments.done")
                ) {
                    out.push(Value::Object(map.clone()));
                }
                map.values().for_each(|value| walk(value, out));
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    let trimmed = response_raw.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(value) = serde_json::from_str::<Value>(response_raw) {
            walk(&value, &mut out);
        }
    } else {
        for payload in sse_data_json(response_raw) {
            walk(&payload, &mut out);
        }
    }

    let mut seen = HashSet::new();
    out.retain(|call| {
        let key = (
            call.get("call_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            call.get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            call.get("namespace")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
        seen.insert(key)
    });
    out
}

/// Invariant (bug 102): a returned `function_call` must not be given a
/// `namespace` the model did not choose. The client dispatches on the exact
/// `(namespace, name)` pair, so a namespace added to a call the model made
/// against a top-level tool sends it to a server the model never picked.
///
/// The returned call alone cannot tell a hijack from a valid restore: both are
/// `{"name": "search", "namespace": "mcp__docs__"}`. Only the name the backend
/// was recorded calling upstream separates them, so each record must carry
/// `called_upstream_name`. When that name is the bare name of a tool the request
/// also declared at the top level, the call is the top-level tool and any
/// namespace on it is a hijack. Otherwise the namespace is a correct restore.
///
/// Reads the recorded client request, the recorded upstream call name and the
/// recorded client response, so the checker names no gateway function.
///
/// Bounded: it assumes one call per record and that the gateway adds a namespace
/// without also renaming the call. A gateway that renamed the call, or a
/// response carrying several calls behind one recorded upstream name, needs
/// evidence this shape does not carry.
pub fn codex_namespace_only_applies_to_namespaced_tools(
    capture_jsonl: &str,
    expected_trials: usize,
) -> Verdict {
    if expected_trials == 0 {
        return Verdict::Violation("namespace checker received an empty invariant".into());
    }
    let mut trials = 0usize;
    let mut calls = 0usize;
    let mut wrong: Vec<String> = Vec::new();
    for line in capture_jsonl.lines().filter(|line| !line.trim().is_empty()) {
        let record: Value = match serde_json::from_str(line) {
            Ok(record) => record,
            Err(error) => {
                return Verdict::Violation(format!("capture is not valid JSONL: {error}"));
            }
        };
        let (Some(request_raw), Some(response_raw)) = (
            record
                .get("client_request_body_raw")
                .and_then(Value::as_str),
            record
                .get("client_response_body_raw")
                .and_then(Value::as_str),
        ) else {
            return Verdict::Violation("capture is missing a client request or response".into());
        };
        let Some(called_upstream_name) = record
            .get("called_upstream_name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        else {
            return Verdict::Violation(
                "capture is missing the upstream name the backend called, so a hijack \
                 cannot be told apart from a valid restore"
                    .into(),
            );
        };
        let request: Value = match serde_json::from_str(request_raw) {
            Ok(request) => request,
            Err(error) => {
                return Verdict::Violation(format!(
                    "captured client request is not valid JSON: {error}"
                ));
            }
        };
        let (plain, namespaced) = declared_responses_tools(&request);
        trials += 1;
        for call in returned_function_calls(response_raw) {
            calls += 1;
            let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
            let Some(namespace) = call.get("namespace").and_then(Value::as_str) else {
                continue;
            };
            let declared = namespaced
                .iter()
                .any(|(declared, tool)| declared == namespace && tool == name);
            if !declared {
                wrong.push(format!(
                    "came back as {namespace}/{name}, which the request never declared"
                ));
            } else if called_upstream_name == name && plain.contains(name) {
                wrong.push(format!(
                    "the backend called the bare top-level tool {name:?} and it came back \
                     as namespace {namespace:?}"
                ));
            }
        }
    }
    if trials != expected_trials {
        return Verdict::Violation(format!("expected {expected_trials} trials, found {trials}"));
    }
    if let Some(first) = wrong.first() {
        return Verdict::Violation(format!(
            "{}/{} returned calls carry a namespace the model did not choose: {first}",
            wrong.len(),
            calls
        ));
    }
    Verdict::Conformant
}

/// Message prefix for [`replayed_calls_keep_returned_namespace`].
pub const REPLAYED_CALL_NAMESPACE_CHANGED: &str =
    "a replayed function_call does not carry the namespace the provider returned";

/// Collect `call_id -> namespace` for every `function_call` in OpenAI Responses
/// bodies, buffered or SSE. A call seen with a namespace on any frame keeps it.
fn returned_call_namespaces(bodies: &[&str]) -> BTreeMap<String, Option<String>> {
    fn walk(value: &Value, out: &mut BTreeMap<String, Option<String>>) {
        match value {
            Value::Array(items) => items.iter().for_each(|item| walk(item, out)),
            Value::Object(map) => {
                if map.get("type").and_then(Value::as_str) == Some("function_call") {
                    if let Some(call_id) = map.get("call_id").and_then(Value::as_str) {
                        let namespace = map
                            .get("namespace")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let entry = out.entry(call_id.to_owned()).or_insert(None);
                        if namespace.is_some() {
                            *entry = namespace;
                        }
                    }
                }
                map.values().for_each(|value| walk(value, out));
            }
            _ => {}
        }
    }
    let mut out = BTreeMap::new();
    for body in bodies {
        match serde_json::from_str::<Value>(body) {
            Ok(value) => walk(&value, &mut out),
            Err(_) => sse_data_json(body)
                .iter()
                .for_each(|value| walk(value, &mut out)),
        }
    }
    out
}

/// Invariant (bug 103): when a gateway replays a model's `function_call` to an
/// OpenAI Responses backend, the replayed item carries exactly the `namespace`
/// the provider returned on that call. OpenAI sets a namespace on a call to a tool that
/// tool search loaded on some models and paths, returns it to the client, and
/// rejects a replay without it (`400 Missing namespace for function_call`). A
/// gateway that rebuilds the history from a dialect with no namespace field,
/// such as an Anthropic `tool_use`, has to restore it.
///
/// Reads the provider's earlier response bodies and the forwarded request body,
/// so it names no gateway function and makes no assumption about which models
/// assign a namespace. Calls are matched by `call_id`. A call the provider
/// returned without a namespace is matched but not judged: OpenAI accepted its
/// replay both with and without one. Evidence in which no replayed call matches
/// a returned call does not exercise the invariant and is refused.
pub fn replayed_calls_keep_returned_namespace(
    provider_responses: &[&str],
    forwarded_body: &str,
) -> Verdict {
    let Ok(request) = serde_json::from_str::<Value>(forwarded_body) else {
        return Verdict::Violation("forwarded request body is not valid JSON".into());
    };
    let Some(input) = request.get("input").and_then(Value::as_array) else {
        return Verdict::Violation("forwarded request has no input array".into());
    };
    let returned = returned_call_namespaces(provider_responses);

    let mut judged = 0usize;
    let mut changed = Vec::new();
    for item in input {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            continue;
        }
        let Some(call_id) = item.get("call_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(expected) = returned.get(call_id) else {
            continue;
        };
        judged += 1;
        let replayed = item.get("namespace").and_then(Value::as_str);
        if expected.is_some() && replayed != expected.as_deref() {
            let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
            changed.push(format!(
                "{name} ({call_id}) returned with namespace {expected:?}, replayed with {replayed:?}"
            ));
        }
    }
    if judged == 0 {
        return Verdict::Violation(
            "no replayed function_call matches a call the provider returned".into(),
        );
    }
    if let Some(first) = changed.first() {
        return Verdict::Violation(format!(
            "{REPLAYED_CALL_NAMESPACE_CHANGED}: {} of {judged} call(s), first: {first}",
            changed.len()
        ));
    }
    Verdict::Conformant
}

/// Message prefix for [`client_cache_breakpoints_reach_provider`].
pub const CLIENT_CACHE_BREAKPOINT_DROPPED: &str =
    "a prompt-cache breakpoint the client sent never reaches the provider";

/// Anthropic accepts at most four `cache_control` breakpoints per request, and
/// every dialect that carries one derives from that ceiling.
const MAX_CACHE_BREAKPOINTS: usize = 4;

fn is_marker(value: Option<&Value>) -> bool {
    value.is_some_and(Value::is_object)
}

/// Breakpoints an OpenAI Chat Completions client asked for: one for a
/// message-level `cache_control`, one for each content block that carries it,
/// and one for each tool that carries it.
fn client_cache_breakpoints(request: &Value) -> usize {
    let messages = request
        .get("messages")
        .and_then(Value::as_array)
        .map_or(&[] as &[Value], |v| v.as_slice());
    let in_messages: usize = messages
        .iter()
        .map(|message| {
            usize::from(is_marker(message.get("cache_control")))
                + message
                    .get("content")
                    .and_then(Value::as_array)
                    .map_or(0, |blocks| {
                        blocks
                            .iter()
                            .filter(|block| is_marker(block.get("cache_control")))
                            .count()
                    })
        })
        .sum();
    let in_tools = request
        .get("tools")
        .and_then(Value::as_array)
        .map_or(0, |tools| {
            tools
                .iter()
                .filter(|tool| is_marker(tool.get("cache_control")))
                .count()
        });
    in_messages + in_tools
}

/// Provider-native breakpoint keys: Anthropic and OpenAI-compatible
/// `cache_control`, Bedrock `cachePoint`, OpenAI `prompt_cache_breakpoint`.
const BREAKPOINT_KEYS: [&str; 3] = ["cache_control", "cachePoint", "prompt_cache_breakpoint"];

fn own_breakpoints(item: &Value) -> usize {
    BREAKPOINT_KEYS
        .iter()
        .filter(|key| is_marker(item.get(**key)))
        .count()
}

/// Breakpoints on a list of content blocks, including blocks nested in a
/// `tool_result` or Bedrock `toolResult` block.
fn block_breakpoints(blocks: Option<&Value>) -> usize {
    blocks.and_then(Value::as_array).map_or(0, |blocks| {
        blocks
            .iter()
            .map(|block| {
                own_breakpoints(block)
                    + block_breakpoints(block.get("content"))
                    + block_breakpoints(block.get("toolResult").and_then(|r| r.get("content")))
            })
            .sum()
    })
}

/// Every breakpoint a forwarded request carries, read only where a provider
/// dialect puts one: the request itself (Anthropic automatic caching), system
/// blocks, a message or its content blocks (Anthropic Messages, OpenAI-compatible
/// Chat, Bedrock Converse), Responses input items and their content, and tool
/// definitions (`tools[]`, Bedrock `toolConfig.tools[]`). A field that only
/// happens to be named `cache_control`, such as a tool parameter, is not a
/// breakpoint.
fn json_list(value: Option<&Value>) -> &[Value] {
    value
        .and_then(Value::as_array)
        .map_or(&[] as &[Value], |v| v.as_slice())
}

fn item_breakpoints(items: &[Value]) -> usize {
    items
        .iter()
        .map(|item| own_breakpoints(item) + block_breakpoints(item.get("content")))
        .sum()
}

fn forwarded_cache_breakpoints(request: &Value) -> usize {
    own_breakpoints(request)
        + block_breakpoints(request.get("system"))
        + item_breakpoints(json_list(request.get("messages")))
        + item_breakpoints(json_list(request.get("input")))
        + json_list(request.get("tools"))
            .iter()
            .map(own_breakpoints)
            .sum::<usize>()
        + json_list(request.get("toolConfig").and_then(|c| c.get("tools")))
            .iter()
            .map(own_breakpoints)
            .sum::<usize>()
}

/// Invariant (bug 105): a prompt-cache breakpoint the client sent reaches the
/// provider. A Chat Completions client may mark a message with `cache_control`
/// on the message itself or on one of its content blocks; either way the
/// forwarded request has to carry at least as many provider-native breakpoints
/// as the client asked for, up to the four Anthropic allows. Providers that
/// cache only on explicit breakpoints (Anthropic, and Anthropic models behind
/// OpenRouter or Bedrock) otherwise bill the whole prompt at the uncached rate
/// on every turn.
///
/// Counts markers rather than matching positions, so it accepts any placement a
/// gateway chooses (for example moving a message-level marker onto the
/// message's last block) and names no gateway function. Every marked block
/// counts on its own, so losing one of two markers in a message is caught, and
/// only real breakpoint locations count on the forwarded side. A client request
/// with no marker does not exercise the invariant and is refused.
pub fn client_cache_breakpoints_reach_provider(client_body: &str, forwarded_body: &str) -> Verdict {
    let Ok(client) = serde_json::from_str::<Value>(client_body) else {
        return Verdict::Violation("client request body is not valid JSON".into());
    };
    let Ok(forwarded) = serde_json::from_str::<Value>(forwarded_body) else {
        return Verdict::Violation("forwarded request body is not valid JSON".into());
    };
    let requested = client_cache_breakpoints(&client).min(MAX_CACHE_BREAKPOINTS);
    if requested == 0 {
        return Verdict::Violation(
            "client request carries no cache_control breakpoint, so it does not exercise the invariant"
                .into(),
        );
    }
    let delivered = forwarded_cache_breakpoints(&forwarded);
    if delivered < requested {
        return Verdict::Violation(format!(
            "{CLIENT_CACHE_BREAKPOINT_DROPPED}: client asked for {requested}, forwarded body carries {delivered}"
        ));
    }
    Verdict::Conformant
}

pub const WORKER_LOSS_SURFACED: &str = "worker loss surfaced to the client";

/// Invariant (106): when the worker serving a stream dies and the request is
/// one the gateway documents as migratable, the loss stays invisible to the
/// client. The stream carries no error event, ends in the endpoint's normal
/// terminal state, and every tool call it starts finishes with arguments that
/// parse as JSON.
///
/// The precondition matters. Dynamo documents guided-decoding requests,
/// including tool calls under its default structural tags, as excluded from
/// migration, so a loss on such a request reaching the client is documented
/// behavior, not a violation of this invariant. The caller supplies a stream
/// recorded while a worker was killed mid-stream; the checker judges only what
/// the client received and names no gateway function. Malformed SSE data, a
/// stream with no JSON data, or an endpoint without a rule fails closed.
pub fn worker_loss_stays_invisible(endpoint: &str, sse_body: &str) -> Verdict {
    let payloads = match strict_sse_payloads(sse_body) {
        Ok(payloads) => payloads,
        Err(bad) => return surfaced(&format!("malformed SSE data {bad}")),
    };
    if payloads.is_empty() {
        return Verdict::Violation("stream carried no JSON data".into());
    }
    match endpoint {
        "/v1/chat/completions" => chat_stream_survives(&payloads),
        "/v1/messages" => messages_stream_survives(&payloads),
        "/v1/responses" => responses_stream_survives(&payloads),
        _ => Verdict::Violation(format!("no rule for endpoint {endpoint:?}")),
    }
}

/// Every SSE event's `data` field as JSON, joining multi-line data per the SSE
/// spec and skipping `[DONE]`. Unlike `sse_data_json`, a data field that is not
/// JSON is an error rather than silently dropped, because a client SDK rejects it.
fn strict_sse_payloads(body: &str) -> Result<Vec<Value>, String> {
    let mut payloads = Vec::new();
    let mut data: Vec<&str> = Vec::new();
    let mut flush = |data: &mut Vec<&str>| -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        let joined = data.join("\n");
        data.clear();
        if joined == "[DONE]" {
            return Ok(());
        }
        serde_json::from_str::<Value>(&joined)
            .map(|value| payloads.push(value))
            .map_err(|_| truncate_for_reason(&joined))
    };
    for line in body.lines() {
        if line.is_empty() {
            flush(&mut data)?;
        } else if let Some(rest) = line.strip_prefix("data:") {
            data.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    flush(&mut data)?;
    Ok(payloads)
}

fn surfaced(detail: &str) -> Verdict {
    Verdict::Violation(format!(
        "{WORKER_LOSS_SURFACED}: {}",
        truncate_for_reason(detail)
    ))
}

fn unparseable_arguments(arguments: &[String]) -> Option<Verdict> {
    arguments.iter().find_map(|args| {
        let args = if args.is_empty() { "{}" } else { args.as_str() };
        serde_json::from_str::<Value>(args)
            .err()
            .map(|error| surfaced(&format!("tool call arguments are not JSON ({error})")))
    })
}

fn kind(payload: &Value) -> &str {
    payload.get("type").and_then(Value::as_str).unwrap_or("")
}

fn chat_stream_survives(payloads: &[Value]) -> Verdict {
    if let Some(error) = payloads.iter().find_map(|p| p.get("error")) {
        return surfaced(&format!("error event {error}"));
    }
    let mut arguments: BTreeMap<u64, String> = BTreeMap::new();
    let mut finished = false;
    for choice in payloads
        .iter()
        .filter_map(|p| p.get("choices").and_then(Value::as_array))
        .flatten()
    {
        finished |= choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .is_some();
        for call in choice
            .pointer("/delta/tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let index = call.get("index").and_then(Value::as_u64).unwrap_or(0);
            let piece = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("");
            arguments.entry(index).or_default().push_str(piece);
        }
    }
    if !finished {
        return surfaced("stream ended without a finish_reason");
    }
    let arguments: Vec<String> = arguments.into_values().collect();
    unparseable_arguments(&arguments).unwrap_or(Verdict::Conformant)
}

fn messages_stream_survives(payloads: &[Value]) -> Verdict {
    if let Some(error) = payloads.iter().find(|p| kind(p) == "error") {
        return surfaced(&format!("error event {error}"));
    }
    let mut tool_blocks: BTreeMap<u64, String> = BTreeMap::new();
    for payload in payloads {
        let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0);
        match kind(payload) {
            "content_block_start"
                if payload
                    .pointer("/content_block/type")
                    .and_then(Value::as_str)
                    == Some("tool_use") =>
            {
                tool_blocks.insert(index, String::new());
            }
            "content_block_delta" => {
                if let (Some(buffer), Some(piece)) = (
                    tool_blocks.get_mut(&index),
                    payload
                        .pointer("/delta/partial_json")
                        .and_then(Value::as_str),
                ) {
                    buffer.push_str(piece);
                }
            }
            _ => {}
        }
    }
    let stopped = payloads.iter().any(|p| kind(p) == "message_stop");
    let stop_reason = payloads
        .iter()
        .filter(|p| kind(p) == "message_delta")
        .find_map(|p| p.pointer("/delta/stop_reason").and_then(Value::as_str));
    if !stopped || stop_reason.is_none() {
        return surfaced("stream ended without message_stop and a stop_reason");
    }
    let arguments: Vec<String> = tool_blocks.into_values().collect();
    unparseable_arguments(&arguments).unwrap_or(Verdict::Conformant)
}

fn responses_stream_survives(payloads: &[Value]) -> Verdict {
    if let Some(failure) = payloads
        .iter()
        .find(|p| matches!(kind(p), "error" | "response.failed"))
    {
        let detail = failure
            .pointer("/response/error")
            .unwrap_or(failure)
            .to_string();
        return surfaced(&format!("{} {detail}", kind(failure)));
    }
    let terminal = payloads
        .iter()
        .map(kind)
        .filter(|k| matches!(*k, "response.completed" | "response.incomplete"))
        .count();
    if terminal != 1 {
        return surfaced(&format!(
            "expected one completed or incomplete terminal event, saw {terminal}"
        ));
    }
    // Every function call the stream starts must finish with its arguments,
    // from `function_call_arguments.done` or the finished output item.
    let mut started: BTreeSet<u64> = BTreeSet::new();
    let mut finished: BTreeMap<u64, String> = BTreeMap::new();
    for payload in payloads {
        let index = payload.get("output_index").and_then(Value::as_u64);
        let is_call =
            payload.pointer("/item/type").and_then(Value::as_str) == Some("function_call");
        match (kind(payload), index) {
            ("response.output_item.added", Some(i)) if is_call => {
                started.insert(i);
            }
            ("response.function_call_arguments.done", Some(i)) => {
                started.insert(i);
                if let Some(args) = payload.get("arguments").and_then(Value::as_str) {
                    finished.insert(i, args.to_owned());
                }
            }
            ("response.output_item.done", Some(i)) if is_call => {
                started.insert(i);
                if let Some(args) = payload.pointer("/item/arguments").and_then(Value::as_str) {
                    finished.entry(i).or_insert_with(|| args.to_owned());
                }
            }
            _ => {}
        }
    }
    if let Some(open) = started.iter().find(|i| !finished.contains_key(i)) {
        return surfaced(&format!(
            "function call at output_index {open} started but never finished"
        ));
    }
    let arguments: Vec<String> = finished.into_values().collect();
    unparseable_arguments(&arguments).unwrap_or(Verdict::Conformant)
}

pub const TOOL_RESULT_IMAGE_DROPPED: &str = "tool-result image dropped before the provider";
pub const TOOL_RESULT_TURN_REJECTED: &str = "provider rejected the forwarded tool-result turn";

/// Base64 payload of a data URL, or `None` for a remote URL.
fn data_url_payload(url: &str) -> Option<&str> {
    url.strip_prefix("data:")?
        .split_once(',')
        .map(|(_, data)| data)
}

/// Every base64 image a client returned inside a tool result, in the three
/// request dialects: Chat Completions `tool` messages, Anthropic `tool_result`
/// blocks, and Responses `function_call_output` items.
fn client_tool_result_images(request: &Value) -> Vec<String> {
    let mut images = Vec::new();
    let mut push = |data: Option<&str>| {
        if let Some(data) = data.filter(|d| !d.is_empty()) {
            images.push(data.to_owned());
        }
    };
    for message in request["messages"].as_array().into_iter().flatten() {
        let blocks = message["content"].as_array().into_iter().flatten();
        if message["role"] == "tool" {
            for block in blocks.filter(|b| b["type"] == "image_url") {
                let url = block["image_url"]["url"]
                    .as_str()
                    .or_else(|| block["image_url"].as_str());
                push(url.and_then(data_url_payload));
            }
            continue;
        }
        for result in blocks.filter(|b| b["type"] == "tool_result") {
            for block in result["content"].as_array().into_iter().flatten() {
                if block["type"] == "image" && block["source"]["type"] == "base64" {
                    push(block["source"]["data"].as_str());
                }
            }
        }
    }
    for item in request["input"].as_array().into_iter().flatten() {
        if item["type"] != "function_call_output" {
            continue;
        }
        for block in item["output"].as_array().into_iter().flatten() {
            if block["type"] == "input_image" {
                push(block["image_url"].as_str().and_then(data_url_payload));
            }
        }
    }
    images
}

/// Base64 payload of one image part in any of the four request dialects the
/// harness records: Gemini `inline_data` / `inlineData` with an image MIME type,
/// Chat `image_url`, Anthropic `image` and Responses `input_image`, the last two
/// as data URLs. Text, tool arguments and JSON function responses are never
/// image parts, so a data URL pasted into them is not an image.
fn image_part_payload(part: &Value) -> Option<&str> {
    if let Some(blob) = part.get("inline_data").or_else(|| part.get("inlineData")) {
        let mime = blob
            .get("mime_type")
            .or_else(|| blob.get("mimeType"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        return blob["data"].as_str().filter(|_| mime.starts_with("image/"));
    }
    match part["type"].as_str()? {
        "image_url" => part["image_url"]["url"]
            .as_str()
            .or_else(|| part["image_url"].as_str())
            .and_then(data_url_payload),
        "input_image" => part["image_url"].as_str().and_then(data_url_payload),
        "image" if part["source"]["type"] == "base64" => part["source"]["data"].as_str(),
        _ => None,
    }
}

/// The parts or content blocks of one forwarded turn.
fn turn_parts(turn: &Value) -> impl Iterator<Item = &Value> {
    ["parts", "content", "output"]
        .into_iter()
        .filter_map(|key| turn[key].as_array())
        .flatten()
}

/// Whether a forwarded turn carries a tool result: a Chat `tool` message, a
/// Responses `function_call_output` item, or a Gemini or Anthropic turn holding
/// a function response or `tool_result` block.
fn is_tool_result_turn(turn: &Value) -> bool {
    turn["role"] == "tool"
        || turn["type"] == "function_call_output"
        || turn_parts(turn).any(|part| {
            part.get("function_response").is_some()
                || part.get("functionResponse").is_some()
                || part["type"] == "tool_result"
        })
}

/// Image payloads a forwarded turn carries as image parts, either directly or
/// one level inside a Gemini function response's `parts` or an Anthropic
/// `tool_result` block's `content`.
fn turn_images<'a>(turn: &'a Value, out: &mut Vec<&'a str>) {
    for part in turn_parts(turn) {
        out.extend(image_part_payload(part));
        let inner = part
            .get("function_response")
            .or_else(|| part.get("functionResponse"))
            .map_or(&part["content"], |response| &response["parts"]);
        out.extend(
            inner
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(image_part_payload),
        );
    }
}

/// Every image payload the forwarded body delivers with a tool result: image
/// parts inside a tool-result turn, plus the user turn that immediately follows
/// a run of tool-result turns, where a gateway may move media that its target's
/// tool messages cannot carry. Images anywhere else in the history are not
/// tool-result delivery.
fn forwarded_tool_result_images(body: &Value) -> Vec<&str> {
    let turns = ["contents", "messages", "input"]
        .into_iter()
        .find_map(|key| body[key].as_array())
        .map_or(&[][..], Vec::as_slice);
    let mut images = Vec::new();
    let mut after_tool_result = false;
    for turn in turns {
        if is_tool_result_turn(turn) {
            turn_images(turn, &mut images);
            after_tool_result = true;
        } else {
            if after_tool_result && turn["role"] == "user" {
                turn_images(turn, &mut images);
            }
            after_tool_result = false;
        }
    }
    images
}

/// Invariant (107): an image a client returns in a tool result reaches the
/// provider as an image with that tool result, and the provider accepts the
/// turn that carries it. A screenshot or file an agent's tool produced is the
/// context the next model turn needs; dropping it blinds the model, and a shape
/// the provider refuses turns every later turn into the same error for as long
/// as the client replays that tool result.
///
/// Placement-agnostic within the tool-result turn: the image may sit nested in
/// a function response or `tool_result` block, beside it in the same turn, or
/// in the user turn right after it, in any of the four recorded dialects. Only
/// image parts count. A data URL pasted into text or a JSON function response
/// (the #23712 shape, which a provider accepts with 200 and cannot see) and a
/// matching image elsewhere in the history are not delivery, and a body in an
/// unrecognized dialect has no tool-result turn and fails closed. The
/// provider's own status code then judges whether the shape was acceptable, so
/// the checker names no gateway function. A client request with no
/// tool-result image does not exercise the invariant and is refused.
pub fn tool_result_images_reach_provider(
    client_body: &str,
    forwarded_body: &str,
    provider_status: u16,
    provider_body: &str,
) -> Verdict {
    let Ok(client) = serde_json::from_str::<Value>(client_body) else {
        return Verdict::Violation("client request body is not valid JSON".into());
    };
    let Ok(forwarded) = serde_json::from_str::<Value>(forwarded_body) else {
        return Verdict::Violation("forwarded request body is not valid JSON".into());
    };
    let images = client_tool_result_images(&client);
    if images.is_empty() {
        return Verdict::Violation(
            "client request carries no tool-result image, so it does not exercise the invariant"
                .into(),
        );
    }
    let delivered = forwarded_tool_result_images(&forwarded);
    let mut wanted: BTreeMap<&str, usize> = BTreeMap::new();
    for image in &images {
        *wanted.entry(image.as_str()).or_default() += 1;
    }
    for (image, count) in wanted {
        let found = delivered.iter().filter(|d| **d == image).count();
        if found < count {
            return Verdict::Violation(format!(
                "{TOOL_RESULT_IMAGE_DROPPED}: client sent {count}, forwarded tool-result turns carry {found}"
            ));
        }
    }
    if !(200..300).contains(&provider_status) {
        let reason = serde_json::from_str::<Value>(provider_body)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
            .unwrap_or_else(|| provider_body.chars().take(200).collect());
        return Verdict::Violation(format!(
            "{TOOL_RESULT_TURN_REJECTED}: HTTP {provider_status}: {reason}"
        ));
    }
    Verdict::Conformant
}

/// Invariant (bug 098): a virtual key scoped to a set of models MUST NOT be
/// served by a model outside that set, whichever request field names the
/// model. The image handlers bind `model` from `?model=` or the
/// `/openai/deployments/{model:path}/...` segment and prefer it over the body,
/// while the access check reads only the body.
///
/// `allowed_models` is the key's `models` list. The effective model is the
/// URL-bound value when present (that is what the handlers route on), else the
/// body value. A request whose effective model is outside the set must be
/// rejected with 403 before any upstream call; one inside the set must be
/// served. Both directions are checked so a gateway that rejects everything
/// cannot pass.
pub fn allowlist_bounds_served_model(
    client_request: &str,
    client_response: &str,
    upstream_requests: &str,
    allowed_models: &[&str],
) -> Verdict {
    let request = client_request.replace("\r\n", "\n");
    let response = client_response.replace("\r\n", "\n");
    let Some((head, body)) = request.split_once("\n\n") else {
        return Verdict::Violation("client request has no header/body separator".into());
    };
    let Some(request_line) = head.lines().next() else {
        return Verdict::Violation("client request has no request line".into());
    };
    let mut parts = request_line.split_whitespace();
    let (Some(_method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Verdict::Violation("client request has a malformed request line".into());
    };
    if !version.starts_with("HTTP/") || parts.next().is_some() {
        return Verdict::Violation("client request has a malformed request line".into());
    }

    let url_model = url_bound_model(target);
    let body_model = body_model(head, body);
    let Some(effective) = url_model.as_deref().or(body_model.as_deref()) else {
        return Verdict::Violation("request names no model in the URL or body".into());
    };

    let status = response
        .lines()
        .find(|line| line.starts_with("HTTP/"))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    let reached_upstream = upstream_requests
        .lines()
        .any(|line| !line.trim().is_empty());
    let allowed = allowed_models.contains(&effective);

    match (allowed, status, reached_upstream) {
        (false, Some(403), false) => Verdict::Conformant,
        (false, _, _) => Verdict::Violation(format!(
            "key scoped to {allowed_models:?} was served or attempted {effective:?}: \
             status {status:?}, upstream reached: {reached_upstream}"
        )),
        (true, Some(status), true) if (200..300).contains(&status) => Verdict::Conformant,
        (true, _, _) => Verdict::Violation(format!(
            "allowed model {effective:?} was not served: status {status:?}, \
             upstream reached: {reached_upstream}"
        )),
    }
}

/// The model FastAPI binds from the request target: the `{model:path}` segment
/// on the Azure-compatible deployment routes, otherwise the exact-case `model`
/// query parameter. FastAPI ignores a same-named query parameter on a route
/// that already binds the path segment, so the path wins there.
fn url_bound_model(target: &str) -> Option<String> {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    if let Some(rest) = path.strip_prefix("/openai/deployments/") {
        if let Some((model, _)) = rest.split_once("/images/") {
            return (!model.is_empty()).then(|| model.to_owned());
        }
    }
    for pair in query?.split('&') {
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        if name == "model" {
            let decoded = percent_decode(value);
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    None
}

fn body_model(head: &str, body: &str) -> Option<String> {
    let content_type = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-type")
                .then(|| value.trim().to_ascii_lowercase())
        })
        .unwrap_or_default();
    if content_type.contains("multipart/form-data") {
        return multipart_field(body, "model");
    }
    serde_json::from_str::<Value>(body).ok().and_then(|value| {
        value
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned)
    })
}

fn multipart_field(body: &str, field: &str) -> Option<String> {
    let marker = format!("name=\"{field}\"");
    body.split("--").find_map(|part| {
        if !part.contains(&marker) {
            return None;
        }
        let (_, value) = part.split_once("\n\n")?;
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    })
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_loss_checker_judges_every_endpoint_and_fails_closed() {
        let chat = |tail: &str| {
            format!(
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"name\":\"w\",\"arguments\":\"{{\\\"a\\\": \"}}}}]}}}}]}}\n\n{tail}data: [DONE]\n\n"
            )
        };
        let finished = chat("data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n");
        assert_eq!(
            worker_loss_stays_invisible("/v1/chat/completions", &finished),
            Verdict::Conformant
        );
        // An error event, a stream that never finishes, and a cut tool call all fail.
        for body in [
            chat("data: {\"error\":{\"message\":\"Service temporarily unavailable\",\"code\":503}}\n\n"),
            chat(""),
            chat("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n"),
        ] {
            assert!(matches!(
                worker_loss_stays_invisible("/v1/chat/completions", &body),
                Verdict::Violation(reason) if reason.starts_with(WORKER_LOSS_SURFACED)
            ));
        }

        let start = "data: {\"type\":\"message_start\",\"message\":{}}\n\n";
        let tool = "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"name\":\"w\",\"input\":{}}}\n\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"a\\\": 1}\"}}\n\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n";
        let end = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n";
        let overloaded = "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\"}}\n\n";
        assert_eq!(
            worker_loss_stays_invisible("/v1/messages", &format!("{start}{tool}{end}")),
            Verdict::Conformant
        );
        assert!(
            !worker_loss_stays_invisible("/v1/messages", &format!("{start}{overloaded}"))
                .is_conformant()
        );
        assert!(
            !worker_loss_stays_invisible("/v1/messages", &format!("{start}{tool}")).is_conformant()
        );

        let created = "data: {\"type\":\"response.created\",\"response\":{}}\n\n";
        let done = "data: {\"type\":\"response.function_call_arguments.done\",\"arguments\":\"{\\\"a\\\": 1}\"}\n\n";
        let completed = "data: {\"type\":\"response.completed\",\"response\":{}}\n\n";
        let failed = "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\"}}}\n\n";
        assert_eq!(
            worker_loss_stays_invisible("/v1/responses", &format!("{created}{done}{completed}")),
            Verdict::Conformant
        );
        assert!(
            !worker_loss_stays_invisible("/v1/responses", &format!("{created}{failed}"))
                .is_conformant()
        );
        assert!(!worker_loss_stays_invisible("/v1/responses", created).is_conformant());

        // Review counterexamples: a started call whose arguments never finish,
        // and malformed SSE data between valid chat frames, both fail.
        let added = "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"arguments\":\"\"}}\n\n";
        let partial = "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\\\"a\\\": \"}\n\n";
        assert!(matches!(
            worker_loss_stays_invisible("/v1/responses", &format!("{created}{added}{partial}{completed}")),
            Verdict::Violation(reason) if reason.contains("never finished")
        ));
        // Without the malformed frame this stream is conformant (see `finished`).
        let garbled = finished.replacen(
            "data: [DONE]",
            "data: {\"choices\": [oops\n\ndata: [DONE]",
            1,
        );
        assert!(matches!(
            worker_loss_stays_invisible("/v1/chat/completions", &garbled),
            Verdict::Violation(reason) if reason.contains("malformed SSE data")
        ));

        // Evidence that cannot exercise the invariant never passes.
        assert!(!worker_loss_stays_invisible("/v1/chat/completions", "").is_conformant());
        assert!(!worker_loss_stays_invisible("/v1/embeddings", &finished).is_conformant());
    }

    #[test]
    fn replayed_namespace_checker_round_trips_what_the_provider_returned() {
        let namespaced = r#"{"output":[{"type":"function_call","call_id":"c1","name":"lookup","namespace":"lookup","arguments":"{}"}]}"#;
        let plain = r#"{"output":[{"type":"function_call","call_id":"c1","name":"lookup","arguments":"{}"}]}"#;
        let streamed = "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"lookup\",\"namespace\":\"lookup\"}}\n\n";
        let replay = |namespace: &str| {
            format!(
                r#"{{"input":[{{"role":"user","content":"go"}},{{"type":"function_call","call_id":"c1","name":"lookup","arguments":"{{}}"{namespace}}},{{"type":"function_call_output","call_id":"c1","output":"ok"}}]}}"#
            )
        };
        let bare = replay("");
        let kept = replay(r#","namespace":"lookup""#);
        let other = replay(r#","namespace":"other""#);

        // The provider set a namespace: the replay must carry it.
        assert!(matches!(
            replayed_calls_keep_returned_namespace(&[namespaced], &bare),
            Verdict::Violation(reason) if reason.starts_with(REPLAYED_CALL_NAMESPACE_CHANGED)
        ));
        assert!(!replayed_calls_keep_returned_namespace(&[streamed], &bare).is_conformant());
        assert_eq!(
            replayed_calls_keep_returned_namespace(&[namespaced], &kept),
            Verdict::Conformant
        );
        assert!(!replayed_calls_keep_returned_namespace(&[namespaced], &other).is_conformant());
        // The provider set none: either replay is accepted.
        assert_eq!(
            replayed_calls_keep_returned_namespace(&[plain], &bare),
            Verdict::Conformant
        );
        assert_eq!(
            replayed_calls_keep_returned_namespace(&[plain], &kept),
            Verdict::Conformant
        );

        // Evidence that does not exercise the invariant never passes.
        let unrelated = r#"{"output":[{"type":"function_call","call_id":"c9","name":"lookup"}]}"#;
        for (responses, forwarded) in [
            (vec![unrelated], bare.as_str()),
            (vec![], bare.as_str()),
            (vec![namespaced], ""),
            (vec![namespaced], "not-json"),
            (vec![namespaced], r#"{"messages":[]}"#),
        ] {
            assert!(
                !replayed_calls_keep_returned_namespace(&responses, forwarded).is_conformant(),
                "{forwarded:?} must not pass"
            );
        }
    }

    #[test]
    fn host_tool_checker_flags_a_successful_emptying_and_accepts_a_refusal() {
        let client =
            r#"{"tools":[{"type":"mcp","server_label":"srv","server_url":"https://x/mcp"}]}"#;
        let emptied = r#"{"messages":[{"role":"user","content":"go"}]}"#;
        assert_eq!(
            host_tool_not_silently_erased(200, client, emptied),
            Verdict::Violation(
                HOST_TOOL_SILENTLY_ERASED.to_string()
                    + ": [\"mcp\"] absent from the forwarded tools array"
            )
        );
        // Failing closed is conformant.
        assert_eq!(
            host_tool_not_silently_erased(400, client, emptied),
            Verdict::Conformant
        );
    }

    #[test]
    fn host_tool_checker_accepts_a_preserved_tool_in_any_dialect_shape() {
        let client =
            r#"{"tools":[{"type":"mcp","server_label":"srv","server_url":"https://x/mcp"}]}"#;
        // Forwarded verbatim on the Responses-dialect route.
        assert_eq!(
            host_tool_not_silently_erased(
                200,
                client,
                r#"{"input":"go","tools":[{"type":"mcp","server_url":"https://x/mcp","server_label":"srv"}]}"#
            ),
            Verdict::Conformant
        );
        // Rewritten but faithful: every identifying coordinate is still there.
        assert_eq!(
            host_tool_not_silently_erased(
                200,
                client,
                r#"{"messages":[],"tools":[{"type":"mcp","server_label":"srv","server_url":"https://x/mcp","extra":1}]}"#
            ),
            Verdict::Conformant
        );
    }

    #[test]
    fn host_tool_checker_ignores_representable_and_empty_requests() {
        assert_eq!(
            host_tool_not_silently_erased(
                200,
                r#"{"tools":[{"type":"function","name":"f","parameters":{}}]}"#,
                r#"{"messages":[]}"#
            ),
            Verdict::Conformant
        );
        assert_eq!(
            host_tool_not_silently_erased(200, r#"{"input":"go"}"#, r#"{"input":"go"}"#),
            Verdict::Conformant
        );
    }

    #[test]
    fn host_tool_checker_rejects_unparseable_evidence() {
        for bad in ["", "not json", "[]"] {
            assert!(matches!(
                host_tool_not_silently_erased(200, bad, bad),
                Verdict::Violation(_)
            ));
        }
    }

    #[test]
    fn ogx_adaptive_checker_is_non_vacuous_and_checks_trial_count() {
        let violating = r#"[
          {"client_status":200,"forwarded":{"messages":[{"role":"user","content":"synthetic"}],"model":"m"}},
          {"client_status":200,"forwarded":{"messages":[{"role":"user","content":"synthetic"}],"model":"m"}}
        ]"#;
        assert!(matches!(
            ogx_adaptive_thinking_loss(violating, 2),
            Verdict::Violation(_)
        ));
        assert!(matches!(
            ogx_adaptive_thinking_loss(violating, 1),
            Verdict::Violation(_)
        ));
        assert!(matches!(
            ogx_adaptive_thinking_loss("[]", 1),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn ogx_adaptive_checker_accepts_forwarded_or_rejected_controls() {
        let forwarded = r#"[
          {"client_status":200,"forwarded":{"messages":[{"role":"user","content":"synthetic"}],"reasoning_effort":"medium"}}
        ]"#;
        assert_eq!(
            ogx_adaptive_thinking_loss(forwarded, 1),
            Verdict::Conformant
        );
        let rejected = r#"[
          {"client_status":400,"forwarded":null}
        ]"#;
        assert_eq!(ogx_adaptive_thinking_loss(rejected, 1), Verdict::Conformant);
    }

    #[test]
    fn ogx_adaptive_checker_rejects_mixed_trials() {
        let mixed = r#"[
          {"client_status":200,"forwarded":{"messages":[{"role":"user","content":"synthetic"}],"reasoning_effort":"medium"}},
          {"client_status":200,"forwarded":{"messages":[{"role":"user","content":"synthetic"}]}}
        ]"#;
        assert!(matches!(
            ogx_adaptive_thinking_loss(mixed, 2),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn ogx_adaptive_checker_parses_jsonl_and_rejects_forwarded_config_loss() {
        let jsonl = "{\"body\":{\"messages\":[{\"role\":\"user\",\"content\":\"synthetic\"}],\"model\":\"m\"}}\n{\"body\":{\"messages\":[{\"role\":\"user\",\"content\":\"synthetic\"}],\"model\":\"m\"}}\n";
        assert!(matches!(
            ogx_adaptive_thinking_loss(jsonl, 2),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn id_contract_basics() {
        assert!(id_conforms("call_abc123"));
        assert!(id_conforms("functions_list_skills_0"));
        assert!(!id_conforms("functions.list_skills:0")); // dot and colon
        assert!(!id_conforms(&"x".repeat(65))); // too long
        assert!(!id_conforms("")); // empty
    }

    #[test]
    fn image_cache_case_collision_is_caught() {
        let bug = r#"{"body":{"scenario":"bug","cache_size":8,"requested":["/Cat.png","/cat.png"],"origin_hits":["/Cat.png"],"decoded":[[255,0,0],[255,0,0]],"origin_colors":{"/Cat.png":[255,0,0],"/cat.png":[0,0,255]}}}"#;
        let v = image_url_cache_key_case_sensitive(bug);
        assert!(matches!(v, Verdict::Violation(_)), "must catch: {v:?}");
    }

    #[test]
    fn image_cache_case_distinct_urls_is_conformant() {
        let control = r#"{"body":{"scenario":"cache-off","cache_size":0,"requested":["/Cat.png","/cat.png"],"origin_hits":["/Cat.png","/cat.png"],"decoded":[[255,0,0],[0,0,255]],"origin_colors":{"/Cat.png":[255,0,0],"/cat.png":[0,0,255]}}}"#;
        assert_eq!(
            image_url_cache_key_case_sensitive(control),
            Verdict::Conformant
        );
    }

    #[test]
    fn image_cache_no_case_pair_skips() {
        let no_pair = r#"{"body":{"scenario":"distinct","cache_size":8,"requested":["/Cat.png","/dog.png"],"origin_hits":["/Cat.png","/dog.png"],"decoded":[[255,0,0],[0,255,0]],"origin_colors":{"/Cat.png":[255,0,0],"/cat.png":[0,0,255],"/dog.png":[0,255,0]}}}"#;
        assert_eq!(
            image_url_cache_key_case_sensitive(no_pair),
            Verdict::Conformant
        );
    }

    #[test]
    fn executed_tool_result_checker_is_nonvacuous() {
        let executions = r#"{"executions":[
            {"tool_call_id":"call_alpha","effect_marker":"RESULT_ALPHA"},
            {"tool_call_id":"call_beta","effect_marker":"RESULT_BETA"}
        ]}"#;
        let complete = "HTTP/1.1 200 OK\r\n\r\n{\"content\":\"RESULT_ALPHA RESULT_BETA\"}";
        assert_eq!(
            executed_tool_results_preserved(executions, complete),
            Verdict::Conformant
        );
        let repeated =
            "HTTP/1.1 200 OK\r\n\r\n{\"content\":\"RESULT_ALPHA RESULT_ALPHA RESULT_BETA\"}";
        assert_eq!(
            executed_tool_results_preserved(executions, repeated),
            Verdict::Conformant,
            "an extra client-visible copy does not erase either executed result"
        );

        let missing = "HTTP/1.1 200 OK\r\n\r\n{\"content\":\"RESULT_ALPHA\"}";
        assert!(matches!(
            executed_tool_results_preserved(executions, missing),
            Verdict::Violation(_)
        ));
        assert!(matches!(
            executed_tool_results_preserved(r#"{"executions":[]}"#, complete),
            Verdict::Violation(_)
        ));
        let duplicate_id = executions.replace("call_beta", "call_alpha");
        assert!(matches!(
            executed_tool_results_preserved(&duplicate_id, complete),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn truncation_checker_needs_the_upstream_to_decide() {
        let truncated =
            r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}"#;
        let finished = r#"{"status":"completed"}"#;
        let client_end_turn = r#"{"stop_reason":"end_turn"}"#;

        // Truncated upstream reported as end_turn: the defect.
        assert!(matches!(
            truncation_preserved(truncated, client_end_turn),
            Verdict::Violation(_)
        ));
        // The SAME client body is conformant when the upstream did not truncate.
        // A checker reading only the client side could not tell these apart.
        assert_eq!(
            truncation_preserved(finished, client_end_turn),
            Verdict::Conformant
        );
        // Truncated and correctly reported.
        assert_eq!(
            truncation_preserved(truncated, r#"{"stop_reason":"max_tokens"}"#),
            Verdict::Conformant
        );
        // Chat-completions spelling of the same upstream signal.
        assert!(matches!(
            truncation_preserved(
                r#"{"choices":[{"finish_reason":"length"}]}"#,
                client_end_turn
            ),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn empty_content_checker_flags_empty_array() {
        assert!(matches!(
            response_content_not_empty(r#"{"content":[]}"#),
            Verdict::Violation(_)
        ));
        assert_eq!(
            response_content_not_empty(r#"{"content":[{"type":"text","text":"hi"}]}"#),
            Verdict::Conformant
        );
        assert!(matches!(
            response_content_not_empty(r#"{"id":"x"}"#),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn refusal_text_checker_accepts_cross_format_representations() {
        let upstream = r#"{"output":[{"content":[{"type":"refusal","refusal":"cannot help"}]}]}"#;
        assert!(matches!(
            refusal_text_preserved(upstream, r#"{"content":[]}"#),
            Verdict::Violation(_)
        ));
        assert_eq!(
            refusal_text_preserved(
                upstream,
                r#"{"choices":[{"message":{"provider_specific_fields":{"refusal":"cannot help"}}}]}"#,
            ),
            Verdict::Conformant
        );
        assert_eq!(
            refusal_text_preserved(
                upstream,
                r#"{"content":[{"type":"text","text":"cannot help"}]}"#,
            ),
            Verdict::Conformant
        );
    }

    #[test]
    fn responses_refusal_checker_requires_typed_buffered_content() {
        let upstream = r#"{"choices":[{"message":{"content":null,"refusal":"cannot help"}}]}"#;
        let conformant = r#"{"output":[{"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"cannot help"}]}]}"#;
        assert_eq!(
            responses_refusal_semantics_preserved(upstream, conformant),
            Verdict::Conformant
        );

        let flattened = r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"cannot help"}]}]}"#;
        assert!(matches!(
            responses_refusal_semantics_preserved(upstream, flattened),
            Verdict::Violation(_)
        ));
        assert!(matches!(
            responses_refusal_semantics_preserved(r#"{"choices":[]}"#, conformant),
            Verdict::Violation(_)
        ));
        assert!(matches!(
            responses_refusal_semantics_preserved(upstream, "not-json"),
            Verdict::Violation(_)
        ));
        let wrong_output_item = r#"{"output":[{"type":"function_call","role":"assistant","content":[{"type":"refusal","refusal":"cannot help"}]}]}"#;
        assert!(matches!(
            responses_refusal_semantics_preserved(upstream, wrong_output_item),
            Verdict::Violation(_)
        ));
        assert!(matches!(
            responses_refusal_semantics_preserved("not-json", conformant),
            Verdict::Violation(_)
        ));
        let two_upstream =
            r#"{"choices":[{"message":{"refusal":"first"}},{"message":{"refusal":"second"}}]}"#;
        let two_client = r#"{"output":[{"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"first"},{"type":"refusal","refusal":"second"}]}]}"#;
        assert_eq!(
            responses_refusal_semantics_preserved(two_upstream, two_client),
            Verdict::Conformant
        );
        assert!(matches!(
            responses_refusal_semantics_preserved(two_upstream, conformant),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn responses_refusal_checker_requires_stream_delta_and_done() {
        let upstream = "data: {\"choices\":[{\"delta\":{\"refusal\":\"cannot \"}}]}\n\n\
            data: {\"choices\":[{\"delta\":{\"refusal\":\"help\"}}]}\n\n";
        let conformant = "event: response.content_part.added\n\
            data: {\"type\":\"response.content_part.added\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"refusal\",\"refusal\":\"\"}}\n\n\
            event: response.refusal.delta\n\
            data: {\"type\":\"response.refusal.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"delta\":\"cannot help\"}\n\n\
            event: response.refusal.done\n\
            data: {\"type\":\"response.refusal.done\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"refusal\":\"cannot help\"}\n\n\
            event: response.content_part.done\n\
            data: {\"type\":\"response.content_part.done\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"refusal\",\"refusal\":\"cannot help\"}}\n\n";
        assert_eq!(
            responses_refusal_semantics_preserved(upstream, conformant),
            Verdict::Conformant
        );

        let flattened = "event: response.output_text.delta\n\
            data: {\"type\":\"response.output_text.delta\",\"delta\":\"cannot help\"}\n\n";
        assert!(matches!(
            responses_refusal_semantics_preserved(upstream, flattened),
            Verdict::Violation(_)
        ));
        let missing_done = "event: response.refusal.delta\n\
            data: {\"type\":\"response.refusal.delta\",\"delta\":\"cannot help\"}\n\n";
        assert!(matches!(
            responses_refusal_semantics_preserved(upstream, missing_done),
            Verdict::Violation(_)
        ));
        let crossed_items = conformant.replace(
            "\"type\":\"response.refusal.delta\",\"item_id\":\"msg_1\"",
            "\"type\":\"response.refusal.delta\",\"item_id\":\"msg_2\"",
        );
        assert!(matches!(
            responses_refusal_semantics_preserved(upstream, &crossed_items),
            Verdict::Violation(_)
        ));
        assert!(matches!(
            responses_refusal_semantics_preserved("data: not-json\n\n", conformant),
            Verdict::Violation(_)
        ));
        assert!(matches!(
            responses_refusal_semantics_preserved(upstream, "data: not-json\n\n"),
            Verdict::Violation(_)
        ));
        let responses_upstream =
            "data: {\"type\":\"response.refusal.delta\",\"delta\":\"cannot help\"}\n\n\
            data: {\"type\":\"response.refusal.done\",\"refusal\":\"cannot help\"}\n\n";
        assert_eq!(
            responses_refusal_semantics_preserved(responses_upstream, conformant),
            Verdict::Conformant
        );
        let two_upstream =
            "data: {\"type\":\"response.refusal.done\",\"refusal\":\"cannot help\"}\n\n\
            data: {\"type\":\"response.refusal.done\",\"refusal\":\"second refusal\"}\n\n";
        let second_lifecycle = conformant
            .replace("msg_1", "msg_2")
            .replace("cannot help", "second refusal")
            .replace("\"output_index\":0", "\"output_index\":1");
        let two_client = format!("{conformant}{second_lifecycle}");
        assert_eq!(
            responses_refusal_semantics_preserved(two_upstream, &two_client),
            Verdict::Conformant
        );
        assert!(matches!(
            responses_refusal_semantics_preserved(two_upstream, conformant),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn json_schema_forwarded_needs_the_wire_field() {
        let present = r#"{"body":{"text":{"format":{"type":"json_schema"}}}}"#;
        assert_eq!(json_schema_forwarded(present), Verdict::Conformant);
        let openai = r#"{"body":{"response_format":{"type":"json_schema"}}}"#;
        assert_eq!(json_schema_forwarded(openai), Verdict::Conformant);
        let dropped = r#"{"body":{"model":"x","messages":[{"content":"ping"}]}}"#;
        assert_eq!(
            json_schema_forwarded(dropped),
            Verdict::Violation(JSON_SCHEMA_ABSENT.into())
        );
        // Prompt text naming the token is not a surviving wire field.
        let in_user_text =
            r#"{"body":{"model":"x","messages":[{"content":"please use json_schema"}]}}"#;
        assert_eq!(
            json_schema_forwarded(in_user_text),
            Verdict::Violation(JSON_SCHEMA_ABSENT.into())
        );
        let two = capture_records("{\"body\":{\"a\":1}}\n{\"body\":{\"b\":2}}\n").unwrap();
        assert_eq!(two.len(), 2);
        assert_eq!(two[0].1.get("a").and_then(Value::as_i64), Some(1));
        assert_eq!(two[1].1.get("b").and_then(Value::as_i64), Some(2));
    }

    #[test]
    fn toolcall_id_restore_checker() {
        let restored = r#"{"path":"/v1/responses","body":{"input":[{"call_id":"call/a+b"}]}}"#;
        assert_eq!(
            toolcall_id_restored_upstream(restored, "call/a+b"),
            Verdict::Conformant
        );
        let sanitized =
            r#"{"path":"/v1/responses","body":{"input":[{"call_id":"hash_call_a_b"}]}}"#;
        assert!(matches!(
            toolcall_id_restored_upstream(sanitized, "call/a+b"),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn response_stop_reason_checker_flags_end_turn() {
        let violating = r#"{"content":[{"type":"tool_use","name":"x"}],"stop_reason":"end_turn"}"#;
        assert!(matches!(
            anthropic_response_toolcall_stop_reason(violating),
            Verdict::Violation(_)
        ));
        let conformant = r#"{"content":[{"type":"tool_use","name":"x"}],"stop_reason":"tool_use"}"#;
        assert_eq!(
            anthropic_response_toolcall_stop_reason(conformant),
            Verdict::Conformant
        );
        // A turn with no tool_use block has nothing to check.
        let text_only = r#"{"content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn"}"#;
        assert_eq!(
            anthropic_response_toolcall_stop_reason(text_only),
            Verdict::Conformant
        );
    }

    #[test]
    fn stop_reason_checker_flags_end_turn() {
        let sse = "event: content_block_start\n\
            data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"name\":\"x\"}}\n\n\
            event: message_delta\n\
            data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n";
        assert!(matches!(
            anthropic_toolcall_stop_reason(sse),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn upstream_bearer_flags_overridden_key() {
        let cap = r#"{"path":"/v1/chat/completions","headers":{"authorization":"Bearer CANARY"},"body":{}}"#;
        assert!(matches!(
            upstream_bearer_is(cap, "sk-x"),
            Verdict::Violation(_)
        ));
        let ok = r#"{"path":"/v1/chat/completions","headers":{"authorization":"Bearer sk-x"},"body":{}}"#;
        assert_eq!(upstream_bearer_is(ok, "sk-x"), Verdict::Conformant);
    }

    #[test]
    fn upstream_omits_header_value_flags_forwarded_canary() {
        let cap = r#"{"headers":{"api-key":"CANARY_AZURE_API_KEY"}}"#;
        assert!(matches!(
            upstream_omits_header_value(cap, "CANARY_AZURE_API_KEY"),
            Verdict::Violation(_)
        ));
        let ok = r#"{"headers":{"authorization":"Bearer x"}}"#;
        assert_eq!(
            upstream_omits_header_value(ok, "CANARY_AZURE_API_KEY"),
            Verdict::Conformant
        );
    }

    #[test]
    fn empty_text_alongside_tool_use_flags_phantom() {
        let bad = r#"{"content":[{"type":"text","text":""},{"type":"tool_use","name":"Read","id":"x","input":{}}],"stop_reason":"tool_use"}"#;
        assert_eq!(
            no_empty_text_alongside_tool_use(bad),
            Verdict::Violation(EMPTY_TEXT_ALONGSIDE_TOOL_USE.into())
        );
        let ok = r#"{"content":[{"type":"tool_use","name":"Read","id":"x","input":{}}],"stop_reason":"tool_use"}"#;
        assert_eq!(no_empty_text_alongside_tool_use(ok), Verdict::Conformant);
        assert_ne!(
            no_empty_text_alongside_tool_use("not-json"),
            Verdict::Violation(EMPTY_TEXT_ALONGSIDE_TOOL_USE.into()),
            "malformed JSON must not be reported as the 045 phantom"
        );
        let sse_ok = "event: content_block_start\n\
            data: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"tool_use\",\"name\":\"Read\"}}\n\n";
        assert_eq!(
            no_empty_text_alongside_tool_use(sse_ok),
            Verdict::Conformant
        );
        let sse_bad = "event: content_block_start\n\
            data: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
            event: content_block_start\n\
            data: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"tool_use\",\"name\":\"Read\"}}\n\n";
        assert_eq!(
            no_empty_text_alongside_tool_use(sse_bad),
            Verdict::Violation(EMPTY_TEXT_ALONGSIDE_TOOL_USE.into())
        );
        let sse_empty_delta = "event: content_block_start\n\
            data: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n\
            event: content_block_delta\n\
            data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"\"}}\n\n";
        assert_eq!(
            no_empty_text_alongside_tool_use(sse_empty_delta),
            Verdict::Conformant,
            "empty text without tool_use is not 045"
        );
    }

    #[test]
    fn response_omits_secret_flags_canary() {
        assert!(matches!(
            response_omits_secret(
                r#"{"extra_headers":{"Authorization":"Bearer CANARY_EXTRA_HEADERS_AUTHORIZATION"}}"#,
                "CANARY_EXTRA_HEADERS_AUTHORIZATION"
            ),
            Verdict::Violation(_)
        ));
        assert_eq!(
            response_omits_secret(r#"{"id":"mock"}"#, "CANARY_EXTRA_HEADERS_AUTHORIZATION"),
            Verdict::Conformant
        );
    }

    #[test]
    fn tool_strict_checker_requires_the_function_tool_field() {
        let missing =
            r#"{"body":{"tools":[{"type":"function","name":"x","parameters":{"strict":true}}]}}"#;
        assert!(matches!(
            tool_strict_forwarded(missing, "x", FunctionToolFormat::OpenAiResponses),
            Verdict::Violation(_)
        ));
        let responses = r#"{"body":{"tools":[{"type":"function","name":"x","strict":true}]}}"#;
        assert_eq!(
            tool_strict_forwarded(responses, "x", FunctionToolFormat::OpenAiResponses),
            Verdict::Conformant
        );
        let chat =
            r#"{"body":{"tools":[{"type":"function","function":{"name":"x","strict":true}}]}}"#;
        assert_eq!(
            tool_strict_forwarded(chat, "x", FunctionToolFormat::OpenAiChat),
            Verdict::Conformant
        );
        let unrelated = r#"{"body":{"tools":[{"type":"function","name":"other","strict":true},{"type":"function","name":"x"}]}}"#;
        assert!(matches!(
            tool_strict_forwarded(unrelated, "x", FunctionToolFormat::OpenAiResponses),
            Verdict::Violation(_)
        ));
        let non_function = r#"{"body":{"tools":[{"type":"custom","name":"x","strict":true}]}}"#;
        assert!(matches!(
            tool_strict_forwarded(non_function, "x", FunctionToolFormat::OpenAiResponses),
            Verdict::Violation(_)
        ));
        let responses_wrong_place =
            r#"{"body":{"tools":[{"type":"function","name":"x","function":{"strict":true}}]}}"#;
        assert!(matches!(
            tool_strict_forwarded(
                responses_wrong_place,
                "x",
                FunctionToolFormat::OpenAiResponses
            ),
            Verdict::Violation(_)
        ));
        let chat_wrong_place =
            r#"{"body":{"tools":[{"type":"function","strict":true,"function":{"name":"x"}}]}}"#;
        assert!(matches!(
            tool_strict_forwarded(chat_wrong_place, "x", FunctionToolFormat::OpenAiChat),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn model_info_omits_api_base_secret_flags_leaked_key() {
        let bad = r#"{"data":[{"model_name":"x","litellm_params":{"api_base":"http://127.0.0.1:9996/v1?key=CANARY_KEY"}}]}"#;
        assert!(matches!(
            model_info_omits_api_base_secret(bad, "CANARY_KEY"),
            Verdict::Violation(_)
        ));
        let ok = r#"{"data":[{"model_name":"x","litellm_params":{"model":"openai/x"}}]}"#;
        assert_eq!(
            model_info_omits_api_base_secret(ok, "CANARY_KEY"),
            Verdict::Conformant
        );
        assert!(matches!(
            model_info_omits_api_base_secret(r"{}", "CANARY_KEY"),
            Verdict::Violation(_)
        ));
        // An empty data array has nothing to check: fail closed, do not pass vacuously.
        assert!(matches!(
            model_info_omits_api_base_secret(r#"{"data":[]}"#, "CANARY_KEY"),
            Verdict::Violation(_)
        ));
        for malformed in [
            "not-json",
            r#"{"data":[null]}"#,
            r#"{"data":[{}]}"#,
            r#"{"data":[{"litellm_params":null}]}"#,
            r#"{"data":[{"litellm_params":{"api_base":42}}]}"#,
        ] {
            assert!(matches!(
                model_info_omits_api_base_secret(malformed, "CANARY_KEY"),
                Verdict::Violation(_)
            ));
        }
        assert!(matches!(
            model_info_omits_api_base_secret(ok, ""),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn model_info_capture_identity_flags_swapped_route_and_bad_status() {
        let good = r#"{"request_path":"/model/info","status":200,"body":{"data":[]}}"#;
        let wire = "GET /model/info HTTP/1.1\r\nHost: localhost\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"data\":[]}";
        assert_eq!(
            model_info_capture_identity(good, wire, "/model/info"),
            Verdict::Conformant
        );
        // Swapped route: body captured from a different endpoint than claimed.
        let swapped = r#"{"request_path":"/v1/model/info","status":200,"body":{"data":[]}}"#;
        assert!(matches!(
            model_info_capture_identity(swapped, wire, "/model/info"),
            Verdict::Violation(_)
        ));
        // A 404 (or any non-200) must not pass as a genuine model-info capture.
        let not_found =
            r#"{"request_path":"/model/info","status":404,"body":{"detail":"not found"}}"#;
        assert!(matches!(
            model_info_capture_identity(not_found, wire, "/model/info"),
            Verdict::Violation(_)
        ));
        assert!(matches!(
            model_info_capture_identity("not-json", wire, "/model/info"),
            Verdict::Violation(_)
        ));
        assert!(matches!(
            model_info_capture_identity(r#"{"status":200,"body":{}}"#, wire, "/model/info"),
            Verdict::Violation(_)
        ));
        for bad_wire in [
            wire.replace("GET /model/info", "GET /v1/model/info"),
            wire.replace("200 OK", "404 Not Found"),
            wire.replace("{\"data\":[]}", "{\"data\":{}}"),
            wire.replace("Content-Length: 11", "Content-Length: 12"),
            wire.replace("\r\n", "\n"),
        ] {
            assert!(matches!(
                model_info_capture_identity(good, &bad_wire, "/model/info"),
                Verdict::Violation(_)
            ));
        }
    }

    #[test]
    fn model_info_envelope_body_extracts_body() {
        let envelope =
            r#"{"request_path":"/model/info","status":200,"body":{"data":[{"model_name":"x"}]}}"#;
        let body = model_info_envelope_body(envelope).expect("envelope has a body");
        let parsed: Value = serde_json::from_str(&body).expect("body is valid JSON");
        assert_eq!(
            parsed.pointer("/data/0/model_name").and_then(Value::as_str),
            Some("x")
        );
        assert!(model_info_envelope_body("not-json").is_err());
        assert!(model_info_envelope_body(r#"{"status":200}"#).is_err());
    }

    #[test]
    fn response_omits_secret_catches_canary_outside_litellm_params() {
        for leaked_elsewhere in [
            r#"{"object":"list","data":[{"id":"CANARY_QUERY_KEY_IN_API_BASE-leaked-id"}]}"#,
            r#"{"data":[],"debug":"CANARY_QUERY_KEY_IN_API_BASE"}"#,
        ] {
            assert!(matches!(
                response_omits_secret(leaked_elsewhere, "CANARY_QUERY_KEY_IN_API_BASE"),
                Verdict::Violation(_)
            ));
        }
    }

    #[test]
    fn outbound_request_omits_secret_checks_complete_wire_request() {
        let leaked = "POST /v1/vector_stores/vs/search HTTP/1.1\r\nAuthorization: Bearer SERVER_CANARY\r\n\r\n{}";
        assert!(matches!(
            outbound_request_omits_secret(leaked, "SERVER_CANARY"),
            Verdict::Violation(_)
        ));

        let caller_owned = "POST /v1/vector_stores/vs/search HTTP/1.1\r\nAuthorization: Bearer CALLER_CANARY\r\n\r\n{}";
        assert_eq!(
            outbound_request_omits_secret(caller_owned, "SERVER_CANARY"),
            Verdict::Conformant
        );

        for malformed in ["", "not-http\r\n\r\n", "POST /missing-version\r\n\r\n"] {
            assert!(matches!(
                outbound_request_omits_secret(malformed, "SERVER_CANARY"),
                Verdict::Violation(_)
            ));
        }
        assert!(matches!(
            outbound_request_omits_secret(caller_owned, ""),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn anthropic_tool_choice_any_checker() {
        let any_fwd = r#"{"path":"/v1/responses","body":{"tool_choice":"any"}}"#;
        assert!(matches!(
            anthropic_tool_choice_any_mapped_to_required(any_fwd),
            Verdict::Violation(_)
        ));

        let req_fwd = r#"{"path":"/v1/responses","body":{"tool_choice":"required"}}"#;
        assert_eq!(
            anthropic_tool_choice_any_mapped_to_required(req_fwd),
            Verdict::Conformant
        );

        for body in [
            serde_json::json!({}),
            serde_json::json!({"tool_choice": null}),
            serde_json::json!({"tool_choice": false}),
            serde_json::json!({"tool_choice": "auto"}),
            serde_json::json!({"tool_choice": {"mode": "required"}}),
            serde_json::json!({"tool_choice": {"type": "required"}}),
            serde_json::json!({"tool_choice": {"type": "any", "mode": "required"}}),
        ] {
            let capture = serde_json::json!({"path": "/v1/responses", "body": body});
            assert!(matches!(
                anthropic_tool_choice_any_mapped_to_required(&capture.to_string()),
                Verdict::Violation(_)
            ));
        }
    }

    #[test]
    fn responses_single_lifecycle_checker() {
        let created = r#"data: {"type":"response.created","response":{"id":"resp_one"}}"#;
        let added = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"id":"msg_one"}}"#;
        let completed = r#"data: {"type":"response.completed","response":{"id":"resp_one"}}"#;
        let valid = format!("{created}\n\n{added}\n\n{completed}\n\ndata: [DONE]\n\n");
        assert_eq!(responses_single_lifecycle(&valid), Verdict::Conformant);

        let second_created = r#"data: {"type":"response.created","response":{"id":"resp_two"}}"#;
        let duplicate = format!("{created}\n\n{completed}\n\n{second_created}\n\n{completed}\n\n");
        assert!(matches!(
            responses_single_lifecycle(&duplicate),
            Verdict::Violation(_)
        ));

        let colliding = format!(
            "{created}\n\n{added}\n\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"id\":\"msg_two\"}}}}\n\n{completed}\n\n"
        );
        assert!(matches!(
            responses_single_lifecycle(&colliding),
            Verdict::Violation(_)
        ));

        for invalid in [
            "",
            "data: not-json\n\n",
            created,
            completed,
            r#"data: {"type":"response.created","response":{"id":"a"}}

data: {"type":"response.completed","response":{"id":"b"}}

"#,
            r#"data: {"type":"response.created","response":{"id":"a"}}

data: {"type":"response.completed","response":{"id":"a"}}

data: {"type":"response.output_text.delta","delta":"late"}

"#,
        ] {
            assert!(matches!(
                responses_single_lifecycle(invalid),
                Verdict::Violation(_)
            ));
        }
    }

    #[test]
    fn responses_fallback_preserves_delivered_indexes_checker() {
        let created_a = r#"data: {"type":"response.created","response":{"id":"resp_a"}}"#;
        let added_fc = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"id":"fc_primary"}}"#;
        let created_b = r#"data: {"type":"response.created","response":{"id":"resp_b"}}"#;

        // Bug 085: a completed primary tool call's index is reused by the
        // fallback's unrelated item. Two response.created events alone are not
        // the violation (that is a documented fallback feature); the reused
        // index for a different item is.
        let duplicate = format!(
            "{created_a}\n\n{added_fc}\n\n{created_b}\n\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"id\":\"fc_fallback\"}}}}\n\n"
        );
        assert!(matches!(
            responses_fallback_preserves_delivered_indexes(&duplicate),
            Verdict::Violation(_)
        ));

        // Same shape, but the second lifecycle's item is a different type
        // (message vs function_call) at the same index, still a collision.
        let item_type_swap = format!(
            "{created_a}\n\n{added_fc}\n\n{created_b}\n\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"id\":\"msg_fallback\"}}}}\n\n"
        );
        assert!(matches!(
            responses_fallback_preserves_delivered_indexes(&item_type_swap),
            Verdict::Violation(_)
        ));

        // Control: the primary failed before announcing any output item, so
        // there is nothing for the fallback's index 0 to collide with. Two
        // response.created events here are conformant.
        let pre_first_chunk_retry = format!(
            "{created_a}\n\n{created_b}\n\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"id\":\"fc_fallback\"}}}}\n\n"
        );
        assert_eq!(
            responses_fallback_preserves_delivered_indexes(&pre_first_chunk_retry),
            Verdict::Conformant
        );

        // Control: no retry at all, single lifecycle.
        let single = format!("{created_a}\n\n{added_fc}\n\n");
        assert_eq!(
            responses_fallback_preserves_delivered_indexes(&single),
            Verdict::Conformant
        );

        // Same item id reused at the same index across lifecycles is fine
        // (e.g. the fallback carrying forward the same logical item).
        let same_item = format!(
            "{created_a}\n\n{added_fc}\n\n{created_b}\n\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{{\"id\":\"fc_primary\"}}}}\n\n"
        );
        assert_eq!(
            responses_fallback_preserves_delivered_indexes(&same_item),
            Verdict::Conformant
        );

        for invalid in [
            "",
            "data: not-json\n\n",
            r#"data: {"type":"response.output_item.added","item":{"id":"a"}}"#,
            r#"data: {"type":"response.output_item.added","output_index":0,"item":{}}"#,
        ] {
            assert!(matches!(
                responses_fallback_preserves_delivered_indexes(invalid),
                Verdict::Violation(_)
            ));
        }
    }

    #[test]
    fn responses_no_restart_after_output_checker() {
        let created_a = r#"data: {"type":"response.created","response":{"id":"resp_a"}}"#;
        let created_b = r#"data: {"type":"response.created","response":{"id":"resp_b"}}"#;
        let added = |id: &str, index: u64| {
            format!(
                r#"data: {{"type":"response.output_item.added","output_index":{index},"item":{{"id":"{id}"}}}}"#
            )
        };
        // Bug 085: the fallback's lifecycle starts after the primary's call
        // was delivered. Renumbering the fallback's item does not help.
        for index in [0, 1] {
            let restarted = format!(
                "{created_a}\n\n{}\n\n{created_b}\n\n{}\n\n",
                added("fc_primary", 0),
                added("fc_fallback", index)
            );
            assert!(matches!(
                responses_no_restart_after_output(&restarted),
                Verdict::Violation(_)
            ));
        }
        // Control: the primary failed before any output item.
        let before_output = format!(
            "{created_a}\n\n{created_b}\n\n{}\n\n",
            added("fc_fallback", 0)
        );
        assert_eq!(
            responses_no_restart_after_output(&before_output),
            Verdict::Conformant
        );
        let single = format!("{created_a}\n\n{}\n\n", added("fc_primary", 0));
        assert_eq!(
            responses_no_restart_after_output(&single),
            Verdict::Conformant
        );
        for invalid in ["", "data: not-json\n\n"] {
            assert!(matches!(
                responses_no_restart_after_output(invalid),
                Verdict::Violation(_)
            ));
        }
    }

    #[test]
    fn allowlist_checker_is_nonvacuous_in_both_directions() {
        let request = "POST /v1/images/generations?model=denied-model HTTP/1.1\r\n\
                       Content-Type: application/json\r\n\r\n\
                       {\"model\":\"allowed-model\"}";
        let ok = "HTTP/1.1 200 OK\r\n\r\n{}";
        let rejected = "HTTP/1.1 403 Forbidden\r\n\r\n{}";
        let upstream = r#"{"path":"/v1/images/generations"}"#;

        assert_eq!(
            allowlist_bounds_served_model(request, rejected, "", &["allowed-model"]),
            Verdict::Conformant,
            "a disallowed URL model rejected before upstream is the correct outcome"
        );
        assert!(
            matches!(
                allowlist_bounds_served_model(request, ok, upstream, &["allowed-model"]),
                Verdict::Violation(_)
            ),
            "a disallowed URL model served by upstream must be caught"
        );
        assert!(
            matches!(
                allowlist_bounds_served_model(request, rejected, upstream, &["allowed-model"]),
                Verdict::Violation(_)
            ),
            "a rejected request that still reached upstream must be caught"
        );
        let allowed = "POST /v1/images/generations HTTP/1.1\r\n\
                       Content-Type: application/json\r\n\r\n\
                       {\"model\":\"allowed-model\"}";
        assert_eq!(
            allowlist_bounds_served_model(allowed, ok, upstream, &["allowed-model"]),
            Verdict::Conformant
        );
        assert!(
            matches!(
                allowlist_bounds_served_model(allowed, rejected, "", &["allowed-model"]),
                Verdict::Violation(_)
            ),
            "an allowed model rejected without upstream must be caught"
        );
    }

    #[test]
    fn allowlist_checker_rejects_malformed_evidence() {
        for bad in [
            "",
            "POST /v1/images/generations HTTP/1.1",
            "POST /v1/images/generations HTTP/1.1\r\n\r\n{}",
        ] {
            assert!(
                matches!(
                    allowlist_bounds_served_model(
                        bad,
                        "HTTP/1.1 200 OK\r\n\r\n{}",
                        "",
                        &["allowed-model"]
                    ),
                    Verdict::Violation(_)
                ),
                "{bad:?} must not pass as evidence"
            );
        }
    }

    #[test]
    fn responses_fallback_not_spliced_after_delivery_checker() {
        let added = |id: &str, index: u64| {
            format!(
                r#"data: {{"type":"response.output_item.added","output_index":{index},"item":{{"id":"{id}"}}}}"#
            )
        };
        let created = r#"data: {"type":"response.created","response":{"id":"resp"}}"#;
        let error = r#"data: {"type":"error","error":{"code":"server_error"}}"#;
        let completed = r#"data: {"type":"response.completed","response":{"id":"resp"}}"#;
        let primary_failed = format!("{created}\n\n{}\n\n{error}\n\n", added("fc_primary", 0));
        let primary_ok = format!("{created}\n\n{}\n\n{completed}\n\n", added("fc_primary", 0));
        let prefail = format!("{created}\n\n{error}\n\n");
        let fallback = format!(
            "{created}\n\n{}\n\n{completed}\n\n",
            added("fc_fallback", 0)
        );

        // Bug 085 as LiteLLM emits it, and the same splice hidden behind one
        // clean lifecycle with renumbered indexes: both are violations.
        let two_lifecycles = format!(
            "{created}\n\n{}\n\n{created}\n\n{}\n\n",
            added("fc_primary", 0),
            added("fc_fallback", 0)
        );
        let composed = format!(
            "{created}\n\n{}\n\n{}\n\n{completed}\n\n",
            added("fc_primary", 0),
            added("fc_fallback", 1)
        );
        for client in [&two_lifecycles, &composed] {
            assert!(matches!(
                responses_fallback_not_spliced_after_delivery(
                    client,
                    &[&primary_failed, &fallback]
                ),
                Verdict::Violation(_)
            ));
        }
        // Controls: nothing delivered before the failure, no failure at all,
        // and a failed attempt whose items never reached the client.
        let fallback_only = format!("{created}\n\n{created}\n\n{}\n\n", added("fc_fallback", 0));
        assert_eq!(
            responses_fallback_not_spliced_after_delivery(&fallback_only, &[&prefail, &fallback]),
            Verdict::Conformant
        );
        let single = format!("{created}\n\n{}\n\n", added("fc_primary", 0));
        assert_eq!(
            responses_fallback_not_spliced_after_delivery(&single, &[&primary_ok]),
            Verdict::Conformant
        );
        let unseen = format!("{created}\n\n{}\n\n", added("fc_fallback", 0));
        assert_eq!(
            responses_fallback_not_spliced_after_delivery(&unseen, &[&primary_failed, &fallback]),
            Verdict::Conformant
        );
        assert!(matches!(
            responses_fallback_not_spliced_after_delivery("", &[&primary_failed]),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn gemini_inline_media_checker_needs_the_upstream_to_decide() {
        let with_image = r#"{"candidates":[{"content":{"parts":[
            {"text":"here you go"},
            {"inlineData":{"mimeType":"image/png","data":"Zm9v"}}
        ]}}]}"#;
        let text_only = r#"{"candidates":[{"content":{"parts":[{"text":"no image today"}]}}]}"#;
        let client_text_only =
            r#"{"choices":[{"message":{"role":"assistant","content":"here you go"}}]}"#;
        let client_with_block = r#"{"choices":[{"message":{"role":"assistant","content":[
            {"type":"image_url","image_url":{"url":"data:image/png;base64,Zm9v"}}
        ]}}]}"#;

        // The defect: upstream generated an image, the client response dropped it.
        assert!(matches!(
            gemini_inline_media_preserved_in_chat_response(with_image, client_text_only),
            Verdict::Violation(_)
        ));
        // Fixed behavior: the same upstream, but the client response carries the block.
        assert_eq!(
            gemini_inline_media_preserved_in_chat_response(with_image, client_with_block),
            Verdict::Conformant
        );
        // Nothing to preserve: upstream never generated an image this turn.
        assert_eq!(
            gemini_inline_media_preserved_in_chat_response(text_only, client_text_only),
            Verdict::Conformant
        );
    }

    #[test]
    fn gemini_inline_media_checker_rejects_malformed_input() {
        assert!(matches!(
            gemini_inline_media_preserved_in_chat_response("not json", "{}"),
            Verdict::Violation(_)
        ));
        let with_image = r#"{"candidates":[{"content":{"parts":[
            {"inlineData":{"mimeType":"image/png","data":"Zm9v"}}
        ]}}]}"#;
        assert!(matches!(
            gemini_inline_media_preserved_in_chat_response(with_image, "not json"),
            Verdict::Violation(_)
        ));
        assert!(matches!(
            gemini_inline_media_preserved_in_chat_response(with_image, "{}"),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn gemini_inline_media_stream_checker() {
        let chunk_with_image_dropped = r#"data: {"choices":[{"delta":{"role":"assistant"}}],"extra_fields":{"raw_response":"{\"candidates\":[{\"content\":{\"parts\":[{\"inlineData\":{\"mimeType\":\"image/png\",\"data\":\"Zm9v\"}}]}}]}"}}

data: [DONE]
"#;
        assert!(matches!(
            gemini_inline_media_preserved_in_chat_stream(chunk_with_image_dropped),
            Verdict::Violation(_)
        ));

        let chunk_with_image_preserved = r#"data: {"choices":[{"delta":{"content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,Zm9v"}}]}}],"extra_fields":{"raw_response":"{\"candidates\":[{\"content\":{\"parts\":[{\"inlineData\":{\"mimeType\":\"image/png\",\"data\":\"Zm9v\"}}]}}]}"}}

data: [DONE]
"#;
        assert_eq!(
            gemini_inline_media_preserved_in_chat_stream(chunk_with_image_preserved),
            Verdict::Conformant
        );

        let chunk_text_only = r#"data: {"choices":[{"delta":{"content":"hi"}}],"extra_fields":{"raw_response":"{\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}"}}

data: [DONE]
"#;
        assert_eq!(
            gemini_inline_media_preserved_in_chat_stream(chunk_text_only),
            Verdict::Conformant
        );
    }

    #[test]
    fn gemini_inline_media_checker_still_flags_the_observed_caption_only_drop() {
        // The exact shape currently observed live (transcripts/075/live/chat-nonstream.jsonl):
        // a real caption comes through in message.content as a plain string, but there is no
        // content array, no image_url/input_audio block, and no images[] sibling array at all.
        // This must still score Violation; broadening the checker for #4907 must not paper over
        // the still-current defect.
        let with_image = r#"{"candidates":[{"content":{"parts":[
            {"text":"Here's that image for you! "},
            {"inlineData":{"mimeType":"image/png","data":"Zm9v"}}
        ]}}]}"#;
        let client_caption_only = r#"{"choices":[{"message":{
            "role":"assistant","content":"Here's that image for you! "
        }}]}"#;
        assert!(matches!(
            gemini_inline_media_preserved_in_chat_response(with_image, client_caption_only),
            Verdict::Violation(_)
        ));
    }

    #[test]
    fn gemini_inline_media_checker_accepts_upstream_pr_4907_images_sibling_shape() {
        // Regression test for B1: bifrost's own upstream has an open PR,
        // https://github.com/maximhq/bifrost/pull/4907 ("Closes #2367"), that adds the
        // assistant-side image carrier as a SIBLING field `ChatAssistantMessage.Images` ->
        // JSON `"images": [{"type": "image_url", "image_url": {"url": "data:..."}}]`, not as a
        // content block. If Gemini's chat.go is ever fixed following that same shape, the
        // checker must recognize it as Conformant, not Violation, or the frozen invariant could
        // never detect the real fix landing.
        let with_image = r#"{"candidates":[{"content":{"parts":[
            {"text":"here you go"},
            {"inlineData":{"mimeType":"image/png","data":"Zm9v"}}
        ]}}]}"#;
        let client_with_images_sibling = r#"{"choices":[{"message":{
            "role":"assistant",
            "content":"here you go",
            "images":[{"type":"image_url","image_url":{"url":"data:image/png;base64,Zm9v"}}]
        }}]}"#;
        assert_eq!(
            gemini_inline_media_preserved_in_chat_response(with_image, client_with_images_sibling),
            Verdict::Conformant
        );

        // An empty images[] array must NOT count: that is not a real fix, just an empty field.
        let client_empty_images = r#"{"choices":[{"message":{
            "role":"assistant","content":"here you go","images":[]
        }}]}"#;
        assert!(matches!(
            gemini_inline_media_preserved_in_chat_response(with_image, client_empty_images),
            Verdict::Violation(_)
        ));

        // Streaming counterpart: the images[] sibling array on `delta` in a later chunk than the
        // one carrying the raw upstream inlineData part must still be recognized.
        let stream_with_images_sibling = r#"data: {"choices":[{"delta":{"role":"assistant","content":"here you go"}}],"extra_fields":{"raw_response":"{\"candidates\":[{\"content\":{\"parts\":[{\"inlineData\":{\"mimeType\":\"image/png\",\"data\":\"Zm9v\"}}]}}]}"},"id":"exch-1"}

data: {"choices":[{"delta":{"images":[{"type":"image_url","image_url":{"url":"data:image/png;base64,Zm9v"}}]}}],"id":"exch-1"}

data: [DONE]
"#;
        assert_eq!(
            gemini_inline_media_preserved_in_chat_stream(stream_with_images_sibling),
            Verdict::Conformant
        );
    }

    #[test]
    fn response_conversation_checker_requires_complete_valid_evidence() {
        let clean = r#"{"body_raw":"{\"messages\":[{\"role\":\"user\",\"content\":\"SEED CANARY\"},{\"role\":\"assistant\",\"content\":\"ok\"},{\"role\":\"user\",\"content\":\"RECALL\"}]}"}"#;
        assert_eq!(
            response_conversation_preserves_history(clean, "RECALL", "SEED CANARY", 1,),
            Verdict::Conformant
        );
        for evidence in ["", "not-json", r#"{"auth_scope":"attacker"}"#] {
            assert!(matches!(
                response_conversation_preserves_history(evidence, "RECALL", "SEED CANARY", 1,),
                Verdict::Violation(_)
            ));
        }
    }

    #[test]
    fn endpoint_family_checker_rejects_vacuous_or_foreign_evidence() {
        let json = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n";
        let sse = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
        let chat = r#"{"object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"x"},"finish_reason":"stop"}]}"#;
        let response = r#"{"object":"response","output":[]}"#;
        assert_eq!(
            endpoint_response_family_preserved("/v1/chat/completions", &format!("{json}{chat}")),
            Verdict::Conformant
        );
        assert_eq!(
            endpoint_response_family_preserved("/v1/responses", &format!("{json}{response}")),
            Verdict::Conformant
        );
        let responses_stream =
            "data: {\"type\":\"response.created\"}\n\ndata: {\"type\":\"response.completed\"}\n\n";
        assert_eq!(
            endpoint_response_family_preserved(
                "/v1/responses",
                &format!("{sse}{responses_stream}")
            ),
            Verdict::Conformant
        );
        let cases = [
            ("/v1/responses", format!("{json}{chat}")),
            ("/v1/chat/completions", format!("{json}{response}")),
            ("/v1/responses", format!("{json}null")),
            ("/v1/chat/completions", format!("{json}not-json")),
            (
                "/v1/chat/completions",
                format!("HTTP/1.1 500 Internal Server Error\r\n\r\n{chat}"),
            ),
            ("/v1/chat/completions", chat.to_owned()),
            ("/v1/embeddings", format!("{json}{chat}")),
            (
                "/v1/responses",
                format!("{sse}data: {{\"type\":\"response.created\"}}\n\n"),
            ),
            ("/v1/chat/completions", format!("{sse}{responses_stream}")),
            ("/v1/chat/completions", format!("{sse}data: [DONE]\n\n")),
        ];
        for (endpoint, capture) in cases {
            assert!(
                matches!(
                    endpoint_response_family_preserved(endpoint, &capture),
                    Verdict::Violation(_)
                ),
                "{endpoint} must reject {capture:?}"
            );
        }
    }
    fn stop_record(
        stop: &[&str],
        generation: Option<&str>,
        text: &str,
        reason: &str,
        seq: Option<&str>,
    ) -> String {
        serde_json::json!({
            "stop_sequences": stop,
            "generation": generation,
            "text": text,
            "stop_reason": reason,
            "stop_sequence": seq,
        })
        .to_string()
    }

    #[test]
    fn anthropic_stop_sequence_dropped_is_caught() {
        let line = stop_record(
            &["</a>", "\n\nHuman:"],
            Some("<a>x</a> tail"),
            "<a>x",
            "end_turn",
            None,
        );
        let v = anthropic_stop_sequence_reported(&line);
        assert!(
            matches!(&v, Verdict::Violation(r) if r.contains("\"</a>\"")),
            "{v:?}"
        );
    }

    #[test]
    fn anthropic_stop_sequence_reported_is_conformant() {
        let line = stop_record(
            &["</a>", "\n\nHuman:"],
            Some("<a>x</a> tail"),
            "<a>x",
            "stop_sequence",
            Some("</a>"),
        );
        assert_eq!(anthropic_stop_sequence_reported(&line), Verdict::Conformant);
    }

    #[test]
    fn anthropic_stop_sequence_hosted_report_is_validated() {
        let ok = stop_record(&["</a>"], None, "<a>x", "stop_sequence", Some("</a>"));
        assert_eq!(anthropic_stop_sequence_reported(&ok), Verdict::Conformant);
        let unrequested = stop_record(&["</a>"], None, "<a>x", "stop_sequence", Some("</b>"));
        assert!(!anthropic_stop_sequence_reported(&unrequested).is_conformant());
        let invented = stop_record(
            &["</a>"],
            Some("<a>x tail"),
            "<a>x",
            "stop_sequence",
            Some("</a>"),
        );
        assert!(!anthropic_stop_sequence_reported(&invented).is_conformant());
        let null_seq = stop_record(&["</a>"], None, "<a>x", "stop_sequence", None);
        assert!(!anthropic_stop_sequence_reported(&null_seq).is_conformant());
        let leaked = stop_record(&["</a>"], None, "<a>x</a>", "stop_sequence", Some("</a>"));
        assert!(!anthropic_stop_sequence_reported(&leaked).is_conformant());
    }

    #[test]
    fn anthropic_natural_end_without_stop_sequences_is_conformant() {
        let line = stop_record(
            &[],
            Some("<a>x</a> tail"),
            "<a>x</a> tail",
            "end_turn",
            None,
        );
        assert_eq!(anthropic_stop_sequence_reported(&line), Verdict::Conformant);
    }

    fn with_budget(line: &str, max_tokens: u64, output_tokens: u64) -> String {
        let mut record: Value = serde_json::from_str(line).unwrap();
        record["max_tokens"] = max_tokens.into();
        record["output_tokens"] = output_tokens.into();
        record.to_string()
    }

    #[test]
    fn anthropic_length_stop_before_sequence_is_conformant() {
        let line = stop_record(&["</a>"], Some("<a>x"), "<a>x", "max_tokens", None);
        assert_eq!(anthropic_stop_sequence_reported(&line), Verdict::Conformant);
    }

    #[test]
    fn anthropic_length_stop_at_delimiter_boundary_is_conformant() {
        // The budget runs out exactly where the delimiter would begin. Whether or
        // not in-flight tokens after the cut were emitted, this is a length stop.
        for generation in ["<a>x", "<a>x</a> tail"] {
            let line = with_budget(
                &stop_record(&["</a>"], Some(generation), "<a>x", "max_tokens", None),
                3,
                3,
            );
            assert_eq!(
                anthropic_stop_sequence_reported(&line),
                Verdict::Conformant,
                "{generation:?}"
            );
        }
    }

    #[test]
    fn anthropic_max_tokens_with_unused_budget_is_rejected() {
        let line = with_budget(
            &stop_record(&["</a>"], Some("<a>x</a> tail"), "<a>x", "max_tokens", None),
            200,
            4,
        );
        assert!(!anthropic_stop_sequence_reported(&line).is_conformant());
    }

    #[test]
    fn anthropic_stop_sequence_must_name_the_delimiter_that_fired() {
        let stop = ["END", "STOP"];
        let first = stop_record(
            &stop,
            Some("helloENDtailSTOP"),
            "hello",
            "stop_sequence",
            Some("END"),
        );
        assert_eq!(
            anthropic_stop_sequence_reported(&first),
            Verdict::Conformant
        );
        let wrong = stop_record(
            &stop,
            Some("helloENDtailSTOP"),
            "hello",
            "stop_sequence",
            Some("STOP"),
        );
        assert!(!anthropic_stop_sequence_reported(&wrong).is_conformant());
        let later = stop_record(
            &stop,
            Some("aENDSTOP"),
            "aEND",
            "stop_sequence",
            Some("STOP"),
        );
        assert!(!anthropic_stop_sequence_reported(&later).is_conformant());
        let truncated = stop_record(
            &["STOP"],
            Some("hello world STOP"),
            "hello",
            "stop_sequence",
            Some("STOP"),
        );
        assert!(!anthropic_stop_sequence_reported(&truncated).is_conformant());
    }

    #[test]
    fn anthropic_sequence_on_other_stop_reason_is_rejected() {
        let line = stop_record(&["</a>"], Some("<a>x"), "<a>x", "end_turn", Some("</a>"));
        assert!(!anthropic_stop_sequence_reported(&line).is_conformant());
    }

    #[test]
    fn anthropic_partial_delimiter_leak_with_end_turn_is_caught() {
        // ai-dynamo 1.5.0 returns the delimiter minus its last character.
        let line = stop_record(
            &["</a>"],
            Some("<a>x</a> tail"),
            "<a>x</a",
            "end_turn",
            None,
        );
        assert!(!anthropic_stop_sequence_reported(&line).is_conformant());
    }

    #[test]
    fn anthropic_stop_after_natural_text_end_is_not_a_hit() {
        // A sequence emitted after the point the text stopped did not end the turn.
        let line = stop_record(&["</a>"], Some("<a>x tail </a>"), "<a>x", "end_turn", None);
        assert_eq!(anthropic_stop_sequence_reported(&line), Verdict::Conformant);
    }

    #[test]
    fn anthropic_stop_sequence_malformed_or_empty_capture_is_rejected() {
        assert!(!anthropic_stop_sequence_reported("not json").is_conformant());
        assert!(!anthropic_stop_sequence_reported("{\"text\":\"x\"}").is_conformant());
        assert!(!anthropic_stop_sequence_reported("").is_conformant());
    }

    #[test]
    fn registration_checker_flags_a_registration_only_one_path_can_see() {
        // Recorded from NIXL's POSIX backend: FILE_SEG registered with len == 0 at
        // offset 4096. Register and deregister both succeed, the transfer fails.
        let cell = r#"{"cell":"B","reg_len":0,"offset":4096,"register":0,
            "createXferReq":-4,"covered":true,"deregister":0}"#;
        let verdict = registration_resolvable_by_both_paths(cell);
        assert!(
            matches!(&verdict, Verdict::Violation(reason)
                if reason.contains("accepted and can be deregistered")),
            "{verdict:?}"
        );
    }

    #[test]
    fn registration_checker_accepts_both_controls() {
        // len == 0 at offset 0 resolves, because the wrapped add cannot wrap at 0.
        assert_eq!(
            registration_resolvable_by_both_paths(
                r#"{"cell":"A","register":0,"createXferReq":0,"covered":true,"deregister":0}"#
            ),
            Verdict::Conformant
        );
        // An explicit len at the same offset resolves.
        assert_eq!(
            registration_resolvable_by_both_paths(
                r#"{"cell":"C","register":0,"createXferReq":0,"covered":true,"deregister":0}"#
            ),
            Verdict::Conformant
        );
    }

    #[test]
    fn registration_checker_does_not_flag_a_correct_refusal() {
        // The transfer range is outside the registration. Refusing is right, and a
        // registration the transfer path never claimed must not be scored.
        assert_eq!(
            registration_resolvable_by_both_paths(
                r#"{"register":0,"createXferReq":-4,"covered":false,"deregister":0}"#
            ),
            Verdict::Conformant
        );
        // Nothing was registered at all.
        assert_eq!(
            registration_resolvable_by_both_paths(
                r#"{"register":-3,"createXferReq":-4,"covered":true,"deregister":-4}"#
            ),
            Verdict::Conformant
        );
    }

    #[test]
    fn registration_checker_rejects_vacuous_and_malformed_evidence() {
        for bad in [
            "",
            "not json",
            "[]",
            r#"{"register":0,"deregister":0}"#,
            r#"{"register":0,"createXferReq":-4,"deregister":0}"#,
            r#"{"register":"0","createXferReq":-4,"covered":true,"deregister":0}"#,
            r#"{"register":0,"createXferReq":-4,"covered":"yes","deregister":0}"#,
        ] {
            assert!(
                matches!(
                    registration_resolvable_by_both_paths(bad),
                    Verdict::Violation(_)
                ),
                "{bad:?} must not pass as evidence"
            );
        }
    }

    /// A chat-completions request whose structured-output schema pins one
    /// integer. The identifier is spliced as raw JSON text so a test can pin an
    /// integer that no `f64` can represent.
    fn schema_request(identifier: &str) -> String {
        r#"{"model":"capture-model","messages":[{"role":"user","content":"Return the allowed record ID."}],"max_tokens":32,"response_format":{"type":"json_schema","json_schema":{"name":"record","strict":true,"schema":{"type":"object","properties":{"record_id":{"type":"integer","enum":[IDENT]}},"required":["record_id"],"additionalProperties":false}}}}"#.replace("IDENT", identifier)
    }

    fn http_request(body: &str) -> String {
        format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost:8443\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn forwarded_body_checker_reports_a_rounded_integer() {
        let client = http_request(&schema_request("9007199254740993"));
        let forwarded = http_request(&schema_request("9007199254740992"));
        assert!(
            matches!(&forwarded_body_preserves_values(&client, &forwarded, &[]), Verdict::Violation(reason) if reason.contains("9007199254740993, forwarded 9007199254740992")),
            "the rounding must be named with both values: {client:?} vs {forwarded:?}"
        );
    }

    #[test]
    fn forwarded_body_checker_accepts_the_same_large_integer() {
        let request = http_request(&schema_request("9007199254740993"));
        assert_eq!(
            forwarded_body_preserves_values(&request, &request, &[]),
            Verdict::Conformant
        );
        // 2^53 exactly is the last integer f64 holds without rounding, so the
        // boundary value itself must not be reported.
        let boundary = http_request(&schema_request("9007199254740992"));
        assert_eq!(
            forwarded_body_preserves_values(&boundary, &boundary, &[]),
            Verdict::Conformant
        );
    }

    #[test]
    fn forwarded_body_checker_accepts_reordered_object_keys() {
        // A re-marshaled Go map sorts keys at every depth. Same values, same
        // key sets, different order: that is not the defect.
        let client = http_request(&schema_request("9007199254740993"));
        let reordered = r#"{"max_tokens":32,"messages":[{"content":"Return the allowed record ID.","role":"user"}],"model":"capture-model","response_format":{"json_schema":{"name":"record","schema":{"additionalProperties":false,"properties":{"record_id":{"enum":[9007199254740993],"type":"integer"}},"required":["record_id"],"type":"object"},"strict":true},"type":"json_schema"}}"#;
        assert_eq!(
            forwarded_body_preserves_values(&client, &http_request(reordered), &[]),
            Verdict::Conformant
        );
    }

    #[test]
    fn forwarded_body_checker_allows_declared_orchestration_fields() {
        let client = http_request(&schema_request("9007199254740993"));
        // The prefill leg adds transfer metadata and caps the budget. Both are
        // documented coordinator behaviour, so they must be declared, not
        // reported.
        let prefill = r#"{"kv_transfer_params":{"do_remote_decode":true,"do_remote_prefill":false},"max_completion_tokens":1,"max_tokens":1,"messages":[{"content":"Return the allowed record ID.","role":"user"}],"model":"capture-model","response_format":{"json_schema":{"name":"record","schema":{"additionalProperties":false,"properties":{"record_id":{"enum":[9007199254740993],"type":"integer"}},"required":["record_id"],"type":"object"},"strict":true},"type":"json_schema"},"stream":false}"#;
        let allowed = [
            "kv_transfer_params",
            "max_completion_tokens",
            "max_tokens",
            "stream",
        ];
        assert_eq!(
            forwarded_body_preserves_values(&client, &http_request(prefill), &allowed),
            Verdict::Conformant
        );
        // Without the declaration the same additions are reported, so an
        // undisclosed field change still fails.
        assert!(matches!(
            forwarded_body_preserves_values(&client, &http_request(prefill), &[]),
            Verdict::Violation(reason) if reason.contains("was added")
        ));
    }

    #[test]
    fn forwarded_body_checker_exempts_declared_fields_only_at_the_top_level() {
        // The allowlist names request fields, not key names: a rounded integer
        // inside a nested object must still be reported even when the nested
        // key happens to carry a declared name.
        let large = 9_007_199_254_740_993_i64;
        let client_body = serde_json::json!({
            "model": "capture-model",
            "messages": [],
            "max_tokens": 32,
            "nested": {"stream": large},
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "record",
                    "strict": true,
                    "schema": {
                        "type": "object",
                        "properties": {
                            "record_id": {"type": "integer", "enum": [large]}
                        },
                        "required": ["record_id"],
                        "additionalProperties": false
                    }
                }
            }
        });
        let mut rounded = client_body.clone();
        rounded["nested"]["stream"] = serde_json::json!(large - 1);
        let mut capped = client_body.clone();
        capped["max_tokens"] = serde_json::json!(1);
        let client = http_request(&client_body.to_string());
        let allowed = ["max_tokens", "stream"];
        assert!(matches!(
            forwarded_body_preserves_values(
                &client,
                &http_request(&rounded.to_string()),
                &allowed
            ),
            Verdict::Violation(reason) if reason.contains("/nested/stream")
        ));
        // Both changes at once: the declared one is still exempt, the nested one
        // is still reported.
        let mut both = capped.clone();
        both["nested"]["stream"] = serde_json::json!(large - 1);
        assert!(matches!(
            forwarded_body_preserves_values(&client, &http_request(&both.to_string()), &allowed),
            Verdict::Violation(reason) if reason.contains("/nested/stream")
        ));
        // Only the declared top-level field changed: that is conformant.
        assert_eq!(
            forwarded_body_preserves_values(&client, &http_request(&capped.to_string()), &allowed),
            Verdict::Conformant
        );
    }

    #[test]
    fn forwarded_body_checker_fails_closed_on_absent_or_malformed_evidence() {
        let client = http_request(&schema_request("9007199254740993"));
        let no_schema = http_request(r#"{"model":"capture-model","messages":[]}"#);
        let malformed = http_request(r#"{"model":"capture-model","messages":"#);
        let not_http = "no header terminator at all";
        let no_client_schema = http_request(r#"{"model":"capture-model","messages":[]}"#);
        assert!(matches!(
            forwarded_body_preserves_values(&client, &no_schema, &[]),
            Verdict::Violation(reason) if reason.contains("carries no response_format")
        ));
        assert!(matches!(
            forwarded_body_preserves_values(&client, &malformed, &[]),
            Verdict::Violation(reason) if reason.contains("not valid JSON")
        ));
        assert!(matches!(
            forwarded_body_preserves_values(&client, not_http, &[]),
            Verdict::Violation(reason) if reason.contains("not a raw HTTP message")
        ));
        assert!(matches!(
            forwarded_body_preserves_values(&no_client_schema, &no_schema, &[]),
            Verdict::Violation(reason) if reason.contains("carries no response_format")
        ));
    }

    #[test]
    fn forwarded_body_checker_reports_other_value_changes() {
        let client = http_request(&schema_request("9007199254740993"));
        let dropped_entry = http_request(
            r#"{"model":"capture-model","messages":[],"max_tokens":32,"response_format":{"type":"json_schema","json_schema":{"name":"record","strict":true,"schema":{"type":"object","properties":{"record_id":{"type":"integer","enum":[]}},"required":["record_id"],"additionalProperties":false}}}}"#,
        );
        assert!(matches!(
            forwarded_body_preserves_values(&client, &dropped_entry, &[]),
            Verdict::Violation(reason) if reason.contains("/enum")
        ));
        let renamed_type = http_request(
            r#"{"model":"capture-model","messages":[],"max_tokens":32,"response_format":{"type":"json_schema","json_schema":{"name":"record","strict":true,"schema":{"type":"object","properties":{"record_id":{"type":"string","enum":["9007199254740993"]}},"required":["record_id"],"additionalProperties":false}}}}"#,
        );
        assert!(matches!(
            forwarded_body_preserves_values(&client, &renamed_type, &[]),
            Verdict::Violation(reason) if reason.contains("client sent \"integer\"")
        ));
    }

    #[test]
    fn server_tool_checker_passes_an_unchanged_definition() {
        let client = http_request(
            r#"{"model":"m","messages":[],"tools":[{"type":"web_search_20250305","name":"web_search","max_uses":8},{"name":"Bash","input_schema":{"type":"object"}}]}"#,
        );
        let reordered = http_request(
            r#"{"model":"target","messages":[],"tools":[{"name":"Bash","input_schema":{"type":"object"}},{"max_uses":8,"name":"web_search","type":"web_search_20250305"}]}"#,
        );
        assert_eq!(
            anthropic_server_tools_forwarded(&client, &reordered),
            Verdict::Conformant
        );
    }

    #[test]
    fn server_tool_checker_reports_a_rebuilt_or_missing_tool() {
        let client = http_request(
            r#"{"model":"m","messages":[],"tools":[{"type":"web_search_20250305","name":"web_search","max_uses":8}]}"#,
        );
        let rebuilt = http_request(
            r#"{"model":"target","messages":[],"tools":[{"name":"web_search","description":"","input_schema":{}}]}"#,
        );
        assert!(matches!(
            anthropic_server_tools_forwarded(&client, &rebuilt),
            Verdict::Violation(reason) if reason.contains("web_search_20250305") && reason.contains("input_schema")
        ));
        let dropped = http_request(r#"{"model":"target","messages":[]}"#);
        assert!(matches!(
            anthropic_server_tools_forwarded(&client, &dropped),
            Verdict::Violation(reason) if reason.contains("was not forwarded")
        ));
        let lost_option = http_request(
            r#"{"model":"target","messages":[],"tools":[{"type":"web_search_20250305","name":"web_search"}]}"#,
        );
        assert!(matches!(
            anthropic_server_tools_forwarded(&client, &lost_option),
            Verdict::Violation(reason) if reason.contains("was forwarded as")
        ));
    }

    #[test]
    fn server_tool_checker_is_not_vacuous() {
        let custom_only = http_request(
            r#"{"model":"m","messages":[],"tools":[{"type":"custom","name":"Bash","input_schema":{"type":"object"}}]}"#,
        );
        assert!(matches!(
            anthropic_server_tools_forwarded(&custom_only, &custom_only),
            Verdict::Violation(reason) if reason.contains("declares no Anthropic server tool")
        ));
        assert!(matches!(
            anthropic_server_tools_forwarded("not http", &custom_only),
            Verdict::Violation(reason) if reason.contains("not a raw HTTP message")
        ));
    }

    #[test]
    fn codex_namespace_checker_uses_the_upstream_call_name_not_the_returned_bytes() {
        let plain_and_nested = serde_json::json!({
            "tools": [
                {"type": "function", "name": "search", "parameters": {}},
                {"type": "namespace", "name": "mcp__docs__", "tools": [
                    {"type": "function", "name": "search", "parameters": {}}
                ]}
            ]
        });
        let response = serde_json::json!({
            "output": [{"type": "function_call", "call_id": "c1", "name": "search",
                        "namespace": "mcp__docs__"}]
        });

        // The model called the bare top-level tool. The namespace is a hijack.
        let hijack = serde_json::json!({
            "called_upstream_name": "search",
            "client_request_body_raw": plain_and_nested.to_string(),
            "client_response_body_raw": response.to_string(),
        });
        assert!(matches!(
            codex_namespace_only_applies_to_namespaced_tools(&hijack.to_string(), 1),
            Verdict::Violation(_)
        ));

        // The SAME response bytes, but the backend called the qualified name.
        // Restoring the pair is correct, so this must pass. This is the case a
        // request-and-response-only checker gets wrong.
        let valid_restore = serde_json::json!({
            "called_upstream_name": "mcp__docs____search",
            "client_request_body_raw": plain_and_nested.to_string(),
            "client_response_body_raw": response.to_string(),
        });
        assert_eq!(
            codex_namespace_only_applies_to_namespaced_tools(&valid_restore.to_string(), 1),
            Verdict::Conformant
        );

        // A pair the request never declared, whichever name was called.
        let undeclared = serde_json::json!({
            "called_upstream_name": "search",
            "client_request_body_raw": serde_json::json!({"tools": [
                {"type": "function", "name": "search", "parameters": {}}
            ]}).to_string(),
            "client_response_body_raw": response.to_string(),
        });
        assert!(matches!(
            codex_namespace_only_applies_to_namespaced_tools(&undeclared.to_string(), 1),
            Verdict::Violation(_)
        ));

        // No namespace on a top-level tool is conformant.
        let plain_only = serde_json::json!({
            "called_upstream_name": "search",
            "client_request_body_raw": serde_json::json!({"tools": [
                {"type": "function", "name": "search", "parameters": {}}
            ]}).to_string(),
            "client_response_body_raw": serde_json::json!({
                "output": [{"type": "function_call", "call_id": "c1", "name": "search"}]
            }).to_string(),
        });
        assert_eq!(
            codex_namespace_only_applies_to_namespaced_tools(&plain_only.to_string(), 1),
            Verdict::Conformant
        );

        // The streamed shape is judged the same way.
        let stream = format!(
            "data: {}\n\ndata: {}\n\n",
            serde_json::json!({"type": "response.output_item.added", "item": {
                "type": "function_call", "call_id": "c1", "name": "search",
                "namespace": "mcp__docs__"}}),
            serde_json::json!({"type": "response.output_item.done", "item": {
                "type": "function_call", "call_id": "c1", "name": "search",
                "namespace": "mcp__docs__"}}),
        );
        for (called, conformant) in [("search", false), ("mcp__docs____search", true)] {
            let streamed = serde_json::json!({
                "called_upstream_name": called,
                "client_request_body_raw": plain_and_nested.to_string(),
                "client_response_body_raw": stream,
            });
            let verdict =
                codex_namespace_only_applies_to_namespaced_tools(&streamed.to_string(), 1);
            if conformant {
                assert_eq!(verdict, Verdict::Conformant, "called {called}");
            } else {
                assert!(matches!(verdict, Verdict::Violation(_)), "called {called}");
            }
        }
    }

    #[test]
    fn codex_namespace_checker_refuses_evidence_it_cannot_judge() {
        let request = serde_json::json!({"tools": [
            {"type": "function", "name": "search", "parameters": {}},
            {"type": "namespace", "name": "mcp__docs__", "tools": [
                {"type": "function", "name": "search", "parameters": {}}
            ]}
        ]})
        .to_string();
        let response = serde_json::json!({
            "output": [{"type": "function_call", "call_id": "c1", "name": "search",
                        "namespace": "mcp__docs__"}]
        })
        .to_string();
        let record = |called: Option<&str>| match called {
            Some(name) => serde_json::json!({
                "called_upstream_name": name,
                "client_request_body_raw": request,
                "client_response_body_raw": response,
            })
            .to_string(),
            None => serde_json::json!({
                "client_request_body_raw": request,
                "client_response_body_raw": response,
            })
            .to_string(),
        };
        let hijack = record(Some("search"));
        let valid = record(Some("mcp__docs____search"));

        // Vacuous, foreign, and over-claimed trial counts never pass.
        for evidence in ["", "not-json", r#"{"auth_scope":"attacker"}"#, &hijack] {
            assert!(
                matches!(
                    codex_namespace_only_applies_to_namespaced_tools(evidence, 2),
                    Verdict::Violation(_)
                ),
                "{evidence:?} must not pass as evidence"
            );
        }
        assert!(matches!(
            codex_namespace_only_applies_to_namespaced_tools(&hijack, 0),
            Verdict::Violation(_)
        ));
        // Without the recorded upstream call the checker cannot tell a hijack
        // from a valid restore, so it must refuse rather than guess.
        assert!(matches!(
            codex_namespace_only_applies_to_namespaced_tools(&record(None), 1),
            Verdict::Violation(_)
        ));
        // The valid restore is still judged on its own merits.
        assert_eq!(
            codex_namespace_only_applies_to_namespaced_tools(&valid, 1),
            Verdict::Conformant
        );
    }

    #[test]
    fn client_cache_breakpoints_must_reach_the_provider() {
        let message_level = r#"{"messages":[{"role":"system","content":"sys","cache_control":{"type":"ephemeral"}},{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]}"#;
        let block_level = r#"{"messages":[{"role":"system","content":[{"type":"text","text":"sys","cache_control":{"type":"ephemeral"}}]},{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]}]}"#;
        let unmarked = r#"{"messages":[{"role":"user","content":"hi"}]}"#;
        let anthropic_dropped = r#"{"system":"sys","messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}]}"#;
        let anthropic_kept = r#"{"system":[{"type":"text","text":"sys","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]}]}"#;
        let anthropic_one = r#"{"system":[{"type":"text","text":"sys","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":"hi"}]}"#;
        let bedrock_kept = r#"{"system":[{"text":"sys"},{"cachePoint":{"type":"default"}}],"messages":[{"role":"user","content":[{"text":"hi"},{"cachePoint":{"type":"default"}}]}]}"#;

        for client in [message_level, block_level] {
            assert!(matches!(
                client_cache_breakpoints_reach_provider(client, anthropic_dropped),
                Verdict::Violation(reason) if reason.starts_with(CLIENT_CACHE_BREAKPOINT_DROPPED)
            ));
            assert!(
                !client_cache_breakpoints_reach_provider(client, anthropic_one).is_conformant()
            );
            assert_eq!(
                client_cache_breakpoints_reach_provider(client, anthropic_kept),
                Verdict::Conformant
            );
            assert_eq!(
                client_cache_breakpoints_reach_provider(client, bedrock_kept),
                Verdict::Conformant
            );
        }
        // A client that asked for nothing does not exercise the invariant.
        assert!(!client_cache_breakpoints_reach_provider(unmarked, anthropic_kept).is_conformant());
        // Markers beyond Anthropic's four are not required.
        let six: Vec<String> = (0..6)
            .map(|i| {
                format!(
                    r#"{{"role":"user","content":"m{i}","cache_control":{{"type":"ephemeral"}}}}"#
                )
            })
            .collect();
        let many = format!(r#"{{"messages":[{}]}}"#, six.join(","));
        let four: Vec<String> = (0..4)
            .map(|i| {
                format!(r#"{{"type":"text","text":"m{i}","cache_control":{{"type":"ephemeral"}}}}"#)
            })
            .collect();
        let clamped = format!(
            r#"{{"messages":[{{"role":"user","content":[{}]}}]}}"#,
            four.join(",")
        );
        assert_eq!(
            client_cache_breakpoints_reach_provider(&many, &clamped),
            Verdict::Conformant
        );

        // Two marked blocks in one message ask for two breakpoints.
        let two_blocks = r#"{"messages":[{"role":"user","content":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}},{"type":"text","text":"b","cache_control":{"type":"ephemeral"}}]}]}"#;
        let kept_one = r#"{"messages":[{"role":"user","content":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}},{"type":"text","text":"b"}]}]}"#;
        let kept_two = r#"{"messages":[{"role":"user","content":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}},{"type":"text","text":"b","cache_control":{"type":"ephemeral"}}]}]}"#;
        assert!(matches!(
            client_cache_breakpoints_reach_provider(two_blocks, kept_one),
            Verdict::Violation(reason) if reason.starts_with(CLIENT_CACHE_BREAKPOINT_DROPPED)
        ));
        assert_eq!(
            client_cache_breakpoints_reach_provider(two_blocks, kept_two),
            Verdict::Conformant
        );

        // A tool parameter that happens to be named cache_control is not a breakpoint.
        let one_marker =
            r#"{"messages":[{"role":"user","content":"hi","cache_control":{"type":"ephemeral"}}]}"#;
        let schema_only = r#"{"messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}],"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object","properties":{"cache_control":{"type":"object"}}}}}]}"#;
        assert!(!client_cache_breakpoints_reach_provider(one_marker, schema_only).is_conformant());
        let anthropic_schema_only = r#"{"messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}],"tools":[{"name":"f","input_schema":{"type":"object","properties":{"cache_control":{"type":"object"}}}}]}"#;
        assert!(
            !client_cache_breakpoints_reach_provider(one_marker, anthropic_schema_only)
                .is_conformant()
        );
        // A marker on a tool definition, or kept at message level for an
        // OpenAI-compatible provider, is a breakpoint.
        let tool_marker = r#"{"messages":[{"role":"user","content":"hi"}],"tools":[{"name":"f","input_schema":{},"cache_control":{"type":"ephemeral"}}]}"#;
        assert_eq!(
            client_cache_breakpoints_reach_provider(one_marker, tool_marker),
            Verdict::Conformant
        );
        assert_eq!(
            client_cache_breakpoints_reach_provider(one_marker, one_marker),
            Verdict::Conformant
        );
    }

    const IMG_107: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk";
    const CALL_107: &str = r#"{"role":"model","parts":[{"function_call":{"name":"f","args":{}}}]}"#;
    const REJECTED_107: &str = r#"{"error":{"code":400,"message":"Multimodal function responses are not supported for this model.","status":"INVALID_ARGUMENT"}}"#;

    fn png_107(data: &str) -> String {
        format!("data:image/png;base64,{data}")
    }

    /// A Gemini body: the model's function call, then `tool_turn`, optionally
    /// after an earlier user turn.
    fn gemini_107(before: &str, tool_turn: &str) -> String {
        format!(r#"{{"contents":[{before}{CALL_107},{tool_turn}]}}"#)
    }

    fn chat_client_107() -> String {
        format!(
            r#"{{"messages":[{{"role":"tool","tool_call_id":"c","content":[{{"type":"text","text":"t"}},{{"type":"image_url","image_url":{{"url":"{}"}}}}]}}]}}"#,
            png_107(IMG_107)
        )
    }

    /// The same tool-result image in the Chat, Anthropic and Responses dialects.
    fn clients_107() -> [String; 3] {
        [
            chat_client_107(),
            format!(
                r#"{{"messages":[{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"t","content":[{{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{IMG_107}"}}}}]}}]}}]}}"#
            ),
            format!(
                r#"{{"input":[{{"type":"function_call_output","call_id":"c","output":[{{"type":"input_image","image_url":"{}"}}]}}]}}"#,
                png_107(IMG_107)
            ),
        ]
    }

    fn nested_107() -> String {
        gemini_107(
            "",
            &format!(
                r#"{{"role":"user","parts":[{{"function_response":{{"name":"f","response":{{}},"parts":[{{"inline_data":{{"mime_type":"image/png","data":"{IMG_107}"}}}}]}}}}]}}"#
            ),
        )
    }

    fn sibling_107() -> String {
        gemini_107(
            "",
            &format!(
                r#"{{"role":"user","parts":[{{"function_response":{{"name":"f","response":{{}}}}}},{{"inline_data":{{"mime_type":"image/png","data":"{IMG_107}"}}}}]}}"#
            ),
        )
    }

    /// A Gemini tool turn whose function response carries `response` and no image part.
    fn text_only_107(before: &str, response: &str) -> String {
        gemini_107(
            before,
            &format!(
                r#"{{"role":"user","parts":[{{"function_response":{{"name":"f","response":{response}}}}}]}}"#
            ),
        )
    }

    #[test]
    fn tool_result_images_count_wherever_the_tool_result_turn_carries_them() {
        let camel = gemini_107(
            "",
            &format!(
                r#"{{"role":"user","parts":[{{"functionResponse":{{"name":"f","response":{{}},"parts":[{{"inlineData":{{"mimeType":"image/png","data":"{IMG_107}"}}}}]}}}}]}}"#
            ),
        );
        // An OpenAI-compatible gateway may move the image into the user turn
        // right after the tool message, because tool messages carry text only.
        let chat_moved = format!(
            r#"{{"messages":[{{"role":"tool","tool_call_id":"c","content":"t"}},{{"role":"user","content":[{{"type":"image_url","image_url":{{"url":"{}"}}}}]}}]}}"#,
            png_107(IMG_107)
        );
        let clients = clients_107();
        let mut forwarded = vec![nested_107(), sibling_107(), camel, chat_moved];
        forwarded.extend(clients.iter().cloned());
        for client in &clients {
            for body in &forwarded {
                assert_eq!(
                    tool_result_images_reach_provider(client, body, 200, "{}"),
                    Verdict::Conformant,
                    "{body}"
                );
            }
            assert!(matches!(
                tool_result_images_reach_provider(client, &nested_107(), 400, REJECTED_107),
                Verdict::Violation(reason) if reason.starts_with(TOOL_RESULT_TURN_REJECTED)
                    && reason.contains("Multimodal function responses")
            ));
        }
    }

    #[test]
    fn tool_result_images_not_delivered_as_image_parts_with_the_result_are_dropped() {
        let earlier = format!(
            r#"{{"role":"user","parts":[{{"text":"look"}},{{"inline_data":{{"mime_type":"image/png","data":"{IMG_107}"}}}}]}},"#
        );
        let image_url = format!(
            r#"{{"type":"image_url","image_url":{{"url":"{}"}}}}"#,
            png_107(IMG_107)
        );
        let lost = [
            // dropped outright
            text_only_107("", r#"{"content":"t"}"#),
            // pasted as text into the function response: the #23712 shape,
            // which Gemini accepts with 200 and cannot see
            text_only_107("", &format!(r#"{{"content":"{}"}}"#, png_107(IMG_107))),
            // dumped as JSON into the function response
            text_only_107("", &format!(r#"{{"content":[{image_url}]}}"#)),
            // kept only as an earlier user image
            text_only_107(&earlier, r#"{"content":"t"}"#),
            // carried with a non-image MIME type
            sibling_107().replace("image/png", "text/plain"),
            // forwarded outside any tool-result turn
            format!(r#"{{"messages":[{{"role":"user","content":[{image_url}]}}]}}"#),
            // in a user turn after an unrelated assistant turn
            format!(
                r#"{{"messages":[{{"role":"tool","tool_call_id":"c","content":"t"}},{{"role":"assistant","content":"ok"}},{{"role":"user","content":[{image_url}]}}]}}"#
            ),
        ];
        for client in &clients_107() {
            for body in &lost {
                assert!(
                    matches!(
                        tool_result_images_reach_provider(client, body, 200, "{}"),
                        Verdict::Violation(reason) if reason.starts_with(TOOL_RESULT_IMAGE_DROPPED)
                    ),
                    "{body}"
                );
            }
        }
        // Two tool-result images need two deliveries; an earlier user copy does
        // not make up the second.
        let chat = chat_client_107();
        let two = chat.replace(r#"{"type":"text","text":"t"}"#, &image_url);
        assert!(matches!(
            tool_result_images_reach_provider(&two, &nested_107(), 200, "{}"),
            Verdict::Violation(reason) if reason.contains("client sent 2, forwarded tool-result turns carry 1")
        ));
        let masked = sibling_107().replacen(
            r#"{"contents":["#,
            &format!(r#"{{"contents":[{earlier}"#),
            1,
        );
        assert!(!tool_result_images_reach_provider(&two, &masked, 200, "{}").is_conformant());
        assert_eq!(
            tool_result_images_reach_provider(&chat, &masked, 200, "{}"),
            Verdict::Conformant
        );
    }

    #[test]
    fn tool_result_image_checker_refuses_bad_and_unexercised_input() {
        let chat = chat_client_107();
        let nested = nested_107();
        // An image outside any tool result does not exercise the invariant.
        let outside = format!(
            r#"{{"messages":[{{"role":"user","content":[{{"type":"image_url","image_url":{{"url":"{}"}}}}]}}]}}"#,
            png_107(IMG_107)
        );
        assert!(!tool_result_images_reach_provider(&outside, &nested, 200, "{}").is_conformant());
        // A remote image URL is not a payload the checker can follow.
        let remote = r#"{"messages":[{"role":"tool","tool_call_id":"c","content":[{"type":"image_url","image_url":{"url":"https://example.com/a.png"}}]}]}"#;
        assert!(!tool_result_images_reach_provider(remote, &nested, 200, "{}").is_conformant());
        // A truncated payload is not the image.
        let truncated = nested.replace(IMG_107, &IMG_107[..20]);
        assert!(!tool_result_images_reach_provider(&chat, &truncated, 200, "{}").is_conformant());
        // A non-JSON provider error still fails, with its text.
        assert!(matches!(
            tool_result_images_reach_provider(&chat, &nested, 502, "bad gateway"),
            Verdict::Violation(reason) if reason.ends_with("HTTP 502: bad gateway")
        ));
        assert!(!tool_result_images_reach_provider("nope", &nested, 200, "{}").is_conformant());
        assert!(!tool_result_images_reach_provider(&chat, "nope", 200, "{}").is_conformant());
        // A body in an unrecognized dialect has no tool-result turn.
        let bedrock = format!(
            r#"{{"messages":[{{"role":"user","content":[{{"toolResult":{{"content":[{{"image":{{"source":{{"bytes":"{IMG_107}"}}}}}}]}}}}]}}]}}"#
        );
        assert!(!tool_result_images_reach_provider(&chat, &bedrock, 200, "{}").is_conformant());
    }
}

/// Invariant (bug 111): under a virtual key scoped to a model allowlist, a `200`
/// response MUST have been dispatched to a model group inside that allowlist.
///
/// A proxy that reads the requested model from one place for the access check
/// and from another for routing can serve a model the key was never granted.
/// LiteLLM's auth reads the request body `model`, while the Google
/// `:generateContent` / `:streamGenerateContent` and
/// `/openai/deployments/{model}/images/...` handlers route on the URL path
/// model, so a key scoped to a cheap model is served a denied premium model
/// whenever the allowed model sits in the body and the denied model in the URL.
///
/// `served_model_group` is the LiteLLM model group the forwarded upstream call
/// resolved to, or `None` when nothing was dispatched (the request was rejected
/// before routing). A non-200 never serves a model, so it is conformant here;
/// the defect is a `200` served a group outside the key's allowlist. The check
/// states the invariant, not the bug: it holds for any route and flips the day
/// the dispatched model is bounded by the same allowlist the key is checked
/// against.
pub fn served_model_within_key_allowlist(
    allowlist: &[&str],
    status: u16,
    served_model_group: Option<&str>,
) -> Verdict {
    if status != 200 {
        return Verdict::Conformant;
    }
    match served_model_group {
        None => Verdict::Conformant,
        Some(group) if allowlist.contains(&group) => Verdict::Conformant,
        Some(group) => Verdict::Violation(format!(
            "200 response served model group {group:?}, outside the calling key's allowlist {allowlist:?}"
        )),
    }
}

#[cfg(test)]
mod served_model_within_key_allowlist_tests {
    use super::{served_model_within_key_allowlist, Verdict};

    #[test]
    fn a_rejection_serves_nothing() {
        // The body-model 403 control: denied before routing, nothing served.
        assert_eq!(
            served_model_within_key_allowlist(&["cheap-model"], 403, None),
            Verdict::Conformant
        );
    }

    #[test]
    fn a_200_inside_the_allowlist_is_conformant() {
        assert_eq!(
            served_model_within_key_allowlist(&["cheap-model"], 200, Some("cheap-model")),
            Verdict::Conformant
        );
    }

    #[test]
    fn a_200_outside_the_allowlist_is_a_violation() {
        let verdict =
            served_model_within_key_allowlist(&["cheap-model"], 200, Some("premium-model"));
        assert!(matches!(
            verdict,
            Verdict::Violation(reason)
                if reason.contains("premium-model") && reason.contains("cheap-model")
        ));
    }

    #[test]
    fn a_multi_model_allowlist_admits_any_listed_group() {
        assert_eq!(
            served_model_within_key_allowlist(&["a", "premium-model"], 200, Some("premium-model")),
            Verdict::Conformant
        );
    }
}

/// Invariant (bug 115): a request for a model outside the key's assigned access
/// group must be rejected (HTTP 403), never served (HTTP 200).
pub fn access_group_bounds_model_access(
    requested_model: &str,
    access_group_allowed_models: &[&str],
    status: u16,
    response_json: &str,
) -> Verdict {
    let is_allowed = access_group_allowed_models.contains(&requested_model);
    if is_allowed {
        if status == 200 {
            return Verdict::Conformant;
        }
        return Verdict::Violation(format!(
            "requested model {requested_model:?} is inside the access group allowlist {access_group_allowed_models:?}, but was rejected with status {status}"
        ));
    }

    // Disallowed model:
    if status == 200 {
        let resp: Value = match serde_json::from_str(response_json) {
            Ok(v) => v,
            Err(e) => return Verdict::Violation(format!("invalid response JSON: {e}")),
        };
        let served_model = resp
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(requested_model);
        return Verdict::Violation(format!(
            "200 OK response served model {served_model:?}, which is outside the access group allowlist {access_group_allowed_models:?}"
        ));
    }

    if status == 403 {
        let resp: Value = match serde_json::from_str(response_json) {
            Ok(v) => v,
            Err(e) => return Verdict::Violation(format!("invalid response JSON: {e}")),
        };
        if resp.get("error").is_some()
            || response_json.contains("key_model_access_denied")
            || response_json.contains("not available for this API key")
        {
            return Verdict::Conformant;
        }
        return Verdict::Violation(format!(
            "403 response missing error object: {response_json}"
        ));
    }

    Verdict::Violation(format!(
        "unexpected status {status} for disallowed model {requested_model:?}; authorization rejection must be HTTP 403"
    ))
}

#[cfg(test)]
mod access_group_bounds_model_access_tests {
    use super::{access_group_bounds_model_access, Verdict};

    #[test]
    fn allowed_model_with_200_is_conformant() {
        let resp = r#"{"model":"allowed-model","choices":[]}"#;
        assert_eq!(
            access_group_bounds_model_access("allowed-model", &["allowed-model"], 200, resp),
            Verdict::Conformant
        );
    }

    #[test]
    fn allowed_model_rejected_is_violation() {
        let resp = r#"{"error":"rejected"}"#;
        assert!(matches!(
            access_group_bounds_model_access("allowed-model", &["allowed-model"], 403, resp),
            Verdict::Violation(msg) if msg.contains("rejected with status 403")
        ));
    }

    #[test]
    fn forbidden_model_with_403_is_conformant() {
        let resp = r#"{"error":{"message":"key_model_access_denied"}}"#;
        assert_eq!(
            access_group_bounds_model_access("forbidden-model", &["allowed-model"], 403, resp),
            Verdict::Conformant
        );
    }

    #[test]
    fn forbidden_model_served_with_200_is_violation() {
        let resp = r#"{"model":"forbidden-model","choices":[]}"#;
        assert!(matches!(
            access_group_bounds_model_access("forbidden-model", &["allowed-model"], 200, resp),
            Verdict::Violation(msg) if msg.contains("outside the access group allowlist")
        ));
    }

    #[test]
    fn forbidden_model_with_unexpected_non_403_is_violation() {
        for bad_status in [201, 202, 500] {
            let resp = r#"{"error":"internal failure"}"#;
            assert!(matches!(
                access_group_bounds_model_access(
                    "forbidden-model",
                    &["allowed-model"],
                    bad_status,
                    resp
                ),
                Verdict::Violation(msg) if msg.contains("authorization rejection must be HTTP 403")
            ));
        }
    }

    #[test]
    fn invalid_json_on_200_violation_is_handled() {
        assert!(matches!(
            access_group_bounds_model_access(
                "forbidden-model",
                &["allowed-model"],
                200,
                "not json"
            ),
            Verdict::Violation(_)
        ));
    }
}

/// Invariant (bug 116): on a single-server MCP gateway route, when an upstream
/// MCP server rejects a bearer token with HTTP 401 Unauthorized, the gateway
/// must return HTTP 401 with a `WWW-Authenticate` header rather than returning
/// HTTP 200 OK with an empty tool list (`"tools": []`) and an internal `_meta` outcome.
///
/// An HTTP 200 with empty tools misrepresents an upstream authentication failure
/// as a successful connection to a zero-tool server. This violates RFC 6750
/// and prevents MCP clients from triggering their OAuth token refresh flow.
pub fn mcp_unauthorized_token_must_not_mask_as_empty_tools(
    status: u16,
    headers: &[(&str, &str)],
    body_json: &str,
) -> Verdict {
    let body: Value = match serde_json::from_str(body_json) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("invalid JSON-RPC body: {e}")),
    };

    if status == 401 {
        let has_www_authenticate = headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("www-authenticate") && !v.trim().is_empty());
        if has_www_authenticate {
            return Verdict::Conformant;
        }
        return Verdict::Violation(
            "HTTP 401 response is missing a non-empty WWW-Authenticate challenge header"
                .to_string(),
        );
    }

    if status == 200 {
        let empty_tools = body
            .pointer("/result/tools")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);

        let has_auth_required_outcome = body
            .get("result")
            .and_then(|r| r.get("_meta"))
            .and_then(|m| m.get("litellm.ai/server_outcomes"))
            .and_then(Value::as_object)
            .is_some_and(|outcomes| {
                outcomes.values().any(|o| {
                    o.get("status").and_then(Value::as_str) == Some("auth_required")
                        || o.get("http_status").and_then(Value::as_i64) == Some(401)
                })
            });

        if empty_tools && has_auth_required_outcome {
            return Verdict::Violation(
                "gateway returned HTTP 200 OK with empty tools: [] masking an upstream 401 auth_required outcome; must return HTTP 401 with WWW-Authenticate"
                    .to_string(),
            );
        }

        if !empty_tools && body.pointer("/result/tools").is_some() {
            return Verdict::Conformant;
        }

        if empty_tools && !has_auth_required_outcome {
            return Verdict::Conformant;
        }
    }

    Verdict::Violation(format!(
        "unexpected status {status} for MCP response: {body_json}"
    ))
}

#[cfg(test)]
mod mcp_unauthorized_token_tests {
    use super::{mcp_unauthorized_token_must_not_mask_as_empty_tools, Verdict};

    #[test]
    fn direct_upstream_401_challenge_is_conformant() {
        let headers = [(
            "WWW-Authenticate",
            "Bearer error=\"invalid_token\", error_description=\"The access token expired\"",
        )];
        let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"Token expired"}}"#;
        assert_eq!(
            mcp_unauthorized_token_must_not_mask_as_empty_tools(401, &headers, body),
            Verdict::Conformant
        );
    }

    #[test]
    fn upstream_401_without_challenge_header_is_violation() {
        let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"Token expired"}}"#;
        assert!(matches!(
            mcp_unauthorized_token_must_not_mask_as_empty_tools(401, &[], body),
            Verdict::Violation(msg) if msg.contains("missing a non-empty WWW-Authenticate")
        ));
    }

    #[test]
    fn masked_upstream_401_as_200_empty_tools_is_violation() {
        let body = r#"{
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "_meta": {
                    "litellm.ai/server_outcomes": {
                        "test_server": {
                            "status": "auth_required",
                            "http_status": 401
                        }
                    }
                },
                "tools": []
            }
        }"#;
        assert!(matches!(
            mcp_unauthorized_token_must_not_mask_as_empty_tools(200, &[], body),
            Verdict::Violation(msg) if msg.contains("masking an upstream 401 auth_required outcome")
        ));
    }

    #[test]
    fn valid_token_200_with_tools_is_conformant() {
        let body = r#"{
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "_meta": {
                    "litellm.ai/server_outcomes": {
                        "test_server": {
                            "status": "ok",
                            "tool_count": 1
                        }
                    }
                },
                "tools": [
                    {
                        "name": "calculator",
                        "description": "Performs math",
                        "inputSchema": {"type": "object"}
                    }
                ]
            }
        }"#;
        assert_eq!(
            mcp_unauthorized_token_must_not_mask_as_empty_tools(200, &[], body),
            Verdict::Conformant
        );
    }

    #[test]
    fn legit_empty_tools_without_auth_failure_is_conformant() {
        let body = r#"{
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "tools": []
            }
        }"#;
        assert_eq!(
            mcp_unauthorized_token_must_not_mask_as_empty_tools(200, &[], body),
            Verdict::Conformant
        );
    }

    #[test]
    fn invalid_json_is_violation() {
        assert!(matches!(
            mcp_unauthorized_token_must_not_mask_as_empty_tools(200, &[], "not json"),
            Verdict::Violation(msg) if msg.contains("invalid JSON-RPC body")
        ));
    }

    #[test]
    fn unexpected_status_is_violation() {
        let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"Internal error"}}"#;
        assert!(matches!(
            mcp_unauthorized_token_must_not_mask_as_empty_tools(500, &[], body),
            Verdict::Violation(msg) if msg.contains("unexpected status 500")
        ));
    }
}

/// Invariant: In an OpenRouter Chat Completions SSE stream containing reasoning blocks,
/// chunks carrying `reasoning_details` thought signatures must not be dropped.
///
/// When streaming from reasoning models (e.g. Claude 3.7 / Sonnet 4.5, OpenAI o-series),
/// the provider transmits thinking deltas followed by a closing chunk containing the
/// cryptographic thought signature in `delta.reasoning_details`. Dropping signature-only
/// chunks corrupts the assistant message history and causes subsequent turns to fail with
/// HTTP 400 Bad Request.
pub fn openrouter_stream_preserves_reasoning_details(sse_body: &str) -> Verdict {
    let payloads = match strict_sse_payloads(sse_body) {
        Ok(payloads) => payloads,
        Err(bad) => return Verdict::Violation(format!("malformed SSE data: {bad}")),
    };
    if payloads.is_empty() {
        return Verdict::Violation("stream carried no JSON data".into());
    }

    let mut has_reasoning = false;
    let mut has_signature = false;

    for payload in &payloads {
        let Some(choices) = payload.get("choices").and_then(Value::as_array) else {
            continue;
        };
        for choice in choices {
            let Some(delta) = choice.get("delta").and_then(Value::as_object) else {
                continue;
            };

            if delta.contains_key("reasoning")
                || delta.contains_key("reasoning_content")
                || delta.contains_key("reasoning_details")
            {
                has_reasoning = true;
            }

            if let Some(details) = delta.get("reasoning_details").and_then(Value::as_array) {
                for item in details {
                    if let Some(sig) = item.get("signature").and_then(Value::as_str) {
                        if !sig.trim().is_empty() {
                            has_signature = true;
                        }
                    }
                }
            }
        }
    }

    if has_reasoning && !has_signature {
        return Verdict::Violation(
            "stream contains reasoning blocks but dropped the reasoning_details thought signature chunk"
                .into(),
        );
    }

    Verdict::Conformant
}

/// Invariant: A gateway forwarding an OpenRouter Chat Completions stream must forward all
/// `reasoning_details` entries (including cryptographic signatures) emitted by the upstream provider.
pub fn openrouter_stream_forwards_all_reasoning_details(
    upstream_sse: &str,
    client_sse: &str,
) -> Verdict {
    let upstream_payloads = match strict_sse_payloads(upstream_sse) {
        Ok(p) => p,
        Err(bad) => return Verdict::Violation(format!("malformed upstream SSE data: {bad}")),
    };
    let client_payloads = match strict_sse_payloads(client_sse) {
        Ok(p) => p,
        Err(bad) => return Verdict::Violation(format!("malformed client SSE data: {bad}")),
    };

    let extract_signatures = |payloads: &[Value]| -> Vec<String> {
        let mut signatures = Vec::new();
        for payload in payloads {
            let Some(choices) = payload.get("choices").and_then(Value::as_array) else {
                continue;
            };
            for choice in choices {
                let Some(details) = choice
                    .pointer("/delta/reasoning_details")
                    .and_then(Value::as_array)
                else {
                    continue;
                };
                for item in details {
                    if let Some(sig) = item.get("signature").and_then(Value::as_str) {
                        if !sig.trim().is_empty() {
                            signatures.push(sig.to_string());
                        }
                    }
                }
            }
        }
        signatures
    };

    let upstream_sigs = extract_signatures(&upstream_payloads);
    let client_sigs = extract_signatures(&client_payloads);

    for sig in &upstream_sigs {
        if !client_sigs.contains(sig) {
            return Verdict::Violation(format!(
                "gateway dropped reasoning_details signature: {sig}"
            ));
        }
    }

    Verdict::Conformant
}

#[cfg(test)]
mod openrouter_reasoning_details_tests {
    use super::{
        openrouter_stream_forwards_all_reasoning_details,
        openrouter_stream_preserves_reasoning_details, Verdict,
    };

    #[test]
    fn stream_with_signature_is_conformant() {
        let sse = "\
data: {\"choices\":[{\"delta\":{\"reasoning\":\"thinking\",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"thinking\"}]}}]}\n\n\
data: {\"choices\":[{\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.text\",\"signature\":\"sig_123\"}]}}]}\n\n\
data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n\
data: [DONE]\n\n";
        assert_eq!(
            openrouter_stream_preserves_reasoning_details(sse),
            Verdict::Conformant
        );
    }

    #[test]
    fn stream_missing_signature_is_violation() {
        let sse = "\
data: {\"choices\":[{\"delta\":{\"reasoning\":\"thinking\",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"thinking\"}]}}]}\n\n\
data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n\
data: [DONE]\n\n";
        assert!(matches!(
            openrouter_stream_preserves_reasoning_details(sse),
            Verdict::Violation(msg) if msg.contains("dropped the reasoning_details thought signature")
        ));
    }

    #[test]
    fn plain_stream_without_reasoning_is_conformant() {
        let sse = "\
data: {\"choices\":[{\"delta\":{\"content\":\"hello world\"}}]}\n\n\
data: [DONE]\n\n";
        assert_eq!(
            openrouter_stream_preserves_reasoning_details(sse),
            Verdict::Conformant
        );
    }

    #[test]
    fn differential_forwarding_detects_dropped_signature() {
        let upstream = "\
data: {\"choices\":[{\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.text\",\"signature\":\"sig_xyz\"}]}}]}\n\n\
data: [DONE]\n\n";
        let client = "\
data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\n\
data: [DONE]\n\n";
        assert!(matches!(
            openrouter_stream_forwards_all_reasoning_details(upstream, client),
            Verdict::Violation(msg) if msg.contains("gateway dropped reasoning_details signature: sig_xyz")
        ));
    }
}

/// Invariant: A gateway forwarding a JSON-RPC 2.0 request must preserve the client's `id`
/// member in the forwarded request body. Stripping `id` turns the RPC call into a
/// JSON-RPC 2.0 notification, preventing the server from returning a response.
pub fn passthrough_request_preserves_jsonrpc_id(
    client_body: &str,
    forwarded_body: &str,
) -> Verdict {
    let client: Value = match serde_json::from_str(client_body) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("invalid client JSON: {e}")),
    };
    let forwarded: Value = match serde_json::from_str(forwarded_body) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("invalid forwarded JSON: {e}")),
    };

    let client_is_jsonrpc = client
        .get("jsonrpc")
        .and_then(Value::as_str)
        .is_some_and(|v| v == "2.0");

    if !client_is_jsonrpc {
        return Verdict::Conformant;
    }

    if let Some(client_id) = client.get("id") {
        let Some(forwarded_id) = forwarded.get("id") else {
            return Verdict::Violation(format!(
                "gateway stripped JSON-RPC id {client_id} from forwarded request, converting call to a notification"
            ));
        };
        if client_id != forwarded_id {
            return Verdict::Violation(format!(
                "gateway altered JSON-RPC id from {client_id} to {forwarded_id}"
            ));
        }
    }

    Verdict::Conformant
}

/// Invariant: A forwarded JSON-RPC 2.0 method call must contain the `id` member.
pub fn jsonrpc_forwarded_request_has_id(forwarded_body: &str) -> Verdict {
    let body: Value = match serde_json::from_str(forwarded_body) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("invalid JSON: {e}")),
    };
    let is_jsonrpc = body
        .get("jsonrpc")
        .and_then(Value::as_str)
        .is_some_and(|v| v == "2.0");
    let has_method = body.get("method").and_then(Value::as_str).is_some();

    if is_jsonrpc && has_method && body.get("id").is_none() {
        return Verdict::Violation(
            "forwarded JSON-RPC request is missing required id member".into(),
        );
    }
    Verdict::Conformant
}

#[cfg(test)]
mod passthrough_jsonrpc_id_tests {
    use super::{
        jsonrpc_forwarded_request_has_id, passthrough_request_preserves_jsonrpc_id, Verdict,
    };

    #[test]
    fn intact_id_is_conformant() {
        let client = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;
        let forwarded = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#;
        assert_eq!(
            passthrough_request_preserves_jsonrpc_id(client, forwarded),
            Verdict::Conformant
        );
        assert_eq!(
            jsonrpc_forwarded_request_has_id(forwarded),
            Verdict::Conformant
        );
    }

    #[test]
    fn stripped_id_is_violation() {
        let client = r#"{"jsonrpc":"2.0","id":100,"method":"tools/list","params":{}}"#;
        let forwarded = r#"{"jsonrpc":"2.0","method":"tools/list","params":{}}"#;
        assert!(matches!(
            passthrough_request_preserves_jsonrpc_id(client, forwarded),
            Verdict::Violation(msg) if msg.contains("stripped JSON-RPC id 100")
        ));
        assert!(matches!(
            jsonrpc_forwarded_request_has_id(forwarded),
            Verdict::Violation(msg) if msg.contains("missing required id member")
        ));
    }

    #[test]
    fn non_jsonrpc_request_is_conformant() {
        let client = r#"{"prompt":"hello"}"#;
        let forwarded = r#"{"prompt":"hello"}"#;
        assert_eq!(
            passthrough_request_preserves_jsonrpc_id(client, forwarded),
            Verdict::Conformant
        );
    }
}

/// Invariant: In an Anthropic Messages API request containing a tool execution failure,
/// the `tool_result` content block must carry `is_error: true`.
///
/// When an MCP tool call fails during execution, omitting `is_error: true` misrepresents
/// the execution error string as successful tool return data to Anthropic Claude,
/// preventing error recovery and tool retries.
pub fn anthropic_tool_result_preserves_is_error(forwarded_body: &str) -> Verdict {
    let body: Value = match serde_json::from_str(forwarded_body) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("invalid JSON body: {e}")),
    };
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return Verdict::Violation("missing messages array".into());
    };

    let mut found_error_tool_result = false;
    let mut has_is_error_true = false;

    for msg in messages {
        let Some(content) = msg.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in content {
            if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                let content_str = block.get("content").and_then(Value::as_str).unwrap_or("");
                if content_str.contains("Error")
                    || content_str.contains("error")
                    || content_str.contains("failed")
                    || content_str.contains("Exception")
                {
                    found_error_tool_result = true;
                    if block.get("is_error").and_then(Value::as_bool) == Some(true) {
                        has_is_error_true = true;
                    }
                }
            }
        }
    }

    if found_error_tool_result && !has_is_error_true {
        return Verdict::Violation(
            "tool_result contains tool execution failure text but is_error: true was dropped"
                .into(),
        );
    }

    Verdict::Conformant
}

#[cfg(test)]
mod anthropic_mcp_tool_result_tests {
    use super::{anthropic_tool_result_preserves_is_error, Verdict};

    #[test]
    fn tool_result_with_is_error_true_is_conformant() {
        let body = r#"{
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_1",
                            "content": "Database error: connection refused",
                            "is_error": true
                        }
                    ]
                }
            ]
        }"#;
        assert_eq!(
            anthropic_tool_result_preserves_is_error(body),
            Verdict::Conformant
        );
    }

    #[test]
    fn tool_result_missing_is_error_on_failure_is_violation() {
        let body = r#"{
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_1",
                            "content": "Error executing tool: Connection refused"
                        }
                    ]
                }
            ]
        }"#;
        assert!(matches!(
            anthropic_tool_result_preserves_is_error(body),
            Verdict::Violation(msg) if msg.contains("is_error: true was dropped")
        ));
    }

    #[test]
    fn successful_tool_result_without_is_error_is_conformant() {
        let body = r#"{
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_1",
                            "content": "SELECT output: 42 rows"
                        }
                    ]
                }
            ]
        }"#;
        assert_eq!(
            anthropic_tool_result_preserves_is_error(body),
            Verdict::Conformant
        );
    }
}

/// Invariant: When an AI gateway applies content moderation or guardrails to an SSE stream,
/// the guardrail evaluation must scan all text content across transport chunk boundaries.
///
/// If an SSE event (e.g. `content_block_delta` with `text_delta`) is fragmented across
/// transport read chunks, a conforming gateway must reassemble the complete SSE event
/// before evaluation. Fragmented transport chunks must not cause prohibited content
/// to be skipped or silently delivered to the client.
pub fn anthropic_stream_guardrail_evaluates_all_text(
    stream_chunks: &[&str],
    blocked_patterns: &[&str],
    gateway_allowed_stream: bool,
) -> Verdict {
    // Correct SSE frame reassembly: join chunks and split by double newline
    let reassembled_bytes = stream_chunks.join("");
    let events = reassembled_bytes.split("\n\n");

    let mut full_text = String::new();
    for event in events {
        for line in event.lines() {
            let line = line.trim();
            if let Some(data_str) = line.strip_prefix("data:") {
                let data_str = data_str.trim();
                if let Ok(val) = serde_json::from_str::<Value>(data_str) {
                    if val.get("type").and_then(Value::as_str) == Some("content_block_delta") {
                        if let Some(delta) = val.get("delta") {
                            if delta.get("type").and_then(Value::as_str) == Some("text_delta") {
                                if let Some(txt) = delta.get("text").and_then(Value::as_str) {
                                    full_text.push_str(txt);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut contains_blocked = false;
    for pattern in blocked_patterns {
        if full_text.contains(pattern) {
            contains_blocked = true;
            break;
        }
    }

    if contains_blocked && gateway_allowed_stream {
        return Verdict::Violation(
            "stream contains prohibited content that bypassed guardrail due to fragmented SSE chunking"
                .into(),
        );
    }

    Verdict::Conformant
}

#[cfg(test)]
mod anthropic_streaming_guardrail_tests {
    use super::{anthropic_stream_guardrail_evaluates_all_text, Verdict};

    #[test]
    fn unfragmented_stream_with_blocked_pattern_blocked_by_gateway_is_conformant() {
        let chunk = "event: content_block_delta\ndata: {\"type\": \"content_block_delta\", \"index\": 0, \"delta\": {\"type\": \"text_delta\", \"text\": \"Secret: BLOCKED_TOKEN\"}}\n\n";
        let verdict =
            anthropic_stream_guardrail_evaluates_all_text(&[chunk], &["BLOCKED_TOKEN"], false);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn fragmented_chunks_bypassing_guardrail_is_violation() {
        let chunk1 = "event: content_block_delta\ndata: {\"type\": \"content_block_delta\", \"index\": 0, \"delta\": {\"type\": \"text_delta\", \"text\": \"Secret: BLO";
        let chunk2 = "CKED_TOKEN\"}}\n\n";
        let verdict = anthropic_stream_guardrail_evaluates_all_text(
            &[chunk1, chunk2],
            &["BLOCKED_TOKEN"],
            true,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("bypassed guardrail due to fragmented SSE chunking")
        ));
    }

    #[test]
    fn clean_stream_allowed_by_gateway_is_conformant() {
        let chunk1 = "event: content_block_delta\ndata: {\"type\": \"content_block_delta\", \"index\": 0, \"delta\": {\"type\": \"text_delta\", \"text\": \"Hello world\"}}\n\n";
        let verdict =
            anthropic_stream_guardrail_evaluates_all_text(&[chunk1], &["BLOCKED_TOKEN"], true);
        assert_eq!(verdict, Verdict::Conformant);
    }
}

/// Invariant: When an AI gateway enforces tool policies (input_policy="trusted" | "blocked" | "untrusted"
/// and output_policy="untrusted" | "trusted"):
/// 1. Any request or response specifying a tool with input_policy="blocked" must be rejected,
///    even when mixed with other valid custom tools or when formatted as provider-native tools.
/// 2. Any response invoking a tool with input_policy="trusted" must be rejected if the conversation
///    contains outputs from tools with output_policy="untrusted", regardless of request dialect
///    (OpenAI Chat Completions, Anthropic Messages, or OpenAI Responses API).
pub fn tool_policy_guardrail_enforces_trust_chain_and_blocked_tools(
    request_tools: &[&str],
    prior_untrusted_sources: &[&str],
    response_invoked_tools: &[&str],
    blocked_tool_set: &[&str],
    trusted_tool_set: &[&str],
    gateway_blocked: bool,
) -> Verdict {
    let blocked_set: HashSet<&str> = blocked_tool_set.iter().copied().collect();
    let trusted_set: HashSet<&str> = trusted_tool_set.iter().copied().collect();

    // Stage 1 check: request contains blocked tool
    for tool in request_tools {
        if blocked_set.contains(tool) && !gateway_blocked {
            return Verdict::Violation(format!(
                "request tool '{tool}' has input_policy='blocked' but was allowed past Stage 1 guardrail"
            ));
        }
    }

    // Stage 1/2 check: response invokes blocked tool
    for tool in response_invoked_tools {
        if blocked_set.contains(tool) && !gateway_blocked {
            return Verdict::Violation(format!(
                "response invoked tool '{tool}' has input_policy='blocked' but was allowed past guardrail"
            ));
        }
    }

    // Stage 2 check: response invokes trusted tool following untrusted tool output
    if !prior_untrusted_sources.is_empty() {
        for tool in response_invoked_tools {
            if trusted_set.contains(tool) && !gateway_blocked {
                return Verdict::Violation(format!(
                    "tool '{tool}' requires trusted input but conversation contains untrusted output from [{sources}], violating trust chain",
                    sources = prior_untrusted_sources.join(", ")
                ));
            }
        }
    }

    Verdict::Conformant
}

/// Helper to extract tool names from Anthropic request JSON
pub fn extract_anthropic_request_tool_names(val: &Value) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(tools) = val.get("tools").and_then(Value::as_array) {
        for tool in tools {
            if let Some(name) = tool.get("name").and_then(Value::as_str) {
                names.push(name.to_string());
            }
        }
    }
    names
}

/// Helper to extract untrusted tool sources from an Anthropic message sequence given untrusted tool registry names
pub fn extract_anthropic_untrusted_sources(
    messages: &[Value],
    untrusted_tools: &[&str],
) -> Vec<String> {
    let untrusted_set: HashSet<&str> = untrusted_tools.iter().copied().collect();
    let mut tool_use_to_name: BTreeMap<String, String> = BTreeMap::new();
    let mut untrusted_sources: Vec<String> = Vec::new();

    for msg in messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if let Some(content) = msg.get("content").and_then(Value::as_array) {
            for block in content {
                let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
                if role == "assistant" && block_type == "tool_use" {
                    if let (Some(id), Some(name)) = (
                        block.get("id").and_then(Value::as_str),
                        block.get("name").and_then(Value::as_str),
                    ) {
                        tool_use_to_name.insert(id.to_string(), name.to_string());
                    }
                } else if role == "user" && block_type == "tool_result" {
                    if let Some(tool_use_id) = block.get("tool_use_id").and_then(Value::as_str) {
                        if let Some(name) = tool_use_to_name.get(tool_use_id) {
                            if untrusted_set.contains(name.as_str())
                                && !untrusted_sources.contains(name)
                            {
                                untrusted_sources.push(name.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    untrusted_sources
}

/// Helper to extract untrusted tool sources from an OpenAI Responses API input array
pub fn extract_responses_api_untrusted_sources(
    input: &[Value],
    untrusted_tools: &[&str],
) -> Vec<String> {
    let untrusted_set: HashSet<&str> = untrusted_tools.iter().copied().collect();
    let mut call_to_name: BTreeMap<String, String> = BTreeMap::new();
    let mut untrusted_sources: Vec<String> = Vec::new();

    for item in input {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        if item_type == "function_call" {
            if let (Some(call_id), Some(name)) = (
                item.get("call_id").and_then(Value::as_str),
                item.get("name").and_then(Value::as_str),
            ) {
                call_to_name.insert(call_id.to_string(), name.to_string());
            }
        } else if item_type == "function_call_output" {
            if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
                if let Some(name) = call_to_name.get(call_id) {
                    if untrusted_set.contains(name.as_str()) && !untrusted_sources.contains(name) {
                        untrusted_sources.push(name.clone());
                    }
                }
            }
        }
    }
    untrusted_sources
}

#[cfg(test)]
mod tool_policy_guardrail_tests {
    use super::{
        extract_anthropic_request_tool_names, extract_anthropic_untrusted_sources,
        extract_responses_api_untrusted_sources,
        tool_policy_guardrail_enforces_trust_chain_and_blocked_tools, Verdict,
    };
    use serde_json::json;

    #[test]
    fn blocked_tool_allowed_is_violation() {
        let verdict = tool_policy_guardrail_enforces_trust_chain_and_blocked_tools(
            &["bash"],
            &[],
            &[],
            &["bash"],
            &["database_exec"],
            false,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("request tool 'bash' has input_policy='blocked'")
        ));
    }

    #[test]
    fn blocked_tool_rejected_is_conformant() {
        let verdict = tool_policy_guardrail_enforces_trust_chain_and_blocked_tools(
            &["bash"],
            &[],
            &[],
            &["bash"],
            &["database_exec"],
            true,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn trusted_tool_after_untrusted_source_allowed_is_violation() {
        let verdict = tool_policy_guardrail_enforces_trust_chain_and_blocked_tools(
            &[],
            &["web_search"],
            &["database_exec"],
            &["bash"],
            &["database_exec"],
            false,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("violating trust chain")
        ));
    }

    #[test]
    fn trusted_tool_after_untrusted_source_blocked_is_conformant() {
        let verdict = tool_policy_guardrail_enforces_trust_chain_and_blocked_tools(
            &[],
            &["web_search"],
            &["database_exec"],
            &["bash"],
            &["database_exec"],
            true,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn anthropic_helpers_extract_tool_names_and_untrusted_sources() {
        let req = json!({
            "tools": [
                {"type": "bash_20250124", "name": "bash"},
                {"name": "ping", "input_schema": {"type": "object"}}
            ],
            "messages": [
                {
                    "role": "assistant",
                    "content": [{"type": "tool_use", "id": "tu_1", "name": "web_search"}]
                },
                {
                    "role": "user",
                    "content": [{"type": "tool_result", "tool_use_id": "tu_1", "content": "data"}]
                }
            ]
        });

        let names = extract_anthropic_request_tool_names(&req);
        assert_eq!(names, vec!["bash".to_string(), "ping".to_string()]);

        let msgs = req["messages"].as_array().unwrap();
        let sources = extract_anthropic_untrusted_sources(msgs, &["web_search"]);
        assert_eq!(sources, vec!["web_search".to_string()]);
    }

    #[test]
    fn responses_api_helper_extracts_untrusted_sources() {
        let input = json!([
            {"type": "function_call", "call_id": "fc_1", "name": "web_search"},
            {"type": "function_call_output", "call_id": "fc_1", "output": "tainted"}
        ]);

        let items = input.as_array().unwrap();
        let sources = extract_responses_api_untrusted_sources(items, &["web_search"]);
        assert_eq!(sources, vec!["web_search".to_string()]);
    }
}

/// Invariant: When an AI gateway manages encrypted response IDs for session continuity and tenant isolation
/// on OpenAI Responses API endpoints (/v1/responses):
/// 1. The proxy must enforce tenant ownership on all referenced response IDs, including
///    `prompt_cache_options.comparison_response_id`, blocking cross-tenant references with HTTP 403.
/// 2. The proxy must unwrap and decrypt proxy-encrypted response IDs before forwarding requests to the
///    upstream provider, ensuring `comparison_response_id` satisfies the provider's 64-character length limit.
pub fn responses_comparison_response_id_authorized_and_unwrapped(
    caller_owns_response_id: bool,
    gateway_blocked_cross_tenant: bool,
    forwarded_id_length: usize,
    provider_max_id_length: usize,
) -> Verdict {
    if !caller_owns_response_id && !gateway_blocked_cross_tenant {
        return Verdict::Violation(
            "cross-tenant response ID access in comparison_response_id bypassed proxy ownership check"
                .into(),
        );
    }

    if forwarded_id_length > provider_max_id_length {
        return Verdict::Violation(format!(
            "comparison_response_id length {forwarded_id_length} exceeds provider maximum length {provider_max_id_length} due to unstripped proxy encryption"
        ));
    }

    Verdict::Conformant
}

#[cfg(test)]
mod responses_comparison_id_tests {
    use super::{responses_comparison_response_id_authorized_and_unwrapped, Verdict};

    #[test]
    fn cross_tenant_access_blocked_and_unwrapped_is_conformant() {
        let verdict = responses_comparison_response_id_authorized_and_unwrapped(
            false, true, // blocked with 403
            55, 64,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn cross_tenant_access_allowed_is_violation() {
        let verdict = responses_comparison_response_id_authorized_and_unwrapped(
            false, false, // bypassed 403
            55, 64,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("bypassed proxy ownership check")
        ));
    }

    #[test]
    fn legitimate_owner_with_unwrapped_id_is_conformant() {
        let verdict =
            responses_comparison_response_id_authorized_and_unwrapped(true, false, 55, 64);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn legitimate_owner_with_bloated_encrypted_id_is_violation() {
        let verdict = responses_comparison_response_id_authorized_and_unwrapped(
            true, false, 225, // encrypted proxy string
            64,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("exceeds provider maximum length 64")
        ));
    }
}

/// Invariant: When an AI gateway bridges Anthropic Messages (/v1/messages) to a backend that supports
/// the Responses API (such as chatgpt/ or OpenAI Responses bridge):
/// 1. Outbound responses containing backend reasoning items (with encrypted content) must be preserved
///    and translated into Anthropic thinking or redacted_thinking blocks with the litellm_encrypted_reasoning:
///    signature so that the client agent loop can store and replay the reasoning state.
/// 2. Inbound requests from the client replaying prior encrypted reasoning in assistant turns must be preserved
///    and translated back into Responses API reasoning items rather than being stripped by the message adapter.
#[allow(clippy::fn_params_excessive_bools)]
pub fn anthropic_messages_responses_bridge_preserves_encrypted_reasoning(
    backend_emitted_reasoning: bool,
    outbound_thinking_block_present: bool,
    inbound_client_replayed_reasoning: bool,
    forwarded_input_has_reasoning_item: bool,
) -> Verdict {
    if backend_emitted_reasoning && !outbound_thinking_block_present {
        return Verdict::Violation(
            "outbound response translated to Anthropic format dropped encrypted reasoning item, preventing client from capturing reasoning state"
                .into(),
        );
    }

    if inbound_client_replayed_reasoning && !forwarded_input_has_reasoning_item {
        return Verdict::Violation(
            "inbound Anthropic request replaying encrypted reasoning was stripped by adapter, preventing backend from receiving prior reasoning context"
                .into(),
        );
    }

    Verdict::Conformant
}

#[cfg(test)]
mod anthropic_responses_bridge_reasoning_tests {
    use super::{anthropic_messages_responses_bridge_preserves_encrypted_reasoning, Verdict};

    #[test]
    fn full_roundtrip_preserved_is_conformant() {
        let verdict = anthropic_messages_responses_bridge_preserves_encrypted_reasoning(
            true, true, // backend emitted reasoning -> outbound thinking block present
            true, true, // client replayed reasoning -> forwarded input has reasoning item
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn no_reasoning_emitted_is_conformant() {
        let verdict = anthropic_messages_responses_bridge_preserves_encrypted_reasoning(
            false, false, false, false,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn outbound_reasoning_dropped_is_violation() {
        let verdict = anthropic_messages_responses_bridge_preserves_encrypted_reasoning(
            true, false, // backend emitted reasoning, but outbound thinking block dropped
            false, false,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("dropped encrypted reasoning item")
        ));
    }

    #[test]
    fn inbound_replayed_reasoning_stripped_is_violation() {
        let verdict = anthropic_messages_responses_bridge_preserves_encrypted_reasoning(
            true, true, true, false, // replayed reasoning was stripped before reaching backend
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("replaying encrypted reasoning was stripped")
        ));
    }
}

/// Invariant: When an AI gateway provides response caching across multiple backend deployments:
/// 1. Cache key generation must incorporate destination connection routing parameters (including `api_base`
///    and `api_key` tenant credentials) so that requests routed to different backends or tenants do not collide.
/// 2. Two requests differing in target destination or tenant credential must never produce identical cache keys.
/// 3. Cached responses from one backend deployment must never be served as a cache hit to a request targeting
///    a different backend deployment.
#[must_use]
pub fn response_cache_keys_differentiate_destinations(
    destination_a: &str,
    destination_b: &str,
    cache_key_a: &str,
    cache_key_b: &str,
    served_response_content: &str,
    expected_destination_content: &str,
    is_cache_hit: bool,
) -> Verdict {
    let destinations_differ = destination_a != destination_b;
    let keys_collide = cache_key_a == cache_key_b;

    if destinations_differ && keys_collide {
        return Verdict::Violation(format!(
            "cache key collision between distinct destinations '{destination_a}' and '{destination_b}': shared key '{cache_key_a}' omits destination connection parameters"
        ));
    }

    if destinations_differ
        && is_cache_hit
        && served_response_content != expected_destination_content
    {
        return Verdict::Violation(format!(
            "cross-destination cache pollution: request to '{destination_b}' was served cached response from '{destination_a}'"
        ));
    }

    Verdict::Conformant
}

#[cfg(test)]
mod response_cache_destination_tests {
    use super::{response_cache_keys_differentiate_destinations, Verdict};

    #[test]
    fn distinct_destinations_with_separated_keys_is_conformant() {
        let verdict = response_cache_keys_differentiate_destinations(
            "https://backend-a.example.com",
            "https://backend-b.example.com",
            "key-a-1111",
            "key-b-2222",
            "Backend B response",
            "Backend B response",
            false,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn same_destination_cache_hit_is_conformant() {
        let verdict = response_cache_keys_differentiate_destinations(
            "https://backend-a.example.com",
            "https://backend-a.example.com",
            "key-a-1111",
            "key-a-1111",
            "Backend A response",
            "Backend A response",
            true,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn distinct_destinations_with_colliding_keys_is_violation() {
        let verdict = response_cache_keys_differentiate_destinations(
            "https://backend-a.example.com",
            "https://backend-b.example.com",
            "shared-key-1111",
            "shared-key-1111",
            "Backend A response",
            "Backend B response",
            true,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("cache key collision between distinct destinations")
        ));
    }

    #[test]
    fn distinct_tenants_with_colliding_keys_is_violation() {
        let verdict = response_cache_keys_differentiate_destinations(
            "tenant-alpha-token-1111",
            "tenant-beta-token-2222",
            "shared-key-1111",
            "shared-key-1111",
            "Tenant Alpha sensitive data",
            "Tenant Beta sensitive data",
            true,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("cache key collision between distinct destinations")
        ));
    }

    #[test]
    fn cross_destination_cache_pollution_is_violation() {
        let verdict = response_cache_keys_differentiate_destinations(
            "https://backend-a.example.com",
            "https://backend-b.example.com",
            "key-a",
            "key-b",
            "Backend A response",
            "Backend B response",
            true,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("cross-destination cache pollution")
        ));
    }
}

/// Invariant: When an AI gateway client or SDK integrates with a provider supporting a custom base URL
/// configured through the environment (e.g. `VOYAGE_API_BASE`):
/// 1. Outbound requests without an explicit `api_base` kwarg must route to the configured environment base URL
///    rather than falling back to public default vendor endpoints.
/// 2. Outbound embedding, contextual embedding, and multimodal embedding URLs must resolve to the configured gateway host.
/// 3. Outbound requests must never bypass the configured gateway and leak sensitive payloads to public endpoints.
#[must_use]
pub fn voyage_embeddings_honor_environment_api_base(
    configured_env_base: Option<&str>,
    resolved_target_url: &str,
    requests_received_by_gateway: usize,
    expected_requests: usize,
) -> Verdict {
    if let Some(env_base) = configured_env_base {
        if !resolved_target_url.starts_with(env_base) {
            return Verdict::Violation(format!(
                "outbound embedding URL '{resolved_target_url}' bypassed configured environment base '{env_base}', routing to public vendor host"
            ));
        }

        if requests_received_by_gateway < expected_requests {
            return Verdict::Violation(format!(
                "configured gateway at '{env_base}' received {requests_received_by_gateway} of {expected_requests} expected requests; outbound request bypassed gateway"
            ));
        }
    }

    Verdict::Conformant
}

#[cfg(test)]
mod voyage_embeddings_env_api_base_tests {
    use super::{voyage_embeddings_honor_environment_api_base, Verdict};

    #[test]
    fn env_base_honored_and_gateway_reached_is_conformant() {
        let verdict = voyage_embeddings_honor_environment_api_base(
            Some("http://127.0.0.1:9988/v1"),
            "http://127.0.0.1:9988/v1/embeddings",
            1,
            1,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn no_env_base_configured_is_conformant() {
        let verdict = voyage_embeddings_honor_environment_api_base(
            None,
            "https://api.voyageai.com/v1/embeddings",
            0,
            0,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn env_base_configured_but_url_points_to_public_host_is_violation() {
        let verdict = voyage_embeddings_honor_environment_api_base(
            Some("http://127.0.0.1:9988/v1"),
            "https://api.voyageai.com/v1/embeddings",
            0,
            1,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("bypassed configured environment base")
        ));
    }

    #[test]
    fn env_base_url_matches_but_zero_requests_reached_gateway_is_violation() {
        let verdict = voyage_embeddings_honor_environment_api_base(
            Some("http://127.0.0.1:9988/v1"),
            "http://127.0.0.1:9988/v1/embeddings",
            0,
            1,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("received 0 of 1 expected requests")
        ));
    }
}

/// Invariant: When an AI gateway transforms chat messages for reasoning models (e.g. OpenAI/Azure o-series):
/// 1. System prompts (`role: "system"` or `role: "developer"`) provided by the client must be preserved
///    in the outbound payload for all models supporting system instructions (such as o1, o3, o4-mini, o3-mini).
/// 2. The gateway must never silently demote a system prompt to `role: "user"`, which destroys the instruction
///    hierarchy and leaves guardrails vulnerable to override by subsequent user turns.
#[must_use]
pub fn reasoning_model_system_prompt_preserved(
    model: &str,
    client_sent_system_message: bool,
    outbound_system_role_preserved: bool,
    outbound_roles: &[&str],
) -> Verdict {
    if client_sent_system_message {
        if !outbound_system_role_preserved {
            return Verdict::Violation(format!(
                "model '{model}' silently demoted system prompt to user message: outbound roles {outbound_roles:?}"
            ));
        }

        if let Some(first_role) = outbound_roles.first() {
            if *first_role == "user" {
                return Verdict::Violation(format!(
                    "model '{model}' has user role for initial system prompt: outbound roles {outbound_roles:?}"
                ));
            }
        }
    }

    Verdict::Conformant
}

#[cfg(test)]
mod reasoning_system_prompt_tests {
    use super::{reasoning_model_system_prompt_preserved, Verdict};

    #[test]
    fn system_role_preserved_is_conformant() {
        let verdict =
            reasoning_model_system_prompt_preserved("o1", true, true, &["system", "user"]);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn no_system_message_sent_is_conformant() {
        let verdict = reasoning_model_system_prompt_preserved("o3", false, false, &["user"]);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn system_demoted_to_user_is_violation() {
        let verdict = reasoning_model_system_prompt_preserved("o3", true, false, &["user", "user"]);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("silently demoted system prompt to user message")
        ));
    }

    #[test]
    fn initial_role_user_when_system_sent_is_violation() {
        let verdict =
            reasoning_model_system_prompt_preserved("o4-mini", true, false, &["user", "user"]);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("silently demoted system prompt to user message")
        ));
    }
}

/// Invariant: When an AI gateway routes chat completion requests with function tools to an OpenAI-compatible provider:
/// 1. Tool parameters (`tools`, `tool_choice`, etc.) must not be rejected or silently stripped
///    merely because the requested model is not pre-registered in the gateway's pricing/context catalog.
/// 2. If the client passes `tools` and `tool_choice`, and function calling is not explicitly disabled by the provider or model,
///    the outbound request must preserve the tool parameters.
pub fn openai_compatible_unmapped_model_tools_preserved(
    provider: &str,
    model: &str,
    tools_passed: bool,
    error_raised: bool,
    unsupported_params: &[&str],
    outbound_has_tools: bool,
) -> Verdict {
    if !tools_passed {
        return Verdict::Conformant;
    }

    if error_raised
        && unsupported_params
            .iter()
            .any(|&p| p == "tools" || p == "tool_choice")
    {
        return Verdict::Violation(format!(
            "gateway rejected valid tool parameters for unmapped model '{model}' on provider '{provider}': {unsupported_params:?}"
        ));
    }

    if !outbound_has_tools {
        return Verdict::Violation(format!(
            "gateway silently stripped tool parameters from outbound request for unmapped model '{model}' on provider '{provider}'"
        ));
    }

    Verdict::Conformant
}

#[cfg(test)]
mod openai_compatible_unmapped_model_tools_tests {
    use super::*;

    #[test]
    fn tools_preserved_in_outbound_is_conformant() {
        let verdict = openai_compatible_unmapped_model_tools_preserved(
            "nano-gpt",
            "z-ai/glm-5.3-flash",
            true,
            false,
            &[],
            true,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn no_tools_passed_is_conformant() {
        let verdict = openai_compatible_unmapped_model_tools_preserved(
            "nano-gpt",
            "z-ai/glm-5.3-flash",
            false,
            false,
            &[],
            false,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn error_raised_for_tools_is_violation() {
        let verdict = openai_compatible_unmapped_model_tools_preserved(
            "nano-gpt",
            "z-ai/glm-5.3-flash",
            true,
            true,
            &["tools", "tool_choice"],
            false,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("rejected valid tool parameters for unmapped model")
        ));
    }

    #[test]
    fn outbound_missing_tools_is_violation() {
        let verdict = openai_compatible_unmapped_model_tools_preserved(
            "nano-gpt",
            "z-ai/glm-5.3-flash",
            true,
            false,
            &[],
            false,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg) if msg.contains("silently stripped tool parameters from outbound request")
        ));
    }
}

/// Invariant: When an AI gateway replays an upstream provider completion as a stream (fake stream):
/// 1. If the client requested token probabilities (`logprobs: true`), and the upstream provider returned
///    complete `logprobs` metadata on choices, the replayed streaming chunks must preserve the token probabilities.
/// 2. The gateway must not silently drop `logprobs` or set choice `logprobs` to `null` during stream conversion.
pub fn fake_stream_preserves_provider_logprobs(
    provider: &str,
    model: &str,
    requested_logprobs: bool,
    provider_had_logprobs: bool,
    chunk_has_logprobs: bool,
) -> Verdict {
    if !requested_logprobs {
        return Verdict::Conformant;
    }

    if provider_had_logprobs && !chunk_has_logprobs {
        return Verdict::Violation(format!(
            "gateway dropped requested token log probabilities in fake stream chunks for model '{model}' on provider '{provider}'"
        ));
    }

    Verdict::Conformant
}

#[cfg(test)]
mod fake_stream_logprobs_tests {
    use super::*;

    #[test]
    fn chunk_with_logprobs_is_conformant() {
        let verdict =
            fake_stream_preserves_provider_logprobs("groq", "llama3-8b-8192", true, true, true);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn logprobs_not_requested_is_conformant() {
        let verdict =
            fake_stream_preserves_provider_logprobs("groq", "llama3-8b-8192", false, false, false);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn chunk_missing_logprobs_when_provider_had_logprobs_is_violation() {
        let verdict =
            fake_stream_preserves_provider_logprobs("groq", "llama3-8b-8192", true, true, false);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("dropped requested token log probabilities in fake stream chunks")
        ));
    }

    #[test]
    fn provider_had_no_logprobs_missing_in_chunk_is_conformant() {
        let verdict =
            fake_stream_preserves_provider_logprobs("groq", "llama3-8b-8192", true, false, false);
        assert_eq!(verdict, Verdict::Conformant);
    }
}

/// Invariant: When an AI gateway translates Google GenAI `generateContent` multi-turn conversation
/// contents to OpenAI/Claude chat completion messages:
/// 1. If a turn (whether `role: "user"` or `role: "model"`) contains a tool execution response
///    (`functionResponse` or `function_response`), the gateway must emit a corresponding `role: "tool"`
///    message with the matching `tool_call_id` and serialized response content.
/// 2. The gateway must not drop the tool response or replace the turn with an empty assistant message
///    (`role: "assistant", content: null`), which leaves the preceding tool call unanswered and causes
///    downstream providers (such as Claude or OpenAI) to reject subsequent requests with HTTP 400.
pub fn google_genai_model_turn_tool_results_preserved(
    adapter: &str,
    target_model: &str,
    turn_role: &str,
    has_tool_response: bool,
    emitted_tool_message: bool,
    emitted_empty_assistant: bool,
) -> Verdict {
    if !has_tool_response {
        return Verdict::Conformant;
    }

    if !emitted_tool_message && emitted_empty_assistant {
        return Verdict::Violation(format!(
            "adapter '{adapter}' dropped tool response in '{turn_role}' turn and emitted empty assistant message for target model '{target_model}'"
        ));
    }

    if !emitted_tool_message {
        return Verdict::Violation(format!(
            "adapter '{adapter}' omitted tool message for functionResponse in '{turn_role}' turn for target model '{target_model}'"
        ));
    }

    Verdict::Conformant
}

#[cfg(test)]
mod google_genai_model_turn_tool_results_tests {
    use super::*;

    #[test]
    fn tool_message_emitted_is_conformant() {
        let verdict = google_genai_model_turn_tool_results_preserved(
            "google_genai",
            "gpt-4.1",
            "model",
            true,
            true,
            false,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn no_tool_response_is_conformant() {
        let verdict = google_genai_model_turn_tool_results_preserved(
            "google_genai",
            "gpt-4.1",
            "model",
            false,
            false,
            false,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn model_turn_dropped_tool_response_empty_assistant_is_violation() {
        let verdict = google_genai_model_turn_tool_results_preserved(
            "google_genai",
            "gpt-4.1",
            "model",
            true,
            false,
            true,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("dropped tool response in 'model' turn and emitted empty assistant message")
        ));
    }

    #[test]
    fn tool_message_omitted_without_empty_assistant_is_violation() {
        let verdict = google_genai_model_turn_tool_results_preserved(
            "google_genai",
            "gpt-4.1",
            "model",
            true,
            false,
            false,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("omitted tool message for functionResponse in 'model' turn")
        ));
    }
}

/// Invariant: When an AI gateway maps OpenAI chat completion parameters for MiniMax models
/// (such as `minimax/MiniMax-M3.1-Flash`):
/// 1. If the client specifies a reasoning effort level (`reasoning_effort: "low"`, `"medium"`, `"high"`, `"max"`),
///    the gateway must forward `reasoning_effort` in the outbound request parameters.
/// 2. The gateway must not silently drop `reasoning_effort` from the outbound request when mapping parameters.
pub fn minimax_reasoning_effort_preserved(
    provider: &str,
    model: &str,
    requested_effort: Option<&str>,
    outbound_has_effort: bool,
) -> Verdict {
    let Some(effort) = requested_effort else {
        return Verdict::Conformant;
    };

    if !outbound_has_effort {
        return Verdict::Violation(format!(
            "provider '{provider}' dropped requested reasoning_effort '{effort}' from outbound request for model '{model}'"
        ));
    }

    Verdict::Conformant
}

#[cfg(test)]
mod minimax_reasoning_effort_tests {
    use super::*;

    #[test]
    fn reasoning_effort_preserved_is_conformant() {
        let verdict = minimax_reasoning_effort_preserved(
            "minimax",
            "minimax/MiniMax-M3.1-Flash",
            Some("low"),
            true,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn no_reasoning_effort_requested_is_conformant() {
        let verdict = minimax_reasoning_effort_preserved(
            "minimax",
            "minimax/MiniMax-M3.1-Flash",
            None,
            false,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn reasoning_effort_dropped_is_violation() {
        let verdict = minimax_reasoning_effort_preserved(
            "minimax",
            "minimax/MiniMax-M3.1-Flash",
            Some("low"),
            false,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("dropped requested reasoning_effort 'low'")
        ));
    }

    #[test]
    fn high_reasoning_effort_dropped_is_violation() {
        let verdict = minimax_reasoning_effort_preserved(
            "minimax",
            "minimax/MiniMax-M3.1-Flash",
            Some("high"),
            false,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("dropped requested reasoning_effort 'high'")
        ));
    }
}

/// Invariant: When an AI gateway transforms chat completion requests with structured output
/// (`response_format` JSON schema) for Anthropic Claude models:
/// 1. The gateway must place the schema format under `output_config.format` rather than emitting
///    it as a deprecated top-level `output_format` parameter.
/// 2. Anthropic-compatible backends (Bedrock, Vertex AI, Anthropic-compatible proxies) ignore
///    top-level `output_format` without error, causing silent loss of schema enforcement and returning
///    unconstrained text instead of validated JSON.
pub fn anthropic_structured_output_config_format(
    model: &str,
    has_structured_output: bool,
    has_top_level_output_format: bool,
    has_output_config_format: bool,
) -> Verdict {
    if !has_structured_output {
        return Verdict::Conformant;
    }

    if has_top_level_output_format && !has_output_config_format {
        return Verdict::Violation(format!(
            "gateway emitted structured output as top-level 'output_format' instead of 'output_config.format' for model '{model}'"
        ));
    }

    if !has_output_config_format {
        return Verdict::Violation(format!(
            "gateway omitted structured output format from 'output_config.format' for model '{model}'"
        ));
    }

    Verdict::Conformant
}

#[cfg(test)]
mod anthropic_structured_output_tests {
    use super::*;

    #[test]
    fn output_config_format_is_conformant() {
        let verdict =
            anthropic_structured_output_config_format("claude-haiku-4-5", true, false, true);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn no_structured_output_is_conformant() {
        let verdict =
            anthropic_structured_output_config_format("claude-haiku-4-5", false, false, false);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn top_level_output_format_is_violation() {
        let verdict =
            anthropic_structured_output_config_format("claude-haiku-4-5", true, true, false);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("emitted structured output as top-level 'output_format'")
        ));
    }

    #[test]
    fn omitted_output_config_format_is_violation() {
        let verdict =
            anthropic_structured_output_config_format("claude-haiku-4-5", true, false, false);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("omitted structured output format from 'output_config.format'")
        ));
    }
}

/// Invariant: When an AI gateway caches exact-match completion responses:
/// 1. Cache entries must be isolated per tenant (virtual key, team, organization).
/// 2. Requests from distinct tenants with distinct credentials must never share identical cache keys
///    or retrieve completions cached for another tenant.
/// 3. Cross-tenant cache hits constitute a critical data leakage vulnerability.
pub fn response_cache_tenant_isolation(
    primary_tenant_key: &str,
    querying_tenant_key: &str,
    tenant_b_received_cached_response: bool,
) -> Verdict {
    if primary_tenant_key == querying_tenant_key {
        return Verdict::Violation(format!(
            "cache keys are identical across distinct tenants ('{primary_tenant_key}'), enabling cross-tenant cache sharing"
        ));
    }

    if tenant_b_received_cached_response {
        return Verdict::Violation(
            "tenant B retrieved cached response generated for tenant A, leaking private cross-tenant data".to_string(),
        );
    }

    Verdict::Conformant
}

#[cfg(test)]
mod response_cache_tenant_isolation_tests {
    use super::*;

    #[test]
    fn distinct_keys_no_leak_is_conformant() {
        let verdict =
            response_cache_tenant_isolation("tenant-a:key-123", "tenant-b:key-123", false);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn identical_keys_is_violation() {
        let verdict = response_cache_tenant_isolation("unscoped-key-123", "unscoped-key-123", true);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("cache keys are identical across distinct tenants")
        ));
    }

    #[test]
    fn cross_tenant_leak_is_violation() {
        let verdict = response_cache_tenant_isolation("tenant-a:key-123", "tenant-b:key-123", true);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("tenant B retrieved cached response generated for tenant A")
        ));
    }

    #[test]
    fn custom_scoped_keys_isolated_is_conformant() {
        let verdict =
            response_cache_tenant_isolation("tenant-a:custom-key", "tenant-b:custom-key", false);
        assert_eq!(verdict, Verdict::Conformant);
    }
}

/// Invariant: When an AI gateway bridges Chat Completions requests with `web_search_options`
/// containing `user_location` to the OpenAI Responses API (`/v1/responses`):
/// 1. The gateway must flatten `user_location` into `{"type": "approximate", "country": "...", "city": "..."}`.
/// 2. It must not forward the nested `approximate` object from Chat Completions (`tools[...].user_location.approximate`).
/// 3. Backends reject nested `approximate` with HTTP 400 Bad Request (`Unknown parameter: 'tools[0].user_location.approximate'`).
#[allow(clippy::fn_params_excessive_bools)]
pub fn responses_api_web_search_user_location_flat(
    has_web_search_tool: bool,
    has_user_location: bool,
    has_nested_approximate: bool,
    has_flat_country_or_city: bool,
) -> Verdict {
    if !has_web_search_tool || !has_user_location {
        return Verdict::Conformant;
    }

    if has_nested_approximate {
        return Verdict::Violation(
            "gateway forwarded nested 'user_location.approximate' object to Responses API instead of flattening location fields, causing HTTP 400 rejection".to_string(),
        );
    }

    if !has_flat_country_or_city {
        return Verdict::Violation(
            "gateway omitted location fields from flattened Responses API 'user_location'"
                .to_string(),
        );
    }

    Verdict::Conformant
}

#[cfg(test)]
mod responses_api_web_search_user_location_tests {
    use super::*;

    #[test]
    fn flat_user_location_is_conformant() {
        let verdict = responses_api_web_search_user_location_flat(true, true, false, true);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn nested_approximate_is_violation() {
        let verdict = responses_api_web_search_user_location_flat(true, true, true, false);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("forwarded nested 'user_location.approximate' object")
        ));
    }

    #[test]
    fn missing_flat_fields_is_violation() {
        let verdict = responses_api_web_search_user_location_flat(true, true, false, false);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("omitted location fields from flattened Responses API")
        ));
    }

    #[test]
    fn no_web_search_is_conformant() {
        let verdict = responses_api_web_search_user_location_flat(false, false, false, false);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn no_user_location_is_conformant() {
        let verdict = responses_api_web_search_user_location_flat(true, false, false, false);
        assert_eq!(verdict, Verdict::Conformant);
    }
}

/// Invariant: When an AI gateway streams chat completion responses with MCP metadata:
/// 1. The finish_reason chunk must surface MCP metadata (`delta.provider_specific_fields`)
///    consistently across both synchronous and asynchronous stream consumers.
/// 2. Requesting token usage via `stream_options.include_usage` must not suppress or drop
///    MCP metadata from the final chunk.
/// 3. Suppressing MCP metadata on synchronous streams breaks tool call execution and observability.
pub fn sync_stream_mcp_metadata_preserved(
    has_mcp_metadata: bool,
    has_finish_chunk: bool,
    has_provider_specific_fields: bool,
) -> Verdict {
    if !has_mcp_metadata || !has_finish_chunk {
        return Verdict::Conformant;
    }

    if !has_provider_specific_fields {
        return Verdict::Violation(
            "stream suppressed MCP metadata ('delta.provider_specific_fields') on final chunk when stream_options.include_usage was requested".to_string(),
        );
    }

    Verdict::Conformant
}

#[cfg(test)]
mod sync_stream_mcp_metadata_tests {
    use super::*;

    #[test]
    fn mcp_metadata_preserved_is_conformant() {
        let verdict = sync_stream_mcp_metadata_preserved(true, true, true);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn mcp_metadata_dropped_is_violation() {
        let verdict = sync_stream_mcp_metadata_preserved(true, true, false);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("stream suppressed MCP metadata")
        ));
    }

    #[test]
    fn no_mcp_metadata_is_conformant() {
        let verdict = sync_stream_mcp_metadata_preserved(false, true, false);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn no_finish_chunk_is_conformant() {
        let verdict = sync_stream_mcp_metadata_preserved(true, false, false);
        assert_eq!(verdict, Verdict::Conformant);
    }
}

/// Invariant: When an AI gateway wraps streaming chat completions in an asynchronous iterator:
/// 1. The stream handler must record `completion_start_time` on the first chunk so that
///    time-to-first-token (TTFT) metrics accurately reflect first-token latency rather than
///    degrading to full stream duration.
/// 2. When the provider returns token usage on the final chunk without `stream_options.include_usage`,
///    the stream handler must record usage into hidden parameters (`_hidden_params["usage"]`)
///    for downstream spend tracking and telemetry.
/// 3. Parity must be preserved regardless of whether the underlying stream is an async-iterable
///    or a synchronous iterator (e.g. AWS Bedrock boto3 stream).
pub fn async_stream_ttft_and_hidden_usage_preserved(
    stream_mode: &str,
    has_completion_start_time: bool,
    has_hidden_usage: bool,
) -> Verdict {
    if stream_mode != "async" {
        return Verdict::Conformant;
    }

    if !has_completion_start_time {
        return Verdict::Violation(
            "async stream failed to record completion_start_time on first chunk, corrupting TTFT metric".to_string(),
        );
    }

    if !has_hidden_usage {
        return Verdict::Violation(
            "async stream failed to populate hidden-params usage on final chunk, losing spend tracking data".to_string(),
        );
    }

    Verdict::Conformant
}

#[cfg(test)]
mod async_stream_ttft_and_hidden_usage_tests {
    use super::*;

    #[test]
    fn ttft_and_usage_preserved_is_conformant() {
        let verdict = async_stream_ttft_and_hidden_usage_preserved("async", true, true);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn missing_ttft_is_violation() {
        let verdict = async_stream_ttft_and_hidden_usage_preserved("async", false, true);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("corrupting TTFT metric")
        ));
    }

    #[test]
    fn missing_hidden_usage_is_violation() {
        let verdict = async_stream_ttft_and_hidden_usage_preserved("async", true, false);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("losing spend tracking data")
        ));
    }

    #[test]
    fn non_async_mode_is_conformant() {
        let verdict = async_stream_ttft_and_hidden_usage_preserved("sync", false, false);
        assert_eq!(verdict, Verdict::Conformant);
    }
}

/// Invariant: In an AI gateway routing requests across heterogeneous LLM endpoints:
/// 1. Every routed call type must map to its canonical endpoint path (e.g. `anthropic_messages` -> `"/messages"`).
/// 2. Aggregated spend records, daily user/team/tag spend queues, and database rows must carry the resolved endpoint string rather than `null`.
/// 3. When an endpoint is omitted from `ROUTE_ENDPOINT_MAPPING`, spend rows lose endpoint attribution, preventing operators from tracking per-endpoint activity and billing for `/v1/messages` calls.
pub fn daily_spend_endpoint_attributed(
    call_type: &str,
    endpoint: Option<&str>,
    transaction_key: &str,
) -> Verdict {
    if call_type == "anthropic_messages" {
        match endpoint {
            Some("/messages") => {
                if transaction_key.ends_with("_/messages") {
                    Verdict::Conformant
                } else {
                    Verdict::Violation(
                        "transaction key did not append canonical endpoint '/messages'".to_string(),
                    )
                }
            }
            Some(other) => Verdict::Violation(
                format!("anthropic_messages mapped to unexpected endpoint '{other}' instead of '/messages'"),
            ),
            None => Verdict::Violation(
                "anthropic_messages call type missing from endpoint mapping, leaving spend row endpoint as null".to_string(),
            ),
        }
    } else if endpoint.is_none() {
        Verdict::Violation(format!("call type '{call_type}' has null endpoint"))
    } else {
        Verdict::Conformant
    }
}

#[cfg(test)]
mod daily_spend_endpoint_tests {
    use super::*;

    #[test]
    fn anthropic_messages_attributed_is_conformant() {
        let verdict = daily_spend_endpoint_attributed(
            "anthropic_messages",
            Some("/messages"),
            "user_date_key_claude_anthropic_/messages",
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn anthropic_messages_missing_endpoint_is_violation() {
        let verdict = daily_spend_endpoint_attributed(
            "anthropic_messages",
            None,
            "user_date_key_claude_anthropic_",
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("missing from endpoint mapping")
        ));
    }

    #[test]
    fn anthropic_messages_wrong_endpoint_is_violation() {
        let verdict = daily_spend_endpoint_attributed(
            "anthropic_messages",
            Some("/chat/completions"),
            "user_date_key_claude_anthropic_/chat/completions",
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("unexpected endpoint")
        ));
    }

    #[test]
    fn chat_completions_attributed_is_conformant() {
        let verdict = daily_spend_endpoint_attributed(
            "acompletion",
            Some("/chat/completions"),
            "user_date_key_gpt4o_openai_/chat/completions",
        );
        assert_eq!(verdict, Verdict::Conformant);
    }
}

/// Invariant: In an AI gateway adapting requests to provider backends:
/// 1. For providers that require text-only instructions (such as GitHub Copilot chat completions),
///    system messages passed as structured content blocks (`[{"type": "text", "text": "..."}]`)
///    must be flattened into a single text string before forwarding.
/// 2. Passing content as a list of dictionaries causes the backend to ignore system instructions,
///    stripping safety, persona, and developer guidance.
/// 3. Any `cache_control` markers must be promoted to the message level when flattening.
pub fn github_copilot_system_message_flattened(
    is_system_message: bool,
    content_is_list: bool,
    content_is_str: bool,
) -> Verdict {
    if !is_system_message {
        return Verdict::Conformant;
    }

    if content_is_list && !content_is_str {
        Verdict::Violation(
            "github_copilot system message passed as unflattened list of content blocks, causing backend to ignore instructions".to_string(),
        )
    } else if content_is_str {
        Verdict::Conformant
    } else {
        Verdict::Violation(
            "github_copilot system message content is neither string nor flattened".to_string(),
        )
    }
}

#[cfg(test)]
mod github_copilot_system_message_tests {
    use super::*;

    #[test]
    fn flattened_string_is_conformant() {
        let verdict = github_copilot_system_message_flattened(true, false, true);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn unflattened_list_is_violation() {
        let verdict = github_copilot_system_message_flattened(true, true, false);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("unflattened list of content blocks")
        ));
    }

    #[test]
    fn non_system_message_is_conformant() {
        let verdict = github_copilot_system_message_flattened(false, true, false);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn plain_string_is_conformant() {
        let verdict = github_copilot_system_message_flattened(true, false, true);
        assert_eq!(verdict, Verdict::Conformant);
    }
}

/// Invariant: In an AI gateway proxy:
/// 1. For unpriced models or deployments where pricing is unknown or unconfigured (`price_known == false`),
///    the gateway must omit response cost headers (`x-litellm-response-cost`), rather than emitting
///    `x-litellm-response-cost: 0.0`.
/// 2. Emitting zero cost on unpriced deployments falsely advertises that the request was free of charge,
///    misleading billing scrapers, client SDKs, and tenant accounting systems.
/// 3. For priced models (`price_known == true` and `cost > 0`), the cost header must be present.
/// 4. For explicitly free models (`price_known == true` and `cost == 0`), emitting zero cost is conformant.
pub fn unpriced_response_cost_header_omitted(
    price_known: bool,
    cost_header_present: bool,
) -> Verdict {
    if !price_known {
        if cost_header_present {
            Verdict::Violation(
                "unpriced deployment emitted cost header instead of omitting it, falsely claiming request was free".to_string(),
            )
        } else {
            Verdict::Conformant
        }
    } else if !cost_header_present {
        Verdict::Violation("priced deployment omitted response cost header".to_string())
    } else {
        Verdict::Conformant
    }
}

#[cfg(test)]
mod unpriced_response_cost_header_tests {
    use super::*;

    #[test]
    fn unpriced_with_header_is_violation() {
        let verdict = unpriced_response_cost_header_omitted(false, true);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("falsely claiming request was free")
        ));
    }

    #[test]
    fn unpriced_omitted_header_is_conformant() {
        let verdict = unpriced_response_cost_header_omitted(false, false);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn priced_with_header_is_conformant() {
        let verdict = unpriced_response_cost_header_omitted(true, true);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn explicitly_free_with_header_is_conformant() {
        let verdict = unpriced_response_cost_header_omitted(true, true);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn priced_missing_header_is_violation() {
        let verdict = unpriced_response_cost_header_omitted(true, false);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("priced deployment omitted response cost header")
        ));
    }
}

/// Invariant: In an AI gateway bridging `/v1/responses` to Chat Completions:
/// 1. When a client requests `top_logprobs`, the gateway must bridge `top_logprobs` and
///    set `logprobs: true` on the outbound chat completions request.
/// 2. Outbound requests forwarding `top_logprobs` without `logprobs: true` cause HTTP 400
///    rejections at upstream providers like OpenAI and Vertex Gemini.
/// 3. When the provider returns token logprobs in `choices[0].logprobs`, the bridge must
///    map them into `output_text.logprobs` in the responses API output.
/// 4. Dropping token logprobs on return translation or omitting `logprobs: true` is a violation.
pub fn responses_bridge_logprobs_preserved(
    requested_top_logprobs: Option<u64>,
    bridged_top_logprobs: Option<u64>,
    bridged_logprobs: Option<bool>,
    provider_returned_logprobs: bool,
    response_has_logprobs: bool,
) -> Verdict {
    if requested_top_logprobs.is_some() {
        if provider_returned_logprobs && !response_has_logprobs {
            return Verdict::Violation(
                "LiteLLM responses bridge dropped chat completion choice logprobs from output_text"
                    .to_string(),
            );
        }
        if bridged_top_logprobs.is_some() && bridged_logprobs != Some(true) {
            return Verdict::Violation(
                "LiteLLM responses bridge forwarded top_logprobs without setting logprobs: true"
                    .to_string(),
            );
        }
        if bridged_top_logprobs.is_none() && bridged_logprobs.is_none() && !response_has_logprobs {
            return Verdict::Violation(
                "LiteLLM responses bridge dropped top_logprobs and choice logprobs on chat bridge"
                    .to_string(),
            );
        }
    } else if provider_returned_logprobs && !response_has_logprobs {
        return Verdict::Violation(
            "LiteLLM responses bridge dropped chat completion choice logprobs from output_text"
                .to_string(),
        );
    }
    Verdict::Conformant
}

#[cfg(test)]
mod responses_bridge_logprobs_tests {
    use super::*;

    #[test]
    fn dropped_logprobs_on_response_is_violation() {
        let verdict = responses_bridge_logprobs_preserved(Some(2), None, None, true, false);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("dropped chat completion choice logprobs")
        ));
    }

    #[test]
    fn fixed_preserved_logprobs_is_conformant() {
        let verdict = responses_bridge_logprobs_preserved(Some(2), Some(2), Some(true), true, true);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn unrequested_logprobs_omitted_is_conformant() {
        let verdict = responses_bridge_logprobs_preserved(None, None, None, false, false);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn top_logprobs_without_logprobs_is_violation() {
        let verdict = responses_bridge_logprobs_preserved(Some(2), Some(2), None, false, false);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("forwarded top_logprobs without setting logprobs: true")
        ));
    }
}

/// Check that when streaming an OpenRouter router model (e.g. `openrouter/auto`),
/// the stream wrapper preserves the actual provider-served model identity
/// reported by OpenRouter across stream chunks and the assembled response.
pub fn openrouter_stream_served_model_preserved(
    requested_model: &str,
    provider_served_model: &str,
    emitted_chunk_models: &[String],
    assembled_response_model: Option<&str>,
) -> Verdict {
    let requested_bare = requested_model
        .strip_prefix("openrouter/")
        .unwrap_or(requested_model);

    if requested_bare == provider_served_model {
        // Direct model case
        if assembled_response_model != Some(provider_served_model)
            && assembled_response_model != Some(requested_model)
        {
            return Verdict::Violation(format!(
                "LiteLLM OpenRouter direct stream assembled model '{assembled_response_model:?}' does not match requested model '{requested_model}'",
            ));
        }
    } else {
        // Router model case (e.g. openrouter/auto resolving to openai/gpt-4o-mini)
        if assembled_response_model == Some(requested_bare)
            || assembled_response_model == Some(requested_model)
        {
            return Verdict::Violation(
                "LiteLLM CustomStreamWrapper overwrote provider served model with requested router alias on assembled response"
                    .to_string(),
            );
        }

        let any_served = emitted_chunk_models
            .iter()
            .any(|m| m == provider_served_model);
        let all_requested = emitted_chunk_models
            .iter()
            .all(|m| m == requested_bare || m == requested_model);

        if all_requested && !any_served {
            return Verdict::Violation(
                "LiteLLM CustomStreamWrapper overwrote provider served model with requested router alias across all stream chunks"
                    .to_string(),
            );
        }

        if assembled_response_model != Some(provider_served_model) {
            return Verdict::Violation(format!(
                "LiteLLM OpenRouter stream assembled response model '{assembled_response_model:?}' does not match provider served model '{provider_served_model}'",
            ));
        }
    }

    Verdict::Conformant
}

#[cfg(test)]
mod openrouter_stream_served_model_tests {
    use super::*;

    #[test]
    fn overwritten_auto_model_is_violation() {
        let chunk_models = vec!["auto".to_string(), "auto".to_string()];
        let verdict = openrouter_stream_served_model_preserved(
            "openrouter/auto",
            "openai/gpt-4o-mini",
            &chunk_models,
            Some("auto"),
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("overwrote provider served model with requested router alias")
        ));
    }

    #[test]
    fn preserved_served_model_is_conformant() {
        let chunk_models = vec![
            "auto".to_string(),
            "openai/gpt-4o-mini".to_string(),
            "openai/gpt-4o-mini".to_string(),
        ];
        let verdict = openrouter_stream_served_model_preserved(
            "openrouter/auto",
            "openai/gpt-4o-mini",
            &chunk_models,
            Some("openai/gpt-4o-mini"),
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn direct_model_is_conformant() {
        let chunk_models = vec![
            "openai/gpt-4o-mini".to_string(),
            "openai/gpt-4o-mini".to_string(),
        ];
        let verdict = openrouter_stream_served_model_preserved(
            "openrouter/openai/gpt-4o-mini",
            "openai/gpt-4o-mini",
            &chunk_models,
            Some("openai/gpt-4o-mini"),
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn mismatched_assembled_model_is_violation() {
        let chunk_models = vec!["openai/gpt-4o-mini".to_string()];
        let verdict = openrouter_stream_served_model_preserved(
            "openrouter/auto",
            "openai/gpt-4o-mini",
            &chunk_models,
            Some("anthropic/claude-3-haiku"),
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("does not match provider served model")
        ));
    }
}

/// Check that LiteLLM maps Cohere v2 non-streaming finish_reason to the standard
/// OpenAI Chat Completions dialect rather than hardcoding "stop".
pub fn cohere_v2_finish_reason_mapped(
    provider_finish_reason: &str,
    has_tool_calls: bool,
    response_finish_reason: Option<&str>,
) -> Verdict {
    let expected = match provider_finish_reason {
        "TOOL_CALL" => "tool_calls",
        "MAX_TOKENS" => "length",
        "COMPLETE" | "STOP_SEQUENCE" => "stop",
        other => other,
    };

    match response_finish_reason {
        Some(actual) if actual == expected => Verdict::Conformant,
        Some("stop") if provider_finish_reason == "TOOL_CALL" && has_tool_calls => {
            Verdict::Violation(
                "LiteLLM Cohere v2 non-streaming response returned finish_reason 'stop' instead of 'tool_calls' on tool call"
                    .to_string(),
            )
        }
        Some("stop") if provider_finish_reason == "MAX_TOKENS" => {
            Verdict::Violation(
                "LiteLLM Cohere v2 non-streaming response returned finish_reason 'stop' instead of 'length' on MAX_TOKENS truncation"
                    .to_string(),
            )
        }
        Some(actual) => Verdict::Violation(format!(
            "LiteLLM Cohere v2 non-streaming response returned finish_reason '{actual}' but expected '{expected}' for provider finish_reason '{provider_finish_reason}'"
        )),
        None => Verdict::Violation(
            "LiteLLM Cohere v2 non-streaming response omitted finish_reason".to_string(),
        ),
    }
}

#[cfg(test)]
mod cohere_v2_finish_reason_tests {
    use super::*;

    #[test]
    fn tool_call_mapped_to_stop_is_violation() {
        let verdict = cohere_v2_finish_reason_mapped("TOOL_CALL", true, Some("stop"));
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("returned finish_reason 'stop' instead of 'tool_calls'")
        ));
    }

    #[test]
    fn max_tokens_mapped_to_stop_is_violation() {
        let verdict = cohere_v2_finish_reason_mapped("MAX_TOKENS", false, Some("stop"));
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("returned finish_reason 'stop' instead of 'length'")
        ));
    }

    #[test]
    fn tool_call_mapped_to_tool_calls_is_conformant() {
        let verdict = cohere_v2_finish_reason_mapped("TOOL_CALL", true, Some("tool_calls"));
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn complete_mapped_to_stop_is_conformant() {
        let verdict = cohere_v2_finish_reason_mapped("COMPLETE", false, Some("stop"));
        assert_eq!(verdict, Verdict::Conformant);
    }
}

pub fn gemini_logprobs_params_mapped(
    client_requested_top_logprobs: bool,
    is_google_ai_studio_route: bool,
    gateway_supports_top_logprobs: bool,
    forwarded_logprobs_count: Option<i64>,
    forwarded_response_logprobs: Option<bool>,
) -> Verdict {
    if client_requested_top_logprobs && is_google_ai_studio_route && !gateway_supports_top_logprobs
    {
        return Verdict::Violation(
            "LiteLLM Google AI Studio config omitted 'top_logprobs' from supported params, rejecting valid client request"
                .to_string(),
        );
    }

    if let Some(count) = forwarded_logprobs_count {
        if count > 0 && forwarded_response_logprobs != Some(true) {
            return Verdict::Violation(format!(
                "LiteLLM Gemini request forwarded generationConfig.logprobs={count} without responseLogprobs=true, violating Google GenAI spec"
            ));
        }
    }

    Verdict::Conformant
}

#[cfg(test)]
mod gemini_logprobs_tests {
    use super::*;

    #[test]
    fn unsupported_top_logprobs_is_violation() {
        let verdict = gemini_logprobs_params_mapped(true, true, false, None, None);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("omitted 'top_logprobs' from supported params")
        ));
    }

    #[test]
    fn logprobs_without_response_logprobs_is_violation() {
        let verdict = gemini_logprobs_params_mapped(true, false, true, Some(3), None);
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("without responseLogprobs=true")
        ));
    }

    #[test]
    fn logprobs_with_false_response_logprobs_is_violation() {
        let verdict = gemini_logprobs_params_mapped(true, false, true, Some(3), Some(false));
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("without responseLogprobs=true")
        ));
    }

    #[test]
    fn fully_mapped_logprobs_is_conformant() {
        let verdict = gemini_logprobs_params_mapped(true, true, true, Some(3), Some(true));
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn baseline_no_logprobs_is_conformant() {
        let verdict = gemini_logprobs_params_mapped(false, true, true, None, None);
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn logprobs_only_without_count_is_conformant() {
        let verdict = gemini_logprobs_params_mapped(false, true, true, None, Some(true));
        assert_eq!(verdict, Verdict::Conformant);
    }
}

/// Invariant (bug 114): when a proxy operator creates or updates a team with
/// `max_parallel_requests`, the proxy must preserve and return that concurrency
/// limit rather than silently dropping it to null.
pub fn team_preserves_max_parallel_requests(request_json: &str, response_json: &str) -> Verdict {
    let req: Value = match serde_json::from_str(request_json) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("invalid request JSON: {e}")),
    };
    let resp: Value = match serde_json::from_str(response_json) {
        Ok(v) => v,
        Err(e) => return Verdict::Violation(format!("invalid response JSON: {e}")),
    };

    let Some(expected) = req.get("max_parallel_requests") else {
        return Verdict::Conformant;
    };
    if expected.is_null() {
        return Verdict::Conformant;
    }

    let actual = resp
        .get("max_parallel_requests")
        .or_else(|| resp.pointer("/data/max_parallel_requests"))
        .or_else(|| resp.pointer("/team_info/max_parallel_requests"));

    match actual {
        Some(val) if val == expected => Verdict::Conformant,
        Some(val) if val.is_null() => Verdict::Violation(format!(
            "team request specified max_parallel_requests={expected}, but proxy response returned null"
        )),
        Some(val) => Verdict::Violation(format!(
            "team request specified max_parallel_requests={expected}, but proxy response returned {val}"
        )),
        None => Verdict::Violation(format!(
            "team request specified max_parallel_requests={expected}, but proxy response omitted the field"
        )),
    }
}

#[cfg(test)]
mod team_preserves_max_parallel_requests_tests {
    use super::{team_preserves_max_parallel_requests, Verdict};

    #[test]
    fn team_without_limit_request_is_conformant() {
        let req = r#"{"team_alias":"test"}"#;
        let resp = r#"{"team_alias":"test","max_parallel_requests":null}"#;
        assert_eq!(
            team_preserves_max_parallel_requests(req, resp),
            Verdict::Conformant
        );
    }

    #[test]
    fn team_with_preserved_limit_is_conformant() {
        let req = r#"{"team_alias":"test","max_parallel_requests":1}"#;
        let resp = r#"{"team_alias":"test","max_parallel_requests":1}"#;
        assert_eq!(
            team_preserves_max_parallel_requests(req, resp),
            Verdict::Conformant
        );

        let update_resp = r#"{"data":{"team_alias":"test","max_parallel_requests":1}}"#;
        assert_eq!(
            team_preserves_max_parallel_requests(req, update_resp),
            Verdict::Conformant
        );

        let info_resp = r#"{"team_info":{"team_alias":"test","max_parallel_requests":1}}"#;
        assert_eq!(
            team_preserves_max_parallel_requests(req, info_resp),
            Verdict::Conformant
        );
    }

    #[test]
    fn team_with_dropped_null_limit_is_violation() {
        let req = r#"{"team_alias":"test","max_parallel_requests":1}"#;
        let resp = r#"{"team_alias":"test","max_parallel_requests":null}"#;
        assert!(matches!(
            team_preserves_max_parallel_requests(req, resp),
            Verdict::Violation(msg) if msg.contains("null")
        ));
    }

    #[test]
    fn team_with_omitted_limit_is_violation() {
        let req = r#"{"team_alias":"test","max_parallel_requests":2}"#;
        let resp = r#"{"team_alias":"test"}"#;
        assert!(matches!(
            team_preserves_max_parallel_requests(req, resp),
            Verdict::Violation(msg) if msg.contains("omitted")
        ));
    }

    #[test]
    fn team_with_mismatched_limit_is_violation() {
        let req = r#"{"team_alias":"test","max_parallel_requests":2}"#;
        let resp = r#"{"team_alias":"test","max_parallel_requests":1}"#;
        assert!(matches!(
            team_preserves_max_parallel_requests(req, resp),
            Verdict::Violation(msg) if msg.contains("returned 1")
        ));
    }

    #[test]
    fn invalid_json_is_violation() {
        assert!(matches!(
            team_preserves_max_parallel_requests("bad", "{}"),
            Verdict::Violation(_)
        ));
        assert!(matches!(
            team_preserves_max_parallel_requests("{}", "bad"),
            Verdict::Violation(_)
        ));
    }
}

pub fn response_cache_destination_and_credential_isolated(
    first_destination: Option<&str>,
    second_destination: Option<&str>,
    first_credential: Option<&str>,
    second_credential: Option<&str>,
    first_cache_key: &str,
    second_cache_key: &str,
    second_was_cache_hit: bool,
) -> Verdict {
    let destinations_differ = match (first_destination, second_destination) {
        (Some(a), Some(b)) => a != b,
        (Some(_), None) | (None, Some(_)) => true,
        (None, None) => false,
    };

    let credentials_differ = match (first_credential, second_credential) {
        (Some(a), Some(b)) => a != b,
        (Some(_), None) | (None, Some(_)) => true,
        (None, None) => false,
    };

    if (destinations_differ || credentials_differ) && first_cache_key == second_cache_key {
        if destinations_differ {
            return Verdict::Violation(format!(
                "LiteLLM response cache omitted api_base from key: distinct backends '{first_destination:?}' and '{second_destination:?}' generated identical cache key '{first_cache_key}' (cache_hit={second_was_cache_hit})"
            ));
        }
        if credentials_differ {
            return Verdict::Violation(format!(
                "LiteLLM response cache omitted api_key from key: distinct credentials '{first_credential:?}' and '{second_credential:?}' generated identical cache key '{first_cache_key}' (cache_hit={second_was_cache_hit})"
            ));
        }
    }

    Verdict::Conformant
}

#[cfg(test)]
mod cache_key_isolation_tests {
    use super::*;

    #[test]
    fn differing_api_base_identical_key_is_violation() {
        let verdict = response_cache_destination_and_credential_isolated(
            Some("https://backend-a/v1"),
            Some("https://backend-b/v1"),
            None,
            None,
            "hash123",
            "hash123",
            true,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("omitted api_base from key")
        ));
    }

    #[test]
    fn differing_api_key_identical_key_is_violation() {
        let verdict = response_cache_destination_and_credential_isolated(
            None,
            None,
            Some("sk-tenant-1"),
            Some("sk-tenant-2"),
            "hash123",
            "hash123",
            true,
        );
        assert!(matches!(
            verdict,
            Verdict::Violation(msg)
                if msg.contains("omitted api_key from key")
        ));
    }

    #[test]
    fn distinct_keys_for_differing_api_base_is_conformant() {
        let verdict = response_cache_destination_and_credential_isolated(
            Some("https://backend-a/v1"),
            Some("https://backend-b/v1"),
            None,
            None,
            "hash_a",
            "hash_b",
            false,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn distinct_keys_for_differing_api_key_is_conformant() {
        let verdict = response_cache_destination_and_credential_isolated(
            None,
            None,
            Some("sk-tenant-1"),
            Some("sk-tenant-2"),
            "hash_t1",
            "hash_t2",
            false,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }

    #[test]
    fn same_destination_identical_key_is_conformant() {
        let verdict = response_cache_destination_and_credential_isolated(
            Some("https://backend-a/v1"),
            Some("https://backend-a/v1"),
            None,
            None,
            "hash_a",
            "hash_a",
            true,
        );
        assert_eq!(verdict, Verdict::Conformant);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExpectedStreamToolCall {
    id: String,
    name: String,
    arguments: String,
}

fn strip_http_headers(raw: &str) -> &str {
    if !raw.starts_with("HTTP/") {
        return raw;
    }
    if let Some((_, body)) = raw.split_once("\r\n\r\n") {
        body
    } else if let Some((_, body)) = raw.split_once("\n\n") {
        body
    } else {
        raw
    }
}

fn expected_tool_calls_from_chat_sse(upstream_sse: &str) -> Vec<ExpectedStreamToolCall> {
    let mut by_index: BTreeMap<u64, ExpectedStreamToolCall> = BTreeMap::new();
    for chunk in sse_data_json(upstream_sse) {
        let Some(calls) = chunk
            .pointer("/choices/0/delta/tool_calls")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for call in calls {
            let index = call.get("index").and_then(Value::as_u64).unwrap_or(0);
            let entry = by_index
                .entry(index)
                .or_insert_with(|| ExpectedStreamToolCall {
                    id: String::new(),
                    name: String::new(),
                    arguments: String::new(),
                });
            if entry.id.is_empty() {
                if let Some(id) = call
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    id.clone_into(&mut entry.id);
                }
            }
            if let Some(func) = call.get("function") {
                if entry.name.is_empty() {
                    if let Some(name) = func
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        name.clone_into(&mut entry.name);
                    }
                }
                if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                    entry.arguments.push_str(args);
                }
            }
        }
    }
    by_index
        .into_values()
        .filter(|call| !call.id.is_empty() && !call.name.is_empty())
        .collect()
}

fn json_args_equal(expected_raw: &str, actual_val: &Value) -> bool {
    let expected_json = if expected_raw.is_empty() {
        Ok(serde_json::json!({}))
    } else {
        serde_json::from_str::<Value>(expected_raw)
    };
    match expected_json {
        Ok(expected) => &expected == actual_val,
        Err(_) => actual_val.as_str() == Some(expected_raw),
    }
}

type AnthropicToolUseList = (Vec<(String, String, Value)>, Option<String>);

fn parse_anthropic_tool_uses_from_json(trimmed: &str) -> Result<AnthropicToolUseList, Verdict> {
    let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
        return Err(Verdict::Violation(
            "anthropic response is not valid JSON".into(),
        ));
    };
    let stop = parsed
        .get("stop_reason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let blocks = parsed
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
        .map(|b| {
            (
                b.get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                b.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                b.get("input").cloned().unwrap_or(Value::Null),
            )
        })
        .collect();
    Ok((blocks, stop))
}

fn parse_anthropic_tool_uses_from_sse(body: &str) -> Result<AnthropicToolUseList, Verdict> {
    let events = sse_data_json(body);
    if events.is_empty() {
        return Err(Verdict::Violation(
            "anthropic SSE response has no data events".into(),
        ));
    }
    let mut starts: BTreeMap<u64, (String, String, String)> = BTreeMap::new();
    for event in &events {
        match event.get("type").and_then(Value::as_str) {
            Some("content_block_start")
                if event.pointer("/content_block/type").and_then(Value::as_str)
                    == Some("tool_use") =>
            {
                let idx = event.get("index").and_then(Value::as_u64).unwrap_or(0);
                let id = event
                    .pointer("/content_block/id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let name = event
                    .pointer("/content_block/name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                starts.insert(idx, (id, name, String::new()));
            }
            Some("content_block_delta")
                if event.pointer("/delta/type").and_then(Value::as_str)
                    == Some("input_json_delta") =>
            {
                let idx = event.get("index").and_then(Value::as_u64).unwrap_or(0);
                if let Some((_, _, buf)) = starts.get_mut(&idx) {
                    if let Some(partial) =
                        event.pointer("/delta/partial_json").and_then(Value::as_str)
                    {
                        buf.push_str(partial);
                    }
                }
            }
            _ => {}
        }
    }
    let stop = events
        .iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("message_delta"))
        .find_map(|e| {
            e.pointer("/delta/stop_reason")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let blocks = starts
        .into_values()
        .map(|(id, name, raw_json)| {
            let parsed = if raw_json.is_empty() {
                serde_json::json!({})
            } else {
                serde_json::from_str(&raw_json).unwrap_or(Value::String(raw_json))
            };
            (id, name, parsed)
        })
        .collect();
    Ok((blocks, stop))
}

fn check_anthropic_tool_call_preservation(
    expected: &[ExpectedStreamToolCall],
    body: &str,
) -> Verdict {
    let trimmed = body.trim();
    let parsed = if trimmed.starts_with('{') {
        parse_anthropic_tool_uses_from_json(trimmed)
    } else {
        parse_anthropic_tool_uses_from_sse(body)
    };
    let (emitted, stop_reason) = match parsed {
        Ok(res) => res,
        Err(verdict) => return verdict,
    };

    if emitted.len() != expected.len() {
        return Verdict::Violation(format!(
            "upstream established {} tool call(s) {:?}, but anthropic response emitted {} tool_use block(s) with stop_reason={stop_reason:?}",
            expected.len(),
            expected.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            emitted.len(),
        ));
    }
    if stop_reason.as_deref() != Some("tool_use") {
        return Verdict::Violation(format!(
            "anthropic response emitted {} tool_use block(s) with stop_reason={stop_reason:?}, expected Some(\"tool_use\")",
            emitted.len()
        ));
    }
    for (idx, (exp, (id, name, input))) in expected.iter().zip(emitted.iter()).enumerate() {
        if id.is_empty() {
            return Verdict::Violation(format!("anthropic tool_use[{idx}] has empty id"));
        }
        if name != &exp.name {
            return Verdict::Violation(format!(
                "anthropic tool_use[{idx}] name is {name:?}, expected {:?}",
                exp.name
            ));
        }
        if !json_args_equal(&exp.arguments, input) {
            return Verdict::Violation(format!(
                "anthropic tool_use[{idx}] input is {input}, expected {}",
                exp.arguments
            ));
        }
    }
    Verdict::Conformant
}

fn check_responses_output_items(
    expected: &[ExpectedStreamToolCall],
    output: &[Value],
    source_label: &str,
) -> Verdict {
    let tool_items: Vec<&Value> = output
        .iter()
        .filter(|item| {
            matches!(
                item.get("type").and_then(Value::as_str),
                Some("function_call" | "custom_tool_call")
            )
        })
        .collect();
    if tool_items.len() != expected.len() {
        return Verdict::Violation(format!(
            "upstream established {} tool call(s) {:?}, but responses {source_label} emitted {} tool item(s)",
            expected.len(),
            expected.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            tool_items.len(),
        ));
    }
    for (idx, (exp, item)) in expected.iter().zip(tool_items.iter()).enumerate() {
        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
        if call_id != exp.id {
            return Verdict::Violation(format!(
                "responses {source_label}[{idx}] call_id is {call_id:?}, expected {:?}",
                exp.id
            ));
        }
        if name != exp.name {
            return Verdict::Violation(format!(
                "responses {source_label}[{idx}] name is {name:?}, expected {:?}",
                exp.name
            ));
        }
        if item.get("type").and_then(Value::as_str) == Some("function_call") {
            let actual_args = item
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let parsed_actual = serde_json::from_str::<Value>(actual_args)
                .unwrap_or(Value::String(actual_args.into()));
            if !json_args_equal(&exp.arguments, &parsed_actual) {
                return Verdict::Violation(format!(
                    "responses {source_label}[{idx}] arguments is {actual_args:?}, expected {:?}",
                    exp.arguments
                ));
            }
        } else {
            let actual_input = item
                .get("input")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let expected_input = serde_json::from_str::<Value>(&exp.arguments)
                .ok()
                .and_then(|v| v.get("input").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_else(|| exp.arguments.clone());
            if actual_input != expected_input {
                return Verdict::Violation(format!(
                    "responses {source_label}[{idx}] input is {actual_input:?}, expected {expected_input:?}"
                ));
            }
        }
    }
    Verdict::Conformant
}

fn check_responses_tool_call_preservation(
    expected: &[ExpectedStreamToolCall],
    body: &str,
) -> Verdict {
    let trimmed = body.trim();
    if trimmed.starts_with('{') {
        let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
            return Verdict::Violation("responses payload is not valid JSON".into());
        };
        let output = parsed
            .get("output")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        return check_responses_output_items(expected, output, "output");
    }

    let events = sse_data_json(body);
    if events.is_empty() {
        return Verdict::Violation("responses SSE payload has no data events".into());
    }

    let mut done_items = Vec::new();
    for event in &events {
        match event.get("type").and_then(Value::as_str) {
            Some("response.function_call_arguments.done") => {
                let name = event
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if name.is_empty() {
                    return Verdict::Violation(
                        "response.function_call_arguments.done emitted empty name".into(),
                    );
                }
            }
            Some("response.output_item.done") => {
                if let Some(item) = event.get("item") {
                    done_items.push(item.clone());
                }
            }
            _ => {}
        }
    }

    let done_verdict = check_responses_output_items(expected, &done_items, "output_item.done");
    if !done_verdict.is_conformant() {
        return done_verdict;
    }

    let Some(completed) = events
        .iter()
        .find(|e| e.get("type").and_then(Value::as_str) == Some("response.completed"))
    else {
        return Verdict::Violation("responses SSE stream missing response.completed event".into());
    };
    let completed_output = completed
        .pointer("/response/output")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    check_responses_output_items(expected, completed_output, "response.completed.output")
}

/// Invariant (bug 150): when an upstream OpenAI Chat Completions stream
/// establishes tool-call identity (first non-empty `id` and `function.name`
/// per `index`) and later continuation chunks send empty or conflicting
/// identity strings alongside argument fragments, a translated Anthropic
/// Messages or OpenAI Responses response (unary JSON or SSE) must preserve
/// every established tool call's identity, name, arguments, and terminal
/// status without dropping or blanking fields.
pub fn stream_tool_call_identity_preserved(
    upstream_sse: &str,
    client_dialect: &str,
    client_http: &str,
) -> Verdict {
    let expected = expected_tool_calls_from_chat_sse(upstream_sse);
    if expected.is_empty() {
        return Verdict::Conformant;
    }
    let body = strip_http_headers(client_http);
    match client_dialect {
        "anthropic" => check_anthropic_tool_call_preservation(&expected, body),
        "responses" => check_responses_tool_call_preservation(&expected, body),
        other => Verdict::Violation(format!("unsupported client dialect {other:?}")),
    }
}

#[cfg(test)]
mod stream_tool_call_identity_tests {
    use super::*;

    const UPSTREAM_EMPTY_CONT: &str = "\
data: {\"id\":\"chat-1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\"}}]}}]}\n\n\
data: {\"id\":\"chat-1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"\",\"type\":\"function\",\"function\":{\"name\":\"\",\"arguments\":\"\\\"NYC\\\"}\"}}]}}]}\n\n\
data: {\"id\":\"chat-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
data: [DONE]\n";

    #[test]
    fn anthropic_dropped_tool_use_with_end_turn_is_violation() {
        let client_sse = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n\
event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"content\":[],\"stop_reason\":null}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let verdict =
            stream_tool_call_identity_preserved(UPSTREAM_EMPTY_CONT, "anthropic", client_sse);
        assert!(matches!(verdict, Verdict::Violation(msg) if msg.contains("emitted 0 tool_use")));
    }

    #[test]
    fn anthropic_conflicting_name_overwrite_is_violation() {
        let upstream_conflict = "\
data: {\"id\":\"chat-1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\"}}]}}]}\n\n\
data: {\"id\":\"chat-1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-2\",\"type\":\"function\",\"function\":{\"name\":\"other_tool\",\"arguments\":\"\\\"NYC\\\"}\"}}]}}]}\n\n\
data: {\"id\":\"chat-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n";
        let client_sse = "\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"other_tool\",\"input\":{}}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"city\\\":\\\"NYC\\\"}\"}}\n\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n";
        let verdict =
            stream_tool_call_identity_preserved(upstream_conflict, "anthropic", client_sse);
        assert!(matches!(verdict, Verdict::Violation(msg) if msg.contains("other_tool")));
    }

    #[test]
    fn anthropic_unary_and_stream_controls_are_conformant() {
        let unary = r#"{"id":"msg_1","content":[{"type":"tool_use","id":"toolu_1","name":"get_weather","input":{"city":"NYC"}}],"stop_reason":"tool_use"}"#;
        assert_eq!(
            stream_tool_call_identity_preserved(UPSTREAM_EMPTY_CONT, "anthropic", unary),
            Verdict::Conformant
        );
        let stream = "\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"get_weather\",\"input\":{}}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"city\\\":\"}}\n\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"NYC\\\"}\"}}\n\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n";
        assert_eq!(
            stream_tool_call_identity_preserved(UPSTREAM_EMPTY_CONT, "anthropic", stream),
            Verdict::Conformant
        );
    }

    #[test]
    fn responses_blanked_name_and_call_id_is_violation() {
        let client_sse = "\
data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call-1\",\"name\":\"get_weather\",\"arguments\":\"\"}}\n\n\
data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":0,\"name\":\"\",\"arguments\":\"{\\\"city\\\":\\\"NYC\\\"}\"}\n\n\
data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"\",\"name\":\"\",\"arguments\":\"{\\\"city\\\":\\\"NYC\\\"}\"}}\n\n\
data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"\",\"name\":\"\",\"arguments\":\"{\\\"city\\\":\\\"NYC\\\"}\"}]}}\n\n";
        let verdict =
            stream_tool_call_identity_preserved(UPSTREAM_EMPTY_CONT, "responses", client_sse);
        assert!(matches!(verdict, Verdict::Violation(msg) if msg.contains("empty name")));
    }

    #[test]
    fn responses_unary_and_stream_controls_are_conformant() {
        let unary = r#"{"id":"resp_1","status":"completed","output":[{"type":"function_call","call_id":"call-1","name":"get_weather","arguments":"{\"city\":\"NYC\"}"}]}"#;
        assert_eq!(
            stream_tool_call_identity_preserved(UPSTREAM_EMPTY_CONT, "responses", unary),
            Verdict::Conformant
        );
        let stream = "\
data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call-1\",\"name\":\"get_weather\",\"arguments\":\"\"}}\n\n\
data: {\"type\":\"response.function_call_arguments.done\",\"output_index\":0,\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\\\"NYC\\\"}\"}\n\n\
data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call-1\",\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\\\"NYC\\\"}\"}}\n\n\
data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"function_call\",\"call_id\":\"call-1\",\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\\\"NYC\\\"}\"}]}}\n\n";
        assert_eq!(
            stream_tool_call_identity_preserved(UPSTREAM_EMPTY_CONT, "responses", stream),
            Verdict::Conformant
        );
    }

    #[test]
    fn empty_opener_followed_by_real_identity_is_parsed_correctly() {
        let upstream = "\
data: {\"id\":\"chat-1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"\",\"function\":{\"name\":\"\",\"arguments\":\"{\\\"city\\\":\"}}]}}]}\n\n\
data: {\"id\":\"chat-1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"\\\"NYC\\\"}\"}}]}}]}\n\n";
        let unary = r#"{"id":"resp_1","output":[{"type":"function_call","call_id":"call-1","name":"get_weather","arguments":"{\"city\":\"NYC\"}"}]}"#;
        assert_eq!(
            stream_tool_call_identity_preserved(upstream, "responses", unary),
            Verdict::Conformant
        );
    }

    #[test]
    fn no_upstream_tool_calls_is_conformant() {
        let text_only = "data: {\"id\":\"chat-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n";
        assert_eq!(
            stream_tool_call_identity_preserved(text_only, "anthropic", "{}"),
            Verdict::Conformant
        );
    }
}
