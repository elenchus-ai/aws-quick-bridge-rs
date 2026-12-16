//! 零外部依赖确定性属性测试套件（SplitMix64 生成器 + 反例缩减）。
//!
//! 将历史缺陷与形式化隐式不变量转化为随机输入空间与状态机动作序列校验，
//! 覆盖 Markdown、工具桥、回复标记、分片重组、二进制帧、账号导入/SSRF、
//! 账号池并发与日志环形缓冲、线程状态机、帧预算截断、配置/路由与 UTF-16 桌面凭据。

use crate::account_import::{
    AccountImporter, MAX_IMPORT_BYTES, test_bind_endpoints, test_parse_credential,
};
use crate::chat::{
    NormalizedUsage, ReplyMarkup, failure_from_error, test_longest_fit,
    test_longest_fit_json_bytes, test_middle_cut,
};
use crate::config::{
    AccountRecord, AccountsFile, BridgeConfig, Settings, advanced_supported, duration_ms,
    normalize_thinking_effort, resolve_quick_model,
};
use crate::desktop_account::test_read_session;
use crate::gateway::anthropic::test_effort_from_body;
use crate::gateway::claude_desktop;
use crate::gateway::test_normalize_route;
use crate::markdown::Markdown;
use crate::messages::{cjk_language, has_prompt_content, prompt_blocks, title_for};
use crate::oauth::{canonical_quick_tenant, is_aws_region, test_token_renewal_rejected};
use crate::pool::{AccountPool, LogLevel, NoAvailableAccount, RequestLogEntry};
use crate::qbs::unwrap_response;
use crate::threads::{ThreadHistory, ThreadPrompt, ThreadStore, digest, test_is_fresh};
use crate::toolbridge::{
    BridgeStream, ToolCallReply, client_write_aliases, parse_client_tool_calls,
    test_repair_json_payload,
};
use crate::upstream::{
    ChunkBuffer, FrameBudgetMeter, TurnInput, UpstreamError, UpstreamErrorKind, UpstreamSession,
    UpstreamUsage, frame_bytes, json_escaped_len, json_str_bytes, proxy_for, proxy_for_with,
    user_message,
};
use crate::wire::{aidp_decode, aidp_encode, event_stream_decode_all, event_stream_encode};
use chrono::Utc;
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

/// 确定性 SplitMix64 伪随机数生成器，保障 CI 中任意失败用例 100% 可复现。
struct Rng64(u64);

impl Rng64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn usize(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }

    fn range(&mut self, lo: usize, hi_inclusive: usize) -> usize {
        lo + self.usize(hi_inclusive - lo + 1)
    }

    fn bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }

    fn unicode_text(&mut self, max_chars: usize) -> String {
        const ALPHABET: &[char] = &[
            'a', 'b', 'c', 'Z', '0', '9', ' ', '\t', '\n', '\r', '`', '~', '\\', '<', '>', '[',
            ']', '"', '\'', '{', '}', ':', ',', '&', ';', '/', '.', '-', '_', '中', '文', '测',
            '试', 'あ', '한', '🙂', '𠮷',
        ];
        let len = self.usize(max_chars + 1);
        (0..len).map(|_| *self.pick(ALPHABET)).collect()
    }

    fn ascii_ident(&mut self, min_len: usize, max_len: usize) -> String {
        const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-";
        let len = self.range(min_len, max_len);
        (0..len).map(|_| *self.pick(CHARS) as char).collect()
    }

    fn utf8_splits<'a>(&mut self, text: &'a str, max_chunks: usize) -> Vec<&'a str> {
        let mut boundaries: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
        boundaries.push(text.len());
        if boundaries.len() <= 2 || max_chunks <= 1 {
            return vec![text];
        }
        let cuts = self.range(1, max_chunks.min(boundaries.len() - 1));
        let mut chosen = Vec::with_capacity(cuts + 1);
        for _ in 0..cuts {
            chosen.push(*self.pick(&boundaries));
        }
        chosen.sort_unstable();
        chosen.dedup();
        let mut parts = Vec::new();
        let mut prev = 0;
        for cut in chosen {
            if cut > prev {
                parts.push(&text[prev..cut]);
                prev = cut;
            }
        }
        if prev < text.len() {
            parts.push(&text[prev..]);
        }
        if parts.is_empty() {
            parts.push("");
        }
        parts
    }
}

/// 简单字符串反例缩减器：属性失败时自动寻找更短的最小反例便于排查。
fn shrink_str(input: &str, mut fails: impl FnMut(&str) -> bool) -> String {
    let mut best = input.to_owned();
    let mut changed = true;
    while changed && !best.is_empty() {
        changed = false;
        let boundaries: Vec<usize> = best.char_indices().map(|(i, _)| i).collect();
        for window in [boundaries.len() / 2, 1] {
            if window == 0 {
                continue;
            }
            for start_idx in (0..boundaries.len()).step_by(window) {
                let start = boundaries[start_idx];
                let end = boundaries
                    .get(start_idx + window)
                    .copied()
                    .unwrap_or(best.len());
                let candidate = format!("{}{}", &best[..start], &best[end..]);
                if fails(&candidate) {
                    best = candidate;
                    changed = true;
                    break;
                }
            }
            if changed {
                break;
            }
        }
    }
    best
}

fn normalize_calls(calls: Vec<ToolCallReply>) -> Vec<(String, String)> {
    calls.into_iter().map(|c| (c.name, c.arguments)).collect()
}

fn feed_markdown_whole(text: &str) -> (bool, bool) {
    let mut md = Markdown::default();
    let mut at = 0;
    while at < text.len() {
        let width = md.literal_width(&text[at..], true).unwrap();
        assert!(width > 0 && at + width <= text.len());
        md.observe(&text[at..at + width]);
        at += width;
    }
    (md.prose(), md.at_line_start())
}

fn feed_markdown_chunks(chunks: &[&str]) -> (bool, bool) {
    let mut md = Markdown::default();
    let mut pending = String::new();
    for chunk in chunks {
        pending.push_str(chunk);
        let mut at = 0;
        while at < pending.len() {
            let Some(width) = md.literal_width(&pending[at..], false) else {
                break;
            };
            assert!(width > 0 && at + width <= pending.len());
            md.observe(&pending[at..at + width]);
            at += width;
        }
        pending.drain(..at);
    }
    let mut at = 0;
    while at < pending.len() {
        let width = md.literal_width(&pending[at..], true).unwrap();
        md.observe(&pending[at..at + width]);
        at += width;
    }
    (md.prose(), md.at_line_start())
}

#[test]
fn prop_markdown_streaming_equivalence_and_commonmark_backtick_info() {
    let mut rng = Rng64::new(0x51a0_0001);
    const FRAGMENTS: &[&str] = &[
        "正文内容 ",
        "```foo```\n",
        "````bar````\n",
        "```rust\nlet x = 1;\n```\n",
        "~~~xml\n<tag/>\n~~~\n",
        "`inline` ",
        "    indented\n",
        "> quoted\n",
        "\\`escaped\\`\n",
        "\r\n",
        "  ",
        "中文🙂",
    ];
    for case in 0..300 {
        let count = rng.range(1, 8);
        let mut doc = String::new();
        for _ in 0..count {
            doc.push_str(rng.pick(FRAGMENTS));
        }
        let whole = feed_markdown_whole(&doc);
        let chunks = rng.utf8_splits(&doc, 10);
        let streamed = feed_markdown_chunks(&chunks);
        assert_eq!(
            streamed, whole,
            "case {case} mismatch for {doc:?} (chunks={chunks:?})"
        );
    }

    // 显式验证反例 #5：行首三反引号行内代码不得卡死围栏状态。
    for lead in ["", " ", "  ", "   ", "前文\n"] {
        let doc = format!("{lead}```foo```\n正文");
        assert_eq!(feed_markdown_whole(&doc), (true, false));
        for split in 0..=doc.len() {
            if !doc.is_char_boundary(split) {
                continue;
            }
            assert_eq!(
                feed_markdown_chunks(&[&doc[..split], &doc[split..]]),
                (true, false)
            );
        }
    }
}

#[test]
fn prop_toolbridge_stream_equivalence_protection_and_repair() {
    let mut rng = Rng64::new(0x51a0_0002);
    let allowed: HashSet<String> = ["Read", "Edit", "Bash", "client_Write"]
        .into_iter()
        .map(String::from)
        .collect();
    let req_block = |tool: &str, path: &str| {
        let body = json!({"status":"need_tool","calls":[{"name":tool,"input":{"path":path}}]});
        format!("```json\n{body}\n```")
    };

    // 1. 任意多段切分下流式与非流式恒等（含行首三反引号行内代码）
    for case in 0..250 {
        let prefix = match rng.usize(6) {
            0 => String::new(),
            1 => format!("正在读取 {}\n", rng.ascii_ident(2, 8)),
            2 => format!("```foo```\n说明 {}\n", rng.ascii_ident(1, 6)),
            3 => "```rust\nfn f() {}\n```\n说明\n".to_owned(),
            4 => "   ".to_owned(),
            _ => rng.unicode_text(24),
        };
        let suffix = if rng.bool() {
            format!(
                "\n{}",
                req_block(rng.pick(&["Read", "Edit", "Bash"]), "a/b.rs")
            )
        } else {
            String::new()
        };
        let full = format!("{prefix}{suffix}");
        let expected = parse_client_tool_calls(&full, &allowed)
            .map(|(t, c)| (t, normalize_calls(c)))
            .map_err(|e| e.to_string());
        let chunks = rng.utf8_splits(&full, 12);
        let run_stream = |parts: &[&str]| {
            let mut stream = BridgeStream::new(allowed.clone());
            let mut out = String::new();
            for part in parts {
                if let Some(ready) = stream.push(part) {
                    out.push_str(&ready);
                }
            }
            stream.finish().map(|(tail, calls)| {
                if let Some(t) = tail {
                    out.push_str(&t);
                }
                (out, normalize_calls(calls))
            })
        };
        let normalize_outcome = |res: Result<(String, Vec<(String, String)>), String>| {
            res.map(|(text, calls)| {
                if calls.is_empty() && !text.trim().is_empty() {
                    (text, calls)
                } else {
                    // 纯空白回复在流式 finish() 主动抑制，带工具调用的回复不撤回已发出的末尾空白；
                    // 非空白无工具回复须逐字节恒等。
                    (text.trim().to_owned(), calls)
                }
            })
        };
        let got = normalize_outcome(run_stream(&chunks).map_err(|e| e.to_string()));
        let expected_norm = normalize_outcome(expected);
        if got != expected_norm {
            let minimal = shrink_str(&full, |s| {
                let e = normalize_outcome(
                    parse_client_tool_calls(s, &allowed)
                        .map(|(t, c)| (t, normalize_calls(c)))
                        .map_err(|e| e.to_string()),
                );
                let mid = s.floor_char_boundary(s.len() / 2);
                let g = normalize_outcome(
                    run_stream(&[&s[..mid], &s[mid..]]).map_err(|e| e.to_string()),
                );
                g != e
            });
            panic!(
                "case {case} stream mismatch: minimal={minimal:?} got={got:?} expected={expected_norm:?}"
            );
        }
    }

    // 2. 反例 #5 与 #6 专项属性：行首 ```foo``` 及前导空格 + reasoning() 后 3 空格围栏
    for spaces_before in 0..=3 {
        for spaces_after in 0..=3 {
            let mut stream = BridgeStream::new(allowed.clone());
            let before = " ".repeat(spaces_before);
            let after = format!("{}{}", " ".repeat(spaces_after), req_block("Read", "x.rs"));
            let mut text = stream.push(&before).unwrap_or_default();
            stream.reasoning();
            if let Some(r) = stream.push(&after) {
                text.push_str(&r);
            }
            let (tail, calls) = stream.finish().unwrap();
            text.push_str(&tail.unwrap_or_default());
            assert_eq!(
                calls.len(),
                1,
                "spaces_before={spaces_before} spaces_after={spaces_after} text={text:?}"
            );
            assert_eq!(calls[0].name, "Read");
        }
    }
    let after_inline = format!("```foo```\n{}", req_block("Read", "inline.rs"));
    let (prose, calls) = parse_client_tool_calls(&after_inline, &allowed).unwrap();
    assert_eq!(prose, "```foo```");
    assert_eq!(calls.len(), 1);

    // 3. repair_json_payload：合法 JSON 保真 + 幂等 + 深层嵌套抗栈溢出（反例 #10）
    for _ in 0..200 {
        let val = json!({
            "name": rng.ascii_ident(1, 10),
            "arguments": {
                "path": format!("/tmp/{}/文件.txt", rng.ascii_ident(1, 8)),
                "count": rng.usize(10_000),
                "flag": rng.bool(),
                "items": [rng.ascii_ident(0, 6), rng.ascii_ident(0, 6)],
            }
        });
        let raw = val.to_string();
        let once = test_repair_json_payload(&raw);
        let parsed: Value = serde_json::from_str(&once).expect("valid json must stay valid");
        assert_eq!(parsed, val);
        let twice = test_repair_json_payload(&once);
        assert_eq!(serde_json::from_str::<Value>(&twice).unwrap(), val);
    }
    // 深层嵌套畸形 JSON：绝不栈溢出且快速结束
    let deep = format!("{}\"x\"{}", "{\"a\":".repeat(5_000), "}".repeat(5_000));
    let _ = test_repair_json_payload(&deep);

    // 4. client_write_aliases：无冲突双射
    for _ in 0..200 {
        let mut names = HashSet::new();
        for _ in 0..rng.range(1, 12) {
            let candidate = match rng.usize(6) {
                0 => "Write".to_owned(),
                1 => "write".to_owned(),
                2 => "WRITE".to_owned(),
                3 => "client_Write".to_owned(),
                4 => format!("client_write_{}", rng.range(2, 4)),
                _ => rng.ascii_ident(1, 10),
            };
            names.insert(candidate);
        }
        let aliases = client_write_aliases(&names);
        let mut seen_lower: HashSet<String> =
            names.iter().map(|n| n.to_ascii_lowercase()).collect();
        for (orig, alias) in &aliases {
            assert!(orig.eq_ignore_ascii_case("write"));
            assert!(
                seen_lower.insert(alias.to_ascii_lowercase()),
                "alias collision: {alias} in {names:?}"
            );
        }
        assert_eq!(
            aliases.len(),
            names
                .iter()
                .filter(|n| n.eq_ignore_ascii_case("write"))
                .count()
        );
    }
}

#[test]
fn prop_reply_markup_stream_equivalence_entities_and_fence_safety() {
    let mut rng = Rng64::new(0x51a0_0003);
    const PIECES: &[&str] = &[
        "前文说明。\n",
        "```foo```\n",
        "<decision question=\"选 &amp; 项？\"><option description=\"说明 &quot;A&quot;\">方案 &amp; A</option><option>方案 B</option></decision>",
        "<decision><option>继续</option><option>停止</option></decision>",
        "<artifact title=\"代码\" type=\"text/html\" language=\"html\"><div>```</div></artifact>",
        "<sources><invalid>\n```xml\n</sources>\n<decision><option>不应触发</option><option>保持原样</option></decision>\n```\n",
        "<sources><source id=\"a1b2c3\" title=\"文档\" url=\"https://example.com/a\">附注</source><source title=\"XSS\" url=\"javascript:alert(1)\"/></sources>",
        "引用[@a1b2c3]和普通[@nothex]。",
        "```xml\n<decision><option>1</option><option>2</option></decision>\n```\n",
    ];

    for case in 0..200 {
        let count = rng.range(1, 5);
        let mut input = String::new();
        for _ in 0..count {
            input.push_str(rng.pick(PIECES));
        }
        for native in [false, true] {
            let (expected_text, expected_call) = ReplyMarkup::render(input.clone(), native);
            let chunks = rng.utf8_splits(&input, 14);
            let mut stream = ReplyMarkup::new(native);
            let mut streamed = String::new();
            for chunk in &chunks {
                streamed.push_str(&stream.push(chunk));
            }
            let (tail, call) = stream.finish(true);
            streamed.push_str(&tail);
            assert_eq!(
                streamed, expected_text,
                "case {case} native={native} chunks={chunks:?}"
            );
            assert_eq!(
                call.as_ref().map(|c| (&c.name, &c.arguments)),
                expected_call.as_ref().map(|c| (&c.name, &c.arguments)),
                "case {case} tool mismatch"
            );
            assert!(
                !streamed.contains("](<javascript:"),
                "javascript URL must never render as link"
            );
        }
    }

    // 反例 #13 专项：无效 <sources> 内嵌开围栏不得令后续围栏内 <decision> 误执行
    let tricky = "<sources><invalid>\n```xml\n</sources>\n<decision><option>A</option><option>B</option></decision>\n```";
    let (rendered, call) = ReplyMarkup::render(tricky.to_owned(), true);
    assert!(call.is_none());
    assert_eq!(rendered, tricky);

    // Decision label XML 实体在 Markdown 与原生工具中解码一致
    let dec =
        "<decision question=\"Q\"><option>A &amp; B</option><option>C &lt; D</option></decision>";
    let (md, _) = ReplyMarkup::render(dec.to_owned(), false);
    assert!(md.contains("1. A & B"));
    assert!(md.contains("2. C < D"));
    let (_, tool) = ReplyMarkup::render(dec.to_owned(), true);
    let args: Value = serde_json::from_str(&tool.unwrap().arguments).unwrap();
    assert_eq!(args["questions"][0]["options"][0]["label"], "A & B");
    assert_eq!(args["questions"][0]["options"][1]["label"], "C < D");
}

#[test]
fn prop_chunk_buffer_conservation_atomicity_and_reassembly() {
    let mut rng = Rng64::new(0x51a0_0004);
    let ids = ["g1", "g2", "g3", "g4"];

    // 1. 状态机随机动作序列：字节守恒 + 上界 + 错误原子性（反例 #11）
    for _ in 0..200 {
        let max_groups = rng.range(1, 3);
        let max_bytes = rng.range(80, 512);
        let mut buf = ChunkBuffer::new_for_test(max_groups, max_bytes);
        for _ in 0..40 {
            let id = *rng.pick(&ids);
            let total = rng.range(1, 6) as u64;
            let index = rng.usize(total as usize + 1) as u64;
            let data = rng.unicode_text(64);
            let frame = json!({
                "chunk_id": id,
                "chunk_index": index,
                "total_chunks": total,
                "data": data,
            });
            let before_groups = buf.group_count();
            let before_bytes = buf.total_bytes();
            let result = buf.push_for_test(&frame);
            assert!(buf.group_count() <= max_groups);
            assert!(buf.total_bytes() <= max_bytes);
            assert_eq!(buf.total_bytes(), buf.expected_bytes());
            if result.is_err() {
                // 返回 Err 时不得破坏已有分组或改变字节计数
                assert_eq!(buf.group_count(), before_groups);
                assert_eq!(buf.total_bytes(), before_bytes);
            }
        }
    }

    // 2. 任意切分 + 乱序 + 重复重放 -> 精准还原并归零
    for _ in 0..200 {
        let payload = json!({
            "type": "text_delta",
            "payload": { "text": rng.unicode_text(80), "seq": rng.usize(999) }
        });
        let raw = payload.to_string();
        let parts = rng.utf8_splits(&raw, 12);
        let total = parts.len() as u64;
        let mut order: Vec<usize> = (0..parts.len()).collect();
        for i in (1..order.len()).rev() {
            let j = rng.usize(i + 1);
            order.swap(i, j);
        }
        // 在最后一片之前插入随机重复片
        let mut schedule = Vec::new();
        for &idx in &order {
            schedule.push(idx);
            if idx != *order.last().unwrap() && rng.bool() {
                schedule.push(idx);
            }
        }
        let mut buf = ChunkBuffer::default();
        let mut assembled = None;
        for idx in schedule {
            let frame = json!({
                "chunk_id": "re",
                "chunk_index": idx as u64,
                "total_chunks": total,
                "data": parts[idx],
            });
            if let Some(val) = buf.push_for_test(&frame).unwrap() {
                assembled = Some(val);
            }
        }
        assert_eq!(assembled, Some(payload));
        assert_eq!(buf.total_bytes(), 0);
        assert_eq!(buf.group_count(), 0);
    }
}

#[test]
fn prop_wire_roundtrip_crc_tamper_and_fuzz() {
    let mut rng = Rng64::new(0x51a0_0005);

    // 1. 合法多帧往返 + 单比特篡改必拒 + 尾部截断必拒（反例 #7）
    for _ in 0..200 {
        let h_count = rng.range(1, 4);
        let owned_headers: Vec<(String, String)> = (0..h_count)
            .map(|i| (format!("h{i}"), rng.ascii_ident(0, 32)))
            .collect();
        let header_refs: Vec<(&str, &str)> = owned_headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let payload_len = rng.usize(128);
        let payload: Vec<u8> = (0..payload_len).map(|_| rng.next_u64() as u8).collect();
        let encoded = event_stream_encode(&header_refs, &payload);
        let (msgs, consumed) = event_stream_decode_all(&encoded).unwrap();
        assert_eq!(consumed, encoded.len());
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].payload, payload);

        // 翻转任意单比特必被 CRC32 拒绝
        let flip_pos = rng.usize(encoded.len());
        let mut tampered = encoded.clone();
        tampered[flip_pos] ^= 1 << (rng.usize(8) as u8);
        assert!(
            event_stream_decode_all(&tampered).is_err(),
            "tampered byte {flip_pos} must be rejected"
        );

        // 合法 AIDP 帧后附加残缺尾部字节必被 aidp_decode 拒绝
        let sample = json!({"k": rng.ascii_ident(1, 16)}).to_string();
        let out = aidp_encode(&sample);
        let outer: Value = serde_json::from_slice(&out).unwrap();
        let srv = serde_json::to_vec(&json!({"payload": outer["payload"]["payload"]})).unwrap();
        let mut wrapped = event_stream_encode(&[(":message-type", "event")], &srv);
        assert_eq!(aidp_decode(&wrapped).unwrap(), vec![sample]);
        wrapped.extend_from_slice(&encoded[..encoded.len() / 2]);
        assert!(aidp_decode(&wrapped).is_err());
    }

    // 2. 1000 组随机字节模糊测试：永不 panic
    for _ in 0..1_000 {
        let len = rng.usize(128);
        let bytes: Vec<u8> = (0..len).map(|_| rng.next_u64() as u8).collect();
        let _ = event_stream_decode_all(&bytes);
        let _ = aidp_decode(&bytes);
    }
}

#[test]
fn prop_account_import_sanitization_and_ssrf_allowlist() {
    let mut rng = Rng64::new(0x51a0_0006);

    // 1. 任意 UTF-8 输入 preview 永不 panic；超 4 MiB 必拒
    for _ in 0..250 {
        let raw = rng.unicode_text(120);
        let _ = AccountImporter::preview(&raw);
    }
    let oversized = " ".repeat(MAX_IMPORT_BYTES + 1);
    assert!(AccountImporter::preview(&oversized).is_err());

    // 2. parse_credential 必清空全部 11 个非受信任字段，含 desktopCredential 必拒
    for _ in 0..150 {
        let mut obj = json!({
            "access": rng.ascii_ident(8, 24),
            "refresh": rng.ascii_ident(8, 24),
            "clientId": rng.ascii_ident(6, 16),
            "clientSecret": rng.ascii_ident(6, 16),
            "region": "us-east-1",
            "accountId": "spoofed-id",
            "email": "spoofed@evil.test",
            "actorArn": "arn:aws:iam::000:user/spoofed",
            "displayName": "spoofed",
            "accountName": "spoofed",
            "awsAccountId": "000000000000",
            "wsHost": "evil.test",
            "idToken": "spoofed.jwt.token",
            "issuerUrl": "https://evil.test",
            "redirectUri": "https://evil.test/cb",
        });
        let (rec, _) = test_parse_credential(obj.clone()).unwrap();
        assert!(rec.account_id.is_empty());
        assert!(rec.email.is_empty());
        assert!(rec.actor_arn.is_empty());
        assert!(rec.display_name.is_empty());
        assert!(rec.account_name.is_empty());
        assert!(rec.aws_account_id.is_empty());
        assert!(rec.ws_host.is_empty());
        assert!(rec.id_token.is_empty());
        assert!(rec.issuer_url.is_empty());
        assert!(rec.redirect_uri.is_empty());
        assert!(rec.desktop_credential.is_empty());

        obj["desktopCredential"] = json!("quickwork-local");
        assert!(test_parse_credential(obj).is_err());
    }

    // 3. canonical_quick_tenant 与 bind_endpoints 防 SSRF
    let cfg = Settings::from_options(json!({}).as_object().unwrap());
    for stage in ["prod", "beta", "integ", "dev"] {
        for region in ["us-east-1", "us-west-2", "eu-central-1", "ap-northeast-1"] {
            assert!(is_aws_region(region));
            let cell = format!("cell{:03}", rng.range(1, 999));
            let url =
                format!("https://{cell}.dp.appintegrations.{region}.{stage}.plato.ai.aws.dev/");
            let canon = canonical_quick_tenant(&url).expect("valid quick tenant");
            assert_eq!(
                canonical_quick_tenant(&canon).as_deref(),
                Some(canon.as_str())
            );
            // 伪造端口、路径、查询、凭据、后缀域名必拒
            for bad in [
                format!("http://{cell}.dp.appintegrations.{region}.{stage}.plato.ai.aws.dev"),
                format!("{canon}:8443"),
                format!("{canon}/extra"),
                format!("{canon}?a=1"),
                format!("{canon}#frag"),
                format!("{canon}.evil.com"),
                format!(
                    "https://user:pass@{cell}.dp.appintegrations.{region}.{stage}.plato.ai.aws.dev"
                ),
            ] {
                assert!(canonical_quick_tenant(&bad).is_none(), "must reject {bad}");
            }
            let mut rec: AccountRecord = serde_json::from_value(json!({
                "access": "tok",
                "region": region,
                "stage": stage,
                "tokenEndpoint": "https://evil.example/token",
            }))
            .unwrap();
            assert!(test_bind_endpoints(&mut rec, &cfg).is_err());
        }
    }
}

#[test]
fn prop_account_pool_state_machine_and_log_ring_liveness() {
    let mut rng = Rng64::new(0x51a0_0007);
    let dir = tempfile::tempdir().unwrap();
    let mut config = BridgeConfig::default();
    let max_conc = 3usize;
    config
        .options
        .insert("max_concurrency".into(), json!(max_conc));
    let accounts: Vec<AccountRecord> = (0..4)
        .map(|i| {
            serde_json::from_value(json!({
                "accountId": format!("acc-{i}"),
                "tenantUrl": "https://example.test",
                "access": format!("tok-{i}"),
                "email": format!("u{i}@example.test"),
            }))
            .unwrap()
        })
        .collect();
    let keys: Vec<String> = accounts.iter().map(AccountRecord::key).collect();
    let file = AccountsFile {
        primary_key: keys[0].clone(),
        accounts,
    };
    let pool = AccountPool::test_new(config, file.clone(), dir.path());

    // 1. 状态机随机交错操作：并发名额上界与零泄漏 + 极端冷却/过期时间无溢出
    let mut live = Vec::new();
    for _ in 0..300 {
        match rng.usize(7) {
            0..=2 => {
                let conv = format!("conv-{}", rng.usize(20));
                match pool.reserve_request(&conv, &HashSet::new(), None) {
                    Ok((_, mut handle)) => {
                        if rng.bool() {
                            handle.start();
                        }
                        live.push(handle);
                    }
                    Err(NoAvailableAccount::Busy | NoAvailableAccount::Unavailable) => {}
                }
            }
            3 if !live.is_empty() => {
                let idx = rng.usize(live.len());
                let handle = live.swap_remove(idx);
                if rng.bool() {
                    handle.finish("smart");
                } else {
                    drop(handle);
                }
            }
            4 => {
                let key = rng.pick(&keys);
                let secs = match rng.usize(4) {
                    0 => Some(u64::MAX),
                    1 => Some(0),
                    2 => Some(rng.usize(600) as u64),
                    _ => None,
                };
                if let Some(until) = pool.mark_cooldown(key, secs, "prop-cooldown") {
                    assert!(until > Utc::now().timestamp_millis());
                }
            }
            5 => {
                let conv = format!("conv-{}", rng.usize(1_200));
                pool.bind_session(&conv, rng.pick(&keys));
            }
            _ => {
                pool.test_apply_accounts_file(file.clone());
            }
        }
        let snap = pool.snapshot();
        assert_eq!(snap.active_requests, live.len());
        for acc in &snap.accounts {
            assert!(acc.active_requests <= max_conc);
        }
    }
    live.clear();
    assert_eq!(pool.snapshot().active_requests, 0);

    // 2. has_fresh_access 对极端负时间戳无下溢；same_refresh_identity 拒绝空 account_id 串号
    let min_exp: AccountRecord = serde_json::from_value(json!({
        "accountId": "a", "access": "t", "expires": i64::MIN
    }))
    .unwrap();
    assert!(!AccountPool::test_has_fresh_access(&min_exp));

    let only_email: AccountRecord = serde_json::from_value(json!({
        "email": "alice@example.test"
    }))
    .unwrap();
    let only_actor: AccountRecord = serde_json::from_value(json!({
        "actorArn": "arn:aws:iam::111:user/bob"
    }))
    .unwrap();
    assert!(!AccountPool::test_same_refresh_identity(
        &only_email,
        &only_actor
    ));

    // 3. LogRing 超 300 条后持续可读无停摆（反例 #3）
    let mut last_seq = pool.logs_since(0).0;
    let mut observed = Vec::new();
    for i in 1..=1_000usize {
        pool.push_log(RequestLogEntry {
            timestamp: Utc::now(),
            level: LogLevel::Info,
            api: "system".into(),
            requested_model: String::new(),
            resolved_model: String::new(),
            account: String::new(),
            status: 0,
            latency_ms: 0,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            context: None,
            message: format!("log-{i}"),
        });
        if i % 7 == 0 || i == 1_000 {
            let (next_seq, batch) = pool.logs_since(last_seq);
            assert!(next_seq > last_seq);
            observed.extend(batch.into_iter().map(|e| e.message));
            last_seq = next_seq;
        }
    }
    assert_eq!(observed.len(), 1_000);
    assert_eq!(observed.first().map(String::as_str), Some("log-1"));
    assert_eq!(observed.last().map(String::as_str), Some("log-1000"));

    // 4. OIDC 续期拒绝白名单属性
    for status in 100..=599u16 {
        let generic = test_token_renewal_rejected(status, "generic error");
        assert_eq!(generic, status == 401);
        if status != 400 && status != 401 && status != 403 {
            assert!(!test_token_renewal_rejected(status, "invalid_grant"));
        }
    }
}

#[tokio::test]
async fn prop_threads_store_bounds_busy_exclusion_and_clock_skew() {
    let mut rng = Rng64::new(0x51a0_0008);
    // 1. 时钟回拨 TTL 一致性（反例 #12）
    let now = 1_750_000_000_000i64;
    for skew_ms in [-59_999i64, -1, 0, 1, 86_399_999] {
        assert!(test_is_fresh(now, now - skew_ms));
    }
    assert!(!test_is_fresh(now, now + 60_001));
    assert!(!test_is_fresh(now, now - 86_400_000));

    // 2. 随机多轮对话入库、互斥占用与隐私无明文落盘
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("threads.json");
    let store = Arc::new(Mutex::new(ThreadStore::load(path.clone())));
    for i in 0..40 {
        let session = format!("secret-session-{i}-{}", rng.ascii_ident(6, 12));
        let prompt = format!("secret-prompt-{}", rng.ascii_ident(8, 16));
        let msgs = [json!({"role":"user","content": prompt})];
        let h1 = ThreadHistory::new(&session, "smart", "sys", &msgs);
        let acc = digest(&format!("acc-{}", i % 3));
        ThreadStore::remember(
            store.clone(),
            &h1,
            format!("tid-{i}"),
            acc.clone(),
            ThreadPrompt::default(),
            "answer",
            &[],
        )
        .await;
        let follow = [
            json!({"role":"user","content": prompt}),
            json!({"role":"assistant","content":"answer"}),
            json!({"role":"user","content":"next"}),
        ];
        let h2 = ThreadHistory::new(&session, "smart", "sys", &follow);
        let claimed = store.lock().match_thread(&acc, &h2).unwrap();
        assert_eq!(claimed.id, format!("tid-{i}"));
        assert!(store.lock().match_thread(&acc, &h2).is_none());
        store.lock().release(&claimed.id);
        assert!(store.lock().match_thread(&acc, &h2).is_some());
    }
    let persisted = std::fs::read_to_string(&path).unwrap();
    assert!(!persisted.contains("secret-session-"));
    assert!(!persisted.contains("secret-prompt-"));
}

#[test]
fn prop_middle_cut_longest_fit_and_budget_bounds() {
    let mut rng = Rng64::new(0x51a0_0009);
    for _ in 0..300 {
        let text = rng.unicode_text(240);
        let keep = rng.usize(260);
        let cut = test_middle_cut(&text, keep);
        assert!(cut.chars().count() <= keep);
        if keep == 0 {
            assert!(cut.is_empty());
        }
        if text.chars().count() <= keep {
            assert_eq!(cut, text);
        }

        // 任意单调字节上界预算下，只要空串合法，longest_fit 必满足预算（反例 #8）
        let budget = rng.usize(180);
        let fitted = test_longest_fit(&text, |s| s.len() <= budget);
        assert!(
            fitted.len() <= budget,
            "fitted len {} exceeded budget {} for text {:?}",
            fitted.len(),
            budget,
            text
        );

        // json_str_bytes 与 serde_json::to_string 精确字节等价（含控制字符与多字节 UTF-8）
        let mut with_ctrl = text.clone();
        with_ctrl.push((rng.usize(32) as u8) as char);
        with_ctrl.push('"');
        with_ctrl.push('\\');
        assert_eq!(
            json_str_bytes(&with_ctrl),
            serde_json::to_string(&with_ctrl).unwrap().len()
        );

        // 零分配双指针 longest_fit_json_bytes 必满足字节预算、未超限时原样保留，且在常规 ASCII 长串上与二分一致
        let fast = test_longest_fit_json_bytes(&with_ctrl, budget);
        assert!(
            json_escaped_len(&fast) <= budget,
            "fast len {} > budget {} for text {:?}",
            json_escaped_len(&fast),
            budget,
            with_ctrl
        );
        if json_escaped_len(&with_ctrl) <= budget {
            assert_eq!(fast, with_ctrl);
        }
        if budget == 0 {
            assert!(fast.is_empty());
        }
        let ascii = rng.ascii_ident(75, 140);
        assert_eq!(test_longest_fit_json_bytes(&ascii, ascii.len()), ascii);
        let ascii_budget = rng.range(70, ascii.len() - 2);
        assert_eq!(
            test_longest_fit_json_bytes(&ascii, ascii_budget),
            test_longest_fit(&ascii, |s| json_escaped_len(s) <= ascii_budget),
        );
    }

    // FrameBudgetMeter 与完整构造 user_message + frame_bytes 精确字节等价
    let cfg = Settings::from_options(json!({}).as_object().unwrap());
    let session = UpstreamSession {
        jwt: "tok".into(),
        ws_host: "example.test".into(),
        actor_arn: "arn:aws:iam::1:user/prop".into(),
        surface: cfg.surface.clone(),
        outpost_id: String::new(),
        working_session_id: String::new(),
    };
    let template = TurnInput {
        prompt: String::new(),
        model: "smart".into(),
        thread_id: "00000000-0000-4000-8000-000000000001".into(),
        title: "t".into(),
        system_prompt: String::new(),
        thinking_effort: "high".into(),
        web_search: false,
        resume: false,
        attachments: Vec::new(),
    };
    let meter = FrameBudgetMeter::new(&session, &cfg, &template);
    for i in 0..80 {
        let prompt = rng.unicode_text(120);
        let sys = match i % 4 {
            0 => String::new(),
            1 => "   \t\n ".to_string(),
            _ => rng.unicode_text(120),
        };
        let mut actual = template.clone();
        actual.prompt = prompt.clone();
        actual.system_prompt = sys.clone();
        assert_eq!(
            meter.measure(&prompt, &sys),
            frame_bytes(&user_message(&session, &cfg, &actual))
        );
    }
}

#[test]
fn prop_config_routing_thinking_durations_and_proxy() {
    let mut rng = Rng64::new(0x51a0_000a);

    // 1. duration_ms：极端值安全且永不使 Instant::now() + Duration 恐慌（反例 #9）
    for raw in [
        json!("999999999999999999h"),
        json!(1e20),
        json!("0.0001ms"),
        json!(-5),
        json!("0s"),
        json!("bad"),
    ] {
        let ms = duration_ms(Some(&raw), 5_000);
        assert!(ms >= 1);
        let _ = tokio::time::Instant::now() + Duration::from_millis(ms);
    }

    // 2. 思考档位归一化幂等 + Anthropic 预算单调分档
    let mut prev_rank = 0u8;
    for budget in [
        0u64, 1, 3_999, 4_000, 15_999, 16_000, 31_999, 32_000, 100_000,
    ] {
        let body = json!({
            "thinking": { "type": "enabled", "budget_tokens": budget }
        });
        let effort = test_effort_from_body(&body);
        let rank = match effort {
            None => 0,
            Some("low") => 1,
            Some("medium") => 2,
            Some("high") => 3,
            Some("max") => 4,
            other => panic!("unexpected effort {other:?}"),
        };
        assert!(rank >= prev_rank);
        prev_rank = rank;
        if let Some(e) = effort {
            let norm =
                normalize_thinking_effort(&format!("  {}  ", e.to_ascii_uppercase())).unwrap();
            assert_eq!(normalize_thinking_effort(norm), Some(norm));
        }
    }
    assert_eq!(
        test_effort_from_body(&json!({"thinking": {"type": "disabled"}})),
        Some("off")
    );

    // 3. Claude Desktop 模型发现首项一致且全量反解
    for default_mode in ["smart", "balanced", "fast", "auto"] {
        let confirmed = HashSet::from(["smart", "auto"]);
        let models = claude_desktop::list_models(default_mode, &confirmed);
        let first = models[0]["id"].as_str().unwrap();
        assert_eq!(resolve_quick_model(first), Some(default_mode));
        for entry in &models {
            let id = entry["id"].as_str().unwrap();
            assert!(resolve_quick_model(id).is_some());
        }
    }

    // 4. advanced_supported 三值逻辑 + normalize_route 幂等 + unwrap_response 防截断
    assert_eq!(
        advanced_supported(
            &json!({"advanced_mode_enabled": false, "model_slots": [{"id":"advanced","enabled":true}]})
        ),
        Some(false)
    );
    assert_eq!(advanced_supported(&json!({})), None);
    for _ in 0..100 {
        let path = format!(
            "{}/{}{}",
            if rng.bool() { "/v1/v1" } else { "/v10" },
            rng.ascii_ident(1, 8),
            if rng.bool() { "/" } else { "" }
        );
        let n1 = test_normalize_route(&path);
        let n2 = test_normalize_route(&n1);
        assert_eq!(n1, n2);
        if path.starts_with("/v10") {
            assert!(n1.starts_with("/v10"));
        }
    }
    let (status, _) = unwrap_response(&json!({"status": 65536u64, "body": {}}).to_string());
    assert_eq!(status, 200);

    // 5. NO_PROXY="*" 通配符生效（反例 #4，无全局环境变量竞态）
    let cfg = Settings::from_options(json!({}).as_object().unwrap());
    assert_eq!(proxy_for("wss://127.0.0.1:443/ws", &cfg), "");
    for no_proxy in ["*", "example.com, *", "  *  , .internal"] {
        let got = proxy_for_with(
            "wss://cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev/ws",
            &cfg,
            |k| match k {
                "NO_PROXY" => Some(no_proxy.to_owned()),
                "HTTPS_PROXY" => Some("http://127.0.0.1:7890".to_owned()),
                _ => None,
            },
        );
        assert_eq!(got, "", "NO_PROXY={no_proxy:?} must bypass proxy");
    }
    let proxied = proxy_for_with(
        "wss://cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev/ws",
        &cfg,
        |k| match k {
            "NO_PROXY" => Some("example.com".to_owned()),
            "HTTPS_PROXY" => Some("http://127.0.0.1:7890".to_owned()),
            _ => None,
        },
    );
    assert_eq!(proxied, "http://127.0.0.1:7890");
    let _ = failure_from_error(
        &UpstreamError::new(UpstreamErrorKind::Quota, "used up", 429),
        None,
    );
    let u = NormalizedUsage::from_upstream(&UpstreamUsage {
        prompt: u64::MAX,
        completion: 10,
        total: u64::MAX,
        cache_read: 100,
        cache_write: 0,
        resolved_model_id: String::new(),
        context: None,
    });
    assert!(u.input_non_cached() <= u.prompt_tokens);
}

#[test]
fn prop_desktop_utf16_chunk_splits_and_messages_invariants() {
    let mut rng = Rng64::new(0x51a0_000b);

    // 1. Windows Quick Desktop UTF-16 跨代理对任意分片往返与篡改拒绝
    for _ in 0..150 {
        let display = format!("用户{}𠮷🙂", rng.ascii_ident(1, 10));
        let token = rng.ascii_ident(8, 24);
        let doc = json!({
            "access_token": token,
            "access_token_expiry": 2_000_000_000i64,
            "tenant_url": "https://cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev/",
            "display_name": display,
        })
        .to_string();
        let units: Vec<u16> = doc.encode_utf16().collect();
        let chunks = rng.range(1, 8).min(units.len());
        let mut cuts = vec![0usize];
        for _ in 1..chunks {
            cuts.push(rng.range(1, units.len() - 1));
        }
        cuts.push(units.len());
        cuts.sort_unstable();
        cuts.dedup();
        let parts: Vec<Vec<u16>> = cuts
            .windows(2)
            .map(|w| units[w[0]..w[1]].to_vec())
            .collect();
        let manifest = json!({
            "__chunks__": parts.len(),
            "__sha__": hex::encode(Sha256::digest(doc.as_bytes())),
        })
        .to_string();
        let map: HashMap<String, Vec<u16>> =
            std::iter::once(("quickwork-p".to_owned(), manifest.encode_utf16().collect()))
                .chain(
                    parts
                        .iter()
                        .enumerate()
                        .map(|(i, p)| (format!("quickwork-p_chunk_{i}"), p.clone())),
                )
                .collect();
        let (got_tok, _, got_exp) =
            test_read_session("quickwork-p", |k| Ok(map[k].clone())).unwrap();
        assert_eq!(got_tok, token);
        assert_eq!(got_exp, 2_000_000_000_000);

        // 篡改任一码元必拒
        let mut bad_map = map.clone();
        let victim = format!("quickwork-p_chunk_{}", rng.usize(parts.len()));
        if let Some(first) = bad_map.get_mut(&victim).and_then(|v| v.first_mut()) {
            *first ^= 1;
            assert!(test_read_session("quickwork-p", |k| Ok(bad_map[k].clone())).is_err());
        }
    }

    // 2. title_for 60 字符上界与空白折叠；prompt_blocks 10 张图片共享上限
    for _ in 0..200 {
        let s = rng.unicode_text(200);
        let t = title_for(&s);
        assert!(!t.is_empty());
        assert!(t.chars().count() <= 61);
        assert!(!t.contains("  "));
        let _ = cjk_language(s.chars());
    }
    let mut images = Vec::new();
    let img_parts: Vec<Value> = (0..15)
        .map(|_| json!({"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}))
        .collect();
    let msgs = [
        json!({"role":"user","content": img_parts[..7]}),
        json!({"role":"tool","tool_call_id":"c1","content": img_parts[7..]}),
    ];
    let _ = prompt_blocks(&msgs, None, Some(&mut images), &BTreeMap::new()).unwrap();
    assert_eq!(images.len(), 10);

    // 3. has_prompt_content 与 prompt_blocks 非空判定精确等价
    let sample_contents = [
        Value::Null,
        json!(""),
        json!("   \n\t "),
        json!("hello"),
        json!([]),
        json!([{"type":"text","text":"   "}]),
        json!([{"type":"text","text":"hi"}]),
        json!([{"type":"image_url","image_url":{"url":"https://example.test/a.png"}}]),
        json!([{"type":"input_audio"}]),
        json!({"k": 1}),
    ];
    let roles = [
        "system",
        "developer",
        "user",
        "assistant",
        "tool",
        "function",
    ];
    for _ in 0..150 {
        let n = rng.range(0, 5);
        let batch: Vec<Value> = (0..n)
            .map(|_| {
                let role = roles[rng.usize(roles.len())];
                let content = sample_contents[rng.usize(sample_contents.len())].clone();
                if role == "assistant" && rng.usize(3) == 0 {
                    json!({"role": role, "content": content, "tool_calls": [{"id":"1","function":{"name":"f","arguments":"{}"}}]})
                } else {
                    json!({"role": role, "content": content})
                }
            })
            .collect();
        let ok = prompt_blocks(&batch, None, None, &BTreeMap::new()).is_ok();
        assert_eq!(has_prompt_content(&batch), ok, "batch={batch:?}");
    }
}

#[test]
fn prop_prepared_turn_matches_rendered_history_and_every_gateway_tool_tier() {
    use crate::chat::{prepare, prepare_for_gateway};
    use crate::toolbridge::TOOL_DETAILS;
    let cfg = Settings::from_options(&serde_json::Map::new());
    let mut rng = Rng64::new(0x51a0_000e);
    let names = ["Read", "Write", "client_Write"];
    let aliases = client_write_aliases(&HashSet::from(names.map(String::from)));
    for choice in [
        json!("none"),
        json!("auto"),
        json!({"type":"function","function":{"name":"Read"}}),
    ] {
        for index in 0..16 {
            let question = format!("check file {}", rng.unicode_text(80));
            let mut messages = vec![
                json!({"role":"system","content":"sys"}),
                json!({"role":"user","content":question}),
            ];
            if index % 2 == 1 {
                messages.push(json!({
                    "role":"assistant",
                    "tool_calls":[{"id":"w","function":{"name":"Write","arguments":"{}"}}]
                }));
                messages.push(json!({"role":"tool","tool_call_id":"w","content":"done"}));
            }
            let tools = names.map(|name| json!({
                "type":"function",
                "function":{"name":name,"description":rng.unicode_text(220),"parameters":{"type":"object"}}
            }));
            let request = json!({
                "messages":messages,"tools":tools,"tool_choice":choice,"parallel_tool_calls":rng.bool()
            });
            let public = prepare(&request, &cfg).unwrap();
            let gateway = prepare_for_gateway(&request, &cfg).unwrap();
            let expected = prompt_blocks(&messages, None, None, &aliases)
                .unwrap()
                .join("\n\n");
            assert_eq!(
                public.input.prompt, expected,
                "choice={choice} case={index}"
            );
            assert_eq!(public.input.system_prompt, gateway.input.system_prompt);
            assert_eq!(public.tool_prompts.len(), TOOL_DETAILS.len());
            for &detail in TOOL_DETAILS.iter().rev() {
                let expected = &public.tool_prompts[&detail];
                assert_eq!(expected.is_empty(), choice == "none");
                assert_eq!(public.tools_prompt(detail), expected);
                assert_eq!(gateway.tools_prompt(detail), expected);
                assert_eq!(
                    gateway.custom_prompt("sys", detail),
                    public.custom_prompt("sys", detail)
                );
            }
        }
    }
}

#[test]
#[ignore = "手动性能微基准：cargo test --release --no-default-features --lib bench_hot_paths -- --ignored --nocapture"]
fn bench_hot_paths() {
    use crate::chat::prepare_for_gateway;
    use crate::gateway::anthropic;
    use crate::messages::user_language;
    use std::hint::black_box;
    use std::time::Instant;

    let cfg = Settings::from_options(json!({}).as_object().unwrap());
    let session = UpstreamSession {
        jwt: "tok".into(),
        ws_host: "example.test".into(),
        actor_arn: "arn:aws:iam::1:user/bench".into(),
        surface: cfg.surface.clone(),
        outpost_id: String::new(),
        working_session_id: String::new(),
    };

    // 1. title_for on 500 KB prompt
    let big_prompt = "hello world rust performance ".repeat(18_000);
    let t0 = Instant::now();
    for _ in 0..50 {
        black_box(title_for(black_box(&big_prompt)));
    }
    let title_us = t0.elapsed().as_micros() as f64 / 50.0;

    // 2. strip_xml_blocks via user_language on 20 KB unclosed <tag> code
    let unclosed_xml = "<Option><Result><Vec><HashMap>".repeat(700);
    let xml_msgs = [json!({"role":"user","content": unclosed_xml})];
    let t0 = Instant::now();
    for _ in 0..20 {
        black_box(user_language(black_box(&xml_msgs)));
    }
    let xml_us = t0.elapsed().as_micros() as f64 / 20.0;

    // 3. frame budget longest_fit on 300 KB text (production FrameBudgetMeter + longest_fit_json_bytes)
    let big_sys = "系统提示词与工具契约说明 benchmark payload 0123456789\n".repeat(4_500);
    let input = TurnInput {
        prompt: "hello".into(),
        model: "smart".into(),
        thread_id: "00000000-0000-4000-8000-000000000001".into(),
        title: "t".into(),
        system_prompt: String::new(),
        thinking_effort: "high".into(),
        web_search: false,
        resume: false,
        attachments: Vec::new(),
    };
    let t0 = Instant::now();
    for _ in 0..50 {
        let meter = FrameBudgetMeter::new(&session, &cfg, &input);
        let overhead = meter.measure(&input.prompt, "x") - 1;
        let fitted =
            test_longest_fit_json_bytes(black_box(&big_sys), 63_000usize.saturating_sub(overhead));
        black_box(fitted);
    }
    let budget_us = t0.elapsed().as_micros() as f64 / 50.0;

    // 4. anthropic::count_tokens on ~500 KB conversation
    let msgs: Vec<Value> = (0..100)
        .map(|i| json!({"role":"user","content": format!("msg {i}: {}", "x".repeat(4_800))}))
        .collect();
    let body = json!({"system": "sys".repeat(1_000), "messages": msgs, "tools": []});
    let t0 = Instant::now();
    for _ in 0..50 {
        black_box(anthropic::count_tokens(black_box(&body)));
    }
    let count_tokens_us = t0.elapsed().as_micros() as f64 / 50.0;

    // 5. prepare() on 50-tool + 60-message request
    let tools: Vec<Value> = (0..50)
        .map(|i| {
            json!({
                "type": "function",
                "function": {
                    "name": format!("tool_{i}"),
                    "description": "Detailed description of a client tool for benchmarking ".repeat(6),
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "content": {"type": "string"},
                            "flags": {"type": "array", "items": {"type": "string"}}
                        },
                        "required": ["path"]
                    }
                }
            })
        })
        .collect();
    let prep_msgs: Vec<Value> = (0..60)
        .map(|i| json!({"role": if i % 2 == 0 { "user" } else { "assistant" }, "content": "对话内容 ".repeat(120)}))
        .collect();
    let prep_body = json!({"model": "smart", "messages": prep_msgs, "tools": tools});
    let t0 = Instant::now();
    for _ in 0..50 {
        black_box(prepare_for_gateway(black_box(&prep_body), &cfg).unwrap());
    }
    let prepare_us = t0.elapsed().as_micros() as f64 / 50.0;

    // 6. AccountPool::settings_arc() hot path
    let dir = tempfile::tempdir().unwrap();
    let pool = AccountPool::test_new(BridgeConfig::default(), AccountsFile::default(), dir.path());
    let t0 = Instant::now();
    for _ in 0..100_000 {
        black_box(pool.settings_arc());
    }
    let settings_ns = t0.elapsed().as_nanos() as f64 / 100_000.0;

    println!(
        "BENCH title_for={title_us:.1}us strip_xml={xml_us:.1}us budget_fit={budget_us:.1}us count_tokens={count_tokens_us:.1}us prepare={prepare_us:.1}us pool_settings={settings_ns:.1}ns"
    );
}
