use std::collections::BTreeMap;

use gateway_plugin_sdk::{
    PluginFault,
    call::management::{
        CommandDescriptor, CommandInvocation, CommandParameter, CommandParameterType,
        CommandRegistration, CommandResult, CommandValue,
    },
    client::{TypedCall, TypedReply},
};

use crate::{
    cycle::CycleMode,
    engine::{ProbeConfigInput, QuotaEngine, ReconcileOptions, UpdatePolicyInput},
    model::{PolicyMode, ResetReason, UpstreamVendor},
};

#[must_use]
pub fn registration() -> CommandRegistration {
    CommandRegistration {
        commands: vec![
            CommandDescriptor {
                name: "list".to_owned(),
                description: "列出所有 API Key 账号的当前额度策略、已用与上游探测状态".to_owned(),
                parameters: vec![
                    CommandParameter {
                        name: "provider".to_owned(),
                        description: "按 Provider 筛选（openai / xai / antigravity）".to_owned(),
                        value_type: CommandParameterType::String,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "exceeded-only".to_owned(),
                        description: "仅显示已触顶的账号".to_owned(),
                        value_type: CommandParameterType::Bool,
                        required: false,
                        sensitive: false,
                        default: Some(CommandValue::Bool(false)),
                    },
                ],
            },
            CommandDescriptor {
                name: "set-limit".to_owned(),
                description: "为指定 API Key 账号配置额度策略（自定义限额 / 不限额）与上游探测"
                    .to_owned(),
                parameters: vec![
                    CommandParameter {
                        name: "account-id".to_owned(),
                        description: "目标 API 账号 ID".to_owned(),
                        value_type: CommandParameterType::String,
                        required: true,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "mode".to_owned(),
                        description: "策略模式：custom（自定义限额）| unlimited（不限额）"
                            .to_owned(),
                        value_type: CommandParameterType::String,
                        required: true,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "cycle".to_owned(),
                        description: "重置周期：manual | daily | weekly（7天）| monthly（自然月）"
                            .to_owned(),
                        value_type: CommandParameterType::String,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "first-cycle-days".to_owned(),
                        description: "首个周期自定义剩余天数（1-365，例如填 4 表示 4 天后首次重置）"
                            .to_owned(),
                        value_type: CommandParameterType::Int,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "max-amount".to_owned(),
                        description: "金额上限（十进制数字，0 或留空表示不限）".to_owned(),
                        value_type: CommandParameterType::String,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "max-total-tokens".to_owned(),
                        description: "总 Token 上限（0 表示不限）".to_owned(),
                        value_type: CommandParameterType::Int64,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "max-requests".to_owned(),
                        description: "请求次数上限（0 表示不限）".to_owned(),
                        value_type: CommandParameterType::Int64,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "stop-percent".to_owned(),
                        description: "停止调度比例（50-100，省略沿用全局配置）".to_owned(),
                        value_type: CommandParameterType::Int,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "probe-enabled".to_owned(),
                        description: "是否开启定时上游余额/倍率探测".to_owned(),
                        value_type: CommandParameterType::Bool,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "probe-vendor".to_owned(),
                        description: "上游类型：auto | newapi | sub2api | cpr | openai".to_owned(),
                        value_type: CommandParameterType::String,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "probe-interval".to_owned(),
                        description: "上游探测间隔（分钟，5-1440，留空默认 15）".to_owned(),
                        value_type: CommandParameterType::Int,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "auto-adjust-ratio".to_owned(),
                        description: "按上游余额 ÷ 倍率自动计算金额上限（无需手填 --max-amount，未获取到倍率默认 1x）"
                            .to_owned(),
                        value_type: CommandParameterType::Bool,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "use-upstream-grant".to_owned(),
                        description: "兼容保留参数（已忽略：开启 --auto-adjust-ratio 时自动使用上游剩余余额锚定计算）"
                            .to_owned(),
                        value_type: CommandParameterType::Bool,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "group-hint".to_owned(),
                        description: "可选：上游分组名称提示（用于 New API 匹配 group_ratio）"
                            .to_owned(),
                        value_type: CommandParameterType::String,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                ],
            },
            CommandDescriptor {
                name: "reset".to_owned(),
                description: "手动重置指定 API Key 账号的本周期已用额度".to_owned(),
                parameters: vec![
                    CommandParameter {
                        name: "account-id".to_owned(),
                        description: "目标 API 账号 ID".to_owned(),
                        value_type: CommandParameterType::String,
                        required: true,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "reenable".to_owned(),
                        description: "重置后若账号处于停用状态是否同步重新启用（默认 true）"
                            .to_owned(),
                        value_type: CommandParameterType::Bool,
                        required: false,
                        sensitive: false,
                        default: Some(CommandValue::Bool(true)),
                    },
                ],
            },
            CommandDescriptor {
                name: "sync".to_owned(),
                description: "立即从宿主权威用量账本对账并同步 API 账号额度状态".to_owned(),
                parameters: vec![CommandParameter {
                    name: "account-id".to_owned(),
                    description: "可选：仅同步单个 API 账号 ID".to_owned(),
                    value_type: CommandParameterType::String,
                    required: false,
                    sensitive: false,
                    default: None,
                }],
            },
            CommandDescriptor {
                name: "probe".to_owned(),
                description: "立即查询指定 API Key 账号的上游余额与倍率（支持自动按倍率调限）"
                    .to_owned(),
                parameters: vec![CommandParameter {
                    name: "account-id".to_owned(),
                    description: "目标 API 账号 ID".to_owned(),
                    value_type: CommandParameterType::String,
                    required: true,
                    sensitive: false,
                    default: None,
                }],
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
    host: &gateway_plugin_sdk::client::HostClient,
    args: &BTreeMap<String, CommandValue>,
) -> CommandResult {
    let provider = get_string(args, "provider");
    let exceeded_only = get_bool(args, "exceeded-only").unwrap_or(false);
    match engine.get_overview(host, provider.as_deref()).await {
        Ok(mut overview) => {
            if exceeded_only {
                overview.accounts.retain(|item| item.exceeded);
            }
            match serde_json::to_string_pretty(&overview) {
                Ok(json) => ok(format!("{json}\n")),
                Err(_) => fail(1, "结果序列化失败\n".to_owned()),
            }
        }
        Err(fault) => fail(1, format!("查询失败：{}\n", fault.message)),
    }
}

async fn run_set_limit(
    engine: &QuotaEngine,
    host: &gateway_plugin_sdk::client::HostClient,
    args: &BTreeMap<String, CommandValue>,
) -> CommandResult {
    let Some(account_id) = get_string(args, "account-id") else {
        return fail(2, "缺少必填参数 --account-id\n".to_owned());
    };
    let Some(mode_raw) = get_string(args, "mode") else {
        return fail(2, "缺少必填参数 --mode\n".to_owned());
    };
    let policy_mode = match mode_raw.as_str() {
        "unlimited" | "exempt" => PolicyMode::Unlimited,
        "custom" => PolicyMode::Custom,
        _ => {
            return fail(2, "无效的 --mode，可选值：custom | unlimited\n".to_owned());
        }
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

    let any_probe_arg = args.contains_key("probe-enabled")
        || args.contains_key("probe-vendor")
        || args.contains_key("probe-interval")
        || args.contains_key("auto-adjust-ratio")
        || args.contains_key("use-upstream-grant")
        || args.contains_key("group-hint");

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
            use_upstream_grant_as_base: get_bool(args, "use-upstream-grant").unwrap_or(false),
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

    match engine.update_policy(host, input).await {
        Ok(view) => match serde_json::to_string_pretty(&view) {
            Ok(json) => ok(format!("{json}\n")),
            Err(_) => fail(1, "结果序列化失败\n".to_owned()),
        },
        Err(fault) => fail(1, format!("设置失败：{}\n", fault.message)),
    }
}

async fn run_reset(
    engine: &QuotaEngine,
    host: &gateway_plugin_sdk::client::HostClient,
    args: &BTreeMap<String, CommandValue>,
) -> CommandResult {
    let Some(account_id) = get_string(args, "account-id") else {
        return fail(2, "缺少必填参数 --account-id\n".to_owned());
    };
    let reenable = get_bool(args, "reenable").unwrap_or(true);
    match engine
        .reset_account(host, &account_id, ResetReason::Cli, reenable)
        .await
    {
        Ok(view) => match serde_json::to_string_pretty(&view) {
            Ok(json) => ok(format!("{json}\n")),
            Err(_) => fail(1, "结果序列化失败\n".to_owned()),
        },
        Err(fault) => fail(1, format!("重置失败：{}\n", fault.message)),
    }
}

async fn run_sync(
    engine: &QuotaEngine,
    host: &gateway_plugin_sdk::client::HostClient,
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
    match result {
        Ok(report) => match serde_json::to_string_pretty(&report) {
            Ok(json) => ok(format!("{json}\n")),
            Err(_) => fail(1, "结果序列化失败\n".to_owned()),
        },
        Err(fault) => fail(1, format!("同步失败：{}\n", fault.message)),
    }
}

async fn run_probe(
    engine: &QuotaEngine,
    host: &gateway_plugin_sdk::client::HostClient,
    args: &BTreeMap<String, CommandValue>,
) -> CommandResult {
    let Some(account_id) = get_string(args, "account-id") else {
        return fail(2, "缺少必填参数 --account-id\n".to_owned());
    };
    match engine.probe_account(host, &account_id).await {
        Ok(view) => match serde_json::to_string_pretty(&view) {
            Ok(json) => ok(format!("{json}\n")),
            Err(_) => fail(1, "结果序列化失败\n".to_owned()),
        },
        Err(fault) => fail(1, format!("探测失败：{}\n", fault.message)),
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
