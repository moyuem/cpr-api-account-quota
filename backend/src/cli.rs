use std::collections::BTreeMap;

use gateway_plugin_sdk::{
    PluginFault,
    call::management::{
        CommandDescriptor, CommandInvocation, CommandParameter, CommandParameterType,
        CommandRegistration, CommandResult, CommandValue,
    },
    client::{HostClient, TypedCall, TypedReply},
};
use serde::Serialize;

use crate::{
    cycle::CycleMode,
    engine::{ProbeConfigInput, QuotaEngine, ReconcileOptions, UpdatePolicyInput},
    model::{PolicyMode, ResetReason, UpstreamVendor},
};

fn param(name: &str, description: &str, value_type: CommandParameterType) -> CommandParameter {
    CommandParameter {
        name: name.to_owned(),
        description: description.to_owned(),
        value_type,
        required: false,
        sensitive: false,
        default: None,
    }
}

fn required_param(
    name: &str,
    description: &str,
    value_type: CommandParameterType,
) -> CommandParameter {
    CommandParameter {
        required: true,
        ..param(name, description, value_type)
    }
}

fn bool_param(name: &str, description: &str, default: bool) -> CommandParameter {
    CommandParameter {
        default: Some(CommandValue::Bool(default)),
        ..param(name, description, CommandParameterType::Bool)
    }
}

#[must_use]
pub fn registration() -> CommandRegistration {
    use CommandParameterType as T;
    CommandRegistration {
        commands: vec![
            CommandDescriptor {
                name: "list".to_owned(),
                description: "列出所有 API Key 账号的当前额度策略、已用与上游探测状态".to_owned(),
                parameters: vec![
                    param(
                        "provider",
                        "按 Provider 筛选（如 openai / xai / antigravity）",
                        T::String,
                    ),
                    bool_param("exceeded-only", "仅显示已触顶的账号", false),
                ],
            },
            CommandDescriptor {
                name: "set-limit".to_owned(),
                description: "为指定 API Key 账号配置额度策略（自定义限额 / 不限额）与上游探测"
                    .to_owned(),
                parameters: vec![
                    required_param("account-id", "目标 API 账号 ID", T::String),
                    required_param(
                        "mode",
                        "策略模式：custom（自定义限额）| unlimited（不限额）",
                        T::String,
                    ),
                    param(
                        "cycle",
                        "重置周期：manual | daily | weekly（7天）| monthly（自然月）",
                        T::String,
                    ),
                    param(
                        "first-cycle-days",
                        "首个周期自定义剩余天数（1-365，例如填 4 表示 4 天后首次重置）",
                        T::Int,
                    ),
                    param(
                        "max-amount",
                        "金额上限（十进制数字，0 或留空表示不限）",
                        T::String,
                    ),
                    param("max-total-tokens", "总 Token 上限（0 表示不限）", T::Int64),
                    param("max-requests", "请求次数上限（0 表示不限）", T::Int64),
                    param(
                        "stop-percent",
                        "停止调度比例（50-100，省略沿用全局配置）",
                        T::Int,
                    ),
                    param("probe-enabled", "是否开启定时上游余额/倍率探测", T::Bool),
                    param(
                        "probe-vendor",
                        "上游类型：auto | newapi | sub2api | cpr | openai",
                        T::String,
                    ),
                    param(
                        "probe-interval",
                        "上游探测间隔（分钟，5-1440，留空默认 15）",
                        T::Int,
                    ),
                    param(
                        "auto-adjust-ratio",
                        "按上游余额 ÷ 倍率自动计算金额上限（无需手填 --max-amount，未获取到倍率默认 1x）",
                        T::Bool,
                    ),
                    param(
                        "group-hint",
                        "可选：上游分组名称提示（用于 New API 匹配 group_ratio）",
                        T::String,
                    ),
                ],
            },
            CommandDescriptor {
                name: "reset".to_owned(),
                description: "手动重置指定 API Key 账号的本周期已用额度".to_owned(),
                parameters: vec![
                    required_param("account-id", "目标 API 账号 ID", T::String),
                    bool_param(
                        "reenable",
                        "重置后若账号处于停用状态是否同步重新启用（默认 true）",
                        true,
                    ),
                ],
            },
            CommandDescriptor {
                name: "sync".to_owned(),
                description: "立即从宿主权威用量账本对账并同步 API 账号额度状态".to_owned(),
                parameters: vec![param(
                    "account-id",
                    "可选：仅同步单个 API 账号 ID",
                    T::String,
                )],
            },
            CommandDescriptor {
                name: "probe".to_owned(),
                description: "立即查询指定 API Key 账号的上游余额与倍率（支持自动按倍率调限）"
                    .to_owned(),
                parameters: vec![required_param("account-id", "目标 API 账号 ID", T::String)],
            },
        ],
    }
}

pub async fn handle(
    engine: &QuotaEngine,
    call: TypedCall<CommandInvocation>,
) -> Result<TypedReply<CommandResult>, PluginFault> {
    let TypedCall { request, host, .. } = call;
    let output = match request.name.as_str() {
        "list" => run_list(engine, &host, &request.arguments).await,
        "set-limit" => run_set_limit(engine, &host, &request.arguments).await,
        "reset" => run_reset(engine, &host, &request.arguments).await,
        "sync" => run_sync(engine, &host, &request.arguments).await,
        "probe" => run_probe(engine, &host, &request.arguments).await,
        other => fail(
            2,
            format!("未知命令：{other}\n可用命令：list, set-limit, reset, sync, probe\n"),
        ),
    };
    Ok(TypedReply::new(output))
}

async fn run_list(
    engine: &QuotaEngine,
    host: &HostClient,
    args: &BTreeMap<String, CommandValue>,
) -> CommandResult {
    let provider = get_string(args, "provider");
    let exceeded_only = get_bool(args, "exceeded-only").unwrap_or(false);
    let result = engine
        .get_overview(host, provider.as_deref())
        .await
        .map(|mut overview| {
            if exceeded_only {
                overview.accounts.retain(|item| item.exceeded);
            }
            overview
        });
    json_result(result, "查询失败")
}

async fn run_set_limit(
    engine: &QuotaEngine,
    host: &HostClient,
    args: &BTreeMap<String, CommandValue>,
) -> CommandResult {
    let Some(account_id) = get_string(args, "account-id") else {
        return fail(2, "缺少必填参数 --account-id\n".to_owned());
    };
    let Some(mode_raw) = get_string(args, "mode") else {
        return fail(2, "缺少必填参数 --mode\n".to_owned());
    };
    let policy_mode = match mode_raw.as_str() {
        "unlimited" => PolicyMode::Unlimited,
        "custom" => PolicyMode::Custom,
        _ => return fail(2, "无效的 --mode，可选值：custom | unlimited\n".to_owned()),
    };
    let cycle = match get_string(args, "cycle").as_deref() {
        None => None,
        Some("manual") => Some(CycleMode::Manual),
        Some("daily") => Some(CycleMode::Daily),
        Some("weekly") => Some(CycleMode::Weekly),
        Some("monthly") => Some(CycleMode::Monthly),
        Some(_) => {
            return fail(
                2,
                "无效的 --cycle，可选值：manual | daily | weekly | monthly\n".to_owned(),
            );
        }
    };
    // 数值范围由 UpdatePolicyInput::validate 统一校验，这里只做类型转换
    let Ok(first_cycle_days) = get_i32(args, "first-cycle-days")
        .map(u32::try_from)
        .transpose()
    else {
        return fail(2, "--first-cycle-days 不能为负数\n".to_owned());
    };
    let Ok(max_total_tokens) = get_i64(args, "max-total-tokens")
        .map(u64::try_from)
        .transpose()
    else {
        return fail(2, "--max-total-tokens 不能为负数\n".to_owned());
    };
    let Ok(max_requests) = get_i64(args, "max-requests").map(u64::try_from).transpose() else {
        return fail(2, "--max-requests 不能为负数\n".to_owned());
    };
    let Ok(stop_percent) = get_i32(args, "stop-percent").map(u8::try_from).transpose() else {
        return fail(2, "--stop-percent 必须在 50..=100 之间\n".to_owned());
    };

    let any_probe_arg = [
        "probe-enabled",
        "probe-vendor",
        "probe-interval",
        "auto-adjust-ratio",
        "group-hint",
    ]
    .iter()
    .any(|key| args.contains_key(*key));

    let probe_config = if any_probe_arg {
        let vendor = match get_string(args, "probe-vendor").as_deref() {
            None | Some("auto") => UpstreamVendor::Auto,
            Some("newapi") => UpstreamVendor::Newapi,
            Some("sub2api") => UpstreamVendor::Sub2api,
            Some("cpr") => UpstreamVendor::Cpr,
            Some("openai") => UpstreamVendor::Openai,
            Some(_) => {
                return fail(
                    2,
                    "无效的 --probe-vendor，可选值：auto | newapi | sub2api | cpr | openai\n"
                        .to_owned(),
                );
            }
        };
        let Ok(interval_minutes) = get_i32(args, "probe-interval")
            .map(u32::try_from)
            .transpose()
        else {
            return fail(2, "--probe-interval 必须在 5..=1440 之间\n".to_owned());
        };
        let auto_adjust = get_bool(args, "auto-adjust-ratio").unwrap_or(false);
        let enabled = get_bool(args, "probe-enabled").unwrap_or(auto_adjust);
        Some(ProbeConfigInput {
            enabled,
            vendor,
            interval_minutes,
            auto_adjust_limit_by_ratio: auto_adjust,
            group_hint: get_string(args, "group-hint"),
        })
    } else {
        None
    };

    let input = UpdatePolicyInput {
        account_id,
        policy_mode,
        cycle,
        first_cycle_days,
        first_reset_at_ms: None,
        max_amount: get_string(args, "max-amount"),
        max_total_tokens,
        max_requests,
        stop_percent,
        probe_config,
    };

    json_result(engine.update_policy(host, input).await, "设置失败")
}

async fn run_reset(
    engine: &QuotaEngine,
    host: &HostClient,
    args: &BTreeMap<String, CommandValue>,
) -> CommandResult {
    let Some(account_id) = get_string(args, "account-id") else {
        return fail(2, "缺少必填参数 --account-id\n".to_owned());
    };
    let reenable = get_bool(args, "reenable").unwrap_or(true);
    json_result(
        engine
            .reset_account(host, &account_id, ResetReason::Cli, reenable)
            .await,
        "重置失败",
    )
}

async fn run_sync(
    engine: &QuotaEngine,
    host: &HostClient,
    args: &BTreeMap<String, CommandValue>,
) -> CommandResult {
    let result = match get_string(args, "account-id") {
        Some(account_id) => engine.reconcile_account(host, &account_id).await,
        None => {
            engine
                .handle_reconcile(
                    host,
                    ReconcileOptions {
                        include_probes: false,
                        wait_for_lock: true,
                    },
                )
                .await
        }
    };
    json_result(result, "同步失败")
}

async fn run_probe(
    engine: &QuotaEngine,
    host: &HostClient,
    args: &BTreeMap<String, CommandValue>,
) -> CommandResult {
    let Some(account_id) = get_string(args, "account-id") else {
        return fail(2, "缺少必填参数 --account-id\n".to_owned());
    };
    json_result(engine.probe_account(host, &account_id).await, "探测失败")
}

fn json_result<T: Serialize>(result: Result<T, PluginFault>, fail_prefix: &str) -> CommandResult {
    match result {
        Ok(value) => match serde_json::to_string_pretty(&value) {
            Ok(json) => ok(format!("{json}\n")),
            Err(_) => fail(1, "结果序列化失败\n".to_owned()),
        },
        Err(fault) => fail(1, format!("{fail_prefix}：{}\n", fault.message)),
    }
}

fn get_string(args: &BTreeMap<String, CommandValue>, name: &str) -> Option<String> {
    match args.get(name) {
        Some(CommandValue::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        _ => None,
    }
}

fn get_bool(args: &BTreeMap<String, CommandValue>, name: &str) -> Option<bool> {
    match args.get(name) {
        Some(CommandValue::Bool(v)) => Some(*v),
        _ => None,
    }
}

fn get_i64(args: &BTreeMap<String, CommandValue>, name: &str) -> Option<i64> {
    match args.get(name) {
        Some(CommandValue::Int64(v)) => Some(*v),
        Some(CommandValue::Int(v)) => Some(i64::from(*v)),
        _ => None,
    }
}

fn get_i32(args: &BTreeMap<String, CommandValue>, name: &str) -> Option<i32> {
    match args.get(name) {
        Some(CommandValue::Int(v)) => Some(*v),
        _ => None,
    }
}

fn ok(stdout: String) -> CommandResult {
    CommandResult {
        stdout,
        stderr: String::new(),
        exit_code: 0,
        accounts: Vec::new(),
    }
}

fn fail(exit_code: u8, stderr: String) -> CommandResult {
    CommandResult {
        stdout: String::new(),
        stderr,
        exit_code,
        accounts: Vec::new(),
    }
}
