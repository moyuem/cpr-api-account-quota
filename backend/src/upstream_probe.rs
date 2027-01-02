use gateway_plugin_sdk::client::HostClient;
use serde_json::Value;

use crate::{
    cycle::{MS_PER_DAY, civil_from_days},
    host_api::{account_http_get, get_account_credential},
    model::{ProbeConfig, ProbeSnapshot, ProbeStatus, UpstreamVendor},
    money::{AmountNano, NANO_PER_UNIT},
};

const DEFAULT_NEWAPI_QUOTA_PER_UNIT: u128 = 500_000;
/// One API / New API 在 OpenAI 兼容账单接口中以 100_000_000 表示无限额度令牌
pub const UNLIMITED_BILLING_SENTINEL: AmountNano = AmountNano(100_000_000 * NANO_PER_UNIT);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedBaseUrl {
    /// 站点根地址（剥离末尾 /v1、/v1beta 等 API 前缀，保留固定子路径）
    site_origin: String,
    /// 仅 scheme://authority（当 base_url 含额外子路径时作为回退）
    root_origin: String,
    /// API 前缀（不含末尾 `/`）
    api_prefix: String,
    /// 是否官方 OpenAI 主机
    is_openai_official: bool,
}

#[derive(Debug, Clone, Default)]
struct ProbeOutcome {
    status: Option<ProbeStatus>,
    detected_vendor: Option<String>,
    remaining_balance: Option<AmountNano>,
    total_granted: Option<AmountNano>,
    total_used: Option<AmountNano>,
    unlimited_quota: Option<bool>,
    detected_group: Option<String>,
    detected_ratio: Option<AmountNano>,
    ratio_source: Option<String>,
    message: Option<String>,
}

/// 探测点锚定法计算生效金额上限：
/// `生效金额上限 = 探测时刻周期已用 U(t_p) + 上游剩余余额 B(t_p) ÷ 倍率 r`
/// 未探测到有效倍率时默认按 `1x` 计算；返回 `(生效上限, 使用倍率, 是否默认1x)`。
#[must_use]
pub fn compute_anchored_upstream_limit(
    balance: AmountNano,
    ratio: Option<AmountNano>,
    anchor_usage: AmountNano,
) -> Option<(AmountNano, AmountNano, bool)> {
    let (effective_ratio, ratio_is_default) = match ratio.filter(|r| r.is_valid_ratio()) {
        Some(r) => (r, false),
        None => (AmountNano::ONE, true),
    };
    let remaining_capacity = balance.divide_by_ratio(effective_ratio)?;
    let effective_limit = anchor_usage.saturating_add(remaining_capacity);
    Some((effective_limit, effective_ratio, ratio_is_default))
}

/// 经宿主受管账号代理探测指定 API Key 账号的上游余额与倍率（绝不记录或持久化明文 API Key）
pub async fn probe_upstream_account(
    host: &HostClient,
    account_id: &str,
    account_enabled: bool,
    config: &ProbeConfig,
    now_ms: i64,
) -> ProbeSnapshot {
    if !account_enabled {
        return status_snapshot(
            now_ms,
            ProbeStatus::AccountDisabled,
            "账号当前已停用；受管账号代理探测仅对已启用账号可用",
        );
    }

    let cred = match get_account_credential(host, account_id).await {
        Ok(Some(c)) => c,
        Ok(None) => return error_snapshot(now_ms, "账号不存在或已被删除"),
        Err(_) => return error_snapshot(now_ms, "无法读取账号凭据"),
    };

    let Some(base_url) = cred
        .facts
        .material
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return error_snapshot(now_ms, "账号凭据缺少 base_url");
    };

    let Some(api_key) = cred
        .facts
        .material
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return error_snapshot(now_ms, "账号凭据缺少 api_key");
    };

    let Some(parsed) = parse_base_url(base_url) else {
        return error_snapshot(now_ms, "上游 base_url 格式无效");
    };

    let ctx = ProbeHttpCtx {
        host,
        account_id,
        credential_revision: cred.credential_revision,
        api_key,
        parsed: &parsed,
        group_hint: config.group_hint.as_deref(),
        now_ms,
    };

    let outcome = match config.vendor {
        UpstreamVendor::Newapi => probe_newapi(&ctx, true).await,
        UpstreamVendor::Sub2api => probe_sub2api_or_cpr(&ctx, false).await,
        UpstreamVendor::Cpr => probe_sub2api_or_cpr(&ctx, true).await,
        UpstreamVendor::Openai => probe_openai_billing(&ctx).await,
        UpstreamVendor::Auto => probe_auto(&ctx).await,
    };

    let status = outcome.status.unwrap_or_else(|| {
        if outcome.remaining_balance.is_some()
            || outcome.total_granted.is_some()
            || outcome.unlimited_quota == Some(true)
            || outcome.detected_ratio.is_some()
        {
            ProbeStatus::Ok
        } else {
            ProbeStatus::Error
        }
    });

    ProbeSnapshot {
        probed_at_ms: now_ms,
        status,
        detected_vendor: outcome.detected_vendor,
        remaining_balance: outcome.remaining_balance.map(|v| v.to_decimal_string()),
        total_granted: outcome.total_granted.map(|v| v.to_decimal_string()),
        total_used: outcome.total_used.map(|v| v.to_decimal_string()),
        unlimited_quota: outcome.unlimited_quota,
        detected_group: outcome.detected_group,
        detected_ratio: outcome.detected_ratio.map(|v| v.to_decimal_string()),
        ratio_source: outcome.ratio_source,
        message: outcome.message,
    }
}

struct ProbeHttpCtx<'a> {
    host: &'a HostClient,
    account_id: &'a str,
    credential_revision: u64,
    api_key: &'a str,
    parsed: &'a ParsedBaseUrl,
    group_hint: Option<&'a str>,
    now_ms: i64,
}

impl ProbeHttpCtx<'_> {
    fn bearer_headers(&self) -> Vec<(String, Vec<u8>)> {
        vec![
            (
                "authorization".to_owned(),
                format!("Bearer {}", self.api_key).into_bytes(),
            ),
            ("accept".to_owned(), b"application/json".to_vec()),
        ]
    }

    async fn get_json(&self, url: &str, with_auth: bool) -> Result<(u16, Option<Value>), ()> {
        let headers = if with_auth {
            self.bearer_headers()
        } else {
            vec![("accept".to_owned(), b"application/json".to_vec())]
        };
        let Ok((status, bytes)) = account_http_get(
            self.host,
            self.account_id,
            self.credential_revision,
            url,
            headers,
        )
        .await
        else {
            return Err(());
        };
        let parsed = if bytes.is_empty() {
            None
        } else {
            serde_json::from_slice::<Value>(&bytes).ok()
        };
        Ok((status, parsed))
    }
}

async fn probe_auto(ctx: &ProbeHttpCtx<'_>) -> ProbeOutcome {
    if ctx.parsed.is_openai_official {
        return probe_openai_billing(ctx).await;
    }

    // 1. 优先探测 New API / One API（/api/usage/token/ + /api/pricing）
    let newapi = probe_newapi(ctx, false).await;
    if matches!(newapi.status, Some(ProbeStatus::Ok | ProbeStatus::Partial)) {
        return newapi;
    }

    // 2. 尝试 Sub2API / 上游 CPR（/v1/usage + /v1/sub2api/billing）
    let sub2api = probe_sub2api_or_cpr(ctx, false).await;
    if matches!(sub2api.status, Some(ProbeStatus::Ok | ProbeStatus::Partial)) {
        return sub2api;
    }

    // 3. 回退 OpenAI 兼容 /v1/dashboard/billing/subscription
    let openai = probe_openai_billing(ctx).await;
    if matches!(openai.status, Some(ProbeStatus::Ok | ProbeStatus::Partial)) {
        return openai;
    }

    ProbeOutcome {
        status: Some(ProbeStatus::Unsupported),
        detected_vendor: None,
        message: Some(
            "上游未命中已知的 New API、Sub2API、CPR 或 OpenAI 兼容余额/倍率接口".to_owned(),
        ),
        ..ProbeOutcome::default()
    }
}

async fn probe_newapi(ctx: &ProbeHttpCtx<'_>, explicit_vendor: bool) -> ProbeOutcome {
    let mut out = ProbeOutcome::default();
    let origins = newapi_origins(ctx.parsed);

    // 1. 优先尝试 /api/usage/token/（New API Gin 路由带尾斜杠，不带会 301），再回退无尾斜杠
    let mut quota_per_unit = DEFAULT_NEWAPI_QUOTA_PER_UNIT;
    let mut got_balance = false;
    let mut matched_origin: Option<&str> = None;

    'token: for origin in &origins {
        for path in ["/api/usage/token/", "/api/usage/token"] {
            let token_url = format!("{origin}{path}");
            if let Ok((200, Some(body))) = ctx.get_json(&token_url, true).await
                && is_newapi_token_response(&body)
            {
                let status_url = format!("{origin}/api/status");
                if let Ok((200, Some(status_body))) = ctx.get_json(&status_url, false).await
                    && let Some(qpu) = extract_quota_per_unit(&status_body)
                {
                    quota_per_unit = qpu;
                }
                parse_newapi_token_usage(&body, quota_per_unit, &mut out);
                out.detected_vendor = Some("newapi".to_owned());
                matched_origin = Some(origin);
                got_balance = true;
                break 'token;
            }
        }
    }

    // 2. 查询 /api/pricing 获取分组倍率：先匿名请求（New API /api/pricing 公开），失败再带鉴权
    let mut got_ratio = false;
    let group_lookup = ctx
        .group_hint
        .filter(|g| !g.trim().is_empty())
        .or(out.detected_group.as_deref());
    let pricing_origins: Vec<&str> = match matched_origin {
        Some(o) => vec![o],
        None => origins.clone(),
    };
    'pricing: for origin in pricing_origins {
        let pricing_url = format!("{origin}/api/pricing");
        for with_auth in [false, true] {
            if let Ok((200, Some(pricing_body))) = ctx.get_json(&pricing_url, with_auth).await
                && let Some((ratio, source, resolved_group)) =
                    parse_newapi_pricing_ratio(&pricing_body, group_lookup)
            {
                out.detected_ratio = Some(ratio);
                out.ratio_source = Some(source);
                if out.detected_group.is_none() {
                    out.detected_group = resolved_group;
                }
                if out.detected_vendor.is_none() {
                    out.detected_vendor = Some("newapi".to_owned());
                }
                got_ratio = true;
                break 'pricing;
            }
        }
    }

    // 3. 若 /api/usage/token/ 未开启或失败，但已命中 /api/pricing 或用户显式指定 New API，
    //    继续查询兼容账单接口 /dashboard/billing/subscription 补齐余额与无限额识别
    if !got_balance
        && (got_ratio || explicit_vendor)
        && fill_openai_billing(ctx, &mut out).await == BillingProbe::Ok
    {
        out.detected_vendor = Some("newapi".to_owned());
        got_balance = true;
    }

    if got_balance || got_ratio {
        out.status = Some(if got_balance {
            ProbeStatus::Ok
        } else {
            ProbeStatus::Partial
        });
        if !got_balance && got_ratio && out.message.is_none() {
            out.message =
                Some("已从 New API /api/pricing 探测到分组倍率，但未获取到令牌余额".to_owned());
        }
        return out;
    }

    ProbeOutcome {
        status: Some(ProbeStatus::Error),
        message: Some(
            "New API 余额/倍率接口（/api/usage/token/、/api/pricing）无有效响应".to_owned(),
        ),
        ..ProbeOutcome::default()
    }
}

fn newapi_origins(parsed: &ParsedBaseUrl) -> Vec<&str> {
    if parsed.site_origin == parsed.root_origin {
        vec![parsed.site_origin.as_str()]
    } else {
        vec![parsed.site_origin.as_str(), parsed.root_origin.as_str()]
    }
}

async fn probe_sub2api_or_cpr(ctx: &ProbeHttpCtx<'_>, prefer_cpr: bool) -> ProbeOutcome {
    let mut out = ProbeOutcome::default();
    let usage_url = format!("{}/usage", ctx.parsed.api_prefix);

    let mut got_usage = false;
    if let Ok((200, Some(body))) = ctx.get_json(&usage_url, true).await {
        if parse_cpr_usage(&body, &mut out) {
            out.detected_vendor = Some("cpr".to_owned());
            out.status = Some(ProbeStatus::Ok);
            return out;
        }
        if !prefer_cpr && parse_sub2api_usage(&body, &mut out) {
            out.detected_vendor = Some("sub2api".to_owned());
            got_usage = true;
        }
    }

    // 若未在 /v1/usage 中拿到 rate_multiplier，再尝试 Sub2API 账单探测路径 /v1/sub2api/billing
    if !prefer_cpr && out.detected_ratio.is_none() {
        let billing_url = format!("{}/sub2api/billing", ctx.parsed.api_prefix);
        if let Ok((200, Some(billing_body))) = ctx.get_json(&billing_url, true).await
            && let Some((ratio, source)) =
                extract_sub2api_multiplier(&billing_body, "sub2api:billing")
        {
            out.detected_ratio = Some(ratio);
            out.ratio_source = Some(source);
            if out.detected_vendor.is_none() {
                out.detected_vendor = Some("sub2api".to_owned());
            }
        }
    }

    if got_usage || out.detected_ratio.is_some() {
        out.status = Some(if got_usage {
            ProbeStatus::Ok
        } else {
            ProbeStatus::Partial
        });
        return out;
    }

    ProbeOutcome {
        status: Some(ProbeStatus::Error),
        message: Some(if prefer_cpr {
            "上游 CPR /v1/usage 无有效响应".to_owned()
        } else {
            "Sub2API /v1/usage 接口无有效响应".to_owned()
        }),
        ..ProbeOutcome::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BillingProbe {
    Ok,
    AuthDenied,
    Failed,
}

async fn fill_openai_billing(ctx: &ProbeHttpCtx<'_>, out: &mut ProbeOutcome) -> BillingProbe {
    let sub_url = format!("{}/dashboard/billing/subscription", ctx.parsed.api_prefix);
    let body = match ctx.get_json(&sub_url, true).await {
        Ok((200, Some(body))) => body,
        Ok((401 | 403, _)) => return BillingProbe::AuthDenied,
        _ => return BillingProbe::Failed,
    };
    let Some(limit) = extract_amount_field(&body, &["hard_limit_usd", "system_hard_limit_usd"])
    else {
        return BillingProbe::Failed;
    };
    apply_openai_billing_subscription(limit, out);

    // 尝试读取近 90 天用量（OpenAI 兼容接口返回单位为美分 cents）
    let (start_date, end_date) = utc_date_range(ctx.now_ms, 90);
    let usage_url = format!(
        "{}/dashboard/billing/usage?start_date={start_date}&end_date={end_date}",
        ctx.parsed.api_prefix
    );
    if let Ok((200, Some(usage_body))) = ctx.get_json(&usage_url, true).await
        && let Some(cents_f64) = usage_body.get("total_usage").and_then(Value::as_f64)
        && cents_f64.is_finite()
        && cents_f64 >= 0.0
        && let Some(used) = AmountNano::from_f64_non_negative(cents_f64 / 100.0)
    {
        out.total_used = Some(used);
        if out.unlimited_quota != Some(true) {
            out.remaining_balance = Some(AmountNano(limit.0.saturating_sub(used.0)));
        }
    }
    BillingProbe::Ok
}

fn apply_openai_billing_subscription(limit: AmountNano, out: &mut ProbeOutcome) {
    if limit >= UNLIMITED_BILLING_SENTINEL {
        out.unlimited_quota = Some(true);
        out.total_granted = None;
        out.remaining_balance = None;
        out.message = Some(
            "上游令牌为无限额度（账单上限为 100000000 哨兵值），不施加自动金额上限".to_owned(),
        );
    } else {
        out.unlimited_quota = Some(false);
        out.total_granted = Some(limit);
    }
}

async fn probe_openai_billing(ctx: &ProbeHttpCtx<'_>) -> ProbeOutcome {
    let mut out = ProbeOutcome::default();
    match fill_openai_billing(ctx, &mut out).await {
        BillingProbe::Ok => {
            out.detected_vendor = Some(if ctx.parsed.is_openai_official {
                "openai".to_owned()
            } else {
                "openai_compat".to_owned()
            });
            out.status = Some(ProbeStatus::Ok);
            return out;
        }
        BillingProbe::AuthDenied if ctx.parsed.is_openai_official => {
            return ProbeOutcome {
                status: Some(ProbeStatus::Unsupported),
                detected_vendor: Some("openai".to_owned()),
                message: Some(
                    "OpenAI 官方标准 API Key 已停用 /v1/dashboard/billing 余额查询（仅组织 Admin Key 支持 Costs API），请直接使用本插件本地限额控制".to_owned(),
                ),
                ..ProbeOutcome::default()
            };
        }
        BillingProbe::AuthDenied | BillingProbe::Failed => {}
    }

    ProbeOutcome {
        status: Some(if ctx.parsed.is_openai_official {
            ProbeStatus::Unsupported
        } else {
            ProbeStatus::Error
        }),
        detected_vendor: ctx.parsed.is_openai_official.then(|| "openai".to_owned()),
        message: Some(if ctx.parsed.is_openai_official {
            "OpenAI 官方未对标准 API Key 开放余额接口，请使用本地限额控制".to_owned()
        } else {
            "OpenAI 兼容账单接口（/dashboard/billing/subscription）无有效响应".to_owned()
        }),
        ..ProbeOutcome::default()
    }
}

fn status_snapshot(now_ms: i64, status: ProbeStatus, message: &str) -> ProbeSnapshot {
    ProbeSnapshot {
        probed_at_ms: now_ms,
        status,
        detected_vendor: None,
        remaining_balance: None,
        total_granted: None,
        total_used: None,
        unlimited_quota: None,
        detected_group: None,
        detected_ratio: None,
        ratio_source: None,
        message: Some(message.to_owned()),
    }
}

#[must_use]
pub fn error_snapshot(now_ms: i64, message: &str) -> ProbeSnapshot {
    status_snapshot(now_ms, ProbeStatus::Error, message)
}

fn parse_base_url(raw: &str) -> Option<ParsedBaseUrl> {
    let without_suffix = raw.trim().split(['?', '#']).next()?;
    let trimmed = without_suffix.trim_end_matches('/');
    let (scheme, rest) = trimmed.split_once("://")?;
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return None;
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host_only = authority
        .split(':')
        .next()
        .unwrap_or(authority)
        .to_ascii_lowercase();
    let is_openai_official = host_only == "api.openai.com";

    // 若 base_url 末尾带 /v1、/v1beta 或具体接口后缀，则 site_origin 剥离版本前缀以便访问 /api/*
    let clean_path = path.trim_end_matches('/');
    let api_trimmed = clean_path
        .strip_suffix("/responses")
        .or_else(|| clean_path.strip_suffix("/chat/completions"))
        .unwrap_or(clean_path);
    let site_path = api_trimmed
        .strip_suffix("/v1beta")
        .or_else(|| api_trimmed.strip_suffix("/v1"))
        .unwrap_or(api_trimmed);

    let root_origin = format!("{scheme}://{authority}");
    let site_origin = format!("{root_origin}{site_path}");
    let api_prefix = if api_trimmed.is_empty() {
        format!("{root_origin}/v1")
    } else {
        format!("{root_origin}{api_trimmed}")
    };

    Some(ParsedBaseUrl {
        site_origin,
        root_origin,
        api_prefix,
        is_openai_official,
    })
}

fn is_newapi_token_response(body: &Value) -> bool {
    if body.get("code").and_then(Value::as_bool) == Some(false)
        || body.get("success").and_then(Value::as_bool) == Some(false)
    {
        return false;
    }
    let Some(data) = body.get("data").and_then(Value::as_object) else {
        return false;
    };
    let ok_flag = body.get("code").and_then(Value::as_bool) == Some(true)
        || body.get("success").and_then(Value::as_bool) == Some(true)
        || matches!(body.get("code").and_then(Value::as_i64), Some(0 | 200))
        || data.get("object").and_then(Value::as_str) == Some("token_usage");
    ok_flag
        && (data.contains_key("total_available")
            || data.contains_key("total_granted")
            || data.contains_key("unlimited_quota")
            || data.contains_key("remain_quota"))
}

fn extract_quota_per_unit(status_body: &Value) -> Option<u128> {
    let raw = status_body
        .get("data")
        .and_then(|d| d.get("quota_per_unit"))
        .or_else(|| status_body.get("quota_per_unit"))?;
    let val = raw
        .as_u64()
        .map(u128::from)
        .or_else(|| raw.as_f64().filter(|v| *v >= 1.0).map(|v| v as u128))?;
    (val >= 1).then_some(val)
}

fn parse_newapi_token_usage(body: &Value, quota_per_unit: u128, out: &mut ProbeOutcome) {
    let Some(data) = body.get("data").and_then(Value::as_object) else {
        return;
    };
    let mut unlimited = data.get("unlimited_quota").and_then(Value::as_bool);
    out.detected_group = data
        .get("group")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let remaining = json_non_negative_u128(
        data.get("total_available")
            .or_else(|| data.get("remain_quota")),
    )
    .and_then(|pts| AmountNano::from_quota_points(pts, quota_per_unit));
    let granted = json_non_negative_u128(data.get("total_granted"))
        .and_then(|pts| AmountNano::from_quota_points(pts, quota_per_unit));
    if let Some(pts) = json_non_negative_u128(data.get("total_used")) {
        out.total_used = AmountNano::from_quota_points(pts, quota_per_unit);
    }

    if unlimited == Some(true)
        || granted.is_some_and(|v| v >= UNLIMITED_BILLING_SENTINEL)
        || remaining.is_some_and(|v| v >= UNLIMITED_BILLING_SENTINEL)
    {
        unlimited = Some(true);
        out.remaining_balance = None;
        out.total_granted = None;
    } else {
        out.remaining_balance = remaining;
        out.total_granted = granted;
    }
    out.unlimited_quota = unlimited;
}

fn parse_newapi_pricing_ratio(
    body: &Value,
    group_hint: Option<&str>,
) -> Option<(AmountNano, String, Option<String>)> {
    let group_ratio = body
        .get("group_ratio")
        .or_else(|| body.get("data").and_then(|d| d.get("group_ratio")))
        .and_then(Value::as_object)?;
    if group_ratio.is_empty() {
        return None;
    }

    // 1. 精确（或忽略大小写）匹配用户指定或令牌返回的分组
    if let Some(group) = group_hint {
        if let Some(val) = group_ratio.get(group)
            && let Some(ratio) = parse_positive_ratio_value(val)
        {
            return Some((
                ratio,
                format!("newapi:group_ratio[{group}]"),
                Some(group.to_owned()),
            ));
        }
        if let Some((k, val)) = group_ratio
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(group))
            && let Some(ratio) = parse_positive_ratio_value(val)
        {
            return Some((ratio, format!("newapi:group_ratio[{k}]"), Some(k.clone())));
        }
    }

    // 2. 尝试 default 分组
    if let Some(val) = group_ratio.get("default")
        && let Some(ratio) = parse_positive_ratio_value(val)
    {
        return Some((
            ratio,
            "newapi:group_ratio[default]".to_owned(),
            Some("default".to_owned()),
        ));
    }

    // 3. 若站点仅有一个分组，直接采用
    if group_ratio.len() == 1
        && let Some((k, val)) = group_ratio.iter().next()
        && let Some(ratio) = parse_positive_ratio_value(val)
    {
        return Some((ratio, format!("newapi:group_ratio[{k}]"), Some(k.clone())));
    }

    None
}

fn parse_cpr_usage(body: &Value, out: &mut ProbeOutcome) -> bool {
    let Some(obj) = body.as_object() else {
        return false;
    };
    let daily = obj.get("daily").and_then(Value::as_object);
    let weekly = obj.get("weekly").and_then(Value::as_object);
    if daily.is_none() && weekly.is_none() {
        return false;
    }
    // CPR /v1/usage 特征：存在 daily/weekly 对象且包含 used/total/remaining
    let pick = weekly
        .filter(|w| w.get("total").is_some_and(|v| !v.is_null()))
        .or(daily)
        .or(weekly);
    let Some(window) = pick else {
        return false;
    };
    if !window.contains_key("used") {
        return false;
    }
    out.total_granted = extract_amount_field_map(window, &["total"]);
    out.total_used = extract_amount_field_map(window, &["used"]);
    out.remaining_balance = extract_amount_field_map(window, &["remaining"]);
    out.unlimited_quota = Some(out.total_granted.is_none());
    true
}

fn parse_sub2api_usage(body: &Value, out: &mut ProbeOutcome) -> bool {
    let root = body.get("data").filter(|v| v.is_object()).unwrap_or(body);
    let Some(obj) = root.as_object() else {
        return false;
    };

    let mut matched = false;
    if let Some(rem) = extract_amount_field_map(
        obj,
        &[
            "remaining",
            "remaining_balance",
            "balance",
            "available_balance",
            "available",
        ],
    ) {
        out.remaining_balance = Some(rem);
        matched = true;
    }
    if let Some(granted) = extract_amount_field_map(
        obj,
        &["limit", "quota", "total_limit", "total_granted", "budget"],
    ) {
        out.total_granted = Some(granted);
        matched = true;
    }
    if let Some(used) =
        extract_amount_field_map(obj, &["used", "total_used", "spent", "total_cost", "usage"])
    {
        out.total_used = Some(used);
        matched = true;
    }

    // 兼容 subscription 子对象（例如日/周/月订阅额度）
    if let Some(sub) = obj.get("subscription").and_then(Value::as_object) {
        if out.remaining_balance.is_none() {
            out.remaining_balance = extract_amount_field_map(
                sub,
                &[
                    "remaining",
                    "daily_remaining",
                    "weekly_remaining",
                    "monthly_remaining",
                ],
            );
        }
        if out.total_granted.is_none() {
            out.total_granted = extract_amount_field_map(
                sub,
                &["limit", "monthly_limit", "weekly_limit", "daily_limit"],
            );
        }
        if out.total_used.is_none() {
            out.total_used = extract_amount_field_map(
                sub,
                &["used", "monthly_used", "weekly_used", "daily_used"],
            );
        }
        if out.remaining_balance.is_some()
            || out.total_granted.is_some()
            || out.total_used.is_some()
        {
            matched = true;
        }
    }

    if let Some((ratio, source)) = extract_sub2api_multiplier(root, "sub2api:usage") {
        out.detected_ratio = Some(ratio);
        out.ratio_source = Some(source);
        matched = true;
    }

    if let Some(group) = obj
        .get("group")
        .and_then(|g| g.as_str().or_else(|| g.get("name").and_then(Value::as_str)))
        .or_else(|| obj.get("group_name").and_then(Value::as_str))
    {
        let trimmed = group.trim();
        if !trimmed.is_empty() {
            out.detected_group = Some(trimmed.to_owned());
        }
    }

    matched
}

fn extract_sub2api_multiplier(root: &Value, prefix: &str) -> Option<(AmountNano, String)> {
    let candidates = [
        ("rate_multiplier", root.get("rate_multiplier")),
        (
            "account_rate_multiplier",
            root.get("account_rate_multiplier"),
        ),
        ("group_rate_multiplier", root.get("group_rate_multiplier")),
        ("multiplier", root.get("multiplier")),
        ("ratio", root.get("ratio")),
        (
            "group.rate_multiplier",
            root.get("group").and_then(|g| g.get("rate_multiplier")),
        ),
        (
            "billing.rate_multiplier",
            root.get("billing").and_then(|b| b.get("rate_multiplier")),
        ),
        (
            "data.rate_multiplier",
            root.get("data").and_then(|d| d.get("rate_multiplier")),
        ),
    ];
    for (label, value) in candidates {
        if let Some(v) = value
            && let Some(ratio) = parse_positive_ratio_value(v)
        {
            return Some((ratio, format!("{prefix}:{label}")));
        }
    }
    None
}

fn parse_positive_ratio_value(val: &Value) -> Option<AmountNano> {
    AmountNano::from_json_value(val).filter(|r| r.is_valid_ratio())
}

fn extract_amount_field(body: &Value, keys: &[&str]) -> Option<AmountNano> {
    body.as_object()
        .and_then(|map| extract_amount_field_map(map, keys))
}

fn extract_amount_field_map(
    map: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<AmountNano> {
    keys.iter()
        .filter_map(|key| map.get(*key))
        .find_map(AmountNano::from_json_value)
}

fn json_non_negative_u128(val: Option<&Value>) -> Option<u128> {
    let val = val?;
    if let Some(u) = val.as_u64() {
        return Some(u128::from(u));
    }
    if let Some(f) = val.as_f64()
        && f.is_finite()
        && f >= 0.0
    {
        return Some(f.round() as u128);
    }
    if let Some(s) = val.as_str() {
        return s.trim().parse::<u128>().ok();
    }
    None
}

fn utc_date_range(now_ms: i64, lookback_days: i64) -> (String, String) {
    let end_days = now_ms.div_euclid(MS_PER_DAY) + 1;
    let start_days = end_days - lookback_days;
    let (sy, sm, sd) = civil_from_days(start_days);
    let (ey, em, ed) = civil_from_days(end_days);
    (
        format!("{sy:04}-{sm:02}-{sd:02}"),
        format!("{ey:04}-{em:02}-{ed:02}"),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_base_urls_cleanly() {
        let p = parse_base_url("https://relay.example.com/v1/").unwrap();
        assert_eq!(p.site_origin, "https://relay.example.com");
        assert_eq!(p.root_origin, "https://relay.example.com");
        assert_eq!(p.api_prefix, "https://relay.example.com/v1");
        assert!(!p.is_openai_official);

        let sub =
            parse_base_url("https://relay.example.com/gw/v1/chat/completions?foo=1#bar").unwrap();
        assert_eq!(sub.site_origin, "https://relay.example.com/gw");
        assert_eq!(sub.root_origin, "https://relay.example.com");
        assert_eq!(sub.api_prefix, "https://relay.example.com/gw/v1");

        let resp = parse_base_url("https://relay.example.com/v1/responses").unwrap();
        assert_eq!(resp.site_origin, "https://relay.example.com");
        assert_eq!(resp.api_prefix, "https://relay.example.com/v1");

        let oai = parse_base_url("https://api.openai.com/v1").unwrap();
        assert!(oai.is_openai_official);

        assert!(parse_base_url("ftp://relay.example.com/v1").is_none());
        assert!(parse_base_url("https://user@relay.example.com/v1").is_none());
    }

    #[test]
    fn parses_newapi_balance_and_group_ratio() {
        let token_resp = json!({
            "code": true,
            "data": {
                "total_granted": 5_000_000,
                "total_used": 1_250_000,
                "total_available": 3_750_000,
                "unlimited_quota": false,
                "group": "vip"
            }
        });
        let mut out = ProbeOutcome::default();
        assert!(is_newapi_token_response(&token_resp));
        parse_newapi_token_usage(&token_resp, 500_000, &mut out);
        assert_eq!(out.total_granted.unwrap().to_decimal_string(), "10");
        assert_eq!(out.total_used.unwrap().to_decimal_string(), "2.5");
        assert_eq!(out.remaining_balance.unwrap().to_decimal_string(), "7.5");
        assert_eq!(out.detected_group.as_deref(), Some("vip"));

        assert_eq!(
            extract_quota_per_unit(&json!({ "data": { "quota_per_unit": 500_000 } })),
            Some(500_000)
        );
        assert_eq!(
            extract_quota_per_unit(&json!({ "quota_per_unit": 1000.0 })),
            Some(1000)
        );

        let pricing = json!({
            "group_ratio": {
                "default": 1,
                "vip": 0.5
            }
        });
        let (ratio, source, grp) =
            parse_newapi_pricing_ratio(&pricing, out.detected_group.as_deref()).unwrap();
        assert_eq!(ratio.to_decimal_string(), "0.5");
        assert_eq!(source, "newapi:group_ratio[vip]");
        assert_eq!(grp.as_deref(), Some("vip"));
    }

    #[test]
    fn parses_cpr_and_sub2api_subscription_usage_and_dates() {
        let cpr_resp = json!({
            "daily": { "used": "1.2", "total": "5", "remaining": "3.8" },
            "weekly": { "used": "4", "total": "20", "remaining": "16" }
        });
        let mut cpr_out = ProbeOutcome::default();
        assert!(parse_cpr_usage(&cpr_resp, &mut cpr_out));
        assert_eq!(cpr_out.total_granted.unwrap().to_decimal_string(), "20");
        assert_eq!(cpr_out.total_used.unwrap().to_decimal_string(), "4");
        assert_eq!(cpr_out.remaining_balance.unwrap().to_decimal_string(), "16");
        assert_eq!(cpr_out.unlimited_quota, Some(false));

        let sub_resp = json!({
            "data": {
                "subscription": {
                    "monthly_limit": "50",
                    "monthly_used": "12.5",
                    "monthly_remaining": "37.5"
                },
                "group": { "name": "pro", "rate_multiplier": "0.8" }
            }
        });
        let mut sub_out = ProbeOutcome::default();
        assert!(parse_sub2api_usage(&sub_resp, &mut sub_out));
        assert_eq!(sub_out.total_granted.unwrap().to_decimal_string(), "50");
        assert_eq!(sub_out.total_used.unwrap().to_decimal_string(), "12.5");
        assert_eq!(
            sub_out.remaining_balance.unwrap().to_decimal_string(),
            "37.5"
        );
        assert_eq!(sub_out.detected_group.as_deref(), Some("pro"));
        assert_eq!(sub_out.detected_ratio.unwrap().to_decimal_string(), "0.8");
        assert_eq!(
            sub_out.ratio_source.as_deref(),
            Some("sub2api:usage:group.rate_multiplier")
        );

        // 2027-01-02 UTC -> end_date 2027-01-03, start_date 90 days prior = 2026-10-05
        let jan2_2027 = crate::cycle::days_from_civil(2027, 1, 2) * MS_PER_DAY;
        assert_eq!(
            utc_date_range(jan2_2027, 90),
            ("2026-10-05".to_owned(), "2027-01-03".to_owned())
        );
    }

    #[test]
    fn treats_100m_billing_sentinel_as_unlimited() {
        let mut out = ProbeOutcome::default();
        let sentinel = AmountNano::parse_decimal("100000000").unwrap();
        apply_openai_billing_subscription(sentinel, &mut out);
        assert_eq!(out.unlimited_quota, Some(true));
        assert!(out.total_granted.is_none());
        assert!(out.remaining_balance.is_none());

        let token_unlimited = json!({
            "success": true,
            "data": {
                "object": "token_usage",
                "total_granted": 50_000_000_000_000_u64,
                "total_used": 17_380,
                "total_available": 49_999_999_982_620_u64,
                "unlimited_quota": true
            }
        });
        assert!(is_newapi_token_response(&token_unlimited));
        let mut out2 = ProbeOutcome::default();
        parse_newapi_token_usage(&token_unlimited, 500_000, &mut out2);
        assert_eq!(out2.unlimited_quota, Some(true));
        assert!(out2.remaining_balance.is_none());
        assert!(out2.total_granted.is_none());
        assert_eq!(out2.total_used.unwrap().to_decimal_string(), "0.03476");
    }

    #[test]
    fn parses_sub2api_usage_and_computes_anchored_limit() {
        let resp = json!({
            "balance": 12.5,
            "used": 7.5,
            "limit": 20,
            "rate_multiplier": 0.5,
            "group": "codex-half"
        });
        let mut out = ProbeOutcome::default();
        assert!(parse_sub2api_usage(&resp, &mut out));
        assert_eq!(out.remaining_balance.unwrap().to_decimal_string(), "12.5");
        assert_eq!(out.detected_ratio.unwrap().to_decimal_string(), "0.5");

        let ratio = AmountNano::parse_decimal("0.5").unwrap();
        // 初始：U=0, B=10, r=0.5 -> 上限 20
        let (limit0, used_ratio, is_default) = compute_anchored_upstream_limit(
            AmountNano::parse_decimal("10").unwrap(),
            Some(ratio),
            AmountNano::ZERO,
        )
        .unwrap();
        assert_eq!(limit0.to_decimal_string(), "20");
        assert_eq!(used_ratio.to_decimal_string(), "0.5");
        assert!(!is_default);

        // 消费 8 后上游余额降为 6：U=8, B=6, r=0.5 -> 上限保持 20，不缩水
        let (limit1, _, _) = compute_anchored_upstream_limit(
            AmountNano::parse_decimal("6").unwrap(),
            Some(ratio),
            AmountNano::parse_decimal("8").unwrap(),
        )
        .unwrap();
        assert_eq!(limit1.to_decimal_string(), "20");

        // 无倍率时默认 1x
        let (limit_def, r_def, is_def) = compute_anchored_upstream_limit(
            AmountNano::parse_decimal("10").unwrap(),
            None,
            AmountNano::ZERO,
        )
        .unwrap();
        assert_eq!(limit_def.to_decimal_string(), "10");
        assert_eq!(r_def.to_decimal_string(), "1");
        assert!(is_def);

        // 余额耗尽（B=0, U=0）-> 上限 0（立即触顶）
        let (limit_zero, _, _) =
            compute_anchored_upstream_limit(AmountNano::ZERO, Some(ratio), AmountNano::ZERO)
                .unwrap();
        assert!(limit_zero.is_zero());
    }
}
