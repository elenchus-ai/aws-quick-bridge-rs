//! 自主实现的类 Magpie 多账号池、令牌续期、故障切换与实时监控遥测。
//!
//! 在纯 Rust 进程内替代原 Magpie 宿主能力：
//! - 多账号存储、启用/禁用与主账号切换
//! - 按账号去重并发锁定的令牌自动续期与持久化
//! - 会话亲和性路由（将同一会话固定到同一账号以便复用服务端线程）
//! - 并发数跟踪以及 401（过期）/ 429（冷却）自动故障切换
//! - 面向 GPUI 桌面端的请求日志环形缓冲区与实时变更广播

mod request_stats;
mod usage_stats;

use crate::config::{
    AccountMerge, AccountRecord, AccountsFile, BridgeConfig, LockedAccountFiles, REFRESH_LEAD_MS,
    Settings, home_dir, load_accounts_from, load_config, save_config,
};
use crate::oauth::{OAuthError, refresh_account};
use crate::qbs::{self, UsageReport};
use crate::threads::{ThreadStore, digest};
use crate::upstream::ContextUsage;
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use parking_lot::{Mutex, RwLock};
#[cfg(feature = "gui")]
pub(crate) use request_stats::RequestProtocol;
pub(crate) use request_stats::RequestSample;
use request_stats::{RequestStatsStore, StatsUpdate};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::broadcast;
use usage_stats::UsageStore;
#[cfg(feature = "gui")]
pub(crate) use usage_stats::{
    ContextSample, USAGE_RETENTION_DAYS, UsageBucket, UsageHistory, UsageTotals,
};

const MAX_LOG_ENTRIES: usize = 300;
const DEFAULT_COOLDOWN_SECS: u64 = 120;
const MAX_SESSION_BINDINGS: usize = 1_000;
const SESSION_BINDING_TTL: Duration = Duration::from_secs(6 * 3600);
pub(crate) const PREFERRED_SLOT_WAIT: Duration = Duration::from_millis(500);
pub(crate) const BUSY_SLOT_WAIT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountHealth {
    Healthy,
    CoolingDown { until_epoch_ms: i64, reason: String },
    Expired { reason: String },
    Disabled,
}

#[derive(Debug, Clone)]
pub struct AccountRuntime {
    pub record: AccountRecord,
    pub health: AccountHealth,
    pub total_requests: u64,
    last_used_at: Option<Instant>,
    pub last_resolved_model: Option<String>,
    pub quota: Option<UsageReport>,
    pub quota_error: Option<String>,
    pub quota_updated_at: Option<DateTime<Utc>>,
}

impl AccountRuntime {
    fn new(record: AccountRecord) -> Self {
        let health = if record.enabled {
            AccountHealth::Healthy
        } else {
            AccountHealth::Disabled
        };
        Self {
            record,
            health,
            total_requests: 0,
            last_used_at: None,
            last_resolved_model: None,
            quota: None,
            quota_error: None,
            quota_updated_at: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RequestLogEntry {
    pub timestamp: DateTime<Utc>,
    pub level: LogLevel,
    pub api: String,
    pub requested_model: String,
    pub resolved_model: String,
    pub account: String,
    pub status: u16,
    pub latency_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub context: Option<ContextUsage>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct AccountSnapshot {
    pub key: String,
    pub label: String,
    pub region: String,
    pub tenant_url: String,
    pub enabled: bool,
    pub is_primary: bool,
    pub health: AccountHealth,
    pub active_requests: usize,
    pub total_requests: u64,
    pub expires_ms: i64,
    pub last_resolved_model: Option<String>,
    pub quota: Option<UsageReport>,
    pub quota_error: Option<String>,
    pub quota_updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct PoolSnapshot {
    pub config: BridgeConfig,
    pub accounts: Vec<AccountSnapshot>,
    pub logs: Vec<RequestLogEntry>,
    pub total_requests: u64,
    pub active_requests: usize,
    pub last_used_account_key: Option<String>,
    pub last_resolved_model: Option<String>,
}

struct AccountsState {
    records: Vec<AccountRuntime>,
    // Keep slots owned by their requests across credential refreshes and account reloads.
    in_flight: HashMap<String, usize>,
    rr_cursor: usize,
}

struct LogRing {
    next_seq: u64,
    entries: VecDeque<(u64, RequestLogEntry)>,
}

impl LogRing {
    fn new() -> Self {
        Self {
            next_seq: 0,
            entries: VecDeque::with_capacity(MAX_LOG_ENTRIES),
        }
    }

    fn push(&mut self, entry: RequestLogEntry) {
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.entries.len() >= MAX_LOG_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back((self.next_seq, entry));
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn since(&self, after_seq: u64) -> (u64, Vec<RequestLogEntry>) {
        let entries = self
            .entries
            .iter()
            .filter(|(seq, _)| *seq > after_seq)
            .map(|(_, entry)| entry.clone())
            .collect();
        (self.next_seq, entries)
    }
}

pub struct AccountPool {
    config: RwLock<BridgeConfig>,
    settings: RwLock<Arc<Settings>>,
    primary_key: RwLock<String>,
    account_dir: PathBuf,
    account_file: Mutex<()>,
    accounts: RwLock<AccountsState>,
    session_affinity: Mutex<HashMap<String, (String, Instant)>>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub threads: Arc<Mutex<ThreadStore>>,
    logs: Mutex<LogRing>,
    request_stats: Arc<RequestStatsStore>,
    usage_stats: Arc<UsageStore>,
    last_resolved_model: RwLock<Option<String>>,
    changes_tx: broadcast::Sender<()>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ImportCounts {
    pub(crate) added: usize,
    pub(crate) updated: usize,
    pub(crate) skipped: usize,
}

#[derive(Debug)]
pub(crate) enum NoAvailableAccount {
    Busy,
    Unavailable,
}

enum AccountSelectionError {
    PreferredBusy,
    NoAccount(NoAvailableAccount),
}

impl From<AccountSelectionError> for NoAvailableAccount {
    fn from(error: AccountSelectionError) -> Self {
        match error {
            AccountSelectionError::PreferredBusy => Self::Busy,
            AccountSelectionError::NoAccount(reason) => reason,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AccountSelection {
    Lookup,
    Reserve,
    WaitForPreferred,
}

pub(crate) struct ActiveRequest {
    pool: Arc<AccountPool>,
    account_key: Option<String>,
    started: bool,
}

impl ActiveRequest {
    pub(crate) fn start(&mut self) {
        if let Some(key) = self.account_key.as_deref()
            && !self.started
        {
            self.pool.record_request_start(key);
            self.started = true;
        }
    }

    pub(crate) fn finish(mut self, resolved_model: &str) {
        self.complete(Some(resolved_model));
    }

    fn complete(&mut self, resolved_model: Option<&str>) {
        if let Some(key) = self.account_key.take() {
            self.pool.release_request(key, self.started, resolved_model);
        }
    }
}

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        self.complete(None);
    }
}

impl AccountPool {
    pub fn load() -> Result<Arc<Self>> {
        let cfg = load_config()?;
        let data_dir = home_dir();
        let accs = load_accounts_from(&data_dir);
        Ok(Arc::new(Self::new(cfg, accs, &data_dir)))
    }

    #[cfg(test)]
    pub(crate) fn test_new(cfg: BridgeConfig, accs: AccountsFile, data_dir: &Path) -> Arc<Self> {
        Arc::new(Self::new(cfg, accs, data_dir))
    }

    #[cfg(test)]
    pub(crate) fn test_same_refresh_identity(
        current: &AccountRecord,
        refreshed: &AccountRecord,
    ) -> bool {
        Self::same_refresh_identity(current, refreshed)
    }

    #[cfg(test)]
    pub(crate) fn test_has_fresh_access(account: &AccountRecord) -> bool {
        Self::has_fresh_access(account)
    }

    #[cfg(test)]
    pub(crate) fn test_apply_accounts_file(&self, file: AccountsFile) {
        self.apply_accounts_file(file);
    }

    fn new(cfg: BridgeConfig, accs: AccountsFile, data_dir: &Path) -> Self {
        let (changes_tx, _) = broadcast::channel(64);
        let runtimes = accs.accounts.into_iter().map(AccountRuntime::new).collect();
        let settings = Arc::new(Settings::from_options(&cfg.options));
        Self {
            config: RwLock::new(cfg),
            settings: RwLock::new(settings),
            primary_key: RwLock::new(accs.primary_key),
            account_dir: data_dir.to_owned(),
            account_file: Mutex::new(()),
            accounts: RwLock::new(AccountsState {
                records: runtimes,
                in_flight: HashMap::new(),
                rr_cursor: 0,
            }),
            session_affinity: Mutex::new(HashMap::new()),
            refresh_locks: Mutex::new(HashMap::new()),
            threads: Arc::new(Mutex::new(ThreadStore::load(
                data_dir.join("threads-v1.json"),
            ))),
            logs: Mutex::new(LogRing::new()),
            request_stats: Arc::new(RequestStatsStore::load(data_dir.join("request-stats.bin"))),
            usage_stats: Arc::new(UsageStore::load(data_dir.join("usage-history-v1.json.gz"))),
            last_resolved_model: RwLock::new(None),
            changes_tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.changes_tx.subscribe()
    }

    fn notify(&self) {
        let _ = self.changes_tx.send(());
    }

    pub fn config(&self) -> BridgeConfig {
        self.config.read().clone()
    }

    pub(crate) fn verify_api_key(&self, given: &str) -> bool {
        if given.is_empty() {
            return false;
        }
        let cfg = self.config.read();
        let expected = cfg.api_key.as_bytes();
        given.len() == expected.len() && bool::from(given.as_bytes().ct_eq(expected))
    }

    pub fn settings(&self) -> Settings {
        (**self.settings.read()).clone()
    }

    pub(crate) fn settings_arc(&self) -> Arc<Settings> {
        self.settings.read().clone()
    }

    pub(crate) fn enabled_account_count(&self) -> usize {
        self.accounts
            .read()
            .records
            .iter()
            .filter(|account| account.record.enabled)
            .count()
    }

    pub(crate) fn claude_desktop_1m_modes(&self) -> HashSet<&'static str> {
        let accounts = self
            .accounts
            .read()
            .records
            .iter()
            .filter(|account| account.record.enabled)
            .map(|account| account.record.key())
            .collect();
        self.usage_stats.snapshot().confirmed_1m_modes(&accounts)
    }

    pub fn update_config(&self, cfg: BridgeConfig) -> Result<()> {
        save_config(&cfg)?;
        self.apply_config(cfg);
        self.notify();
        Ok(())
    }

    fn apply_config(&self, cfg: BridgeConfig) {
        let settings = Arc::new(Settings::from_options(&cfg.options));
        let mut current = self.config.write();
        *current = cfg;
        *self.settings.write() = settings;
    }

    pub fn reload_from_disk(&self) {
        if let Ok(cfg) = load_config() {
            self.apply_config(cfg);
        }
        self.reload_accounts_from_disk();
    }

    pub(crate) fn reload_accounts_from_disk(&self) {
        let _guard = self.account_file.lock();
        let disk = load_accounts_from(&self.account_dir);
        self.merge_accounts_file(disk, |prev, rec| {
            rec.expires > prev.expires || rec.access != prev.access || rec.enabled != prev.enabled
        });
    }

    pub fn add_or_update_account(&self, record: AccountRecord) -> Result<()> {
        self.merge_imported_accounts(vec![record], true)?;
        Ok(())
    }

    pub(crate) fn merge_imported_accounts(
        &self,
        records: Vec<AccountRecord>,
        overwrite: bool,
    ) -> Result<ImportCounts> {
        let mut counts = ImportCounts::default();
        if records.is_empty() {
            return Ok(counts);
        }
        let _guard = self.account_file.lock();
        let store = LockedAccountFiles::acquire(&self.account_dir)?;
        let mut file = store.load()?;
        let mut seen = HashSet::with_capacity(records.len());
        for record in records {
            // The first successfully prepared record wins within a batch.
            if !seen.insert(record.key()) {
                counts.skipped += 1;
                continue;
            }
            match file.merge_account(record, overwrite) {
                AccountMerge::Added => counts.added += 1,
                AccountMerge::Updated => counts.updated += 1,
                AccountMerge::Skipped => counts.skipped += 1,
            }
        }
        if counts.added + counts.updated > 0 {
            store.save(&file)?;
            self.apply_accounts_file(file);
        }
        Ok(counts)
    }

    pub(crate) fn contains_import_credential(&self, record: &AccountRecord) -> bool {
        self.accounts.read().records.iter().any(|account| {
            let stored = &account.record;
            let same_tenant = record.tenant_url.is_empty()
                || record.tenant_url.trim_end_matches('/')
                    == stored.tenant_url.trim_end_matches('/');
            same_tenant
                && ((!record.access.is_empty() && record.access == stored.access)
                    || (!record.refresh.is_empty()
                        && !record.client_id.is_empty()
                        && record.refresh == stored.refresh
                        && record.client_id == stored.client_id))
        })
    }

    pub(crate) fn check_import_storage(&self) -> Result<()> {
        let _guard = self.account_file.lock();
        LockedAccountFiles::acquire(&self.account_dir)?.load()?;
        Ok(())
    }

    #[cfg(all(windows, feature = "gui"))]
    pub(crate) fn import_desktop_accounts(
        &self,
        mut records: Vec<AccountRecord>,
    ) -> Result<Vec<String>> {
        let _guard = self.account_file.lock();
        let store = LockedAccountFiles::acquire(&self.account_dir)?;
        let mut file = store.load()?;
        let mut imported = Vec::new();
        let mut seen = HashSet::new();
        let expired_accounts: HashSet<_> = self
            .accounts
            .read()
            .records
            .iter()
            .filter(|account| matches!(account.health, AccountHealth::Expired { .. }))
            .map(|account| account.record.key())
            .collect();
        records.sort_by_key(|record| std::cmp::Reverse(record.expires));
        for mut record in records {
            let key = record.key();
            if !seen.insert(key.clone()) {
                continue;
            }
            if let Some(existing) = file
                .accounts
                .iter_mut()
                .find(|account| account.key() == key)
            {
                if existing.desktop_credential.is_empty() && !expired_accounts.contains(&key) {
                    continue;
                }
                record.enabled = existing.enabled;
                record.device_id.clone_from(&existing.device_id);
                *existing = record;
            } else {
                file.accounts.push(record);
            }
            if file.primary_key.is_empty() {
                file.primary_key = key.clone();
            }
            imported.push(key);
        }
        if !imported.is_empty() {
            store.save(&file)?;
            self.apply_accounts_file(file);
        }
        Ok(imported)
    }

    pub fn delete_account(&self, key: &str) -> Result<()> {
        let _guard = self.account_file.lock();
        let store = LockedAccountFiles::acquire(&self.account_dir)?;
        let file = store.remove_account(key)?;
        self.apply_accounts_file(file);
        Ok(())
    }

    pub fn set_primary(&self, key: &str) -> Result<()> {
        let _guard = self.account_file.lock();
        let store = LockedAccountFiles::acquire(&self.account_dir)?;
        let mut file = store.load()?;
        if file.accounts.iter().any(|a| a.key() == key) {
            file.primary_key = key.to_string();
            store.save(&file)?;
            *self.primary_key.write() = key.to_string();
            self.notify();
        }
        Ok(())
    }

    pub fn set_enabled(&self, key: &str, enabled: bool) -> Result<()> {
        let _guard = self.account_file.lock();
        let store = LockedAccountFiles::acquire(&self.account_dir)?;
        let mut file = store.load()?;
        for a in &mut file.accounts {
            if a.key() == key {
                a.enabled = enabled;
            }
        }
        store.save(&file)?;
        {
            let mut accs = self.accounts.write();
            if let Some(rt) = accs.records.iter_mut().find(|a| a.record.key() == key) {
                rt.record.enabled = enabled;
                rt.health = if enabled {
                    AccountHealth::Healthy
                } else {
                    AccountHealth::Disabled
                };
            }
        }
        self.notify();
        Ok(())
    }

    fn keep_desktop_access(record: &mut AccountRecord, cached: &AccountRecord) {
        if !record.desktop_credential.is_empty()
            && record.desktop_credential == cached.desktop_credential
            && cached.expires > record.expires
        {
            record.access.clone_from(&cached.access);
            record.expires = cached.expires;
        }
    }

    fn apply_accounts_file(&self, file: AccountsFile) {
        self.merge_accounts_file(file, |prev, rec| !Self::same_credentials(prev, rec));
    }

    fn merge_accounts_file(
        &self,
        file: AccountsFile,
        reset_health: impl Fn(&AccountRecord, &AccountRecord) -> bool,
    ) {
        let accs = &mut self.accounts.write().records;
        let mut old: HashMap<String, AccountRuntime> =
            accs.drain(..).map(|a| (a.record.key(), a)).collect();
        for mut rec in file.accounts {
            let key = rec.key();
            if let Some(mut prev) = old.remove(&key) {
                Self::keep_desktop_access(&mut rec, &prev.record);
                let should_reset = reset_health(&prev.record, &rec);
                prev.record = rec;
                if !prev.record.enabled {
                    prev.health = AccountHealth::Disabled;
                } else if should_reset {
                    prev.health = AccountHealth::Healthy;
                }
                accs.push(prev);
            } else {
                accs.push(AccountRuntime::new(rec));
            }
        }
        *self.primary_key.write() = file.primary_key;
        self.notify();
    }

    pub fn push_log(&self, entry: RequestLogEntry) {
        let sample = RequestSample::from_log(&entry);
        self.append_log(entry, sample);
    }

    pub(crate) fn push_gateway_log(&self, account_key: &str, mode: &str, entry: RequestLogEntry) {
        let sample = RequestSample::from_log(&entry);
        if let Some(sample) = sample {
            self.usage_stats.record(account_key, mode, sample, &entry);
            self.usage_stats.schedule_save();
        }
        self.append_log(entry, sample);
    }

    fn append_log(&self, entry: RequestLogEntry, sample: Option<RequestSample>) {
        if !entry.resolved_model.is_empty() {
            *self.last_resolved_model.write() = Some(entry.resolved_model.clone());
        }
        let mut logs = self.logs.lock();
        logs.push(entry);
        if let Some(sample) = sample {
            self.request_stats.record(StatsUpdate::Completed(sample));
        }
        drop(logs);
        if sample.is_some() {
            self.request_stats.schedule_save();
        }
        self.notify();
    }

    pub fn log_info(&self, message: impl Into<String>) {
        self.push_log(RequestLogEntry {
            timestamp: Utc::now(),
            level: LogLevel::Info,
            api: "system".to_string(),
            requested_model: String::new(),
            resolved_model: String::new(),
            account: String::new(),
            status: 0,
            latency_ms: 0,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            context: None,
            message: message.into(),
        });
    }

    pub(crate) fn logs_since(&self, after_seq: u64) -> (u64, Vec<RequestLogEntry>) {
        self.logs.lock().since(after_seq)
    }

    pub fn clear_logs(&self) {
        {
            let mut logs = self.logs.lock();
            logs.clear();
            self.request_stats.record(StatsUpdate::Cleared(Utc::now()));
        }
        self.request_stats.schedule_save();
        self.notify();
    }

    #[cfg(feature = "gui")]
    pub(crate) fn request_samples(&self) -> Arc<Vec<RequestSample>> {
        self.request_stats.samples()
    }

    pub(crate) fn flush_request_stats(&self) {
        self.request_stats.save();
        self.usage_stats.save();
    }

    #[cfg(all(feature = "gui", any(target_os = "macos", target_os = "windows")))]
    pub(crate) fn requests_idle(&self) -> bool {
        self.accounts.read().in_flight.is_empty()
    }

    #[cfg(all(feature = "gui", any(target_os = "macos", target_os = "windows")))]
    pub(crate) async fn wait_for_request_idle(&self) {
        let mut events = self.subscribe();
        while !self.requests_idle() {
            let _ = events.recv().await;
        }
    }

    #[cfg(feature = "gui")]
    pub(crate) fn usage_history(&self) -> Arc<UsageHistory> {
        self.usage_stats.snapshot()
    }

    /// 查找可处理元数据等短操作的账号，对话使用 reserve_conversation 占用名额。
    pub fn pick_account(
        &self,
        conversation: &str,
        exclude: &HashSet<String>,
    ) -> Option<AccountRecord> {
        self.select_account(conversation, exclude, None, AccountSelection::Lookup)
            .ok()
    }

    pub(crate) fn reserve_request(
        self: &Arc<Self>,
        conversation: &str,
        exclude: &HashSet<String>,
        thread_account: Option<&str>,
    ) -> Result<(AccountRecord, ActiveRequest), NoAvailableAccount> {
        self.try_reserve_request(
            conversation,
            exclude,
            thread_account,
            AccountSelection::Reserve,
        )
        .map_err(NoAvailableAccount::from)
    }

    pub(crate) async fn reserve_conversation(
        self: &Arc<Self>,
        conversation: &str,
        exclude: &HashSet<String>,
        thread_account: Option<&str>,
        preferred_deadline: tokio::time::Instant,
        busy_deadline: tokio::time::Instant,
    ) -> Result<(AccountRecord, ActiveRequest), NoAvailableAccount> {
        // Subscribe before checking capacity so a simultaneous release cannot be missed.
        let mut changes = self.subscribe();
        loop {
            let now = tokio::time::Instant::now();
            let selection = if (thread_account.is_some() || !conversation.is_empty())
                && now < preferred_deadline
            {
                AccountSelection::WaitForPreferred
            } else {
                AccountSelection::Reserve
            };
            let deadline =
                match self.try_reserve_request(conversation, exclude, thread_account, selection) {
                    Err(AccountSelectionError::PreferredBusy) => preferred_deadline,
                    Err(AccountSelectionError::NoAccount(NoAvailableAccount::Busy))
                        if now < busy_deadline =>
                    {
                        busy_deadline
                    }
                    result => return result.map_err(NoAvailableAccount::from),
                };
            if matches!(
                tokio::time::timeout_at(deadline, changes.recv()).await,
                Ok(Err(broadcast::error::RecvError::Closed))
            ) {
                return self.reserve_request(conversation, exclude, thread_account);
            }
        }
    }

    fn try_reserve_request(
        self: &Arc<Self>,
        conversation: &str,
        exclude: &HashSet<String>,
        thread_account: Option<&str>,
        selection: AccountSelection,
    ) -> Result<(AccountRecord, ActiveRequest), AccountSelectionError> {
        let record = self.select_account(conversation, exclude, thread_account, selection)?;
        let request = ActiveRequest {
            pool: self.clone(),
            account_key: Some(record.key()),
            started: false,
        };
        self.notify();
        Ok((record, request))
    }

    fn select_account(
        &self,
        conversation: &str,
        exclude: &HashSet<String>,
        thread_account: Option<&str>,
        selection: AccountSelection,
    ) -> Result<AccountRecord, AccountSelectionError> {
        let now_ms = Utc::now().timestamp_millis();
        let max_conc = self.settings_arc().max_concurrency;
        let primary = self.primary_key.read().clone();
        let bound = self.session_account(conversation, Instant::now());

        let AccountsState {
            records,
            in_flight,
            rr_cursor,
        } = &mut *self.accounts.write();
        for runtime in records.iter_mut() {
            if let AccountHealth::CoolingDown { until_epoch_ms, .. } = runtime.health
                && now_ms >= until_epoch_ms
            {
                runtime.health = if runtime.record.enabled {
                    AccountHealth::Healthy
                } else {
                    AccountHealth::Disabled
                };
            }
        }

        let mut candidates: Vec<_> = records
            .iter()
            .filter(|runtime| runtime.record.enabled && runtime.health == AccountHealth::Healthy)
            .filter_map(|runtime| {
                let key = runtime.record.key();
                if exclude.contains(&key) {
                    return None;
                }
                let active = in_flight.get(&key).copied().unwrap_or_default();
                Some((runtime, key, active))
            })
            .collect();
        if candidates.is_empty() {
            return Err(AccountSelectionError::NoAccount(
                NoAvailableAccount::Unavailable,
            ));
        }

        let matches_thread = |(_, key, _): &(_, String, _)| {
            thread_account.is_some_and(|account| digest(key) == account)
        };
        let matches_bound = |(_, key, _): &(_, String, _)| bound.as_ref() == Some(key);
        if selection == AccountSelection::WaitForPreferred
            && candidates
                .iter()
                .find(|candidate| matches_thread(candidate))
                .or_else(|| candidates.iter().find(|candidate| matches_bound(candidate)))
                .is_some_and(|(_, _, active)| *active >= max_conc)
        {
            return Err(AccountSelectionError::PreferredBusy);
        }

        let reserve = selection != AccountSelection::Lookup;
        let has_capacity = |(_, _, active): &(_, _, usize)| *active < max_conc;
        if reserve || candidates.iter().any(has_capacity) {
            candidates.retain(has_capacity);
        }
        if candidates.is_empty() {
            return Err(AccountSelectionError::NoAccount(NoAvailableAccount::Busy));
        }

        // 优先保留原线程或会话绑定，然后选择空闲主账号或按轮询分配。
        let (runtime, key, _) = candidates
            .iter()
            .find(|candidate| matches_thread(candidate))
            .or_else(|| {
                candidates
                    .iter()
                    .find(|candidate| has_capacity(candidate) && matches_bound(candidate))
            })
            .or_else(|| {
                candidates
                    .iter()
                    .find(|(_, key, active)| *active == 0 && *key == primary)
            })
            .unwrap_or_else(|| {
                if candidates.len() == 1 {
                    return &candidates[0];
                }
                let chosen = &candidates[*rr_cursor % candidates.len()];
                *rr_cursor = rr_cursor.wrapping_add(1);
                chosen
            });

        if reserve {
            // 与选择账号共用一把锁，名额先于异步续期和上游调用保留。
            *in_flight.entry(key.clone()).or_default() += 1;
        }
        Ok(runtime.record.clone())
    }

    pub fn bind_session(&self, conversation: &str, account_key: &str) {
        if conversation.is_empty() {
            return;
        }
        let conversation = digest(conversation);
        let mut affinity = self.session_affinity.lock();
        if affinity.len() >= MAX_SESSION_BINDINGS
            && !affinity.contains_key(&conversation)
            && let Some(oldest) = affinity
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(key, _)| key.clone())
        {
            affinity.remove(&oldest);
        }
        affinity.insert(conversation, (account_key.to_owned(), Instant::now()));
    }

    fn session_account(&self, conversation: &str, now: Instant) -> Option<String> {
        if conversation.is_empty() {
            return None;
        }
        let conversation = digest(conversation);
        self.session_affinity
            .lock()
            .get(&conversation)
            .filter(|(_, at)| now.duration_since(*at) < SESSION_BINDING_TTL)
            .map(|(key, _)| key.clone())
    }

    fn record_request_start(&self, account_key: &str) {
        {
            let mut accs = self.accounts.write();
            if let Some(rt) = accs
                .records
                .iter_mut()
                .find(|a| a.record.key() == account_key)
            {
                rt.total_requests += 1;
                rt.last_used_at = Some(Instant::now());
            }
        }
        self.request_stats.record(StatsUpdate::Started);
        self.request_stats.schedule_save();
        self.notify();
    }

    fn release_request(&self, account_key: String, started: bool, resolved_model: Option<&str>) {
        let resolved_model = resolved_model.filter(|model| !model.is_empty());
        {
            let mut accs = self.accounts.write();
            if (started || resolved_model.is_some())
                && let Some(rt) = accs
                    .records
                    .iter_mut()
                    .find(|a| a.record.key() == account_key)
            {
                if started {
                    rt.last_used_at = Some(Instant::now());
                }
                if let Some(m) = resolved_model {
                    rt.last_resolved_model = Some(m.to_string());
                }
            }
            if let Entry::Occupied(mut slots) = accs.in_flight.entry(account_key) {
                if *slots.get() == 1 {
                    slots.remove();
                } else {
                    *slots.get_mut() -= 1;
                }
            }
        }
        if let Some(m) = resolved_model {
            *self.last_resolved_model.write() = Some(m.to_string());
        }
        self.notify();
    }

    pub fn mark_cooldown(
        &self,
        account_key: &str,
        secs: Option<u64>,
        reason: impl Into<String>,
    ) -> Option<i64> {
        let rest_secs = secs
            .unwrap_or(DEFAULT_COOLDOWN_SECS)
            .clamp(30, 365 * 24 * 3600);
        let now = Utc::now().timestamp_millis();
        let until_epoch_ms = now.saturating_add((rest_secs as i64).saturating_mul(1000));
        let reason = reason.into();
        {
            let mut accs = self.accounts.write();
            let rt = accs
                .records
                .iter_mut()
                .find(|a| a.record.key() == account_key)?;
            if !rt.record.enabled || matches!(rt.health, AccountHealth::Expired { .. }) {
                return None;
            }
            if let AccountHealth::CoolingDown {
                until_epoch_ms: current_until,
                reason: current_reason,
            } = &rt.health
                && *current_until > now
                && (*current_reason == reason || *current_until >= until_epoch_ms)
            {
                return None;
            }
            rt.health = AccountHealth::CoolingDown {
                until_epoch_ms,
                reason,
            };
        }
        self.notify();
        Some(until_epoch_ms)
    }

    pub(crate) fn refine_quota_cooldown(self: &Arc<Self>, auth: AccountRecord, marked_until: i64) {
        let pool = self.clone();
        tokio::spawn(async move {
            let Some(spent) = qbs::spent(&auth, &pool.settings()).await else {
                return;
            };
            if spent.secs == 0 {
                return;
            }
            let key = auth.key();
            let changed = {
                let mut accounts = pool.accounts.write();
                accounts
                    .records
                    .iter_mut()
                    .find(|rt| rt.record.enabled && rt.record.key() == key)
                    .and_then(|rt| match &mut rt.health {
                        AccountHealth::CoolingDown { until_epoch_ms, .. }
                            if *until_epoch_ms == marked_until =>
                        {
                            *until_epoch_ms = Utc::now().timestamp_millis()
                                + spent.secs.min(6 * 3600) as i64 * 1000;
                            Some(())
                        }
                        _ => None,
                    })
                    .is_some()
            };
            if changed {
                pool.notify();
            }
        });
    }

    pub(crate) fn next_cooldown_retry(&self) -> Option<u64> {
        let now = Utc::now().timestamp_millis();
        self.accounts
            .read()
            .records
            .iter()
            .filter(|rt| rt.record.enabled)
            .filter_map(|rt| match rt.health {
                AccountHealth::CoolingDown { until_epoch_ms, .. } if until_epoch_ms > now => {
                    Some((until_epoch_ms - now) as u64)
                }
                _ => None,
            })
            .min()
            .map(|ms| ms.div_ceil(1000))
    }

    pub fn mark_expired(&self, account_key: &str, reason: impl Into<String>) {
        self.mark_expired_if_current(account_key, None, reason.into());
    }

    pub(crate) fn mark_credentials_expired(
        &self,
        attempted: &AccountRecord,
        reason: impl Into<String>,
    ) {
        self.mark_expired_if_current(&attempted.key(), Some(attempted), reason.into());
    }

    fn mark_expired_if_current(
        &self,
        account_key: &str,
        attempted: Option<&AccountRecord>,
        reason: String,
    ) {
        let mut accounts = self.accounts.write();
        let Some(account) = accounts
            .records
            .iter_mut()
            .find(|account| account.record.key() == account_key)
        else {
            return;
        };
        // A refresh or a new sign-in may have replaced the rejected credential.
        if let Some(attempted) = attempted
            && (!account.record.enabled || !Self::same_credentials(&account.record, attempted))
        {
            return;
        }
        if account.record.desktop_credential.is_empty() {
            account.health = AccountHealth::Expired { reason };
        } else {
            // The next request can use a replacement token written by Quick Desktop.
            account.record.access.clear();
            account.record.expires = 0;
        }
        drop(accounts);
        self.notify();
    }

    fn same_credentials(current: &AccountRecord, attempted: &AccountRecord) -> bool {
        current.auth_type == attempted.auth_type
            && current.access == attempted.access
            && current.id_token == attempted.id_token
            && current.refresh == attempted.refresh
            && current.desktop_credential == attempted.desktop_credential
            && current.expires == attempted.expires
            && current.client_id == attempted.client_id
            && current.client_secret == attempted.client_secret
            && current.token_endpoint == attempted.token_endpoint
            && current.idc_region == attempted.idc_region
            && current.region == attempted.region
            && current.stage == attempted.stage
    }

    fn same_refresh_identity(current: &AccountRecord, refreshed: &AccountRecord) -> bool {
        let has_emails = !current.email.is_empty() && !refreshed.email.is_empty();
        let email_matches = current.email.eq_ignore_ascii_case(&refreshed.email);
        let has_actors = !current.actor_arn.is_empty() && !refreshed.actor_arn.is_empty();
        let actor_matches = current.actor_arn == refreshed.actor_arn;
        let has_account_id = !current.account_id.is_empty() && !refreshed.account_id.is_empty();
        (!has_emails || email_matches)
            && (!has_actors || actor_matches)
            && ((has_account_id && current.account_id == refreshed.account_id)
                || (has_emails && email_matches)
                || (has_actors && actor_matches))
    }

    fn refreshable_account(&self, account_key: &str) -> Result<AccountRecord, OAuthError> {
        let accounts = self.accounts.read();
        let account = accounts
            .records
            .iter()
            .find(|account| account.record.key() == account_key)
            .ok_or_else(|| OAuthError::Expired("account not found".into()))?;
        if let AccountHealth::Expired { reason } = &account.health {
            return Err(OAuthError::Expired(reason.clone()));
        }
        Ok(account.record.clone())
    }

    fn commit_refresh(
        &self,
        attempted: &AccountRecord,
        mut refreshed: AccountRecord,
    ) -> Result<Option<AccountRecord>> {
        let _guard = self.account_file.lock();
        let store = LockedAccountFiles::acquire(&self.account_dir)?;
        let mut file = store.load()?;
        let key = attempted.key();
        let Some(current) = file.accounts.iter_mut().find(|record| record.key() == key) else {
            // The account was removed while the refresh request was in flight.
            self.apply_accounts_file(file);
            return Ok(None);
        };
        if !Self::same_credentials(current, attempted) {
            // Account import or another process already stored newer credentials.
            let current = current.clone();
            self.apply_accounts_file(file);
            return Ok(Some(current));
        }

        // A copied access token and refresh grant can belong to different users.
        ensure!(
            Self::same_refresh_identity(current, &refreshed),
            "续期返回的 Quick 账号与当前账号不一致"
        );
        // Keep the established key when Quick returns an alias for the same identity.
        refreshed.account_id.clone_from(&current.account_id);
        refreshed.tenant_url.clone_from(&current.tenant_url);
        if refreshed.email.is_empty() {
            refreshed.email.clone_from(&current.email);
        }
        if refreshed.actor_arn.is_empty() {
            refreshed.actor_arn.clone_from(&current.actor_arn);
        }
        refreshed.enabled = current.enabled;
        if !current.device_id.is_empty() {
            refreshed.device_id.clone_from(&current.device_id);
        }
        *current = refreshed.clone();
        store.save(&file)?;
        self.apply_accounts_file(file);
        Ok(Some(refreshed))
    }

    /// 确保指定账号令牌有效（按账号维度加锁去重，避免并发重复刷新）。
    pub async fn ensure_fresh(
        &self,
        account_key: &str,
        force: bool,
    ) -> std::result::Result<AccountRecord, OAuthError> {
        self.ensure_fresh_inner(account_key, force, None).await
    }

    /// 针对已遭上游 401 拒绝的凭据强制续期；若等待续期锁期间凭据已被并发刷新或重新登录替换，直接复用新凭据。
    pub(crate) async fn refresh_rejected_credentials(
        &self,
        attempted: &AccountRecord,
    ) -> std::result::Result<AccountRecord, OAuthError> {
        self.ensure_fresh_inner(&attempted.key(), true, Some(attempted))
            .await
    }

    async fn ensure_fresh_inner(
        &self,
        account_key: &str,
        force: bool,
        rejected: Option<&AccountRecord>,
    ) -> std::result::Result<AccountRecord, OAuthError> {
        let current = self.refreshable_account(account_key)?;

        if (!force || rejected.is_some_and(|old| !Self::same_credentials(&current, old)))
            && Self::has_fresh_access(&current)
        {
            return Ok(current);
        }

        let lock = {
            let mut map = self.refresh_locks.lock();
            map.entry(account_key.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;

        // 等待期间，其他请求可能已经刷新或确认凭证失效。
        let latest = self.refreshable_account(account_key)?;

        if (!force || rejected.is_some_and(|old| !Self::same_credentials(&latest, old)))
            && Self::has_fresh_access(&latest)
        {
            return Ok(latest);
        }

        let cfg = self.settings();
        #[cfg(windows)]
        if !latest.desktop_credential.is_empty() {
            return self.load_desktop_access(latest, &cfg).await;
        }
        match refresh_account(&latest, &cfg).await {
            Ok(refreshed) => self
                .commit_refresh(&latest, refreshed)
                .map_err(|error| OAuthError::Other(format!("无法保存续期后的账号：{error}")))?
                .ok_or_else(|| OAuthError::Expired("account not found".into())),
            Err(e) => {
                if e.is_expired() {
                    self.mark_credentials_expired(&latest, e.to_string());
                    Err(e)
                } else if !force && latest.expires > Utc::now().timestamp_millis() {
                    // 临时刷新异常但旧令牌尚未过期，继续复用当前令牌。
                    Ok(latest)
                } else {
                    Err(e)
                }
            }
        }
    }

    fn has_fresh_access(account: &AccountRecord) -> bool {
        let now_ms = Utc::now().timestamp_millis();
        if account.desktop_credential.is_empty() {
            account.expires == 0 || account.expires.saturating_sub(now_ms) > REFRESH_LEAD_MS
        } else {
            !account.access.is_empty() && account.expires > now_ms
        }
    }

    #[cfg(windows)]
    async fn load_desktop_access(
        &self,
        previous: AccountRecord,
        cfg: &Settings,
    ) -> std::result::Result<AccountRecord, OAuthError> {
        let key = previous.key();
        let source = previous.desktop_credential.clone();
        let verified = crate::desktop_account::refresh_session(previous, cfg)
            .await
            .map_err(|error| OAuthError::Other(error.to_string()))?;
        let mut accounts = self.accounts.write();
        let account = accounts
            .records
            .iter_mut()
            .find(|account| {
                account.record.key() == key && account.record.desktop_credential == source
            })
            .ok_or_else(|| OAuthError::Other("本机 Quick 账号已变更".into()))?;
        if account.record.expires <= verified.expires {
            account.record.access = verified.access;
            account.record.expires = verified.expires;
        }
        Ok(account.record.clone())
    }

    pub async fn refresh_quota(&self, account_key: &str) -> Result<UsageReport> {
        let auth = self.ensure_fresh(account_key, false).await?;
        let cfg = self.settings();
        match qbs::usage(&auth, &cfg).await {
            Ok(report) => {
                {
                    let mut accs = self.accounts.write();
                    if let Some(rt) = accs
                        .records
                        .iter_mut()
                        .find(|a| a.record.key() == account_key)
                    {
                        rt.quota = Some(report.clone());
                        rt.quota_error = None;
                        rt.quota_updated_at = Some(Utc::now());
                    }
                }
                self.notify();
                Ok(report)
            }
            Err(e) => {
                {
                    let mut accs = self.accounts.write();
                    if let Some(rt) = accs
                        .records
                        .iter_mut()
                        .find(|a| a.record.key() == account_key)
                    {
                        rt.quota_error = Some(e.message.clone());
                    }
                }
                self.notify();
                Err(anyhow::anyhow!("{}", e.message))
            }
        }
    }

    pub async fn refresh_all_quotas(&self) {
        let keys: Vec<_> = self
            .accounts
            .read()
            .records
            .iter()
            .filter(|a| a.record.enabled)
            .map(|a| a.record.key())
            .collect();
        for key in keys {
            let _ = self.refresh_quota(&key).await;
        }
    }

    pub fn snapshot(&self) -> PoolSnapshot {
        let primary = self.primary_key.read().clone();
        let accs = self.accounts.read();
        let last_used_account_key = accs
            .records
            .iter()
            .filter_map(|account| account.last_used_at.map(|at| (at, &account.record)))
            .max_by_key(|(at, _)| *at)
            .map(|(_, record)| record.key());
        let account_snaps: Vec<AccountSnapshot> = accs
            .records
            .iter()
            .map(|a| {
                let key = a.record.key();
                let active_requests = accs.in_flight.get(&key).copied().unwrap_or_default();
                AccountSnapshot {
                    is_primary: key == primary,
                    key,
                    label: a.record.display_label(),
                    region: a.record.region.clone(),
                    tenant_url: a.record.tenant_url.clone(),
                    enabled: a.record.enabled,
                    health: a.health.clone(),
                    active_requests,
                    total_requests: a.total_requests,
                    expires_ms: a.record.expires,
                    last_resolved_model: a.last_resolved_model.clone(),
                    quota: a.quota.clone(),
                    quota_error: a.quota_error.clone(),
                    quota_updated_at: a.quota_updated_at,
                }
            })
            .collect();
        PoolSnapshot {
            config: self.config.read().clone(),
            active_requests: account_snaps.iter().map(|a| a.active_requests).sum(),
            accounts: account_snaps,
            logs: self
                .logs
                .lock()
                .entries
                .iter()
                .map(|(_, entry)| entry.clone())
                .collect(),
            total_requests: self.request_stats.total_requests(),
            last_used_account_key,
            last_resolved_model: self.last_resolved_model.read().clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn import_record(account_id: &str, access: &str) -> AccountRecord {
        serde_json::from_value(json!({
            "accountId": account_id,
            "tenantUrl": "https://example.test",
            "access": access,
            "refresh": "fixture-refresh",
            "clientId": "fixture-client",
            "deviceId": "fixture-device"
        }))
        .unwrap()
    }

    #[test]
    fn account_import_preserves_preferences_and_deduplicates_each_batch() {
        let dir = tempfile::tempdir().unwrap();
        let pool = AccountPool::new(BridgeConfig::default(), AccountsFile::default(), dir.path());
        let mut original = import_record("primary", "old-access");
        original.enabled = false;
        pool.add_or_update_account(original.clone()).unwrap();
        let mut replacement = import_record("primary", "new-access");
        replacement.device_id = "new-device".into();
        let other = import_record("other", "first-access");
        let duplicate = import_record("other", "second-access");
        let mut changes = pool.subscribe();

        assert!(pool.contains_import_credential(&original));
        assert_eq!(
            pool.merge_imported_accounts(vec![replacement.clone(), other, duplicate], false)
                .unwrap(),
            ImportCounts {
                added: 1,
                updated: 0,
                skipped: 2,
            }
        );
        assert!(changes.try_recv().is_ok());
        assert!(matches!(
            changes.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert_eq!(
            pool.merge_imported_accounts(vec![replacement], true)
                .unwrap(),
            ImportCounts {
                added: 0,
                updated: 1,
                skipped: 0,
            }
        );
        let stored = load_accounts_from(dir.path());
        assert_eq!(stored.primary_key, original.key());
        assert_eq!(stored.accounts[0].access, "new-access");
        assert!(!stored.accounts[0].enabled);
        assert_eq!(stored.accounts[0].device_id, original.device_id);
        assert_eq!(stored.accounts[1].access, "first-access");
        assert_eq!(pool.snapshot().accounts[0].health, AccountHealth::Disabled);
    }

    #[test]
    fn account_import_leaves_a_corrupt_account_file_intact() {
        let dir = tempfile::tempdir().unwrap();
        let mut original = AccountsFile::default();
        original.merge_account(import_record("primary", "stored-access"), true);
        let pool = AccountPool::new(BridgeConfig::default(), original, dir.path());
        let path = dir.path().join("accounts.json");
        let corrupt = r#"{"accounts":["fixture-secret-that-must-not-be-reported"]}"#;
        std::fs::write(&path, corrupt).unwrap();
        let result = pool
            .merge_imported_accounts(vec![import_record("other", "new-access")], false)
            .unwrap_err();
        assert!(!format!("{result:#}").contains("fixture-secret"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), corrupt);
        assert_eq!(pool.snapshot().accounts[0].label, "primary");
    }

    #[test]
    fn a_late_successful_refresh_preserves_an_import_from_another_pool() {
        let dir = tempfile::tempdir().unwrap();
        let first = AccountPool::new(BridgeConfig::default(), AccountsFile::default(), dir.path());
        let old = import_record("primary", "old-access");
        first.add_or_update_account(old.clone()).unwrap();
        let second = AccountPool::new(
            BridgeConfig::default(),
            load_accounts_from(dir.path()),
            dir.path(),
        );
        let replacement = import_record("primary", "imported-access");
        second
            .merge_imported_accounts(vec![replacement], true)
            .unwrap();

        let late = import_record("primary", "late-refresh-access");
        let selected = first.commit_refresh(&old, late.clone()).unwrap().unwrap();
        assert_eq!(selected.access, "imported-access");
        assert_eq!(
            first.refreshable_account(&old.key()).unwrap().access,
            "imported-access"
        );
        assert_eq!(
            load_accounts_from(dir.path()).accounts[0].access,
            "imported-access"
        );

        second.delete_account(&old.key()).unwrap();
        assert!(first.commit_refresh(&selected, late).unwrap().is_none());
        assert!(load_accounts_from(dir.path()).accounts.is_empty());
    }

    #[test]
    fn account_refresh_rejects_a_grant_returning_another_identity() {
        let dir = tempfile::tempdir().unwrap();
        let pool = AccountPool::new(BridgeConfig::default(), AccountsFile::default(), dir.path());
        let original = import_record("primary", "old-access");
        pool.add_or_update_account(original.clone()).unwrap();
        let wrong_identity = import_record("different", "different-access");
        assert!(pool.commit_refresh(&original, wrong_identity).is_err());
        assert_eq!(
            load_accounts_from(dir.path()).accounts[0].access,
            "old-access"
        );
    }

    #[test]
    fn account_file_lock_preserves_parallel_imports_from_distinct_pools() {
        let dir = tempfile::tempdir().unwrap();
        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for account_id in ["one", "two"] {
                let dir = dir.path();
                let ready = &ready;
                scope.spawn(move || {
                    let pool =
                        AccountPool::new(BridgeConfig::default(), AccountsFile::default(), dir);
                    ready.wait();
                    pool.merge_imported_accounts(
                        vec![import_record(account_id, account_id)],
                        false,
                    )
                    .unwrap();
                });
            }
        });
        let file = load_accounts_from(dir.path());
        assert_eq!(file.accounts.len(), 2);
        assert!(
            file.accounts
                .iter()
                .any(|account| account.key() == file.primary_key)
        );
    }

    #[test]
    fn session_bindings_expire_and_evict_the_oldest_at_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let pool = AccountPool::new(BridgeConfig::default(), AccountsFile::default(), dir.path());
        pool.bind_session("expired", "account-a");
        let inserted = pool.session_affinity.lock()[&digest("expired")].1;
        assert_eq!(
            pool.session_account("expired", inserted + SESSION_BINDING_TTL),
            None
        );

        for index in 1..MAX_SESSION_BINDINGS {
            pool.bind_session(&format!("session-{index}"), "account-a");
        }
        pool.bind_session("session-1", "account-b");
        assert_eq!(pool.session_affinity.lock().len(), MAX_SESSION_BINDINGS);
        let long_id = "long-session".repeat(1_000);
        pool.bind_session(&long_id, "account-c");

        let bindings = pool.session_affinity.lock();
        assert_eq!(bindings.len(), MAX_SESSION_BINDINGS);
        assert!(!bindings.contains_key(&digest("expired")));
        assert!(bindings.keys().all(|key| key.len() == 24));
        drop(bindings);
        let now = Instant::now();
        assert_eq!(
            pool.session_account("session-1", now).as_deref(),
            Some("account-b")
        );
        assert_eq!(
            pool.session_account(&long_id, now).as_deref(),
            Some("account-c")
        );
    }

    #[test]
    fn a_late_expiry_does_not_overwrite_a_new_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let stale: AccountRecord = serde_json::from_value(json!({
            "accountId":"fixture", "tenantUrl":"https://example.test", "access":"old-fixture"
        }))
        .unwrap();
        let mut current = stale.clone();
        current.access = "new-fixture".into();
        let pool = AccountPool::new(
            BridgeConfig::default(),
            AccountsFile {
                primary_key: current.key(),
                accounts: vec![current.clone()],
            },
            dir.path(),
        );
        pool.mark_credentials_expired(&stale, "old refresh was revoked");
        assert_eq!(pool.snapshot().accounts[0].health, AccountHealth::Healthy);
        pool.mark_credentials_expired(&current, "current refresh was revoked");
        assert!(matches!(
            pool.snapshot().accounts[0].health,
            AccountHealth::Expired { .. }
        ));
    }

    #[cfg(feature = "gui")]
    #[test]
    fn usage_counts_gateway_attempts_and_survives_log_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let make_pool =
            || AccountPool::new(BridgeConfig::default(), AccountsFile::default(), dir.path());
        let pool = make_pool();
        let failure = RequestLogEntry {
            timestamp: Utc::now(),
            level: LogLevel::Warn,
            api: "messages".into(),
            requested_model: "smart".into(),
            resolved_model: String::new(),
            account: "A".into(),
            status: 429,
            latency_ms: 13,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            context: None,
            message: "fixture".into(),
        };
        let completed = RequestLogEntry {
            level: LogLevel::Info,
            resolved_model: "resolved-model".into(),
            account: "B".into(),
            status: 200,
            input_tokens: 150,
            output_tokens: 25,
            cached_tokens: 65,
            context: Some(ContextUsage {
                used_tokens: Some(150),
                window_tokens: std::num::NonZeroU64::new(262_144),
            }),
            ..failure.clone()
        };
        pool.push_gateway_log("account-a", "smart", failure);
        pool.push_gateway_log("account-b", "smart", completed.clone());
        pool.push_log(completed);
        pool.clear_logs();
        pool.flush_request_stats();
        drop(pool);

        let history = make_pool().usage_history();
        assert_eq!(history.buckets.len(), 2);
        assert_eq!(history.account_label("account-b"), Some("B"));
        assert_eq!(history.contexts.len(), 2);
        let (_, unreported) = history.contexts.first_key_value().unwrap();
        assert_eq!(unreported.len(), 1);
        assert_eq!(unreported[0].usage, None);
        let (bucket, contexts) = history.contexts.last_key_value().unwrap();
        assert_eq!(bucket.account, "account-b");
        assert_eq!(bucket.model, "resolved-model");
        assert_eq!(bucket.protocol, RequestProtocol::Messages);
        assert_eq!(contexts.len(), 1);
        let usage = contexts[0].usage.unwrap();
        assert_eq!(usage.used_tokens, Some(150));
        assert_eq!(usage.window_tokens.map(|value| value.get()), Some(262_144));
        let mut totals = UsageTotals::default();
        for (bucket, usage) in &history.buckets {
            totals.add(*usage);
            if bucket.account == "account-a" {
                assert_eq!(bucket.model, "");
            } else {
                assert_eq!(bucket.model, "resolved-model");
            }
        }
        assert_eq!(totals.calls, 2);
        assert_eq!(totals.tokens(), 175);
        assert_eq!(totals.cache_read, 65);
    }

    #[cfg(all(feature = "gui", any(target_os = "macos", target_os = "windows")))]
    #[tokio::test]
    async fn updater_waits_until_the_last_reserved_request_has_released() {
        let directory = tempfile::tempdir().unwrap();
        let account: AccountRecord = serde_json::from_value(json!({
            "accountId": "fixture",
            "tenantUrl": "https://example.test",
            "access": "fixture-token"
        }))
        .unwrap();
        let pool = Arc::new(AccountPool::new(
            BridgeConfig::default(),
            AccountsFile {
                primary_key: account.key(),
                accounts: vec![account],
            },
            directory.path(),
        ));
        let (_, request) = pool.reserve_request("turn", &HashSet::new(), None).unwrap();
        assert!(!pool.requests_idle());
        let wait = pool.wait_for_request_idle();
        tokio::pin!(wait);
        assert!(futures_util::poll!(&mut wait).is_pending());
        drop(request);
        tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .unwrap();
        assert!(pool.requests_idle());
    }

    #[test]
    fn tracks_live_and_recent_accounts_across_failover_and_parallel_requests() {
        let dir = tempfile::tempdir().unwrap();
        let record = |id| -> AccountRecord {
            serde_json::from_value(json!({
                "accountId": id,
                "tenantUrl": "https://example.test",
                "access": "fixture-token",
            }))
            .unwrap()
        };
        let (a, b) = (record("a"), record("b"));
        let (a_key, b_key) = (a.key(), b.key());
        let mut config = BridgeConfig::default();
        config.options.insert("max_concurrency".into(), json!(4));
        let pool = Arc::new(AccountPool::new(
            config,
            AccountsFile {
                primary_key: a_key.clone(),
                accounts: vec![a, b],
            },
            dir.path(),
        ));
        assert_eq!(pool.settings().max_concurrency, 4);
        assert_eq!(pool.snapshot().last_used_account_key, None);

        let reserve = |preferred: &str| {
            pool.reserve_request("conversation", &HashSet::new(), Some(&digest(preferred)))
                .unwrap()
        };
        let (_, mut request_a) = reserve(&a_key);
        request_a.start();
        let (_, mut request_b) = reserve(&b_key);
        request_b.start();
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.accounts[0].active_requests, 1);
        assert_eq!(snapshot.accounts[1].active_requests, 1);
        assert_eq!(snapshot.active_requests, 2);

        drop(request_a);
        pool.mark_cooldown(&a_key, None, "fixture quota exhausted");
        let (picked, mut retry) = reserve(&a_key);
        assert_eq!(picked.key(), b_key);
        retry.start();

        let (_, probe) = reserve(&b_key);
        probe.finish("probe-model");
        assert_eq!(pool.snapshot().accounts[1].active_requests, 2);

        request_b.finish("resolved-model");
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.accounts[0].active_requests, 0);
        assert_eq!(snapshot.accounts[1].active_requests, 1);
        assert_eq!(snapshot.active_requests, 1);
        retry.finish("");

        let snapshot = pool.snapshot();
        assert_eq!(snapshot.active_requests, 0);
        assert_eq!(
            snapshot.last_used_account_key.as_deref(),
            Some(b_key.as_str())
        );
        assert!(snapshot.accounts[0].is_primary);
        assert_eq!(
            snapshot.accounts[1].last_resolved_model.as_deref(),
            Some("resolved-model")
        );
    }

    #[test]
    fn an_unstarted_reservation_survives_account_reload_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let record: AccountRecord = serde_json::from_value(json!({
            "accountId": "fixture",
            "tenantUrl": "https://example.test",
            "access": "fixture-token",
        }))
        .unwrap();
        let accounts = AccountsFile {
            primary_key: record.key(),
            accounts: vec![record],
        };
        let mut config = BridgeConfig::default();
        config.options.insert("max_concurrency".into(), json!(1));
        let pool = Arc::new(AccountPool::new(config, accounts.clone(), dir.path()));
        let reserve = || pool.reserve_request("", &HashSet::new(), None);

        let (_, before_refresh) = reserve().unwrap();
        assert!(matches!(reserve(), Err(NoAvailableAccount::Busy)));
        assert_eq!(pool.snapshot().total_requests, 0);

        pool.apply_accounts_file(AccountsFile::default());
        pool.apply_accounts_file(accounts);
        assert!(matches!(reserve(), Err(NoAvailableAccount::Busy)));
        assert_eq!(pool.snapshot().active_requests, 1);

        drop(before_refresh);
        assert_eq!(pool.snapshot().active_requests, 0);
        let (_, mut retry) = reserve().unwrap();
        retry.start();
        retry.finish("resolved-model");
        let snapshot = pool.snapshot();
        assert_eq!(snapshot.total_requests, 1);
        assert_eq!(snapshot.active_requests, 0);
    }
}
