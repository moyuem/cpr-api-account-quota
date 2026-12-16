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
    model::ResetReason,
    service::{QuotaEngine, UpdatePolicyInput},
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
                "管理全平台 API Key 账号的 USD 费用、Token 与请求数上限，支持触顶自动停用与一键重置"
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
            match engine
                .handle_reconcile(&host, body.account_id.as_deref())
                .await
            {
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
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
            && !v.trim().is_empty()
        {
            return Some(v.trim().to_owned());
        }
    }
    None
}
