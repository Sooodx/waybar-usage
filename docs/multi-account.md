# 多订阅账户额度监控设计（需求 3）

本文档详细规划 `waybar-usage` 支持监控同一 Agent 下**多个订阅账户配额**（重点面向 **Antigravity** 与 **Codex**，并统一兼容 **Claude Code**）的数据采集、缓存隔离、配置格式与 UI 呈现方案。

---

## 1. 核心原则与职责边界（已定案）

1. **纯只读监控，绝不负责外部账号切换**：
   - `waybar-usage` 的职责严格限定为**多订阅账户额度监控与可视化**，绝不修改 `~/.codex/auth.json`、`~/.gemini/`、`~/.claude/` 等外部 CLI 的登录凭据。
   - 用户无论是在外部用 `cc-switch` / CLI 手动切号，还是用多个目录隔离不同订阅账号，`waybar-usage` 都以只读方式采集并缓存各账号的剩余配额。
2. **Waybar 顶栏 & 悬停 Tooltip：保持只监控当前激活账号**：
   - **Waybar 顶栏与悬停 Tooltip 均不展示多账户列表**，始终保持现有简洁排版，仅读取并展示每个工具**当前激活账号（`is_active == true`）**的剩余百分比与重置倒计时。
3. **GTK4 悬浮面板：多账户下拉框选择查看**：
   - 单账户时保持现有卡片外观不变。
   - 多账户（`accounts.len() >= 2`）时，在卡片右上角添加带箭头的**账户下拉选择框（`[● Personal ▾]`）**，默认展示当前激活账号；点击下拉箭头可选择任意已监控账号查看其 `5小时会话` 与 `每周限额`（纯面板内查看切换，卡片高度不变）。

---

## 2. 多账户识别与采集双模式设计

为了同时满足 **“原位切号党（如使用 `cc-switch` 替换默认目录凭据）”** 与 **“多目录隔离党（多个 `--gemini-dir` / `CODEX_HOME`）”**，设计采用 **“自动快照记忆 + 显式多账户配置”** 双轨机制：

```mermaid
flowchart TD
    subgraph ModeA["模式 A：零配置被动记忆 (原位切号自动留存)"]
        D1["默认目录当前凭据\n(~/.codex/auth.json | ~/.gemini/google_accounts.json | ~/.claude.json)"]
        K1["提取非敏感 Account Key & 友好标签\n(邮箱前缀 / account_id 短哈希)"]
        S1["按账户写入独立快照\n~/.cache/waybar-usage/accounts/<provider>/<account_key>.json"]
        D1 --> K1 --> S1
    end

    subgraph ModeB["模式 B：显式多 Profile 配置 (后台并行刷新所有账户)"]
        C1["config.json -> accounts 列表\n(多个 gemini_dir / codex_home / auth_file)"]
        P1["按账户独立探测 / 只读解析"]
        C1 --> P1 --> S1
    end

    S1 --> M["合并同一 Provider 下所有有效账户\n(过滤已手动移除或长期失效快照)"]
    M --> UI["ProviderCardView { accounts: Vec<AccountQuotaView> }"]
```

### 2.1 Codex 多账户机制（`src/loaders/codex.rs`）

Codex 本地存在三种多账户形态，全部支持：

1. **原位切号自动识别与留存（零配置）**：
   - 读取 `~/.codex/auth.json` 中的非敏感身份元数据（`tokens.account_id` 以及 `id_token` JWT payload 中的 `email` / `chatgpt_plan_type`，**绝不缓存或输出 token 本身**）。
   - 生成稳定账户键（如 `codex:<account_id_short>`，展示名如 `alice@… (Pro)` 或用户自定义别名）。
   - 将从 `logs_2.sqlite` / `sessions/*.jsonl` 解析到的最新配额写入 `~/.cache/waybar-usage/accounts/codex/<account_key>.json`（附带当时的 `account_id` 校验，防止切号后把 A 账号旧日志误归给 B 账号）。
   - 当用户通过 `cc-switch` 切到账号 B 后，账号 A 的缓存快照（只要未过期或仍在保留期内）依然保留在面板中，并随时间实时递减重置倒计时；当账号 A 的重置时间到达后，自动显示为 `剩余 100% (已重置)`！
2. **多 `CODEX_HOME` 独立目录监控**：
   - 在 `config.json` 中配置多个 Codex 目录（如 `~/.codex`、`~/.codex-2`），加载器遍历每个目录各自的 `auth.json` + `logs_2.sqlite` + `sessions/`，并同时汇总所有目录的历史 Token 记录（基于 `session_id:idx` 全局去重）。
3. **可选主动配额拉取（`wham/usage` 只读探测）**：
   - 对于配置了独立 `auth.json` 备份文件（或非活跃 `CODEX_HOME`）的账户，可在后台刷新周期（5 分钟缓存 + 冷却锁）使用该文件中的 `access_token` 与 `account_id` 请求 Codex 官方只读用量接口查询实时 `5h` 与 `weekly` 限额（只读不改写原凭据文件；若 token 过期则优雅回退本地快照并标记“需重新登录”）。

### 2.2 Antigravity 多账户机制（`src/loaders/agy.rs`，参考 `antigravity-tools` 方案 B）

1. **现代客户端指纹 HTTP 探测引擎（主通道，~200ms 拿完整双池四桶）**：
   - 使用官方 Hub 客户端指纹 `User-Agent: antigravity/hub/2.37.0 (linux; amd64)`（支持 `config.json` 的 `agy_user_agent` 或环境变量 `AGY_USER_AGENT` 热覆写），携带 `{"project": project_id}` 请求 `daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary`（主备双端点自动回退至 `daily-cloudcode-pa.sandbox.googleapis.com`），单次 HTTP 直接返回真实日常池的 `Gemini Models`（`gemini-5h` + `gemini-weekly`）与 `Claude and GPT models`（`3p-5h` + `3p-weekly`）。
   - `401` 时自动内存刷新 `refresh_token` 重试一次；`invalid_grant` / `403` 自动进入冷却避免频繁请求。原 `agy -p /usage --output-format json` 保留为无 OAuth token 时的兜底。
2. **零配置只读联动 `~/.antigravity_tools/` + `inotify` 实时同步**：
   - 自动发现 `~/.antigravity_tools/accounts.json` 与 `accounts/<uuid>.json`（自动过滤 `disabled`/`banned`），读取 `subscription_tier`（如 `PRO` / `ULTRA`）徽章与 `quota_groups`（兼容 `snake_case` 与 `camelCase`）。
   - 5 分钟内直接复用其配额快照；超过 5 分钟则在内存中只读借用其 `token.access_token` 调 HTTP 接口刷新并落盘脱敏百分比到 `waybar-usage` 缓存（**绝不修改 `~/.antigravity_tools/`，绝不将 token 写入缓存**）。
   - 按归一化邮箱键与 `~/.gemini/google_accounts.json` 自动合并去重，并在 `waybar.rs` 中以 `inotify` 监听 `~/.antigravity_tools/` 实现切号/刷新毫秒级联动。
3. **独立内置 Google OAuth 多账号管理（不依赖 `antigravity-tools`）**：
   - 支持 `waybar-usage account login agy [--label "Work Pro"] [--no-browser]` 通过本机随机端口回环回调完成 Google OAuth 授权，并自动调 `loadCodeAssist` 获取 `project_id` 与 `PRO` 订阅等级。
   - **公开仓库零硬编码 Secret**：OAuth Client ID/Secret 按四级本地动态解析（环境变量 `AGY_OAUTH_CLIENT_ID`/`AGY_OAUTH_CLIENT_SECRET` → 系统 Keyring / `0600` 本地配置 `waybar-usage account oauth-config` → 本机 `~/.gemini/antigravity-acp/acp_token.json`）。
   - **凭据安全隔离**：账号 token 优先存入系统桌面密钥环（`secret-tool`，独立命名空间 `service=waybar-usage-agy`，与 `agy` 的 `service=gemini` 完全隔离）；无 Keyring 环境降级写入 `~/.local/share/waybar-usage/credentials/agy/<key>.json`（`0700`/`0600` 权限）。
4. **兼容外部隔离目录与原位切号记忆**：
   - 完整保留 `account add agy --path ~/.agy-accounts/...`（隔离 `$HOME` 或独立 OAuth JSON 文件）及默认 `~/.gemini/google_accounts.json` 切号被动留存，同时扫描所有配置目录下的 `conversations/*.db` 汇总模型 Token 用量。

### 2.3 Claude Code 多账户兼容（`src/loaders/claude.rs` & `src/hook.rs`）

- `waybar-usage hook claude` 已从 `~/.claude.json`（或当前 `CLAUDE_CONFIG_DIR`）读取 `oauthAccount.accountUuid`（及 `emailAddress`）。
- 升级后 Hook 同时将状态写入 `~/.cache/waybar-usage/accounts/claude/<account_uuid>.json`，并支持在 `config.json` 中添加多个 `CLAUDE_CONFIG_DIR`（如 `~/.claude-work`）。

---

## 3. 配置文件与 CLI 设计

### 3.1 `config.json` 新增字段（向后兼容）

若用户未配置 `accounts`，默认自动监控标准路径（`~/.claude`、`~/.codex`、`~/.gemini` 等），行为与升级前完全无缝衔接：

```json
{
  "usage_window": "24h",
  "accounts": [
    {
      "provider": "agy",
      "id": "main",
      "label": "Personal",
      "path": "~/.gemini",
      "enabled": true
    },
    {
      "provider": "agy",
      "id": "alt",
      "label": "Work Pro",
      "path": "~/.gemini-work",
      "enabled": true
    },
    {
      "provider": "codex",
      "id": "plus1",
      "label": "Plus #1",
      "path": "~/.codex",
      "enabled": true
    },
    {
      "provider": "codex",
      "id": "plus2",
      "label": "Plus #2",
      "path": "~/.codex-alt",
      "enabled": true
    }
  ]
}
```

### 3.2 新增 CLI 子命令（`waybar-usage account`）

方便用户在终端一键添加或管理多账号，无需手改 JSON：

```bash
# 查看当前已识别与已配置的所有订阅账户及其实时剩余额度（含 antigravity-tools / oauth / path 来源标注）
waybar-usage account list

# 独立通过浏览器 Google OAuth 添加一个新的受监控 Antigravity 账号
waybar-usage account login agy --label "Work Pro"
waybar-usage account login agy --label "Alt" --no-browser

# （可选）一次性将 OAuth Client 参数安全存入本机 Keyring / 0600 文件
waybar-usage account oauth-config --client-id "<CLIENT_ID>" --client-secret "<CLIENT_SECRET>"

# 添加一个新的外部只读账户目录（或凭据文件）
waybar-usage account add agy --label "Pro-2" --path ~/.agy-accounts/account2
waybar-usage account add codex --label "Team" --path ~/.codex-team

# 移除配置账户 / 清理托管 OAuth 凭据 / 忽略外部只读账号（绝不破坏 ~/.antigravity_tools 原文件）
waybar-usage account remove agy "Pro-2"
```

---

## 4. 核心视图模型升级（`src/models.rs`）

将原先扁平在 `ProviderCardView` 上的单套 `session / weekly` 升级为 `accounts: Vec<AccountQuotaView>`，同时提供 `summary_account()` 供单账户场景和状态栏快速读取：

```rust
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountQuotaView {
    /// 稳定内部标识（用于 BurnRateStore 与 NotifierStore 隔离）
    pub account_id: String,
    /// 展示标签（优先用户配置的 label，其次脱敏邮箱前缀如 "siuux@…"，单账户时可省略）
    pub label: String,
    /// 是否为当前默认目录正在激活使用的账户
    pub is_active: bool,
    pub available: bool,
    pub session: Option<QuotaRowView>,
    pub weekly: Option<QuotaRowView>,
    pub badge: Option<String>,
    pub stale_text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderCardView {
    pub provider: ProviderId,
    pub available: bool,
    pub hidden: bool,
    pub installed: bool,
    /// 该 Provider 下的 1..N 个订阅账户视图
    pub accounts: Vec<AccountQuotaView>,
    pub needs_hook_setup: bool,
    pub service_abnormal: bool,
}
```

---

## 5. 多账户 UI 视觉设计

### 5.1 GTK4 悬浮面板（`src/popup.rs`）

- **单账户时（`accounts.len() == 1`）**：保持现有卡片布局完全不变，不显示账户下拉框。
- **多账户时（`accounts.len() >= 2`）**：
  - 在品牌卡片右上角标题栏展示**账户下拉选择按钮**（如 `[● Personal ▾]`，打开面板时默认选中 `is_active == true` 的当前激活账户）。
  - 点击 `[● Personal ▾]` 展开下拉选项列表（列出全部受监控账户及各自简要剩余状态，如 `● Personal (激活)`、`○ Work Pro`），点击任一选项即收起下拉列表，并将卡片主体刷新为所选账户的 `5小时会话` 与 `每周限额` 进度条。
  - **面板状态（内存态）**：下拉选择仅保存在本次 `PopupCtx` 会话内存（`selected_account: HashMap<ProviderId, String>`）中，下次重新点开悬浮面板时自动回到默认展示**当前激活账户**，同时绝不触碰外部 CLI 配置。

> [!TIP]
> **Wayland Layer-Shell 兼容性实现细节**：在 `gtk4-layer-shell` 的 `Overlay` 层窗口中，原生 `gtk::DropDown` 的独立子 `GtkPopover` 在部分合成器下容易出现焦点抢占或点击穿透问题。因此在卡片内部使用轻量级受控下拉列表（`gtk::Revealer` 内嵌下拉菜单行，展开时箭头由 `▾` 变为 `▴`），既完美贴合主题配色（Mocha / Latte / Classic / Matrix），又 100% 避免 Layer-Shell 子弹窗兼容问题。

**收起态（默认查看当前激活账户）：**
```text
┌────────────────────────────────────────────────────────┐
│ [Logo] Antigravity                     [● Personal ▾] │
│ 5小时会话                                      剩余 0% │
│ ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░ │
│ 2小时15分后重置                                        │
│ 每周限额                                      剩余 72% │
│ ████████████████████████████████████░░░░░░░░░░░░░░░░░░ │
│ 6天10小时后重置                                        │
└────────────────────────────────────────────────────────┘
```

**点击下拉箭头展开选择账户：**
```text
┌────────────────────────────────────────────────────────┐
│ [Logo] Antigravity                     [● Personal ▴] │
│ ┌────────────────────────────────────────────────────┐ │
│ │ ✓ ● Personal (当前激活)            5h: 0% · 周: 72% │ │
│ │   ○ Work Pro                      5h: 85% · 周: 94% │ │
│ └────────────────────────────────────────────────────┘ │
│ 5小时会话                                      剩余 0% │
│ ...                                                    │
└────────────────────────────────────────────────────────┘
```

### 5.2 Waybar 顶栏与悬停 Tooltip（`src/waybar.rs`）

- **Waybar 顶栏与悬停 Tooltip 均保持现有单账户样式不变**：
  - 始终通过 `card.active_account()` 只读取**当前激活账户**（`is_active == true`；若无激活标记则取首个可用账户）的 `5小时会话` 与 `每周限额`。
  - 不在悬停 Tooltip 中罗列其他备用账户，确保日常悬停预览紧凑清晰。

### 5.3 独立燃尽预测与低余量通知（`src/quota.rs` & `src/notify.rs`）

- **采样序列隔离**：`BurnRateStore` 键名升级为 `"{provider}:{account_id}:{slot}"`，切换账号不会导致斜率跳变误触发 `⚠ 约 X分钟用尽` 假警报，也不会误清空另一账号的采样序列。
- **桌面通知精准定位**：`NotifierStore` 同样以 `"{provider}:{account_id}:{slot}"` 追踪阈值跨越，通知标题带上账户名，例如：
  `Codex (Plus #1) · 5小时会话 配额预警 — 当前剩余额度已不足 10%。`

---

## 6. 安全与隐私边界

1. **零凭据落盘**：`~/.cache/waybar-usage/` 与 `config.json` 中**绝不写入**任何 `access_token`、`refresh_token` 或 `client_secret`；配置仅保存目录/文件路径引用，缓存仅保存百分比、重置时间戳与脱敏后的展示标签。
2. **严格只读访问**：对所有外部账户目录（`~/.codex*`、`~/.gemini*`、`~/.claude*`）均保持只读打开（SQLite `?mode=ro`），绝不修改任何 CLI 自身的登录态文件。
