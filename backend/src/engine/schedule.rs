//! 调度入口：只读进程内快照，稳态下不发起任何宿主回调、不写状态。
//!
//! 周期到期但尚未落库时按新周期（用量清零）评估，翻转由对账或观察落库。
//! 进程刚启动、首轮对账尚未预热缓存时，对未加载账号做有总时限的加载；
//! 预热完成后缓存中不存在的账号即未配置策略，直接放行。

use std::time::{Duration, Instant};

use gateway_plugin_sdk::{
    PluginFault,
    call::policy::{AccountScheduleDecision, AccountScheduleRequest, AccountScheduleRole},
    client::HostClient,
};

use super::{QuotaEngine, now_utc_ms};
use crate::evaluate::evaluate;

/// 冷启动时单次调度用于加载缓存的总时限（调度阶段预算为 2 秒）
const COLD_LOAD_BUDGET: Duration = Duration::from_millis(800);

impl QuotaEngine {
    pub async fn handle_schedule(
        &self,
        host: &HostClient,
        request: AccountScheduleRequest,
    ) -> Result<AccountScheduleDecision, PluginFault> {
        let now_ms = now_utc_ms();
        let deadline = Instant::now() + COLD_LOAD_BUDGET;
        let mut excluded = Vec::new();

        for candidate in &request.candidates {
            let account_id = candidate.account_id.as_str();
            let mut exceeded = self.exceeded_from_cache(account_id, now_ms);
            if exceeded.is_none() && !self.store().is_warmed() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if !remaining.is_zero()
                    && matches!(
                        tokio::time::timeout(
                            remaining,
                            self.store().ensure_loaded(host, account_id)
                        )
                        .await,
                        Ok(Ok(_))
                    )
                {
                    exceeded = self.exceeded_from_cache(account_id, now_ms);
                }
            }
            if exceeded != Some(true) {
                continue;
            }
            if candidate.role == AccountScheduleRole::Pinned
                && !self.config().enforce_on_pinned_session
            {
                continue;
            }
            excluded.push(candidate.account_id.clone());
        }

        Ok(if excluded.is_empty() {
            AccountScheduleDecision::Delegate
        } else {
            AccountScheduleDecision::DelegateFiltered {
                exclude_account_ids: excluded,
            }
        })
    }

    fn exceeded_from_cache(&self, account_id: &str, now_ms: i64) -> Option<bool> {
        self.store().peek(account_id, |entry| {
            evaluate(&entry.view(), self.config(), now_ms).exceeded
        })
    }
}
