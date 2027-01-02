use gateway_plugin_sdk::{
    ErrorCode, PluginFault,
    call::management::{
        ManagementPage, ManagementRegistration, ManagementRequest, ManagementResource,
        ManagementResponse, ManagementRoute,
    },
    client::{TypedCall, TypedReply},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;

use crate::{
    engine::{AccountQuotaView, QuotaEngine, ReconcileOptions, UpdatePolicyInput},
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

fn json_route(method: &str, path: &str) -> ManagementRoute {
    ManagementRoute {
        method: method.to_owned(),
        path: path.to_owned(),
        request_content_types: if method == "POST" {
            vec![JSON_CONTENT_TYPE.to_owned()]
        } else {
            Vec::new()
        },
        response_content_types: vec![JSON_CONTENT_TYPE.to_owned()],
    }
}

fn resource(path: &str) -> ManagementResource {
    ManagementResource {
        path: path.to_owned(),
        public: false,
    }
}

#[must_use]
pub fn registration() -> ManagementRegistration {
    ManagementRegistration {
        routes: vec![
            json_route("GET", "api/overview"),
            json_route("POST", "api/accounts/policy"),
            json_route("POST", "api/accounts/reset"),
            json_route("POST", "api/accounts/sync"),
            json_route("POST", "api/accounts/toggle"),
            json_route("POST", "api/accounts/probe"),
        ],
        resources: vec![
            resource("assets/icon.svg"),
            resource("web/index.html"),
            resource("web/assets/app.js"),
            resource("web/assets/app.css"),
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
            reply_result(engine.get_overview(&host, provider.as_deref()).await)
        }
        ("POST", "api/accounts/policy") => {
            let Ok(body) = parse_json_body::<UpdatePolicyInput>(&payload) else {
                return bad_request("请求参数格式无效");
            };
            reply_account(engine.update_policy(&host, body).await)
        }
        ("POST", "api/accounts/reset") => {
            let Ok(body) = parse_json_body::<ResetAccountBody>(&payload) else {
                return bad_request("重置请求参数无效");
            };
            reply_account(
                engine
                    .reset_account(
                        &host,
                        &body.account_id,
                        ResetReason::ManualPlugin,
                        body.reenable,
                    )
                    .await,
            )
        }
        ("POST", "api/accounts/sync") => {
            let body: SyncAccountsBody = if payload.is_empty() {
                SyncAccountsBody::default()
            } else if let Ok(parsed) = parse_json_body(&payload) {
                parsed
            } else {
                return bad_request("对账请求参数无效");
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
            let Ok(body) = parse_json_body::<ToggleAccountBody>(&payload) else {
                return bad_request("启停请求参数无效");
            };
            reply_account(
                engine
                    .toggle_account_enabled(&host, &body.account_id, body.enabled)
                    .await,
            )
        }
        ("POST", "api/accounts/probe") => {
            let Ok(body) = parse_json_body::<ProbeAccountBody>(&payload) else {
                return bad_request("上游探测请求参数无效");
            };
            reply_account(engine.probe_account(&host, &body.account_id).await)
        }
        _ => json_reply(404, &json!({ "error": "未找到管理路由" })),
    }
}

fn parse_json_body<T: DeserializeOwned>(payload: &[u8]) -> Result<T, serde_json::Error> {
    serde_json::from_slice(payload)
}

fn bad_request(message: &str) -> Result<TypedReply<ManagementResponse>, PluginFault> {
    json_reply(400, &json!({ "error": message }))
}

fn reply_result<T: Serialize>(
    result: Result<T, PluginFault>,
) -> Result<TypedReply<ManagementResponse>, PluginFault> {
    match result {
        Ok(data) => json_reply(200, &data),
        Err(fault) => fault_reply(&fault),
    }
}

fn reply_account(
    result: Result<AccountQuotaView, PluginFault>,
) -> Result<TypedReply<ManagementResponse>, PluginFault> {
    match result {
        Ok(account) => json_reply(200, &json!({ "account": account })),
        Err(fault) => fault_reply(&fault),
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
