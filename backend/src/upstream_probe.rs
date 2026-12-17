use gateway_plugin_sdk::client::HostClient;
use serde_json::Value;

use crate::{
    cycle::{MS_PER_DAY, civil_from_days},
    host_api::{account_http_get, get_account_credential},
    model::{ProbeConfig, ProbeSnapshot, ProbeStatus, UpstreamVendor},
    money::AmountNano,
};

const DEFAULT_NEWAPI_QUOTA_PER_UNIT: u128 = 500_000;
const MIN_RATIO_NANO: u128 = 1_000_000; // 0.001
const MAX_RATIO_NANO: u128 = 1_000_000_000_000; // 1000.0

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedBaseUrl {
    /// 站点根地址（例如 https://relay.example.com 或带固定子路径的根）
    site_origin: String,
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

/// 按倍率计算生效金额上限：`生效上限 = 基准金额 ÷ 倍率`。
/// 基准金额优先取用户输入；仅当 `allow_upstream_anchor` 显式开启时，才回退到上游总额度。
/// 返回 `Some((生效上限, 所用基准))`；倍率越界或缺少基准时返回 `None`。
/// 结果只用于评估与展示，不回写用户策略。
#[must_use]
pub fn compute_ratio_adjusted_limit(
    base_amount: Option<AmountNano>,
    ratio: AmountNano,
    snapshot: &ProbeSnapshot,
    allow_upstream_anchor: bool,
) -> Option<(AmountNano, AmountNano)> {
    if ratio.0 < MIN_RATIO_NANO || ratio.0 > MAX_RATIO_NANO {
        return None;
    }
    let upstream_anchor = || {
        if !allow_upstream_anchor {
            return None;
        }
        // 只用总额度：剩余余额随使用递减，用作基准会让限额随用量收缩（相当于重复扣减）
        snapshot
            .total_granted
            .as_deref()
            .and_then(|s| AmountNano::parse_decimal(s).ok())
            .filter(|v| !v.is_zero())
    };
    let anchor = base_amount
        .filter(|v| !v.is_zero())
        .or_else(upstream_anchor)?;
    let adjusted = anchor.divide_by_ratio(ratio)?;
    if adjusted.is_zero() {
        return None;
    }
    Some((adjusted, anchor))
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
        return ProbeSnapshot {
            probed_at_ms: now_ms,
            status: ProbeStatus::AccountDisabled,
            detected_vendor: None,
            remaining_balance: None,
            total_granted: None,
            total_used: None,
            unlimited_quota: None,
            detected_group: None,
            detected_ratio: None,
            ratio_source: None,
            message: Some("账号当前已停用；受管账号代理探测仅对已启用账号可用".to_owned()),
        };
    }

    let cred = match get_account_credential(host, account_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return error_snapshot(now_ms, "账号不存在或已被删除");
        }
        Err(_) => {
            return error_snapshot(now_ms, "无法读取账号凭据");
        }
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
        // 只要发起探测（无论定时还是手动点「查余额/倍率」），均同时尝试获取倍率
        want_ratio: true,
        now_ms,
    };

    let outcome = match config.vendor {
        UpstreamVendor::Newapi => probe_newapi(&ctx).await,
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
    want_ratio: bool,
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

    // 1. 优先探测 New API / One API（/api/usage/token + /api/pricing）
    let newapi = probe_newapi(ctx).await;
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

async fn probe_newapi(ctx: &ProbeHttpCtx<'_>) -> ProbeOutcome {
    let mut out = ProbeOutcome::default();
    let origin = &ctx.parsed.site_origin;

    // 1. 尝试 /api/usage/token
    let token_url = format!("{origin}/api/usage/token");
    let mut quota_per_unit = DEFAULT_NEWAPI_QUOTA_PER_UNIT;
    let mut got_balance = false;

    if let Ok((200, Some(body))) = ctx.get_json(&token_url, true).await
        && is_newapi_token_response(&body)
    {
        // 读取 /api/status 以确认站点自定义 quota_per_unit（失败则用默认 500_000）
        let status_url = format!("{origin}/api/status");
        if let Ok((200, Some(status_body))) = ctx.get_json(&status_url, false).await
            && let Some(qpu) = extract_quota_per_unit(&status_body)
        {
            quota_per_unit = qpu;
        }
        parse_newapi_token_usage(&body, quota_per_unit, &mut out);
        out.detected_vendor = Some("newapi".to_owned());
        got_balance = true;
    }

    // 2. 若需要倍率（或未能从 /api/usage/token 查到余额），查询 /api/pricing
    let mut got_ratio = false;
    if ctx.want_ratio {
        let pricing_url = format!("{origin}/api/pricing");
        if let Ok((200, Some(pricing_body))) = ctx.get_json(&pricing_url, true).await {
            let group_lookup = ctx
                .group_hint
                .filter(|g| !g.trim().is_empty())
                .or(out.detected_group.as_deref());
            if let Some((ratio, source, resolved_group)) =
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
            }
        }
    }

    if got_balance || got_ratio {
        out.status = Some(if got_balance {
            ProbeStatus::Ok
        } else {
            ProbeStatus::Partial
        });
        if !got_balance && got_ratio {
            out.message =
                Some("已从 New API /api/pricing 探测到分组倍率，但未获取到令牌余额".to_owned());
        }
        return out;
    }

    ProbeOutcome {
        status: Some(ProbeStatus::Error),
        message: Some(
            "New API 余额/倍率接口（/api/usage/token、/api/pricing）无有效响应".to_owned(),
        ),
        ..ProbeOutcome::default()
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
    if !prefer_cpr && ctx.want_ratio && out.detected_ratio.is_none() {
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

async fn probe_openai_billing(ctx: &ProbeHttpCtx<'_>) -> ProbeOutcome {
    let sub_url = format!("{}/dashboard/billing/subscription", ctx.parsed.api_prefix);
    let mut out = ProbeOutcome::default();

    match ctx.get_json(&sub_url, true).await {
        Ok((200, Some(body))) => {
            if let Some(limit) =
                extract_amount_field(&body, &["hard_limit_usd", "system_hard_limit_usd"])
            {
                out.total_granted = Some(limit);
                out.detected_vendor = Some(if ctx.parsed.is_openai_official {
                    "openai".to_owned()
                } else {
                    "openai_compat".to_owned()
                });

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
                    let rem = AmountNano(limit.0.saturating_sub(used.0));
                    out.remaining_balance = Some(rem);
                }
                out.status = Some(ProbeStatus::Ok);
                return out;
            }
        }
        Ok((401 | 403, _)) if ctx.parsed.is_openai_official => {
            return ProbeOutcome {
                status: Some(ProbeStatus::Unsupported),
                detected_vendor: Some("openai".to_owned()),
                message: Some(
                    "OpenAI 官方标准 API Key 已停用 /v1/dashboard/billing 余额查询（仅组织 Admin Key 支持 Costs API），请直接使用本插件本地限额控制".to_owned(),
                ),
                ..ProbeOutcome::default()
            };
        }
        _ => {}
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

#[must_use]
pub fn error_snapshot(now_ms: i64, message: &str) -> ProbeSnapshot {
    ProbeSnapshot {
        probed_at_ms: now_ms,
        status: ProbeStatus::Error,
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

fn parse_base_url(raw: &str) -> Option<ParsedBaseUrl> {
    let trimmed = raw.trim().trim_end_matches('/');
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

    // 若 base_url 末尾带 /v1 或 /v1beta，则 site_origin 剥离版本前缀以便访问 /api/usage/token、/api/pricing
    let clean_path = path.trim_end_matches('/');
    let site_path = clean_path
        .strip_suffix("/v1beta")
        .or_else(|| clean_path.strip_suffix("/v1"))
        .unwrap_or(clean_path);

    let site_origin = format!("{scheme}://{authority}{site_path}");
    let api_prefix = if clean_path.is_empty() {
        format!("{scheme}://{authority}/v1")
    } else {
        trimmed.to_owned()
    };

    Some(ParsedBaseUrl {
        site_origin,
        api_prefix,
        is_openai_official,
    })
}

fn is_newapi_token_response(body: &Value) -> bool {
    let ok_flag = body
        .get("code")
        .and_then(Value::as_bool)
        .or_else(|| body.get("success").and_then(Value::as_bool))
        .unwrap_or(false);
    let Some(data) = body.get("data").and_then(Value::as_object) else {
        return false;
    };
    ok_flag
        && (data.contains_key("total_available")
            || data.contains_key("total_granted")
            || data.contains_key("unlimited_quota"))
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
    out.unlimited_quota = data.get("unlimited_quota").and_then(Value::as_bool);
    out.detected_group = data
        .get("group")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some(pts) = json_non_negative_u128(data.get("total_available")) {
        out.remaining_balance = AmountNano::from_quota_points(pts, quota_per_unit);
    }
    if let Some(pts) = json_non_negative_u128(data.get("total_granted")) {
        out.total_granted = AmountNano::from_quota_points(pts, quota_per_unit);
    }
    if let Some(pts) = json_non_negative_u128(data.get("total_used")) {
        out.total_used = AmountNano::from_quota_points(pts, quota_per_unit);
    }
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

    // 1. 精确匹配用户指定或令牌返回的分组
    if let Some(group) = group_hint
        && let Some(val) = group_ratio.get(group)
        && let Some(ratio) = parse_positive_ratio_value(val)
    {
        return Some((
            ratio,
            format!("newapi:group_ratio[{group}]"),
            Some(group.to_owned()),
        ));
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
    let parsed = match val {
        Value::String(s) => AmountNano::parse_decimal(s).ok()?,
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                AmountNano::parse_decimal(&u.to_string()).ok()?
            } else {
                AmountNano::from_f64_non_negative(n.as_f64()?)?
            }
        }
        _ => return None,
    };
    (parsed.0 >= MIN_RATIO_NANO && parsed.0 <= MAX_RATIO_NANO).then_some(parsed)
}

fn extract_amount_field(body: &Value, keys: &[&str]) -> Option<AmountNano> {
    body.as_object()
        .and_then(|map| extract_amount_field_map(map, keys))
}

fn extract_amount_field_map(
    map: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<AmountNano> {
    for &key in keys {
        let Some(val) = map.get(key) else {
            continue;
        };
        let parsed = match val {
            Value::String(s) => AmountNano::parse_decimal(s).ok(),
            Value::Number(n) => n
                .as_u64()
                .and_then(|u| AmountNano::parse_decimal(&u.to_string()).ok())
                .or_else(|| n.as_f64().and_then(AmountNano::from_f64_non_negative)),
            _ => None,
        };
        if parsed.is_some() {
            return parsed;
        }
    }
    None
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
        assert_eq!(p.api_prefix, "https://relay.example.com/v1");
        assert!(!p.is_openai_official);

        let oai = parse_base_url("https://api.openai.com/v1").unwrap();
        assert!(oai.is_openai_official);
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
    fn parses_sub2api_usage_and_computes_adjusted_limit() {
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

        let snap = ProbeSnapshot {
            probed_at_ms: 1000,
            status: ProbeStatus::Ok,
            detected_vendor: Some("sub2api".into()),
            remaining_balance: Some("12.5".into()),
            total_granted: Some("20".into()),
            total_used: Some("7.5".into()),
            unlimited_quota: Some(false),
            detected_group: Some("codex-half".into()),
            detected_ratio: Some("0.5".into()),
            ratio_source: Some("sub2api:usage:rate_multiplier".into()),
            message: None,
        };
        let (adjusted, anchor) = compute_ratio_adjusted_limit(
            Some(AmountNano::parse_decimal("10").unwrap()),
            AmountNano::parse_decimal("0.5").unwrap(),
            &snap,
            false,
        )
        .unwrap();
        assert_eq!(anchor.to_decimal_string(), "10");
        assert_eq!(adjusted.to_decimal_string(), "20");

        // 未设置基准金额时，只有显式开启才会回退到上游总额度（不使用剩余余额）
        let ratio = AmountNano::parse_decimal("0.5").unwrap();
        assert!(compute_ratio_adjusted_limit(None, ratio, &snap, false).is_none());
        let (fallback, anchor) = compute_ratio_adjusted_limit(None, ratio, &snap, true).unwrap();
        assert_eq!(anchor.to_decimal_string(), "20");
        assert_eq!(fallback.to_decimal_string(), "40");
        let mut no_grant = snap.clone();
        no_grant.total_granted = None;
        assert!(compute_ratio_adjusted_limit(None, ratio, &no_grant, true).is_none());
    }
}
