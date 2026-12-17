use std::collections::BTreeMap;

use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::{
        host::{
            self, AccountHttpRequest, AuthCredential, AuthGetRequest, AuthListRequest,
            AuthListResult, AuthRuntimeAccount, HttpRequest as ManagedHttpRequest, LogLevel,
            LogRequest, StateDeleteRequest, StateDeleteResult, StateGetRequest, StateGetResult,
            StatePutRequest, StatePutResult, StateRecord,
        },
        middleware::{MiddlewareHeader, http as wire_http},
        services::usage::{
            GetRecord, GetUsageRecord, ScanUsageRecords, UsageReadFilter, UsageReadItem,
            UsageRecord, UsageRecordFact, UsageRecordFilter,
        },
    },
    client::{HostClient, HttpBody, HttpFrame, HttpRequest, SessionError},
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
    let params = serde_json::to_value(StateGetRequest {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    })
    .map_err(|_| PluginFault::new(ErrorCode::InvalidInput, "failed to encode state.get"))?;
    let reply = host
        .call(host::STATE_GET, params, Vec::new())
        .await
        .map_err(SessionError::into_plugin_fault)?;
    let parsed: StateGetResult = serde_json::from_value(reply.result)
        .map_err(|_| PluginFault::new(ErrorCode::InvalidInput, "invalid state.get result"))?;
    Ok(parsed.record)
}

pub async fn state_put(
    host: &HostClient,
    namespace: &str,
    key: &str,
    value: Value,
    expected_version: Option<u64>,
) -> Result<u64, PluginFault> {
    let params = serde_json::to_value(StatePutRequest {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
        value,
        expected_version,
    })
    .map_err(|_| PluginFault::new(ErrorCode::InvalidInput, "failed to encode state.put"))?;
    let reply = host
        .call(host::STATE_PUT, params, Vec::new())
        .await
        .map_err(SessionError::into_plugin_fault)?;
    let parsed: StatePutResult = serde_json::from_value(reply.result)
        .map_err(|_| PluginFault::new(ErrorCode::InvalidInput, "invalid state.put result"))?;
    Ok(parsed.version)
}

pub async fn state_delete(
    host: &HostClient,
    namespace: &str,
    key: &str,
    expected_version: u64,
) -> Result<bool, PluginFault> {
    let params = serde_json::to_value(StateDeleteRequest {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
        expected_version,
    })
    .map_err(|_| PluginFault::new(ErrorCode::InvalidInput, "failed to encode state.delete"))?;
    let reply = host
        .call(host::STATE_DELETE, params, Vec::new())
        .await
        .map_err(SessionError::into_plugin_fault)?;
    let parsed: StateDeleteResult = serde_json::from_value(reply.result)
        .map_err(|_| PluginFault::new(ErrorCode::InvalidInput, "invalid state.delete result"))?;
    Ok(parsed.deleted)
}

/// 分页读取全部账号运行投影（不含原始凭据；跨 openai / xai / antigravity）
pub async fn list_accounts(
    host: &HostClient,
    provider_filter: Option<&str>,
) -> Result<Vec<AuthRuntimeAccount>, PluginFault> {
    let mut accounts = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let payload = serde_json::to_vec(&AuthListRequest {
            provider_id: provider_filter.map(str::to_owned),
            cursor: cursor.clone(),
            limit: 200,
        })
        .map_err(|_| PluginFault::new(ErrorCode::InvalidInput, "failed to encode auth.list"))?;
        let reply = host
            .call(host::AUTH_LIST, json!({}), payload)
            .await
            .map_err(SessionError::into_plugin_fault)?;
        let page: AuthListResult = serde_json::from_slice(&reply.payload)
            .map_err(|_| PluginFault::new(ErrorCode::InvalidInput, "invalid auth.list payload"))?;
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
    let payload = serde_json::to_vec(&AuthGetRequest {
        account_id: account_id.to_owned(),
    })
    .map_err(|_| PluginFault::new(ErrorCode::InvalidInput, "failed to encode auth.get_runtime"))?;
    match host.call(host::AUTH_GET_RUNTIME, json!({}), payload).await {
        Ok(reply) => {
            let account: AuthRuntimeAccount =
                serde_json::from_slice(&reply.payload).map_err(|_| {
                    PluginFault::new(ErrorCode::InvalidInput, "invalid auth.get_runtime payload")
                })?;
            Ok(Some(account))
        }
        Err(SessionError::Remote(fault)) if fault.code == ErrorCode::Rejected => Ok(None),
        Err(err) => Err(err.into_plugin_fault()),
    }
}

/// 读取账号原始凭据（仅用于发起受管账号上游查询；绝不写入日志、状态或返回给前端）
pub async fn get_account_credential(
    host: &HostClient,
    account_id: &str,
) -> Result<Option<AuthCredential>, PluginFault> {
    let payload = serde_json::to_vec(&AuthGetRequest {
        account_id: account_id.to_owned(),
    })
    .map_err(|_| PluginFault::new(ErrorCode::InvalidInput, "failed to encode auth.get"))?;
    match host.call(host::AUTH_GET, json!({}), payload).await {
        Ok(reply) => {
            let cred: AuthCredential = serde_json::from_slice(&reply.payload).map_err(|_| {
                PluginFault::new(ErrorCode::InvalidInput, "invalid auth.get payload")
            })?;
            Ok(Some(cred))
        }
        Err(SessionError::Remote(fault)) if fault.code == ErrorCode::Rejected => Ok(None),
        Err(err) => Err(err.into_plugin_fault()),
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
        .account_http(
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
        .dispatch_http(HttpRequest {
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

    let mut collected = Vec::new();
    while let Some(frame) = response.body.read().await? {
        if let HttpFrame::Data(chunk) = frame
            && collected.len() < 4096
        {
            let take = chunk.len().min(4096 - collected.len());
            collected.extend_from_slice(&chunk[..take]);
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
        .scan_usage_records(ScanUsageRecords {
            filter: UsageReadFilter {
                records: UsageRecordFilter {
                    start_ms,
                    end_ms,
                    provider: None,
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
        .service::<GetRecord>(GetUsageRecord {
            id: request_id.to_owned(),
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
    let Ok(params) = serde_json::to_value(LogRequest {
        event: event.to_owned(),
        level,
        fields,
    }) else {
        return;
    };
    let _ = host.call(host::LOG, params, Vec::new()).await;
}
