use std::collections::BTreeMap;

use cpr_api_account_quota::{PLUGIN_ID, config::PluginConfig, manifest, plugin_with_config};
use gateway_plugin_sdk::{
    CallContext, ErrorCode, Frame, Handshake, Message, PROTOCOL_VERSION, PluginFault, SendState,
    Stage,
    call::{
        host::{
            self, AuthGetRequest, AuthListResult, AuthRuntimeAccount, LogResult, StateGetRequest,
            StateGetResult, StatePutRequest, StatePutResult, StateRecord,
        },
        management::{
            CommandInvocation, CommandRegistration, CommandResult, CommandValue,
            ManagementRegistration, ManagementRequest, ManagementResponse,
        },
        middleware::http as wire_http,
        observation::{
            Event, RequestCompleted, RequestCost, RequestCostSource, RequestCostStatus,
            RequestMoney, RequestOutcome, RequestTerminal, RequestUsage,
        },
        policy::{
            AccountScheduleCandidate, AccountScheduleDecision, AccountScheduleRequest,
            AccountScheduleRole,
        },
        registration::Registration,
        services::usage::{RECORDS_SCAN, UsageReadBatch, UsageReadObservation, UsageReadOpened},
    },
    client::{PluginSession, SessionConfig, read_frame, write_frame},
};
use serde_json::{Value, json};
use tokio::io::{ReadHalf, WriteHalf};

struct MockHost {
    reader: ReadHalf<tokio::io::DuplexStream>,
    writer: WriteHalf<tokio::io::DuplexStream>,
    next_call_id: u64,
    accounts: BTreeMap<String, AuthRuntimeAccount>,
    state: BTreeMap<(String, String), (Value, u64)>,
    batch_updates: Vec<(Vec<String>, bool)>,
    logs: Vec<String>,
}

impl MockHost {
    async fn start(config: PluginConfig) -> (Self, tokio::task::JoinHandle<()>) {
        let (host_stream, plugin_stream) = tokio::io::duplex(256 * 1024);
        let (host_read, host_write) = tokio::io::split(host_stream);
        let (plugin_read, plugin_write) = tokio::io::split(plugin_stream);

        let manifest = manifest().expect("author manifest must validate");
        let contributes = manifest.contributes.clone();
        let plugin = plugin_with_config(config).expect("plugin must compose");

        let plugin_task = tokio::spawn(async move {
            let session =
                PluginSession::accept(plugin_read, plugin_write, SessionConfig::default())
                    .await
                    .expect("accept handshake");
            let _ = session.run(plugin).await;
        });

        let mut host = Self {
            reader: host_read,
            writer: host_write,
            next_call_id: 1,
            accounts: BTreeMap::new(),
            state: BTreeMap::new(),
            batch_updates: Vec::new(),
            logs: Vec::new(),
        };

        let hello = Frame::control(Message::Hello {
            handshake: Handshake {
                protocol_version: PROTOCOL_VERSION,
                artifact_sha256: "a".repeat(64),
                plugin_id: PLUGIN_ID.to_owned(),
                instance_id: "inst_test".to_owned(),
                generation: 1,
                incarnation: "inc_1".to_owned(),
                configuration: json!({}),
                contributes,
            },
        });
        write_frame(&mut host.writer, &hello).await.unwrap();
        let ready = read_frame(&mut host.reader).await.unwrap();
        assert!(matches!(ready.message, Message::Ready { .. }));

        (host, plugin_task)
    }

    fn insert_account(&mut self, id: &str, provider: &str, auth_kind: &str, enabled: bool) {
        self.accounts.insert(
            id.to_owned(),
            AuthRuntimeAccount {
                account_id: id.to_owned(),
                provider_id: provider.to_owned(),
                credential_revision: 1,
                name: format!("{provider}-{id}"),
                email: None,
                upstream_user_id: None,
                upstream_account_id: None,
                plan_type: None,
                authentication_kind: auth_kind.to_owned(),
                enabled,
                credential_state: "active".to_owned(),
                has_refresh_token: false,
                access_token_expires_at_ms: None,
                next_refresh_at_ms: None,
            },
        );
    }

    async fn call(
        &mut self,
        method: &str,
        stage: Stage,
        params: Value,
        payload: Vec<u8>,
    ) -> (Value, Vec<u8>) {
        let id = self.next_call_id;
        self.next_call_id += 2;
        let frame = Frame {
            message: Message::Call {
                id,
                method: method.to_owned(),
                context: CallContext {
                    request: None,
                    call_id: id,
                    instance_id: "inst_test".to_owned(),
                    generation: 1,
                    incarnation: "inc_1".to_owned(),
                    stage,
                    timeout_ms: 2_000,
                    resource_stream: false,
                    resource_scope_id: format!("scope_{id}"),
                    request_id: None,
                    attempt_id: None,
                    account_id: None,
                    credential_revision: None,
                },
                params,
            },
            payload,
        };
        write_frame(&mut self.writer, &frame).await.unwrap();

        loop {
            let incoming = read_frame(&mut self.reader).await.unwrap();
            match incoming.message {
                Message::Result {
                    id: reply_id,
                    result,
                } if reply_id == id => {
                    return (result, incoming.payload);
                }
                Message::Error {
                    id: reply_id,
                    error,
                } if reply_id == id => {
                    panic!("unexpected plugin error for {method}: {error:?}");
                }
                Message::Callback {
                    id: cb_id,
                    method: cb_method,
                    params: cb_params,
                    ..
                } => {
                    self.handle_callback(cb_id, &cb_method, cb_params, incoming.payload)
                        .await;
                }
                Message::CallbackConsumed { .. } | Message::Suspend { .. } => {}
                Message::Resume { id: call_id, epoch } => {
                    write_frame(
                        &mut self.writer,
                        &Frame::control(Message::Resumed { id: call_id, epoch }),
                    )
                    .await
                    .unwrap();
                }
                other => panic!("unexpected frame during {method}: {other:?}"),
            }
        }
    }

    async fn handle_callback(&mut self, cb_id: u64, method: &str, params: Value, payload: Vec<u8>) {
        let reply = match method {
            host::STATE_GET => {
                let req: StateGetRequest = serde_json::from_value(params).unwrap();
                let record = self
                    .state
                    .get(&(req.namespace, req.key))
                    .map(|(value, version)| StateRecord {
                        value: value.clone(),
                        version: *version,
                        schema_version: 1,
                    });
                Frame {
                    message: Message::Result {
                        id: cb_id,
                        result: serde_json::to_value(StateGetResult { record }).unwrap(),
                    },
                    payload: Vec::new(),
                }
            }
            host::STATE_PUT => {
                let req: StatePutRequest = serde_json::from_value(params).unwrap();
                let key = (req.namespace, req.key);
                let current_version = self.state.get(&key).map(|(_, v)| *v);
                if current_version != req.expected_version {
                    Frame::control(Message::Error {
                        id: cb_id,
                        error: PluginFault::new(ErrorCode::Conflict, "version mismatch"),
                    })
                } else {
                    let next_version = current_version.unwrap_or(0) + 1;
                    self.state.insert(key, (req.value, next_version));
                    Frame {
                        message: Message::Result {
                            id: cb_id,
                            result: serde_json::to_value(StatePutResult {
                                version: next_version,
                            })
                            .unwrap(),
                        },
                        payload: Vec::new(),
                    }
                }
            }
            host::AUTH_LIST => {
                let list = AuthListResult {
                    accounts: self.accounts.values().cloned().collect(),
                    next_cursor: None,
                };
                Frame {
                    message: Message::Result {
                        id: cb_id,
                        result: json!({}),
                    },
                    payload: serde_json::to_vec(&list).unwrap(),
                }
            }
            host::AUTH_GET_RUNTIME => {
                let req: AuthGetRequest = serde_json::from_slice(&payload).unwrap();
                match self.accounts.get(&req.account_id) {
                    Some(account) => Frame {
                        message: Message::Result {
                            id: cb_id,
                            result: json!({}),
                        },
                        payload: serde_json::to_vec(account).unwrap(),
                    },
                    None => Frame::control(Message::Error {
                        id: cb_id,
                        error: PluginFault::new(ErrorCode::Rejected, "not found"),
                    }),
                }
            }
            wire_http::DISPATCH_METHOD => {
                let req: wire_http::Request = serde_json::from_value(params).unwrap();
                assert_eq!(req.method, "POST");
                assert_eq!(req.uri, "/api/admin/accounts/batch-update");
                let body: Value = serde_json::from_slice(&payload).unwrap();
                let ids: Vec<String> = body["accountIds"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_owned())
                    .collect();
                let enabled = body["enabled"].as_bool().unwrap();
                for id in &ids {
                    if let Some(acc) = self.accounts.get_mut(id) {
                        acc.enabled = enabled;
                    }
                }
                self.batch_updates.push((ids, enabled));
                let response = wire_http::Response {
                    status: 200,
                    version: wire_http::Version::Http11,
                    headers: Vec::new(),
                    body: wire_http::Body::Empty,
                    response: None,
                    session: false,
                };
                Frame {
                    message: Message::Result {
                        id: cb_id,
                        result: serde_json::to_value(response).unwrap(),
                    },
                    payload: Vec::new(),
                }
            }
            RECORDS_SCAN => {
                let opened = UsageReadOpened {
                    reader: None,
                    batch: UsageReadBatch {
                        observation: UsageReadObservation {
                            generated_at_ms: 0,
                            analytics: None,
                            total_groups: None,
                        },
                        items: Vec::new(),
                        complete: true,
                    },
                };
                Frame {
                    message: Message::Result {
                        id: cb_id,
                        result: json!({}),
                    },
                    payload: serde_json::to_vec(&opened).unwrap(),
                }
            }
            host::LOG => {
                if let Some(ev) = params.get("event").and_then(Value::as_str) {
                    self.logs.push(ev.to_owned());
                }
                Frame {
                    message: Message::Result {
                        id: cb_id,
                        result: serde_json::to_value(LogResult { recorded: true }).unwrap(),
                    },
                    payload: Vec::new(),
                }
            }
            other => panic!("unhandled mock host callback: {other}"),
        };
        write_frame(&mut self.writer, &reply).await.unwrap();
    }

    async fn shutdown(mut self, task: tokio::task::JoinHandle<()>) {
        let _ = write_frame(&mut self.writer, &Frame::control(Message::Shutdown)).await;
        let _ = task.await;
    }
}

#[test]
fn author_manifest_and_default_config_are_valid() {
    let parsed = manifest().expect("plugin.json must pass SDK manifest normalization");
    assert_eq!(parsed.plugin_id().unwrap(), PLUGIN_ID);
    assert!(parsed.package.is_none());
    assert_eq!(parsed.state.len(), 1);
    assert_eq!(parsed.state[0].namespace, "account_quotas");

    // 验证配置 schema 的默认值都能被 PluginConfig 正常解析
    let raw: Value =
        serde_json::from_slice(cpr_api_account_quota::manifest::AUTHOR_MANIFEST_BYTES).unwrap();
    let mut defaults = serde_json::Map::new();
    for (key, prop) in raw["configurationSchema"]["properties"]
        .as_object()
        .unwrap()
    {
        if let Some(def) = prop.get("default") {
            defaults.insert(key.clone(), def.clone());
        }
    }
    let config = PluginConfig::from_handshake_value(&Value::Object(defaults))
        .expect("schema defaults must parse cleanly");
    assert!(config.auto_disable_on_limit);
    assert!(config.auto_reset_on_native_reenable);
}

#[tokio::test]
async fn end_to_end_quota_limit_auto_disable_and_reset_flows() {
    let (mut host, task) = MockHost::start(PluginConfig::default()).await;
    host.insert_account("acct_api_1", "openai", "api_key", true);
    host.insert_account("acct_oauth_1", "openai", "oauth", true);

    // 1. 注册检查
    let (reg_res, _) = host
        .call(
            "plugin.register",
            Stage::Registration,
            json!({}),
            Vec::new(),
        )
        .await;
    let reg: Registration = serde_json::from_value(reg_res).unwrap();
    assert_eq!(reg.contributes, manifest().unwrap().contributes);

    let (_, mgmt_reg_bytes) = host
        .call(
            "management.register",
            Stage::Registration,
            json!({}),
            Vec::new(),
        )
        .await;
    let mgmt_reg: ManagementRegistration = serde_json::from_slice(&mgmt_reg_bytes).unwrap();
    assert_eq!(mgmt_reg.pages.len(), 1);
    assert_eq!(mgmt_reg.routes.len(), 5);

    let (_, cli_reg_bytes) = host
        .call(
            "command_line.register",
            Stage::Registration,
            json!({}),
            Vec::new(),
        )
        .await;
    let cli_reg: CommandRegistration = serde_json::from_slice(&cli_reg_bytes).unwrap();
    assert_eq!(cli_reg.commands.len(), 4);

    // 2. 管理路由为 API 账号配置 $1.00 限额
    let policy_payload = serde_json::to_vec(&json!({
        "accountId": "acct_api_1",
        "policyMode": "custom",
        "cycle": "manual",
        "maxCostUsd": "1.0"
    }))
    .unwrap();
    let (res, body) = host
        .call(
            "management.handle",
            Stage::Management,
            serde_json::to_value(ManagementRequest {
                method: "POST".into(),
                path: "api/accounts/policy".into(),
                query: String::new(),
                content_type: Some("application/json".into()),
                headers: Vec::new(),
            })
            .unwrap(),
            policy_payload,
        )
        .await;
    let mgmt_resp: ManagementResponse = serde_json::from_value(res).unwrap();
    assert_eq!(mgmt_resp.status, 200);
    let body_json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body_json["account"]["policyMode"], "custom");

    // 3. 收到 $0.60 请求完成事件 -> 尚未触顶，调度放行
    let now_ms = cpr_api_account_quota::service::now_utc_ms() as u64 + 100;
    let _ = host
        .call(
            "observer.observe",
            Stage::Observation,
            serde_json::to_value(Event::RequestCompleted(Box::new(sample_completed(
                "req_1",
                "acct_api_1",
                now_ms,
                "0.60",
                1000,
            ))))
            .unwrap(),
            Vec::new(),
        )
        .await;

    let (sched_res, _) = host
        .call(
            "policy.schedule_account",
            Stage::Scheduling,
            serde_json::to_value(sample_schedule_req(&["acct_api_1", "acct_oauth_1"])).unwrap(),
            Vec::new(),
        )
        .await;
    let decision: AccountScheduleDecision = serde_json::from_value(sched_res).unwrap();
    assert_eq!(decision, AccountScheduleDecision::Delegate);
    assert!(host.accounts["acct_api_1"].enabled);

    // 4. 再收到 $0.50 请求 -> 累计 $1.10 >= $1.00，触发双保险：原生停用 + 调度过滤
    let _ = host
        .call(
            "observer.observe",
            Stage::Observation,
            serde_json::to_value(Event::RequestCompleted(Box::new(sample_completed(
                "req_2",
                "acct_api_1",
                now_ms + 10,
                "0.50",
                800,
            ))))
            .unwrap(),
            Vec::new(),
        )
        .await;
    assert!(!host.accounts["acct_api_1"].enabled);
    assert_eq!(
        host.batch_updates.last(),
        Some(&(vec!["acct_api_1".to_owned()], false))
    );

    let (sched_res2, _) = host
        .call(
            "policy.schedule_account",
            Stage::Scheduling,
            serde_json::to_value(sample_schedule_req(&["acct_api_1", "acct_oauth_1"])).unwrap(),
            Vec::new(),
        )
        .await;
    let decision2: AccountScheduleDecision = serde_json::from_value(sched_res2).unwrap();
    assert_eq!(
        decision2,
        AccountScheduleDecision::DelegateFiltered {
            exclude_account_ids: vec!["acct_api_1".to_owned()],
        }
    );

    // 5. CLI 重置额度并同步重新启用账号
    let (_, cli_bytes) = host
        .call(
            "command_line.execute",
            Stage::CommandLine,
            json!({}),
            serde_json::to_vec(&CommandInvocation {
                name: "reset".into(),
                arguments: BTreeMap::from([
                    (
                        "account-id".into(),
                        CommandValue::String("acct_api_1".into()),
                    ),
                    ("reenable".into(), CommandValue::Bool(true)),
                ]),
            })
            .unwrap(),
        )
        .await;
    let cli_res: CommandResult = serde_json::from_slice(&cli_bytes).unwrap();
    assert_eq!(cli_res.exit_code, 0);
    assert!(host.accounts["acct_api_1"].enabled);

    // 重置后调度立即恢复放行
    let (sched_res3, _) = host
        .call(
            "policy.schedule_account",
            Stage::Scheduling,
            serde_json::to_value(sample_schedule_req(&["acct_api_1", "acct_oauth_1"])).unwrap(),
            Vec::new(),
        )
        .await;
    let decision3: AccountScheduleDecision = serde_json::from_value(sched_res3).unwrap();
    assert_eq!(decision3, AccountScheduleDecision::Delegate);

    // 6. 验证 OAuth 账号会被管理策略接口拒绝
    let oauth_payload = serde_json::to_vec(&json!({
        "accountId": "acct_oauth_1",
        "policyMode": "custom",
        "cycle": "manual",
        "maxCostUsd": "5.0"
    }))
    .unwrap();
    let (oauth_res, _) = host
        .call(
            "management.handle",
            Stage::Management,
            serde_json::to_value(ManagementRequest {
                method: "POST".into(),
                path: "api/accounts/policy".into(),
                query: String::new(),
                content_type: Some("application/json".into()),
                headers: Vec::new(),
            })
            .unwrap(),
            oauth_payload,
        )
        .await;
    let oauth_mgmt: ManagementResponse = serde_json::from_value(oauth_res).unwrap();
    assert_eq!(oauth_mgmt.status, 400);

    // 7. 再次触顶后，模拟管理员在原生「账号管理 -> 更多操作」点「启用/重置状态」，由 reconcile 自动清零额度
    let now_ms2 = cpr_api_account_quota::service::now_utc_ms() as u64 + 100;
    let _ = host
        .call(
            "observer.observe",
            Stage::Observation,
            serde_json::to_value(Event::RequestCompleted(Box::new(sample_completed(
                "req_3",
                "acct_api_1",
                now_ms2,
                "1.20",
                2000,
            ))))
            .unwrap(),
            Vec::new(),
        )
        .await;
    assert!(!host.accounts["acct_api_1"].enabled);

    // 把 autoDisabledAtMs 往前拨过 2 秒宽限期，再模拟原生管理端将其置为 enabled=true
    if let Some((val, _)) = host
        .state
        .get_mut(&("account_quotas".to_owned(), "acct_api_1".to_owned()))
    {
        val["autoDisabledAtMs"] = json!(1_i64);
    }
    host.accounts.get_mut("acct_api_1").unwrap().enabled = true;

    let _ = host
        .call(
            "plugin.reconcile",
            Stage::Maintenance,
            json!({}),
            Vec::new(),
        )
        .await;

    let (ov_res, ov_body) = host
        .call(
            "management.handle",
            Stage::Management,
            serde_json::to_value(ManagementRequest {
                method: "GET".into(),
                path: "api/overview".into(),
                query: String::new(),
                content_type: None,
                headers: Vec::new(),
            })
            .unwrap(),
            Vec::new(),
        )
        .await;
    let ov_mgmt: ManagementResponse = serde_json::from_value(ov_res).unwrap();
    assert_eq!(ov_mgmt.status, 200);
    let ov_json: Value = serde_json::from_slice(&ov_body).unwrap();
    let api_row = &ov_json["accounts"][0];
    assert_eq!(api_row["accountId"], "acct_api_1");
    assert_eq!(api_row["exceeded"], false);
    assert_eq!(api_row["usedCostUsd"], "0");
    assert_eq!(api_row["lastResetReason"], "native_reenable");

    host.shutdown(task).await;
}

fn sample_completed(
    request_id: &str,
    account_id: &str,
    completed_at_ms: u64,
    cost_usd: &str,
    total_tokens: u64,
) -> RequestCompleted {
    RequestCompleted {
        event_id: format!("ev_{request_id}"),
        request_id: request_id.to_owned(),
        config_revision: 1,
        operation: "generate".to_owned(),
        client_key_id: Some("key_1".to_owned()),
        account_id: Some(account_id.to_owned()),
        upstream_model: Some("gpt-5".to_owned()),
        service_tier: None,
        requested_model: Some("gpt-5".to_owned()),
        provider: Some("openai".to_owned()),
        completed_at_ms,
        terminal: RequestTerminal {
            outcome: RequestOutcome::Succeeded,
            send_state: SendState::Sent,
            attempt_count: 1,
            client_status_code: Some(200),
            error_code: None,
        },
        usage: RequestUsage {
            input_tokens: Some(total_tokens / 2),
            output_tokens: Some(total_tokens - total_tokens / 2),
            cached_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            image_input_tokens: None,
            image_output_tokens: None,
            total_tokens: Some(total_tokens),
            cost: Some(RequestCost {
                status: RequestCostStatus::Known,
                source: RequestCostSource::Calculated,
                total: Some(RequestMoney {
                    amount: cost_usd.to_owned(),
                    currency: "USD".to_owned(),
                }),
            }),
            timings: None,
            failure: None,
        },
    }
}

fn sample_schedule_req(account_ids: &[&str]) -> AccountScheduleRequest {
    AccountScheduleRequest {
        request_id: "sched_req_1".to_owned(),
        attempt_index: 1,
        provider: "openai".to_owned(),
        model: Some("gpt-5".to_owned()),
        candidates: account_ids
            .iter()
            .map(|id| AccountScheduleCandidate {
                account_id: (*id).to_owned(),
                session_bound: false,
                role: AccountScheduleRole::Ordinary,
                available: true,
                weight: 10,
                in_flight: 0,
                maximum_concurrency: 8,
                last_started_at_ms: None,
                quota_reset_at_ms: None,
                quota_remaining_rank: None,
                failure_rate_basis_points: None,
                first_output_latency_ms: None,
            })
            .collect(),
    }
}
