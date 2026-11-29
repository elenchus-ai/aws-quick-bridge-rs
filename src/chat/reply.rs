//! 将 Quick 界面标记转换为客户端文本或工具调用。

mod decision;

use crate::toolbridge::ToolCallReply;
use decision::Decision;
use regex::Regex;
use std::fmt::Write as _;
use std::sync::LazyLock;

pub(super) use decision::{ASK_USER_QUESTION, supports_ask_user_question};

const BLOCKS: [(&str, &str); 3] = [
    ("<decision", "</decision>"),
    ("<artifact", "</artifact>"),
    ("<sources", "</sources>"),
];
const MAX_BLOCK_BYTES: usize = 64 * 1024;
const MAX_HEADER_BYTES: usize = 4 * 1024;

#[derive(Default)]
pub(super) struct ReplyMarkup {
    pending: String,
    markdown: Markdown,
    closing_search: usize,
    native_questions: bool,
    decisions: Vec<(Decision, String)>,
}

impl ReplyMarkup {
    pub(super) fn new(native_questions: bool) -> Self {
        Self {
            native_questions,
            ..Self::default()
        }
    }

    pub(super) fn render(text: String, native_questions: bool) -> (String, Option<ToolCallReply>) {
        if !text.contains(['<', '[']) {
            return (text, None);
        }
        Self {
            pending: text,
            ..Self::new(native_questions)
        }
        .finish(true)
    }

    pub(super) fn push(&mut self, delta: &str) -> String {
        self.pending.push_str(delta);
        self.drain(false)
    }

    pub(super) fn finish(mut self, allow_question: bool) -> (String, Option<ToolCallReply>) {
        let mut text = self.drain(true);
        // Preserve the text list when Quick already requested another client tool.
        let question = if allow_question {
            Decision::tool_call(self.decisions.iter().map(|(decision, _)| decision))
        } else {
            None
        };
        for (decision, following) in self.decisions {
            if question.is_none() {
                decision.write_markdown(&mut text);
            } else if !following.trim().is_empty() && !following.starts_with('\n') {
                text.push_str("\n\n");
            }
            text.push_str(&following);
        }
        (text, question)
    }

    fn drain(&mut self, done: bool) -> String {
        let mut ready = String::new();
        let mut out = self
            .decisions
            .last_mut()
            .map_or(&mut ready, |(_, following)| following);
        let mut rest = self.pending.as_str();
        while !rest.is_empty() {
            let bytes = rest.as_bytes();
            let width = match bytes[0] {
                b'`' | b'~' => self.markdown.delimiter(rest, done),
                b'\\' if self.markdown.prose() => match bytes.get(1) {
                    Some(next) => Some(1 + usize::from(next.is_ascii_punctuation())),
                    None => done.then_some(1),
                },
                b'<' if self.markdown.prose() => {
                    let Some((width, rendered)) = block(rest, done, &mut self.closing_search)
                    else {
                        break;
                    };
                    if let Some(rendered) = rendered {
                        match rendered {
                            ReplyBlock::Decision(decision) if self.native_questions => {
                                // Hold the decision and following text until the upstream turn
                                // succeeds and we know whether it already contains tool calls.
                                self.decisions.push((decision, String::new()));
                                out = &mut self.decisions.last_mut().unwrap().1;
                            }
                            ReplyBlock::Decision(decision) => decision.write_markdown(out),
                            ReplyBlock::Markdown(text) => {
                                write!(out, "\n\n{text}\n\n").unwrap();
                            }
                        }
                        self.markdown.observe("\n\n");
                        rest = &rest[width..];
                        continue;
                    }
                    Some(width)
                }
                b'[' if self.markdown.prose() => {
                    let Some((width, reference)) = citation(rest, done) else {
                        break;
                    };
                    if let Some(reference) = reference {
                        out.push_str("〔来源 ");
                        out.push_str(reference);
                        out.push('〕');
                        self.markdown.observe(&rest[..width]);
                        rest = &rest[width..];
                        continue;
                    }
                    Some(width)
                }
                _ => Some(
                    rest.char_indices()
                        .skip(1)
                        .find(|&(_, ch)| matches!(ch, '\n' | '`' | '~' | '\\' | '<' | '['))
                        .map_or(rest.len(), |(at, _)| at),
                ),
            };
            let Some(width) = width else { break };
            let literal = &rest[..width];
            out.push_str(literal);
            self.markdown.observe(literal);
            rest = &rest[width..];
        }
        self.pending.drain(..self.pending.len() - rest.len());
        ready
    }
}

#[derive(Default, PartialEq, Eq)]
enum Code {
    #[default]
    None,
    Span(usize),
    Fence(u8, usize),
}

enum Line {
    Indent(usize),
    Text,
    Literal,
}

struct Markdown {
    code: Code,
    line: Line,
}

impl Default for Markdown {
    fn default() -> Self {
        Self {
            code: Code::None,
            line: Line::Indent(0),
        }
    }
}

impl Markdown {
    fn prose(&self) -> bool {
        self.code == Code::None && !matches!(self.line, Line::Literal)
    }

    fn observe(&mut self, text: &str) {
        let line = if let Some((_, tail)) = text.rsplit_once('\n') {
            self.line = Line::Indent(0);
            tail
        } else {
            text
        };
        if let Line::Indent(indent) = self.line {
            let spaces = line.bytes().take_while(|&b| b == b' ').count();
            self.line = if indent + spaces >= 4 || line[spaces..].starts_with(['\t', '>']) {
                Line::Literal
            } else if line[spaces..].trim_end_matches('\r').is_empty() {
                Line::Indent(indent + spaces)
            } else {
                Line::Text
            };
        }
    }

    fn delimiter(&mut self, text: &str, done: bool) -> Option<usize> {
        let marker = text.as_bytes()[0];
        let at_line_start = matches!(self.line, Line::Indent(_));
        if matches!(self.line, Line::Literal) || (marker == b'~' && !at_line_start) {
            return Some(1);
        }
        let run = text.bytes().take_while(|&byte| byte == marker).count();
        if run == text.len() && !done {
            return None;
        }
        match self.code {
            Code::None if at_line_start && run >= 3 => self.code = Code::Fence(marker, run),
            Code::None if marker == b'`' => self.code = Code::Span(run),
            Code::Span(width) if marker == b'`' && run == width => self.code = Code::None,
            Code::Fence(open, width) if at_line_start && marker == open && run >= width => {
                let tail = &text[run..];
                let line = tail.split_once('\n').map(|(line, _)| line);
                if line.unwrap_or(tail).trim().is_empty() {
                    if line.is_none() && !done {
                        return None;
                    }
                    self.code = Code::None;
                }
            }
            _ => {}
        }
        Some(run)
    }
}

// Hold only potential control blocks, up to a bounded size. Resume the search
// at the last possible closing prefix when the next WebSocket delta arrives.
fn block(
    text: &str,
    done: bool,
    closing_search: &mut usize,
) -> Option<(usize, Option<ReplyBlock>)> {
    for (open, close) in BLOCKS {
        if !done && open.starts_with(text) {
            return None;
        }
        let Some(tail) = text.strip_prefix(open) else {
            continue;
        };
        if !tag_boundary(tail) {
            continue;
        }
        if *closing_search == 0 {
            let header = &text[..text.floor_char_boundary(MAX_HEADER_BYTES.min(text.len()))];
            let Some(tag) = Tag::read(header, &open[1..]) else {
                if !done && text.len() < MAX_HEADER_BYTES {
                    return None;
                }
                return Some((1, None));
            };
            let body_at = header.len() - tag.body.len();
            let has_content = !tag.empty
                && match open {
                    "<decision" => tag.attributes.is_empty() || tag.attr("question").is_some(),
                    "<artifact" => tag.attr("title").is_some_and(|t| !t.trim().is_empty()),
                    _ => true,
                };
            if !has_content || body_at >= MAX_HEADER_BYTES {
                return Some((body_at, None));
            }
            if open == "<decision" {
                let options = text[body_at..].trim_start();
                if !options.strip_prefix("<option").is_some_and(tag_boundary) {
                    if !done && text.len() < MAX_BLOCK_BYTES && "<option".starts_with(options) {
                        return None;
                    }
                    return Some((body_at, None));
                }
            }
            *closing_search = body_at;
        }
        let limit = text.floor_char_boundary(text.len().min(MAX_BLOCK_BYTES));
        if let Some(offset) = text[*closing_search..limit].find(close) {
            let end = *closing_search + offset;
            *closing_search = 0;
            return Some((end + close.len(), render_block(open, &text[..end])));
        }
        if !done && text.len() < MAX_BLOCK_BYTES {
            let next = text.floor_char_boundary(limit.saturating_sub(close.len() - 1));
            *closing_search = (*closing_search).max(next);
            return None;
        }
        *closing_search = 0;
    }
    Some((1, None))
}

fn tag_boundary(text: &str) -> bool {
    text.starts_with(|ch: char| ch == '>' || ch.is_ascii_whitespace())
}

fn citation(text: &str, done: bool) -> Option<(usize, Option<&str>)> {
    if !done && "[@".starts_with(text) {
        return None;
    }
    if let Some(tail) = text.strip_prefix("[@") {
        let len = tail
            .bytes()
            .take(33)
            .take_while(u8::is_ascii_hexdigit)
            .count();
        if len <= 32 && !done && len == tail.len() {
            return None;
        }
        if (6..=32).contains(&len)
            && let Some(after) = tail[len..].strip_prefix(']')
        {
            if !done && after.is_empty() {
                return None;
            }
            if !after.starts_with(['(', '[']) {
                return Some((3 + len, Some(&tail[..len])));
            }
        }
    }
    Some((1, None))
}

struct Tag<'a> {
    attributes: &'a str,
    empty: bool,
    body: &'a str,
}

impl<'a> Tag<'a> {
    fn read(text: &'a str, name: &str) -> Option<Self> {
        static TAG: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"^<([a-z]+)((?:\s+[a-zA-Z_][\w.-]*\s*=\s*(?:"[^"]*"|'[^']*'))*)\s*(/?)>"#)
                .unwrap()
        });
        let tag = TAG.captures(text)?;
        (tag.get(1)?.as_str() == name).then(|| Self {
            attributes: tag.get(2).unwrap().as_str(),
            empty: !tag.get(3).unwrap().as_str().is_empty(),
            body: &text[tag.get(0).unwrap().end()..],
        })
    }

    fn attr(&self, name: &str) -> Option<String> {
        static ATTR: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"([a-zA-Z_][\w.-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap()
        });
        ATTR.captures_iter(self.attributes)
            .find(|attr| &attr[1] == name)
            .map(|attr| {
                let value = attr.get(2).or_else(|| attr.get(3)).unwrap().as_str();
                decode_xml_entities(value)
            })
    }
}

fn decode_xml_entities(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

enum ReplyBlock {
    Decision(Decision),
    Markdown(String),
}

fn render_block(open: &str, text: &str) -> Option<ReplyBlock> {
    let tag = Tag::read(text, &open[1..])?;
    if tag.empty {
        return None;
    }
    match open {
        "<decision" => Decision::read(tag).map(ReplyBlock::Decision),
        "<artifact" => render_artifact(tag).map(ReplyBlock::Markdown),
        "<sources" => render_sources(tag.body).map(ReplyBlock::Markdown),
        _ => unreachable!(),
    }
}

fn render_artifact(tag: Tag<'_>) -> Option<String> {
    let title = tag.attr("title")?;
    let body = tag.body.trim_matches(['\r', '\n']);
    if title.trim().is_empty() || body.trim().is_empty() {
        return None;
    }
    // Render Markdown artifacts inline. Keep code or HTML artifacts as text.
    let contents = match tag.attr("type").as_deref() {
        None | Some("text/markdown" | "markdown") => body.to_owned(),
        _ => {
            let language = tag.attr("language").unwrap_or_default();
            let language = if language
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                language.as_str()
            } else {
                ""
            };
            let ticks = body.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
            let fence = "`".repeat((ticks + 1).max(3));
            format!("{fence}{language}\n{body}\n{fence}")
        }
    };
    Some(format!("**{}**\n\n{contents}", title.trim()))
}

fn render_sources(body: &str) -> Option<String> {
    let mut sources = body.trim();
    if sources.is_empty() {
        return None;
    }
    let mut rendered = String::from("**来源**\n");
    if !sources.starts_with("<source") {
        // Some replies supply the source list directly as Markdown.
        return (!sources.starts_with('<')).then(|| format!("{rendered}\n{sources}"));
    }
    while !sources.is_empty() {
        let source = Tag::read(sources, "source")?;
        let (details, rest) = if source.empty {
            ("", source.body)
        } else {
            source.body.split_once("</source>")?
        };
        let url = source.attr("url").or_else(|| source.attr("href"));
        let title = source
            .attr("title")
            .filter(|title| !title.trim().is_empty())
            .or_else(|| url.clone())
            .unwrap_or_else(|| details.trim().to_owned());
        if title.is_empty() {
            return None;
        }
        let details = details.trim();
        if let Some(url) = url
            .as_deref()
            .and_then(|url| url::Url::parse(url).ok())
            .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        {
            let label = title
                .replace('\\', "\\\\")
                .replace('[', "\\[")
                .replace(']', "\\]");
            write!(rendered, "\n- [{label}](<{url}>)").unwrap();
        } else {
            write!(rendered, "\n- {title}").unwrap();
        }
        if let Some(id) = source.attr("id") {
            write!(rendered, " 〔来源 {id}〕").unwrap();
        }
        if !details.is_empty() && details != title {
            write!(rendered, " — {details}").unwrap();
        }
        sources = rest.trim();
    }
    Some(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DECISION: &str = r#"<decision question="下一步怎么推进？">
<option description="检查 A &amp; B，再决定">先读代码</option>
<option description='沿用方案 &quot;B&quot;，等待时间 > 1 秒'>直接设计</option>
</decision>"#;
    const OPTIONS: &str = "下一步怎么推进？\n\n1. 先读代码 — 检查 A & B，再决定\n2. 直接设计 — 沿用方案 \"B\"，等待时间 > 1 秒";
    const QUESTIONLESS: &str = r#"<decision>
<option description="查看目录">检查代码</option>
<option description="整理方案">开始设计</option>
<option description="补齐说明">补充文档</option>
</decision>"#;

    fn check_all_splits(input: &str, expected: &str) {
        assert_eq!(ReplyMarkup::render(input.into(), false).0, expected);
        let mut incremental = ReplyMarkup::default();
        let mut shown = String::new();
        for (at, ch) in input.char_indices() {
            shown.push_str(&incremental.push(&input[at..at + ch.len_utf8()]));
            let mut split = ReplyMarkup::default();
            let mut rendered = split.push(&input[..at]);
            rendered.push_str(&split.push(&input[at..]));
            rendered.push_str(&split.finish(true).0);
            assert_eq!(rendered, expected, "split at byte {at}");
        }
        shown.push_str(&incremental.finish(true).0);
        assert_eq!(shown, expected, "one character per delta");
    }

    #[test]
    fn a_split_decision_emits_prose_immediately_and_preserves_the_options() {
        let mut split = ReplyMarkup::default();
        assert_eq!(split.push("可以这样做。<deci"), "可以这样做。");
        let (body, close) = DECISION.rsplit_once("</").unwrap();
        assert_eq!(split.push(&body["<deci".len()..]), "");
        assert_eq!(
            split.push(&format!("</{close}")),
            format!("\n\n{OPTIONS}\n\n")
        );
        assert_eq!(split.finish(true), (String::new(), None));
        check_all_splits(DECISION, &format!("\n\n{OPTIONS}\n\n"));
    }

    #[test]
    fn native_question_waits_for_completion_and_keeps_the_text_fallback() {
        let mut markup = ReplyMarkup::new(true);
        assert_eq!(markup.push("前文。<deci"), "前文。");
        let rest = DECISION.strip_prefix("<deci").unwrap();
        assert!(markup.push(&format!("{rest}后文。")).is_empty());
        let (tail, question) = markup.finish(true);
        assert_eq!(tail, "\n\n后文。");
        let question = question.unwrap();
        assert_eq!(question.name, ASK_USER_QUESTION);
        let input: serde_json::Value = serde_json::from_str(&question.arguments).unwrap();
        assert_eq!(input["questions"][0]["multiSelect"], false);
        assert_eq!(input["questions"][0]["question"], "下一步怎么推进？");
        assert_eq!(
            input["questions"][0]["options"][0],
            serde_json::json!({"label":"先读代码", "description":"检查 A & B，再决定"})
        );

        let mut markup = ReplyMarkup::new(true);
        assert!(markup.push(&format!("{DECISION}后文。")).is_empty());
        assert_eq!(
            markup.finish(false),
            (format!("\n\n{OPTIONS}\n\n后文。"), None)
        );

        let repeated = DECISION.replace("直接设计", "先读代码");
        let (text, call) = ReplyMarkup::render(repeated, true);
        assert!(call.is_none());
        assert!(text.contains("2. 先读代码"));
    }

    #[test]
    fn questionless_decision_uses_a_default_question_and_keeps_all_options() {
        check_all_splits(
            QUESTIONLESS,
            "\n\n下一步怎么做？\n\n1. 检查代码 — 查看目录\n2. 开始设计 — 整理方案\n3. 补充文档 — 补齐说明\n\n",
        );
        let mut markup = ReplyMarkup::new(true);
        assert_eq!(markup.push("验证通过。\n\n<decision>\n"), "验证通过。\n\n");
        let options = QUESTIONLESS.strip_prefix("<decision>\n").unwrap();
        assert!(markup.push(&options[..4]).is_empty());
        assert!(markup.push(&options[4..]).is_empty());
        let (tail, call) = markup.finish(true);
        assert!(tail.is_empty());
        let call = call.unwrap();
        assert_eq!(call.name, ASK_USER_QUESTION);
        let input: serde_json::Value = serde_json::from_str(&call.arguments).unwrap();
        assert_eq!(input["questions"][0]["question"], "下一步怎么做？");
        assert_eq!(
            input["questions"][0]["options"],
            serde_json::json!([
                {"label":"检查代码","description":"查看目录"},
                {"label":"开始设计","description":"整理方案"},
                {"label":"补充文档","description":"补齐说明"}
            ])
        );
    }

    #[test]
    fn literal_questionless_tags_do_not_hold_the_rest_of_the_reply() {
        let mut markup = ReplyMarkup::new(true);
        assert_eq!(markup.push("Syntax: <decision>"), "Syntax: ");
        assert_eq!(
            markup.push(" precedes the option tags."),
            "<decision> precedes the option tags."
        );
        assert_eq!(markup.finish(true), (String::new(), None));
    }

    #[test]
    fn an_empty_question_uses_the_language_of_the_options() {
        let input =
            "<decision question=' '><option>Review</option><option>Continue</option></decision>";
        check_all_splits(
            input,
            "\n\nWhat should we do next?\n\n1. Review\n2. Continue\n\n",
        );
    }

    #[test]
    fn sources_citations_and_artifacts_have_readable_fallbacks() {
        let input = r#"结论[@a1b2c3]。
<sources>
<source id="a1b2c3" title="快讯 [指南]" url="https://example.com/guide?a=1&amp;b=2">附注</source>
<source title="其它文档"/>
</sources>
<artifact title="提纲" type="text/markdown">- 正文</artifact>"#;
        let expected = concat!(
            "结论〔来源 a1b2c3〕。\n\n\n",
            "**来源**\n\n- [快讯 \\[指南\\]](<https://example.com/guide?a=1&b=2>) 〔来源 a1b2c3〕 — 附注\n",
            "- 其它文档\n\n\n",
            "\n\n**提纲**\n\n- 正文\n\n",
        );
        check_all_splits(input, expected);

        let file = r#"<artifact type="text/html" language="html" title="页面">
<h1>&amp;</h1>
```
</artifact>"#;
        assert_eq!(
            ReplyMarkup::render(file.into(), false).0,
            "\n\n**页面**\n\n````html\n<h1>&amp;</h1>\n```\n````\n\n"
        );
    }

    #[test]
    fn formatted_code_and_non_quick_markup_are_unchanged() {
        let examples = format!(
            concat!(
                "选项标签的示例 `{0}`。\n",
                "````xml\n```\n{0}\n[@a1b2c3]\n````\n",
                "~~~xml\n{0}\n~~~\n",
                "```xml\n{1}\n```\n",
                "- ```xml\n  文本\n\n  {0}\n  ```\n",
                "    <decision question=\"XML\"><option>示例</option></decision>\n",
                "> <decision question=\"引用\"><option>示例</option></decision>\n",
                "\\[@a1b2c3]、[@a1b2c3](https://example.com)、[@someone]\n",
                "<select><option value='1'>HTML</option></select>\n",
                "<decision mode='config'><option>test</option><option>production</option></decision>\n"
            ),
            DECISION.replace('\n', " "),
            QUESTIONLESS
        );
        check_all_splits(&examples, &examples);
        assert_eq!(
            ReplyMarkup::render(examples.clone(), true),
            (examples, None)
        );
    }

    #[test]
    fn incomplete_or_oversized_blocks_keep_the_original_text() {
        let incomplete = DECISION.strip_suffix('>').unwrap();
        check_all_splits(incomplete, incomplete);
        let mut stream = ReplyMarkup::default();
        assert!(stream.push("<artifact title='large'>").is_empty());
        let body = "笔".repeat(MAX_BLOCK_BYTES.div_ceil(3));
        assert_eq!(
            stream.push(&body),
            format!("<artifact title='large'>{body}")
        );
        assert_eq!(stream.push("</artifact>"), "</artifact>");
        assert!(stream.finish(true).0.is_empty());
    }
}
