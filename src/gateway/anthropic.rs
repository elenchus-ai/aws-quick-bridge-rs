//! Anthropic Messages API 适配层（`POST /v1/messages` 与 `/v1/messages/count_tokens`，供 Claude Code 使用）。

use crate::chat::{ChatFailure, ChatOutput, NormalizedUsage, TurnEvent};
use crate::messages::agent_neutral;
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::{
    IntoResponse, Response,
    sse::{Event, KeepAlive, Sse},
};
use regex::Regex;
use serde_json::{Value, json};
use std::{convert::Infallible, sync::LazyLock, time::Duration};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use uuid::Uuid;

fn error_type(status: u16) -> &'static str {
    match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

pub fn error_response(status: u16, message: &str) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    (
        code,
        axum::Json(json!({
            "type": "error",
            "error": { "type": error_type(status), "message": message }
        })),
    )
        .into_response()
}

fn text_of(blocks: &[Value]) -> String {
    blocks
        .iter()
        .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("text"))
        .filter_map(|b| b.get("text").and_then(|v| v.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn system_from_anthropic(value: Option<&Value>) -> String {
    let raw = match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => text_of(arr),
        _ => String::new(),
    };
    agent_neutral(&raw)
}

fn image_part(block: &Value) -> Option<Value> {
    let s = block.get("source")?.as_object()?;
    let typ = s.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if typ == "base64" {
        let data = s.get("data").and_then(|v| v.as_str())?;
        if !data.is_empty() {
            let media = s
                .get("media_type")
                .and_then(|v| v.as_str())
                .filter(|m| !m.is_empty())
                .unwrap_or("image/png");
            return Some(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{media};base64,{data}") }
            }));
        }
    } else if typ == "url" {
        let url = s.get("url").and_then(|v| v.as_str())?;
        if !url.is_empty() {
            return Some(json!({ "type": "image_url", "image_url": { "url": url } }));
        }
    }
    None
}

fn result_content(block: &Value) -> Value {
    let mut parts = Vec::new();
    match block.get("content") {
        Some(Value::String(s)) => parts.push(Value::String(s.clone())),
        Some(Value::Array(arr)) => {
            for p in arr {
                match p.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                    "text" => {
                        if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                            parts.push(Value::String(t.to_string()));
                        }
                    }
                    // 只保留工具实际返回的内嵌图片。附件开关和文件名由组帧阶段统一处理。
                    "image" if p["source"]["type"] == "base64" => {
                        parts.push(image_part(p).unwrap_or_else(|| json!("[image]")));
                    }
                    "image" => parts.push(json!("[image]")),
                    "tool_reference" => {
                        if let Some(n) = p.get("tool_name").and_then(|v| v.as_str()) {
                            parts.push(Value::String(format!("Tool loaded: {n}")));
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let starts_with_error = parts
        .first()
        .and_then(Value::as_str)
        .and_then(|text| text.get(..5))
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("error"));
    let add_error = block["is_error"] == true && !starts_with_error;
    // content_text 会直接拼接各段，因此图片两侧也要保留原来的换行。
    let mut text = if add_error {
        "Error: ".to_owned()
    } else {
        String::new()
    };
    let mut content = Vec::new();
    for (index, part) in parts.into_iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        if let Value::String(t) = part {
            text.push_str(&t);
        } else {
            if !text.is_empty() {
                content.push(json!({"type":"text","text":text}));
                text.clear();
            }
            content.push(part);
        }
    }
    if add_error {
        text.truncate(text.trim_end().len());
    }
    if content.is_empty() {
        return Value::String(text);
    }
    if !text.is_empty() {
        content.push(json!({"type":"text","text":text}));
    }
    Value::Array(content)
}

fn convert_messages(list: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for m in list {
        let blocks: Vec<Value> = match m.get("content") {
            Some(Value::String(s)) => vec![json!({ "type": "text", "text": s })],
            Some(Value::Array(arr)) => arr.clone(),
            _ => Vec::new(),
        };
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
        if role == "assistant" {
            let text = text_of(&blocks);
            let calls: Vec<Value> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_use"))
                .map(|b| {
                    let id = b.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                    json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": serde_json::to_string(&input).unwrap_or_else(|_| "{}".into())
                        }
                    })
                })
                .collect();
            if text.is_empty() && calls.is_empty() {
                continue;
            }
            let mut msg = json!({
                "role": "assistant",
                "content": if text.is_empty() { Value::Null } else { json!(text) },
            });
            if !calls.is_empty() {
                msg["tool_calls"] = json!(calls);
            }
            out.push(msg);
            continue;
        }
        if role == "system" {
            let t = text_of(&blocks).trim().to_string();
            if !t.is_empty() {
                out.push(json!({ "role": "system", "content": t }));
            }
            continue;
        }
        for b in &blocks {
            if b.get("type").and_then(|v| v.as_str()) == Some("tool_result") {
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": b.get("tool_use_id").and_then(|v| v.as_str()).unwrap_or(""),
                    "content": result_content(b),
                    "is_error": b["is_error"].as_bool().unwrap_or(false),
                }));
            }
        }
        let mut parts = Vec::new();
        for b in &blocks {
            match b.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                "text" => {
                    if let Some(t) = b.get("text").and_then(|v| v.as_str()) {
                        parts.push(json!({ "type": "text", "text": t }));
                    }
                }
                "image" => {
                    parts.push(
                        image_part(b)
                            .unwrap_or_else(|| json!({ "type": "text", "text": "[image]" })),
                    );
                }
                "document" => {
                    let title = b.get("title").and_then(|v| v.as_str()).unwrap_or("");
                    let label = if title.is_empty() {
                        "[document]".to_string()
                    } else {
                        format!("[document {title}]")
                    };
                    parts.push(json!({ "type": "text", "text": label }));
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            let all_text = parts
                .iter()
                .all(|p| p.get("type").and_then(|v| v.as_str()) == Some("text"));
            let content = if all_text {
                json!(
                    parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(|v| v.as_str()))
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            } else {
                Value::Array(parts)
            };
            out.push(json!({ "role": "user", "content": content }));
        }
    }
    out
}

#[cfg(test)]
pub(crate) fn test_effort_from_body(body: &Value) -> Option<&str> {
    effort_from_body(body)
}

fn effort_from_body(body: &Value) -> Option<&str> {
    let thinking = &body["thinking"];
    let thinking_type = thinking["type"].as_str();
    if thinking_type == Some("disabled") {
        return Some("off");
    }

    if let Some(asked) = body
        .get("output_config")
        .and_then(|o| o.get("effort"))
        .and_then(|v| v.as_str())
        .filter(|value| !value.trim().is_empty())
    {
        return Some(asked);
    }
    if thinking_type != Some("enabled") {
        return None;
    }
    let budget = thinking.get("budget_tokens").and_then(|v| v.as_u64())?;
    if budget == 0 {
        return None;
    }
    Some(if budget < 4_000 {
        "low"
    } else if budget < 16_000 {
        "medium"
    } else if budget < 32_000 {
        "high"
    } else {
        "max"
    })
}

const STANDARD_WINDOW: u64 = 200_000;
const EXTENDED_WINDOW: u64 = 1_000_000;
const OUTPUT_RESERVE: u64 = 8_192;
const TOOL_RESULT_RESERVE: u64 = 8_192;

fn client_window(model: &str, headers: &HeaderMap) -> u64 {
    // 看客户端发来的模型名和 beta 标记，不能从 Quick 实际路由到的模型反推。
    // https://code.claude.com/docs/en/model-config#extended-context
    static NATIVE_1M: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?ix)
            (?:^|/)(?:(?:[a-z]+\.)?anthropic\.)?claude-
            (?:opus-4-[789]|(?:opus|sonnet|fable)-5(?:-[0-9])?|haiku-5-5)
            (?:-[0-9]{8})?(?:-v[0-9]+(?::[0-9]+)?)?$",
        )
        .unwrap()
    });
    let model = model.trim();
    let extended = model.to_ascii_lowercase().ends_with("[1m]")
        || NATIVE_1M.is_match(model)
        || headers
            .get_all("anthropic-beta")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .any(|flag| flag.trim().eq_ignore_ascii_case("context-1m-2025-08-07"));
    if extended {
        EXTENDED_WINDOW
    } else {
        STANDARD_WINDOW
    }
}

#[derive(Clone, Copy)]
struct ClientContext {
    estimated_input: u64,
    window: u64,
    reserve: u64,
}

impl ClientContext {
    fn new(body: &Value, headers: &HeaderMap, chat: &Value) -> Self {
        let output = body["max_tokens"]
            .as_u64()
            .unwrap_or(OUTPUT_RESERVE)
            .min(OUTPUT_RESERVE);
        let tools = chat["tools"].is_array() && chat["tool_choice"] != "none";
        Self {
            // 使用原请求，续接、转附件和裁剪均不会缩小客户端历史。
            estimated_input: estimated_input_tokens(body),
            window: client_window(body["model"].as_str().unwrap_or(""), headers),
            reserve: output + if tools { TOOL_RESULT_RESERVE } else { 0 },
        }
    }

    fn reported_input(self, usage: &NormalizedUsage) -> u64 {
        // 只比较同一次模型调用上报的用量和窗口。两端输入都不含另报的本轮输出。
        let Some((used, window)) = usage
            .context
            .and_then(|c| c.used_tokens.zip(c.window_tokens))
        else {
            return self
                .estimated_input
                .min(usage.prompt_tokens)
                .min(self.window);
        };
        let client_free = self.window.saturating_sub(self.estimated_input);
        let quick_free = window.get().saturating_sub(used);
        let remaining = client_free.min(quick_free).saturating_sub(self.reserve);
        self.window - remaining
    }
}

pub struct AnthropicRequest {
    pub chat: Value,
    pub conversation: String,
    pub model: String,
    pub thinking: bool,
    context: ClientContext,
}

pub fn to_chat(body: &Value) -> AnthropicRequest {
    to_chat_with_headers(body, &HeaderMap::new())
}

pub(super) fn to_chat_with_headers(body: &Value, headers: &HeaderMap) -> AnthropicRequest {
    let sys = system_from_anthropic(body.get("system"));
    let mut msgs = Vec::new();
    if !sys.is_empty() {
        msgs.push(json!({ "role": "system", "content": sys }));
    }
    if let Some(arr) = body.get("messages").and_then(|v| v.as_array()) {
        msgs.extend(convert_messages(arr));
    }

    let mut chat = json!({
        "model": body.get("model").cloned().unwrap_or(json!("")),
        "messages": msgs,
        "stream": body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false),
        "stream_options": { "include_usage": true },
    });

    if let Some(tools_arr) = body.get("tools").and_then(|v| v.as_array()) {
        // Quick 没有原生工具搜索，直接加载本轮允许直接调用的工具定义。
        let converted: Vec<Value> = tools_arr
            .iter()
            .filter(|t| {
                t.get("name").and_then(|v| v.as_str()).is_some()
                    && t.get("input_schema").is_some()
                    && t.get("allowed_callers").is_none_or(|callers| {
                        callers
                            .as_array()
                            .is_some_and(|list| list.iter().any(|v| v == "direct"))
                    })
            })
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t["name"],
                        "description": t.get("description").cloned().unwrap_or(json!("")),
                        "parameters": t["input_schema"],
                    }
                })
            })
            .collect();
        if !converted.is_empty() {
            chat["tools"] = Value::Array(converted);
        }
    }

    if let Some(tc) = body.get("tool_choice") {
        match tc.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "any" => chat["tool_choice"] = json!("required"),
            "none" => chat["tool_choice"] = json!("none"),
            "tool" => {
                if let Some(name) = tc.get("name").and_then(|v| v.as_str()) {
                    chat["tool_choice"] =
                        json!({ "type": "function", "function": { "name": name } });
                }
            }
            _ => {}
        }
        if tc
            .get("disable_parallel_tool_use")
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            chat["parallel_tool_calls"] = json!(false);
        }
    }

    if let Some(eff) = effort_from_body(body) {
        chat["reasoning_effort"] = json!(eff);
    }

    let conversation = body
        .get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let thinking_type = body
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let thinking_display = body
        .get("thinking")
        .and_then(|t| t.get("display"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let thinking = matches!(thinking_type, "enabled" | "adaptive") && thinking_display != "omitted";

    AnthropicRequest {
        context: ClientContext::new(body, headers, &chat),
        chat,
        conversation,
        model: body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        thinking,
    }
}

fn usage_json(u: &NormalizedUsage, context: ClientContext) -> Value {
    // 只调整 Messages 返回值，预留空间不算缓存命中，也不写入网关用量。
    let total = context.reported_input(u);
    let cached = u.cached_tokens.min(
        total
            .min(context.estimated_input)
            .saturating_sub(u.input_non_cached()),
    );
    json!({
        "input_tokens": total - cached,
        "output_tokens": u.completion_tokens,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": cached,
    })
}

fn parsed_object(args: &str) -> Value {
    serde_json::from_str::<Value>(args)
        .ok()
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}))
}

/// 按 JSON 大小估算输入（O(节点数)，不复制正文或解码图片）。
fn approx_json_bytes(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(b) => {
            if *b {
                4
            } else {
                5
            }
        }
        Value::Number(_) => 8,
        Value::String(s) => s.len() + 2,
        Value::Array(items) => {
            2 + items.len().saturating_sub(1) + items.iter().map(approx_json_bytes).sum::<usize>()
        }
        Value::Object(map) if value["type"] == "image" && map.contains_key("source") => {
            // 按高分辨率图片的视觉 Token 上限预留，避免把 base64 当成聊天正文。
            4_784 * 4
        }
        Value::Object(map) => {
            2 + map.len().saturating_sub(1)
                + map
                    .iter()
                    .map(|(k, v)| k.len() + 3 + approx_json_bytes(v))
                    .sum::<usize>()
        }
    }
}

fn estimated_input_tokens(body: &Value) -> u64 {
    let sys = body.get("system").map_or(2, approx_json_bytes);
    let msgs = body.get("messages").map_or(2, approx_json_bytes);
    let tools = body.get("tools").map_or(2, approx_json_bytes);
    (4 + sys + msgs + tools).div_ceil(4).max(1) as u64
}

pub fn count_tokens(body: &Value) -> Response {
    axum::Json(json!({ "input_tokens": estimated_input_tokens(body) })).into_response()
}

pub fn from_chat_output(
    output: ChatOutput,
    req: &AnthropicRequest,
    on_done: impl FnOnce(Result<NormalizedUsage, ChatFailure>) + Send + 'static,
) -> Response {
    let msg_id = format!("msg_{}", Uuid::new_v4().simple());
    let model = req.model.clone();
    let show_thinking = req.thinking;
    let context = req.context;

    match output {
        ChatOutput::Completed(res) => {
            let mut content = Vec::new();
            if show_thinking && !res.reasoning.is_empty() {
                content.push(
                    json!({ "type": "thinking", "thinking": res.reasoning, "signature": "" }),
                );
            }
            if !res.text.is_empty() {
                content.push(json!({ "type": "text", "text": res.text }));
            }
            for c in &res.tool_calls {
                content.push(json!({
                    "type": "tool_use",
                    "id": c.id,
                    "name": c.name,
                    "input": parsed_object(&c.arguments),
                }));
            }
            let stop_reason = if res.tool_calls.is_empty() {
                "end_turn"
            } else {
                "tool_use"
            };
            let usage = usage_json(&res.usage, context);
            on_done(Ok(res.usage));
            axum::Json(json!({
                "id": msg_id,
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": content,
                "stop_reason": stop_reason,
                "stop_sequence": Value::Null,
                "usage": usage,
            }))
            .into_response()
        }
        ChatOutput::Stream(mut started) => {
            let (tx, rx) = mpsc::unbounded_channel::<Result<Event, Infallible>>();
            let ping = Event::default().event("ping").data(r#"{"type":"ping"}"#);
            let keep_alive = KeepAlive::new()
                .interval(Duration::from_secs(10))
                .event(ping.clone());
            tokio::spawn(async move {
                let send = |event: &str, data: &Value| {
                    let _ = tx.send(Ok(Event::default().event(event).data(data.to_string())));
                };

                send(
                    "message_start",
                    &json!({
                        "type": "message_start",
                        "message": {
                            "id": msg_id,
                            "type": "message",
                            "role": "assistant",
                            "model": model,
                            "content": [],
                            "stop_reason": Value::Null,
                            "stop_sequence": Value::Null,
                            "usage": { "input_tokens": 0, "output_tokens": 0, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0 }
                        }
                    }),
                );
                let _ = tx.send(Ok(ping));

                let mut index: i32 = -1;
                let mut open: &'static str = "";
                let mut calls = 0usize;

                let close_block = |open: &mut &'static str, index: i32| {
                    if open.is_empty() {
                        return;
                    }
                    if *open == "thinking" {
                        send(
                            "content_block_delta",
                            &json!({ "type": "content_block_delta", "index": index, "delta": { "type": "signature_delta", "signature": "" } }),
                        );
                    }
                    send(
                        "content_block_stop",
                        &json!({ "type": "content_block_stop", "index": index }),
                    );
                    *open = "";
                };

                let open_block = |open: &mut &'static str,
                                  index: &mut i32,
                                  kind: &'static str,
                                  content_block: Value| {
                    if *open == kind && kind != "tool_use" {
                        return;
                    }
                    close_block(open, *index);
                    *open = kind;
                    *index += 1;
                    send(
                        "content_block_start",
                        &json!({ "type": "content_block_start", "index": *index, "content_block": content_block }),
                    );
                };

                let outcome = loop {
                    let Some(ev) = started.rx.recv().await else {
                        break Err(ChatFailure::incomplete());
                    };
                    match ev {
                        TurnEvent::Reasoning(r) => {
                            if !show_thinking {
                                continue;
                            }
                            open_block(
                                &mut open,
                                &mut index,
                                "thinking",
                                json!({ "type": "thinking", "thinking": "", "signature": "" }),
                            );
                            send(
                                "content_block_delta",
                                &json!({ "type": "content_block_delta", "index": index, "delta": { "type": "thinking_delta", "thinking": r } }),
                            );
                        }
                        TurnEvent::Text(t) => {
                            open_block(
                                &mut open,
                                &mut index,
                                "text",
                                json!({ "type": "text", "text": "" }),
                            );
                            send(
                                "content_block_delta",
                                &json!({ "type": "content_block_delta", "index": index, "delta": { "type": "text_delta", "text": t } }),
                            );
                        }
                        TurnEvent::Tool(c) => {
                            calls += 1;
                            open_block(
                                &mut open,
                                &mut index,
                                "tool_use",
                                json!({ "type": "tool_use", "id": c.id, "name": c.name, "input": {} }),
                            );
                            let partial = serde_json::to_string(&parsed_object(&c.arguments))
                                .unwrap_or_else(|_| "{}".into());
                            send(
                                "content_block_delta",
                                &json!({ "type": "content_block_delta", "index": index, "delta": { "type": "input_json_delta", "partial_json": partial } }),
                            );
                        }
                        TurnEvent::Error(failure) => break Err(failure),
                        TurnEvent::Done(u) => {
                            close_block(&mut open, index);
                            let stop_reason = if calls > 0 { "tool_use" } else { "end_turn" };
                            send(
                                "message_delta",
                                &json!({
                                    "type": "message_delta",
                                    "delta": { "stop_reason": stop_reason, "stop_sequence": Value::Null },
                                    "usage": usage_json(&u, context),
                                }),
                            );
                            send("message_stop", &json!({ "type": "message_stop" }));
                            break Ok(u);
                        }
                    }
                };
                if let Err(failure) = &outcome {
                    close_block(&mut open, index);
                    send(
                        "error",
                        &json!({ "type": "error", "error": { "type": error_type(failure.status), "message": failure.message } }),
                    );
                }
                on_done(outcome);
            });

            (
                [
                    (header::CONTENT_TYPE, "text/event-stream; charset=utf-8"),
                    (HeaderName::from_static("x-accel-buffering"), "no"),
                ],
                Sse::new(UnboundedReceiverStream::new(rx)).keep_alive(keep_alive),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::StartedStream;
    use futures_util::StreamExt;

    #[test]
    fn window_follows_the_requested_model_and_beta_flags() {
        let mut headers = HeaderMap::new();
        for id in [
            "smart",
            "ark-code-latest",
            "claude-opus-bridge",
            "claude-sonnet-4-6",
            "claude-haiku-4-5-20251001",
        ] {
            assert_eq!(client_window(id, &headers), 200_000, "{id}");
        }
        for id in [
            "smart[1M]",
            "claude-opus-4-7",
            "us.anthropic.claude-opus-5-5",
            "claude-sonnet-5",
            "claude-haiku-5-5",
        ] {
            assert_eq!(client_window(id, &headers), 1_000_000, "{id}");
        }
        headers.append(
            "anthropic-beta",
            "no-context-1m-2025-08-07".parse().unwrap(),
        );
        assert_eq!(client_window("smart", &headers), 200_000);
        headers.append(
            "anthropic-beta",
            "other, Context-1M-2025-08-07".parse().unwrap(),
        );
        assert_eq!(client_window("smart", &headers), 1_000_000);
    }

    #[test]
    fn reserve_uses_the_output_cap_and_only_callable_tools() {
        let mut body = json!({"max_tokens":1});
        assert_eq!(to_chat(&body).context.reserve, 1);
        body["max_tokens"] = json!(64_000);
        assert_eq!(to_chat(&body).context.reserve, 8192);
        body["tools"] = json!([{"name":"Read","input_schema":{"type":"object"}}]);
        assert_eq!(to_chat(&body).context.reserve, 16_384);
        body["tool_choice"] = json!({"type":"none"});
        assert_eq!(to_chat(&body).context.reserve, 8192);
        body["tool_choice"] = json!({"type":"auto"});
        body["tools"][0]["allowed_callers"] = json!(["code_execution_20260120"]);
        assert_eq!(to_chat(&body).context.reserve, 8192);
    }

    #[test]
    fn smaller_remaining_window_wins_and_exhausted_windows_saturate() {
        use crate::upstream::ContextUsage;
        use std::num::NonZeroU64;
        let context = ClientContext {
            estimated_input: 90_000,
            window: 200_000,
            reserve: 16_384,
        };
        let usage = |used_tokens: Option<u64>, window| NormalizedUsage {
            prompt_tokens: used_tokens.unwrap_or(90_000),
            completion_tokens: 128,
            context: Some(ContextUsage {
                used_tokens,
                window_tokens: NonZeroU64::new(window),
            }),
            ..Default::default()
        };
        assert_eq!(
            context.reported_input(&usage(Some(130_000), 1_000_000)),
            106_384
        );
        assert_eq!(
            context.reported_input(&usage(Some(950_000), 1_000_000)),
            166_384
        );
        assert_eq!(
            context.reported_input(&usage(Some(180_000), 200_000)),
            196_384
        );
        for used in [190_000, 200_000, u64::MAX] {
            assert_eq!(context.reported_input(&usage(Some(used), 200_000)), 200_000);
        }
        let full = ClientContext {
            estimated_input: 300_000,
            ..context
        };
        assert_eq!(
            full.reported_input(&usage(Some(100_000), 1_000_000)),
            200_000
        );
        // 缺少实测值或窗口时，不使用先前请求的容量或自行猜测上限。
        assert_eq!(context.reported_input(&usage(None, 1_000_000)), 90_000);
        assert_eq!(context.reported_input(&usage(Some(190_000), 0)), 90_000);
    }

    #[test]
    fn client_input_tracks_history_and_does_not_inflate_smaller_usage() {
        let body = json!({
            "system": "s".repeat(400),
            "messages": [
                {"role":"user","content":"a".repeat(4000)},
                {"role":"assistant","content":"Ready"},
                {"role":"user","content":"Continue"}
            ],
            "tools": [{"name":"Read","description":"t".repeat(800),"input_schema":{"type":"object"}}]
        });
        let context = to_chat(&body).context;
        assert!((1300..1400).contains(&context.estimated_input));
        let measured = NormalizedUsage {
            prompt_tokens: 1000,
            cached_tokens: 900,
            completion_tokens: 23,
            ..Default::default()
        };
        assert_eq!(
            usage_json(&measured, context),
            json!({
                "input_tokens":100,"cache_read_input_tokens":900,
                "cache_creation_input_tokens":0,"output_tokens":23
            })
        );
        let compact = usage_json(
            &measured,
            ClientContext {
                estimated_input: 42,
                ..context
            },
        );
        assert_eq!(compact["input_tokens"], 42);
        assert_eq!(compact["cache_read_input_tokens"], 0);
        assert_eq!(compact["output_tokens"], 23);
        assert_eq!(
            usage_json(&NormalizedUsage::default(), context)["input_tokens"],
            0
        );
    }

    #[test]
    fn tool_screenshot_does_not_charge_the_encoded_text_as_context() {
        let image = json!({"type":"image","source":{
            "type":"base64","media_type":"image/png","data":"A".repeat(1_000_000)
        }});
        let body = json!({"messages":[{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"call","content":[image]}
        ]}]});
        assert!((4784..4900).contains(&estimated_input_tokens(&body)));
    }

    #[tokio::test(start_paused = true)]
    async fn stream_keeps_the_client_connected_until_output_arrives() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (done, outcome) = tokio::sync::oneshot::channel();
        let request = to_chat(&json!({"model": "claude-opus-bridge", "stream": true}));
        let stream = ChatOutput::Stream(StartedStream {
            id: "fixture".into(),
            created: 0,
            model: "smart".into(),
            include_usage: true,
            rx,
        });
        let mut body = from_chat_output(stream, &request, move |result| {
            done.send(result).unwrap();
        })
        .into_body()
        .into_data_stream();

        let next = async |body: &mut axum::body::BodyDataStream| {
            // A client gives up if no bytes arrive within its read budget.
            tokio::time::timeout(Duration::from_secs(12), body.next())
                .await
                .expect("the gateway let the SSE connection go idle")
                .expect("the gateway closed the stream")
                .unwrap()
        };
        assert!(next(&mut body).await.starts_with(b"event: message_start"));
        for _ in 0..3 {
            tx.send(TurnEvent::Reasoning("hidden reasoning".into()))
                .unwrap();
            assert_eq!(
                next(&mut body).await,
                "event: ping\ndata: {\"type\":\"ping\"}\n\n"
            );
        }

        tx.send(TurnEvent::Text("Ready".into())).unwrap();
        tx.send(TurnEvent::Done(NormalizedUsage::default()))
            .unwrap();
        let mut remainder = Vec::new();
        while let Some(frame) = body.next().await {
            remainder.extend(frame.unwrap());
        }
        let remainder = String::from_utf8(remainder).unwrap();
        assert!(remainder.contains("Ready"));
        assert!(remainder.ends_with("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));
        assert!(outcome.await.unwrap().is_ok());
    }
}
