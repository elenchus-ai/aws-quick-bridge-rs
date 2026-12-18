//! Exercises the real HTTP gateway with a local Quick server and fixture credentials.

use aws_quick_bridge_rs::config::{AccountsFile, BridgeConfig, save_accounts, save_config};
use aws_quick_bridge_rs::gateway::{RunningServer, start_server};
use aws_quick_bridge_rs::pool::{AccountHealth, AccountPool};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::handshake::server::Request;

#[path = "support/quick.rs"]
mod quick;
use quick::{account, complete, receive, send};

const SIGN_IN: &str = "test-gateway-key";
const LIMIT_NOTICE: &str = "You've reached your usage limit. Check your profile for details.";
const DESKTOP_PROMPT: &str = "read Desktop fixture";
const AGENT_PROMPT: &str = "delegate after thinking";
const PROGRESS: &str = "Checking the remaining lines.";
const DESKTOP_COMMAND: &str = r#"uv run --no-project python -X utf8 - <<'PY'
from collections import Counter
counts = Counter(['“示例”', '“示例”'])
print("Today's count")
for label, count in counts.items():
    print(label, count, sep='\t')
PY"#;
const DESKTOP_STDOUT: &str = "Today's count\n“示例”\t2\n";
const WRITE_PROMPT: &str = "Save the HTML fixture to the user's local Windows folder";
const WRITE_PATH: &str = r"C:\Users\Example\输出\视频原型.html";
const WRITE_CONTENT: &str = "<h1 title=\"示例\">视频原型</h1>\n";
const WRITE_RESULT: &str = "Local HTML fixture written";
const QUICK_WRITE_PROMPT: &str = "Save the HTML fixture in the Quick workspace";
const MARKUP_PROMPT: &str = "展示下一步选项";
const QUESTIONLESS_PROMPT: &str = "展示只有选项的决策卡";
const MARKUP_EXAMPLE: &str = "<decision question='例子'><option>保留示例</option></decision>";
const DECISION_ANSWER: &str = "Your questions have been answered: \"下一步怎么做？\"=\"开始设计\". You can now continue with these answers in mind.";
const DECISION_CONTINUATION: &str = "收到，开始设计。";

#[expect(
    clippy::result_large_err,
    reason = "Tungstenite defines the handshake callback response type"
)]
async fn quick_turn(
    stream: TcpStream,
    turns: mpsc::UnboundedSender<(String, Value)>,
    stopped: mpsc::UnboundedSender<Value>,
) {
    let mut account = String::new();
    let mut ws = tokio_tungstenite::accept_hdr_async(stream, |req: &Request, response| {
        account = req.headers()["authorization"].to_str().unwrap().to_owned();
        Ok(response)
    })
    .await
    .unwrap();
    while let Some(msg) = receive(&mut ws).await {
        if msg["type"] != "user_message" {
            continue;
        }
        let input = &msg["payload"];
        let text = input["text"].as_str().unwrap();
        turns.send((account.clone(), input.clone())).unwrap();
        // A non-streaming probe will run out of time if it inherits full reasoning.
        if text.contains("wait for cancellation")
            || (text == "." && input["thinking_effort"] != "off")
        {
            send(&mut ws, "text_delta", json!({"text":"stream started"})).await;
            while let Some(event) = receive(&mut ws).await {
                if event["type"] == "stop_generation" {
                    stopped.send(event["payload"]["thread_id"].clone()).unwrap();
                    send(
                        &mut ws,
                        "turn_usage",
                        json!({
                            "input_tokens": 75, "cache_read_tokens": 0, "cache_write_tokens": 0,
                            "context_window": 320_000
                        }),
                    )
                    .await;
                    send(&mut ws, "turn_aborted", json!({})).await;
                    return;
                }
            }
        } else {
            if text.contains("rebuild old thread") && !text.contains("remember this question") {
                send(
                    &mut ws,
                    "session_error",
                    json!({"message":"Quick thread no longer exists"}),
                )
                .await;
                return;
            }
            if text == "rebuild full context" {
                send(
                    &mut ws,
                    "session_error",
                    json!({"error_code":"context_window_exceeded"}),
                )
                .await;
                return;
            }
            if text.contains("interrupted upstream") {
                send(&mut ws, "text_delta", json!({"text":"partial reply"})).await;
                send(
                    &mut ws,
                    "turn_usage",
                    json!({
                        "input_tokens": 20, "cache_read_tokens": 40, "cache_write_tokens": 40,
                        "context_window": 200_000, "resolved_model_id": "fixture-model"
                    }),
                )
                .await;
                send(
                    &mut ws,
                    "stream_error",
                    json!({"message":"upstream disconnected"}),
                )
                .await;
                return;
            }
            if text.contains("all allowances spent") {
                if account == "Bearer fixture-a" {
                    send(&mut ws, "error", json!({"failure_type":"usage_limit"})).await;
                } else {
                    send(&mut ws, "message_complete", json!({"text":LIMIT_NOTICE})).await;
                }
                return;
            }
            if text.contains("spend allowance") && account == "Bearer fixture-a" {
                send(
                    &mut ws,
                    "text_delta",
                    json!({"text":"You've reached your usage limit."}),
                )
                .await;
                send(
                    &mut ws,
                    "text_delta",
                    json!({"text":" Check your profile for details."}),
                )
                .await;
            } else if text == AGENT_PROMPT {
                send(&mut ws, "thinking_delta", json!({"text":"first"})).await;
                send(&mut ws, "text_delta", json!({"text":PROGRESS})).await;
                send(&mut ws, "thinking_delta", json!({"text":"second"})).await;
                let payload = json!({"status":"need_tool","calls":[
                    {"name":"Agent","input":{"prompt":"检查剩余内容","description":"Review"}}
                ]});
                for delta in ["`", "``j", &format!("son\n{payload}\n``"), "`"] {
                    send(&mut ws, "text_delta", json!({"text":delta})).await;
                }
            } else if text.starts_with(DESKTOP_PROMPT) {
                let payload = json!({"status":"need_tool","calls":[
                    {"name":"Bash","input":{"command":DESKTOP_COMMAND}}
                ]});
                let tail = format!("json\n{payload}\n```");
                for delta in ["Reading the document.\n\n", "``", "`", &tail] {
                    send(&mut ws, "text_delta", json!({"text":delta})).await;
                }
            } else if text == WRITE_PROMPT {
                let payload = json!({
                    "status":"need_tool","calls":[{
                        "name":"client_Write_2",
                        "input":{"file_path":WRITE_PATH,"content":WRITE_CONTENT},
                    }],
                });
                let tail = format!("json\n{payload}\n```");
                for delta in ["```", &tail] {
                    send(&mut ws, "text_delta", json!({"text":delta})).await;
                }
            } else if text.starts_with("Local client tool output") && text.contains(WRITE_RESULT) {
                let content = if text.contains("different content fixture") {
                    "A different local document"
                } else {
                    WRITE_CONTENT
                };
                let retry = json!({"status":"need_tool","calls":[{
                    "name":"client_Write_2","input":{"file_path":WRITE_PATH,"content":content},
                }]});
                send(
                    &mut ws,
                    "text_delta",
                    json!({"text":"The previous result was a pasted transcript. Writing now.\n\n"}),
                )
                .await;
                send(
                    &mut ws,
                    "text_delta",
                    json!({"text":format!("```json\n{retry}\n```")}),
                )
                .await;
            } else if text == QUICK_WRITE_PROMPT {
                let tool = json!({
                    "tool_id":"quick-write", "tool_name":"Write",
                    "arguments":{"file_path":"artifacts/example.html","content":WRITE_CONTENT}
                });
                send(&mut ws, "tool_start", tool.clone()).await;
                send(&mut ws, "tool_arguments", tool).await;
                send(
                    &mut ws,
                    "text_delta",
                    json!({"text":"Quick workspace file written"}),
                )
                .await;
            } else if text.starts_with("Local client tool output") && text.contains(DESKTOP_STDOUT)
            {
                send(&mut ws, "text_delta", json!({"text": DESKTOP_STDOUT})).await;
            } else if text.starts_with("Local client tool output") && text.contains(DECISION_ANSWER)
            {
                send(&mut ws, "text_delta", json!({"text":DECISION_CONTINUATION})).await;
            } else if text.starts_with("blocked Desktop tool") {
                send(&mut ws, "text_delta", json!({
                    "text":"```json\n{\"status\":\"need_tool\",\"calls\":[{\"name\":\"private_tool\",\"input\":{}}]}\n```"
                })).await;
            } else if text.starts_with("invalid Desktop tool") {
                send(
                    &mut ws,
                    "text_delta",
                    json!({"text":"Checking the document.\n\n"}),
                )
                .await;
                send(
                    &mut ws,
                    "text_delta",
                    json!({"text":"```json\n{\"status\":\"need_tool\",invalid}\n```"}),
                )
                .await;
            } else if text == MARKUP_PROMPT || text == QUESTIONLESS_PROMPT {
                let opening = if text == QUESTIONLESS_PROMPT {
                    "sion>"
                } else {
                    r#"sion question="下一步怎么做？">"#
                };
                for chunk in [
                    "可以继续推进。[@a1",
                    "b2c3]\n\n<deci",
                    opening,
                    r#"<option description="梳理目录">检查代码</option>"#,
                    r#"<option>开始设计</option><option description="补齐说明">补充文档</option></deci"#,
                    "sion>\n",
                    r#"<artifact title="提纲" type="text/markdown">- 第一项</artifact>"#,
                    r#"<sources><source title="示例文档" id="a1b2c3" url="https://example.com/guide"/></sources>"#,
                    "\n```xml\n",
                    MARKUP_EXAMPLE,
                    "\n```\n",
                ] {
                    send(&mut ws, "text_delta", json!({"text":chunk})).await;
                }
            } else if text.contains("quote allowance") {
                send(&mut ws, "text_delta", json!({"text":LIMIT_NOTICE})).await;
                send(&mut ws, "text_delta", json!({"text":" is an example."})).await;
            } else {
                send(&mut ws, "text_delta", json!({"text":"fixture answer"})).await;
                if text == "continue" {
                    send(&mut ws, "turn_usage", json!({
                        "input_tokens": 4, "cache_read_tokens": 32_910, "cache_write_tokens": 37_233,
                        "output_tokens": 4, "context_window": 262_144
                    })).await;
                    send(&mut ws, "turn_usage", json!({"output_tokens": 1})).await;
                }
            }
            complete(&mut ws).await;
        }
        return;
    }
}

fn request(
    client: &reqwest::Client,
    gateway: &RunningServer,
    messages: Value,
    stream: bool,
) -> reqwest::RequestBuilder {
    client
        .post(format!("http://{}/v1/chat/completions", gateway.addr))
        .bearer_auth(SIGN_IN)
        .header("x-session-id", "fixture-conversation")
        .json(&json!({ "model": "smart", "messages": messages, "stream": stream }))
}

async fn gateway(pool: Arc<AccountPool>) -> RunningServer {
    start_server(pool, "127.0.0.1", 0).await.unwrap()
}

async fn wait_for_log(pool: &AccountPool, api: &str, status: u16, count: usize) {
    let mut changes = pool.subscribe();
    timeout(Duration::from_secs(2), async {
        while pool
            .snapshot()
            .logs
            .iter()
            .filter(|log| log.api == api && log.status == status)
            .count()
            < count
        {
            changes.recv().await.unwrap();
        }
    })
    .await
    .unwrap();
}

async fn check_desktop_tool_bridge(
    client: &reqwest::Client,
    gateway: &RunningServer,
    turns: &mut mpsc::UnboundedReceiver<(String, Value)>,
) {
    let tools = json!([
        {"name":"Bash","defer_loading":true,"input_schema":{
            "type":"object","required":["command"],"properties":{"command":{"type":"string"}}
        }},
        {"name":"private_tool","allowed_callers":["code_execution_20260120"],"input_schema":{"type":"object"}}
    ]);
    let send_messages = |messages: Value, stream: bool, tools: &Value| {
        desktop_request(
            client,
            gateway,
            json!({
                "model":"claude-opus-bridge", "stream":stream, "max_tokens":128,
                "tools":tools, "messages":messages,
                "system":[{"type":"text","text":"You are running inside the Claude desktop app (Code tab).\nPlatform: win32\nUse the workspace tools for the document."}]
            }),
        )
    };
    let request = |prompt: &str, stream, tools: &Value| {
        send_messages(json!([{"role":"user","content":prompt}]), stream, tools)
    };

    for stream in [false, true] {
        let response = request(DESKTOP_PROMPT, stream, &tools)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!response.contains("need_tool"));
        assert!(response.contains("Reading the document."));
        let tool_id = if stream {
            let events: Vec<Value> = response
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(|data| serde_json::from_str(data).unwrap())
                .collect();
            let call = events
                .iter()
                .find(|event| event["content_block"]["type"] == "tool_use")
                .unwrap();
            assert_eq!(call["content_block"]["name"], "Bash");
            let args = events
                .iter()
                .find_map(|event| event["delta"]["partial_json"].as_str())
                .unwrap();
            let args: Value = serde_json::from_str(args).unwrap();
            assert_eq!(args["command"], DESKTOP_COMMAND);
            assert!(
                events
                    .iter()
                    .any(|event| event["delta"]["stop_reason"] == "tool_use")
            );
            call["content_block"]["id"].as_str().unwrap().to_owned()
        } else {
            let response: Value = serde_json::from_str(&response).unwrap();
            let call = &response["content"][1];
            assert_eq!(call["type"], "tool_use");
            assert_eq!(call["name"], "Bash");
            assert_eq!(call["input"]["command"], DESKTOP_COMMAND);
            assert_eq!(response["stop_reason"], "tool_use");
            call["id"].as_str().unwrap().to_owned()
        };
        let (_, sent) = turns.recv().await.unwrap();
        assert_eq!(sent["text"], DESKTOP_PROMPT);
        assert_eq!(sent["thinking_effort"], "high");
        let preferences = sent["custom_prompt"].as_str().unwrap();
        assert!(preferences.contains("The client is using the Code tab in Claude Desktop."));
        assert!(preferences.contains("Platform: win32"));
        assert!(preferences.contains("Use the workspace tools for the document."));
        assert!(preferences.contains(r#""status":"need_tool""#));
        assert!(!preferences.contains("<client_tool_call>"));
        assert!(preferences.contains("command -v uv"));
        assert!(preferences.contains("uv run --no-project python -X utf8 -"));
        assert!(preferences.contains("quoted here-document"));
        assert!(preferences.contains("verbatim tool output"));
        assert!(!preferences.contains("python3 - <<"));
        assert!(!preferences.contains("You are running inside"));
        assert!(!preferences.contains("private_tool"));

        let followup: Value = send_messages(
            json!([
                {"role":"user","content":DESKTOP_PROMPT},
                {"role":"assistant","content":[
                    {"type":"text","text":"Reading the document."},
                    {"type":"tool_use","id":tool_id,"name":"Bash","input":{"command":DESKTOP_COMMAND}}
                ]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":tool_id,"content":DESKTOP_STDOUT}
                ]}
            ]),
            false,
            &tools,
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(followup["content"][0]["text"], DESKTOP_STDOUT);
        let (_, resumed) = turns.recv().await.unwrap();
        assert_eq!(resumed["thread_id"], sent["thread_id"]);
        assert_eq!(
            resumed["text"],
            format!("Local client tool output (call_id={tool_id}, name=Bash): {DESKTOP_STDOUT}")
        );
        let reminder = resumed["custom_prompt"].as_str().unwrap();
        assert!(reminder.contains("Bash(command*: string)") && reminder.contains("need_tool"));
        assert!(reminder.contains("local client"));
        assert!(!reminder.contains("private_tool"));
        assert!(!reminder.contains("parameters") && !reminder.contains("Platform: win32"));
        assert!(reminder.len() < preferences.len());
    }

    let blocked = request("blocked Desktop tool", false, &tools)
        .send()
        .await
        .unwrap();
    assert_eq!(blocked.status(), 502);
    let error: Value = blocked.json().await.unwrap();
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("current tool list")
    );
    turns.recv().await.unwrap();
    assert!(
        turns.is_empty(),
        "invalid tool output must not try another account"
    );

    let invalid = request("invalid Desktop tool", true, &json!([]))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    turns.recv().await.unwrap();
    assert!(invalid.contains("Checking the document."));
    assert!(invalid.contains("event: error"));
    assert!(invalid.contains("invalid tool call data"));
    assert!(!invalid.contains("need_tool"));
    assert!(!invalid.contains("event: message_stop"));
}

async fn check_desktop_write(
    client: &reqwest::Client,
    gateway: &RunningServer,
    turns: &mut mpsc::UnboundedReceiver<(String, Value)>,
) {
    let tools = json!([
        {"name":"Write","defer_loading":true,"input_schema":{
            "type":"object","required":["file_path","content"],
            "properties":{"file_path":{"type":"string"},"content":{"type":"string"}}
        }},
        {"name":"client_write","input_schema":{"type":"object"}}
    ]);
    let send_messages = |messages, stream, choice: &Value| {
        desktop_request(
            client,
            gateway,
            json!({
                "model":"claude-opus-bridge", "max_tokens":128, "stream":stream,
                "messages":messages, "tools":tools, "tool_choice":choice
            }),
        )
    };
    let args = json!({"file_path":WRITE_PATH,"content":WRITE_CONTENT});
    let encoded_path = serde_json::to_string(WRITE_PATH).unwrap();
    let messages = json!([{"role":"user","content":WRITE_PROMPT}]);

    for (stream, result, is_error) in [false, true].into_iter().flat_map(|stream| {
        [
            (stream, WRITE_RESULT, false),
            (stream, WRITE_RESULT, true),
            (
                stream,
                "Local HTML fixture written - different content fixture",
                false,
            ),
        ]
    }) {
        let choice = if stream {
            json!({"type":"tool","name":"Write"})
        } else {
            json!({"type":"auto"})
        };
        let response = send_messages(messages.clone(), stream, &choice)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let (_, sent) = turns.recv().await.unwrap();
        let prompt = sent["custom_prompt"].as_str().unwrap();
        let call = if stream {
            assert!(prompt.contains(r#"You must call the tool "client_Write_2"."#));
            let response = response.text().await.unwrap();
            assert!(!response.contains("client_Write_2"));
            let events: Vec<Value> = response
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(|data| serde_json::from_str(data).unwrap())
                .collect();
            let call = events
                .iter()
                .find(|e| e["content_block"]["type"] == "tool_use")
                .unwrap();
            assert_eq!(call["content_block"]["name"], "Write");
            let input = events
                .iter()
                .find_map(|event| event["delta"]["partial_json"].as_str())
                .unwrap();
            assert_eq!(serde_json::from_str::<Value>(input).unwrap(), args);
            assert!(
                events
                    .iter()
                    .any(|e| e["delta"]["stop_reason"] == "tool_use")
            );
            json!({
                "type":"tool_use", "id":call["content_block"]["id"],
                "name":"Write", "input":args
            })
        } else {
            let response: Value = response.json().await.unwrap();
            let call = &response["content"][0];
            assert_eq!(call["type"], "tool_use");
            assert_eq!(call["name"], "Write");
            assert_eq!(call["input"], args);
            assert_eq!(response["stop_reason"], "tool_use");
            assert!(prompt.contains(r#""name": "client_Write_2""#));
            assert!(prompt.contains(r#""name": "client_write""#));
            assert!(!prompt.contains(r#""name": "Write""#));
            call.clone()
        };
        let id = &call["id"];

        let followup = send_messages(
            json!([
                {"role":"user","content":WRITE_PROMPT},
                {"role":"assistant","content":[call]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":id,"is_error":is_error,
                     "content":[{"type":"text","text":result}]}
                ]}
            ]),
            stream,
            &json!({"type":"auto"}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
        let (_, resumed) = turns.recv().await.unwrap();
        assert_eq!(resumed["thread_id"], sent["thread_id"]);
        let outgoing = resumed["text"].as_str().unwrap();
        assert!(outgoing.starts_with(&format!(
            "Local client tool output (call_id={}, name=client_Write_2): ",
            id.as_str().unwrap()
        )));
        let receipt_prompt = resumed["custom_prompt"].as_str().unwrap_or_default();
        if is_error {
            assert!(outgoing.contains("Error: "));
            assert!(!receipt_prompt.contains("successful client Write results"));
        } else {
            assert!(receipt_prompt.contains("successful client Write results"));
            assert!(receipt_prompt.contains(r#""tool":"client_Write_2""#));
            assert!(receipt_prompt.contains(r#""status":"succeeded""#));
            assert!(receipt_prompt.contains(id.as_str().unwrap()));
        }
        if result == WRITE_RESULT && !is_error {
            assert!(followup.contains("The local write succeeded."));
            assert!(followup.contains(encoded_path.trim_matches('"')));
            assert!(!followup.contains("tool_use"));
            assert!(!followup.contains("pasted transcript"));
        } else {
            assert!(followup.contains("tool_use"));
            assert!(followup.contains(if is_error {
                "视频原型"
            } else {
                "A different local document"
            }));
        }
    }

    for choice in [
        json!({"type":"none"}),
        json!({"type":"tool","name":"client_write"}),
    ] {
        let response = send_messages(messages.clone(), false, &choice)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 502);
        let (_, sent) = turns.recv().await.unwrap();
        let prompt = sent["custom_prompt"].as_str().unwrap();
        assert!(prompt.contains("Do not substitute a Quick workspace file"));
        assert!(!prompt.contains("client_Write_2"));
    }

    let response = desktop_request(
        client,
        gateway,
        json!({
            "model":"claude-opus-bridge", "max_tokens":128, "stream":true,
            "messages":[{"role":"user","content":QUICK_WRITE_PROMPT}], "tools":tools,
            "thinking":{"type":"adaptive"}
        }),
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .text()
    .await
    .unwrap();
    turns.recv().await.unwrap();
    assert!(response.contains("[Quick: Write]"));
    assert!(response.contains("Quick workspace file written"));
    assert!(!response.contains("tool_use"));
}

fn desktop_request(
    client: &reqwest::Client,
    gateway: &RunningServer,
    body: Value,
) -> reqwest::RequestBuilder {
    client
        .post(format!(
            "http://{}/claude-desktop/v1/messages",
            gateway.addr
        ))
        .bearer_auth(SIGN_IN)
        .json(&body)
}

async fn check_quick_markup(
    client: &reqwest::Client,
    gateway: &RunningServer,
    turns: &mut mpsc::UnboundedReceiver<(String, Value)>,
) {
    let user = json!([{"role":"user","content":MARKUP_PROMPT}]);
    let mut expected = None;
    for (route, body, whole_text, delta_text) in [
        (
            "claude-desktop/v1/messages",
            json!({"model":"claude-opus-bridge", "max_tokens":512, "messages":user}),
            "/content/0/text",
            "/delta/text",
        ),
        (
            "v1/responses",
            json!({"model":"smart", "input":MARKUP_PROMPT,"parallel_tool_calls":false}),
            "/output_text",
            "/delta",
        ),
        (
            "v1/chat/completions",
            json!({"model":"smart", "messages":user}),
            "/choices/0/message/content",
            "/choices/0/delta/content",
        ),
    ] {
        for stream in [false, true] {
            let mut request = body.clone();
            request["stream"] = json!(stream);
            let response = client
                .post(format!("http://{}/{route}", gateway.addr))
                .bearer_auth(SIGN_IN)
                .json(&request)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .text()
                .await
                .unwrap();
            let (_, turn) = turns.recv().await.unwrap();
            assert_eq!(turn["text"], MARKUP_PROMPT);
            if route == "v1/responses" {
                assert!(
                    response.contains(r#""parallel_tool_calls":false"#),
                    "stream={stream}"
                );
            }
            let shown = if stream {
                response
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter(|&data| data != "[DONE]")
                    .map(|data| serde_json::from_str::<Value>(data).unwrap())
                    .filter_map(|event| event.pointer(delta_text)?.as_str().map(str::to_owned))
                    .collect::<String>()
            } else {
                serde_json::from_str::<Value>(&response)
                    .unwrap()
                    .pointer(whole_text)
                    .and_then(Value::as_str)
                    .unwrap()
                    .to_owned()
            };
            if let Some(expected) = &expected {
                assert_eq!(&shown, expected, "{route}, stream = {stream}");
            } else {
                assert!(shown.contains("下一步怎么做？\n\n1. 检查代码 — 梳理目录\n2. 开始设计"));
                assert!(shown.contains("**提纲**\n\n- 第一项"));
                assert!(shown.contains("可以继续推进。〔来源 a1b2c3〕"));
                assert!(shown.contains("[示例文档](<https://example.com/guide>)"));
                assert!(shown.contains(&format!("```xml\n{MARKUP_EXAMPLE}\n```")));
                assert_eq!(shown.matches("<decision").count(), 1);
                assert!(!shown.contains("<artifact"));
                assert!(!shown.contains("<sources"));
                expected = Some(shown);
            }
        }
    }
}

fn ask_user_question_tool() -> Value {
    json!({
        "name":"AskUserQuestion",
        "input_schema": {
            "type":"object", "required":["questions"], "additionalProperties":false,
            "properties": {
                "questions": {
                    "type":"array", "minItems":1, "maxItems":4,
                    "items": {
                        "type":"object", "required":["question","header","options","multiSelect"],
                        "properties":{
                            "question":{"type":"string"}, "header":{"type":"string"},
                            "multiSelect":{"type":"boolean"},
                            "options":{
                                "type":"array", "minItems":2, "maxItems":4,
                                "items":{
                                    "type":"object", "required":["label","description"],
                                    "properties":{"label":{"type":"string"},"description":{"type":"string"}}
                                }
                            }
                        }
                    }
                },
                "answers":{"type":"object"}
            }
        }
    })
}

fn read_tool_response(response: &str, stream: bool) -> (Value, Value) {
    if !stream {
        let response: Value = serde_json::from_str(response).unwrap();
        assert_eq!(response["stop_reason"], "tool_use");
        return (
            response["content"][0].clone(),
            response["content"][1].clone(),
        );
    }
    let events: Vec<Value> = response
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    assert!(
        events
            .iter()
            .any(|e| e["delta"]["stop_reason"] == "tool_use")
    );
    let text: String = events
        .iter()
        .filter_map(|e| e["delta"]["text"].as_str())
        .collect();
    let mut call = events
        .iter()
        .find_map(|e| {
            let block = &e["content_block"];
            (block["type"] == "tool_use").then(|| block.clone())
        })
        .unwrap();
    let input: String = events
        .iter()
        .filter_map(|e| e["delta"]["partial_json"].as_str())
        .collect();
    call["input"] = serde_json::from_str(&input).unwrap();
    (json!({"type":"text","text":text}), call)
}

async fn check_interleaved_tool(
    client: &reqwest::Client,
    gateway: &RunningServer,
    turns: &mut mpsc::UnboundedReceiver<(String, Value)>,
) {
    for stream in [true, false] {
        let response = client
            .post(format!("http://{}/v1/messages", gateway.addr))
            .bearer_auth(SIGN_IN)
            .json(&json!({
                "model":"smart", "stream":stream, "max_tokens":32000,
                "thinking":{"type":"adaptive","display":if stream {"updates"} else {"omitted"}},
                "messages":[{"role":"user","content":AGENT_PROMPT}],
                "tools":[{"name":"Agent","input_schema":{"type":"object"}}]
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        turns.recv().await.unwrap();
        assert!(!response.contains("need_tool"), "stream={stream}");
        let (text, call) = read_tool_response(&response, stream);
        assert_eq!(text["text"], PROGRESS);
        assert_eq!(call["name"], "Agent");
        assert_eq!(
            call["input"],
            json!({"prompt":"检查剩余内容","description":"Review"})
        );
        assert_eq!(response.contains("second"), stream);
    }
}

async fn check_native_questions(
    client: &reqwest::Client,
    gateway: &RunningServer,
    turns: &mut mpsc::UnboundedReceiver<(String, Value)>,
    path: &str,
    model: &str,
    prompt: &str,
) {
    let user = json!({"role":"user","content":prompt});
    let body = json!({
        "model":model, "max_tokens":512, "tools":[ask_user_question_tool()],
        "messages":[user],
    });
    let request_to_gateway = |request: Value| {
        client
            .post(format!("http://{}{path}", gateway.addr))
            .bearer_auth(SIGN_IN)
            .json(&request)
    };
    for stream in [false, true] {
        let mut request = body.clone();
        request["stream"] = json!(stream);
        let response = request_to_gateway(request)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        let (_, asked) = turns.recv().await.unwrap();
        assert_eq!(asked["text"], prompt);
        assert!(
            asked["custom_prompt"]
                .as_str()
                .unwrap()
                .contains("a Quick decision card")
        );

        let (text, call) = read_tool_response(&response, stream);
        let shown = text["text"].as_str().unwrap();
        assert!(shown.contains("可以继续推进。"));
        assert!(shown.contains(MARKUP_EXAMPLE));
        assert!(!shown.contains("1. 检查代码"));
        assert_eq!(call["name"], "AskUserQuestion");
        assert_eq!(
            call["input"]["questions"],
            json!([{
                "question":"下一步怎么做？", "header":"选择 1", "multiSelect":false,
                "options":[
                    {"label":"检查代码","description":"梳理目录"},
                    {"label":"开始设计","description":""},
                    {"label":"补充文档","description":"补齐说明"}
                ]
            }])
        );

        let mut followup = body.clone();
        followup["messages"] = json!([
            user,
            {"role":"assistant","content":[text, call]},
            {"role":"user","content":[{
                "type":"tool_result", "tool_use_id":call["id"], "content":DECISION_ANSWER
            }]},
        ]);
        let reply: Value = request_to_gateway(followup)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let (_, resumed) = turns.recv().await.unwrap();
        let id = call["id"].as_str().unwrap();
        assert_eq!(resumed["thread_id"], asked["thread_id"]);
        assert_eq!(
            resumed["text"],
            format!(
                "Local client tool output (call_id={id}, name=AskUserQuestion): {DECISION_ANSWER}"
            )
        );
        assert_eq!(reply["content"][0]["text"], DECISION_CONTINUATION);
        assert_eq!(reply["stop_reason"], "end_turn");
    }

    for request in [
        {
            let mut request = body.clone();
            request["tool_choice"] = json!({"type":"none"});
            request
        },
        {
            let mut request = body.clone();
            request["tools"][0]["input_schema"] = json!({"type":"object"});
            request
        },
    ] {
        let response: Value = request_to_gateway(request)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        turns.recv().await.unwrap();
        assert_eq!(response["stop_reason"], "end_turn");
        let text = response["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("下一步怎么做？\n\n1. 检查代码"));
        assert!(text.contains("3. 补充文档 — 补齐说明"));
    }
}

#[tokio::test]
async fn resumes_after_restart_fails_over_on_quota_and_stops_on_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    // This integration test is the only test in its process. All workers use this fixture home.
    unsafe { std::env::set_var("AWS_QUICK_BRIDGE_HOME", dir.path()) };
    let quick = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let quick_port = quick.local_addr().unwrap().port();
    let (turns_tx, mut turns) = mpsc::unbounded_channel();
    let (stopped_tx, mut stopped) = mpsc::unbounded_channel();
    let quick_task = tokio::spawn(async move {
        while let Ok((tcp, _)) = quick.accept().await {
            tokio::spawn(quick_turn(tcp, turns_tx.clone(), stopped_tx.clone()));
        }
    });
    let usage = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let usage_port = usage.local_addr().unwrap().port();
    let usage_task = tokio::spawn(async {
        let app = axum::Router::new().fallback(|| async {
            axum::Json(json!({"session":{"used":100,"limit":100,"resume_in_minutes":4}}))
        });
        axum::serve(usage, app).await.unwrap();
    });

    save_config(&BridgeConfig {
        api_key: SIGN_IN.into(),
        port: 0,
        host: "127.0.0.1".into(),
        options: serde_json::from_value(json!({
            "header_wait":"off", "stateful":true, "thinking_effort":"high"
        }))
        .unwrap(),
    })
    .unwrap();
    let primary = account("a", quick_port, usage_port);
    save_accounts(&AccountsFile {
        primary_key: primary.key(),
        accounts: vec![primary, account("b", quick_port, usage_port)],
    })
    .unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(6))
        .build()
        .unwrap();
    let first = gateway(AccountPool::load().unwrap()).await;
    let models: Value = client
        .get(format!("http://{}/claude-desktop/v1/models", first.addr))
        .bearer_auth(SIGN_IN)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let probe_model = models["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["anthropic_family_tier"] == "haiku")
        .unwrap();
    let probe: Value = desktop_request(
        &client,
        &first,
        json!({
            "model":probe_model["id"], "max_tokens":1,
            "messages":[{"role":"user","content":"."}]
        }),
    )
    .timeout(Duration::from_secs(3))
    .send()
    .await
    .expect("the one-token Desktop connection probe should complete before the client timeout")
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    let (_, probe_turn) = turns.recv().await.unwrap();
    assert_eq!(probe_turn["agent_mode"], "fast");
    assert_eq!(probe_turn["thinking_effort"], "off");
    assert_eq!(probe["content"][0]["text"], "fixture answer");
    check_desktop_tool_bridge(&client, &first, &mut turns).await;
    check_interleaved_tool(&client, &first, &mut turns).await;
    check_desktop_write(&client, &first, &mut turns).await;
    check_quick_markup(&client, &first, &mut turns).await;
    for (path, model) in [
        ("/claude-desktop/v1/messages", "claude-opus-bridge"),
        ("/v1/messages", "claude-sonnet-4-6"),
    ] {
        for prompt in [MARKUP_PROMPT, QUESTIONLESS_PROMPT] {
            check_native_questions(&client, &first, &mut turns, path, model, prompt).await;
        }
    }
    request(
        &client,
        &first,
        json!([{"role":"user","content":"remember this question"}]),
        false,
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .bytes()
    .await
    .unwrap();
    let (_, original) = turns.recv().await.unwrap();
    first.stop_and_wait().await;

    let pool = AccountPool::load().unwrap();
    let running = gateway(pool.clone()).await;
    request(
        &client,
        &running,
        json!([
            {"role":"user","content":"remember this question"},
            {"role":"assistant","content":"fixture answer"},
            {"role":"user","content":"continue"}
        ]),
        false,
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .bytes()
    .await
    .unwrap();
    let (_, continuation) = turns.recv().await.unwrap();
    let context = pool
        .snapshot()
        .logs
        .into_iter()
        .find(|entry| entry.api == "chat" && entry.status == 200)
        .and_then(|entry| entry.context)
        .unwrap();
    assert_eq!(context.used_tokens, Some(70_147));
    assert_eq!(
        context.window_tokens.map(|value| value.get()),
        Some(262_144)
    );

    let mut history = vec![
        json!({"role":"user","content":"remember this question"}),
        json!({"role":"assistant","content":"fixture answer"}),
        json!({"role":"user","content":"continue"}),
        json!({"role":"assistant","content":"fixture answer"}),
    ];
    let mut previous = continuation["thread_id"].clone();
    for next in ["rebuild old thread", "rebuild full context"] {
        history.push(json!({"role":"user","content":next}));
        request(&client, &running, json!(history), false)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let (_, stale) = turns.recv().await.unwrap();
        let (_, rebuilt) = turns.recv().await.unwrap();
        assert_eq!(stale["thread_id"], previous);
        assert_ne!(rebuilt["thread_id"], stale["thread_id"]);
        let text = rebuilt["text"].as_str().unwrap();
        assert!(text.contains("remember this question") && text.contains(next));
        previous = rebuilt["thread_id"].clone();
        history.push(json!({"role":"assistant","content":"fixture answer"}));
    }

    let quote = request(
        &client,
        &running,
        json!([{"role":"user","content":"quote allowance"}]),
        true,
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .text()
    .await
    .unwrap();
    turns.recv().await.unwrap();
    let failover = request(
        &client,
        &running,
        json!([{"role":"user","content":"spend allowance"}]),
        true,
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .text()
    .await
    .unwrap();
    let (quota_account, _) = turns.recv().await.unwrap();
    let fallback = turns.try_recv().ok();
    let primary_health = pool.snapshot().accounts[0].health.clone();

    let mut streaming = desktop_request(
        &client,
        &running,
        json!({
            "model":"claude-haiku-bridge", "stream":true, "max_tokens":128,
            "messages":[{"role":"user","content":"wait for cancellation"}]
        }),
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    let (_, interrupted) = turns.recv().await.unwrap();
    while let Some(chunk) = streaming.chunk().await.unwrap() {
        if String::from_utf8_lossy(&chunk).contains("stream started") {
            break;
        }
    }
    drop(streaming);
    let stop = timeout(Duration::from_secs(2), stopped.recv())
        .await
        .ok()
        .flatten();
    wait_for_log(&pool, "messages", 499, 1).await;

    let pending = request(
        &client,
        &running,
        json!([{"role":"user","content":"wait for cancellation"}]),
        false,
    );
    let pending = tokio::spawn(pending.send());
    let (_, before_headers) = turns.recv().await.unwrap();
    pending.abort();
    let stopped_before_headers = timeout(Duration::from_secs(2), stopped.recv())
        .await
        .unwrap();
    assert_eq!(
        stopped_before_headers,
        Some(before_headers["thread_id"].clone())
    );
    wait_for_log(&pool, "chat", 499, 1).await;
    for entry in pool
        .snapshot()
        .logs
        .iter()
        .filter(|entry| entry.status == 499)
    {
        let context = entry.context.unwrap();
        assert_eq!(context.used_tokens, Some(75));
        assert_eq!(
            context.window_tokens.map(|value| value.get()),
            Some(320_000)
        );
    }

    for (path, api, body, event) in [
        (
            "/v1/messages",
            "messages",
            json!({"model":"smart","stream":true,"max_tokens":128,"messages":[{"role":"user","content":"interrupted upstream"}]}),
            "event: error",
        ),
        (
            "/v1/responses",
            "responses",
            json!({"model":"smart","stream":true,"input":"interrupted upstream"}),
            "event: response.failed",
        ),
    ] {
        let response = client
            .post(format!("http://{}{path}", running.addr))
            .bearer_auth(SIGN_IN)
            .json(&body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        turns.recv().await.unwrap();
        assert!(response.contains("partial reply"));
        assert!(response.contains(event));
        assert!(!response.contains("response.completed"));
        assert!(!response.contains("event: message_stop"));
        wait_for_log(&pool, api, 502, 1).await;
        let error = pool
            .snapshot()
            .logs
            .into_iter()
            .find(|entry| entry.api == api && entry.status == 502)
            .unwrap();
        assert_eq!(error.resolved_model, "fixture-model");
        let context = error.context.unwrap();
        assert_eq!(context.used_tokens, Some(100));
        assert_eq!(
            context.window_tokens.map(|value| value.get()),
            Some(200_000)
        );
    }

    running.stop_and_wait().await;
    let pool = AccountPool::load().unwrap();
    let running = gateway(pool.clone()).await;
    request(
        &client,
        &running,
        json!([
            {"role":"user","content":"spend allowance"},
            {"role":"assistant","content":"fixture answer"},
            {"role":"user","content":"continue after the fallback"}
        ]),
        false,
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .bytes()
    .await
    .unwrap();
    let (restored_account, restored_turn) = turns.recv().await.unwrap();
    assert_eq!(restored_account, "Bearer fixture-b");
    assert_eq!(
        restored_turn["thread_id"],
        fallback.as_ref().unwrap().1["thread_id"]
    );
    assert!(
        !restored_turn["text"]
            .as_str()
            .unwrap()
            .contains("spend allowance")
    );

    for _ in 0..2 {
        let limited = request(
            &client,
            &running,
            json!([{"role":"user","content":"all allowances spent"}]),
            false,
        )
        .send()
        .await
        .unwrap();
        assert_eq!(limited.status(), 429);
        assert!(limited.headers().contains_key(reqwest::header::RETRY_AFTER));
    }
    assert_eq!(turns.len(), 2, "cooling accounts were tried again");
    running.stop_and_wait().await;
    usage_task.abort();
    quick_task.abort();

    let resumed = continuation["thread_id"] == original["thread_id"]
        && !continuation["text"]
            .as_str()
            .unwrap()
            .contains("remember this question");
    let failover_ok = quota_account == "Bearer fixture-a"
        && fallback
            .as_ref()
            .is_some_and(|(account, _)| account == "Bearer fixture-b")
        && matches!(primary_health, AccountHealth::CoolingDown { .. })
        && failover.contains("fixture answer")
        && !failover.contains("reached your usage limit");
    assert_eq!(
        (
            resumed,
            quote.contains("is an example."),
            failover_ok,
            stop == Some(interrupted["thread_id"].clone()),
        ),
        (true, true, true, true),
        "respectively: resume, quote, failover, stop"
    );
}
