# 模型用量排行榜、总处理 Token 统计与滚动时间窗口设计（需求 1 & 2）

本文档详细定义 **“取消项目用量排行榜 → 改为模型用量排行榜 + 总处理 Token 统计（预留输入/输出/缓存细分）”** 以及 **“时间区间统一改为 `24h / 7天 / 30天`”** 的技术方案。

---

## 1. 设计目标

1. **移除项目维度**：彻底移除 UI、CLI 与状态聚合中的“项目用量排行”（`ProjectRankRow` / `ProjectWindows`），消除因临时目录、`unknown` 工作区或目录重命名带来的噪音。
2. **聚焦模型维度**：按归一化后的 **模型（Model）** 统计用量与等效 API 费用，直观反映主力消耗在哪些具体模型（如 `Claude Opus 4.6`、`GPT-5.3 Codex`、`Gemini 4 Carbon`、`Gemini 4 Neon` 等）。
3. **总处理 Token 口径统一 & 预留细分结构**：
   - 一期直接计算并展示**总处理 Token 用量（Total Processed Tokens）**（包含非缓存输入 + 缓存读取命中 + 缓存创建写入 + 输出 + 思考推理 Token）。
   - 底层数据结构一步到位拆分存储 `input_tokens`、`cached_input_tokens`、`cache_write_tokens`、`output_tokens`、`thinking_tokens`，后续二期细化 UI 时无需改动任何日志解析器与缓存格式。
4. **滚动时间窗口统一为 `24h`、`7d`、`30d`**：
   - 替代原先混杂自然日（`今日 00:00 起`、`昨日`）与滚动天数的口径，全部采用以当前时刻 `now` 为锚点的精确滚动时间窗：
     - **`24h`**：过去 24 小时（`now - 24h ..= now`）
     - **`7d`**（7天）：过去 168 小时（`now - 168h ..= now`）
     - **`30d`**（30天）：过去 720 小时（`now - 720h ..= now`）

---

## 2. Token 统计口径与各数据源映射

### 2.1 `TokenBreakdown` 核心结构（`src/models.rs`）

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenBreakdown {
    /// 非缓存普通输入 Token（不含缓存命中与缓存写入）
    pub input_tokens: u64,
    /// 缓存命中读取输入 Token（Cache Read / Cached Input）
    pub cached_input_tokens: u64,
    /// 缓存创建写入输入 Token（Claude / Muse Prompt Cache Creation）
    pub cache_write_tokens: u64,
    /// 模型输出 Token（含常规输出 + 思考/推理 Token）
    pub output_tokens: u64,
    /// 其中思考/推理 Token 子项（单独保留便于后续精细展示）
    pub thinking_tokens: u64,
    /// 总处理 Token = input_tokens + cached_input_tokens + cache_write_tokens + output_tokens
    pub total_tokens: u64,
}
```

> [!NOTE]
> `output_tokens` 在 `TokenBreakdown` 中定义为**总输出（常规输出 + `thinking_tokens`）**，保证四大主分类相加恒等于总处理量：
> `total_tokens == input_tokens + cached_input_tokens + cache_write_tokens + output_tokens`
> 后续细分“输入 / 输出 / 缓存输入”三栏时：
> - **输入（未命中缓存）** = `input_tokens + cache_write_tokens`（或将 `cache_write_tokens` 归入缓存构造子项）
> - **缓存输入（命中）** = `cached_input_tokens`
> - **输出** = `output_tokens`

### 2.2 五大工具字段对齐表

现有各 Loader 解析产出的 `UsageEntry` 已完成增量差值与去重，映射到 `TokenBreakdown` 严格无重算、无漏算：

| 工具数据源 | `input_tokens` | `cached_input_tokens` | `cache_write_tokens` | `output_tokens` | 总处理 Token 校验 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Claude Code** (`*.jsonl`) | `usage.input_tokens` | `usage.cache_read_input_tokens` | `usage.cache_creation_input_tokens` | `usage.output_tokens` | 与 Anthropic 账单总吞吐完全一致 |
| **Codex** (`rollout-*.jsonl`) | `Δ(input_tokens - cached_input_tokens)` | `Δ(cached_input_tokens)` | `0` | `Δ(output_tokens)`（已含 reasoning） | `Δinput_non_cached + Δcached + Δoutput == Δraw_total` |
| **Antigravity** (`*.db` Protobuf) | `usage.field_2` | `usage.field_5` | `0` | `output + thinking` (`field_10 + field_9`) | 完整覆盖输入、上下文缓存命中与思考输出 |
| **Grok CLI** (`unified.jsonl`) | `prompt_tokens - cached_prompt_tokens` | `cached_prompt_tokens` | `0` | `completion_tokens` | `prompt_tokens + completion_tokens` |
| **Muse Code** (`session.jsonl`) | `input - cache_read - cache_write` | `cache_read_tokens` | `cache_write_tokens` | `output_tokens` | 等于单轮完整上下文 + 生成 Token |

---

## 3. 模型名称归一化与展示规则（`src/pricing.rs`）

不同客户端写入日志的 `model` 字段格式差异较大（例如带日期后缀、带云厂商前缀、或带思考档位括号）。聚合模型排行榜前需通过 `canonicalize_model(raw_model, provider)` 统一归并：

1. **剥离渠道前缀**：移除 `anthropic/`、`openai/`、`google/`、`vertex_ai/`、`bedrock/`、`xai/`、`meta/`。
2. **剥离版本发布日期与 Bedrock 后缀**：
   - `claude-sonnet-4-5-20250929-v1:0` → `claude-sonnet-4-5`
   - `claude-opus-4-6-20260215` → `claude-opus-4-6`
3. **剥离思考档位后缀（归并至同一基础模型）**：
   - `"Gemini 4 Carbon (High)"` / `"gemini-4-carbon-high"` → canonical key: `gemini-4-carbon`
   - `"claude-opus-5-5-medium"` → canonical key: `claude-opus-5-5`
   - `"gpt-5.3-codex"` → canonical key: `gpt-5.3-codex`
4. **生成人类可读展示名（`display_model_name`）**：
   - `claude-opus-4-6` → `Claude Opus 4.6`
   - `claude-sonnet-4-5` → `Claude Sonnet 4.5`
   - `gpt-5.3-codex` → `GPT-5.3 Codex`
   - `gemini-4-carbon` → `Gemini 4 Carbon`
   - `gemini-4-neon` → `Gemini 4 Neon`
   - `gemini-3.8-flash` → `Gemini 3.8 Flash`
   - 未知新型号自动按连字符首字母大写美化（保留版本号点号），确保新模型零配置可读。

> [!TIP]
> 计费阶段仍在单条 `UsageEntry` 粒度上调用 `PricingEngine::calculate_cost`，再将精确美元费用累加到归一化后的 `canonical_model_key` 桶中，避免因模型归并影响单条历史记录的精确价格计算。

---

## 4. 窗口与排行榜数据结构（`src/models.rs`）

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UsageWindow {
    #[serde(rename = "24h", alias = "1d", alias = "today", alias = "yesterday")]
    Hours24,
    #[serde(rename = "7d")]
    Days7,
    #[serde(rename = "30d", alias = "all")]
    Days30,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRankRow {
    /// 归一化模型 ID，例如 "claude-opus-4-6"
    pub model_key: String,
    /// UI 展示名称，例如 "Claude Opus 4.6"
    pub display_name: String,
    /// 主要来源 Provider（用于进度条/圆点品牌色）
    pub provider: ProviderId,
    /// Token 明细与总处理量
    pub tokens: TokenBreakdown,
    /// 等效 API 美元成本
    pub cost_usd: f64,
    /// 相对当前窗口第 1 名模型的长度比例（4.0..=100.0，用于绘制占比条）
    pub bar_share_percent: f64,
    /// 占当前窗口总处理 Token 的真实百分比（0.0..=100.0）
    pub total_share_percent: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WindowUsageSummary {
    /// 该时间窗口内所有模型的总处理 Token 与细分汇总
    pub totals: TokenBreakdown,
    /// 该时间窗口内所有模型的总等效美元成本
    pub cost_usd: f64,
    /// 按来源工具汇总 (ProviderId, total_tokens, cost_usd)
    pub by_provider: Vec<(ProviderId, u64, f64)>,
    /// 按总处理 Token 降序排列的模型排行榜（默认展示 Top 5，Tooltip 展示 Top 3~5）
    pub top_models: Vec<ModelRankRow>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageWindows {
    pub hours_24: WindowUsageSummary,
    pub days_7: WindowUsageSummary,
    pub days_30: WindowUsageSummary,
}
```

---

## 5. UI 与交互排版规范

### 5.1 GTK4 悬浮面板（`src/popup.rs`）

1. **模型用量排行卡片（替代原项目排行卡片）**：
   - **标题栏**：左侧 `🧠 模型用量排行`，右侧三个分段切换按钮：`[24h] [7天] [30天]`（点击即时切换并持久化至 `config.json` 的 `usage_window`）。
   - **排行列表**（展示当前窗口 Top 5 模型）：
     - 每行显示：`序号` + `模型颜色圆点/名称` + `总处理 Token（统一 M 单位）` + `$费用`
     - 下方细进度条使用该模型所属 `Provider` 的品牌色（如 Claude 蜜桃色、Codex 青色、Antigravity 蓝色）按相对最高模型比例渲染。
   - **面板底部总计栏（Footer）**：
     - 随当前选中的窗口（`24h / 7天 / 30天`）动态联动显示**总处理 Token 用量**与总费用！
     - 第一行：`24h 总处理: 48.20M tokens`（靠左） | `$12.40`（靠右高亮绿色）
     - 第二行：`Claude 28.1M · Codex 12.5M · AGY 7.6M`（各工具总处理量占比摘要） | `[关闭]`

```text
┌────────────────────────────────────────────────────────┐
│ 🧠 模型用量排行                        [24h] [7天] [30天] │
│ 1. ● GPT-5.3 Codex                   62.40M     $14.20 │
│    ████████████████████████████████████████            │
│ 2. ● Gemini 4 Carbon                 31.15M      $8.65 │
│    ████████████████████░░░░░░░░░░░░░░░░░░░░            │
│ 3. ● Claude Opus 4.6                 15.80M      $6.10 │
│    ██████████░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░            │
├────────────────────────────────────────────────────────┤
│ 7天 总处理: 109.4M tokens                       $28.95 │
│ Codex 62.4M · AGY 31.2M · Claude 15.8M          [关闭] │
└────────────────────────────────────────────────────────┘
```

### 5.2 Waybar 悬停 Tooltip（`src/waybar.rs`）

- 顶部状态栏摘要固定展示 `24h` 实时总费用与 `24h` 总处理 Token（或跟随当前选中 `usage_window`）。
- 下方排行榜区块同步改为 `🧠 模型用量排行 (24h / 7天 / 30天)`，继续使用 `pango_mono_padded` + `<tt>` 等宽对齐，确保模型名称列、Token 列、美元金额列实现 **0px 垂直对齐**：

```text
📊 AI 额度监控 (剩余)  │  24h: 18.42M · $4.85 · 活跃
────────────────────────────────────────────────
...（各工具/多账户配额行）...
────────────────────────────────────────────────
🧠 模型用量排行 (7天 · 共 109.4M / $28.95)
  1. GPT-5.3 Codex             62.40M     $14.20
  2. Gemini 4 Carbon           31.15M      $8.65
  3. Claude Opus 4.6           15.80M      $6.10
────────────────────────────────────────────────
左键: 悬浮面板  ·  右键: 切换模式  ·  滚轮: 切换来源
```

### 5.3 终端 CLI 与 JSON 输出（`src/main.rs` & `src/quota.rs`）

- **`waybar-usage status`**：
  - 顶栏一行同时展示三个窗口的总处理 Token 与费用概览：
    `waybar-usage │ 24h: 18.42M ($4.85) │ 7d: 109.4M ($28.95) │ 30d: 412.8M ($112.30)`
  - 底部打印当前配置的 `usage_window` 下的 `Top Models` 列表。
- **`waybar-usage status --json`**：
  - 新增 `"windows": { "24h": {...}, "7d": {...}, "30d": {...} }`，每个窗口内包含完整的 `totals`（含 `total_tokens`, `input_tokens`, `cached_input_tokens`, `cache_write_tokens`, `output_tokens`, `thinking_tokens`）、`cost_usd` 以及 `top_models` 数组。

---

## 6. 配置文件平滑迁移（`src/config.rs`）

- `AppConfig` 字段变更：
  - 将 `project_window: String` 替换为 `usage_window: String`（添加 `#[serde(alias = "project_window")]`）。
  - `AppConfig::normalize()` 自动迁移旧值：
    - `"24h"` → `"24h"`
    - `"7d"` → `"7d"`
    - `"30d"` → `"30d"`
    - 旧配置 `"1d"` / `"today"` / `"yesterday"` → 自动平滑归一为 `"24h"`
    - 旧配置 `"all"` → 自动平滑归一为 `"30d"`
- `waybar-usage action cycle-window` 循环顺序更新为：`24h → 7d → 30d → 24h`。
