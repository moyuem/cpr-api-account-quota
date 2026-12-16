# CPR API Account Quota

[![Build & Package](https://github.com/moyuem/cpr-api-account-quota/actions/workflows/build-package.yml/badge.svg)](https://github.com/moyuem/cpr-api-account-quota/actions/workflows/build-package.yml)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE)

面向 [Codex Proxy RS (CPR)](https://github.com/zyycn/codex-proxy-rs) 的独立网关插件（`cpr-community.api-account-quota`），为全平台（`openai`、`xai`、`antigravity`）的 **API Key 账号** 提供多维度额度控制，达到限额时自动停止调用，并支持在管理页面、命令行及宿主原生「账号管理」菜单中便捷重置额度。

---

## 功能特性

- **精准作用域**：仅作用于 `authentication_kind == "api_key"` 的账号，自动忽略 OAuth 订阅账号。
- **多维限额与精确计费**：
  - 支持 **USD 金额（9 位小数定点运算，零浮点误差）**、**总 Token 数**、**请求次数** 三个维度，任一触顶即停止调用。
  - 支持 **全局默认策略 + 单账号独立覆盖 / 豁免**。
  - 支持 **手动充值包模式（`manual`）** 与按配置时区偏移自动滚动的 **每日（`daily`）/ 每周（`weekly`）/ 每月（`monthly`）** 周期。
  - 支持预警比例（`warningPercent`）与提前止损比例（`stopPercent`，为高并发在途请求预留软上限缓冲），并显式统计或按兜底单价折算无宿主定价（`cost = unknown`）的请求。
- **双保险停止调用**：
  - **毫秒级调度拦截**：通过 `scheduler v4` 返回 `DelegateFiltered`，立即从候选账号池排除已触顶账号。
  - **持久化原生停用**：触顶时同步经 `HostClient::dispatch_http` 调用原生接口停用该账号（可关闭），确保插件重启、停用或与其他调度插件共存时仍不会误调。
- **多入口额度重置（含原生账号菜单联动）**：
  - **插件独立管理页面**：左侧插件导航进入 **「API 账号额度」**，按账号查看实时进度、编辑限额、一键重置并恢复启用。
  - **原生账号菜单联动**：当账号因触顶被本插件自动停用后，直接在 CPR 原生 **「账号管理 → 该账号更多操作」** 中点击 **「启用」** 或 **「重置状态」**，插件感知状态恢复后会自动清零该账号本周期额度并恢复调度。
  - **CLI 命令**：提供 `list`、`set-limit`、`reset`、`sync` 子命令，便于脚本与自动化运维。
- **实时累计 + 周期权威对账**：
  - `observer v2` 订阅 `request_completed` 实现毫秒级实时去重累加；
  - `maintenance` 每 30 秒结合 `host.usage.records.scan` 与 `usage.records.get` 按单调水位增量补漏，既避免丢事件漏账，也不受宿主历史日志清理影响。

---

## 兼容性与能力声明

| 项目 | 说明 |
| --- | --- |
| 插件 ID | `cpr-community.api-account-quota` |
| 清单 / 协议版本 | `manifestVersion: 2` / `protocolVersion: 7` |
| 兼容宿主版本 | `codex-proxy-rs >=3.66.0-rc.4, <4.0.0` |
| 固定 SDK / CLI 提交 | `f19b3c6b37fbbabc66afac32de264c6ed2e6a863` |
| 预构建目标平台 | `x86_64-unknown-linux-gnu`（可按需自行交叉编译 ARM64 / macOS） |
| 声明扩展能力 | `scheduler (v4)`、`observer (v2)`、`maintenance (v1)`、`management (v2)`、`command_line (v1)` |
| 私有状态命名空间 | `account_quotas`（schema v1，按 `account_id` 单账号独立存储与乐观锁 CAS 更新） |

---

## 安装指南

> [!IMPORTANT]
> CPR 插件采用 `trustedProcess` 完整信任模型运行，与网关共享系统身份且无沙箱隔离。安装或升级前请核对来源与 SHA-256 摘要。

### 方式一：在 CPR 管理端通过 GitHub 安装（推荐）

当本仓库发布 GitHub Release（附带 `.tar.gz` 与 `.tar.gz.sha256` 资产）后：

1. 打开 CPR 管理端 **「插件管理 → 安装插件 → GitHub」**。
2. 仓库填写 `moyuem/cpr-api-account-quota`（安装正式版时标签留空；如需预发行版请填写对应标签并勾选允许预发行）。
3. 预检核对名称、版本、目标平台与 SHA-256 后确认安装。所有配置项均带默认值，安装后将自动启用。

### 方式二：手动上传安装包

1. 从 [Releases](https://github.com/moyuem/cpr-api-account-quota/releases) 或 GitHub Actions 构建产物下载对应平台的 `cpr-community.api-account-quota-<version>-<target>.tar.gz` 并核对 `.sha256`。
2. 在 CPR 管理端 **「插件管理 → 安装插件 → 上传包」** 上传压缩包并确认启用。

---

## 配置说明

在 CPR 管理端 **「插件管理 → API 账号额度限制 → 设置」** 中可调整全局参数：

| 参数 | 类型 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `autoDisableOnLimit` | `boolean` | `true` | 触顶后同步调用宿主接口停用该原生账号 |
| `autoResetOnNativeReenable` | `boolean` | `true` | 在原生「账号管理 → 更多操作」点击「启用」或「重置状态」恢复被本插件停用的账号时，自动重置额度 |
| `enforceOnPinnedSession` | `boolean` | `true` | 触顶后是否同时拦截已固定续接会话（`pinned`）；关闭时允许已有续接链自然结束 |
| `warningPercent` | `integer` (`1–99`) | `80` | 任一已启用限额维度达到该百分比时在管理页标黄预警 |
| `stopPercent` | `integer` (`50–100`) | `100` | 默认停止调度比例；下调（如 `95`）可为并发在途请求预留软上限缓冲 |
| `timezoneOffsetMinutes` | `integer` (`-720–840`) | `480` | 自动周期重置的时区偏移（分钟），UTC+8 为 `480`，UTC 为 `0` |
| `defaultCycle` | `enum` | `manual` | 继承默认策略时的周期：`manual` / `daily` / `weekly` / `monthly` |
| `defaultMaxCostUsd` | `string` | `""` | 全局默认 USD 金额上限，留空或 `0` 表示默认不限 |
| `defaultMaxTotalTokens` | `integer` | `0` | 全局默认总 Token 上限，`0` 表示默认不限 |
| `defaultMaxRequests` | `integer` | `0` | 全局默认请求次数上限，`0` 表示默认不限 |
| `unknownCostMode` | `enum` | `warn_only` | 无宿主定价请求策略：`warn_only`（仅计数告警）或 `fallback_per_1m_tokens`（按总 Token 兜底折算） |
| `fallbackUsdPer1MTokens` | `string` | `"0"` | `fallback_per_1m_tokens` 模式下每百万 Token 的折算 USD 单价 |

---

## 使用方式

### 1. 管理页面

在 CPR 左侧插件导航打开 **「API 账号额度」** 页面：

- 查看所有 API Key 账号的 USD 费用、总 Token、请求次数进度条、周期起点与下次自动重置时间；
- 点击单账号卡片上的 **「设置限额」** 切换「继承默认 / 自定义限额 / 豁免」并配置三维上限与重置周期；
- 点击 **「重置额度」** 一键清零当前周期用量（默认同步恢复原生启用状态）；
- 点击顶部 **「立即对账同步」** 主动触发宿主权威用量账本补漏。

### 2. 原生「账号管理」菜单联动重置

由于 CPR 宿主不支持插件向原生账号下拉菜单注入自定义按钮，本插件采用状态联动实现无侵入重置：

1. API 账号触顶后被插件自动停用（在原生账号列表中显示为「已停用」）。
2. 在原生 **「账号管理 → 该账号更多操作」** 中点击 **「启用」** 或 **「重置状态」**。
3. 插件在下一次调度评估或 30 秒维护对账中检测到该账号已恢复启用，立即自动重置其本周期额度并恢复正常调用。

> [!NOTE]
> 如需在账号**尚未触顶**前手动清零当前周期用量，请在插件的 **「API 账号额度」** 管理页面或通过 CLI `reset` 命令执行。

### 3. CLI 命令行

在 CPR 宿主运行环境执行（将 `<instance-id>` 替换为插件实例 ID）：

```bash
# 查看所有 API 账号额度状态
codex-proxy-rs plugin <instance-id> list

# 仅列出已触顶账号
codex-proxy-rs plugin <instance-id> list --exceeded-only

# 为指定账号设置每月 $25 与最多 5000 次请求上限
codex-proxy-rs plugin <instance-id> set-limit \
  --account-id acct_xxx \
  --mode custom \
  --cycle monthly \
  --max-cost-usd 25 \
  --max-requests 5000

# 豁免指定账号（不限制）
codex-proxy-rs plugin <instance-id> set-limit \
  --account-id acct_xxx \
  --mode exempt

# 手动重置额度并同步恢复原生启用状态
codex-proxy-rs plugin <instance-id> reset --account-id acct_xxx --reenable true

# 手动触发一次全量（或单账号）权威用量对账
codex-proxy-rs plugin <instance-id> sync
```

---

## 项目结构

```text
.
├── plugin.json                 # CPR 插件作者清单（manifestVersion 2）
├── assets/icon.svg             # 插件矢量图标
├── backend/                    # 独立 Rust crate（gateway-plugin-sdk RPC v7）
│   ├── Cargo.toml
│   ├── src/
│   │   ├── main.rs             # 会话握手、配置加载、预算声明
│   │   ├── app.rs              # PluginBuilder 能力组合
│   │   ├── config.rs           # 插件配置解析与校验
│   │   ├── money.rs            # UsdNano 9 位定点金额算术
│   │   ├── cycle.rs            # 纯 Rust 公历周期计算
│   │   ├── model.rs            # 账号账本状态、去重与多维判顶
│   │   ├── host_api.rs         # 宿主回调封装（state/auth/dispatch_http/usage/log）
│   │   ├── service.rs          # 核心调度、观察、对账与联动引擎
│   │   ├── management.rs       # 管理页面注册与 JSON API 路由
│   │   └── cli.rs              # CLI 命令注册与执行
│   └── tests/session_contract.rs
├── frontend/                   # Vue 3 + TypeScript 隔离管理页（经典 IIFE 构建）
├── scripts/
│   ├── package.sh              # Linux/macOS 检查、构建与 cpr-plugin 打包脚本
│   └── package.ps1             # Windows cargo-zigbuild 辅助打包脚本
└── .github/workflows/
    └── build-package.yml       # CI 检查、构建与 Release 自动发包工作流
```

---

## 本地开发与自行打包

前置环境：Rust `1.99.1`（含 `rustfmt`、`clippy`）、Node.js `24`、`pnpm 12.6`。

```bash
chmod +x scripts/package.sh
TARGET=x86_64-unknown-linux-gnu ./scripts/package.sh
```

构建完成后，产物位于 `dist/`：
- `dist/cpr-community.api-account-quota-<version>-<target>.tar.gz`
- `dist/cpr-community.api-account-quota-<version>-<target>.tar.gz.sha256`

推送 `v*` 标签（例如 `git tag v0.1.0 && git push origin v0.1.0`）将由 GitHub Actions 自动构建并创建带校验文件的 GitHub Release。

---

## 已知边界说明

- **后结算软上限**：Token 与费用在响应完成时才最终结算，高并发在途请求可能使最终消费轻微超出设定值；可通过将 `stopPercent` 调低（如 `95`）预留安全余量。
- **多调度插件共存**：当前 CPR 宿主仅执行首个匹配的 `scheduler` 插件；开启默认 `autoDisableOnLimit: true` 后，即使与其他调度插件并存，触顶账号仍会被原生停用，不会被其他调度器误选。

---

## License

本项目基于 [Apache-2.0](LICENSE) 协议开源。
