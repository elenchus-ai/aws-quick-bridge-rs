//! References to Windows Quick Desktop sessions. The desktop app owns token renewal.

#[cfg(windows)]
mod windows;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use url::Url;

const TARGET_PREFIX: &str = "quickwork-";
const MAX_CHUNKS: usize = 64;

#[derive(Deserialize)]
struct ChunkManifest {
    #[serde(rename = "__chunks__")]
    count: usize,
    #[serde(rename = "__sha__")]
    checksum: String,
}

#[derive(Deserialize)]
struct DesktopSession {
    access_token: String,
    access_token_expiry: i64,
    tenant_url: String,
}

fn is_session_target(target: &str) -> bool {
    target
        .strip_prefix(TARGET_PREFIX)
        .is_some_and(|profile| !profile.is_empty() && !profile.contains('\0'))
        && !target.contains("_chunk_")
}

fn read_session(
    target: &str,
    mut read: impl FnMut(&str) -> Result<Vec<u16>>,
) -> Result<DesktopSession> {
    ensure!(is_session_target(target), "无效的 Quick Desktop 凭据项");
    let raw = String::from_utf16(&read(target)?)?;
    let raw = raw.trim_start_matches('\u{feff}').trim_end_matches('\0');
    if !raw.contains("\"__chunks__\"") {
        return serde_json::from_str(raw).context("无法读取 Quick Desktop 会话格式");
    }

    let manifest: ChunkManifest =
        serde_json::from_str(raw).context("无法读取 Quick Desktop 凭据分片清单")?;
    ensure!(
        (1..=MAX_CHUNKS).contains(&manifest.count),
        "无效的 Quick Desktop 凭据分片数量"
    );
    let mut units = Vec::new();
    for index in 0..manifest.count {
        let part = read(&format!("{target}_chunk_{index}"))?;
        units.extend(part);
    }
    let json = String::from_utf16(&units)?;
    ensure!(
        manifest
            .checksum
            .eq_ignore_ascii_case(&hex::encode(Sha256::digest(json.as_bytes()))),
        "Quick Desktop 凭据正在更新或数据不完整"
    );
    serde_json::from_str(&json).context("无法读取 Quick Desktop 会话格式")
}

impl DesktopSession {
    fn tenant(&self) -> Result<(String, String, String)> {
        let url = Url::parse(self.tenant_url.trim()).context("无效的 Quick Desktop 租户地址")?;
        let host = url.host_str().unwrap_or_default();
        let region = host
            .strip_suffix(".plato.ai.aws.dev")
            .and_then(|rest| rest.split_once(".dp.appintegrations."))
            .and_then(|(_, suffix)| suffix.split_once('.'))
            .filter(|(region, stage)| {
                !region.is_empty()
                    && region.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                    })
                    && matches!(*stage, "prod" | "beta" | "integ" | "dev")
            });
        ensure!(
            url.scheme() == "https"
                && url.port().is_none()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
                && region.is_some(),
            "不支持的 Quick Desktop 租户地址"
        );
        let (region, stage) = region.context("无效的 Quick Desktop 租户地址")?;
        Ok((
            url.origin().ascii_serialization(),
            region.into(),
            stage.into(),
        ))
    }

    fn expires_ms(&self) -> Result<i64> {
        ensure!(
            !self.access_token.trim().is_empty() && self.access_token_expiry > 0,
            "Quick Desktop 会话中缺少有效的访问凭据"
        );
        self.access_token_expiry
            .checked_mul(1000)
            .context("无效的 Quick Desktop 会话到期时间")
    }
}

#[cfg(windows)]
use crate::config::{AccountRecord, Settings};
#[cfg(windows)]
use crate::oauth::{TokenBundle, build_http_client, fetch_user_info, session_fields};
#[cfg(windows)]
use chrono::Utc;

#[cfg(windows)]
async fn verify_session(
    mut base: AccountRecord,
    session: DesktopSession,
    cfg: &Settings,
) -> Result<AccountRecord> {
    let expires = session.expires_ms()?;
    ensure!(
        expires > Utc::now().timestamp_millis(),
        "本机 Quick 会话已到期，请打开 Quick Desktop 更新登录状态后再试"
    );
    let (tenant, region, stage) = session.tenant()?;
    ensure!(
        base.tenant_url.is_empty() || base.tenant_url == tenant,
        "本机 Quick 会话的租户已变更，请重新导入账号"
    );
    base.tenant_url = tenant;
    base.region = region;
    base.stage = stage;
    let tokens = TokenBundle {
        access_token: session.access_token,
        refresh_token: String::new(),
        id_token: String::new(),
        expires_in: 0,
    };
    let client = build_http_client(cfg);
    let info = fetch_user_info(&client, &base.stage, &base.tenant_url, &tokens, cfg)
        .await
        .map_err(|_| {
            anyhow::anyhow!("无法验证本机 Quick 会话，请在 Quick Desktop 确认登录后再试")
        })?;
    ensure!(
        !info.email.is_empty() || !info.user_name.is_empty() || !info.user_arn.is_empty(),
        "Quick 未返回可识别的账号身份"
    );
    // Re-derive the identity from the current token before accepting a rotation.
    let previous_key = (!base.account_id.is_empty()).then(|| base.key());
    base.account_id.clear();
    base.email.clear();
    base.display_name.clear();
    base.actor_arn.clear();
    let mut verified = session_fields(&base, &tokens, &info, cfg)?;
    if info.email.is_empty() && info.user_name.is_empty() {
        verified.account_id.clone_from(&info.user_arn);
    }
    ensure!(
        previous_key.is_none_or(|key| key == verified.key()),
        "本机 Quick 会话的账号已变更，请重新导入账号"
    );
    verified.expires = expires;
    Ok(verified)
}

#[cfg(windows)]
pub(crate) async fn refresh_session(
    record: AccountRecord,
    cfg: &Settings,
) -> Result<AccountRecord> {
    let target = record.desktop_credential.clone();
    let session =
        tokio::task::spawn_blocking(move || windows::read_local_session(&target)).await??;
    verify_session(record, session, cfg).await
}

#[cfg(all(windows, feature = "gui"))]
pub(crate) async fn import_accounts(cfg: &Settings) -> Result<Vec<AccountRecord>> {
    let sessions = tokio::task::spawn_blocking(windows::list_local_sessions).await??;
    if sessions.is_empty() {
        return Ok(Vec::new());
    }
    let mut accounts = Vec::new();
    let mut last_error = None;
    for session in sessions {
        let (target, session) = match session {
            Ok(value) => value,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        let base = AccountRecord {
            auth_type: "oauth".into(),
            access: String::new(),
            refresh: String::new(),
            expires: 0,
            id_token: String::new(),
            account_id: String::new(),
            email: String::new(),
            display_name: String::new(),
            account_name: String::new(),
            actor_arn: String::new(),
            aws_account_id: String::new(),
            stage: String::new(),
            region: String::new(),
            tenant_url: String::new(),
            ws_host: String::new(),
            client_id: String::new(),
            client_secret: String::new(),
            issuer_url: String::new(),
            idc_region: String::new(),
            token_endpoint: String::new(),
            redirect_uri: String::new(),
            device_id: String::new(),
            desktop_credential: target,
            enabled: true,
        };
        match verify_session(base, session, cfg).await {
            Ok(account) => accounts.push(account),
            Err(error) => last_error = Some(error),
        }
    }
    if accounts.is_empty()
        && let Some(error) = last_error
    {
        return Err(error);
    }
    Ok(accounts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn document() -> String {
        json!({
            "access_token": "fixture",
            "access_token_expiry": 2_000_000_000_i64,
            "tenant_url": "https://cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev/",
            "display_name": "名字𠮷",
        })
        .to_string()
    }

    #[test]
    fn imports_plain_and_chunked_utf16_credentials() {
        let target = "quickwork-social-profile";
        let json = document();
        let units: Vec<_> = json.encode_utf16().collect();
        let plain = read_session(target, |_| Ok(units.clone())).unwrap();
        assert_eq!(plain.expires_ms().unwrap(), 2_000_000_000_000);
        let (tenant, region, stage) = plain.tenant().unwrap();
        assert!(tenant.ends_with(".aws.dev"));
        assert_eq!(region, "us-east-1");
        assert_eq!(stage, "prod");

        let split = units
            .iter()
            .position(|u| (0xd800..=0xdbff).contains(u))
            .unwrap()
            + 1;
        let manifest = json!({
            "__chunks__": 2,
            "__sha__": hex::encode(Sha256::digest(json.as_bytes())),
        })
        .to_string();
        let chunked = read_session(target, |name| {
            Ok(match name {
                "quickwork-social-profile" => manifest.encode_utf16().collect(),
                "quickwork-social-profile_chunk_0" => units[..split].to_vec(),
                "quickwork-social-profile_chunk_1" => units[split..].to_vec(),
                _ => panic!("unexpected credential name"),
            })
        })
        .unwrap();
        assert_eq!(chunked.access_token, plain.access_token);
    }

    #[test]
    fn rejects_other_credentials_incomplete_chunks_and_untrusted_tenants() {
        for target in [
            "other-app",
            "session@quickwork-social-id",
            "quickwork-id_chunk_0",
        ] {
            assert!(read_session(target, |_| panic!("must not read this target")).is_err());
        }
        let manifest = json!({ "__chunks__": 1, "__sha__": "wrong" }).to_string();
        assert!(
            read_session("quickwork-id", |name| {
                Ok(if name == "quickwork-id" {
                    manifest.encode_utf16().collect()
                } else {
                    document().encode_utf16().collect()
                })
            })
            .is_err()
        );
        assert!(
            read_session("quickwork-id", |name| {
                ensure!(name == "quickwork-id", "missing fragment");
                Ok(manifest.encode_utf16().collect())
            })
            .is_err()
        );
        let mut session: DesktopSession = serde_json::from_str(&document()).unwrap();
        session.tenant_url =
            "https://cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev.example.com".into();
        assert!(session.tenant().is_err());
    }
}
