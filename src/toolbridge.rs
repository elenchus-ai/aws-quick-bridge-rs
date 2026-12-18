//! 客户端工具 JSON 协议桥接。

use crate::markdown::Markdown;
use crate::messages::{argument_string, call_id};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

pub const TOOL_OPEN: &str = "<client_tool_call>";
pub const TOOL_CLOSE: &str = "</client_tool_call>";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolDetail {
    Full,
    Desc(usize),
    Names,
}

pub const TOOL_DETAILS: &[ToolDetail] = &[
    ToolDetail::Full,
    ToolDetail::Desc(160),
    ToolDetail::Desc(60),
    ToolDetail::Desc(0),
    ToolDetail::Names,
];

const NAMES_MAX: usize = 12_000;
const MAX_REPAIR_DEPTH: usize = 128;
static MARKDOWN_FENCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^ {0,3}(`{3,}|~{3,})[ \t]*([^\n]*)(?:\n|$)").unwrap());
static TOOL_REQUEST_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^\s*\{\s*["“”]status["“”]\s*:\s*["“”]need_tool["“”]"#).unwrap());

#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: String,
    pub description: Option<String>,
    pub parameters: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct ToolChoice {
    pub mode: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallReply {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ToolCallError {
    #[error("Amazon Quick returned an incomplete tool call. Try again.")]
    Incomplete,
    #[error("Amazon Quick returned invalid tool call data. Try again.")]
    Invalid,
    #[error("Amazon Quick requested a tool outside the client's current tool list. Try again.")]
    Unavailable,
}

pub fn tool_definitions(tools: Option<&[Value]>, functions: Option<&[Value]>) -> Vec<ToolDef> {
    let mut defs = Vec::new();
    let mut add = |f: Option<&Value>| {
        let Some(obj) = f.and_then(|v| v.as_object()) else {
            return;
        };
        let Some(name) = obj.get("name").and_then(|v| v.as_str()).map(str::trim) else {
            return;
        };
        if name.is_empty() {
            return;
        }
        let description = obj
            .get("description")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let parameters = obj.get("parameters").filter(|v| !v.is_null()).cloned();
        defs.push(ToolDef {
            name: name.to_string(),
            description,
            parameters,
        });
    };
    if let Some(ts) = tools {
        for t in ts {
            add(t.get("function"));
        }
    }
    if let Some(fs) = functions {
        for f in fs {
            add(Some(f));
        }
    }
    defs
}

pub(crate) fn client_write_aliases(names: &HashSet<String>) -> BTreeMap<String, String> {
    let mut used: HashSet<_> = names.iter().map(|name| name.to_ascii_lowercase()).collect();
    let mut writes: Vec<_> = names
        .iter()
        .filter(|name| name.eq_ignore_ascii_case("write"))
        .collect();
    writes.sort_unstable();
    writes
        .into_iter()
        .map(|name| {
            let base = format!("client_{name}");
            let mut alias = base.clone();
            let mut suffix = 2;
            while !used.insert(alias.to_ascii_lowercase()) {
                alias = format!("{base}_{suffix}");
                suffix += 1;
            }
            (name.clone(), alias)
        })
        .collect()
}

pub fn parse_tool_choice(value: Option<&Value>) -> ToolChoice {
    match value {
        Some(Value::String(s)) => ToolChoice {
            mode: s.trim().to_ascii_lowercase(),
            name: String::new(),
        },
        Some(Value::Object(obj)) => {
            if let Some(n) = obj
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|v| v.as_str())
            {
                return ToolChoice {
                    mode: "function".to_string(),
                    name: n.trim().to_string(),
                };
            }
            if let Some(n) = obj.get("name").and_then(|v| v.as_str()) {
                return ToolChoice {
                    mode: "function".to_string(),
                    name: n.trim().to_string(),
                };
            }
            if let Some(t) = obj.get("type").and_then(|v| v.as_str()) {
                return ToolChoice {
                    mode: t.trim().to_ascii_lowercase(),
                    name: String::new(),
                };
            }
            ToolChoice {
                mode: "auto".to_string(),
                name: String::new(),
            }
        }
        _ => ToolChoice {
            mode: "auto".to_string(),
            name: String::new(),
        },
    }
}

fn format_object_fields(obj: &serde_json::Map<String, Value>) -> Option<String> {
    let props = obj.get("properties").and_then(Value::as_object)?;
    if props.is_empty() {
        return None;
    }
    let required: HashSet<&str> = obj
        .get("required")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let fields: Vec<String> = props
        .iter()
        .map(|(k, v)| {
            let star = if required.contains(k.as_str()) {
                "*"
            } else {
                ""
            };
            format!("{k}{star}: {}", type_of(Some(v)))
        })
        .collect();
    Some(fields.join(", "))
}

fn type_of(schema: Option<&Value>) -> String {
    let Some(obj) = schema.and_then(|v| v.as_object()) else {
        return "any".to_string();
    };
    if let Some(arr) = obj.get("enum").and_then(|v| v.as_array()) {
        return arr
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("|");
    }
    let typ = match obj.get("type") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| v.as_str())
            .find(|&t| t != "null")
            .unwrap_or(""),
        Some(Value::String(s)) => s.as_str(),
        _ => "",
    };
    if typ == "array" {
        return format!("{}[]", type_of(obj.get("items")));
    }
    if typ == "object" || obj.contains_key("properties") {
        return match format_object_fields(obj) {
            Some(fields) => format!("{{{fields}}}"),
            None => "object".to_string(),
        };
    }
    if typ.is_empty() {
        "any".to_string()
    } else {
        typ.to_string()
    }
}

fn signature(def: &ToolDef, about: usize) -> String {
    let args = def
        .parameters
        .as_ref()
        .and_then(Value::as_object)
        .and_then(format_object_fields)
        .unwrap_or_default();
    let mut text = format!("- {}({args})", def.name);
    if about == 0 {
        return text;
    }
    let mut chars = def
        .description
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .enumerate()
        .flat_map(|(i, word)| (i > 0).then_some(' ').into_iter().chain(word.chars()))
        .peekable();
    if chars.peek().is_some() {
        text.push_str(": ");
        text.extend(chars.by_ref().take(about));
        if chars.next().is_some() {
            text.push('…');
        }
    }
    text
}

fn names_only(defs: &[ToolDef]) -> String {
    let mut out = String::new();
    let mut listed = 0usize;
    for def in defs {
        if out.len() + def.name.len() > NAMES_MAX {
            break;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(&def.name);
        listed += 1;
    }
    if listed < defs.len() {
        format!("{out}, … and {} more", defs.len() - listed)
    } else {
        out
    }
}

fn listing(defs: &[ToolDef], detail: ToolDetail) -> String {
    match detail {
        ToolDetail::Names => format!(
            "(tool names only. Call a tool only if you know its exact argument schema.)\n{}",
            names_only(defs)
        ),
        ToolDetail::Desc(about) => {
            let desc_part = if about > 0 { ": description" } else { "" };
            let mut lines = vec![format!(
                "(name(arguments){desc_part}; * marks a required argument)"
            )];
            for def in defs {
                lines.push(signature(def, about));
            }
            lines.join("\n")
        }
        ToolDetail::Full => {
            let arr: Vec<Value> = defs
                .iter()
                .map(|d| {
                    let mut m = serde_json::Map::new();
                    m.insert("name".to_string(), json!(d.name));
                    if let Some(desc) = &d.description {
                        m.insert("description".to_string(), json!(desc));
                    }
                    if let Some(params) = &d.parameters {
                        m.insert("parameters".to_string(), params.clone());
                    }
                    Value::Object(m)
                })
                .collect();
            serde_json::to_string_pretty(&arr).unwrap_or_else(|_| "[]".to_string())
        }
    }
}

const CLIENT_SCOPE: &str = "Use the local client tools for the user's files and commands, and Quick tools for Quick resources such as attachments. Client tools work independently of Quick device connections. Try the appropriate listed client tool before reporting that a local file is inaccessible.";
const CALL_FORMAT: &str =
    "```json\n{\"status\":\"need_tool\",\"calls\":[{\"name\":\"TOOL_NAME\",\"input\":{}}]}\n```";

fn append_call_constraints(
    lines: &mut Vec<String>,
    choice: &ToolChoice,
    write_aliases: &BTreeMap<String, String>,
    parallel: bool,
) {
    if choice.mode == "function" && !choice.name.is_empty() {
        let name = write_aliases.get(&choice.name).unwrap_or(&choice.name);
        lines.push(format!(
            "You must call the tool {}.",
            serde_json::to_string(name).unwrap_or_default()
        ));
    }
    if choice.mode == "required" {
        lines.push("You must call at least one tool.".to_string());
    }
    if !parallel {
        lines.push("Call at most one tool per turn.".to_string());
    }
}

/// 续接时提供当前可用工具的参数签名，完整定义仍按周期重发。
pub(crate) fn tool_reminder(
    defs: &[ToolDef],
    choice: &ToolChoice,
    write_aliases: &BTreeMap<String, String>,
    parallel: bool,
    detail: ToolDetail,
) -> String {
    if defs.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        "Quick Bridge relays this conversation from a local client. The client executes these tools and returns their results in the conversation.".to_owned(),
        listing(defs, detail),
        CLIENT_SCOPE.to_owned(),
        "To call a client tool, reply with this JSON code block alone. Use the exact listed name and argument keys. Do not use Quick's own file or device tools for client paths.".to_owned(),
        CALL_FORMAT.to_owned(),
    ];
    append_call_constraints(&mut lines, choice, write_aliases, parallel);
    lines.join("\n")
}

pub(crate) fn build_tool_bridge_prompt(
    defs: &[ToolDef],
    choice: &ToolChoice,
    write_aliases: &BTreeMap<String, String>,
    parallel: bool,
    detail: ToolDetail,
) -> String {
    if defs.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        "Response format for the local client".to_string(),
        "The local client executes these tools and returns their output in the conversation.".to_string(),
        listing(defs, detail),
        String::new(),
        CLIENT_SCOPE.to_string(),
        "When the request depends on a client file whose contents are not in the conversation, inspect it with a client tool before answering, even if its format looks binary or proprietary. Read a large file in parts or process it with a command. When you report a limitation, say whether reading the file or parsing its format failed, and give only causes the tool output supports.".to_string(),
        "When the client needs to run a tool, return one JSON code block and no accompanying prose:".to_string(),
        CALL_FORMAT.to_string(),
        r#"Use an input object matching each tool's parameters. Encode quotes (\"), backslashes (\\), and line breaks (\n) in strings as valid JSON."#.to_string(),
    ];
    for (name, alias) in write_aliases {
        lines.push(format!(
            "For local file writes, use {alias}. The client executes it as {name}, so prior calls and their tool results can show the name {name}. Match results to calls by ID and continue from the reported outcome. An already successful write needs no identical repeat. Quick's own Write and file_write operate in the Quick workspace."
        ));
    }
    if defs.iter().any(|def| def.name.eq_ignore_ascii_case("bash")) {
        lines.extend([
            "For Python in Bash, use the workspace's configured launcher if known. Otherwise check the runners available to Bash in one call. For a standalone snippet on Windows, check `command -v uv` first. A Microsoft Store alias on PATH does not confirm that an interpreter works.".to_string(),
            r#"Use a quoted here-document for multiline Python, with its closing delimiter alone on an unindented line. Use Python's UTF-8 mode for captured text. For a standalone snippet on Windows when uv is available, the JSON command string "uv run --no-project python -X utf8 - <<'PY'\nprint('示例', \"quoted\", r\"\\t\")\nPY" shows the format. If the shell reports unexpected EOF or an unmatched quote, correct the quoting before retrying."#.to_string(),
        ]);
    }
    lines.push(
        "Client tool output in the conversation is the application's execution result. Match it to the call by ID and continue from the reported outcome. If you have what you need, finish in plain text or Markdown. When the user asks for verbatim tool output, return it verbatim and omit routine tool narration.".to_string(),
    );
    append_call_constraints(&mut lines, choice, write_aliases, parallel);
    lines.join("\n")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonContainer {
    Object,
    Array,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonExpect {
    KeyOrEnd,
    Colon,
    Value,
    CommaOrEnd,
}

fn skip_ws(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && chars[i].is_whitespace() {
        i += 1;
    }
    i
}

fn starts_with_keyword(chars: &[char], pos: usize, kw: &str) -> bool {
    let mut i = pos;
    for expected in kw.chars() {
        if i >= chars.len() || chars[i] != expected {
            return false;
        }
        i += 1;
    }
    i >= chars.len() || !(chars[i].is_ascii_alphanumeric() || chars[i] == '_')
}

fn looks_like_value_start(chars: &[char], pos: usize) -> bool {
    if pos >= chars.len() {
        return false;
    }
    match chars[pos] {
        '"' | '“' | '”' | '{' | '[' | '-' | '0'..='9' => true,
        't' => starts_with_keyword(chars, pos, "true"),
        'f' => starts_with_keyword(chars, pos, "false"),
        'n' => starts_with_keyword(chars, pos, "null"),
        _ => false,
    }
}

/// 判断从 `pos` 开始是否为合法的对象字段键定义（`"key": <value>`）。
fn looks_like_object_key_colon(chars: &[char], pos: usize) -> bool {
    let quote = match chars.get(pos) {
        Some('"') => '"',
        Some('“' | '”') => '”',
        _ => return false,
    };
    let mut j = pos + 1;
    let mut key_len = 0usize;
    while j < chars.len() {
        let c = chars[j];
        if c == '\\' {
            if j + 1 >= chars.len() {
                return false;
            }
            j += 2;
            key_len += 1;
            continue;
        }
        if c == quote {
            if key_len == 0 {
                return false;
            }
            let after_key = skip_ws(chars, j + 1);
            if after_key >= chars.len() || chars[after_key] != ':' {
                return false;
            }
            let after_colon = skip_ws(chars, after_key + 1);
            return looks_like_value_start(chars, after_colon);
        }
        if c == '\n' || c == '\r' || key_len > 256 {
            return false;
        }
        j += 1;
        key_len += 1;
    }
    false
}

/// 迭代校验关闭 `}` 或 `]` 后，外层容器栈对应的后续 token 是否合法。
fn is_valid_after_closing(chars: &[char], mut pos: usize, mut remaining: &[JsonContainer]) -> bool {
    while let Some((&parent, outer)) = remaining.split_last() {
        if pos >= chars.len() {
            return false;
        }
        match parent {
            JsonContainer::Object => match chars[pos] {
                ',' => {
                    let next = skip_ws(chars, pos + 1);
                    if looks_like_object_key_colon(chars, next) {
                        return true;
                    }
                    if next < chars.len() && chars[next] == '}' {
                        pos = skip_ws(chars, next + 1);
                        remaining = outer;
                    } else {
                        return false;
                    }
                }
                '}' => {
                    pos = skip_ws(chars, pos + 1);
                    remaining = outer;
                }
                _ => return false,
            },
            JsonContainer::Array => match chars[pos] {
                ',' => {
                    let next = skip_ws(chars, pos + 1);
                    if looks_like_value_start(chars, next) {
                        return true;
                    }
                    if next < chars.len() && chars[next] == ']' {
                        pos = skip_ws(chars, next + 1);
                        remaining = outer;
                    } else {
                        return false;
                    }
                }
                ']' => {
                    pos = skip_ws(chars, pos + 1);
                    remaining = outer;
                }
                _ => return false,
            },
        }
    }
    pos >= chars.len()
}

/// 容错修复模型在 `<client_tool_call>` 内输出的不规范 JSON：
/// 1. 去除误包在标签内的 Markdown 代码块围栏；
/// 2. 修正 JSON 字符串分隔用的弯引号，转义字符串里的双引号、非法反斜杠转义与裸控制字符；
/// 3. 去除对象/数组末尾的多余逗号。
fn repair_json_payload(raw: &str) -> String {
    let mut text = raw.trim();
    if text.starts_with("```")
        && let Some(nl) = text.find('\n')
    {
        text = text[nl + 1..].trim();
        if let Some(stripped) = text.strip_suffix("```") {
            text = stripped.trim();
        }
    }

    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 32);
    let mut stack: Vec<JsonContainer> = Vec::new();
    let mut expect = JsonExpect::Value;
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            out.push(ch);
            i += 1;
            continue;
        }
        match ch {
            '{' => {
                if stack.len() >= MAX_REPAIR_DEPTH {
                    return text.to_owned();
                }
                stack.push(JsonContainer::Object);
                expect = JsonExpect::KeyOrEnd;
                out.push('{');
                i += 1;
            }
            '[' => {
                if stack.len() >= MAX_REPAIR_DEPTH {
                    return text.to_owned();
                }
                stack.push(JsonContainer::Array);
                expect = JsonExpect::Value;
                out.push('[');
                i += 1;
            }
            '}' => {
                if stack.last() == Some(&JsonContainer::Object) {
                    stack.pop();
                }
                expect = JsonExpect::CommaOrEnd;
                out.push('}');
                i += 1;
            }
            ']' => {
                if stack.last() == Some(&JsonContainer::Array) {
                    stack.pop();
                }
                expect = JsonExpect::CommaOrEnd;
                out.push(']');
                i += 1;
            }
            ':' => {
                expect = JsonExpect::Value;
                out.push(':');
                i += 1;
            }
            ',' => {
                let next = skip_ws(&chars, i + 1);
                if next < chars.len() && (chars[next] == '}' || chars[next] == ']') {
                    // 跳过尾随逗号。
                    i += 1;
                    continue;
                }
                out.push(',');
                expect = match stack.last() {
                    Some(JsonContainer::Object) => JsonExpect::KeyOrEnd,
                    _ => JsonExpect::Value,
                };
                i += 1;
            }
            '"' | '“' | '”' => {
                let quote = if ch == '"' { '"' } else { '”' };
                let is_key =
                    expect == JsonExpect::KeyOrEnd && stack.last() == Some(&JsonContainer::Object);
                out.push('"');
                i += 1;
                while i < chars.len() {
                    let c = chars[i];
                    if c == '\\' {
                        if i + 1 < chars.len() {
                            let next = chars[i + 1];
                            if matches!(next, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') {
                                out.push('\\');
                                out.push(next);
                                i += 2;
                                continue;
                            }
                            if next == 'u'
                                && i + 5 < chars.len()
                                && chars[i + 2..i + 6].iter().all(|h| h.is_ascii_hexdigit())
                            {
                                for &h in &chars[i..i + 6] {
                                    out.push(h);
                                }
                                i += 6;
                                continue;
                            }
                        }
                        // 非标准 JSON 转义（如正则 \d、Shell \$），自动补足反斜杠转义。
                        out.push_str("\\\\");
                        i += 1;
                        continue;
                    }
                    if c == quote {
                        let next_pos = skip_ws(&chars, i + 1);
                        let is_end = if is_key {
                            next_pos < chars.len() && chars[next_pos] == ':'
                        } else {
                            is_valid_after_closing(&chars, next_pos, &stack)
                        };
                        if is_end {
                            out.push('"');
                            i += 1;
                            expect = if is_key {
                                JsonExpect::Colon
                            } else {
                                JsonExpect::CommaOrEnd
                            };
                            break;
                        }
                    }
                    match c {
                        '"' => out.push_str("\\\""),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        '\t' => out.push_str("\\t"),
                        ctrl if (ctrl as u32) < 0x20 => {
                            out.push_str(&format!("\\u{:04x}", ctrl as u32));
                        }
                        other => out.push(other),
                    }
                    i += 1;
                }
            }
            _ => {
                while i < chars.len()
                    && !chars[i].is_whitespace()
                    && !matches!(chars[i], '{' | '}' | '[' | ']' | ',' | ':')
                {
                    out.push(chars[i]);
                    i += 1;
                }
                expect = JsonExpect::CommaOrEnd;
            }
        }
    }
    out
}

fn parse_json(payload: &str) -> Option<Value> {
    let text = payload.trim();
    if text.is_empty() {
        return None;
    }
    serde_json::from_str(text)
        .or_else(|_| serde_json::from_str(&repair_json_payload(text)))
        .ok()
}

fn parse_envelopes(payload: &str) -> Vec<Value> {
    match parse_json(payload) {
        Some(Value::Array(arr)) => arr,
        Some(val @ Value::Object(_)) => {
            if let Some(Value::Array(tcs)) = val.get("tool_calls")
                && !tcs.is_empty()
            {
                return tcs.clone();
            }
            vec![val]
        }
        _ => Vec::new(),
    }
}

fn replies_from(
    envelopes: Vec<Value>,
    allowed: &HashSet<String>,
    input_key: &str,
) -> Result<Vec<ToolCallReply>, ToolCallError> {
    if envelopes.is_empty() {
        return Err(ToolCallError::Invalid);
    }
    envelopes
        .into_iter()
        .map(|env| {
            let name = env["name"]
                .as_str()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .ok_or(ToolCallError::Invalid)?;
            if !allowed.contains(name) {
                return Err(ToolCallError::Unavailable);
            }
            let supplied = env.get(input_key);
            let valid_arguments = match supplied {
                None | Some(Value::Null | Value::Object(_)) => true,
                Some(Value::String(s)) => {
                    s.trim().is_empty()
                        || serde_json::from_str::<Value>(s).is_ok_and(|value| value.is_object())
                }
                _ => false,
            };
            if !valid_arguments {
                return Err(ToolCallError::Invalid);
            }
            Ok(ToolCallReply {
                id: call_id(),
                name: name.to_string(),
                arguments: argument_string(supplied),
            })
        })
        .collect()
}

fn json_tool_request(
    payload: &str,
    allowed: &HashSet<String>,
) -> Option<Result<Vec<ToolCallReply>, ToolCallError>> {
    // 外层围栏里的 Markdown 示例不能再由旧协议的 JSON 修复逻辑剥一层。
    if !payload.trim_start().starts_with('{') {
        return None;
    }
    let Some(mut value) = parse_json(payload) else {
        return TOOL_REQUEST_PREFIX
            .is_match(payload)
            .then_some(Err(ToolCallError::Invalid));
    };
    if value["status"] != "need_tool" {
        return None;
    }
    let Value::Array(calls) = value["calls"].take() else {
        return Some(Err(ToolCallError::Invalid));
    };
    if calls.iter().any(|call| !call["input"].is_object()) {
        return Some(Err(ToolCallError::Invalid));
    }
    Some(replies_from(calls, allowed, "input"))
}

fn starts_code_fence(rest: &str) -> bool {
    if rest.starts_with("~~~") {
        return true;
    }
    if !rest.starts_with("```") {
        return false;
    }
    let run = rest.bytes().take_while(|&b| b == b'`').count();
    let tail = &rest[run..];
    let first_line = tail.split_once('\n').map_or(tail, |(line, _)| line);
    // CommonMark §4.5：反引号围栏的 info string 不能包含反引号。
    !first_line.contains('`')
}

/// 返回可转发的前缀长度，区分完整的协议候选标记和分片尾部的半截定界符。
fn text_prefix(
    markdown: &mut Markdown,
    text: &str,
    block_start: Option<usize>,
    done: bool,
) -> (usize, bool) {
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        if block_start == Some(at) && markdown.prose() {
            // Quick 的思考隔开了两个正文块。给解析器一个逻辑行首并重置前段缩进，不改写正文。
            markdown.observe("\n");
        }
        if markdown.prose()
            && (rest.starts_with(TOOL_OPEN)
                || (markdown.at_line_start() && starts_code_fence(rest)))
        {
            return (at, true);
        }
        if !done && markdown.prose() && TOOL_OPEN.starts_with(rest) {
            break;
        }
        let Some(width) = markdown.literal_width(rest, done) else {
            break;
        };
        // 缓存中可能已有多段正文，不能把下一段的缩进并入上一段文字。
        let width = if let Some(next) = block_start
            && next > at
            && next < at + width
            && text[next..].starts_with(' ')
        {
            next - at
        } else {
            width
        };
        markdown.observe(&rest[..width]);
        at += width;
    }
    (at, false)
}

fn tagged_calls(
    payload: &str,
    allowed: &HashSet<String>,
) -> Result<Vec<ToolCallReply>, ToolCallError> {
    let body = payload.trim_end();
    let mut envelopes = parse_envelopes(body);
    // 标签已闭合时，只补全缺失的外层对象，不补写参数值。
    if envelopes.is_empty()
        && body.ends_with('}')
        && let Ok(value) = serde_json::from_str::<Value>(&format!("{body}}}"))
        && value["name"].is_string()
        && value["arguments"].is_object()
    {
        envelopes.push(value);
    }
    replies_from(envelopes, allowed, "arguments")
}

fn extract_bare_tool_call(text: &str, allowed: &HashSet<String>) -> Option<Vec<ToolCallReply>> {
    if allowed.is_empty() || !text.trim_start().starts_with(['{', '[']) {
        return None;
    }
    let calls = parse_envelopes(text);
    if calls
        .iter()
        .any(|call| call.get("arguments").is_none() || call.get("status").is_some())
    {
        return None;
    }
    replies_from(calls, allowed, "arguments").ok()
}

// 兼容旧客户端的独立 JSON 块。文档示例可能也有 name 和 arguments，
// 因此不在围栏里容错修复参数，也不接受额外字段或嵌套的 tool_calls。
fn legacy_json_block(payload: &str, allowed: &HashSet<String>) -> Option<Vec<ToolCallReply>> {
    let call: Value = serde_json::from_str(payload).ok()?;
    if call.as_object()?.len() != 2 || !call["arguments"].is_object() {
        return None;
    }
    replies_from(vec![call], allowed, "arguments").ok()
}

pub fn parse_client_tool_calls(
    text: &str,
    allowed: &HashSet<String>,
) -> Result<(String, Vec<ToolCallReply>), ToolCallError> {
    parse_tool_reply(text, allowed, true, None)
}

fn parse_tool_reply(
    text: &str,
    allowed: &HashSet<String>,
    allow_bare: bool,
    block_start: Option<usize>,
) -> Result<(String, Vec<ToolCallReply>), ToolCallError> {
    let mut indent = Markdown::default();
    indent.observe(&text[..text.len() - text.trim_start().len()]);
    if allow_bare && indent.prose() {
        if let Some(calls) = json_tool_request(text, allowed) {
            return Ok((String::new(), calls?));
        }
        if let Some(calls) = extract_bare_tool_call(text, allowed) {
            return Ok((String::new(), calls));
        }
    }

    let mut markdown = Markdown::default();
    let mut fences = Vec::new();
    let mut tags = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let (prefix, _) = text_prefix(
            &mut markdown,
            &text[at..],
            block_start.and_then(|i| i.checked_sub(at)),
            true,
        );
        at += prefix;
        let rest = &text[at..];
        if rest.is_empty() {
            break;
        }
        if let Some(payload) = rest.strip_prefix(TOOL_OPEN) {
            let Some((body, after)) = payload.split_once(TOOL_CLOSE) else {
                let candidate = payload.trim_start();
                if candidate.starts_with(['{', '[']) || candidate.starts_with("```") {
                    return Err(ToolCallError::Incomplete);
                }
                break;
            };
            let end = text.len() - after.len();
            tags.push((at..end, body));
            markdown.observe(&text[at..end]);
            at = end;
            continue;
        }

        // 整块跳过普通围栏，避免再用旧标签或裸参数协议扫描其内部示例。
        let mut markers = MARKDOWN_FENCE.captures_iter(rest);
        let opening = markers.next().unwrap();
        let ticks = &opening[1];
        let json = opening[2].trim().eq_ignore_ascii_case("json");
        let body = opening.get(0).unwrap().end();
        let closing = markers.find(|m| m[2].trim().is_empty() && m[1].starts_with(ticks));
        let Some(close) = closing else {
            if json && json_tool_request(&rest[body..], allowed).is_some() {
                return Err(ToolCallError::Incomplete);
            }
            break;
        };
        let span = close.get(0).unwrap();
        if json {
            let legacy = ticks == "```" && &close[1] == "```";
            fences.push((at..at + span.end(), &rest[body..span.start()], legacy));
        }
        markdown.observe(&rest[..span.end()]);
        at += span.end();
    }

    // 从末尾识别连续的工具请求。后面仍有解释或其他代码的示例按原文保留。
    let mut end = text.len();
    let mut replies = Vec::new();
    for (span, payload, legacy) in fences.into_iter().rev() {
        if !text[span.end..end].trim().is_empty() {
            break;
        }
        if let Some(calls) = json_tool_request(payload, allowed) {
            replies.extend(calls?.into_iter().rev());
            end = span.start;
        } else if legacy
            && allow_bare
            && replies.is_empty()
            && text[..span.start].trim().is_empty()
            && let Some(calls) = legacy_json_block(payload, allowed)
        {
            return Ok((String::new(), calls));
        } else {
            break;
        }
    }
    if !replies.is_empty() {
        replies.reverse();
        return Ok((text[..end].trim().to_owned(), replies));
    }
    if tags.is_empty() {
        return Ok((text.to_owned(), replies));
    }
    let mut clean = String::new();
    let mut copied = 0;
    for (span, payload) in tags {
        clean.push_str(&text[copied..span.start]);
        replies.extend(tagged_calls(payload, allowed)?);
        copied = span.end;
    }
    clean.push_str(&text[copied..]);
    Ok((clean.trim().to_owned(), replies))
}

/// 流式转发助手文本，同时暂存可能包含工具请求的片段。
pub struct BridgeStream {
    allowed: HashSet<String>,
    markdown: Markdown,
    pending: String,
    emitted: bool,
    held: bool,
    block_start: Option<usize>,
}

impl BridgeStream {
    pub fn new(allowed: HashSet<String>) -> Self {
        Self {
            allowed,
            markdown: Markdown::default(),
            pending: String::new(),
            emitted: false,
            held: false,
            block_start: None,
        }
    }

    pub(crate) fn reasoning(&mut self) {
        self.block_start = Some(self.pending.len());
    }

    pub fn push(&mut self, delta: &str) -> Option<String> {
        self.pending.push_str(delta);
        if delta.is_empty() || self.held {
            return None;
        }
        if !self.emitted {
            let lead = self.pending.trim_start();
            if lead.is_empty() {
                return None;
            }
            if lead.starts_with('{') || (!self.allowed.is_empty() && lead.starts_with('[')) {
                self.held = true;
                return None;
            }
        }
        let (at, held) = text_prefix(&mut self.markdown, &self.pending, self.block_start, false);
        self.held = held;
        if at == 0 {
            return None;
        }
        if !self.emitted && self.pending[..at].trim().is_empty() {
            // 连同空白一起保留，让完整围栏的缩进只计算一次。
            self.markdown = Markdown::default();
            return None;
        }
        self.block_start = self.block_start.and_then(|i| i.checked_sub(at));
        let ready = self.pending[..at].to_string();
        self.pending.drain(..at);
        self.emitted = true;
        Some(ready)
    }

    pub fn finish(&mut self) -> Result<(Option<String>, Vec<ToolCallReply>), ToolCallError> {
        let rest = std::mem::take(&mut self.pending);
        let (text, replies) =
            parse_tool_reply(&rest, &self.allowed, !self.emitted, self.block_start)?;
        let tail = (!text.is_empty()
            && (!text.trim().is_empty() || (self.emitted && replies.is_empty())))
        .then_some(text);
        Ok((tail, replies))
    }
}

#[cfg(test)]
pub(crate) fn test_repair_json_payload(raw: &str) -> String {
    repair_json_payload(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST: &str =
        "```json\n{\"status\":\"need_tool\",\"calls\":[{\"name\":\"Read\",\"input\":{}}]}\n```";
    const TAGGED: &str = r#"<client_tool_call>{"name":"Read","arguments":{}}</client_tool_call>"#;

    fn assert_literal(text: &str) {
        let allowed = [String::from("Read")].into();
        let expected = (text.to_string(), Vec::new());
        assert_eq!(parse_client_tool_calls(text, &allowed).unwrap(), expected);
        for (split, _) in text.char_indices() {
            let mut bridge = BridgeStream::new(allowed.clone());
            let mut out = bridge.push(&text[..split]).unwrap_or_default();
            out.push_str(&bridge.push(&text[split..]).unwrap_or_default());
            let (tail, calls) = bridge.finish().unwrap();
            out.push_str(&tail.unwrap_or_default());
            assert_eq!((out, calls), expected, "split at {split}");
        }
    }

    #[test]
    fn legacy_tags_in_markdown_are_literal() {
        for example in [
            format!("```xml\n{TAGGED}\n```"),
            format!("示例 `{TAGGED}`。"),
            format!("    {TAGGED}"),
            format!("> {TAGGED}"),
            format!("\\{TAGGED}"),
            format!("~~~text\n{TAGGED}\n~~~"),
            "```xml\n<client_tool_call>{}\n```".to_string(),
        ] {
            assert_literal(&example);
        }
    }

    #[test]
    fn code_examples_do_not_fall_back_to_bare_tool_calls() {
        let bare = r#"{"name":"Read","arguments":{}}"#;
        for example in [
            format!("```python\n{bare}\n```"),
            format!("~~~json\n{bare}\n~~~"),
            format!("````json\n{bare}\n````"),
            format!("```json\n{bare}"),
            format!("示例\n```json\n{bare}\n```"),
            "```json\n{\"status\":\"ok\",\"name\":\"Read\",\"arguments\":{}}\n```".to_string(),
            "```json\n{\"name\":\"Read\",\"arguments\":{},\"example\":true}\n```".to_string(),
        ] {
            assert_literal(&example);
        }
    }

    #[test]
    fn consecutive_tool_fences_keep_order_without_an_empty_text_block() {
        let input = format!("\r\n  {REQUEST}\n\n{}\n", REQUEST.replace("Read", "Edit"))
            .replace("```", "~~~");
        for (split, _) in input.char_indices() {
            let mut bridge = BridgeStream::new(["Read".into(), "Edit".into()].into());
            assert!(bridge.push(&input[..split]).is_none());
            assert!(bridge.push(&input[split..]).is_none());
            let (text, calls) = bridge.finish().unwrap();
            assert!(text.is_none());
            let names: Vec<_> = calls.iter().map(|call| call.name.as_str()).collect();
            assert_eq!(names, ["Read", "Edit"]);
        }
    }

    #[test]
    fn ordinary_text_splits_are_not_new_fences() {
        for example in [
            format!("示例{REQUEST}"),
            format!("Example: {REQUEST}"),
            format!("````markdown\n{REQUEST}\n````"),
            format!("````json\n{REQUEST}\n````"),
            format!("~~~markdown\n{REQUEST}\n~~~"),
            format!("    {}", REQUEST.replace('\n', "\n    ")),
            format!("> {}", REQUEST.replace('\n', "\n> ")),
            format!("    {}", REQUEST.lines().nth(1).unwrap()),
            "    {\"name\":\"Read\",\"arguments\":{}}".to_owned(),
            format!("示例：\n{REQUEST}\n\n以上是示例。"),
        ] {
            assert_literal(&example);
        }
    }

    fn interleaved(
        before: &str,
        after: &str,
    ) -> Result<(String, Vec<ToolCallReply>), ToolCallError> {
        let mut bridge = BridgeStream::new([String::from("Read")].into());
        let mut text = bridge.push(before).unwrap_or_default();
        bridge.reasoning();
        bridge.reasoning();
        for ch in after.chars() {
            if let Some(ready) = bridge.push(ch.encode_utf8(&mut [0; 4])) {
                text.push_str(&ready);
            }
        }
        let (tail, calls) = bridge.finish()?;
        text.push_str(&tail.unwrap_or_default());
        Ok((text, calls))
    }

    #[test]
    fn thinking_separates_prose_from_a_tool_fence_only() {
        for before in ["正在检查。", "```json\n{\"example\":1}\n```\n正在检查。"] {
            let (text, calls) = interleaved(before, REQUEST).unwrap();
            assert_eq!(text, before);
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].name, "Read");
        }
        let held = "```text\n示例\n```\n正在检查。";
        let (text, calls) = interleaved(held, &format!("  {REQUEST}")).unwrap();
        assert_eq!(text, held);
        assert_eq!(calls.len(), 1);
        for (before, after) in [
            ("说明", "正文".to_owned()),
            ("说明", format!("行内{REQUEST}")),
            (
                "说明",
                "```json\n{\"name\":\"Read\",\"arguments\":{}}\n```".to_owned(),
            ),
            ("说明", format!("{REQUEST}\n\n以上是示例。")),
            ("说明 `", format!("{REQUEST}\n`")),
            ("````markdown\n", format!("{REQUEST}\n````")),
            ("```xml\n", format!("{TAGGED}\n```")),
        ] {
            assert_eq!(
                interleaved(before, &after).unwrap(),
                (format!("{before}{after}"), vec![])
            );
        }
        assert!(matches!(
            interleaved("说明", &REQUEST.replace("Read", "Unavailable")),
            Err(ToolCallError::Unavailable)
        ));
        assert!(matches!(
            interleaved("说明", REQUEST.trim_end_matches('`')),
            Err(ToolCallError::Incomplete)
        ));
    }

    #[test]
    fn json_stream_keeps_markdown_and_decodes_write_input() {
        let allowed = ["client_Write".into(), "Read".into()].into();
        let ordinary =
            "Example\n\n```json\n{\"status\":\"ok\",\"file_path\":\"example.html\"}\n```";
        let input = json!({"file_path":r"C:\测试\页.html","content":"<h1>中文</h1>\n```\n"});
        let request = json!({"status":"need_tool","calls":[
            {"name":"client_Write","input":input},
            {"name":"Read","input":{"file_path":"report.txt"}}
        ]});
        let mut bridge = BridgeStream::new(allowed);
        assert_eq!(bridge.push("Example\n\n").as_deref(), Some("Example\n\n"));
        assert!(bridge.push("``").is_none());
        assert!(
            bridge
                .push(&format!("{}\n\n``", &ordinary["Example\n\n``".len()..]))
                .is_none()
        );
        assert!(bridge.push(&format!("`json\n{request}\n``")).is_none());
        assert!(bridge.push("`").is_none());
        let (tail, calls) = bridge.finish().unwrap();
        assert_eq!(tail.as_deref(), Some(&ordinary["Example\n\n".len()..]));
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "client_Write");
        assert_eq!(
            serde_json::from_str::<Value>(&calls[0].arguments).unwrap(),
            input
        );
        assert_eq!(calls[1].name, "Read");
    }

    #[test]
    fn json_requests_require_complete_allowed_calls() {
        let allowed = ["Read".into()].into();
        let bare = r#"{"status":"need_tool","calls":[{"name":"Read","input":{}}]}"#;
        assert_eq!(parse_client_tool_calls(bare, &allowed).unwrap().1.len(), 1);
        assert!(matches!(
            parse_client_tool_calls(bare, &HashSet::new()),
            Err(ToolCallError::Unavailable)
        ));
        let mut stream = BridgeStream::new(HashSet::new());
        assert!(stream.push(&bare[..1]).is_none());
        assert!(stream.push(&bare[1..]).is_none());
        assert!(matches!(stream.finish(), Err(ToolCallError::Unavailable)));
        assert!(matches!(
            parse_client_tool_calls(&format!("```json\n{bare}"), &allowed),
            Err(ToolCallError::Incomplete)
        ));
        let sample = format!("Example code\n\n````md\n```json\n{bare}\n```\n````");
        assert_eq!(
            parse_client_tool_calls(&sample, &allowed).unwrap(),
            (sample, vec![])
        );
        assert!(matches!(
            parse_client_tool_calls(
                r#"{"status":"need_tool","calls":[{"name":"Read","input":"missing object"}]}"#,
                &allowed
            ),
            Err(ToolCallError::Invalid)
        ));
    }

    #[test]
    fn compact_descriptions_match_normalize_then_truncate_at_every_boundary() {
        for description in ["", " \t\n", "  取🙂值\n  file\t名  ", "a\u{3000}b\r\nc"] {
            let tool = ToolDef {
                name: "Read".into(),
                description: Some(description.into()),
                parameters: None,
            };
            let normalized = description.split_whitespace().collect::<Vec<_>>().join(" ");
            for max in 0..=normalized.chars().count() + 1 {
                let prefix: String = normalized.chars().take(max).collect();
                let expected = if prefix.is_empty() {
                    "- Read()".to_owned()
                } else {
                    let suffix = if prefix == normalized { "" } else { "…" };
                    format!("- Read(): {prefix}{suffix}")
                };
                assert_eq!(signature(&tool, max), expected);
            }
        }
    }

    #[test]
    fn compact_prompt_keeps_required_fields_inside_arrays() {
        let tools = [json!({
            "function": {"name":"update_plan", "parameters": {
                "type":"object", "required":["items"], "properties":{
                    "items":{"type":"array","items":{
                        "type":"object", "required":["content","status"], "properties":{
                            "content":{"type":"string"},
                            "status":{"enum":["pending","in_progress","completed"]}
                        }
                    }}
                }
            }}
        })];
        let prompt = build_tool_bridge_prompt(
            &tool_definitions(Some(&tools), None),
            &parse_tool_choice(None),
            &BTreeMap::new(),
            true,
            ToolDetail::Desc(0),
        );
        assert!(prompt.contains("content*: string"));
        assert!(prompt.contains(r#"status*: "pending"|"in_progress"|"completed""#));
        assert!(!prompt.contains("quoted here-document"));
    }

    #[test]
    fn every_tool_detail_asks_to_inspect_client_files_first() {
        let tools = [json!({"function": {"name": "Read"}})];
        let defs = tool_definitions(Some(&tools), None);
        for &detail in TOOL_DETAILS {
            let prompt = build_tool_bridge_prompt(
                &defs,
                &parse_tool_choice(None),
                &BTreeMap::new(),
                true,
                detail,
            );
            assert!(prompt.contains("inspect it with a client tool before answering"));
            assert!(prompt.contains("reading the file or parsing its format failed"));
        }
        assert!(
            build_tool_bridge_prompt(
                &[],
                &parse_tool_choice(None),
                &BTreeMap::new(),
                true,
                ToolDetail::Full,
            )
            .is_empty()
        );
    }

    #[test]
    fn bridge_stream_repairs_typographic_json_quotes() {
        let mut stream = BridgeStream::new([String::from("Bash")].into());
        assert!(stream.push("<client_tool").is_none());
        let rest = r#"_call>{“name”:“Bash”,“arguments”:{“command”:“cd \"$TEMP\" && printf '%s' '“示例”'”,“description”:“读取示例”}}</client_tool_call>"#;
        assert!(stream.push(rest).is_none());
        let (tail, calls) = stream.finish().unwrap();
        assert!(tail.is_none());
        assert_eq!(calls.len(), 1);
        let arguments: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(
            arguments["command"],
            r#"cd "$TEMP" && printf '%s' '“示例”'"#
        );
    }

    #[test]
    fn tagged_tool_call_can_recover_its_outer_closing_brace() {
        let allowed = [String::from("Bash")].into();
        let payload = r#"{"name":"Bash","arguments":{"command":"python -c \"\nprint('示例')\n\"","description":"读取示例"}"#;
        let tagged = format!("{TOOL_OPEN}{payload}{TOOL_CLOSE}");
        let (text, calls) = parse_client_tool_calls(&tagged, &allowed).unwrap();
        assert!(text.is_empty());
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "Bash");
        let arguments: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(arguments["command"], "python -c \"\nprint('示例')\n\"");

        let (_, bare_calls) = parse_client_tool_calls(payload, &allowed).unwrap();
        assert!(bare_calls.is_empty());
        let incomplete_payload = payload.strip_suffix('}').unwrap();
        let incomplete = format!("{TOOL_OPEN}{incomplete_payload}{TOOL_CLOSE}");
        assert!(matches!(
            parse_client_tool_calls(&incomplete, &allowed),
            Err(ToolCallError::Invalid)
        ));
        assert!(matches!(
            parse_client_tool_calls(&tagged, &HashSet::new()),
            Err(ToolCallError::Unavailable)
        ));
    }

    #[test]
    fn bridge_stream_does_not_publish_unusable_tagged_calls() {
        let mut stream = BridgeStream::new([String::from("Read")].into());
        let raw = r#"<client_tool_call>{"name":"Bash","arguments":{"command":"printf demo"}}</client_tool_call>"#;
        assert!(stream.push(raw).is_none());
        assert!(matches!(stream.finish(), Err(ToolCallError::Unavailable)));
    }

    #[test]
    fn bridge_stream_keeps_prose_but_rejects_an_incomplete_tool_call() {
        let mut stream = BridgeStream::new(HashSet::new());
        assert_eq!(
            stream.push("The marker is <client_tool_call>.").as_deref(),
            Some("The marker is ")
        );
        let (tail, calls) = stream.finish().unwrap();
        assert_eq!(tail.as_deref(), Some("<client_tool_call>."));
        assert!(calls.is_empty());

        let mut stream = BridgeStream::new([String::from("Read")].into());
        assert!(stream.push(r#"<client_tool_call>{"name":"Read""#).is_none());
        assert!(matches!(stream.finish(), Err(ToolCallError::Incomplete)));
    }

    #[test]
    fn test_bridge_stream_splits_marker() {
        let allowed: HashSet<String> = ["read_file"].into_iter().map(String::from).collect();
        let mut s = BridgeStream::new(allowed);
        let mut out = String::new();
        for piece in [
            "Hello ",
            "<client_",
            "tool_call>{\"name\":\"read_file\",\"arguments\":{\"path\":\"a.rs\"}}</client_tool_call>",
        ] {
            if let Some(t) = s.push(piece) {
                out.push_str(&t);
            }
        }
        let (tail, calls) = s.finish().unwrap();
        if let Some(t) = tail {
            out.push_str(&t);
        }
        assert_eq!(out, "Hello ");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read_file");
    }

    #[test]
    fn test_bare_json_call() {
        let allowed: HashSet<String> = ["bash"].into_iter().map(String::from).collect();
        let mut s = BridgeStream::new(allowed);
        assert!(
            s.push("```json\n{\"name\":\"bash\",\"arguments\":{\"cmd\":\"ls\"}}\n```")
                .is_none()
        );
        let (tail, calls) = s.finish().unwrap();
        assert!(tail.is_none());
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "bash");
    }

    #[test]
    fn test_unescaped_quotes_in_shell_command_case1() {
        let allowed: HashSet<String> = ["Bash"].into_iter().map(String::from).collect();
        let leaked = r#"<client_tool_call>{"name":"Bash","arguments":{"command":"for d in /Users/e7ic/.codex/worktrees/v126-1-trip-fixes /Users/e7ic/.codex/worktrees/v126-back-school-qa; do rm "$d/.codex-worktree-name" && rmdir "$d" && echo "已删除 $d"; done; echo '--- worktree 列表:'; git worktree list; echo '--- chore/261124 与 main 差异:'; git rev-parse chore/261124 main","description":"删除两个只剩空标记文件的 codex 残留目录，并复核结果"}}</client_tool_call>"#;
        let (clean, calls) = parse_client_tool_calls(leaked, &allowed).unwrap();
        assert!(clean.is_empty());
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "Bash");
        let parsed: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert!(
            parsed["command"]
                .as_str()
                .unwrap()
                .contains(r#"rm "$d/.codex-worktree-name""#)
        );
        assert!(
            parsed["command"]
                .as_str()
                .unwrap()
                .contains(r#"echo "已删除 $d""#)
        );
        assert_eq!(
            parsed["description"],
            "删除两个只剩空标记文件的 codex 残留目录，并复核结果"
        );
    }

    #[test]
    fn test_unescaped_quotes_with_bracket_and_subshell_case2() {
        let allowed: HashSet<String> = ["Bash"].into_iter().map(String::from).collect();
        let leaked = r#"<client_tool_call>{"name":"Bash","arguments":{"command":"for d in /Users/e7ic/.codex/worktrees/v126-1-trip-fixes /Users/e7ic/.codex/worktrees/v126-back-school-qa; do if [ -e "$d" ]; then echo "仍存在：$d"; ls -la "$d"; else echo "已不存在：$d"; fi; done; echo '--- worktree 列表:'; git worktree list; echo '--- .git/worktrees 元数据:'; ls -la "$(git rev-parse --git-common-dir)/worktrees" 2>&1","description":"核实两个 codex 残留目录和 worktree 元数据是否已删除"}}</client_tool_call>"#;
        let mut stream = BridgeStream::new(allowed);
        assert!(stream.push(&leaked[..40]).is_none());
        assert!(stream.push(&leaked[40..]).is_none());
        let (tail, calls) = stream.finish().unwrap();
        assert!(tail.is_none());
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "Bash");
        let parsed: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert!(
            parsed["command"]
                .as_str()
                .unwrap()
                .contains(r#"if [ -e "$d" ];"#)
        );
        assert!(
            parsed["command"]
                .as_str()
                .unwrap()
                .contains(r#"ls -la "$(git rev-parse --git-common-dir)/worktrees" 2>&1"#)
        );
    }

    #[test]
    fn test_repair_invalid_escapes_and_raw_newlines() {
        let allowed: HashSet<String> = ["Grep", "Bash"].into_iter().map(String::from).collect();
        let raw = "<client_tool_call>{\"name\":\"Grep\",\"arguments\":{\"pattern\":\"foo\\d+\\s+\",\"note\":\"line1\nline2\",}}</client_tool_call>";
        let (clean, calls) = parse_client_tool_calls(raw, &allowed).unwrap();
        assert!(clean.is_empty());
        assert_eq!(calls.len(), 1);
        let parsed: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(parsed["pattern"], r"foo\d+\s+");
        assert_eq!(parsed["note"], "line1\nline2");
    }
}
