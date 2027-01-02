use std::collections::BTreeMap;

use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::{
        host::{
            AccountHttpRequest, AuthCredential, AuthGetRequest, AuthListRequest,
            AuthRuntimeAccount, HttpRequest as ManagedHttpRequest, LogLevel, LogRequest,
            StateGetRequest, StatePutRequest, StateRecord,
        },
        middleware::{MiddlewareHeader, http as wire_http},
        services::usage::{
            GetUsageRecord, ScanUsageRecords, UsageReadFilter, UsageReadItem, UsageRecord,
            UsageRecordFact, UsageRecordFilter,
        },
    },
    client::{HostClient, HttpBody, HttpFrame, HttpRequest},
};
use serde_json::{Value, json};

pub const API_KEY_AUTH_KIND: &str = "api_key";
const MAX_UPSTREAM_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// 原生启停分派超时；须小于 observer 阶段预算（见 main.rs）
const SET_ENABLED_TIMEOUT_MS: u64 = 10_000;

pub async fn state_get(
    host: &HostClient,
    namespace: &str,
    key: &str,
) -> Result<Option<StateRecord>, PluginFault> {
    let result = host
        .state()
        .get(StateGetRequest {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
        })
        .await?;
    Ok(result.record)
}

pub async fn state_put(
    host: &HostClient,
    namespace: &str,
    key: &str,
    value: Value,
    expected_version: Option<u64>,
) -> Result<u64, PluginFault> {
    let result = host
        .state()
        .put(StatePutRequest {
            namespace: namespace.to_owned(),
            key: key.to_owned(),
            value,
            expected_version,
        })
        .await?;
    Ok(result.version)
}

/// 分页读取全部账号运行投影（不含原始凭据；跨全部平台）
pub async fn list_accounts(
    host: &HostClient,
    provider_filter: Option<&str>,
) -> Result<Vec<AuthRuntimeAccount>, PluginFault> {
    let mut accounts = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = host
            .accounts()
            .list(AuthListRequest {
                provider_id: provider_filter.map(str::to_owned),
                cursor: cursor.clone(),
                limit: 200,
            })
            .await?;
        accounts.extend(page.accounts);
        match page.next_cursor {
            Some(next) if Some(&next) != cursor.as_ref() => cursor = Some(next),
            _ => break,
        }
    }
    Ok(accounts)
}

pub async fn get_runtime_account(
    host: &HostClient,
    account_id: &str,
) -> Result<Option<AuthRuntimeAccount>, PluginFault> {
    match host
        .accounts()
        .get_runtime(AuthGetRequest {
            account_id: account_id.to_owned(),
        })
        .await
    {
        Ok(account) => Ok(Some(account)),
        Err(fault) if fault.code == ErrorCode::Rejected => Ok(None),
        Err(fault) => Err(fault),
    }
}

/// 读取账号原始凭据（仅用于发起受管账号上游查询；绝不写入日志、状态或返回给前端）
pub async fn get_account_credential(
    host: &HostClient,
    account_id: &str,
) -> Result<Option<AuthCredential>, PluginFault> {
    match host
        .credentials()
        .get(AuthGetRequest {
            account_id: account_id.to_owned(),
        })
        .await
    {
        Ok(cred) => Ok(Some(cred)),
        Err(fault) if fault.code == ErrorCode::Rejected => Ok(None),
        Err(fault) => Err(fault),
    }
}

/// 通过账号绑定的受管代理发起 GET 请求（遵守账号出站代理与凭据版本校验，单次响应限制 4 MiB）
pub async fn account_http_get(
    host: &HostClient,
    account_id: &str,
    credential_revision: u64,
    url: &str,
    headers: Vec<(String, Vec<u8>)>,
) -> Result<(u16, Vec<u8>), PluginFault> {
    let response = host
        .http()
        .account(
            AccountHttpRequest {
                account_id: account_id.to_owned(),
                credential_revision,
                request: ManagedHttpRequest {
                    method: "GET".to_owned(),
                    url: url.to_owned(),
                    headers,
                },
            },
            Vec::new(),
        )
        .await?;
    let status = response.status;
    let body = response.body.collect(MAX_UPSTREAM_RESPONSE_BYTES).await?;
    Ok((status, body))
}

/// 经宿主内部 HTTP 分派调用原生批量更新接口启停指定账号，不经过网络回环，使用宿主签发的插件审计身份
pub async fn set_account_enabled(
    host: &HostClient,
    account_id: &str,
    enabled: bool,
) -> Result<(), PluginFault> {
    let body = serde_json::to_vec(&json!({
        "accountIds": [account_id],
        "enabled": enabled,
    }))
    .map_err(|_| {
        PluginFault::new(
            ErrorCode::InvalidInput,
            "failed to encode batch-update body",
        )
    })?;

    let mut response = host
        .admin()
        .dispatch(HttpRequest {
            settings: Value::Null,
            method: "POST".to_owned(),
            uri: "/api/admin/accounts/batch-update".to_owned(),
            version: wire_http::Version::Http11,
            headers: vec![MiddlewareHeader {
                name: "content-type".to_owned(),
                value: b"application/json".to_vec(),
            }],
            timeout_ms: Some(SET_ENABLED_TIMEOUT_MS),
            body: HttpBody::from_bytes(body),
        })
        .await?;

    while let Some(frame) = response.body.read().await? {
        if matches!(frame, HttpFrame::Data(_)) {
            // 排空响应体，避免宿主侧连接残留
        }
    }
    let _ = response.body.close().await;

    if (200..=299).contains(&response.status) {
        Ok(())
    } else {
        Err(PluginFault::new(
            ErrorCode::Fault,
            format!(
                "host batch-update account enabled={enabled} failed with HTTP {}",
                response.status
            ),
        ))
    }
}

/// 在只读快照内流式扫描 `[start_ms, end_ms)`（按请求开始时间）内的请求事实。
/// `account_ref` 为 `None` 时扫描全部账号，由调用方在 `on_fact` 中按账号筛选，避免一次性持有全部结果。
pub async fn scan_usage(
    host: &HostClient,
    account_ref: Option<&str>,
    start_ms: i64,
    end_ms: i64,
    mut on_fact: impl FnMut(UsageRecordFact),
) -> Result<(), PluginFault> {
    if end_ms <= start_ms {
        return Ok(());
    }
    let mut reader = host
        .usage()
        .scan_records(ScanUsageRecords {
            filter: UsageReadFilter {
                records: UsageRecordFilter {
                    start_ms,
                    end_ms,
                    scope: None,
                    provider: None,
                    provider_operation: None,
                    model: None,
                    account_ref: account_ref.map(str::to_owned),
                    client_key_ref: None,
                },
                routing_group_ref: None,
            },
            batch_size: Some(1024),
        })
        .await?;

    let mut saw_complete = false;
    while let Some(batch) = reader.next_batch().await? {
        for item in batch.items {
            if let UsageReadItem::Record(fact) = item {
                on_fact(*fact);
            }
        }
        if batch.complete {
            saw_complete = true;
            break;
        }
    }
    let _ = reader.close().await;
    if !saw_complete {
        return Err(PluginFault::new(
            ErrorCode::Uncertain,
            "usage scan ended before complete=true",
        ));
    }
    Ok(())
}

/// 按请求 ID 查询单条权威用量记录，用于跟进此前处于 Running 状态的在途请求
pub async fn get_usage_record(
    host: &HostClient,
    request_id: &str,
) -> Result<Option<UsageRecord>, PluginFault> {
    match host
        .usage()
        .get_record(GetUsageRecord {
            id: request_id.to_owned(),
            scope: None,
        })
        .await
    {
        Ok(record) => Ok(Some(record)),
        Err(err) if err.kind == "not_found" => Ok(None),
        Err(err) => Err(PluginFault::new(
            ErrorCode::Fault,
            format!("usage.records.get failed: {}", err.kind),
        )),
    }
}

/// 发出固定事件名的结构化诊断日志（仅传安全字段，绝不输出凭据或请求正文）
pub async fn emit_log(
    host: &HostClient,
    event: &str,
    level: LogLevel,
    fields: BTreeMap<String, Value>,
) {
    let _ = host
        .logs()
        .record(LogRequest {
            event: event.to_owned(),
            level,
            fields,
        })
        .await;
}
