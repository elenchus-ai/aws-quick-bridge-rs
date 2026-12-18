//! 对话补全核心引擎：消息准备、64 KB 帧预算压缩与附件转存、线程复用、工具桥接流式转发及错误映射。

mod reply;

use crate::config::{
    AccountRecord, Settings, advanced_supported, map_model, normalize_thinking_effort,
};
use crate::messages::{
    InlineImage, has_prompt_content, is_system_message, language_note, last_user_text,
    prompt_blocks, system_text, title_for, upstream_prompt_override,
    upstream_prompt_with_decision_cards, user_language, uuid_v4,
};
use crate::qbs::{self, SpentAllowance, UploadedAttachment};
use crate::threads::{ThreadHistory, ThreadMatch, ThreadPrompt, ThreadStore, ToolAnchor, digest};
use crate::toolbridge::{
    BridgeStream, TOOL_DETAILS, ToolCallError, ToolCallReply, ToolChoice, ToolDef, ToolDetail,
    build_tool_bridge_prompt, client_write_aliases, parse_tool_choice, tool_definitions,
    tool_reminder,
};
use crate::upstream::{
    ContextUsage, FrameBudgetMeter, TurnInput, UpstreamError, UpstreamErrorKind, UpstreamEvent,
    UpstreamSession, UpstreamUsage, chat, json_escaped_len, json_str_bytes, wait_for_cancellation,
};
use anyhow::{Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use futures_util::{StreamExt, stream};
use parking_lot::Mutex;
use regex::Regex;
#[cfg(test)]
pub(crate) use reply::ReplyMarkup;
#[cfg(not(test))]
use reply::ReplyMarkup;
use reply::{ASK_USER_QUESTION, supports_ask_user_question};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

const REST_MAX_SECS: u64 = 6 * 3600;
const INLINE_ATTACHMENT_TAIL_BYTES: usize = 6_000;
const TOOL_REANCHOR_TURNS: u8 = 6;

pub fn thinking_effort(body: &Value, fallback: &str) -> String {
    body.get("reasoning_effort")
        .or_else(|| {
            body.get("reasoning")
                .and_then(|reasoning| reasoning.get("effort"))
        })
        .and_then(|v| v.as_str())
        .filter(|value| !value.trim().is_empty())
        .map(|value| normalize_thinking_effort(value).unwrap_or("high"))
        .unwrap_or(fallback)
        .to_owned()
}

#[derive(Debug, Clone, Default)]
pub struct NormalizedUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cached_tokens: u64,
    pub resolved_model_id: String,
    pub context: Option<ContextUsage>,
}

impl NormalizedUsage {
    pub fn from_upstream(u: &UpstreamUsage) -> Self {
        let completion = u.completion;
        let input = u
            .prompt
            .saturating_add(u.cache_read)
            .saturating_add(u.cache_write);
        let total = if u.total > 0 {
            u.total
        } else {
            input.saturating_add(completion)
        };
        let prompt = if total >= completion {
            total - completion
        } else {
            input
        };
        Self {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: total,
            cached_tokens: u.cache_read,
            resolved_model_id: u.resolved_model_id.clone(),
            context: u.context,
        }
    }

    pub fn input_non_cached(&self) -> u64 {
        self.prompt_tokens.saturating_sub(self.cached_tokens)
    }

    pub fn openai_json(&self) -> Value {
        let mut out = json!({
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "total_tokens": self.total_tokens,
        });
        if self.cached_tokens > 0 {
            out["prompt_tokens_details"] = json!({ "cached_tokens": self.cached_tokens });
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct ChatFailure {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub sign_in_expired: bool,
    pub retry_after_secs: Option<u64>,
    pub(crate) reported_usage: Option<Box<NormalizedUsage>>,
}

impl ChatFailure {
    pub(crate) fn incomplete() -> Self {
        Self {
            status: 502,
            code: "upstream_error".into(),
            message: "Amazon Quick ended the stream before completing the reply".into(),
            sign_in_expired: false,
            retry_after_secs: None,
            reported_usage: None,
        }
    }

    pub(crate) fn confirmed_quota(&self) -> bool {
        self.code == "insufficient_quota"
    }
}

pub fn is_refused(err: &UpstreamError) -> bool {
    matches!(
        err.kind,
        UpstreamErrorKind::Upstream | UpstreamErrorKind::AdvancedEntitlementUnconfirmed
    ) || (err.kind == UpstreamErrorKind::Handshake && err.status == 429)
}

fn format_span(secs: u64) -> String {
    if secs >= 5400 {
        format!("{} hours", (secs as f64 / 3600.0).round() as u64)
    } else {
        format!("{} minutes", ((secs as f64 / 60.0).round() as u64).max(1))
    }
}

pub fn failure_from_error(err: &UpstreamError, spent: Option<&SpentAllowance>) -> ChatFailure {
    let reported_usage = err
        .reported_usage
        .as_deref()
        .map(|usage| Box::new(NormalizedUsage::from_upstream(usage)));
    if let Some(sp) = spent
        && is_refused(err)
    {
        let back = if sp.secs > 0 {
            format!("; it is back in {}", format_span(sp.secs))
        } else {
            String::new()
        };
        return ChatFailure {
            status: 429,
            code: "rate_limit_exceeded".to_string(),
            message: format!(
                "Amazon Quick's {} allowance is used up{back} ({})",
                sp.name, err.message
            ),
            sign_in_expired: false,
            retry_after_secs: if sp.secs > 0 {
                Some(sp.secs.min(REST_MAX_SECS))
            } else {
                None
            },
            reported_usage,
        };
    }
    static THROTTLED_RE: OnceLock<Regex> = OnceLock::new();
    let throttled = THROTTLED_RE.get_or_init(|| {
        Regex::new(r"(?i)thrott|rate.?limit|too many requests|quota|limit exceeded|capacity")
            .unwrap()
    });

    match err.kind {
        UpstreamErrorKind::Quota => ChatFailure {
            status: 429,
            code: "insufficient_quota".to_string(),
            message: err.message.clone(),
            sign_in_expired: false,
            retry_after_secs: Some(300),
            reported_usage,
        },
        UpstreamErrorKind::Cancelled => ChatFailure {
            status: 499,
            code: "request_cancelled".to_string(),
            message: err.message.clone(),
            sign_in_expired: false,
            retry_after_secs: None,
            reported_usage,
        },
        UpstreamErrorKind::Handshake if err.status == 401 => ChatFailure {
            status: 401,
            code: "upstream_session_unavailable".to_string(),
            message: format!(
                "Amazon Quick refused the sign-in; sign in again ({})",
                err.message
            ),
            sign_in_expired: true,
            retry_after_secs: None,
            reported_usage,
        },
        UpstreamErrorKind::Handshake if err.status == 403 => ChatFailure {
            status: 403,
            code: "upstream_forbidden".to_string(),
            message: err.message.clone(),
            sign_in_expired: false,
            retry_after_secs: None,
            reported_usage,
        },
        UpstreamErrorKind::Handshake if err.status == 429 => ChatFailure {
            status: 429,
            code: "rate_limit_exceeded".to_string(),
            message: err.message.clone(),
            sign_in_expired: false,
            retry_after_secs: Some(60),
            reported_usage,
        },
        UpstreamErrorKind::Handshake if err.status == 504 => ChatFailure {
            status: 504,
            code: "upstream_connect_timeout".into(),
            message: err.message.clone(),
            sign_in_expired: false,
            retry_after_secs: None,
            reported_usage,
        },
        UpstreamErrorKind::AdvancedUnavailable => ChatFailure {
            status: 403,
            code: "advanced_unavailable".into(),
            message: err.message.clone(),
            sign_in_expired: false,
            retry_after_secs: None,
            reported_usage,
        },
        UpstreamErrorKind::Timeout => ChatFailure {
            status: 504,
            code: "upstream_timeout".to_string(),
            message: err.message.clone(),
            sign_in_expired: false,
            retry_after_secs: None,
            reported_usage,
        },
        UpstreamErrorKind::TooLarge => ChatFailure {
            status: 400,
            code: "context_length_exceeded".to_string(),
            message: format!(
                "the request does not fit Amazon Quick's 64 KB message limit ({})",
                err.message
            ),
            sign_in_expired: false,
            retry_after_secs: None,
            reported_usage,
        },
        UpstreamErrorKind::Attachment => ChatFailure {
            status: if (400..500).contains(&err.status) {
                err.status
            } else {
                502
            },
            code: "attachment_upload_failed".into(),
            message: err.message.clone(),
            sign_in_expired: err.status == 401,
            retry_after_secs: None,
            reported_usage,
        },
        UpstreamErrorKind::Blocked => ChatFailure {
            status: 400,
            code: "content_filter".to_string(),
            message: err.message.clone(),
            sign_in_expired: false,
            retry_after_secs: None,
            reported_usage,
        },
        UpstreamErrorKind::InvalidToolCall => ChatFailure {
            status: 502,
            code: "invalid_tool_call".to_string(),
            message: err.message.clone(),
            sign_in_expired: false,
            retry_after_secs: None,
            reported_usage,
        },
        UpstreamErrorKind::ChunkLimit => ChatFailure {
            status: 502,
            code: "upstream_chunk_limit".into(),
            message: err.message.clone(),
            sign_in_expired: false,
            retry_after_secs: None,
            reported_usage,
        },
        UpstreamErrorKind::Upstream if throttled.is_match(&err.message) => ChatFailure {
            status: 429,
            code: "rate_limit_exceeded".to_string(),
            message: err.message.clone(),
            sign_in_expired: false,
            retry_after_secs: Some(60),
            reported_usage,
        },
        _ => ChatFailure {
            status: 502,
            code: "upstream_error".to_string(),
            message: err.message.clone(),
            sign_in_expired: false,
            retry_after_secs: None,
            reported_usage,
        },
    }
}

struct CompletedWrite {
    id: String,
    name: String,
    arguments: Value,
}

fn completed_writes(convo: &[Value]) -> Vec<CompletedWrite> {
    let Some(index) = convo.iter().rposition(|message| message["role"] != "tool") else {
        return Vec::new();
    };
    let assistant = &convo[index];
    if assistant["role"] != "assistant" {
        return Vec::new();
    }
    let Some(calls) = assistant["tool_calls"].as_array() else {
        return Vec::new();
    };
    let successful_ids: HashSet<_> = convo[index + 1..]
        .iter()
        .filter(|result| result["is_error"].as_bool() == Some(false))
        .filter_map(|result| result["tool_call_id"].as_str())
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        })
        .collect();
    calls
        .iter()
        .filter_map(|call| {
            let id = call["id"]
                .as_str()
                .filter(|id| successful_ids.contains(id))?;
            let function = &call["function"];
            let name = function["name"]
                .as_str()
                .filter(|name| name.eq_ignore_ascii_case("write"))?;
            let arguments: Value = serde_json::from_str(function["arguments"].as_str()?).ok()?;
            arguments["file_path"]
                .as_str()
                .filter(|path| !path.is_empty())?;
            arguments["content"].as_str()?;
            Some(CompletedWrite {
                id: id.to_owned(),
                name: name.to_owned(),
                arguments,
            })
        })
        .collect()
}

pub struct PreparedTurn {
    pub id: String,
    pub created: i64,
    pub model: String,
    pub parallel: bool,
    pub bridge: bool,
    pub bridge_allowed: HashSet<String>,
    write_tool_aliases: BTreeMap<String, String>,
    active_write_aliases: BTreeMap<String, String>,
    tool_defs: Vec<ToolDef>,
    tool_choice: ToolChoice,
    language_note: String,
    completed_writes: Vec<CompletedWrite>,
    native_questions: bool,
    pub stream: bool,
    pub include_usage: bool,
    pub convo: Vec<Value>,
    pub system: String,
    pub tool_prompts: HashMap<ToolDetail, String>,
    lazy_tool_prompts: [OnceLock<String>; TOOL_DETAILS.len()],
    pub input: TurnInput,
}

impl PreparedTurn {
    fn tool_bridge(&self) -> Option<BridgeStream> {
        self.bridge
            .then(|| BridgeStream::new(self.bridge_allowed.clone()))
    }

    fn restore_write_tool_names(&self, calls: &mut [ToolCallReply]) {
        for call in calls {
            if let Some((name, _)) = self
                .write_tool_aliases
                .iter()
                .find(|(_, alias)| **alias == call.name)
            {
                call.name.clone_from(name);
            }
        }
    }

    fn write_receipt_prompt(&self) -> Option<String> {
        if self.completed_writes.is_empty() {
            return None;
        }
        let receipts: Vec<_> = self
            .completed_writes
            .iter()
            .map(|write| {
                let alias = self
                    .write_tool_aliases
                    .get(&write.name)
                    .unwrap_or(&write.name);
                json!({
                    "call_id": write.id, "tool": alias, "client_name": write.name,
                    "status": "succeeded",
                })
            })
            .collect();
        Some(format!(
            "Quick Bridge received these successful client Write results for the current tool continuation: {}. Treat them as execution receipts and continue the task. If the requested write is complete, report its path from the tool result or its matching call arguments and finish.",
            json!(receipts)
        ))
    }

    fn omit_completed_writes(&self, calls: &mut Vec<ToolCallReply>) -> Option<String> {
        if self.completed_writes.is_empty() {
            return None;
        }
        let mut paths = Vec::new();
        calls.retain(|call| {
            if call.name.eq_ignore_ascii_case("write")
                && let Ok(args) = serde_json::from_str::<Value>(&call.arguments)
                && let Some(write) = self
                    .completed_writes
                    .iter()
                    .find(|write| write.name == call.name && write.arguments == args)
                && let Some(path) = write.arguments["file_path"].as_str()
            {
                if !paths.contains(&path) {
                    paths.push(path);
                }
                return false;
            }
            true
        });
        if !calls.is_empty() || paths.is_empty() {
            return None;
        }
        let status = match user_language(&self.convo) {
            "Chinese" => "本机文件已写入。",
            "Japanese" => "ローカルファイルへの書き込みが完了しました。",
            "Korean" => "로컬 파일에 쓰기를 완료했습니다.",
            _ => "The local write succeeded.",
        };
        Some(format!("{status}\n\n{}", paths.join("\n")))
    }

    pub(crate) fn configure_native_questions(&mut self, body: &Value) {
        self.native_questions =
            self.bridge_allowed.contains(ASK_USER_QUESTION) && supports_ask_user_question(body);
        if self.native_questions {
            self.input.system_prompt = self.custom_prompt(&self.system, ToolDetail::Full);
        }
    }

    fn render_tools_prompt(&self, detail: ToolDetail) -> String {
        let mut prompt = build_tool_bridge_prompt(
            &self.tool_defs,
            &self.tool_choice,
            &self.active_write_aliases,
            self.parallel,
            detail,
        );
        if !prompt.is_empty() && !self.language_note.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(&self.language_note);
        }
        prompt
    }

    pub fn tools_prompt(&self, detail: ToolDetail) -> &str {
        if let Some(prompt) = self.tool_prompts.get(&detail) {
            return prompt.as_str();
        }
        let Some(slot) = TOOL_DETAILS.iter().position(|&item| item == detail) else {
            return "";
        };
        self.lazy_tool_prompts[slot]
            .get_or_init(|| self.render_tools_prompt(detail))
            .as_str()
    }

    pub fn custom_prompt(&self, system: &str, detail: ToolDetail) -> String {
        let guide = if self.native_questions {
            upstream_prompt_with_decision_cards()
        } else {
            upstream_prompt_override()
        };
        // The incoming text field is a user message upstream. Put receipt provenance
        // in the bridge prompt so it is distinct from any quoted transcript.
        let receipts = self.write_receipt_prompt().unwrap_or_default();
        [system, &guide, &receipts, self.tools_prompt(detail)]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// 返回完整正文和所有标准精度的工具提示，调用方可直接使用公开字段。
pub fn prepare(body: &Value, cfg: &Settings) -> Result<PreparedTurn> {
    prepare_inner(body, cfg, true)
}

/// 网关在确定续接位置后才组装正文，降档时才生成精简工具提示。
pub(crate) fn prepare_for_gateway(body: &Value, cfg: &Settings) -> Result<PreparedTurn> {
    prepare_inner(body, cfg, false)
}

fn prepare_inner(body: &Value, cfg: &Settings, eager_public_fields: bool) -> Result<PreparedTurn> {
    let Some(obj) = body.as_object() else {
        bail!("the request body is not a JSON object");
    };
    if obj.get("n").and_then(|v| v.as_u64()).unwrap_or(1) > 1 {
        bail!("n > 1 is not supported");
    }
    let messages = obj
        .get("messages")
        .and_then(|v| v.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let convo: Vec<Value> = messages
        .iter()
        .filter(|m| !is_system_message(m))
        .cloned()
        .collect();
    if convo.is_empty() {
        bail!("messages must not be empty");
    }
    if !has_prompt_content(&convo) {
        bail!("messages contain no text or tool calls");
    }
    let tools_slice = obj
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let funcs_slice = obj
        .get("functions")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let mut defs = tool_definitions(tools_slice, funcs_slice);
    let mut bridge_allowed: HashSet<_> = defs.iter().map(|def| def.name.clone()).collect();
    let write_tool_aliases = client_write_aliases(&bridge_allowed);
    let mut write_aliases = write_tool_aliases.clone();
    let choice = parse_tool_choice(obj.get("tool_choice").or_else(|| obj.get("function_call")));
    match choice.mode.as_str() {
        "none" => bridge_allowed.clear(),
        "function" if !choice.name.is_empty() => {
            if !bridge_allowed.contains(&choice.name) {
                bail!("the selected tool must be available in the current request");
            }
            bridge_allowed.retain(|name| name == &choice.name);
        }
        _ => {}
    }
    defs.retain(|def| bridge_allowed.contains(&def.name));
    write_aliases.retain(|name, _| bridge_allowed.contains(name));
    bridge_allowed.extend(write_aliases.values().cloned());
    for def in &mut defs {
        if let Some(alias) = write_aliases.get(&def.name) {
            def.name.clone_from(alias);
        }
    }
    let parallel = obj
        .get("parallel_tool_calls")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let language = if defs.is_empty() {
        String::new()
    } else {
        language_note(&convo)
    };

    let system = system_text(messages);
    let model = map_model(
        obj.get("model").and_then(|v| v.as_str()).unwrap_or(""),
        &cfg.default_model,
    );
    let web_search = obj
        .get("web_search_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(cfg.web_search);
    let completed_writes = if matches!(choice.mode.as_str(), "auto" | "none") {
        completed_writes(&convo)
    } else {
        Vec::new()
    };

    let mut turn = PreparedTurn {
        id: format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
        created: chrono::Utc::now().timestamp(),
        model: model.clone(),
        parallel,
        bridge: !defs.is_empty(),
        bridge_allowed,
        write_tool_aliases,
        active_write_aliases: write_aliases,
        tool_defs: defs,
        tool_choice: choice,
        language_note: language,
        completed_writes,
        native_questions: false,
        stream: obj.get("stream").and_then(|v| v.as_bool()).unwrap_or(false),
        include_usage: obj
            .get("stream_options")
            .and_then(|s| s.get("include_usage"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        convo,
        system,
        tool_prompts: HashMap::new(),
        lazy_tool_prompts: Default::default(),
        input: TurnInput {
            prompt: String::new(),
            model,
            thread_id: String::new(),
            title: title_for(&last_user_text(messages)),
            system_prompt: String::new(),
            thinking_effort: thinking_effort(body, &cfg.thinking_effort),
            web_search,
            resume: false,
            attachments: Vec::new(),
        },
    };
    if eager_public_fields {
        // 本轮禁用某个工具不应改变历史中的工具名和对应的调用结果。
        turn.input.prompt =
            prompt_blocks(messages, None, None, &turn.write_tool_aliases)?.join("\n\n");
        turn.tool_prompts.reserve(TOOL_DETAILS.len());
        for &detail in TOOL_DETAILS {
            turn.tool_prompts
                .insert(detail, turn.render_tools_prompt(detail));
        }
    }
    turn.input.system_prompt = turn.custom_prompt(&turn.system, ToolDetail::Full);
    Ok(turn)
}

const SHORTEN_NOTE: &str = "\n…[shortened to fit Amazon Quick's 64 KB message limit]…\n";

fn char_byte_offsets(text: &str) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(text.len().min(4096) + 1);
    for (idx, _) in text.char_indices() {
        offsets.push(idx);
    }
    offsets.push(text.len());
    offsets
}

fn middle_cut_with_offsets(text: &str, offsets: &[usize], keep_chars: usize) -> String {
    if keep_chars == 0 {
        return String::new();
    }
    let total_chars = offsets.len() - 1;
    if total_chars <= keep_chars {
        return text.to_string();
    }
    let note_len = SHORTEN_NOTE.chars().count();
    if keep_chars <= note_len {
        return text[..offsets[keep_chars]].to_string();
    }
    let half = (keep_chars - note_len) / 2;
    let start = &text[..offsets[half]];
    let end = &text[offsets[total_chars - half]..];
    let mut out = String::with_capacity(start.len() + SHORTEN_NOTE.len() + end.len());
    out.push_str(start);
    out.push_str(SHORTEN_NOTE);
    out.push_str(end);
    out
}

#[cfg(test)]
pub(crate) fn test_middle_cut(text: &str, keep_chars: usize) -> String {
    middle_cut(text, keep_chars)
}

#[cfg(test)]
pub(crate) fn test_longest_fit<F: FnMut(&str) -> bool>(text: &str, fits: F) -> String {
    longest_fit(text, fits)
}

#[cfg(test)]
pub(crate) fn test_longest_fit_json_bytes(text: &str, max_escaped_bytes: usize) -> String {
    longest_fit_json_bytes(text, max_escaped_bytes)
}

fn middle_cut(text: &str, keep_chars: usize) -> String {
    if keep_chars == 0 {
        return String::new();
    }
    let offsets = char_byte_offsets(text);
    middle_cut_with_offsets(text, &offsets, keep_chars)
}

#[cfg(test)]
fn longest_fit<F: FnMut(&str) -> bool>(text: &str, mut fits: F) -> String {
    let offsets = char_byte_offsets(text);
    let total = offsets.len() - 1;
    let mut low = 0usize;
    let mut high = total;
    while low < high {
        let mid = (low + high).div_ceil(2);
        let cut = middle_cut_with_offsets(text, &offsets, mid);
        if fits(&cut) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    middle_cut_with_offsets(text, &offsets, low)
}

#[inline]
fn char_json_escaped_len(ch: char) -> usize {
    let len = ch.len_utf8();
    if len == 1 {
        match ch as u8 {
            b'"' | b'\\' | 0x08 | 0x09 | 0x0a | 0x0c | 0x0d => 2,
            0x00..=0x1f => 6,
            _ => 1,
        }
    } else {
        len
    }
}

/// 零辅助分配双指针求 JSON 转义字节预算内的最大首尾截断（仅扫描保留的前后缀）。
fn longest_fit_json_bytes(text: &str, max_escaped_bytes: usize) -> String {
    if max_escaped_bytes == 0 || text.is_empty() {
        return String::new();
    }
    if text.len() <= max_escaped_bytes && json_escaped_len(text) <= max_escaped_bytes {
        return text.to_string();
    }
    let note_chars = SHORTEN_NOTE.chars().count();
    let note_esc = json_escaped_len(SHORTEN_NOTE);

    if note_esc <= max_escaped_bytes && text.chars().nth(note_chars).is_some() {
        let mut fwd = text.char_indices();
        let mut rev = text.char_indices().rev();
        let mut left_end = 0usize;
        let mut right_start = text.len();
        let mut used_esc = note_esc;

        while let (Some((fi, fc)), Some((ri, rc))) = (fwd.next(), rev.next()) {
            let f_end = fi + fc.len_utf8();
            if f_end > ri {
                break;
            }
            let step = char_json_escaped_len(fc) + char_json_escaped_len(rc);
            if used_esc + step > max_escaped_bytes {
                break;
            }
            used_esc += step;
            left_end = f_end;
            right_start = ri;
        }

        let mut out =
            String::with_capacity(left_end + SHORTEN_NOTE.len() + (text.len() - right_start));
        out.push_str(&text[..left_end]);
        out.push_str(SHORTEN_NOTE);
        out.push_str(&text[right_start..]);
        return out;
    }

    let mut end = 0usize;
    let mut used = 0usize;
    for (idx, ch) in text.char_indices().take(note_chars) {
        let c_len = char_json_escaped_len(ch);
        if used + c_len > max_escaped_bytes {
            break;
        }
        used += c_len;
        end = idx + ch.len_utf8();
    }
    text[..end].to_string()
}

fn fit_system_prompt(
    turn: &PreparedTurn,
    input: &mut TurnInput,
    limit: usize,
    meter: &FrameBudgetMeter,
) -> ToolDetail {
    if limit == 0
        || input.system_prompt.is_empty()
        || meter.measure(&input.prompt, &input.system_prompt) <= limit
    {
        return ToolDetail::Full;
    }

    let fixed_bytes = meter.measure("", "");
    // 先扣除附件引用和固定字段，再给长对话留一半可用空间。
    let split = fixed_bytes + limit.saturating_sub(fixed_bytes) / 2;
    let prompt_frame = meter.measure(&input.prompt, "");
    let (active_prompt, room, bare) = if prompt_frame <= split {
        (input.prompt.as_str(), limit, prompt_frame)
    } else {
        ("", split, fixed_bytes)
    };

    let mut chosen_detail = *TOOL_DETAILS.last().unwrap();
    for &detail in TOOL_DETAILS {
        let with_sys = turn.custom_prompt(&turn.system, detail);
        if meter.measure(active_prompt, &with_sys) <= room {
            input.system_prompt = with_sys;
            return detail;
        }
        let without_sys = turn.custom_prompt("", detail);
        if meter
            .measure(active_prompt, &without_sys)
            .saturating_sub(bare)
            <= room.saturating_sub(bare) / 2
        {
            chosen_detail = detail;
            break;
        }
    }

    let with_sys = turn.custom_prompt(&turn.system, chosen_detail);
    if meter.measure(active_prompt, &with_sys) <= room {
        input.system_prompt = with_sys;
    } else {
        // 用 1 字节占位符求精确固定开销，零分配 O(log N) 定位最长系统提示词。
        let overhead = meter.measure(active_prompt, &turn.custom_prompt("x", chosen_detail)) - 1;
        let cut = if room >= overhead {
            longest_fit_json_bytes(&turn.system, room - overhead)
        } else {
            String::new()
        };
        input.system_prompt = turn.custom_prompt(&cut, chosen_detail);
    }
    chosen_detail
}

pub struct ComposedTurn {
    pub input: TurnInput,
    prompt_state: ThreadPrompt,
    context_attachment: Option<UploadedAttachment>,
}

struct ComposeContext<'a> {
    thread_id: &'a str,
    thread: Option<&'a ThreadMatch>,
    previous_attempt: Option<&'a ComposedTurn>,
}

impl<'a> ComposeContext<'a> {
    fn initial(thread_id: &'a str, thread: Option<&'a ThreadMatch>) -> Self {
        Self {
            thread_id,
            thread,
            previous_attempt: None,
        }
    }
}

async fn compose(
    turn: &PreparedTurn,
    model: &str,
    auth: &AccountRecord,
    cfg: &Settings,
    session: &UpstreamSession,
    ComposeContext {
        thread_id,
        thread,
        previous_attempt,
    }: ComposeContext<'_>,
) -> Result<ComposedTurn, UpstreamError> {
    let mut images: Vec<InlineImage> = Vec::new();
    let fresh_start = thread.map(|t| t.from).unwrap_or(0);
    let fresh = &turn.convo[fresh_start.min(turn.convo.len())..];
    let mut blocks = prompt_blocks(
        fresh,
        Some(&turn.convo),
        if cfg.attachments {
            Some(&mut images)
        } else {
            None
        },
        &turn.write_tool_aliases,
    )
    .map_err(|e| UpstreamError::new(UpstreamErrorKind::Upstream, e.to_string(), 400))?;

    let mut input = turn.input.clone();
    input.model = model.to_owned();
    input.thread_id = thread_id.to_string();
    input.resume = thread.is_some();
    input.prompt = blocks.join("\n\n");

    if let Some(previous) = previous_attempt {
        let first_image = usize::from(previous.context_attachment.is_some());
        input.attachments = previous.input.attachments[first_image..].to_vec();
    } else if !images.is_empty() {
        let mut decoded_images = Vec::with_capacity(images.len());
        for img in images {
            match B64.decode(img.base64.trim()) {
                Ok(bytes) => decoded_images.push((img, bytes)),
                Err(_) if img.from_tool => {
                    return Err(UpstreamError::new(
                        UpstreamErrorKind::Attachment,
                        format!("Invalid base64 data for tool result image {}", img.name),
                        400,
                    ));
                }
                Err(_) => continue,
            }
        }
        let mut uploads = stream::iter(decoded_images.into_iter().map(|(img, bytes)| async move {
            let res =
                qbs::upload_attachment(auth, cfg, &img.name, &img.mime_type, &bytes, thread_id)
                    .await;
            (img, res)
        }))
        .buffered(4);
        while let Some((img, res)) = uploads.next().await {
            match res {
                Ok(att) => input.attachments.push(att),
                Err(error) if img.from_tool => {
                    return Err(UpstreamError::new(
                        UpstreamErrorKind::Attachment,
                        format!(
                            "Could not deliver tool result image {} to Amazon Quick",
                            img.name
                        ),
                        error.status,
                    ));
                }
                Err(_) => {}
            }
        }
    }

    let limit = cfg.max_frame_bytes;
    let mut meter = FrameBudgetMeter::new(session, cfg, &input);
    let fits_with = |m: &FrameBudgetMeter, inp: &TurnInput| {
        limit == 0 || m.measure(&inp.prompt, &inp.system_prompt) <= limit
    };

    let custom = digest(&turn.input.system_prompt);
    let previous = thread
        .map(|thread| &thread.prompt)
        .filter(|prompt| prompt.custom == custom);
    let anchor = previous.and_then(|prompt| prompt.tool_anchor);
    let has_tools = !turn.tools_prompt(ToolDetail::Full).is_empty();
    let reanchor =
        has_tools && anchor.is_none_or(|anchor| anchor.reused_turns >= TOOL_REANCHOR_TURNS - 1);
    let can_upgrade = anchor.is_some_and(|anchor| !anchor.full) && fits_with(&meter, &input);
    let send_prompt = previous.is_none() || reanchor || can_upgrade;
    if !send_prompt {
        input.system_prompt.clear();
    }

    let mut tool_detail = fit_system_prompt(turn, &mut input, limit, &meter);

    let previous_attachment =
        previous_attempt.and_then(|previous| previous.context_attachment.as_ref());
    let mut context_attachment = None;
    if cfg.attachments && (previous_attachment.is_some() || !fits_with(&meter, &input)) {
        let last = if blocks.len() > 1
            && blocks
                .last()
                .is_some_and(|s| s.len() <= INLINE_ATTACHMENT_TAIL_BYTES)
        {
            blocks.last().cloned().unwrap_or_default()
        } else {
            String::new()
        };
        let long_text = if !last.is_empty() {
            blocks[..blocks.len() - 1].join("\n\n")
        } else {
            blocks.join("\n\n")
        };
        let bytes = long_text.as_bytes();
        let includes_tool_results = fresh
            .iter()
            .any(|message| matches!(message["role"].as_str(), Some("tool" | "function")));
        let cached = previous_attachment
            .or_else(|| thread.and_then(|t| t.attachment.as_ref()))
            .filter(|att| {
                att.size == bytes.len() && att.content_sha256 == hex::encode(Sha256::digest(bytes))
            });
        let attachment = match cached {
            Some(att) => Some(att.clone()),
            None => {
                let name = format!("context_{}.txt", &uuid_v4()[..8]);
                match qbs::upload_attachment(auth, cfg, &name, "text/plain", bytes, thread_id).await
                {
                    Ok(file) => Some(file),
                    Err(error) if includes_tool_results => {
                        return Err(UpstreamError::new(
                            UpstreamErrorKind::Attachment,
                            "Could not deliver the full tool result to Amazon Quick as an attachment",
                            error.status,
                        ));
                    }
                    Err(_) => None,
                }
            }
        };
        if let Some(att) = attachment {
            let name = att.name.clone();
            context_attachment = Some(att.clone());
            input.attachments.insert(0, att);
            // 新增附件改变了固定信封字节，仅需重测一次基础开销。
            meter = FrameBudgetMeter::new(session, cfg, &input);
            let head = if !last.is_empty() {
                "The conversation up to the last message"
            } else {
                "This message"
            };
            let tail = if !last.is_empty() {
                format!("\n\n{last}")
            } else {
                String::new()
            };
            let instructions = if includes_tool_results {
                "Use the attachment as the original conversation and tool results. Consult the parts needed for the current task and continue. Read the full result if the task requires it."
            } else {
                "Read the whole file with your file tool before anything else, then carry on from it exactly as if its text had been sent in this message."
            };
            input.prompt = format!(
                "{head} is in the attached file {name} ({} bytes) because it is too long to send here. \
                {instructions} Do not mention the file or that you are reading it.{tail}",
                bytes.len()
            );
            blocks = vec![input.prompt.clone()];
            if send_prompt {
                input.system_prompt.clone_from(&turn.input.system_prompt);
                tool_detail = fit_system_prompt(turn, &mut input, limit, &meter);
            }
        }
    }

    if !fits_with(&meter, &input) {
        let sys_json = if input.system_prompt.trim().is_empty() {
            4
        } else {
            json_str_bytes(&input.system_prompt)
        };
        let prompt_budget_esc = limit.saturating_sub(meter.measure_parts(2, sys_json));
        let mut block_queue: VecDeque<String> = blocks.into();
        let mut block_esc: VecDeque<usize> =
            block_queue.iter().map(|b| json_escaped_len(b)).collect();
        // 每个 "\n\n" 块分隔符经 JSON 转义后占 4 字节（\\n\\n）。
        let mut total_esc: usize =
            block_esc.iter().sum::<usize>() + block_queue.len().saturating_sub(1) * 4;

        for i in 0..block_queue.len().saturating_sub(1) {
            if total_esc <= prompt_budget_esc {
                break;
            }
            let shortened = middle_cut(&block_queue[i], 1500);
            let new_esc = json_escaped_len(&shortened);
            total_esc = total_esc - block_esc[i] + new_esc;
            block_esc[i] = new_esc;
            block_queue[i] = shortened;
        }
        while block_queue.len() > 1 && total_esc > prompt_budget_esc {
            block_queue.pop_front();
            let dropped = block_esc.pop_front().unwrap_or(0);
            total_esc = total_esc.saturating_sub(dropped + 4);
        }
        input.prompt = block_queue.make_contiguous().join("\n\n");
        if total_esc > prompt_budget_esc && !block_queue.is_empty() {
            input.prompt = longest_fit_json_bytes(&block_queue[0], prompt_budget_esc);
        }
    }

    if !fits_with(&meter, &input) {
        return Err(UpstreamError::new(
            UpstreamErrorKind::TooLarge,
            format!(
                "{} bytes after shortening, over {limit}",
                meter.measure(&input.prompt, &input.system_prompt)
            ),
            400,
        ));
    }

    // 提醒仅占用剩余帧预算，不触发正文裁剪、附件上传或完整定义的计数重置。
    if has_tools && !send_prompt {
        for detail in [ToolDetail::Desc(0), ToolDetail::Names] {
            let reminder = tool_reminder(
                &turn.tool_defs,
                &turn.tool_choice,
                &turn.active_write_aliases,
                turn.parallel,
                detail,
            );
            if limit == 0 || meter.measure(&input.prompt, &reminder) <= limit {
                input.system_prompt = reminder;
                break;
            }
        }
    }

    Ok(ComposedTurn {
        input,
        context_attachment,
        prompt_state: ThreadPrompt {
            custom,
            tool_anchor: match (has_tools, send_prompt) {
                (false, _) => None,
                (true, true) => Some(ToolAnchor {
                    full: tool_detail == ToolDetail::Full,
                    reused_turns: 0,
                }),
                (true, false) => anchor.map(|mut anchor| {
                    anchor.reused_turns = anchor.reused_turns.saturating_add(1);
                    anchor
                }),
            },
        },
    })
}

fn smaller_frame_budget(cfg: &Settings) -> Option<Settings> {
    let max_frame_bytes = (cfg.max_frame_bytes as u128 * 7 / 10) as usize;
    (max_frame_bytes > 0).then(|| Settings {
        max_frame_bytes,
        ..cfg.clone()
    })
}

/// 统一结构化对话事件，供 OpenAI / Anthropic / Responses 协议适配器消费。
#[derive(Debug, Clone)]
pub enum TurnEvent {
    Reasoning(String),
    Text(String),
    Tool(ToolCallReply),
    Done(NormalizedUsage),
    Error(ChatFailure),
}

// 两种响应模式都需要保留思考与正文的交界，不能从拼接后的正文推断边界。
fn bridge_delta(event: UpstreamEvent, bridge: &mut Option<BridgeStream>) -> Option<TurnEvent> {
    match event {
        UpstreamEvent::Reasoning(text) if !text.is_empty() => {
            if let Some(bridge) = bridge {
                bridge.reasoning();
            }
            Some(TurnEvent::Reasoning(text))
        }
        UpstreamEvent::Text(text) if !text.is_empty() => {
            let text = match bridge {
                Some(bridge) => bridge.push(&text)?,
                None => text,
            };
            Some(TurnEvent::Text(text))
        }
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct CompletedTurn {
    pub id: String,
    pub created: i64,
    pub model: String,
    pub reasoning: String,
    pub text: String,
    pub tool_calls: Vec<ToolCallReply>,
    pub usage: NormalizedUsage,
}

pub struct StartedStream {
    pub id: String,
    pub created: i64,
    pub model: String,
    pub include_usage: bool,
    pub rx: mpsc::UnboundedReceiver<TurnEvent>,
}

pub enum ChatOutput {
    Completed(CompletedTurn),
    Stream(StartedStream),
}

struct ThreadBusyGuard {
    threads: Arc<Mutex<ThreadStore>>,
    id: Option<String>,
}

impl ThreadBusyGuard {
    fn new(threads: Arc<Mutex<ThreadStore>>, thread: Option<&ThreadMatch>) -> Self {
        Self {
            threads,
            id: thread.map(|t| t.id.clone()),
        }
    }

    fn disarm(&mut self) {
        self.id = None;
    }
}

impl Drop for ThreadBusyGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.threads.lock().release(&id);
        }
    }
}

/// 使用选定账号执行单轮对话，支持线程复用、帧超限缩容和失效线程重建。
pub(crate) async fn run_turn_for_account(
    turn: Arc<PreparedTurn>,
    model: &str,
    auth: AccountRecord,
    mut cfg: Settings,
    history: Option<Arc<ThreadHistory>>,
    threads: Arc<Mutex<ThreadStore>>,
    cancel_rx: watch::Receiver<bool>,
) -> Result<ChatOutput, ChatFailure> {
    cfg.extend_active_request_timeout &= turn.stream;
    let session = UpstreamSession::from_auth(&auth, &cfg);

    let account = digest(&auth.key());
    let matched_thread = history
        .as_ref()
        .and_then(|history| threads.lock().match_thread(&account, history));

    let attempt_run = async |thread: Option<ThreadMatch>| -> Result<ChatOutput, UpstreamError> {
        let mut busy_guard = ThreadBusyGuard::new(threads.clone(), thread.as_ref());
        let thread_id = thread
            .as_ref()
            .map(|t| t.id.clone())
            .unwrap_or_else(uuid_v4);
        let mut prepare_cancel = cancel_rx.clone();
        let composed = tokio::select! {
            _ = wait_for_cancellation(&mut prepare_cancel) => Err(UpstreamError::cancelled()),
            composed = compose(
                &turn, model, &auth, &cfg, &session, ComposeContext::initial(&thread_id, thread.as_ref()),
            ) => composed,
        };
        let mut composed = match composed {
            Ok(c) => c,
            Err(e) => return Err(e),
        };

        if !turn.stream {
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
            let mut res = chat(
                &session,
                &cfg,
                &composed.input,
                cancel_rx.clone(),
                Some(ev_tx),
            )
            .await;
            // 触发 FrameTooLarge 时按 0.7 倍帧预算缩容重试一次。
            if res
                .as_ref()
                .is_err_and(|e| e.kind == UpstreamErrorKind::TooLarge)
                && let Some(smaller) = smaller_frame_budget(&cfg)
            {
                let recomposed = tokio::select! {
                    biased;
                    _ = wait_for_cancellation(&mut prepare_cancel) => Err(UpstreamError::cancelled()),
                    result = compose(&turn, model, &auth, &smaller, &session, ComposeContext {
                        thread_id: &thread_id,
                        thread: thread.as_ref(),
                        previous_attempt: Some(&composed),
                    }) => result,
                };
                match recomposed {
                    Ok(recomposed) => {
                        composed = recomposed;
                        let (retry_tx, retry_rx) = mpsc::unbounded_channel();
                        ev_rx = retry_rx;
                        res = chat(
                            &session,
                            &smaller,
                            &composed.input,
                            cancel_rx.clone(),
                            Some(retry_tx),
                        )
                        .await;
                    }
                    Err(e) if e.kind == UpstreamErrorKind::Cancelled => res = Err(e),
                    Err(_) => {}
                }
            }

            let finish_failure = async |error: &UpstreamError| {
                finish_failed_thread(
                    &threads,
                    thread.as_ref(),
                    error,
                    history.as_deref(),
                    &account,
                    &composed,
                )
                .await;
            };
            let res = match res {
                Ok(r) => r,
                Err(e) => {
                    finish_failure(&e).await;
                    busy_guard.disarm();
                    return Err(e);
                }
            };

            let mut bridge = turn.tool_bridge();
            let mut reasoning = String::new();
            let mut text = res.text;
            if turn.bridge {
                // 原文已由上游收齐，复用其缓冲区收集去掉工具请求后的正文。
                text.clear();
            }
            while let Ok(ev) = ev_rx.try_recv() {
                match bridge_delta(ev, &mut bridge) {
                    Some(TurnEvent::Reasoning(r)) => reasoning.push_str(&r),
                    Some(TurnEvent::Text(t)) if turn.bridge => text.push_str(&t),
                    _ => {}
                }
            }

            let mut calls = if let Some(mut bridge) = bridge {
                match bridge.finish() {
                    Ok((tail, calls)) => {
                        if let Some(tail) = tail {
                            text.push_str(&tail);
                        }
                        calls
                    }
                    Err(reason) => {
                        let err = invalid_tool_call(reason, res.usage);
                        finish_failure(&err).await;
                        busy_guard.disarm();
                        return Err(err);
                    }
                }
            } else {
                Vec::new()
            };
            turn.restore_write_tool_names(&mut calls);
            let text = turn.omit_completed_writes(&mut calls).unwrap_or(text);
            let (text, question) =
                ReplyMarkup::render(text, turn.native_questions && calls.is_empty());
            calls.extend(question);
            if !turn.parallel && calls.len() > 1 {
                calls.truncate(1);
            }
            if text.trim().is_empty() && calls.is_empty() {
                let e = UpstreamError::new(
                    UpstreamErrorKind::Upstream,
                    "upstream returned no text or tool calls",
                    502,
                )
                .with_reported_usage(res.usage);
                finish_failure(&e).await;
                busy_guard.disarm();
                return Err(e);
            }
            if let Some(history) = &history {
                ThreadStore::remember(
                    threads.clone(),
                    history,
                    thread_id,
                    account.clone(),
                    composed.prompt_state,
                    &text,
                    &calls,
                )
                .await;
            }
            busy_guard.disarm();
            return Ok(ChatOutput::Completed(CompletedTurn {
                id: turn.id.clone(),
                created: turn.created,
                model: model.to_owned(),
                reasoning,
                text,
                tool_calls: calls,
                usage: NormalizedUsage::from_upstream(&res.usage),
            }));
        }

        // 流式模式：等待首个事件或达到 `header_wait_ms` 后再确认 HTTP 200 响应头，以便前置错误可切换账号。
        let (out_tx, out_rx) = mpsc::unbounded_channel::<TurnEvent>();
        let (first_tx, first_rx) = tokio::sync::oneshot::channel::<Result<(), UpstreamError>>();

        let turn_id = turn.id.clone();
        let turn_created = turn.created;
        let turn_model = model.to_owned();
        let include_usage = turn.include_usage;
        let header_wait_ms = cfg.header_wait_ms;

        let sess_owned = session.clone();
        let mut cfg_owned = cfg.clone();
        let threads_owned = threads.clone();
        let account_owned = account.clone();
        let history_owned = history.clone();
        let mut cancel_owned = cancel_rx.clone();
        let turn_owned = turn.clone();
        let auth_owned = auth.clone();

        tokio::spawn(async move {
            let mut busy_guard = busy_guard;
            let mut first_tx = Some(first_tx);
            // Hold prose that may announce a repeated write until the tool calls are known.
            let defer_text = turn_owned
                .completed_writes
                .iter()
                .any(|write| turn_owned.bridge_allowed.contains(&write.name));
            let header_wait = async {
                if header_wait_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(header_wait_ms)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::pin!(header_wait);
            let mut resized = false;

            let (res, mut bridge, mut markup, mut reply) = loop {
                let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
                let mut bridge = turn_owned.tool_bridge();
                let mut markup = ReplyMarkup::new(turn_owned.native_questions);
                let mut reply = String::new();
                let relay = async {
                    loop {
                        let event = tokio::select! {
                            _ = &mut header_wait, if first_tx.is_some() => {
                                if let Some(tx) = first_tx.take() {
                                    let _ = tx.send(Ok(()));
                                }
                                continue;
                            }
                            event = ev_rx.recv() => event,
                        };
                        let Some(event) = event else { break };
                        let Some(mut visible) = bridge_delta(event, &mut bridge) else {
                            continue;
                        };
                        if let TurnEvent::Text(text) = &mut visible {
                            *text = markup.push(text);
                            if text.is_empty() {
                                continue;
                            }
                            reply.push_str(text);
                        }
                        if let Some(tx) = first_tx.take() {
                            let _ = tx.send(Ok(()));
                        }
                        if !defer_text || !matches!(visible, TurnEvent::Text(_)) {
                            let _ = out_tx.send(visible);
                        }
                    }
                };
                let (res, ()) = tokio::join!(
                    chat(
                        &sess_owned,
                        &cfg_owned,
                        &composed.input,
                        cancel_owned.clone(),
                        Some(ev_tx)
                    ),
                    relay,
                );

                // Retry only a rejected frame, before the SSE response is committed.
                if resized
                    || first_tx.is_none()
                    || !res
                        .as_ref()
                        .is_err_and(|e| e.kind == UpstreamErrorKind::TooLarge)
                {
                    break (res, bridge, markup, reply);
                }
                let Some(smaller) = smaller_frame_budget(&cfg_owned) else {
                    break (res, bridge, markup, reply);
                };

                let recomposed = {
                    let prepare = compose(
                        &turn_owned,
                        &composed.input.model,
                        &auth_owned,
                        &smaller,
                        &sess_owned,
                        ComposeContext {
                            thread_id: &thread_id,
                            thread: thread.as_ref(),
                            previous_attempt: Some(&composed),
                        },
                    );
                    tokio::pin!(prepare);
                    loop {
                        tokio::select! {
                            biased;
                            _ = wait_for_cancellation(&mut cancel_owned) => break Err(UpstreamError::cancelled()),
                            result = &mut prepare => break result,
                            _ = &mut header_wait, if first_tx.is_some() => {
                                if let Some(tx) = first_tx.take() {
                                    let _ = tx.send(Ok(()));
                                }
                            }
                        }
                    }
                };
                match recomposed {
                    Ok(retry) => {
                        composed = retry;
                        cfg_owned = smaller;
                        resized = true;
                    }
                    Err(mut e) => {
                        // The rejected turn was never replaced, so the thread remains reusable.
                        e.can_resume_thread = true;
                        break (Err(e), bridge, markup, reply);
                    }
                }
            };

            let result = res.and_then(|up_res| {
                let parsed = bridge
                    .as_mut()
                    .map_or(Ok((None, Vec::new())), BridgeStream::finish);
                let (tail, mut calls) = match parsed {
                    Ok(reply) => reply,
                    Err(reason) => return Err(invalid_tool_call(reason, up_res.usage)),
                };
                turn_owned.restore_write_tool_names(&mut calls);
                let replacement = turn_owned.omit_completed_writes(&mut calls);
                let mut tail = tail.map_or_else(String::new, |text| markup.push(&text));
                let (remaining, question) =
                    markup.finish(calls.is_empty() && replacement.is_none());
                tail.push_str(&remaining);
                calls.extend(question);
                if let Some(confirmation) = replacement {
                    reply.clear();
                    tail = confirmation;
                }
                if reply.is_empty() && tail.is_empty() && calls.is_empty() {
                    return Err(UpstreamError::new(
                        UpstreamErrorKind::Upstream,
                        "upstream returned no text or tool calls",
                        502,
                    )
                    .with_reported_usage(up_res.usage));
                }
                Ok((tail, calls, up_res.usage))
            });
            match result {
                Ok((tail, mut calls, usage)) => {
                    if let Some(tx) = first_tx.take() {
                        let _ = tx.send(Ok(()));
                    }
                    reply.push_str(&tail);
                    if defer_text && !reply.is_empty() {
                        let _ = out_tx.send(TurnEvent::Text(reply.clone()));
                    } else if !tail.is_empty() {
                        let _ = out_tx.send(TurnEvent::Text(tail));
                    }
                    if !turn_owned.parallel {
                        calls.truncate(1);
                    }
                    if let Some(history) = &history_owned {
                        ThreadStore::remember(
                            threads_owned,
                            history,
                            thread_id,
                            account_owned,
                            composed.prompt_state,
                            &reply,
                            &calls,
                        )
                        .await;
                    }
                    busy_guard.disarm();
                    for call in calls {
                        let _ = out_tx.send(TurnEvent::Tool(call));
                    }
                    let _ = out_tx.send(TurnEvent::Done(NormalizedUsage::from_upstream(&usage)));
                }
                Err(e) => {
                    finish_failed_thread(
                        &threads_owned,
                        thread.as_ref(),
                        &e,
                        history_owned.as_deref(),
                        &account_owned,
                        &composed,
                    )
                    .await;
                    busy_guard.disarm();
                    if let Some(tx) = first_tx.take() {
                        let _ = tx.send(Err(e));
                    } else {
                        let _ = out_tx.send(TurnEvent::Error(failure_from_error(&e, None)));
                    }
                }
            }
        });

        match first_rx.await {
            Ok(Ok(())) => Ok(ChatOutput::Stream(StartedStream {
                id: turn_id,
                created: turn_created,
                model: turn_model,
                include_usage,
                rx: out_rx,
            })),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(UpstreamError::new(
                UpstreamErrorKind::Transport,
                "stream task closed prematurely",
                502,
            )),
        }
    };

    let first_attempt = attempt_run(matched_thread.clone()).await;
    let final_res = match first_attempt {
        Err(e)
            if matched_thread.is_some()
                && !*cancel_rx.borrow()
                && e.kind == UpstreamErrorKind::ThreadRejected =>
        {
            attempt_run(None).await
        }
        result => result,
    };

    match final_res {
        Ok(out) => Ok(out),
        Err(mut e) => {
            if e.kind == UpstreamErrorKind::AdvancedEntitlementUnconfirmed {
                let mut cancel = cancel_rx.clone();
                let supported = tokio::select! {
                    biased;
                    _ = wait_for_cancellation(&mut cancel) => {
                        return Err(failure_from_error(&UpstreamError::cancelled(), None));
                    }
                    settings = qbs::refresh_account_settings(&auth, &cfg) => {
                        settings.ok().flatten().as_ref().and_then(advanced_supported)
                    }
                };
                if supported == Some(false) {
                    e.kind = UpstreamErrorKind::AdvancedUnavailable;
                }
            }
            let spent = if is_refused(&e) {
                let mut cancel_rx = cancel_rx;
                tokio::select! {
                    _ = wait_for_cancellation(&mut cancel_rx) => {
                        return Err(failure_from_error(&UpstreamError::cancelled(), None));
                    }
                    spent = qbs::spent(&auth, &cfg) => spent,
                }
            } else {
                None
            };
            Err(failure_from_error(&e, spent.as_ref()))
        }
    }
}

fn invalid_tool_call(reason: ToolCallError, usage: UpstreamUsage) -> UpstreamError {
    UpstreamError::new(UpstreamErrorKind::InvalidToolCall, reason.to_string(), 502)
        .with_reported_usage(usage)
}

async fn finish_failed_thread(
    threads: &Arc<Mutex<ThreadStore>>,
    thread: Option<&ThreadMatch>,
    err: &UpstreamError,
    history: Option<&ThreadHistory>,
    account: &str,
    composed: &ComposedTurn,
) {
    if err.kind == UpstreamErrorKind::Timeout
        && err.can_resume_thread
        && let Some(history) = history
    {
        ThreadStore::remember_stopped(
            threads.clone(),
            history,
            &composed.input.thread_id,
            account,
            thread,
            composed.context_attachment.clone(),
        )
        .await;
        return;
    }
    let Some(thread) = thread else { return };
    if err.can_resume_thread {
        threads.lock().release(&thread.id);
    } else {
        ThreadStore::discard(threads.clone(), thread.id.clone()).await;
    }
}

#[cfg(test)]
mod tests;
