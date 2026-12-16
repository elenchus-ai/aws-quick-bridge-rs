//! Normalize portable Quick credentials and commit verified accounts through the pool.

use crate::config::{AccountRecord, Settings};
use crate::oauth::{
    OAuthError, TokenBundle, UserInfo, canonical_quick_tenant, fetch_user_info, import_http_client,
    is_aws_region, refresh_tokens, verified_profile_record,
};
use crate::pool::AccountPool;
use anyhow::{Context, Result, ensure};
use chrono::Utc;
use futures_util::{StreamExt, stream};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

pub(crate) const MAX_IMPORT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone)]
struct PendingCredential {
    label: String,
    record: AccountRecord,
    refresh_required: bool,
}

#[derive(Clone)]
pub(crate) struct ImportPreview {
    pub(crate) ready: usize,
    pub(crate) failed: Vec<(String, String)>,
    entries: Vec<PendingCredential>,
}

#[derive(Clone, Default)]
pub(crate) struct PreparedImport {
    records: Vec<AccountRecord>,
    skipped: usize,
    failed: Vec<(String, String)>,
}

pub(crate) struct ImportReport {
    pub(crate) added: usize,
    pub(crate) updated: usize,
    pub(crate) skipped: usize,
    pub(crate) failed: Vec<(String, String)>,
}

pub(crate) struct AccountImporter<'a> {
    pool: &'a AccountPool,
}

impl<'a> AccountImporter<'a> {
    pub(crate) fn new(pool: &'a AccountPool) -> Self {
        Self { pool }
    }

    pub(crate) fn preview_file(path: &Path) -> Result<ImportPreview> {
        let file = std::fs::File::open(path).context("无法打开账号文件")?;
        Self::preview_reader(file)
    }

    pub(crate) fn preview_reader(input: impl Read) -> Result<ImportPreview> {
        let mut raw = Vec::new();
        input
            .take((MAX_IMPORT_BYTES + 1) as u64)
            .read_to_end(&mut raw)
            .context("无法读取账号数据")?;
        ensure!(raw.len() <= MAX_IMPORT_BYTES, "账号数据超过 4 MiB");
        let text = std::str::from_utf8(&raw).context("账号数据需要使用 UTF-8")?;
        Self::preview(text)
    }

    pub(crate) fn preview(input: &str) -> Result<ImportPreview> {
        ensure!(input.len() <= MAX_IMPORT_BYTES, "账号数据超过 4 MiB");
        let input = input.trim().trim_start_matches('\u{feff}').trim();
        ensure!(!input.is_empty(), "账号数据为空");
        let mut preview = ImportPreview {
            ready: 0,
            failed: Vec::new(),
            entries: Vec::new(),
        };
        match serde_json::from_str::<Value>(input) {
            Ok(Value::Array(items)) => {
                for (index, item) in items.into_iter().enumerate() {
                    preview.push(format!("第 {} 条", index + 1), item);
                }
            }
            Ok(Value::Object(mut root)) if root.contains_key("accounts") => {
                match root.remove("accounts") {
                    Some(Value::Array(items)) => {
                        for (index, item) in items.into_iter().enumerate() {
                            preview.push(format!("第 {} 条", index + 1), item);
                        }
                    }
                    Some(Value::Object(accounts)) => {
                        // Magpie keys the sessions by account. Do not expose those keys in errors.
                        for (index, (_, item)) in accounts.into_iter().enumerate() {
                            preview.push(format!("第 {} 条", index + 1), item);
                        }
                    }
                    _ => anyhow::bail!("accounts 必须是账号数组或 Magpie 的账号对象"),
                }
            }
            Ok(value) => preview.push("第 1 条".into(), value),
            Err(_) => {
                let mut lines = input
                    .lines()
                    .enumerate()
                    .filter(|(_, line)| !line.trim().is_empty());
                let first = lines.next().context("账号数据为空")?;
                ensure!(
                    first.1.trim() != "{"
                        && !first.1.trim_start().starts_with('[')
                        && lines.clone().next().is_some()
                        && std::iter::once(first)
                            .chain(lines.clone())
                            .any(|(_, line)| {
                                serde_json::from_str::<Map<String, Value>>(line).is_ok()
                            }),
                    "账号数据不是有效的 JSON 或 JSONL"
                );
                for (index, line) in std::iter::once(first).chain(lines) {
                    let label = format!("第 {} 行", index + 1);
                    match serde_json::from_str(line) {
                        Ok(item) => preview.push(label, item),
                        Err(_) => preview.failed.push((label, "JSON 格式错误".into())),
                    }
                }
            }
        }
        preview.ready = preview.entries.len();
        Ok(preview)
    }

    pub(crate) async fn prepare(&self, preview: ImportPreview, overwrite: bool) -> PreparedImport {
        let mut prepared = PreparedImport {
            failed: preview.failed,
            ..PreparedImport::default()
        };
        let cfg = self.pool.settings();
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        for mut candidate in preview.entries {
            if let Err(reason) = bind_endpoints(&mut candidate.record, &cfg) {
                prepared.failed.push((candidate.label, reason.into()));
                continue;
            }
            if !seen.insert(credential_fingerprint(&candidate.record))
                || (!overwrite && self.pool.contains_import_credential(&candidate.record))
            {
                prepared.skipped += 1;
            } else {
                candidates.push(candidate);
            }
        }
        if candidates.is_empty() {
            return prepared;
        }
        if self.pool.check_import_storage().is_err() {
            prepared.failed.extend(
                candidates.into_iter().map(|candidate| {
                    (candidate.label, "账号文件无法读取，请修复后重新导入".into())
                }),
            );
            return prepared;
        }
        let Ok(client) = import_http_client(&cfg) else {
            prepared.failed.extend(
                candidates
                    .into_iter()
                    .map(|candidate| (candidate.label, "无法初始化 Quick 网络连接".into())),
            );
            return prepared;
        };
        let mut results = stream::iter(candidates.into_iter().map(|candidate| {
            let (client, cfg) = (&client, &cfg);
            async move {
                let verified = verify_candidate(&candidate, client, cfg).await;
                (candidate.label, verified)
            }
        }))
        .buffered(4);
        while let Some((label, result)) = results.next().await {
            match result {
                Ok(record) => prepared.records.push(record),
                Err(reason) => prepared.failed.push((label, reason.into())),
            }
        }
        prepared
    }

    pub(crate) fn commit(
        &self,
        prepared: &PreparedImport,
        overwrite: bool,
    ) -> Result<ImportReport> {
        let counts = self
            .pool
            .merge_imported_accounts(prepared.records.clone(), overwrite)
            .context("无法保存账号文件")?;
        Ok(ImportReport {
            added: counts.added,
            updated: counts.updated,
            skipped: counts.skipped + prepared.skipped,
            failed: prepared.failed.clone(),
        })
    }

    pub(crate) async fn import_verified(&self, record: AccountRecord) -> Result<ImportReport> {
        self.commit(
            &PreparedImport {
                records: vec![record],
                ..PreparedImport::default()
            },
            true,
        )
    }
}

impl ImportPreview {
    fn push(&mut self, label: String, value: Value) {
        match parse_credential(value) {
            Ok((record, refresh_required)) => self.entries.push(PendingCredential {
                label,
                record,
                refresh_required,
            }),
            Err(reason) => self.failed.push((label, reason.into())),
        }
    }
}

#[cfg(test)]
pub(crate) fn test_parse_credential(
    value: Value,
) -> std::result::Result<(AccountRecord, bool), &'static str> {
    parse_credential(value)
}

#[cfg(test)]
pub(crate) fn test_bind_endpoints(
    record: &mut AccountRecord,
    cfg: &Settings,
) -> std::result::Result<(), &'static str> {
    bind_endpoints(record, cfg)
}

fn parse_credential(value: Value) -> std::result::Result<(AccountRecord, bool), &'static str> {
    let Value::Object(mut fields) = value else {
        return Err("账号条目必须是 JSON 对象");
    };
    if fields.get("desktopCredential").is_some_and(nonempty_text)
        || fields.get("desktop_credential").is_some_and(nonempty_text)
    {
        return Err("本机 Quick Desktop 账号关联不能从文件迁移");
    }
    let magpie = fields.contains_key("tokens") || fields.contains_key("client");
    let tokens = fields.remove("tokens").unwrap_or_default();
    let registration = fields.remove("client").unwrap_or_default();
    if magpie && (!tokens.is_object() || !registration.is_object()) {
        return Err("Magpie 账号缺少 tokens 或 client 对象");
    }
    for (canonical, aliases, nested) in [
        ("access", &["accessToken", "access_token"][..], &tokens),
        ("refresh", &["refreshToken", "refresh_token"][..], &tokens),
        ("clientId", &["clientId", "client_id"][..], &registration),
        (
            "clientSecret",
            &["clientSecret", "client_secret"][..],
            &registration,
        ),
        ("idcRegion", &["idcRegion", "idc_region"][..], &registration),
        (
            "tokenEndpoint",
            &["tokenEndpoint", "token_endpoint"][..],
            &registration,
        ),
        ("tenantUrl", &["tenant_url"][..], &Value::Null),
    ] {
        let alias = aliases
            .iter()
            .find_map(|key| nested.get(*key).filter(|v| nonempty_text(v)));
        if let Some(value) = alias {
            fields.insert(canonical.into(), value.clone());
        } else if !fields.contains_key(canonical)
            && let Some(value) = aliases.iter().find_map(|key| fields.get(*key))
        {
            fields.insert(canonical.into(), value.clone());
        }
    }
    let has_native_credential = fields.contains_key("access") || fields.contains_key("refresh");
    if !has_native_credential {
        return Err("未找到 Quick 访问凭据或刷新凭据");
    }
    let supplied_region = ["idcRegion", "region"]
        .into_iter()
        .any(|key| fields.get(key).is_some_and(nonempty_text));
    let mut record: AccountRecord =
        serde_json::from_value(Value::Object(fields)).map_err(|_| "账号字段类型不正确")?;
    if record.auth_type != "oauth" {
        return Err("仅支持 Amazon Quick OAuth 账号");
    }
    for field in [
        &mut record.access,
        &mut record.refresh,
        &mut record.client_id,
        &mut record.client_secret,
        &mut record.region,
        &mut record.idc_region,
        &mut record.token_endpoint,
        &mut record.tenant_url,
    ] {
        *field = field.trim().to_owned();
    }
    if record.refresh == "none" {
        record.refresh.clear();
    }
    let grant = has_refresh_grant(&record);
    if (magpie || record.access.is_empty()) && (!grant || !supplied_region) {
        return Err("刷新导入需要 refresh_token、client_id、client_secret 和 region");
    }
    if !record.refresh.is_empty() && !grant {
        return Err("刷新凭据缺少 client_id 或 client_secret");
    }
    // Only Quick API responses supply trusted account identity, routing and ID tokens.
    record.account_id.clear();
    record.email.clear();
    record.actor_arn.clear();
    record.display_name.clear();
    record.account_name.clear();
    record.aws_account_id.clear();
    record.ws_host.clear();
    record.id_token.clear();
    record.issuer_url.clear();
    record.redirect_uri.clear();
    record.desktop_credential.clear();
    Ok((record, magpie))
}

fn nonempty_text(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.trim().is_empty())
}

fn has_refresh_grant(record: &AccountRecord) -> bool {
    !record.refresh.is_empty()
        && record.refresh != "none"
        && !record.client_id.is_empty()
        && !record.client_secret.is_empty()
}

fn bind_endpoints(
    record: &mut AccountRecord,
    cfg: &Settings,
) -> std::result::Result<(), &'static str> {
    if !matches!(record.stage.as_str(), "prod" | "beta" | "integ" | "dev") {
        return Err("Quick 环境无效");
    }
    if record.idc_region.is_empty() {
        record.idc_region.clone_from(&record.region);
    }
    if !is_aws_region(&record.idc_region) {
        return Err("AWS OIDC 区域无效");
    }
    let oidc_endpoint = format!("https://oidc.{}.amazonaws.com/token", record.idc_region);
    if !record.token_endpoint.is_empty()
        && record.token_endpoint != oidc_endpoint
        && (cfg.oidc_base.is_empty() || record.token_endpoint != format!("{}/token", cfg.oidc_base))
    {
        return Err("Token 地址与受信任的 AWS OIDC 区域不一致");
    }
    record.token_endpoint = if cfg.oidc_base.is_empty() {
        oidc_endpoint
    } else {
        format!("{}/token", cfg.oidc_base)
    };
    if !record.tenant_url.is_empty() {
        record.tenant_url = if !cfg.data_plane_url.is_empty()
            && record.tenant_url.trim_end_matches('/') == cfg.data_plane_url
        {
            cfg.data_plane_url.clone()
        } else {
            canonical_quick_tenant(&record.tenant_url).ok_or("Quick 租户地址无效")?
        };
    }
    Ok(())
}

fn credential_fingerprint(record: &AccountRecord) -> [u8; 32] {
    let mut hash = Sha256::new();
    let fields = if has_refresh_grant(record) {
        [
            record.refresh.as_str(),
            record.client_id.as_str(),
            record.token_endpoint.as_str(),
        ]
    } else {
        [record.access.as_str(), "", record.tenant_url.as_str()]
    };
    for field in fields {
        hash.update(field.len().to_le_bytes());
        hash.update(field);
    }
    hash.finalize().into()
}

async fn verify_candidate(
    candidate: &PendingCredential,
    client: &reqwest::Client,
    cfg: &Settings,
) -> std::result::Result<AccountRecord, &'static str> {
    let record = &candidate.record;
    let has_access = !record.access.is_empty()
        && (record.expires == 0 || record.expires > Utc::now().timestamp_millis());
    if !candidate.refresh_required && has_access {
        let tokens = TokenBundle {
            access_token: record.access.clone(),
            ..TokenBundle::default()
        };
        match verify_profile(client, record, &tokens, cfg).await {
            Ok(info) => {
                let mut verified = verified_profile_record(record, &tokens, &info, cfg)
                    .map_err(|_| "无法确认 Quick 账号身份")?;
                if verified.expires == 0 {
                    verified.expires = record.expires;
                }
                return Ok(verified);
            }
            Err(error) if !authentication_refused(&error) || !has_refresh_grant(record) => {
                return Err(import_error(&error));
            }
            Err(_) => {}
        }
    }
    if !has_refresh_grant(record) {
        return Err("访问凭据已过期，请重新登录或提供刷新凭据");
    }
    let tokens = refresh_tokens(client, record, cfg)
        .await
        .map_err(|error| import_error(&error))?;
    let info = verify_profile(client, record, &tokens, cfg)
        .await
        .map_err(|error| import_error(&error))?;
    verified_profile_record(record, &tokens, &info, cfg).map_err(|_| "无法确认 Quick 账号身份")
}

async fn verify_profile(
    client: &reqwest::Client,
    record: &AccountRecord,
    tokens: &TokenBundle,
    cfg: &Settings,
) -> std::result::Result<UserInfo, OAuthError> {
    let load = || fetch_user_info(client, &record.stage, &record.tenant_url, tokens, cfg);
    match load().await {
        Err(
            OAuthError::Http {
                status: 429 | 500..=599,
                ..
            }
            | OAuthError::Other(_),
        ) => {
            // Retry only the profile request. The old refresh grant may already have rotated.
            tokio::time::sleep(Duration::from_millis(300)).await;
            load().await
        }
        result => result,
    }
}

fn authentication_refused(error: &OAuthError) -> bool {
    error.is_expired()
        || matches!(
            error,
            OAuthError::Http {
                status: 401 | 403,
                ..
            }
        )
}

fn import_error(error: &OAuthError) -> &'static str {
    if authentication_refused(error) {
        "Quick 拒绝了凭据，请重新登录或导出有效会话"
    } else if matches!(error, OAuthError::Http { status: 429, .. }) {
        "Quick 请求受限，请稍后重试"
    } else {
        "无法验证 Quick 会话，请检查网络或账号配置"
    }
}
