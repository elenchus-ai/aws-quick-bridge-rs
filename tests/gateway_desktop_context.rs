//! Claude Desktop discovers context support from completed Quick turns.

use aws_quick_bridge_rs::config::{AccountsFile, BridgeConfig, save_accounts, save_config};
use aws_quick_bridge_rs::gateway::start_server;
use aws_quick_bridge_rs::pool::AccountPool;
use reqwest::{Client, RequestBuilder, Response};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::timeout;

#[path = "support/quick.rs"]
mod quick;
use quick::{account, complete, receive, send};

const KEY: &str = "desktop-context-test-key";

async fn models(client: &Client, base: &str) -> Vec<Value> {
    let response: Value = client
        .get(format!("{base}/v1/models"))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(response["first_id"], response["data"][0]["id"]);
    serde_json::from_value(response["data"].clone()).unwrap()
}

async fn reply(quick: &TcpListener, request: RequestBuilder, mode: &str, usage: Value) -> Response {
    let upstream = async {
        let (tcp, _) = quick.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let turn = loop {
            let message = receive(&mut ws).await.unwrap();
            if message["type"] == "user_message" {
                break message;
            }
        };
        let auto = mode == "auto";
        assert_eq!(
            turn["payload"]["agent_mode"],
            if auto { "smart" } else { mode }
        );
        assert_eq!(turn["payload"]["auto_routing"], auto);
        send(&mut ws, "text_delta", json!({"text": "fixture reply"})).await;
        send(&mut ws, "turn_usage", usage).await;
        complete(&mut ws).await;
    };
    let (response, ()) = timeout(Duration::from_secs(8), async {
        tokio::join!(request.send(), upstream)
    })
    .await
    .expect("the gateway should issue a Quick turn");
    response.unwrap().error_for_status().unwrap()
}

async fn message_usage(response: Response, stream: bool) -> Value {
    if !stream {
        return response.json::<Value>().await.unwrap()["usage"].clone();
    }
    let events = response.text().await.unwrap();
    assert!(events.contains("event: message_stop"));
    events
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .find(|v| v["type"] == "message_delta")
        .unwrap()["usage"]
        .clone()
}

fn total_input(usage: &Value) -> u64 {
    [
        "input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ]
    .map(|key| usage[key].as_u64().unwrap())
    .into_iter()
    .sum()
}

async fn check_window_pressure(client: &Client, base: &str, quick: &TcpListener) {
    for (route, stream, model, beta, window, quick_window, used) in [
        (
            "",
            true,
            "smart",
            false,
            200_000u64,
            1_000_000u64,
            950_000u64,
        ),
        ("", false, "smart[1m]", false, 1_000_000, 200_000, 150_000),
        (
            "/claude-desktop",
            true,
            "claude-opus-bridge",
            true,
            1_000_000,
            320_000,
            270_000,
        ),
        (
            "/claude-desktop",
            false,
            "claude-opus-bridge",
            false,
            200_000,
            200_000,
            150_000,
        ),
    ] {
        let mut request = client
            .post(format!("{base}{route}/v1/messages"))
            .bearer_auth(KEY);
        if beta {
            request = request.header("anthropic-beta", "other-feature, context-1m-2025-08-07");
        }
        let request = request.json(&json!({
            "model":model, "stream":stream, "max_tokens":64_000,
            "messages":[{"role":"user","content":"Continue"}],
            "tools":[{"name":"Read","input_schema":{"type":"object"}}]
        }));
        let response = reply(
            quick,
            request,
            "smart",
            json!({
                "input_tokens":100,"cache_read_tokens":used-100,"cache_write_tokens":0,
                "output_tokens":250,"context_window":quick_window
            }),
        )
        .await;
        let usage = message_usage(response, stream).await;
        // All four Quick windows have 50,000 tokens left before reserving the next turn.
        assert_eq!(
            total_input(&usage),
            window - (50_000 - 8_192 - 8_192),
            "{model}, beta={beta}"
        );
        assert_eq!(usage["output_tokens"], 250);
    }
}

async fn check_compacted_usage(
    client: &Client,
    base: &str,
    quick: &TcpListener,
    pool: &AccountPool,
) {
    for (route, stream) in [
        ("", false),
        ("", true),
        ("/claude-desktop", false),
        ("/claude-desktop", true),
    ] {
        let url = format!("{base}{route}/v1/messages");
        let body = json!({
            "model": "claude-opus-bridge", "stream": stream, "max_tokens": 4096,
            "system": "Use the client's tools.",
            "messages": [{"role":"user","content":format!("Summary: {}", "Inspect the local project. ".repeat(350))}],
            "tools": [{"name":"Read","input_schema":{"type":"object","properties":{"file_path":{"type":"string"}}}}]
        });
        let count: Value = client
            .post(format!("{url}/count_tokens"))
            .bearer_auth(KEY)
            .json(&body)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let expected = count["input_tokens"].as_u64().unwrap();
        assert!((2000..3000).contains(&expected));
        let response = reply(
            quick,
            client.post(&url).bearer_auth(KEY).json(&body),
            "smart",
            json!({"input_tokens":252,"cache_read_tokens":132_636,"cache_write_tokens":0,
                "output_tokens":1729,"context_window":1_000_000}),
        )
        .await;
        let usage = message_usage(response, stream).await;
        assert_eq!(total_input(&usage), expected + 4096 + 8192);
        assert_eq!(usage["cache_read_input_tokens"], expected - 252);
        assert_eq!(usage["cache_creation_input_tokens"], 0);
        assert_eq!(usage["output_tokens"], 1729);
        let logs = pool.snapshot().logs;
        let raw = logs.iter().find(|l| l.output_tokens == 1729).unwrap();
        assert_eq!((raw.input_tokens, raw.cached_tokens), (132_888, 132_636));
        assert_eq!(raw.context.unwrap().used_tokens, Some(132_888));
    }
}

#[tokio::test]
async fn discovered_routes_use_1m_only_after_quick_confirms_the_window() {
    let dir = tempfile::tempdir().unwrap();
    // This integration test is the only test in the process.
    unsafe { std::env::set_var("AWS_QUICK_BRIDGE_HOME", dir.path()) };
    let quick = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = quick.local_addr().unwrap().port();
    let primary = account("primary", port, port);
    let secondary = account("secondary", port, port);
    let secondary_key = secondary.key();
    save_accounts(&AccountsFile {
        primary_key: primary.key(),
        accounts: vec![primary, secondary],
    })
    .unwrap();
    save_config(&BridgeConfig {
        api_key: KEY.into(),
        host: "127.0.0.1".into(),
        port: 0,
        options: serde_json::from_value(json!({"stateful": false})).unwrap(),
    })
    .unwrap();

    let pool = AccountPool::load().unwrap();
    let gateway = start_server(pool.clone(), "127.0.0.1", 0).await.unwrap();
    let base = format!("http://{}/claude-desktop", gateway.addr);
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(6))
        .build()
        .unwrap();
    let probe = |model: &Value| {
        client
            .post(format!("{base}/v1/messages"))
            .bearer_auth(KEY)
            .json(&json!({
                "model": model, "max_tokens": 1,
                "messages": [{"role": "user", "content": "."}]
            }))
    };
    let no_1m = |models: &[Value]| models.iter().all(|m| m.get("supports_1m").is_none());
    for (mode, id, window) in [
        ("smart", "claude-opus-bridge", 1_000_000),
        ("balanced", "claude-sonnet-bridge", 320_000),
        ("fast", "claude-haiku-bridge", 200_000),
        ("auto", "claude-auto-bridge", 1_000_000),
    ] {
        let mut config = pool.config();
        config.options.insert("default_model".into(), json!(mode));
        pool.update_config(config).unwrap();
        let discovered = models(&client, &base).await;
        assert_eq!(discovered[0]["id"], id);
        assert!(no_1m(&discovered));
        let response: Value = reply(
            &quick,
            probe(&discovered[0]["id"]),
            mode,
            json!({"resolved_model_id": "sonnet-5", "context_window": window}),
        )
        .await
        .json()
        .await
        .unwrap();
        assert_eq!(response["content"][0]["text"], "fixture reply");
    }
    let discovered = models(&client, &base).await;
    assert!(no_1m(&discovered));
    let smart_id = &discovered[1]["id"];
    assert_eq!(smart_id, "claude-opus-bridge");
    pool.set_primary(&secondary_key).unwrap();
    reply(
        &quick,
        probe(smart_id),
        "smart",
        json!({"resolved_model_id": "sonnet-5", "context_window": 1_000_000}),
    )
    .await
    .bytes()
    .await
    .unwrap();

    let discovered = models(&client, &base).await;
    for model in &discovered {
        assert_eq!(
            model.get("supports_1m"),
            (model["id"] == *smart_id).then_some(&Value::Bool(true))
        );
    }
    let smart = &discovered[1];
    let response = reply(
        &quick,
        client
            .post(format!("{base}/v1/messages"))
            .bearer_auth(KEY)
            .header("anthropic-beta", "context-1m-2025-08-07")
            .json(&json!({
                "model": format!("{}[1m]", smart["id"].as_str().unwrap()),
                "max_tokens": 1024, "stream": true,
                "messages": [{"role": "user", "content": "continue the long conversation"}]
            })),
        "smart",
        json!({
            "resolved_model_id": "sonnet-5", "contextWindow": 1_000_000,
            "input_tokens": 50_000, "cache_read_tokens": 170_000, "cache_write_tokens": 20_000,
            "output_tokens": 1
        }),
    )
    .await;
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let usage = message_usage(response, true).await;
    assert_eq!(total_input(&usage), 240_000 + 1024);
    assert_eq!(usage["cache_read_input_tokens"], 0);
    let logs = pool.snapshot().logs;
    let raw = logs.iter().find(|l| l.cached_tokens == 170_000).unwrap();
    assert_eq!(raw.input_tokens - raw.cached_tokens, 70_000);
    assert_eq!(raw.context.unwrap().used_tokens, Some(240_000));
    assert_eq!(models(&client, &base).await[1]["supports_1m"], true);

    reply(
        &quick,
        probe(smart_id),
        "smart",
        json!({"resolved_model_id": "sonnet-5-5", "context_window": 200_000}),
    )
    .await
    .bytes()
    .await
    .unwrap();
    assert!(no_1m(&models(&client, &base).await));
    pool.set_enabled(&secondary_key, false).unwrap();
    assert_eq!(models(&client, &base).await[1]["supports_1m"], true);
    check_compacted_usage(&client, &format!("http://{}", gateway.addr), &quick, &pool).await;
    check_window_pressure(&client, &format!("http://{}", gateway.addr), &quick).await;
    gateway.stop_and_wait().await;
}
