//! 工具协议与 Quick 界面标记共用的 Markdown 文字、行内代码及围栏状态。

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

pub(crate) struct Markdown {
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
    pub(crate) fn prose(&self) -> bool {
        self.code == Code::None && !matches!(self.line, Line::Literal)
    }

    pub(crate) fn at_line_start(&self) -> bool {
        matches!(self.line, Line::Indent(_))
    }

    pub(crate) fn observe(&mut self, text: &str) {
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

    /// 遇到分片末尾未定长的定界符或转义符时，等待下一片。
    pub(crate) fn literal_width(&mut self, text: &str, done: bool) -> Option<usize> {
        match text.as_bytes()[0] {
            b'`' | b'~' => self.delimiter(text, done),
            b'\\' if self.prose() => match text.as_bytes().get(1) {
                Some(next) => Some(1 + usize::from(next.is_ascii_punctuation())),
                None => done.then_some(1),
            },
            _ => {
                let first_len = text.chars().next().map_or(0, char::len_utf8);
                let next = text.as_bytes()[first_len..]
                    .iter()
                    .position(|&b| matches!(b, b'\n' | b'`' | b'~' | b'\\' | b'<' | b'['))
                    .map_or(text.len(), |offset| first_len + offset);
                Some(next)
            }
        }
    }

    fn delimiter(&mut self, text: &str, done: bool) -> Option<usize> {
        let marker = text.as_bytes()[0];
        let at_line_start = self.at_line_start();
        if matches!(self.line, Line::Literal) || (marker == b'~' && !at_line_start) {
            return Some(1);
        }
        let run = text.bytes().take_while(|&byte| byte == marker).count();
        if run == text.len() && !done {
            return None;
        }
        match self.code {
            Code::None if at_line_start && run >= 3 => {
                if marker == b'`' {
                    let tail = &text[run..];
                    let line = tail.split_once('\n').map(|(line, _)| line);
                    // CommonMark §4.5：反引号围栏的 info string 不能包含反引号。
                    if line.unwrap_or(tail).contains('`') {
                        self.code = Code::Span(run);
                    } else if line.is_none() && !done {
                        return None;
                    } else {
                        self.code = Code::Fence(marker, run);
                    }
                } else {
                    self.code = Code::Fence(marker, run);
                }
            }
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
