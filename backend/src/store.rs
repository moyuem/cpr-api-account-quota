//! 进程内账号状态缓存与持久化。
//!
//! - 每个插件实例只有一个进程，这里的缓存即本实例的权威视图；版本号随写入同步更新，
//!   写入直接以缓存版本做 CAS，冲突时才回源刷新，正常路径不需要先读后写。
//! - 每个账号一把异步写锁（单写者）：同一账号的所有写操作串行执行，避免自身并发造成 CAS 冲突。
//! - 调度器只通过 [`Store::peek`] 同步读取，不发起宿主回调、不等待写锁。

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use gateway_plugin_sdk::{ErrorCode, PluginFault, call::host::StateRecord, client::HostClient};
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    evaluate::AccountView,
    host_api::{state_get, state_put},
    ledger::LiveDelta,
    manifest::{LEDGER_NAMESPACE, POLICY_NAMESPACE, PROBE_NAMESPACE},
    model::{LedgerRecord, PolicyRecord, ProbeRecord},
};

const MAX_CAS_ATTEMPTS: usize = 4;

#[derive(Debug, Clone)]
pub struct Stored<T> {
    pub value: T,
    pub version: u64,
}

/// 单个账号的缓存条目
#[derive(Debug, Default)]
pub struct Entry {
    pub policy: Option<Stored<PolicyRecord>>,
    pub ledger: Option<Stored<LedgerRecord>>,
    pub probe: Option<Stored<ProbeRecord>>,
    pub live: LiveDelta,
}

impl Entry {
    #[must_use]
    pub fn policy(&self) -> Option<&PolicyRecord> {
        self.policy.as_ref().map(|s| &s.value)
    }

    #[must_use]
    pub fn probe(&self) -> Option<&ProbeRecord> {
        self.probe.as_ref().map(|s| &s.value)
    }

    /// 属于当前周期的账本；不存在或周期键不一致时返回为本周期新建的空账本
    #[must_use]
    pub fn current_ledger(&self, now_ms: i64) -> Option<LedgerRecord> {
        let policy = self.policy()?;
        Some(
            self.ledger
                .as_ref()
                .map(|s| &s.value)
                .filter(|l| l.cycle_key == policy.cycle.cycle_key)
                .cloned()
                .unwrap_or_else(|| LedgerRecord::fresh(&policy.account_id, &policy.cycle, now_ms)),
        )
    }

    /// 本周期用量是否可信：账本已落库且属于当前周期（新周期开启或完成首次权威对账后成立）。
    /// 迁移后或新周期账本写入失败时为 `false`，此时只允许停用、不允许基于用量恢复账号。
    #[must_use]
    pub fn usage_trusted(&self) -> bool {
        match (self.policy(), &self.ledger) {
            (Some(policy), Some(ledger)) => ledger.value.cycle_key == policy.cycle.cycle_key,
            _ => false,
        }
    }

    #[must_use]
    pub fn view(&self) -> AccountView<'_> {
        AccountView {
            policy: self.policy(),
            ledger: self.ledger.as_ref().map(|s| &s.value),
            probe: self.probe(),
            live: &self.live,
        }
    }
}

/// 某类持久化记录与其命名空间、缓存字段的绑定
pub trait StateKind: Serialize + DeserializeOwned + Clone + Send {
    const NAMESPACE: &'static str;
    fn field(entry: &mut Entry) -> &mut Option<Stored<Self>>;
    fn field_ref(entry: &Entry) -> Option<&Stored<Self>>;
}

impl StateKind for PolicyRecord {
    const NAMESPACE: &'static str = POLICY_NAMESPACE;
    fn field(entry: &mut Entry) -> &mut Option<Stored<Self>> {
        &mut entry.policy
    }
    fn field_ref(entry: &Entry) -> Option<&Stored<Self>> {
        entry.policy.as_ref()
    }
}

impl StateKind for LedgerRecord {
    const NAMESPACE: &'static str = LEDGER_NAMESPACE;
    fn field(entry: &mut Entry) -> &mut Option<Stored<Self>> {
        &mut entry.ledger
    }
    fn field_ref(entry: &Entry) -> Option<&Stored<Self>> {
        entry.ledger.as_ref()
    }
}

impl StateKind for ProbeRecord {
    const NAMESPACE: &'static str = PROBE_NAMESPACE;
    fn field(entry: &mut Entry) -> &mut Option<Stored<Self>> {
        &mut entry.probe
    }
    fn field_ref(entry: &Entry) -> Option<&Stored<Self>> {
        entry.probe.as_ref()
    }
}

pub struct Slot {
    pub account_id: String,
    write: tokio::sync::Mutex<()>,
    loaded: AtomicBool,
    entry: Mutex<Entry>,
}

/// 持有账号写锁的凭证；持久化方法要求传入它，保证调用方已串行化
pub struct WriteGuard<'a> {
    _guard: tokio::sync::MutexGuard<'a, ()>,
}

impl Slot {
    fn new(account_id: &str) -> Self {
        Self {
            account_id: account_id.to_owned(),
            write: tokio::sync::Mutex::new(()),
            loaded: AtomicBool::new(false),
            entry: Mutex::new(Entry::default()),
        }
    }

    pub async fn lock(&self) -> WriteGuard<'_> {
        WriteGuard {
            _guard: self.write.lock().await,
        }
    }

    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.loaded.load(Ordering::Acquire)
    }

    fn entry_guard(&self) -> MutexGuard<'_, Entry> {
        self.entry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 同步读取缓存条目（不得在闭包内等待）
    pub fn read<R>(&self, f: impl FnOnce(&Entry) -> R) -> R {
        f(&self.entry_guard())
    }

    /// 同步修改进程内状态（仅用于实时增量等不落库的数据）
    pub fn update<R>(&self, f: impl FnOnce(&mut Entry) -> R) -> R {
        f(&mut self.entry_guard())
    }
}

pub struct Store {
    slots: Mutex<HashMap<String, Arc<Slot>>>,
    warmed: AtomicBool,
}

impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}

impl Store {
    #[must_use]
    pub fn new() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            warmed: AtomicBool::new(false),
        }
    }

    fn slots(&self) -> MutexGuard<'_, HashMap<String, Arc<Slot>>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 首轮对账已加载全部 API 账号后置位；此后缓存中不存在的账号即「未配置策略」
    #[must_use]
    pub fn is_warmed(&self) -> bool {
        self.warmed.load(Ordering::Acquire)
    }

    pub fn mark_warmed(&self) {
        self.warmed.store(true, Ordering::Release);
    }

    #[must_use]
    pub fn slot(&self, account_id: &str) -> Arc<Slot> {
        Arc::clone(
            self.slots()
                .entry(account_id.to_owned())
                .or_insert_with(|| Arc::new(Slot::new(account_id))),
        )
    }

    /// 仅读取已加载的缓存；未加载返回 `None`（调度热路径使用，不发起宿主回调）
    pub fn peek<R>(&self, account_id: &str, f: impl FnOnce(&Entry) -> R) -> Option<R> {
        let slot = self.slots().get(account_id).cloned()?;
        slot.is_loaded().then(|| slot.read(f))
    }

    /// 移除已不存在的账号
    pub fn retain(&self, live_ids: &HashSet<&str>) {
        self.slots().retain(|id, _| live_ids.contains(id.as_str()));
    }

    /// 确保账号三类记录已加载到缓存（并发读取，每个账号每个进程只加载一次）
    pub async fn ensure_loaded(
        &self,
        host: &HostClient,
        account_id: &str,
    ) -> Result<Arc<Slot>, PluginFault> {
        let slot = self.slot(account_id);
        if slot.is_loaded() {
            return Ok(slot);
        }
        {
            let _guard = slot.lock().await;
            if !slot.is_loaded() {
                let (policy, ledger, probe) = tokio::join!(
                    load::<PolicyRecord>(host, account_id),
                    load::<LedgerRecord>(host, account_id),
                    load::<ProbeRecord>(host, account_id),
                );
                let (policy, ledger, probe) = (policy?, ledger?, probe?);
                slot.update(|entry| {
                    entry.policy = policy;
                    entry.ledger = ledger;
                    entry.probe = probe;
                });
                slot.loaded.store(true, Ordering::Release);
            }
        }
        Ok(slot)
    }

    /// 读-改-写某类记录：以缓存版本做 CAS，冲突时回源刷新后重试。
    /// `mutate` 返回 `false` 表示无变化、不写库。调用方必须持有该账号写锁。
    pub async fn mutate<T: StateKind>(
        &self,
        host: &HostClient,
        slot: &Slot,
        guard: &WriteGuard<'_>,
        init: impl Fn() -> T,
        mut mutate: impl FnMut(&mut T) -> Result<bool, PluginFault>,
    ) -> Result<T, PluginFault> {
        self.cas_write::<T>(host, slot, guard, |current| {
            let mut value = current.cloned().unwrap_or_else(&init);
            let changed = mutate(&mut value)?;
            Ok((value, changed))
        })
        .await
    }

    /// 基于当前最新记录（或 `None`）重建并写入；CAS 冲突回源刷新后会用最新记录重新计算。
    pub async fn upsert<T: StateKind>(
        &self,
        host: &HostClient,
        slot: &Slot,
        guard: &WriteGuard<'_>,
        mut build: impl FnMut(Option<&T>) -> T,
    ) -> Result<T, PluginFault> {
        self.cas_write::<T>(host, slot, guard, |current| Ok((build(current), true)))
            .await
    }

    async fn cas_write<T: StateKind>(
        &self,
        host: &HostClient,
        slot: &Slot,
        _guard: &WriteGuard<'_>,
        mut next: impl FnMut(Option<&T>) -> Result<(T, bool), PluginFault>,
    ) -> Result<T, PluginFault> {
        for _ in 0..MAX_CAS_ATTEMPTS {
            let current = slot.read(|entry| T::field_ref(entry).cloned());
            let (existing, expected) = match current {
                Some(stored) => (Some(stored.value), Some(stored.version)),
                None => (None, None),
            };
            let (value, changed) = next(existing.as_ref())?;
            if !changed {
                return Ok(value);
            }
            let encoded = serde_json::to_value(&value).map_err(|_| {
                PluginFault::new(ErrorCode::Fault, "failed to encode account quota state")
            })?;
            match state_put(host, T::NAMESPACE, &slot.account_id, encoded, expected).await {
                Ok(version) => {
                    slot.update(|entry| {
                        *T::field(entry) = Some(Stored {
                            value: value.clone(),
                            version,
                        });
                    });
                    return Ok(value);
                }
                Err(fault) if fault.code == ErrorCode::Conflict => {
                    let fresh = load::<T>(host, &slot.account_id).await?;
                    slot.update(|entry| *T::field(entry) = fresh);
                }
                Err(fault) => return Err(fault),
            }
        }
        Err(PluginFault::new(
            ErrorCode::Conflict,
            "state update conflicted repeatedly; please retry",
        ))
    }
}

async fn load<T: StateKind>(
    host: &HostClient,
    account_id: &str,
) -> Result<Option<Stored<T>>, PluginFault> {
    state_get(host, T::NAMESPACE, account_id)
        .await?
        .map(|raw| decode::<T>(&raw))
        .transpose()
}

fn decode<T: StateKind>(raw: &StateRecord) -> Result<Stored<T>, PluginFault> {
    let value = serde_json::from_value(raw.value.clone())
        .map_err(|_| PluginFault::new(ErrorCode::Fault, "corrupted account quota state record"))?;
    Ok(Stored {
        value,
        version: raw.version,
    })
}
