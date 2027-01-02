# CPR API Account Quota

[![Build & Package](https://github.com/moyuem/cpr-api-account-quota/actions/workflows/build-package.yml/badge.svg)](https://github.com/moyuem/cpr-api-account-quota/actions/workflows/build-package.yml)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE)

面向 [Codex Proxy RS (CPR)](https://github.com/zyycn/codex-proxy-rs) 的独立网关插件（`cpr-community.api-account-quota`），为全平台（`openai`、`xai`、`antigravity`）的 **API Key 账号** 提供多维度额度控制，达到限额时自动停止调用，支持自定义首个周期、上游余额与倍率探测及按倍率自动折算金额上限，并在管理页面、命令行和宿主原生「账号管理」菜单中便捷重置额度。

---

## 功能特性

- **精准作用域**：仅作用于 `authentication_kind == "api_key"` 的账号，自动忽略 OAuth 订阅账号。
- **简洁的策略模式**：仅保留 **「自定义限额（`custom`）」** 与 **「不限额（`unlimited`）」** 两种模式，去除多余继承层级。
- **多维限额与灵活重置周期**：
  - 支持 **金额（9 位小数定点运算，零浮点误差，不限币种）**、**总 Token 数**、**请求次数** 三个维度，任一触顶即停止调用。
  - 支持 **手动重置（`manual`）**、**每日 24 小时（`daily`）**、**每周 7 天（`weekly`）** 与 **每月自然月（`monthly`）** 四种周期，从保存策略时刻开始计算。
  - **自定义首个周期**：支持指定首个周期剩余天数（如本周只剩 4 天则填 `4`，4 天后自动首次重置，后续自动按完整 7 天/自然月滚动）。
  - 支持预警比例（`warningPercent`）与提前止损比例（`stopPercent`），并显式统计或按兜底单价折算无宿主定价（`cost = unknown`）的请求。
- **上游 API Key 余额查询与倍率自动探测（可选）**：
  - 经宿主受管账号代理（`HostClient::http().account`）查询常见上游余额与倍率：
    - **New API / One API / Veloera**：查询 `/api/usage/token/`、`/api/status`（`quota_per_unit`）与 `/api/pricing`（`group_ratio`），并在令牌接口未开放时回退 OpenAI 兼容账单并自动识别 `100000000` 无限额哨兵值；
    - **Sub2API**：查询 `/v1/usage` 与 `/v1/sub2api/billing`（`balance` / `subscription` / `rate_multiplier`）；
    - **上游 CPR 网关**：查询 `/v1/usage`；
    - **OpenAI 官方 / 兼容账单**：探测 `/v1/dashboard/billing/subscription` 与 `/usage`（对官方标准 Key 403/401 给出清晰说明）。
  - **上游余额 ÷ 倍率自动限额（探测点锚定 + 实测反推倍率）**：开启「按上游余额 ÷ 倍率自动计算金额上限」后无需手填金额上限（勾选后禁用手填输入框）；每次探测按 `生效金额上限 = 探测时刻周期已用 + 上游剩余余额 ÷ 倍率` 计算，并在有真实消费后自动按 `Δ上游已用 ÷ Δ本地计价` 实测反推综合倍率（优先于静态 `/api/pricing`，无视 `model_ratio` 折扣与隐藏分组；未校准且无接口倍率时默认 `1x`）。
  - **低频定时轮询**：默认每 **15 分钟** 探测一次（可全局或单账号调整，范围 `5–1440` 分钟），并支持随时点击「查余额/倍率」手动触发。
- **调度过滤为主、原生停用兜底**：
  - 限额拦截以 `scheduler v6` `Delegate { rules: [Exclude] }` 为准，调度器只读进程内快照，稳态下不发起任何宿主回调；
  - 可选在触顶时经 `admin().dispatch` 停用原生账号作为兜底；管理员在本周期内手动启用后，插件不再与其对抗；
  - 重置入口：**插件管理页**、**CLI**；「原生账号重新启用即清零」改为显式开关（默认关闭）。
- **实时累计 + 周期权威对账 + 状态平滑迁移**：
  - `observer v2` 实时增量只保存在进程内存，不逐请求写库；`maintenance` 约每 30 秒按单调水位增量扫描宿主权威用量补漏；
  - 内置 `STATE_MIGRATE`（`schema v1 / v2 -> v3`），支持从 `v0.1.0`（及 schema v2 的早期构建）平滑升级。

---

## 兼容性与能力声明

| 项目 | 说明 |
| --- | --- |
| 插件 ID | `cpr-community.api-account-quota` |
| 插件版本 | `0.2.0` |
| 清单 / 协议版本 | `manifestVersion: 2` / `protocolVersion: 9` |
| 兼容宿主版本 | `codex-proxy-rs >=3.72.0-rc.2, <4.0.0`（覆盖 `v3.72.0-rc.2+` 与后续 `<4.0.0` 正式版；`v3.70.0`/`v3.71.0` 请使用 `v0.1.7`） |
| 固定 SDK / CLI 提交 | `3ba32a0be4d941e073207a4a6a8064304f83c9de` |
| 预构建目标平台 | `x86_64-unknown-linux-gnu`（可按需自行交叉编译 ARM64 / macOS） |
| 声明扩展能力 | `scheduler (v6)`、`observer (v2)`、`maintenance (v1)`、`management (v2)`、`command_line (v1)` |
| 私有状态命名空间 | `account_quotas`（策略，schema v3，可自 v1 / v2 迁移）、`quota_ledgers`（对账账本，v1）、`quota_probes`（探测快照，schema v3，可自 v1 / v2 迁移） |

---

## 安装指南

> [!IMPORTANT]
> CPR 插件采用 `trustedProcess` 完整信任模型运行，与网关共享系统身份且无沙箱隔离。安装或升级前请核对来源与 SHA-256 摘要。

### 方式一：在 CPR 管理端通过 GitHub 安装（推荐）

1. 打开 CPR 管理端 **「插件管理 → 安装插件 → GitHub」**。
2. 仓库填写 `moyuem/cpr-api-account-quota`（安装最新稳定版时标签留空）。
3. 预检核对名称、版本、目标平台与 SHA-256 后确认安装。所有配置项均带默认值，安装后将自动启用。

### 方式二：手动上传安装包

从 [Releases](https://github.com/moyuem/cpr-api-account-quota/releases) 下载对应平台的 `cpr-community.api-account-quota-<version>-<target>.tar.gz` 并核对 `.sha256`，在管理端 **「插件管理 → 安装插件 → 上传包」** 上传启用。

---

## 配置说明

在 CPR 管理端 **「插件管理 → API 账号额度限制 → 设置」** 中可调整全局参数：

| 参数 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `autoDisableOnLimit` | `boolean` | `true` | 触顶后再调用宿主接口停用该原生账号作为兜底；管理员在本周期内手动启用后不再自动停用 |
| `autoResetOnNativeReenable` | `boolean` | `false` | 在原生「账号管理 → 更多操作」点击「启用」或「重置状态」恢复被本插件停用且仍触顶的账号时，自动清零本周期额度。原生启用信号含义不唯一、清零不可撤销，默认关闭 |
| `enforceOnPinnedSession` | `boolean` | `true` | 触顶后是否同时拦截已固定续接会话（`pinned`）；关闭时允许已有续接链自然结束 |
| `warningPercent` | `integer` (`1–99`) | `80` | 任一已启用限额维度达到该百分比时在管理页标黄预警 |
| `stopPercent` | `integer` (`50–100`) | `100` | 默认停止调度比例；下调（如 `95`）可为并发在途请求预留软上限缓冲 |
| `timezoneOffsetMinutes` | `integer` (`-720–840`) | `480` | 自然月周期重置的时区偏移（分钟），UTC+8 为 `480`，UTC 为 `0` |
| `unknownCostMode` | `enum` | `warn_only` | 无宿主定价请求策略：`warn_only`（仅计数告警）或 `fallback_per_1m_tokens`（按总 Token 兜底折算） |
| `fallbackAmountPer1MTokens` | `string` | `"0"` | `fallback_per_1m_tokens` 模式下每百万 Token 的折算单价 |
| `upstreamProbeIntervalMinutes` | `integer` (`5–1440`) | `15` | 开启上游余额/倍率定时探测时的默认轮询间隔（分钟） |

---

## 使用方式

### 1. 管理页面

在 CPR 左侧插件导航打开 **「API 账号额度」** 页面：

- 查看所有 API Key 账号的 **金额 / 总 Token / 请求次数** 进度条、周期起点、下次自动重置时间与上游余额/倍率探测结果；
- 点击单账号 **「设置限额」** 选择 **「自定义限额」** 或 **「不限额」**，配置周期（手动 / 每日 24 小时 / 每周 7 天 / 每月自然月）、首个周期剩余天数及上游余额/倍率探测选项；
- 点击 **「查余额/倍率」** 立即探测当前账号上游余额与倍率；
- 点击 **「重置额度」** 一键清零当前周期用量（默认同步恢复原生启用状态）。

### 2. 原生「账号管理」菜单的处理

API 账号触顶后若被插件停用，管理员在原生 **「账号管理 → 该账号更多操作」** 中点击 **「启用」** 或 **「重置状态」** 后，插件会在下一轮维护对账（约 30 秒内）复核账号实时状态：

- `autoResetOnNativeReenable = false`（默认）：清除「由插件停用」标记，**本周期内不再自动停用**该原生账号；但用量仍触顶，调度过滤会继续拦截新请求，需在插件页「重置额度」或调高限额才会恢复调度；
- `autoResetOnNativeReenable = true`：视为恢复意图，清零本周期额度并恢复调用。

若因周期翻转、调高限额、倍率变化或重置而不再触顶，插件会自动恢复它此前停用的原生账号。

### 3. CLI 命令行

```bash
# 查看所有 API 账号额度与上游探测状态
codex-proxy-rs plugin <instance-id> list

# 设置自定义限额：每周（7天）、首个周期只剩 4 天、按上游余额 ÷ 倍率自动限额
codex-proxy-rs plugin <instance-id> set-limit \
  --account-id acct_xxx \
  --mode custom \
  --cycle weekly \
  --first-cycle-days 4 \
  --probe-enabled true \
  --probe-vendor auto \
  --probe-interval 15 \
  --auto-adjust-ratio true

# 将账号设为不限额
codex-proxy-rs plugin <instance-id> set-limit --account-id acct_xxx --mode unlimited

# 立即探测指定账号的上游余额与倍率
codex-proxy-rs plugin <instance-id> probe --account-id acct_xxx

# 手动重置额度并恢复启用
codex-proxy-rs plugin <instance-id> reset --account-id acct_xxx --reenable true

# 立即触发权威用量对账
codex-proxy-rs plugin <instance-id> sync
```

---

## 架构说明（v0.2.0）

- **状态拆分**：策略（含周期排期与原生停用标记）、对账账本、探测快照分别存放在三个命名空间，按变更频率独立写入；倍率折算后的金额上限是派生值，只在评估时计算，不回写用户策略。
- **单写者**：每个插件实例只有一个进程，进程内缓存即权威视图；每个账号一把写锁，写入直接以缓存版本做 CAS，冲突时才回源。
- **统一转换**：周期翻转与原生启停的决策集中在 `transitions.rs` 的纯函数中，调度、观察、对账、管理与 CLI 共用同一个执行器；总览接口只读，到期未落库的周期按新周期展示。
- **对账**：水位在近 1 小时内的账号共用一次全量扫描，落后账号单独扫描；每个账号的失败相互隔离；每轮最多探测 3 个到期账号、单次探测限时 40 秒；管理页全量同步不含探测，与维护对账互斥（进行中返回 409）。
- **只追踪已配置账号**：只有保存过策略（含「不限额」）的 API 账号才会累计用量；未配置的账号在管理页显示为「未配置」。

### 从 v0.1.0 升级

宿主迁移协议只允许改写原有记录，因此 `schema v3` 迁移只保留策略、周期排期与停用标记：旧账本累计在升级后第一轮对账时从本周期起点重新扫描宿主权威用量重建（若宿主请求明细保留期短于当前周期，早于保留期的用量无法恢复），探测快照会在下次探测时重新生成。已安装实例保留原有配置值并兼容忽略 `v0.1.0` 已移除的 `default*` 字段及旧名 `fallbackUsdPer1MTokens`（`autoResetOnNativeReenable` 的新默认值只影响新安装）；若升级后打开「插件设置」看到 JSON 编辑框，删掉旧字段并保存即可切回表单模式。

## 本地开发与自行打包

前置环境：Rust `1.99.1`（含 `rustfmt`、`clippy`）、Node.js `24`、`pnpm 12.6`。

```bash
chmod +x scripts/package.sh
TARGET=x86_64-unknown-linux-gnu ./scripts/package.sh
```

---

## License

本项目基于 [Apache-2.0](LICENSE) 协议开源。
