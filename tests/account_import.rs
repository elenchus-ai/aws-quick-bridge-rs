use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::AsyncWriteExt;

#[derive(Default)]
struct Requests {
    refresh: AtomicUsize,
    profile: AtomicUsize,
}

#[tokio::test]
async fn cli_imports_magpie_and_jsonl_without_replaying_a_rotated_grant() {
    let dir = tempfile::tempdir().unwrap();
    let requests = Arc::new(Requests::default());
    let stub = Router::new()
        .route(
            "/token",
            post(
                |State(req): State<Arc<Requests>>, Json(input): Json<Value>| async move {
                    req.refresh.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(input["clientId"], "fixture-client");
                    assert_eq!(input["clientSecret"], "fixture-secret");
                    match input["refreshToken"].as_str() {
                        Some("fixture-refresh") => (
                            StatusCode::OK,
                            Json(json!({
                                "accessToken": "fixture-access",
                                "refreshToken": "rotated-refresh",
                                "idToken": "issued-id",
                                "expiresIn": 3600
                            })),
                        ),
                        Some("old-grant") => (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({"error": "invalid_grant marker-that-must-be-redacted"})),
                        ),
                        _ => panic!("unexpected refresh grant"),
                    }
                    .into_response()
                },
            ),
        )
        .route(
            "/integration/quick-work/user-info",
            post(
                |State(req): State<Arc<Requests>>, headers: HeaderMap| async move {
                    match headers.get("authorization").unwrap().to_str().unwrap() {
                        "Bearer fixture-access" => {
                            if req.profile.fetch_add(1, Ordering::SeqCst) == 0 {
                                (StatusCode::SERVICE_UNAVAILABLE, Json(json!({}))).into_response()
                            } else {
                                Json(json!({"userInfo": {"email": "verified@example.test"}}))
                                    .into_response()
                            }
                        }
                        "Bearer direct-access" => {
                            Json(json!({"userInfo": {"email": "direct@example.test"}}))
                                .into_response()
                        }
                        _ => panic!("unexpected access token"),
                    }
                },
            ),
        )
        .with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
    std::fs::write(
        dir.path().join("config.json"),
        json!({
            "apiKey": "fixture-api-key",
            "options": {"oidc_base": endpoint, "data_plane_url": endpoint, "proxy": "direct"}
        })
        .to_string(),
    )
    .unwrap();

    let account = |refresh| {
        json!({
            "stage": "prod",
            "tenant_url": endpoint,
            "email": "unverified@example.test",
            "tokens": { "refresh_token": refresh },
            "client": {
                "client_id": "fixture-client",
                "client_secret": "fixture-secret",
                "idc_region": "us-east-1"
            }
        })
    };
    let file = dir.path().join("oauth-sessions.json");
    std::fs::write(
        &file,
        json!({"accounts": {
            "bad": account("old-grant"),
            "first": account("fixture-refresh"),
            "same-grant": account("fixture-refresh"),
            "bad-endpoint": {
                "refresh_token": "should-not-be-sent",
                "client_id": "fixture-client",
                "client_secret": "fixture-secret",
                "region": "us-east-1",
                "tokenEndpoint": "https://untrusted.example.test/token"
            }
        }})
        .to_string(),
    )
    .unwrap();
    let command = || {
        let mut cli = tokio::process::Command::new(env!("CARGO_BIN_EXE_aws-quick-bridge-rs"));
        cli.env("AWS_QUICK_BRIDGE_HOME", dir.path())
            .args(["account", "import"])
            .kill_on_drop(true);
        cli
    };
    let imported = command().arg(&file).output().await.unwrap();
    assert!(!imported.status.success());
    let stdout = String::from_utf8(imported.stdout).unwrap();
    let stderr = String::from_utf8(imported.stderr).unwrap();
    assert!(
        stdout.contains("新增 1，更新 0，跳过 1，失败 2"),
        "{stdout}"
    );
    for secret in [
        "marker-that-must-be-redacted",
        "should-not-be-sent",
        "fixture-secret",
    ] {
        assert!(!stdout.contains(secret) && !stderr.contains(secret));
    }
    assert_eq!(requests.refresh.load(Ordering::SeqCst), 2);
    assert_eq!(requests.profile.load(Ordering::SeqCst), 2);

    let portable = json!({
        "access": "direct-access",
        "refresh": "none",
        "idToken": "unverified-id",
        "email": "unverified@example.test",
        "tenantUrl": endpoint
    });
    let mut cli = command()
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    cli.stdin
        .take()
        .unwrap()
        .write_all(format!("{portable}\nmalformed\n").as_bytes())
        .await
        .unwrap();
    let imported = cli.wait_with_output().await.unwrap();
    assert!(!imported.status.success());
    let stdout = String::from_utf8(imported.stdout).unwrap();
    assert!(
        stdout.contains("新增 1，更新 0，跳过 0，失败 1"),
        "{stdout}"
    );
    assert_eq!(requests.refresh.load(Ordering::SeqCst), 2);

    let stored = std::fs::read_to_string(dir.path().join("accounts.json")).unwrap();
    assert!(!stored.contains("unverified@example.test") && !stored.contains("unverified-id"));
    let stored: Value = serde_json::from_str(&stored).unwrap();
    let accounts = stored["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0]["email"], "verified@example.test");
    assert_eq!(accounts[0]["refresh"], "rotated-refresh");
    assert_eq!(accounts[1]["email"], "direct@example.test");

    let canonical_path = dir.path().join("accounts.json");
    std::fs::write(&canonical_path, "{invalid local data").unwrap();
    let refused = command().arg(file).output().await.unwrap();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8(refused.stderr)
            .unwrap()
            .contains("账号文件无法读取")
    );
    assert_eq!(requests.refresh.load(Ordering::SeqCst), 2);
    assert_eq!(
        std::fs::read_to_string(&canonical_path).unwrap(),
        "{invalid local data"
    );
    server.abort();
}
