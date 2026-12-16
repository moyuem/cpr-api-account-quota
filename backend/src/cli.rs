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
    model::{PolicyMode, ResetReason},
    service::{QuotaEngine, UpdatePolicyInput},
};

#[must_use]
pub fn registration() -> CommandRegistration {
    CommandRegistration {
        commands: vec![
            CommandDescriptor {
                name: "list".to_owned(),
                description: "列出所有 API Key 账号的当前额度策略、已用与状态".to_owned(),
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
                description: "为指定 API Key 账号配置额度策略（支持多维上限与周期）".to_owned(),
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
                        description: "策略模式：inherit_default | custom | exempt".to_owned(),
                        value_type: CommandParameterType::String,
                        required: true,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "cycle".to_owned(),
                        description: "重置周期（custom 时有效）：manual | daily | weekly | monthly"
                            .to_owned(),
                        value_type: CommandParameterType::String,
                        required: false,
                        sensitive: false,
                        default: None,
                    },
                    CommandParameter {
                        name: "max-cost-usd".to_owned(),
                        description: "USD 金额上限（十进制字符串，0 或留空表示不限）".to_owned(),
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
        other => fail(
            2,
            format!("未知命令：{other}\n可用命令：list, set-limit, reset, sync\n"),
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
        "inherit_default" | "inherit" => PolicyMode::InheritDefault,
        "custom" => PolicyMode::Custom,
        "exempt" => PolicyMode::Exempt,
        _ => {
            return fail(
                2,
                "无效的 --mode，可选值：inherit_default | custom | exempt\n".to_owned(),
            );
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
    let max_total_tokens = match get_i64(args, "max-total-tokens") {
        Some(v) if v < 0 => return fail(2, "--max-total-tokens 不能为负数\n".to_owned()),
        Some(v) => Some(v as u64),
        None => None,
    };
    let max_requests = match get_i64(args, "max-requests") {
        Some(v) if v < 0 => return fail(2, "--max-requests 不能为负数\n".to_owned()),
        Some(v) => Some(v as u64),
        None => None,
    };
    let stop_percent = match get_i32(args, "stop-percent") {
        Some(v) if !(50..=100).contains(&v) => {
            return fail(2, "--stop-percent 必须在 50..=100 之间\n".to_owned());
        }
        Some(v) => Some(v as u8),
        None => None,
    };

    let input = UpdatePolicyInput {
        account_id,
        policy_mode,
        cycle,
        max_cost_usd: get_string(args, "max-cost-usd"),
        max_total_tokens,
        max_requests,
        stop_percent,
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
    let account_id = get_string(args, "account-id");
    match engine.handle_reconcile(host, account_id.as_deref()).await {
        Ok(report) => match serde_json::to_string_pretty(&report) {
            Ok(json) => ok(format!("{json}\n")),
            Err(_) => fail(1, "结果序列化失败\n".to_owned()),
        },
        Err(fault) => fail(1, format!("同步失败：{}\n", fault.message)),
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
