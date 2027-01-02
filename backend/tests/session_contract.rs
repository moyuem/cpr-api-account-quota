//! 通过公开 SDK 会话与模拟宿主回调验证插件合同与端到端行为

use std::collections::BTreeMap;

use cpr_api_account_quota::{
    AUTHOR_MANIFEST_BYTES, PLUGIN_ID, PluginConfig, manifest, now_utc_ms, plugin_with_config,
};
use gateway_plugin_sdk::{
    CallContext, ErrorCode, Frame, Handshake, Message, PROTOCOL_VERSION, PluginFault, SendState,
    Stage,
    call::{
        host::{
            self, AccountHttpRequest, AuthCredential, AuthGetRequest, AuthListRequest,
            AuthListResult, AuthRuntimeAccount, CredentialFacts,
            HttpResponse as ManagedHttpResponse, LogResult, StateGetRequest, StateGetResult,
            StateMigrationRecord, StateMigrationRequest, StateMigrationResult, StatePutRequest,
            StatePutResult, StateRecord,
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
            AccountScheduleRole, AccountScheduleRule,
        },
        registration::Registration,
        services::{
            self as services_wire,
            usage::{
                RECORDS_SCAN, ScanUsageRecords, UsageCost, UsageCostSource, UsageCount,
                UsageOutcome, UsageReadBatch, UsageReadItem, UsageReadObservation, UsageReadOpened,
                UsageRecord, UsageRecordData, UsageRecordFact, UsageTokens,
            },
        },
    },
    client::{PluginSession, SessionConfig, read_frame, write_frame},
};
use serde_json::{Map, Value, json};
use tokio::io::{ReadHalf, WriteHalf};

const POLICY_NS: &str = "account_quotas";
const LEDGER_NS: &str = "quota_ledgers";

struct MockHost {
    reader: ReadHalf<tokio::io::DuplexStream>,
    writer: WriteHalf<tokio::io::DuplexStream>,
    next_call_id: u64,
    next_stream_id: u64,
    accounts: BTreeMap<String, AuthRuntimeAccount>,
    credentials: BTreeMap<String, (String, String)>,
    http_mocks: BTreeMap<String, (u16, Vec<u8>)>,
    http_streams: BTreeMap<String, Vec<u8>>,
    state: BTreeMap<(String, String), (Value, u64)>,
    state_puts: Vec<(String, String)>,
    usage_records: Vec<UsageRecordFact>,
    scans: Vec<Option<String>>,
    batch_updates: Vec<(Vec<String>, bool)>,
    logs: Vec<String>,
}

impl MockHost {
    async fn start(config: PluginConfig) -> (Self, tokio::task::JoinHandle<()>) {
        Self::start_with_state(config, BTreeMap::new()).await
    }

    async fn start_with_state(
        config: PluginConfig,
        state: BTreeMap<(String, String), (Value, u64)>,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (host_stream, plugin_stream) = tokio::io::duplex(1024 * 1024);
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
            next_stream_id: 1,
            accounts: BTreeMap::new(),
            credentials: BTreeMap::new(),
            http_mocks: BTreeMap::new(),
            http_streams: BTreeMap::new(),
            state,
            state_puts: Vec::new(),
            usage_records: Vec::new(),
            scans: Vec::new(),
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
        if auth_kind == "api_key" {
            self.credentials.insert(
                id.to_owned(),
                (
                    "https://relay.example.com/v1".to_owned(),
                    "sk-test-fixture".to_owned(),
                ),
            );
        }
    }

    fn puts_in(&self, namespace: &str) -> usize {
        self.state_puts
            .iter()
            .filter(|(ns, _)| ns == namespace)
            .count()
    }

    async fn call(
        &mut self,
        method: &str,
        stage: Stage,
        params: Value,
        payload: Vec<u8>,
    ) -> (Value, Vec<u8>) {
        match self.try_call(method, stage, params, payload).await {
            Ok(reply) => reply,
            Err(error) => panic!("unexpected plugin error for {method}: {error:?}"),
        }
    }

    async fn try_call(
        &mut self,
        method: &str,
        stage: Stage,
        params: Value,
        payload: Vec<u8>,
    ) -> Result<(Value, Vec<u8>), PluginFault> {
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
                    // 不得超过会话预算：调度与观察阶段默认 2 秒
                    timeout_ms: if matches!(stage, Stage::Scheduling | Stage::Observation) {
                        2_000
                    } else {
                        5_000
                    },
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
                    return Ok((result, incoming.payload));
                }
                Message::Error {
                    id: reply_id,
                    error,
                } if reply_id == id => return Err(error),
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

    fn ok(cb_id: u64, result: Value, payload: Vec<u8>) -> Frame {
        Frame {
            message: Message::Result { id: cb_id, result },
            payload,
        }
    }

    fn err(cb_id: u64, code: ErrorCode, message: &str) -> Frame {
        Frame::control(Message::Error {
            id: cb_id,
            error: PluginFault::new(code, message),
        })
    }

    async fn handle_callback(&mut self, cb_id: u64, method: &str, params: Value, payload: Vec<u8>) {
        let reply = match method {
            host::STATE_GET => {
                let req: StateGetRequest = serde_json::from_value(params).unwrap();
                let schema_version = if req.namespace == POLICY_NS { 3 } else { 1 };
                let record = self
                    .state
                    .get(&(req.namespace, req.key))
                    .map(|(value, version)| StateRecord {
                        value: value.clone(),
                        version: *version,
                        schema_version,
                    });
                Self::ok(
                    cb_id,
                    serde_json::to_value(StateGetResult { record }).unwrap(),
                    Vec::new(),
                )
            }
            host::STATE_PUT => {
                let req: StatePutRequest = serde_json::from_value(params).unwrap();
                assert_state_matches_schema(&req.namespace, &req.value);
                let key = (req.namespace.clone(), req.key.clone());
                let current_version = self.state.get(&key).map(|(_, v)| *v);
                if current_version == req.expected_version {
                    let next_version = current_version.unwrap_or(0) + 1;
                    self.state.insert(key, (req.value, next_version));
                    self.state_puts.push((req.namespace, req.key));
                    Self::ok(
                        cb_id,
                        serde_json::to_value(StatePutResult {
                            version: next_version,
                        })
                        .unwrap(),
                        Vec::new(),
                    )
                } else {
                    Self::err(cb_id, ErrorCode::Conflict, "version mismatch")
                }
            }
            host::AUTH_LIST => {
                let req: AuthListRequest = serde_json::from_slice(&payload).unwrap();
                let accounts = self
                    .accounts
                    .values()
                    .filter(|a| {
                        req.provider_id
                            .as_deref()
                            .is_none_or(|p| a.provider_id == p)
                    })
                    .cloned()
                    .collect();
                let list = AuthListResult {
                    accounts,
                    next_cursor: None,
                };
                Self::ok(cb_id, json!({}), serde_json::to_vec(&list).unwrap())
            }
            host::AUTH_GET_RUNTIME => {
                let req: AuthGetRequest = serde_json::from_slice(&payload).unwrap();
                match self.accounts.get(&req.account_id) {
                    Some(account) => {
                        Self::ok(cb_id, json!({}), serde_json::to_vec(account).unwrap())
                    }
                    None => Self::err(cb_id, ErrorCode::Rejected, "not found"),
                }
            }
            host::AUTH_GET => {
                let req: AuthGetRequest = serde_json::from_slice(&payload).unwrap();
                match (
                    self.accounts.get(&req.account_id),
                    self.credentials.get(&req.account_id),
                ) {
                    (Some(account), Some((base_url, api_key))) => {
                        let mut material = Map::new();
                        material.insert("schema_version".into(), json!(2));
                        material.insert("base_url".into(), json!(base_url));
                        material.insert("api_key".into(), json!(api_key));
                        let cred = AuthCredential {
                            account_id: account.account_id.clone(),
                            provider_id: account.provider_id.clone(),
                            credential_revision: account.credential_revision,
                            facts: CredentialFacts {
                                name: account.name.clone(),
                                authentication_kind: account.authentication_kind.clone(),
                                material,
                                email: account.email.clone(),
                                upstream_user_id: None,
                                upstream_account_id: None,
                                plan_type: None,
                                has_refresh_token: false,
                                access_token_expires_at_ms: None,
                                next_refresh_at_ms: None,
                            },
                        };
                        Self::ok(cb_id, json!({}), serde_json::to_vec(&cred).unwrap())
                    }
                    _ => Self::err(cb_id, ErrorCode::Rejected, "not found"),
                }
            }
            host::ACCOUNT_HTTP => {
                let req: AccountHttpRequest = serde_json::from_value(params).unwrap();
                let (status, body) = self
                    .http_mocks
                    .get(&req.request.url)
                    .cloned()
                    .unwrap_or_else(|| (404, b"{}".to_vec()));
                let stream_id = format!("http_stream_{}", self.next_stream_id);
                self.next_stream_id += 1;
                self.http_streams.insert(stream_id.clone(), body);
                let resp = ManagedHttpResponse {
                    status,
                    http_version: "HTTP/1.1".to_owned(),
                    headers: vec![("content-type".to_owned(), b"application/json".to_vec())],
                    stream: Some(stream_id),
                    trailers: Vec::new(),
                };
                Self::ok(cb_id, serde_json::to_value(resp).unwrap(), Vec::new())
            }
            host::HTTP_STREAM_READ => {
                let stream_id = params["stream"].as_str().unwrap().to_owned();
                match self.http_streams.remove(&stream_id) {
                    Some(bytes) if !bytes.is_empty() => {
                        Self::ok(cb_id, json!({ "eof": false, "trailers": [] }), bytes)
                    }
                    _ => Self::ok(cb_id, json!({ "eof": true, "trailers": [] }), Vec::new()),
                }
            }
            host::HTTP_STREAM_CLOSE => {
                let stream_id = params["stream"].as_str().unwrap();
                self.http_streams.remove(stream_id);
                Self::ok(cb_id, json!({}), Vec::new())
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
                Self::ok(cb_id, serde_json::to_value(response).unwrap(), Vec::new())
            }
            RECORDS_SCAN => {
                let req: ScanUsageRecords = serde_json::from_slice(&payload).unwrap();
                let filter = req.filter.records;
                self.scans.push(filter.account_ref.clone());
                let items = self
                    .usage_records
                    .iter()
                    .filter(|f| {
                        f.data.started_at_ms >= filter.start_ms
                            && f.data.started_at_ms < filter.end_ms
                            && filter
                                .account_ref
                                .as_ref()
                                .is_none_or(|a| f.data.account_ref.as_ref() == Some(a))
                    })
                    .cloned()
                    .map(|f| UsageReadItem::Record(Box::new(f)))
                    .collect();
                let opened = UsageReadOpened {
                    reader: None,
                    batch: UsageReadBatch {
                        observation: UsageReadObservation {
                            generated_at_ms: 0,
                            analytics: None,
                            total_groups: None,
                        },
                        items,
                        complete: true,
                    },
                };
                Self::ok(cb_id, json!({}), serde_json::to_vec(&opened).unwrap())
            }
            services_wire::CALL_METHOD => {
                assert_eq!(params["operation"], "usage.records.get");
                let id = params["input"]["id"].as_str().unwrap();
                let response: services_wire::Response =
                    match self.usage_records.iter().find(|f| f.id == id) {
                        Some(f) => Ok(serde_json::to_value(UsageRecord {
                            id: f.id.clone(),
                            data: f.data.clone(),
                            provider_origin: f.provider_origin.clone(),
                            provider_instance_id: f.provider_instance_id.clone(),
                            provider_operation: f.provider_operation.clone(),
                            client_status_code: Some(200),
                            upstream_status_code: Some(200),
                            billing_snapshot: None,
                            provider_observation: None,
                        })
                        .unwrap()),
                        None => Err(services_wire::ServiceError {
                            kind: "not_found".into(),
                            message: "not found".into(),
                            details: None,
                        }),
                    };
                Self::ok(cb_id, serde_json::to_value(response).unwrap(), Vec::new())
            }
            host::LOG => {
                if let Some(ev) = params.get("event").and_then(Value::as_str) {
                    self.logs.push(ev.to_owned());
                }
                Self::ok(
                    cb_id,
                    serde_json::to_value(LogResult { recorded: true }).unwrap(),
                    Vec::new(),
                )
            }
            other => panic!("unhandled mock host callback: {other}"),
        };
        write_frame(&mut self.writer, &reply).await.unwrap();
    }

    async fn management(&mut self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let (res, bytes) = self
            .call(
                "management.handle",
                Stage::Management,
                serde_json::to_value(ManagementRequest {
                    method: method.into(),
                    path: path.into(),
                    query: String::new(),
                    content_type: body.as_ref().map(|_| "application/json".into()),
                    headers: Vec::new(),
                })
                .unwrap(),
                body.map(|b| serde_json::to_vec(&b).unwrap())
                    .unwrap_or_default(),
            )
            .await;
        let resp: ManagementResponse = serde_json::from_value(res).unwrap();
        (
            resp.status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn observe(&mut self, completed: RequestCompleted) {
        self.call(
            "observer.observe",
            Stage::Observation,
            serde_json::to_value(Event::RequestCompleted(Box::new(completed))).unwrap(),
            Vec::new(),
        )
        .await;
    }

    async fn schedule(&mut self, ids: &[&str]) -> AccountScheduleDecision {
        let candidates: Vec<_> = ids
            .iter()
            .map(|id| (*id, AccountScheduleRole::Ordinary))
            .collect();
        self.schedule_with_roles(&candidates).await
    }

    async fn schedule_with_roles(
        &mut self,
        candidates: &[(&str, AccountScheduleRole)],
    ) -> AccountScheduleDecision {
        let (res, _) = self
            .call(
                "policy.schedule_account",
                Stage::Scheduling,
                serde_json::to_value(sample_schedule_req(candidates)).unwrap(),
                Vec::new(),
            )
            .await;
        serde_json::from_value(res).unwrap()
    }

    async fn reconcile(&mut self) {
        self.call(
            "plugin.reconcile",
            Stage::Maintenance,
            json!({}),
            Vec::new(),
        )
        .await;
    }

    async fn cli(&mut self, name: &str, args: &[(&str, CommandValue)]) -> CommandResult {
        let (_, bytes) = self
            .call(
                "command_line.execute",
                Stage::CommandLine,
                json!({}),
                serde_json::to_vec(&CommandInvocation {
                    name: name.into(),
                    arguments: args
                        .iter()
                        .map(|(k, v)| ((*k).to_owned(), v.clone()))
                        .collect(),
                })
                .unwrap(),
            )
            .await;
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn account_view(&mut self, account_id: &str) -> Value {
        let (status, overview) = self.management("GET", "api/overview", None).await;
        assert_eq!(status, 200);
        overview["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["accountId"] == account_id)
            .cloned()
            .unwrap()
    }

    async fn shutdown(mut self, task: tokio::task::JoinHandle<()>) {
        let _ = write_frame(&mut self.writer, &Frame::control(Message::Shutdown)).await;
        let _ = task.await;
    }
}

#[test]
fn author_manifest_and_default_config_are_single_sourced() {
    let parsed = manifest().expect("plugin.json must pass SDK manifest normalization");
    assert_eq!(parsed.plugin_id().unwrap(), PLUGIN_ID);
    assert!(parsed.package.is_none());
    let namespaces: Vec<_> = parsed.state.iter().map(|s| s.namespace.as_str()).collect();
    assert_eq!(namespaces, vec![POLICY_NS, LEDGER_NS, "quota_probes"]);
    assert_eq!(parsed.state[0].schema_version, 3);
    assert_eq!(parsed.state[0].migrates_from, vec![1, 2]);
    assert_eq!(parsed.state[2].schema_version, 3);
    assert_eq!(parsed.state[2].migrates_from, vec![1, 2]);

    let raw: Value = serde_json::from_slice(AUTHOR_MANIFEST_BYTES).unwrap();
    let mut defaults = Map::new();
    for (key, prop) in raw["configurationSchema"]["properties"]
        .as_object()
        .unwrap()
    {
        defaults.insert(key.clone(), prop["default"].clone());
    }
    let from_schema = PluginConfig::from_handshake_value(&Value::Object(defaults))
        .expect("schema defaults must parse cleanly");
    assert_eq!(from_schema, PluginConfig::default());
    assert!(!from_schema.auto_reset_on_native_reenable);
}

#[test]
fn v0_1_0_configuration_upgrades_cleanly_under_current_schema() {
    let raw: Value = serde_json::from_slice(AUTHOR_MANIFEST_BYTES).unwrap();
    let validator = jsonschema::validator_for(&raw["configurationSchema"])
        .expect("configuration schema must compile");

    let mut merged = json!({
        "autoDisableOnLimit": true,
        "autoResetOnNativeReenable": true,
        "enforceOnPinnedSession": true,
        "warningPercent": 80,
        "stopPercent": 100,
        "timezoneOffsetMinutes": 480,
        "defaultCycle": "manual",
        "defaultMaxCostUsd": "",
        "defaultMaxTotalTokens": 0,
        "defaultMaxRequests": 0,
        "unknownCostMode": "fallback_per_1m_tokens",
        "fallbackUsdPer1MTokens": "1.5"
    });
    let obj = merged.as_object_mut().unwrap();
    for (key, prop) in raw["configurationSchema"]["properties"]
        .as_object()
        .unwrap()
    {
        let default = prop["default"].clone();
        obj.entry(key.clone()).or_insert(default);
    }

    let errors: Vec<String> = validator
        .iter_errors(&merged)
        .map(|e| e.to_string())
        .collect();
    assert!(
        errors.is_empty(),
        "upgraded v0.1.0 configuration must pass configurationSchema: {errors:?}"
    );
    let parsed = PluginConfig::from_handshake_value(&merged)
        .expect("upgraded v0.1.0 configuration must parse in handshake");
    assert!(parsed.auto_reset_on_native_reenable);
    assert_eq!(
        parsed.fallback_amount_per_1m_tokens.to_decimal_string(),
        "1.5"
    );

    let invalid = json!({ "stopPercent": 10 });
    assert!(!validator.is_valid(&invalid));
}

#[tokio::test]
async fn end_to_end_quota_lifecycle() {
    let (mut host, task) = MockHost::start(PluginConfig::default()).await;
    host.insert_account("acct_api_1", "openai", "api_key", true);
    host.insert_account("acct_oauth_1", "openai", "oauth", true);
    mock_newapi_upstream(&mut host);

    // 1. 注册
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
    let (_, mgmt_bytes) = host
        .call(
            "management.register",
            Stage::Registration,
            json!({}),
            Vec::new(),
        )
        .await;
    let mgmt: ManagementRegistration = serde_json::from_slice(&mgmt_bytes).unwrap();
    assert_eq!(mgmt.routes.len(), 6);
    let (_, cli_bytes) = host
        .call(
            "command_line.register",
            Stage::Registration,
            json!({}),
            Vec::new(),
        )
        .await;
    let cli: CommandRegistration = serde_json::from_slice(&cli_bytes).unwrap();
    assert_eq!(cli.commands.len(), 5);

    // 2. 设置策略：每周 + 首周期 4 天 + 上游余额自动限额（无需手填上限；余额 10 / vip 0.5x → 生效 20）
    let (status, body) = host
        .management(
            "POST",
            "api/accounts/policy",
            Some(json!({
                "accountId": "acct_api_1",
                "policyMode": "custom",
                "cycle": "weekly",
                "firstCycleDays": 4,
                "maxAmount": "999",
                "probeConfig": { "enabled": true, "vendor": "auto", "autoAdjustLimitByRatio": true }
            })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let account = &body["account"];
    assert_eq!(account["effectivePolicy"]["maxAmount"], "20");
    assert_eq!(account["effectivePolicy"]["baseAmount"], "10");
    assert_eq!(account["effectivePolicy"]["autoUpstreamLimit"], true);
    assert_eq!(account["effectivePolicy"]["effectiveRatio"], "0.5");
    assert_eq!(account["effectivePolicy"]["ratioIsDefault"], false);
    assert_eq!(account["customPolicy"]["maxAmount"], Value::Null);
    assert_eq!(account["probeSnapshot"]["detectedVendor"], "newapi");
    assert_eq!(account["probeSnapshot"]["detectedRatio"], "0.5");
    assert_eq!(account["probeSnapshot"]["adjustedLimitAmount"], "20");
    let start = account["cycleStartedAtMs"].as_i64().unwrap();
    assert_eq!(
        account["nextResetAtMs"].as_i64().unwrap() - start,
        4 * 86_400_000
    );
    // 开启自动限额后，策略不保存手填金额上限
    let stored = &host.state[&(POLICY_NS.to_owned(), "acct_api_1".to_owned())].0;
    assert_eq!(stored["customPolicy"]["maxAmount"], Value::Null);

    // 3. 实时累计 15：不写账本，调度放行
    let ledger_puts_before = host.puts_in(LEDGER_NS);
    let t0 = u64::try_from(now_utc_ms()).unwrap() + 50;
    host.observe(sample_completed("req_1", "acct_api_1", t0, "15", 1000))
        .await;
    assert_eq!(
        host.puts_in(LEDGER_NS),
        ledger_puts_before,
        "observer must not write ledger"
    );
    assert_eq!(
        host.schedule(&["acct_api_1", "acct_oauth_1"]).await,
        AccountScheduleDecision::Delegate { rules: Vec::new() }
    );

    // 3.5 上游余额按 0.5x 扣掉 7.5（剩 2.5，total_used 从 2.0 增至 9.5）后再次探测：
    //     探测点锚定 15 + 2.5/0.5 = 20，限额不缩水，且实测倍率校准为 0.5x
    host.http_mocks.insert(
        "https://relay.example.com/api/usage/token/".to_owned(),
        (
            200,
            serde_json::to_vec(&json!({
                "code": true,
                "data": {
                    "total_granted": 6_000_000,
                    "total_used": 4_750_000,
                    "total_available": 1_250_000,
                    "unlimited_quota": false,
                    "group": "vip"
                }
            }))
            .unwrap(),
        ),
    );
    let (probe_status, probe_body) = host
        .management(
            "POST",
            "api/accounts/probe",
            Some(json!({ "accountId": "acct_api_1" })),
        )
        .await;
    assert_eq!(probe_status, 200, "{probe_body}");
    assert_eq!(probe_body["account"]["effectivePolicy"]["maxAmount"], "20");
    assert_eq!(
        probe_body["account"]["probeSnapshot"]["empiricalRatio"],
        "0.5"
    );
    assert_eq!(probe_body["account"]["exceeded"], false);

    // 4. 再累计 6（21 ≥ 20）：停用原生账号 + 调度过滤
    host.observe(sample_completed("req_2", "acct_api_1", t0 + 10, "6", 800))
        .await;
    assert!(!host.accounts["acct_api_1"].enabled);
    assert_eq!(
        host.batch_updates.last(),
        Some(&(vec!["acct_api_1".to_owned()], false))
    );
    assert_eq!(
        host.schedule(&["acct_api_1", "acct_oauth_1"]).await,
        AccountScheduleDecision::Delegate {
            rules: vec![AccountScheduleRule::Exclude {
                account_id: "acct_api_1".into(),
            }],
        }
    );

    // 5. 总览只读：不写任何状态
    let puts_before = host.state_puts.len();
    let view = host.account_view("acct_api_1").await;
    assert_eq!(
        host.state_puts.len(),
        puts_before,
        "overview must be read-only"
    );
    assert_eq!(view["usedAmount"], "21");
    assert_eq!(view["livePendingEvents"], 2);

    // 6. 对账吸收权威记录：总量不重复计入，实时增量移交给账本
    let started = start + 1;
    host.usage_records = vec![
        usage_fact(
            "req_1",
            "acct_api_1",
            started,
            Some(started + 10),
            "15",
            UsageOutcome::Succeeded,
        ),
        usage_fact(
            "req_2",
            "acct_api_1",
            started + 1,
            Some(started + 11),
            "6",
            UsageOutcome::Succeeded,
        ),
        usage_fact(
            "req_other",
            "acct_oauth_1",
            started,
            Some(started + 5),
            "99",
            UsageOutcome::Succeeded,
        ),
    ];
    tokio::time::sleep(std::time::Duration::from_millis(3_100)).await;
    host.reconcile().await;
    assert_eq!(host.scans, vec![None], "recent accounts share one scan");
    let view = host.account_view("acct_api_1").await;
    assert_eq!(view["usedAmount"], "21");
    assert_eq!(view["usedRequests"], 2);
    assert_eq!(view["livePendingEvents"], 0);
    let ledger = &host.state[&(LEDGER_NS.to_owned(), "acct_api_1".to_owned())].0;
    assert_eq!(ledger["durable"]["amount"], "21");
    // 再次对账幂等
    host.reconcile().await;
    assert_eq!(host.account_view("acct_api_1").await["usedAmount"], "21");

    // 7. CLI 重置并重新启用
    let res = host
        .cli(
            "reset",
            &[("account-id", CommandValue::String("acct_api_1".into()))],
        )
        .await;
    assert_eq!(res.exit_code, 0, "{}", res.stderr);
    assert!(host.accounts["acct_api_1"].enabled);
    let view = host.account_view("acct_api_1").await;
    assert_eq!(view["usedAmount"], "0");
    assert_eq!(view["autoDisabledByPlugin"], false);

    // 8. 再次触顶 → 停用；管理员在原生菜单启用（默认不联动清零）
    let t1 = u64::try_from(now_utc_ms()).unwrap() + 50;
    host.observe(sample_completed("req_3", "acct_api_1", t1, "25", 100))
        .await;
    assert!(!host.accounts["acct_api_1"].enabled);
    host.accounts.get_mut("acct_api_1").unwrap().enabled = true;
    // 停用后的宽限期内读到「已启用」会被视为读取滞后，需等宽限期结束
    tokio::time::sleep(std::time::Duration::from_millis(5_100)).await;
    let disables_before = host.batch_updates.len();
    host.reconcile().await;
    let view = host.account_view("acct_api_1").await;
    assert_eq!(
        view["usedAmount"], "25",
        "native enable must not silently reset usage"
    );
    assert_eq!(view["autoDisabledByPlugin"], false);
    assert_eq!(view["nativeOverride"], true);
    assert_eq!(
        host.batch_updates.len(),
        disables_before,
        "must not fight the admin"
    );
    assert!(host.accounts["acct_api_1"].enabled);
    // 调度过滤仍然生效
    assert_eq!(
        host.schedule(&["acct_api_1"]).await,
        AccountScheduleDecision::Delegate {
            rules: vec![AccountScheduleRule::Exclude {
                account_id: "acct_api_1".into(),
            }],
        }
    );

    // 9. 切换为手动上限 100 → 不再触顶，调度放行
    let (status, _) = host
        .management(
            "POST",
            "api/accounts/policy",
            Some(json!({
                "accountId": "acct_api_1",
                "policyMode": "custom",
                "cycle": "weekly",
                "maxAmount": "100",
                "probeConfig": { "enabled": true, "vendor": "auto", "autoAdjustLimitByRatio": false }
            })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        host.schedule(&["acct_api_1"]).await,
        AccountScheduleDecision::Delegate { rules: Vec::new() }
    );

    // 10. 全量同步与维护互斥：管理页全量同步正常返回报告
    let (status, body) = host
        .management("POST", "api/accounts/sync", Some(json!({})))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["report"]["failedAccounts"], 0);

    // 11. 模拟 New API /api/usage/token/ 未开放、/api/pricing 可用且账单返回 100000000 哨兵值：
    //     应识别为 New API 无限额，不施加 99999999+ 的无意义限额
    host.insert_account("acct_unlim", "openai", "api_key", true);
    host.http_mocks
        .remove("https://relay.example.com/api/usage/token/");
    host.http_mocks.insert(
        "https://relay.example.com/v1/dashboard/billing/subscription".to_owned(),
        (
            200,
            serde_json::to_vec(&json!({
                "hard_limit_usd": 100_000_000,
                "system_hard_limit_usd": 100_000_000
            }))
            .unwrap(),
        ),
    );
    let (status, body) = host
        .management(
            "POST",
            "api/accounts/policy",
            Some(json!({
                "accountId": "acct_unlim",
                "policyMode": "custom",
                "cycle": "manual",
                "probeConfig": { "enabled": true, "vendor": "auto", "autoAdjustLimitByRatio": true }
            })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let unlim = &body["account"];
    assert_eq!(unlim["probeSnapshot"]["detectedVendor"], "newapi");
    assert_eq!(unlim["probeSnapshot"]["unlimitedQuota"], true);
    assert_eq!(unlim["probeSnapshot"]["remainingBalance"], Value::Null);
    assert_eq!(unlim["effectivePolicy"]["maxAmount"], Value::Null);
    assert_eq!(unlim["exceeded"], false);

    // 12. 模拟 New API 无 /api/pricing 且令牌无限额，仅靠 total_used 差值自动实测反推 0.25x 倍率
    host.http_mocks
        .remove("https://relay.example.com/api/pricing");
    host.http_mocks.insert(
        "https://relay.example.com/api/usage/token/".to_owned(),
        (
            200,
            serde_json::to_vec(&json!({
                "code": true,
                "data": {
                    "object": "token_usage",
                    "total_granted": 0,
                    "total_used": 54_020,
                    "total_available": 0,
                    "unlimited_quota": true
                }
            }))
            .unwrap(),
        ),
    );
    let (s1, b1) = host
        .management(
            "POST",
            "api/accounts/probe",
            Some(json!({ "accountId": "acct_unlim" })),
        )
        .await;
    assert_eq!(s1, 200, "{b1}");
    assert_eq!(b1["account"]["probeSnapshot"]["totalUsed"], "0.10804");
    assert_eq!(
        b1["account"]["probeSnapshot"]["empiricalRatio"],
        Value::Null
    );

    let t2 = u64::try_from(now_utc_ms()).unwrap() + 50;
    host.observe(sample_completed("req_emp", "acct_unlim", t2, "10", 1000))
        .await;
    host.http_mocks.insert(
        "https://relay.example.com/api/usage/token/".to_owned(),
        (
            200,
            serde_json::to_vec(&json!({
                "code": true,
                "data": {
                    "object": "token_usage",
                    "total_granted": 0,
                    "total_used": 1_304_020,
                    "total_available": 0,
                    "unlimited_quota": true
                }
            }))
            .unwrap(),
        ),
    );
    let (s2, b2) = host
        .management(
            "POST",
            "api/accounts/probe",
            Some(json!({ "accountId": "acct_unlim" })),
        )
        .await;
    assert_eq!(s2, 200, "{b2}");
    assert_eq!(b2["account"]["probeSnapshot"]["empiricalRatio"], "0.25");
    assert_eq!(b2["account"]["probeSnapshot"]["effectiveRatio"], "0.25");

    host.shutdown(task).await;
}

#[tokio::test]
async fn native_reenable_resets_only_when_opted_in_and_cli_uses_unified_validation() {
    let config = PluginConfig {
        auto_reset_on_native_reenable: true,
        ..PluginConfig::default()
    };
    let (mut host, task) = MockHost::start(config).await;
    host.insert_account("acct", "xai", "api_key", true);
    let res = host
        .cli(
            "set-limit",
            &[
                ("account-id", CommandValue::String("acct".into())),
                ("mode", CommandValue::String("custom".into())),
                ("max-requests", CommandValue::Int64(1)),
            ],
        )
        .await;
    assert_eq!(res.exit_code, 0, "{}", res.stderr);
    let t = u64::try_from(now_utc_ms()).unwrap() + 50;
    host.observe(sample_completed("r1", "acct", t, "0", 10))
        .await;
    assert!(!host.accounts["acct"].enabled);

    host.accounts.get_mut("acct").unwrap().enabled = true;
    // 宽限期内不处理原生启用
    host.reconcile().await;
    assert_eq!(host.account_view("acct").await["usedRequests"], 1);
    tokio::time::sleep(std::time::Duration::from_millis(5_100)).await;
    host.reconcile().await;
    let view = host.account_view("acct").await;
    assert_eq!(view["usedRequests"], 0);
    assert_eq!(view["lastResetReason"], "native_reenable");

    // CLI 参数范围由统一校验拒绝
    let res = host
        .cli(
            "set-limit",
            &[
                ("account-id", CommandValue::String("acct".into())),
                ("mode", CommandValue::String("custom".into())),
                ("stop-percent", CommandValue::Int(10)),
            ],
        )
        .await;
    assert_eq!(res.exit_code, 1);
    assert!(res.stderr.contains("stopPercent"));
    host.shutdown(task).await;
}

#[tokio::test]
async fn cold_start_scheduler_loads_state_and_running_requests_are_tracked() {
    let now = now_utc_ms();
    let policy = json!({
        "schema": 3,
        "accountId": "acct",
        "policyMode": "custom",
        "customPolicy": { "cycle": "manual", "maxAmount": null, "maxTotalTokens": null, "maxRequests": 2, "stopPercent": null },
        "probeConfig": { "enabled": false, "vendor": "auto", "intervalMinutes": null, "autoAdjustLimitByRatio": false, "useUpstreamGrantAsBase": false, "groupHint": null },
        "cycle": { "cycleKey": "manual:1#0", "startedAtMs": now - 60_000, "nextResetAtMs": null, "lastResetAtMs": now - 60_000, "lastResetReason": "initial", "resetCount": 0 },
        "enforcement": { "autoDisabledByPlugin": false, "autoDisabledAtMs": null, "nativeOverrideCycleKey": null },
        "updatedAtMs": now - 60_000
    });
    let ledger = json!({
        "schema": 1,
        "accountId": "acct",
        "cycleKey": "manual:1#0",
        "reconciledUntilMs": now - 60_000,
        "reconciledIdsAtWatermark": [],
        "trackedRunningIds": [],
        "durable": { "amount": "0", "totalTokens": 0, "inputTokens": 0, "outputTokens": 0, "requests": 2, "unknownCostRequests": 0 },
        "updatedAtMs": now - 60_000
    });
    let state = BTreeMap::from([
        ((POLICY_NS.to_owned(), "acct".to_owned()), (policy, 1)),
        ((LEDGER_NS.to_owned(), "acct".to_owned()), (ledger, 1)),
    ]);
    let config = PluginConfig {
        auto_disable_on_limit: false,
        ..PluginConfig::default()
    };
    let (mut host, task) = MockHost::start_with_state(config, state).await;
    host.insert_account("acct", "openai", "api_key", true);

    // 首轮对账前，调度器有界加载缓存后即可拦截
    assert_eq!(
        host.schedule(&["acct"]).await,
        AccountScheduleDecision::Delegate {
            rules: vec![AccountScheduleRule::Exclude {
                account_id: "acct".into(),
            }],
        }
    );

    // 运行中的请求被跟踪，完成后经单条查询吸收且只计一次
    let started = now - 30_000;
    host.usage_records = vec![usage_fact(
        "run",
        "acct",
        started,
        None,
        "0",
        UsageOutcome::Running,
    )];
    host.reconcile().await;
    let ledger = &host.state[&(LEDGER_NS.to_owned(), "acct".to_owned())].0;
    assert_eq!(ledger["trackedRunningIds"], json!(["run"]));
    host.usage_records = vec![usage_fact(
        "run",
        "acct",
        started,
        Some(started + 100),
        "1.5",
        UsageOutcome::Succeeded,
    )];
    host.reconcile().await;
    host.reconcile().await;
    let view = host.account_view("acct").await;
    assert_eq!(view["usedRequests"], 3);
    assert_eq!(view["usedAmount"], "1.5");
    host.shutdown(task).await;
}

#[tokio::test]
async fn pinned_session_toggle_single_sync_and_cli_commands() {
    let config = PluginConfig {
        enforce_on_pinned_session: false,
        ..PluginConfig::default()
    };
    let (mut host, task) = MockHost::start(config).await;
    host.insert_account("acct_oai", "openai", "api_key", true);
    host.insert_account("acct_xai", "xai", "api_key", true);
    mock_newapi_upstream(&mut host);

    let res = host
        .cli(
            "set-limit",
            &[
                ("account-id", CommandValue::String("acct_oai".into())),
                ("mode", CommandValue::String("custom".into())),
                ("max-requests", CommandValue::Int64(1)),
            ],
        )
        .await;
    assert_eq!(res.exit_code, 0, "{}", res.stderr);

    // 触顶后自动停用原生账号
    let t = u64::try_from(now_utc_ms()).unwrap() + 50;
    host.observe(sample_completed("r_pin", "acct_oai", t, "0.5", 100))
        .await;
    assert!(!host.accounts["acct_oai"].enabled);

    // enforce_on_pinned_session=false：Pinned 候选放行，Ordinary 候选被排除
    assert_eq!(
        host.schedule_with_roles(&[
            ("acct_oai", AccountScheduleRole::Pinned),
            ("acct_xai", AccountScheduleRole::Ordinary),
        ])
        .await,
        AccountScheduleDecision::Delegate { rules: Vec::new() }
    );
    assert_eq!(
        host.schedule_with_roles(&[("acct_oai", AccountScheduleRole::Ordinary)])
            .await,
        AccountScheduleDecision::Delegate {
            rules: vec![AccountScheduleRule::Exclude {
                account_id: "acct_oai".into(),
            }],
        }
    );

    // 管理页手动启用触顶账号：清除插件停用标记并设置本周期 nativeOverride
    let (status, body) = host
        .management(
            "POST",
            "api/accounts/toggle",
            Some(json!({ "accountId": "acct_oai", "enabled": true })),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["account"]["enabled"], true);
    assert_eq!(body["account"]["autoDisabledByPlugin"], false);
    assert_eq!(body["account"]["nativeOverride"], true);

    // 单账号对账（管理页 + CLI）
    let (sync_status, sync_body) = host
        .management(
            "POST",
            "api/accounts/sync",
            Some(json!({ "accountId": "acct_oai" })),
        )
        .await;
    assert_eq!(sync_status, 200, "{sync_body}");
    assert_eq!(sync_body["report"]["checkedAccounts"], 1);

    // CLI list --provider + --exceeded-only
    let list_oai = host
        .cli(
            "list",
            &[
                ("provider", CommandValue::String("openai".into())),
                ("exceeded-only", CommandValue::Bool(true)),
            ],
        )
        .await;
    assert_eq!(list_oai.exit_code, 0, "{}", list_oai.stderr);
    let parsed_list: Value = serde_json::from_str(&list_oai.stdout).unwrap();
    assert_eq!(parsed_list["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(parsed_list["accounts"][0]["accountId"], "acct_oai");

    let list_xai = host
        .cli(
            "list",
            &[
                ("provider", CommandValue::String("xai".into())),
                ("exceeded-only", CommandValue::Bool(true)),
            ],
        )
        .await;
    assert_eq!(list_xai.exit_code, 0, "{}", list_xai.stderr);
    let parsed_xai: Value = serde_json::from_str(&list_xai.stdout).unwrap();
    assert!(parsed_xai["accounts"].as_array().unwrap().is_empty());

    // CLI probe & sync & set-limit --mode unlimited
    let probe_res = host
        .cli(
            "probe",
            &[("account-id", CommandValue::String("acct_oai".into()))],
        )
        .await;
    assert_eq!(probe_res.exit_code, 0, "{}", probe_res.stderr);
    let probe_json: Value = serde_json::from_str(&probe_res.stdout).unwrap();
    assert_eq!(probe_json["probeSnapshot"]["detectedVendor"], "newapi");

    let sync_res = host
        .cli(
            "sync",
            &[("account-id", CommandValue::String("acct_oai".into()))],
        )
        .await;
    assert_eq!(sync_res.exit_code, 0, "{}", sync_res.stderr);

    let unlim_res = host
        .cli(
            "set-limit",
            &[
                ("account-id", CommandValue::String("acct_oai".into())),
                ("mode", CommandValue::String("unlimited".into())),
            ],
        )
        .await;
    assert_eq!(unlim_res.exit_code, 0, "{}", unlim_res.stderr);
    let unlim_json: Value = serde_json::from_str(&unlim_res.stdout).unwrap();
    assert_eq!(unlim_json["policyMode"], "unlimited");
    assert_eq!(unlim_json["exceeded"], false);

    host.shutdown(task).await;
}

#[tokio::test]
async fn state_migrate_v1_and_v2_to_v3_via_session() {
    let (mut host, task) = MockHost::start(PluginConfig::default()).await;

    // 1. account_quotas v1 -> v3（v0.1.0 升级）
    let v1_req = StateMigrationRequest {
        namespace: POLICY_NS.into(),
        from_schema_version: 1,
        to_schema_version: 3,
        records: vec![StateMigrationRecord {
            key: "acct_v1".into(),
            version: 1,
            value: json!({
                "schema": 1,
                "accountId": "acct_v1",
                "policyMode": "custom",
                "customPolicy": { "cycle": "weekly", "maxCostUsd": "12.5", "maxTotalTokens": 1000, "maxRequests": null, "stopPercent": 90 },
                "cycleStartedAtMs": 1_700_000_000_000_i64,
                "cycleKey": "weekly:2023-11-13",
                "lastResetAtMs": 1_700_000_000_000_i64,
                "lastResetReason": "manual_plugin",
                "resetCount": 2,
                "autoDisabledByPlugin": true,
                "autoDisabledAtMs": 1_700_000_100_000_i64,
                "updatedAtMs": 1_700_000_100_000_i64
            }),
        }],
    };
    let (_, v1_bytes) = host
        .call(
            "plugin.state.migrate",
            Stage::Configuration,
            json!({}),
            serde_json::to_vec(&v1_req).unwrap(),
        )
        .await;
    let v1_result: StateMigrationResult = serde_json::from_slice(&v1_bytes).unwrap();
    assert_eq!(v1_result.changes.len(), 1);
    match &v1_result.changes[0] {
        gateway_plugin_sdk::call::host::StateMigrationChange::Replace { key, value } => {
            assert_eq!(key, "acct_v1");
            assert_state_matches_schema(POLICY_NS, value);
            assert_eq!(value["customPolicy"]["maxAmount"], "12.5");
            assert!(value["cycle"]["nextResetAtMs"].is_i64());
        }
        _ => panic!("expected Replace migration change for v1"),
    }

    // 2. account_quotas v2 -> v3
    let req = StateMigrationRequest {
        namespace: POLICY_NS.into(),
        from_schema_version: 2,
        to_schema_version: 3,
        records: vec![StateMigrationRecord {
            key: "acct_legacy".into(),
            version: 3,
            value: json!({
                "schema": 2,
                "accountId": "acct_legacy",
                "policyMode": "custom",
                "customPolicy": { "cycle": "monthly", "maxAmount": "40", "baseAmount": "20", "maxTotalTokens": null, "maxRequests": null, "stopPercent": null },
                "cycleStartedAtMs": 1_700_000_000_000_i64,
                "nextResetAtMs": 1_701_388_800_000_i64,
                "cycleKey": "monthly:1700000000000",
                "lastResetAtMs": 1_700_000_000_000_i64,
                "lastResetReason": "initial",
                "resetCount": 0,
                "autoDisabledByPlugin": false,
                "autoDisabledAtMs": null,
                "probeConfig": { "enabled": false, "vendor": "auto", "intervalMinutes": null, "autoAdjustLimitByRatio": false, "groupHint": null },
                "probeSnapshot": null,
                "updatedAtMs": 1_700_000_000_000_i64
            }),
        }],
    };
    let (_, bytes) = host
        .call(
            "plugin.state.migrate",
            Stage::Configuration,
            json!({}),
            serde_json::to_vec(&req).unwrap(),
        )
        .await;
    let result: StateMigrationResult = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(result.changes.len(), 1);
    match &result.changes[0] {
        gateway_plugin_sdk::call::host::StateMigrationChange::Replace { key, value } => {
            assert_eq!(key, "acct_legacy");
            assert_state_matches_schema(POLICY_NS, value);
        }
        _ => panic!("expected a Replace migration change"),
    }

    // 同步验证 quota_probes v1 -> v3（v0.1.1 / v0.1.2 升级至 v0.1.4+）
    let probe_req = StateMigrationRequest {
        namespace: "quota_probes".into(),
        from_schema_version: 1,
        to_schema_version: 3,
        records: vec![
            StateMigrationRecord {
                key: "acct_norm".into(),
                version: 1,
                value: json!({
                    "schema": 1,
                    "accountId": "acct_norm",
                    "snapshot": {
                        "probedAtMs": 1_700_000_000_000_i64,
                        "status": "ok",
                        "detectedVendor": "newapi",
                        "remainingBalance": "10",
                        "totalGranted": "20",
                        "totalUsed": "10",
                        "unlimitedQuota": false,
                        "detectedGroup": "vip",
                        "detectedRatio": "0.5",
                        "ratioSource": "newapi:group_ratio[vip]",
                        "message": null
                    },
                    "lastGoodRatio": "0.5",
                    "lastGoodRatioSource": "newapi:group_ratio[vip]",
                    "lastGoodRatioAtMs": 1_700_000_000_000_i64
                }),
            },
            StateMigrationRecord {
                key: "acct_sentinel".into(),
                version: 1,
                value: json!({
                    "schema": 1,
                    "accountId": "acct_sentinel",
                    "snapshot": {
                        "probedAtMs": 1_700_000_000_000_i64,
                        "status": "ok",
                        "detectedVendor": "openai_compat",
                        "remainingBalance": "99999999.96524",
                        "totalGranted": "100000000",
                        "totalUsed": "0.03476",
                        "unlimitedQuota": null,
                        "detectedGroup": null,
                        "detectedRatio": null,
                        "ratioSource": null,
                        "message": null
                    },
                    "lastGoodRatio": null,
                    "lastGoodRatioSource": null,
                    "lastGoodRatioAtMs": null
                }),
            },
        ],
    };
    let (_, probe_bytes) = host
        .call(
            "plugin.state.migrate",
            Stage::Configuration,
            json!({}),
            serde_json::to_vec(&probe_req).unwrap(),
        )
        .await;
    let probe_res: StateMigrationResult = serde_json::from_slice(&probe_bytes).unwrap();
    assert_eq!(probe_res.changes.len(), 2);
    for change in &probe_res.changes {
        match change {
            gateway_plugin_sdk::call::host::StateMigrationChange::Replace { key, value } => {
                assert_state_matches_schema("quota_probes", value);
                assert_eq!(value["schema"], 3);
                if key == "acct_sentinel" {
                    assert_eq!(value["snapshot"]["unlimitedQuota"], true);
                    assert_eq!(value["snapshot"]["remainingBalance"], Value::Null);
                }
            }
            _ => panic!("expected Replace migration change for quota_probes"),
        }
    }

    // 同步验证 quota_probes v2 -> v3（v0.1.3 升级至 v0.1.4+，保留既有锚点）
    let probe_v2_req = StateMigrationRequest {
        namespace: "quota_probes".into(),
        from_schema_version: 2,
        to_schema_version: 3,
        records: vec![StateMigrationRecord {
            key: "acct_v2".into(),
            version: 2,
            value: json!({
                "schema": 2,
                "accountId": "acct_v2",
                "snapshot": {
                    "probedAtMs": 1_700_000_000_000_i64,
                    "status": "ok",
                    "detectedVendor": "newapi",
                    "remainingBalance": "8",
                    "totalGranted": "10",
                    "totalUsed": "2",
                    "unlimitedQuota": false,
                    "detectedGroup": null,
                    "detectedRatio": null,
                    "ratioSource": null,
                    "message": null
                },
                "lastGoodRatio": null,
                "lastGoodRatioSource": null,
                "lastGoodRatioAtMs": null,
                "lastGoodBalance": "8",
                "lastGoodUnlimitedQuota": false,
                "lastGoodBalanceAtMs": 1_700_000_000_000_i64,
                "anchorCycleKey": "weekly:1#0",
                "anchorUsageAmount": "4"
            }),
        }],
    };
    let (_, probe_v2_bytes) = host
        .call(
            "plugin.state.migrate",
            Stage::Configuration,
            json!({}),
            serde_json::to_vec(&probe_v2_req).unwrap(),
        )
        .await;
    let probe_v2_res: StateMigrationResult = serde_json::from_slice(&probe_v2_bytes).unwrap();
    assert_eq!(probe_v2_res.changes.len(), 1);
    match &probe_v2_res.changes[0] {
        gateway_plugin_sdk::call::host::StateMigrationChange::Replace { key, value } => {
            assert_eq!(key, "acct_v2");
            assert_state_matches_schema("quota_probes", value);
            assert_eq!(value["schema"], 3);
            assert_eq!(value["anchorCycleKey"], "weekly:1#0");
            assert_eq!(value["anchorUsageAmount"], "4");
        }
        _ => panic!("expected Replace migration change for quota_probes v2"),
    }
    host.shutdown(task).await;
}

/// 按 plugin.json 中对应命名空间的 schema 与单值上限校验写入值（模拟宿主行为）
fn assert_state_matches_schema(namespace: &str, value: &Value) {
    let raw: Value = serde_json::from_slice(AUTHOR_MANIFEST_BYTES).unwrap();
    let state = raw["state"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["namespace"] == namespace)
        .unwrap_or_else(|| panic!("undeclared namespace {namespace}"));
    let validator = jsonschema::validator_for(&state["schema"]).expect("schema must compile");
    let errors: Vec<String> = validator
        .iter_errors(value)
        .map(|e| e.to_string())
        .collect();
    assert!(
        errors.is_empty(),
        "state put to {namespace} violates schema: {errors:?}\n{value}"
    );
    let size = serde_json::to_vec(value).unwrap().len();
    let limit = state["maximumValueBytes"].as_u64().unwrap();
    assert!(
        u64::try_from(size).unwrap() <= limit,
        "{namespace} value {size} B exceeds {limit} B"
    );
}

fn mock_newapi_upstream(host: &mut MockHost) {
    host.http_mocks.insert(
        "https://relay.example.com/api/usage/token/".to_owned(),
        (
            200,
            serde_json::to_vec(&json!({
                "code": true,
                "data": {
                    "total_granted": 6_000_000,
                    "total_used": 1_000_000,
                    "total_available": 5_000_000,
                    "unlimited_quota": false,
                    "group": "vip"
                }
            }))
            .unwrap(),
        ),
    );
    host.http_mocks.insert(
        "https://relay.example.com/api/status".to_owned(),
        (
            200,
            serde_json::to_vec(&json!({ "data": { "quota_per_unit": 500_000 } })).unwrap(),
        ),
    );
    host.http_mocks.insert(
        "https://relay.example.com/api/pricing".to_owned(),
        (
            200,
            serde_json::to_vec(&json!({ "group_ratio": { "default": 1, "vip": 0.5 } })).unwrap(),
        ),
    );
}

fn usage_fact(
    id: &str,
    account: &str,
    started_at_ms: i64,
    completed_at_ms: Option<i64>,
    amount: &str,
    outcome: UsageOutcome,
) -> UsageRecordFact {
    UsageRecordFact {
        id: id.to_owned(),
        data: UsageRecordData {
            client_key_ref: "key_1".into(),
            provider: Some("openai".into()),
            account_ref: Some(account.to_owned()),
            requested_model: Some("gpt-5".into()),
            model: Some("gpt-5".into()),
            protocol: "openai".into(),
            operation: "generate".into(),
            endpoint: "/v1/responses".into(),
            client_transport: "http".into(),
            service_tier: None,
            started_at_ms,
            completed_at_ms,
            outcome,
            tokens: UsageTokens {
                input_tokens: Some(UsageCount(5)),
                output_tokens: Some(UsageCount(5)),
                total_tokens: Some(UsageCount(10)),
                ..UsageTokens::default()
            },
            cost: UsageCost::Known {
                source: UsageCostSource::Calculated,
                amount: amount.to_owned(),
                currency: "USD".into(),
            },
        },
        provider_origin: None,
        provider_instance_id: None,
        provider_operation: None,
        user_agent: None,
        reasoning_effort: None,
        subagent_kind: None,
        request_kind: None,
        routing_scope: None,
        routing_group_refs: Vec::new(),
        recovered: false,
        request_counted: true,
        usage_counted: true,
    }
}

fn sample_completed(
    request_id: &str,
    account_id: &str,
    completed_at_ms: u64,
    amount: &str,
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
                    amount: amount.to_owned(),
                    currency: "USD".to_owned(),
                }),
            }),
            timings: None,
            failure: None,
        },
    }
}

fn sample_schedule_req(candidates: &[(&str, AccountScheduleRole)]) -> AccountScheduleRequest {
    AccountScheduleRequest {
        request_id: "sched_req_1".to_owned(),
        attempt_index: 1,
        provider: "openai".to_owned(),
        model: Some("gpt-5".to_owned()),
        candidates: candidates
            .iter()
            .map(|(id, role)| AccountScheduleCandidate {
                account_id: (*id).to_owned(),
                session_bound: *role == AccountScheduleRole::Pinned,
                role: *role,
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
