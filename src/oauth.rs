//! Amazon Quick 个人账号原生桌面端 OAuth 登录与令牌刷新（PKCE S256）。

use crate::config::{AccountRecord, Settings, normalize_stage};
use anyhow::{Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use parking_lot::Mutex;
use rand::Rng;
use regex::Regex;
use reqwest::Client;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;
use subtle::ConstantTimeEq;
use thiserror::Error;
use url::Url;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum OAuthError {
    #[error("{0}")]
    Expired(String),
    #[error("HTTP {status} from {host}: {body}")]
    Http {
        status: u16,
        host: String,
        body: String,
    },
    #[error("{1}")]
    Step(u16, String),
    #[error("{0}")]
    Other(String),
}

impl OAuthError {
    pub fn is_expired(&self) -> bool {
        matches!(self, OAuthError::Expired(_))
    }

    pub fn step_status(&self) -> u16 {
        match self {
            OAuthError::Step(s, _) => *s,
            _ => 500,
        }
    }
}

#[cfg(test)]
pub(crate) fn test_token_renewal_rejected(status: u16, body: &str) -> bool {
    token_renewal_rejected(status, body)
}

fn token_renewal_rejected(status: u16, body: &str) -> bool {
    match status {
        400 => {
            static REFUSED_RE: OnceLock<Regex> = OnceLock::new();
            REFUSED_RE.get_or_init(|| {
                Regex::new(r"(?i)invalid_(grant|client)|InvalidGrant|InvalidClient|UnauthorizedClient|unauthorized_client|ExpiredToken|expired").unwrap()
            }).is_match(body)
        }
        401 => true,
        403 => body.contains("not authorized to perform: sso-oauth:CreateTokenWithIAM"),
        _ => false,
    }
}

#[cfg(test)]
#[test]
fn only_explicit_token_renewal_rejections_require_sign_in() {
    assert!(token_renewal_rejected(400, r#"{"error":"invalid_grant"}"#));
    assert!(token_renewal_rejected(401, "Unauthorized"));
    assert!(!token_renewal_rejected(403, "Forbidden"));
    assert!(!token_renewal_rejected(429, r#"{"error":"slow_down"}"#));
    assert!(!token_renewal_rejected(503, "Service unavailable"));
}

pub fn is_device_id(val: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
    });
    re.is_match(val)
}

fn social_discovery(stage: &str) -> &'static str {
    match stage {
        "beta" | "integ" | "dev" => "https://devtest.quicksuite.aws.dev/sn",
        _ => "https://quick.aws.com/sn",
    }
}

fn social_data_plane(stage: &str) -> &'static str {
    match stage {
        "beta" | "integ" | "dev" => {
            "https://cell001.dp.appintegrations.us-west-2.beta.plato.ai.aws.dev"
        }
        _ => "https://cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev",
    }
}

fn social_scopes(stage: &str) -> &'static [&'static str] {
    match stage {
        "beta" | "integ" | "dev" => &["quicksight_test:read_write"],
        _ => &["quicksight:read_write"],
    }
}

fn data_plane(stage: &str, cfg: &Settings) -> String {
    if !cfg.data_plane_url.is_empty() {
        cfg.data_plane_url.clone()
    } else {
        social_data_plane(stage).to_string()
    }
}

fn oidc_endpoint(region: &str, cfg: &Settings) -> String {
    if !cfg.oidc_base.is_empty() {
        cfg.oidc_base.clone()
    } else {
        format!("https://oidc.{region}.amazonaws.com")
    }
}

pub(crate) fn is_aws_region(region: &str) -> bool {
    let Some((country, rest)) = region.split_once('-') else {
        return false;
    };
    let Some((scope, zone)) = rest.rsplit_once('-') else {
        return false;
    };
    country.len() == 2
        && country.bytes().all(|byte| byte.is_ascii_lowercase())
        && scope
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_lowercase()))
        && !zone.is_empty()
        && zone.bytes().all(|byte| byte.is_ascii_digit())
}

pub(crate) fn canonical_quick_tenant(value: &str) -> Option<String> {
    let value = value.trim().trim_end_matches('/');
    let url = if value.contains("://") {
        Url::parse(value).ok()?
    } else {
        Url::parse(&format!("https://{value}")).ok()?
    };
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let host = url.host_str()?.strip_suffix(".plato.ai.aws.dev")?;
    let (cell, location) = host.split_once(".dp.appintegrations.")?;
    let (region, stage) = location.split_once('.')?;
    if cell.is_empty()
        || !is_aws_region(region)
        || !matches!(stage, "prod" | "beta" | "integ" | "dev")
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

pub fn discovery_url(
    stage: &str,
    nonce: &str,
    port: u16,
    app_version: &str,
    cfg: &Settings,
) -> String {
    let surface_raw = format!("desktop:{nonce}:{port}:{app_version}");
    let surface = urlencoding::encode(&surface_raw);
    if !cfg.discovery_url.is_empty() {
        return format!("{}?qwSurface={surface}", cfg.discovery_url);
    }
    format!("{}?qwSurface={surface}", social_discovery(stage))
}

pub fn redirect_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

fn user_info_base(stage: &str, tenant_url: &str, cfg: &Settings) -> String {
    let tenant = tenant_url.trim().trim_end_matches('/');
    if tenant.contains("dp.appintegrations") {
        tenant.to_string()
    } else {
        data_plane(stage, cfg)
    }
}

fn one_line(v: Option<&Value>) -> String {
    let Some(v) = v else {
        return String::new();
    };
    let s = match v {
        Value::String(s) => s.as_str(),
        Value::Null => return String::new(),
        _ => return v.to_string(),
    };
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn first_value(raw: &Value, keys: &[&str]) -> String {
    for k in keys {
        let s = one_line(raw.get(*k));
        if !s.is_empty() {
            return s;
        }
    }
    String::new()
}

#[derive(Debug, Clone, Default)]
pub struct UserInfo {
    pub email: String,
    pub user_name: String,
    pub display_name: String,
    pub user_arn: String,
    pub aws_account_id: String,
    pub account_name: String,
}

pub fn normalize_user_info(raw: &Value) -> UserInfo {
    let src = raw.get("userInfo").filter(|v| v.is_object()).unwrap_or(raw);
    UserInfo {
        email: first_value(src, &["email", "emailAddress"]),
        user_name: first_value(src, &["userName", "user_name", "username"]),
        display_name: first_value(src, &["displayName", "display_name"]),
        user_arn: first_value(
            src,
            &[
                "userArn",
                "user_arn",
                "quicksightExternalUserArn",
                "quicksight_external_user_arn",
            ],
        ),
        aws_account_id: first_value(src, &["awsAccountId", "aws_account_id", "accountId"]),
        account_name: first_value(src, &["accountName", "account_name"]),
    }
}

pub fn decode_jwt(token: &str) -> Option<serde_json::Map<String, Value>> {
    let part = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(part).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    val.as_object().cloned()
}

#[derive(Debug, Clone, Default)]
pub struct TokenBundle {
    pub access_token: String,
    pub refresh_token: String,
    pub id_token: String,
    pub expires_in: i64,
}

fn tokens_from(raw: &Value) -> TokenBundle {
    let expires_in = raw
        .get("expires_in")
        .or_else(|| raw.get("expiresIn"))
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0);
    TokenBundle {
        access_token: first_value(raw, &["access_token", "accessToken"]),
        refresh_token: first_value(raw, &["refresh_token", "refreshToken"]),
        id_token: first_value(raw, &["id_token", "idToken"]),
        expires_in,
    }
}

fn http_client_builder(cfg: &Settings) -> reqwest::ClientBuilder {
    let mut builder = Client::builder().timeout(Duration::from_secs(30));
    let proxy = cfg.proxy.trim();
    if matches!(
        proxy.to_ascii_lowercase().as_str(),
        "direct" | "none" | "off"
    ) {
        builder = builder.no_proxy();
    } else if !proxy.is_empty()
        && let Ok(p) = reqwest::Proxy::all(proxy)
    {
        builder = builder.proxy(p);
    }
    builder
}

pub fn build_http_client(cfg: &Settings) -> Client {
    static CLIENTS: OnceLock<Mutex<HashMap<String, Client>>> = OnceLock::new();
    let raw = cfg.proxy.trim();
    let key = if matches!(raw.to_ascii_lowercase().as_str(), "direct" | "none" | "off") {
        "direct".to_owned()
    } else {
        raw.to_owned()
    };
    let map = CLIENTS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(client) = map.lock().get(&key) {
        return client.clone();
    }
    let client = http_client_builder(cfg)
        .build()
        .unwrap_or_else(|_| Client::new());
    let mut guard = map.lock();
    if guard.len() >= 16 {
        guard.clear();
    }
    guard.entry(key).or_insert_with(|| client.clone()).clone()
}

pub(crate) fn import_http_client(cfg: &Settings) -> Result<Client, reqwest::Error> {
    http_client_builder(cfg)
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

async fn request_json(
    req: reqwest::RequestBuilder,
    endpoint: &str,
) -> std::result::Result<Value, OAuthError> {
    let host = Url::parse(endpoint)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_string()))
        .unwrap_or_else(|| endpoint.to_string());
    let resp = req
        .send()
        .await
        .map_err(|e| OAuthError::Other(format!("request to {host} failed: {e}")))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let trimmed = text.chars().take(1_048_576).collect::<String>();
    if !(200..300).contains(&status) {
        return Err(OAuthError::Http {
            status,
            host,
            body: trimmed.trim().chars().take(300).collect(),
        });
    }
    let val: Value = serde_json::from_str(&trimmed)
        .map_err(|_| OAuthError::Other(format!("invalid JSON from {host}")))?;
    if !val.is_object() {
        return Err(OAuthError::Other(format!("invalid JSON from {host}")));
    }
    Ok(val)
}

async fn post_json(
    client: &Client,
    endpoint: &str,
    payload: &Value,
    bearer: Option<&str>,
) -> std::result::Result<Value, OAuthError> {
    let mut req = client
        .post(endpoint)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .json(payload);
    if let Some(tok) = bearer {
        req = req.header("authorization", format!("Bearer {tok}"));
    }
    request_json(req, endpoint).await
}

pub(crate) async fn fetch_user_info(
    client: &Client,
    stage: &str,
    tenant_url: &str,
    tokens: &TokenBundle,
    cfg: &Settings,
) -> std::result::Result<UserInfo, OAuthError> {
    if tokens.access_token.is_empty() {
        return Err(OAuthError::Other(
            "token response has no access_token".into(),
        ));
    }
    let base = user_info_base(stage, tenant_url, cfg);
    if base.is_empty() {
        return Err(OAuthError::Other(
            "discovery response has no tenant_url".into(),
        ));
    }
    let url = format!("{base}/integration/quick-work/user-info");
    let raw = post_json(client, &url, &json!({}), Some(&tokens.access_token)).await?;
    Ok(normalize_user_info(&raw))
}

fn prefer(a: &str, b: &str) -> String {
    if !a.trim().is_empty() {
        a.to_string()
    } else {
        b.to_string()
    }
}

pub fn session_fields(
    base: &AccountRecord,
    tokens: &TokenBundle,
    info: &UserInfo,
    cfg: &Settings,
) -> Result<AccountRecord> {
    let access = tokens.access_token.trim().to_string();
    let id_token = tokens.id_token.trim().to_string();
    if id_token.is_empty() && access.is_empty() {
        return Err(anyhow!("token response has no id_token/access_token"));
    }

    let mut tenant = base.tenant_url.trim().to_string();
    if tenant.is_empty() {
        tenant = data_plane(&base.stage, cfg);
    }
    tenant = tenant.trim_end_matches('/').to_string();
    if !tenant.contains("://") {
        tenant = format!("https://{tenant}");
    }
    let parsed = Url::parse(&tenant)
        .map_err(|_| anyhow!("cannot derive ws_host from tenant_url {:?}", tenant))?;
    let host_port = match parsed.port() {
        Some(p) => format!("{}:{p}", parsed.host_str().unwrap_or("")),
        None => parsed.host_str().unwrap_or("").to_string(),
    };
    if host_port.is_empty() {
        return Err(anyhow!(
            "cannot derive ws_host from tenant_url {:?}",
            tenant
        ));
    }

    let claims = decode_jwt(&id_token).or_else(|| decode_jwt(&access));
    let claim_str = |k: &str| -> String {
        claims
            .as_ref()
            .and_then(|m| m.get(k))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let sub = claim_str("sub");
    let actor_arn = if !info.user_arn.trim().is_empty() {
        info.user_arn.trim().to_string()
    } else if sub.starts_with("arn:") {
        sub
    } else {
        String::new()
    };
    let region = if !base.region.trim().is_empty() {
        base.region.trim().to_string()
    } else {
        let cr = claim_str("region");
        if !cr.is_empty() {
            cr
        } else {
            "us-east-1".to_string()
        }
    };

    let now_ms = Utc::now().timestamp_millis();
    let expires = if tokens.expires_in > 0 {
        now_ms.saturating_add(tokens.expires_in.saturating_mul(1000))
    } else if let Some(exp) = claims
        .as_ref()
        .and_then(|m| m.get("exp"))
        .and_then(|v| v.as_i64())
    {
        if exp > 0 { exp.saturating_mul(1000) } else { 0 }
    } else {
        0
    };

    let email = prefer(&info.email, &base.email);
    let display_name = prefer(&info.display_name, &base.display_name);
    let account_name = prefer(&info.account_name, &base.account_name);
    let account_id = [
        email.as_str(),
        info.user_name.as_str(),
        display_name.as_str(),
        actor_arn.as_str(),
        base.account_id.as_str(),
        parsed.host_str().unwrap_or(""),
    ]
    .into_iter()
    .find(|s| !s.is_empty())
    .unwrap_or("")
    .to_string();

    let claim_acc = claim_str("aws_account_id");
    let aws_acc = if !info.aws_account_id.is_empty() {
        info.aws_account_id.clone()
    } else if !claim_acc.is_empty() {
        claim_acc
    } else {
        base.aws_account_id.clone()
    };

    let ws_host = if parsed.scheme() == "http" {
        format!("ws://{host_port}")
    } else {
        host_port
    };
    let device_id = if is_device_id(&base.device_id) {
        base.device_id.clone()
    } else {
        Uuid::new_v4().to_string()
    };

    Ok(AccountRecord {
        auth_type: "oauth".to_string(),
        access,
        refresh: if !tokens.refresh_token.trim().is_empty() {
            tokens.refresh_token.trim().to_string()
        } else {
            base.refresh.clone()
        },
        expires,
        id_token,
        account_id,
        email,
        display_name,
        account_name,
        actor_arn: prefer(&actor_arn, &base.actor_arn),
        aws_account_id: aws_acc,
        stage: base.stage.clone(),
        region,
        tenant_url: tenant,
        ws_host,
        client_id: base.client_id.clone(),
        client_secret: base.client_secret.clone(),
        issuer_url: base.issuer_url.clone(),
        idc_region: base.idc_region.clone(),
        token_endpoint: base.token_endpoint.clone(),
        redirect_uri: base.redirect_uri.clone(),
        device_id,
        desktop_credential: base.desktop_credential.clone(),
        enabled: base.enabled,
    })
}

/// Builds an identity from the latest Quick response without reusing earlier identity fields.
pub(crate) fn verified_profile_record(
    base: &AccountRecord,
    tokens: &TokenBundle,
    info: &UserInfo,
    cfg: &Settings,
) -> Result<AccountRecord> {
    let mut base = base.clone();
    base.account_id.clear();
    base.email.clear();
    base.actor_arn.clear();
    let mut verified = session_fields(&base, tokens, info, cfg)?;
    verified.account_id = [&verified.email, &info.user_name, &verified.actor_arn]
        .into_iter()
        .find(|identity| !identity.is_empty())
        .cloned()
        .ok_or_else(|| anyhow!("Quick 未返回可识别的账号身份"))?;
    Ok(verified)
}

pub(crate) async fn refresh_tokens(
    client: &Client,
    auth: &AccountRecord,
    cfg: &Settings,
) -> std::result::Result<TokenBundle, OAuthError> {
    let token = auth.refresh.trim();
    if token.is_empty() || token == "none" {
        return Err(OAuthError::Expired(
            "Amazon Quick: no refresh token is stored; sign in again".into(),
        ));
    }
    let ep = if !auth.token_endpoint.is_empty() {
        auth.token_endpoint.clone()
    } else {
        let r = if !auth.idc_region.is_empty() {
            auth.idc_region.as_str()
        } else if !auth.region.is_empty() {
            auth.region.as_str()
        } else {
            "us-east-1"
        };
        format!("{}/token", oidc_endpoint(r, cfg))
    };

    let res = post_json(
        client,
        &ep,
        &json!({
            "clientId": auth.client_id,
            "clientSecret": auth.client_secret,
            "grantType": "refresh_token",
            "refreshToken": token,
        }),
        None,
    )
    .await;

    let raw = match res {
        Ok(v) => v,
        Err(OAuthError::Http {
            status, ref body, ..
        }) if token_renewal_rejected(status, body) => {
            return Err(OAuthError::Expired("账号续期被拒绝，请重新授权".into()));
        }
        Err(e) => return Err(e),
    };

    let tokens = tokens_from(&raw);
    if tokens.access_token.is_empty() {
        return Err(OAuthError::Other("refresh returned no access_token".into()));
    }
    Ok(tokens)
}

/// 使用 refresh_token 向 OIDC 端点刷新访问令牌与用户信息。
pub async fn refresh_account(
    auth: &AccountRecord,
    cfg: &Settings,
) -> std::result::Result<AccountRecord, OAuthError> {
    let stage = normalize_stage(&auth.stage);
    let client = build_http_client(cfg);
    let tokens = refresh_tokens(&client, auth, cfg).await?;
    let info = fetch_user_info(&client, &stage, &auth.tenant_url, &tokens, cfg).await?;
    let mut base = auth.clone();
    base.stage = stage;
    verified_profile_record(&base, &tokens, &info, cfg)
        .map_err(|e| OAuthError::Other(e.to_string()))
}

fn random_token() -> String {
    let mut buf = [0u8; 32];
    rand::rng().fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(buf)
}

fn same_secret(a: &str, b: &str) -> bool {
    !a.is_empty() && a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn append_query(endpoint: &str, params: &[(&str, &str)]) -> Result<String> {
    let mut u = Url::parse(endpoint)?;
    {
        let mut pairs = u.query_pairs_mut();
        for (k, v) in params {
            pairs.append_pair(k, v);
        }
    }
    Ok(u.to_string())
}

#[derive(Debug, Clone, Default)]
pub struct DiscoveryData {
    pub issuer_url: String,
    pub tenant_url: String,
    pub idc_region: String,
}

#[derive(Debug, Clone)]
pub struct LoginFlow {
    pub stage: String,
    pub port: u16,
    pub app_version: String,
    pub redirect_uri: String,
    pub state: String,
    pub nonce: String,
    pub verifier: String,
    pub discovery: Option<DiscoveryData>,
    pub client_id: String,
    pub client_secret: String,
    pub authorize_url: String,
}

fn discovery_value<'a>(query: &'a HashMap<String, String>, keys: &[&str]) -> &'a str {
    keys.iter()
        .filter_map(|key| query.get(*key).map(|value| value.trim()))
        .find(|value| !value.is_empty())
        .unwrap_or("")
}

impl LoginFlow {
    pub fn new(stage: &str, port: u16, app_version: &str) -> Self {
        let stage = normalize_stage(stage);
        let redirect = redirect_uri(port);
        Self {
            stage,
            port,
            app_version: app_version.to_string(),
            redirect_uri: redirect,
            state: random_token(),
            nonce: random_token(),
            verifier: random_token(),
            discovery: None,
            client_id: String::new(),
            client_secret: String::new(),
            authorize_url: String::new(),
        }
    }

    pub fn challenge(&self) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(self.verifier.as_bytes()))
    }

    pub fn login_url(&self, cfg: &Settings) -> String {
        discovery_url(&self.stage, &self.nonce, self.port, &self.app_version, cfg)
    }

    pub(crate) fn validate_discovery_callback(
        &self,
        query: &HashMap<String, String>,
        cfg: &Settings,
    ) -> std::result::Result<(), OAuthError> {
        if !same_secret(
            query.get("nonce").map(|s| s.as_str()).unwrap_or(""),
            &self.nonce,
        ) {
            return Err(OAuthError::Step(400, "Discovery nonce mismatch.".into()));
        }
        if !self.authorize_url.is_empty() || !discovery_value(query, &["error"]).is_empty() {
            return Ok(());
        }
        if discovery_value(query, &["issuerUrl", "issuer_url", "issuer"]).is_empty() {
            return Err(OAuthError::Step(
                400,
                "The discovery callback did not provide an issuer.".into(),
            ));
        }
        let region = discovery_value(query, &["idcRegion", "idc_region"]);
        if !region.is_empty() && !is_aws_region(region) {
            return Err(OAuthError::Step(
                400,
                "The discovery callback supplied an invalid AWS region.".into(),
            ));
        }
        let tenant = discovery_value(query, &["tenantUrl", "tenant_url"]);
        if !tenant.is_empty()
            && tenant != cfg.data_plane_url
            && canonical_quick_tenant(tenant).is_none()
        {
            return Err(OAuthError::Step(
                400,
                "The discovery callback supplied an invalid Quick tenant.".into(),
            ));
        }
        Ok(())
    }

    /// 处理发现回调：注册动态 OIDC 客户端并生成授权跳转地址。
    pub async fn process_discovery(
        &mut self,
        query: &HashMap<String, String>,
        cfg: &Settings,
    ) -> std::result::Result<String, OAuthError> {
        self.validate_discovery_callback(query, cfg)?;
        if !self.authorize_url.is_empty() {
            return Ok(self.authorize_url.clone());
        }
        if !discovery_value(query, &["error"]).is_empty() {
            return Err(OAuthError::Step(
                400,
                "Quick declined the sign-in. Start the sign-in again.".into(),
            ));
        }
        let issuer_url = discovery_value(query, &["issuerUrl", "issuer_url", "issuer"]);
        let idc_region = discovery_value(query, &["idcRegion", "idc_region"]);
        let idc_region = if idc_region.is_empty() {
            "us-east-1"
        } else {
            idc_region
        };
        let tenant = discovery_value(query, &["tenantUrl", "tenant_url"]);
        self.discovery = Some(DiscoveryData {
            issuer_url: issuer_url.to_owned(),
            tenant_url: canonical_quick_tenant(tenant).unwrap_or_else(|| tenant.to_owned()),
            idc_region: idc_region.to_owned(),
        });

        let challenge = self.challenge();
        let client = build_http_client(cfg);
        let reg_url = format!("{}/client/register", oidc_endpoint(idc_region, cfg));
        let scopes = social_scopes(&self.stage);
        let registered = post_json(
            &client,
            &reg_url,
            &json!({
                "clientName": "AmazonQuick-Desktop",
                "clientType": "public",
                "scopes": scopes,
                "grantTypes": ["authorization_code", "refresh_token"],
                "redirectUris": [&self.redirect_uri],
                "issuerUrl": issuer_url,
            }),
            None,
        )
        .await
        .map_err(|_| OAuthError::Step(502, "Quick client registration failed.".into()))?;

        self.client_id = first_value(&registered, &["clientId", "client_id"]);
        self.client_secret = first_value(&registered, &["clientSecret", "client_secret"]);
        if self.client_id.is_empty() {
            return Err(OAuthError::Step(
                502,
                "client registration returned no clientId".into(),
            ));
        }
        let scope_str = scopes.join(" ");
        let auth_base = format!("{}/authorize", oidc_endpoint(idc_region, cfg));
        self.authorize_url = append_query(
            &auth_base,
            &[
                ("response_type", "code"),
                ("client_id", &self.client_id),
                ("redirect_uri", &self.redirect_uri),
                ("scope", &scope_str),
                ("state", &self.state),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
            ],
        )
        .map_err(|_| {
            OAuthError::Step(
                502,
                "Quick did not provide a valid authorization URL.".into(),
            )
        })?;
        Ok(self.authorize_url.clone())
    }

    async fn exchange_code(
        &self,
        client: &Client,
        code: &str,
        cfg: &Settings,
    ) -> std::result::Result<TokenBundle, OAuthError> {
        let d = self
            .discovery
            .as_ref()
            .ok_or_else(|| OAuthError::Step(400, "missing discovery".into()))?;
        let ep = format!("{}/token", oidc_endpoint(&d.idc_region, cfg));
        let raw = post_json(
            client,
            &ep,
            &json!({
                "clientId": self.client_id,
                "clientSecret": self.client_secret,
                "grantType": "authorization_code",
                "code": code,
                "redirectUri": self.redirect_uri,
                "codeVerifier": self.verifier,
            }),
            None,
        )
        .await?;
        Ok(tokens_from(&raw))
    }

    pub(crate) fn validate_authorization_callback(
        &self,
        query: &HashMap<String, String>,
    ) -> std::result::Result<(), OAuthError> {
        if self.authorize_url.is_empty() || self.discovery.is_none() {
            return Err(OAuthError::Step(
                400,
                "Complete the Quick discovery step first.".into(),
            ));
        }
        if !same_secret(
            query.get("state").map(|s| s.as_str()).unwrap_or(""),
            &self.state,
        ) {
            return Err(OAuthError::Step(400, "OAuth state mismatch.".into()));
        }
        let has_code = query
            .get("code")
            .is_some_and(|code| !code.trim().is_empty());
        let has_error = query
            .get("error")
            .is_some_and(|error| !error.trim().is_empty());
        if has_code == has_error {
            return Err(OAuthError::Step(
                400,
                "The callback needs an authorization code or an error.".into(),
            ));
        }
        Ok(())
    }

    /// 校验 OAuth 回调参数、换取令牌并拉取用户资料，返回完整的 `AccountRecord`。
    pub async fn complete(
        &mut self,
        query: &HashMap<String, String>,
        cfg: &Settings,
    ) -> std::result::Result<AccountRecord, OAuthError> {
        self.validate_authorization_callback(query)?;
        if !discovery_value(query, &["error"]).is_empty() {
            return Err(OAuthError::Step(
                400,
                "Quick declined the sign-in. Start the sign-in again.".into(),
            ));
        }
        let code = &query["code"];
        let client = build_http_client(cfg);
        let tokens = self.exchange_code(&client, code, cfg).await.map_err(|_| {
            OAuthError::Step(
                502,
                "Quick token exchange failed. Start the sign-in again.".into(),
            )
        })?;

        let d = self.discovery.clone().unwrap();
        let info = fetch_user_info(&client, &self.stage, &d.tenant_url, &tokens, cfg)
            .await
            .map_err(|_| OAuthError::Step(502, "Quick could not verify this account.".into()))?;

        let token_endpoint = format!("{}/token", oidc_endpoint(&d.idc_region, cfg));
        let base = AccountRecord {
            stage: self.stage.clone(),
            region: d.idc_region.clone(),
            tenant_url: d.tenant_url,
            client_id: self.client_id.clone(),
            client_secret: self.client_secret.clone(),
            issuer_url: d.issuer_url,
            idc_region: d.idc_region,
            token_endpoint,
            redirect_uri: self.redirect_uri.clone(),
            ..AccountRecord::default()
        };
        session_fields(&base, &tokens, &info, cfg).map_err(|_| {
            OAuthError::Step(502, "Quick returned an incomplete account session.".into())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_does_not_use_the_previously_saved_identity() {
        let saved: AccountRecord = serde_json::from_value(json!({
            "accountId": "old@example.test",
            "email": "old@example.test",
            "displayName": "Old User",
            "actorArn": "arn:aws:quicksight:us-east-1:123456789012:user/default/old",
        }))
        .unwrap();
        let tokens = TokenBundle {
            access_token: "fixture-access".into(),
            ..TokenBundle::default()
        };
        let cfg = Settings::from_options(&serde_json::Map::new());
        let profile = UserInfo {
            user_name: "another-user".into(),
            ..UserInfo::default()
        };
        let verified = verified_profile_record(&saved, &tokens, &profile, &cfg).unwrap();
        assert_eq!(verified.account_id, "another-user");
        assert!(verified.email.is_empty() && verified.actor_arn.is_empty());
        assert!(verified_profile_record(&saved, &tokens, &UserInfo::default(), &cfg).is_err());
    }
}
