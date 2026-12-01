# waybar-usage v0.2 开发规划总览

本文档目录规划 `waybar-usage` 下一阶段（`v0.2`）的核心架构演进与分步实施计划，围绕以下三大目标展开：

1. **模型用量排行榜 & 总处理 Token 统计**：移除原有的“项目用量排行榜”，改为按 **AI 模型** 聚合排行，统计窗口内的**总处理 Token 用量**与费用，并在底层数据结构中直接预留 **输入 / 输出 / 缓存输入（命中 & 写入）** 细分字段，方便后续平滑扩展 UI。
2. **统一滚动时间区间（`24h` / `7天` / `30天`）**：废弃原有的自然日 `今日 / 昨日 / 全部` 口径，统一收敛为 **`24h`、`7d`（7天）、`30d`（30天）** 三个滚动时间窗口，贯穿悬浮面板、悬停 Tooltip、终端 `status` 与 JSON 输出。
3. **多订阅账户额度监控**：突破原先“单一 Provider 仅对应单一账户”的限制，支持同时监控同一 Agent（重点为 **Antigravity** 与 **Codex**，架构同步兼容 **Claude Code**）下的多个订阅账户配额、独立重置倒计时、独立燃尽速率预测与低余量预警通知。

---

## 设计文档索引

| 文档 | 内容范围 |
| :--- | :--- |
| [model-leaderboard.md](./model-leaderboard.md) | **需求 1 & 2 详细设计**：模型归一化规则、`TokenBreakdown` 数据结构（总 Token + 输入/输出/缓存细分预留）、`24h / 7d / 30d` 滚动窗口聚合、面板与 Tooltip 排版规范、配置迁移方案 |
| [multi-account.md](./multi-account.md) | **需求 3 详细设计**：Antigravity / Codex / Claude 多账户发现与配置机制、按账户隔离的缓存与后台探测、GTK4 面板与 Waybar 状态栏多账户展示方案、CLI 账户管理子命令 |

---

## 架构演进总览

```mermaid
flowchart LR
    subgraph Accounts["多账户数据源层 (M3)"]
        C1["Codex 账户 1..N\n(多 CODEX_HOME / auth.json 快照 / wham API)"]
        A1["Antigravity 账户 1..N\n(多 gemini-dir CLI 探测 / 多 OAuth 凭据)"]
        L1["Claude 账户 1..N\n(多 CLAUDE_CONFIG_DIR / accountUuid Hook)"]
        O1["Grok / Muse 本地日志"]
    end

    subgraph Engine["聚合与预测引擎 (M1 + M2 + M3)"]
        H["增量历史日志缓存\n(跨账户去重合并)"]
        M["模型归一化 & 滚动窗口聚合\n(24h / 7d / 30d + TokenBreakdown)"]
        Q["账户级配额构建\n(独立 BurnRate + 独立低余量通知)"]
    end

    subgraph Views["展示与输出层"]
        W["Waybar 状态栏 + Pango Tooltip"]
        P["GTK4 + Layer-Shell 悬浮面板"]
        S["CLI status / status --json / account"]
    end

    C1 --> H
    A1 --> H
    L1 --> H
    O1 --> H
    H --> M

    C1 --> Q
    A1 --> Q
    L1 --> Q
    O1 --> Q

    M --> W
    M --> P
    M --> S
    Q --> W
    Q --> P
    Q --> S
```

---

## 里程碑与分阶段实施计划

为保证每一步都可独立编译、通过测试并平滑升级本地配置，建议按 **4 个里程碑（M1 → M4）** 推进：

### M1：统一滚动时间窗口（`24h / 7d / 30d`）与模型用量排行榜（一期：总 Token）
- **目标**：完成需求 1 与需求 2 的数据层、配置迁移与 UI 替换。
- **改动模块**：
  - `src/config.rs`：将 `project_window` 升级为 `usage_window`（保留 `serde(alias = "project_window")` 兼容旧配置），支持 `"24h" | "7d" | "30d"`，旧值自动映射为 `"24h"` 或 `"30d"`。
  - `src/models.rs`：移除 `ProjectRankRow` / `ProjectWindows`，新增 `TokenBreakdown`、`ModelRankRow`、`WindowUsageSummary`、`UsageWindows`。
  - `src/pricing.rs`：新增 `canonical_model_key` 与 `display_model_name`，统一合并同模型不同日期后缀或渠道前缀（如 `claude-opus-4-6-20250929` → `Claude Opus 4.6`），同时保留模型家族归属品牌色。
  - `src/quota.rs`：重写 `aggregate_history`，基于 `now - 24h`、`now - 7d`、`now - 30d` 一次性聚合各窗口的 `WindowUsageSummary`（总处理 Token + 细分字段 + 总费用 + Top 模型列表）。
  - `src/popup.rs` / `src/waybar.rs` / `src/main.rs` / `src/i18n.rs`：
    - 悬浮面板原“📁 项目用量排行”卡片替换为“🧠 模型用量排行”，右上角分段按钮改为 `24h | 7天 | 30天`，卡片底部/面板页脚同步展示所选窗口的**总处理 Token 用量**与总费用。
    - Waybar 悬停 Tooltip 同步改为模型排行与 `24h / 7天 / 30天` 窗口，沿用 `<tt>` 逐像素等宽对齐方案。
    - 清理不再使用的项目目录解析依赖（或仅保留测试兼容）。

### M2：多订阅账户数据模型与存储隔离（Antigravity & Codex 优先）
- **目标**：打通底层多账户配置、被动快照留存与主动多路径探测。
- **改动模块**：
  - `src/config.rs`：新增 `accounts` 配置段（支持为 Codex、Antigravity、Claude 配置多个命名 Profile，指定 `home_dir` / `auth_file` / `enabled`）。
  - `src/loaders/agy.rs`：
    - 支持遍历多个 Antigravity Profile（如多个 `--gemini-dir` 目录或独立 OAuth 凭据文件），按 `account_id`（邮箱或 Profile ID）隔离缓存文件 `~/.cache/waybar-usage/agy_accounts/<id>.json`。
    - 默认 `~/.gemini` 目录自动读取 `google_accounts.json` 识别当前登录邮箱，切换账号时自动保留旧账号未过期的配额缓存。
  - `src/loaders/codex.rs`：
    - 解析 `auth.json` 中的非敏感账户标识（`account_id` / JWT 邮箱 claims），将本地配额快照按账户持久化至 `~/.cache/waybar-usage/codex_accounts/<id>.json`（兼容 `cc-switch` 等原位切换工具）。
    - 支持配置多个独立 `CODEX_HOME` 目录同时读取，并可选支持对非活跃账户通过 `wham/usage` 接口只读拉取最新 5h/周配额。
  - `src/loaders/claude.rs` & `src/hook.rs`：
    - Hook 写入时同时按 `accountUuid` 落盘快照，支持多 `CLAUDE_CONFIG_DIR` 目录。
  - `src/quota.rs` & `src/notify.rs`：
    - `BurnRateStore` 与 `NotifierStore` 的 key 维度升级为 `provider:account_id:slot`，各订阅账户独立计算燃尽预警与桌面通知。

### M3：多账户 UI 渲染与 CLI 监控源管理
- **目标**：在 GTK4 悬浮面板与 CLI 中支持查看多账户额度（**纯只读监控，不做任何外部账号切换；Waybar 顶栏与悬停 Tooltip 保持只展示当前激活账户**）。
- **改动模块**：
  - `src/popup.rs`：
    - 单账户 Provider 保持现有卡片样式完全不变。
    - 多账户 Provider（`accounts.len() >= 2`）在卡片标题栏右侧显示带箭头的**账户下拉选择器**（如 `[● Personal ▾]`，默认选中当前激活账户）；点击展开下拉菜单选择要查看的监控账户，卡片内即刷新显示所选账户的 `5小时会话` 与 `每周限额` 剩余额度（纯面板内查看切换，卡片高度不变，不修改外部 CLI 登录态）。
  - `src/waybar.rs`：
    - **Waybar 顶栏与悬停 Tooltip 均保持现有单账户样式**，始终仅展示各工具**当前激活账户（`active`）**的配额信息，不堆叠非激活账户。
  - `src/main.rs`：
    - 新增 `waybar-usage account list | add | remove` 命令，仅用于登记/查看额外的只读监控目录或凭据路径。
    - `waybar-usage status --json` 升级支持 `accounts: [...]` 数组字段，顶层 `five_hour / seven_day` 对应当前激活账户，保持向后兼容。

### M4（后续规划）：Token 维度细分展示（输入 / 输出 / 缓存输入）
- **目标**：基于 M1 已落地的 `TokenBreakdown` 字段，在悬浮面板与 `status` 中增加细分视图（如点击模型行或切换开关展示 `输入 / 缓存命中 / 缓存写入 / 输出` Token 占比与明细）。

---

## 涉及源码文件改动矩阵

| 文件路径 | M1（模型排行 + 24h/7d/30d） | M2（多账户加载与隔离） | M3（多账户 UI & CLI） |
| :--- | :---: | :---: | :---: |
| `src/models.rs` | 重构统计结构 + `TokenBreakdown` | 新增 `AccountQuotaView` | 补充多账户聚合辅助方法 |
| `src/config.rs` | `usage_window` (`24h`/`7d`/`30d`) | `AccountProfileConfig` | `multi_account_bar_mode` |
| `src/pricing.rs` | 模型名称归一化与友好显示名 | — | — |
| `src/loaders/mod.rs` | 合并跨目录历史记录并去重 | 多账户配额并发/顺序加载 | Mock 多账户演示数据 |
| `src/loaders/agy.rs` | — | 多 `gemini-dir` / 邮箱级缓存 | — |
| `src/loaders/codex.rs` | — | 多 `CODEX_HOME` / `auth.json` 账户快照 & 探测 | — |
| `src/loaders/claude.rs` | — | 多 `CLAUDE_CONFIG_DIR` + UUID 快照 | — |
| `src/quota.rs` | 滚动窗口模型聚合 + 总 Token 计算 | 账户级 BurnRate 作用域 | `status --json` 多账户输出 |
| `src/notify.rs` | — | 账户级通知标签与状态隔离 | — |
| `src/popup.rs` | 模型排行卡片 + 总处理 Token 栏 | — | 多账户下拉选择框（`▾`）切换查看 |
| `src/waybar.rs` | Tooltip 模型排行 + 滚动窗口适配 | — | 顶栏 & Tooltip 保持只取当前激活账户 |
| `src/i18n.rs` | 新增模型排行/窗口/总 Token 词条 | — | 新增多账户状态与设置词条 |
| `src/main.rs` | `status` 输出适配 | — | `account` 子命令 |
| `src/tests.rs` | 模型聚合、TokenBreakdown、窗口测试 | 多账户缓存隔离与合并测试 | 多账户渲染与 JSON schema 测试 |

---

## 已确认的核心设计决策（定案）

1. **职责边界：纯只读监控，不做账号切换**
   - `waybar-usage` **不提供、也不执行任何账号切换操作**（不在 UI 中放置切换账号按钮，不修改 `~/.codex/auth.json`、`~/.gemini/`、`~/.claude/` 等任何外部配置或登录态）。
   - 多账号监控通过 **“默认激活目录自动识别 + 历史切号快照留存 + 显式登记额外目录/只读凭据路径并行探测”** 实现。
2. **顶栏、Tooltip 与悬浮面板的展示分工**
   - **Waybar 顶栏 & 悬停 Tooltip**：**不展示多账户列表**，始终保持现有简洁样式，固定只监控并展示各工具**当前激活账号（`active`）**的剩余额度与重置倒计时。
   - **GTK4 悬浮面板**：单账号时不显示选择器；多账号时在卡片右上角提供**带下拉箭头的选择框（`[● 账号名 ▾]`）**，默认展示当前激活账号，点击下拉箭头可选择切换查看任意已监控账号的 `5小时会话` 与 `每周限额`（仅改变面板当前查看视图，绝不切换外部 CLI 登录账号）。
3. **排行与时间窗口口径**
   - 移除项目用量排行榜，改为**模型用量排行榜**并统计所选窗口内的**总处理 Token 用量**与总美元成本；底层 `TokenBreakdown` 结构同步预留 `input_tokens`、`cached_input_tokens`、`cache_write_tokens`、`output_tokens`、`thinking_tokens` 供后续细分展示。
   - 全局统计时间区间统一收敛为 **`24h`、`7天`（`7d`）、`30天`（`30d`）** 三个滚动时间窗。
