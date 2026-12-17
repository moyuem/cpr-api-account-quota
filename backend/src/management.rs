use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::management::{
        ManagementPage, ManagementRegistration, ManagementRequest, ManagementResource,
        ManagementResponse, ManagementRoute,
    },
    client::{TypedCall, TypedReply},
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    engine::{QuotaEngine, ReconcileOptions, UpdatePolicyInput},
    model::ResetReason,
};

const JSON_CONTENT_TYPE: &str = "application/json";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResetAccountBody {
    account_id: String,
    #[serde(default = "default_true")]
    reenable: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncAccountsBody {
    account_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToggleAccountBody {
    account_id: String,
    enabled: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProbeAccountBody {
    account_id: String,
}

const fn default_true() -> bool {
    true
}

#[must_use]
pub fn registration() -> ManagementRegistration {
    ManagementRegistration {
        routes: vec![
            ManagementRoute {
                method: "GET".to_owned(),
                path: "api/overview".to_owned(),
                request_content_types: Vec::new(),
                response_content_types: vec![JSON_CONTENT_TYPE.to_owned()],
            },
            ManagementRoute {
                method: "POST".to_owned(),
                path: "api/accounts/policy".to_owned(),
                request_content_types: vec![JSON_CONTENT_TYPE.to_owned()],
                response_content_types: vec![JSON_CONTENT_TYPE.to_owned()],
            },
            ManagementRoute {
                method: "POST".to_owned(),
                path: "api/accounts/reset".to_owned(),
                request_content_types: vec![JSON_CONTENT_TYPE.to_owned()],
                response_content_types: vec![JSON_CONTENT_TYPE.to_owned()],
            },
            ManagementRoute {
                method: "POST".to_owned(),
                path: "api/accounts/sync".to_owned(),
                request_content_types: vec![JSON_CONTENT_TYPE.to_owned()],
                response_content_types: vec![JSON_CONTENT_TYPE.to_owned()],
            },
            ManagementRoute {
                method: "POST".to_owned(),
                path: "api/accounts/toggle".to_owned(),
                request_content_types: vec![JSON_CONTENT_TYPE.to_owned()],
                response_content_types: vec![JSON_CONTENT_TYPE.to_owned()],
            },
            ManagementRoute {
                method: "POST".to_owned(),
                path: "api/accounts/probe".to_owned(),
                request_content_types: vec![JSON_CONTENT_TYPE.to_owned()],
                response_content_types: vec![JSON_CONTENT_TYPE.to_owned()],
            },
        ],
        resources: vec![
            ManagementResource {
                path: "assets/icon.svg".to_owned(),
                public: false,
            },
            ManagementResource {
                path: "web/index.html".to_owned(),
                public: false,
            },
            ManagementResource {
                path: "web/assets/app.js".to_owned(),
                public: false,
            },
            ManagementResource {
                path: "web/assets/app.css".to_owned(),
                public: false,
            },
        ],
        pages: vec![ManagementPage {
            id: "quotas".to_owned(),
            title: "API 账号额度".to_owned(),
            description: Some(
                "管理全平台 API Key 账号的金额、Token 与请求数上限，支持自定义首周期、触顶自动停用与上游余额/倍率探测"
                    .to_owned(),
            ),
            entry: "web/index.html".to_owned(),
            icon: Some("assets/icon.svg".to_owned()),
        }],
        callbacks: Vec::new(),
    }
}

pub async fn handle(
    engine: &QuotaEngine,
    call: TypedCall<ManagementRequest>,
) -> Result<TypedReply<ManagementResponse>, PluginFault> {
    let TypedCall {
        request,
        payload,
        host,
        ..
    } = call;

    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "api/overview") => {
            let provider = parse_query_param(&request.query, "provider");
            match engine.get_overview(&host, provider.as_deref()).await {
                Ok(data) => json_reply(200, &data),
                Err(fault) => fault_reply(&fault),
            }
        }
        ("POST", "api/accounts/policy") => {
            match serde_json::from_slice::<UpdatePolicyInput>(&payload) {
                Ok(body) => match engine.update_policy(&host, body).await {
                    Ok(account) => json_reply(200, &json!({ "account": account })),
                    Err(fault) => fault_reply(&fault),
                },
                Err(_) => json_reply(400, &json!({ "error": "请求参数格式无效" })),
            }
        }
        ("POST", "api/accounts/reset") => {
            match serde_json::from_slice::<ResetAccountBody>(&payload) {
                Ok(body) => match engine
                    .reset_account(
                        &host,
                        &body.account_id,
                        ResetReason::ManualPlugin,
                        body.reenable,
                    )
                    .await
                {
                    Ok(account) => json_reply(200, &json!({ "account": account })),
                    Err(fault) => fault_reply(&fault),
                },
                Err(_) => json_reply(400, &json!({ "error": "重置请求参数无效" })),
            }
        }
        ("POST", "api/accounts/sync") => {
            let body: SyncAccountsBody = if payload.is_empty() {
                SyncAccountsBody::default()
            } else {
                match serde_json::from_slice(&payload) {
                    Ok(parsed) => parsed,
                    Err(_) => return json_reply(400, &json!({ "error": "对账请求参数无效" })),
                }
            };
            // 单账号同步只串行化该账号；全量同步不含上游探测，遇维护对账进行中返回 409
            let result = match body.account_id.as_deref() {
                Some(account_id) => engine.reconcile_account(&host, account_id).await,
                None => {
                    engine
                        .handle_reconcile(&host, ReconcileOptions::ON_DEMAND)
                        .await
                }
            };
            match result {
                Ok(report) => json_reply(200, &json!({ "report": report })),
                Err(fault) => fault_reply(&fault),
            }
        }
        ("POST", "api/accounts/toggle") => {
            match serde_json::from_slice::<ToggleAccountBody>(&payload) {
                Ok(body) => match engine
                    .toggle_account_enabled(&host, &body.account_id, body.enabled)
                    .await
                {
                    Ok(account) => json_reply(200, &json!({ "account": account })),
                    Err(fault) => fault_reply(&fault),
                },
                Err(_) => json_reply(400, &json!({ "error": "启停请求参数无效" })),
            }
        }
        ("POST", "api/accounts/probe") => {
            match serde_json::from_slice::<ProbeAccountBody>(&payload) {
                Ok(body) => match engine.probe_account(&host, &body.account_id).await {
                    Ok(account) => json_reply(200, &json!({ "account": account })),
                    Err(fault) => fault_reply(&fault),
                },
                Err(_) => json_reply(400, &json!({ "error": "上游探测请求参数无效" })),
            }
        }
        _ => json_reply(404, &json!({ "error": "未找到管理路由" })),
    }
}

fn json_reply<T: Serialize>(
    status: u16,
    body: &T,
) -> Result<TypedReply<ManagementResponse>, PluginFault> {
    let payload = serde_json::to_vec(body)
        .map_err(|_| PluginFault::new(ErrorCode::Fault, "failed to encode management JSON"))?;
    Ok(TypedReply::new(ManagementResponse {
        status,
        content_type: JSON_CONTENT_TYPE.to_owned(),
        headers: Vec::new(),
    })
    .with_payload(payload))
}

fn fault_reply(fault: &PluginFault) -> Result<TypedReply<ManagementResponse>, PluginFault> {
    let status = match fault.code {
        ErrorCode::InvalidInput => 400,
        ErrorCode::PermissionDenied => 403,
        ErrorCode::Rejected => 404,
        ErrorCode::Conflict => 409,
        ErrorCode::Timeout => 504,
        _ => 500,
    };
    json_reply(status, &json!({ "error": fault.message }))
}

fn parse_query_param(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| percent_decode(k) == key)
        .map(|(_, v)| percent_decode(v).trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// 解码 `application/x-www-form-urlencoded` 查询值；非法转义按原样保留
fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                        continue;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_params_are_percent_decoded() {
        assert_eq!(
            parse_query_param("provider=open%61i&x=1", "provider").as_deref(),
            Some("openai")
        );
        assert_eq!(parse_query_param("provider=", "provider"), None);
        assert_eq!(parse_query_param("a=%zz", "a").as_deref(), Some("%zz"));
        assert_eq!(parse_query_param("a=%4", "a").as_deref(), Some("%4"));
    }
}
