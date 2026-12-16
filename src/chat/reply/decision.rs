use super::{Tag, decode_xml_entities};
use crate::messages::{call_id, cjk_language};
use crate::toolbridge::ToolCallReply;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt::Write as _;

pub(in crate::chat) const ASK_USER_QUESTION: &str = "AskUserQuestion";
const MAX_QUESTIONS: usize = 4;
const MAX_OPTIONS: usize = 4;

pub(in crate::chat) fn supports_ask_user_question(body: &Value) -> bool {
    body["tools"].as_array().into_iter().flatten().any(|tool| {
        let tool = &tool["function"];
        let schema = &tool["parameters"];
        let questions = &schema["properties"]["questions"];
        let question = &questions["items"];
        let options = &question["properties"]["options"];
        tool["name"] == ASK_USER_QUESTION
            && object_fields(schema, &[("questions", "array")])
            && array_bounds(questions, 1, MAX_QUESTIONS)
            && object_fields(
                question,
                &[
                    ("question", "string"),
                    ("header", "string"),
                    ("options", "array"),
                    ("multiSelect", "boolean"),
                ],
            )
            && array_bounds(options, 2, MAX_OPTIONS)
            && object_fields(
                &options["items"],
                &[("label", "string"), ("description", "string")],
            )
    })
}

fn object_fields(schema: &Value, fields: &[(&str, &str)]) -> bool {
    schema["type"] == "object"
        && fields
            .iter()
            .all(|&(name, kind)| schema["properties"][name]["type"] == kind)
        && schema.get("required").is_none_or(|required| {
            required.as_array().is_some_and(|names| {
                names
                    .iter()
                    .all(|name| fields.iter().any(|(field, _)| name == *field))
            })
        })
}

fn array_bounds(schema: &Value, min: usize, max: usize) -> bool {
    schema["minItems"]
        .as_u64()
        .is_none_or(|bound| bound <= min as u64)
        && schema["maxItems"]
            .as_u64()
            .is_none_or(|bound| bound >= max as u64)
}

struct Choice {
    label: String,
    description: String,
}

pub(super) struct Decision {
    question: String,
    options: Vec<Choice>,
}

impl Decision {
    pub(super) fn read(tag: Tag<'_>) -> Option<Self> {
        let mut body = tag.body.trim();
        let mut options = Vec::new();
        while !body.is_empty() {
            let option = Tag::read(body, "option")?;
            let (label, rest) = option.body.split_once("</option>")?;
            let label = single_line(&decode_xml_entities(label));
            if option.empty || label.is_empty() {
                return None;
            }
            let description = option
                .attr("description")
                .map_or_else(String::new, |value| single_line(&value));
            options.push(Choice { label, description });
            body = rest.trim();
        }
        if options.is_empty() {
            return None;
        }
        let question = tag
            .attr("question")
            .filter(|question| !question.trim().is_empty())
            .map_or_else(
                || default_question(&options).to_owned(),
                |question| question.trim().to_owned(),
            );
        Some(Self { question, options })
    }

    pub(super) fn write_markdown(&self, output: &mut String) {
        write!(output, "\n\n{}\n", self.question).unwrap();
        for (index, choice) in self.options.iter().enumerate() {
            write!(output, "\n{}. {}", index + 1, choice.label).unwrap();
            if !choice.description.is_empty() && choice.description != choice.label {
                write!(output, " — {}", choice.description).unwrap();
            }
        }
        output.push_str("\n\n");
    }

    pub(super) fn tool_call<'a>(
        decisions: impl ExactSizeIterator<Item = &'a Self>,
    ) -> Option<ToolCallReply> {
        let count = decisions.len();
        if !(1..=MAX_QUESTIONS).contains(&count) {
            return None;
        }
        let mut seen = HashSet::new();
        let mut questions = Vec::with_capacity(count);
        for (index, decision) in decisions.enumerate() {
            if !seen.insert(decision.question.as_str()) {
                return None;
            }
            let options = decision.question_options()?;
            questions.push(json!({
                "question": decision.question,
                "header": format!("选择 {}", index + 1),
                "options": options,
                "multiSelect": false,
            }));
        }
        Some(ToolCallReply {
            id: call_id(),
            name: ASK_USER_QUESTION.into(),
            arguments: json!({ "questions": questions }).to_string(),
        })
    }

    fn question_options(&self) -> Option<Vec<Value>> {
        if !(2..=MAX_OPTIONS).contains(&self.options.len()) {
            return None;
        }
        let mut labels = HashSet::new();
        self.options
            .iter()
            .map(|choice| {
                let label = &choice.label;
                if label.eq_ignore_ascii_case("other") || !labels.insert(label.as_str()) {
                    return None;
                }
                Some(json!({ "label": label, "description": choice.description }))
            })
            .collect()
    }
}

fn default_question(options: &[Choice]) -> &'static str {
    let text = options
        .iter()
        .flat_map(|choice| choice.label.chars().chain(choice.description.chars()));
    match cjk_language(text) {
        "Chinese" => "下一步怎么做？",
        "Japanese" => "次にどうしますか？",
        "Korean" => "다음에 무엇을 할까요?",
        _ => "What should we do next?",
    }
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
