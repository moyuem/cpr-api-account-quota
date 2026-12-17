//! 观察入口：实时增量只记在进程内存，不逐请求写库；
//! 仅在周期到期（落库翻转）或越过停止阈值（停用原生账号）时持有写锁执行副作用。

use gateway_plugin_sdk::{
    PluginFault,
    call::observation::{Event, RequestOutcome},
    client::HostClient,
};

use super::{QuotaEngine, now_utc_ms};
use crate::{
    evaluate::{due_rollover, evaluate},
    ledger::usage_from_observer,
    model::LedgerRecord,
    store::Entry,
    transitions::{EnforcementAction, EnforcementInput, plan_enforcement},
};

impl QuotaEngine {
    pub async fn handle_observe(&self, host: &HostClient, event: Event) -> Result<(), PluginFault> {
        let Event::RequestCompleted(done) = event else {
            return Ok(());
        };
        let Some(account_id) = done.account_id.as_deref() else {
            return Ok(());
        };
        if done.terminal.outcome == RequestOutcome::Rejected {
            return Ok(());
        }
        // 只追踪已配置策略的账号（策略只会为 api_key 账号创建）
        let slot = self.store().ensure_loaded(host, account_id).await?;
        if slot.read(|e| e.policy().is_none()) {
            return Ok(());
        }
        let Some(usage) = usage_from_observer(&done, self.config()) else {
            return Ok(());
        };

        let now_ms = now_utc_ms();
        let rollover_due = slot.read(|e| {
            e.policy()
                .is_some_and(|p| due_rollover(p, self.config(), now_ms).is_some())
        });
        if rollover_due {
            // 翻转失败不丢弃本次用量：评估按新周期处理，对账会重试落库
            let guard = slot.lock().await;
            let _ = self.persist_rollover(host, &slot, &guard, now_ms).await;
        }

        let crossed_limit = slot.update(|entry| {
            accept_live(entry, usage, now_ms);
            let Some(policy) = entry.policy() else {
                return false;
            };
            let exceeded = evaluate(&entry.view(), self.config(), now_ms).exceeded;
            // 刚完成请求的账号视为已启用；执行器会以实时状态复核
            let input = EnforcementInput {
                exceeded,
                account_enabled: true,
                usage_trusted: entry.usage_trusted(),
                now_ms,
            };
            plan_enforcement(policy, input, self.config()) == EnforcementAction::Disable
        });
        if crossed_limit {
            let guard = slot.lock().await;
            self.enforce(host, &slot, &guard, None, now_ms).await?;
        }
        Ok(())
    }
}

fn accept_live(entry: &mut Entry, usage: crate::model::PendingUsageEvent, now_ms: i64) {
    let Entry {
        policy,
        ledger,
        live,
        ..
    } = entry;
    let Some(policy) = policy.as_ref().map(|s| &s.value) else {
        return;
    };
    let fresh;
    let current = match ledger
        .as_ref()
        .map(|s| &s.value)
        .filter(|l| l.cycle_key == policy.cycle.cycle_key)
    {
        Some(l) => l,
        None => {
            fresh = LedgerRecord::fresh(&policy.account_id, &policy.cycle, now_ms);
            &fresh
        }
    };
    live.accept(usage, current, policy.cycle.started_at_ms);
}
