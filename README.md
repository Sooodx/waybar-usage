<p align="center">
  <img src="assets/icon.svg" width="72" height="72" alt="waybar-usage icon">
</p>

# waybar-usage

灵感源自 [`aqua5230/usage`](https://github.com/aqua5230/usage)，专为 **Wayland / Waybar（Hyprland、Sway、Niri 等）** 设计的单文件原生 Rust AI 编程配额与费用监控器。

将 **Claude Code、Codex、Antigravity、Grok CLI、Muse Code** 的 **5 小时会话限额** 与 **每周限额**（剩余百分比）、重置倒计时、耗尽速率预警（Burn Rate Forecast）、今日/项目 Token 与美元费用统计以及服务状态故障提醒，以极低常驻内存直接呈现在 Waybar 状态栏与原生 **GTK4 + Layer-Shell** 悬浮面板中。

---

## 核心特性

- **单文件 Rust 二进制，极低开销**：
  - `waybar-usage bar` 常驻流式输出（基于 `inotify` 文件监听 + `SIGUSR1` 即时唤醒 + 自适应轮询），无需初始化 GUI，内存占用仅数 MB。
  - 点击状态栏按需秒开 **GTK4 + `gtk4-layer-shell`** 悬浮面板，再次点击、按 `Esc` 或点击屏幕空白处自动收起，关闭后 **0 GUI 内存驻留**。
- **五大 AI 编程工具全覆盖**：
  - **Claude Code**：支持 `statusLine` 实时同步文件（`~/.claude/usage-status.json`）、`~/.claude.json` 缓存兜底、Linux Claude Desktop `plan-usage-history.json` 兜底，以及 `~/.claude/projects/**/*.jsonl` 增量项目 Token/费用统计。
  - **Codex**：只读解析 `~/.codex/logs_2.sqlite`、`state_5.sqlite` 与 `sessions/**/*.jsonl`，自动识别会话/周/月配额槽位与 Credits 余额。
  - **Antigravity**：优先调用本地 `agy -p /usage --output-format json` 获取完整的 5 小时与每周限额窗口，并以 Linux `secret-tool` / `~/.gemini/oauth_creds.json` / `antigravity-oauth-token` 作为只读 OAuth 兜底，同时解析本地 SQLite Protobuf 对话库统计 Token。
  - **Grok CLI**：反向尾部读取 `~/.grok/logs/unified.jsonl` 每周账单快照与推理记录（未安装时自动隐藏）。
  - **Muse Code**：读取本地配额缓存与非计费 `muse usage --json`，解析 `session.jsonl`（未安装时自动隐藏）。
- **智能燃尽预警 & 桌面通知**：
  - 滑动窗口速率预测：若当前消耗速度将在窗口重置前耗尽额度，自动提示 `⚠ 约 X分钟用尽 · Y小时后重置`。
  - 剩余配额降至 `≤50%` 变黄、`≤20%` 变红、`0%` 自动切换为恢复倒计时 `⏳ 1h24m`，并通过 `notify-send` 发送低余量阈值（`≤50% / ≤30% / ≤20% / ≤10% / ≤5%`）、耗尽与重置恢复通知。
- **项目排行 & 费用引擎**：
  - 内置最新模型离线价格表（并支持后台异步缓存 LiteLLM 价格表），精确区分输入、输出、5m/1h 缓存写入（1.25x/2.0x）与缓存命中（0.1x）。
  - 面板支持切换 **今日 / 昨日 / 7天 / 30天 / 全部** Top 3 项目排行及占比条。
- **官方状态页故障横幅**：
  - 监控 Anthropic（`Claude Code`、`Claude API`）与 OpenAI（`Codex API`）公开 `components.json` / `incidents.json`，故障时在状态栏与悬浮面板顶部醒目提示。
- **内置极速原生 Hook（`<2ms`）**：
  - `waybar-usage setup` 一键配置 Claude Code 与 Antigravity CLI 的 `statusLine`，自动备份原有 `statusLine` 并在运行时无缝转发或输出彩色终端状态栏（含对话窗膨胀 `/compact` 提醒）。

---

## 架构概览

```mermaid
flowchart LR
    subgraph Sources["本地日志与只读数据源"]
        C["~/.claude/\nusage-status.json & projects/*.jsonl"]
        X["~/.codex/\nlogs_2.sqlite & sessions/*.jsonl"]
        A["~/.gemini/\noauth_creds / conversations/*.db"]
        G["~/.grok/\nlogs/unified.jsonl"]
        M["~/.local/share/muse/\nsessions/**/session.jsonl"]
    end

    subgraph Core["waybar-usage (Single Rust Binary)"]
        L["Incremental Cache & Loaders"]
        Q["Burn Rate + Pricing + Service Status"]
        B["bar (Waybar JSON + Pango Tooltip)"]
        P["popup (GTK4 + Gtk4LayerShell Card)"]
        H["hook claude / agy (<2ms stdin)"]
    end

    Sources --> L --> Q
    H -. "atomic write + SIGUSR1" .-> C
    Q --> B
    Q --> P
```

---

## 编译与安装

### 系统依赖（Arch Linux / CachyOS / EndeavourOS）

```bash
sudo pacman -S rust gtk4 gtk4-layer-shell sqlite libnotify
```

### 一键构建并安装到 `~/.local/bin`

```bash
chmod +x scripts/install.sh
./scripts/install.sh --setup-hooks
```

或者手动构建：

```bash
cargo build --release
install -Dm755 target/release/waybar-usage ~/.local/bin/waybar-usage
waybar-usage setup
```

---

## Waybar 配置接入

1. **编辑 `~/.config/waybar/config.jsonc`**：
   在 `modules-right` 中添加 `"custom/usage"`，并加入 [waybar/config.jsonc](waybar/config.jsonc) 中的模块配置：

```jsonc
"custom/usage": {
    "exec": "$HOME/.local/bin/waybar-usage bar",
    "return-type": "json",
    "escape": false,
    "tooltip": true,
    "on-click": "$HOME/.local/bin/waybar-usage popup",
    "on-click-right": "$HOME/.local/bin/waybar-usage action toggle-mode",
    "on-click-middle": "$HOME/.local/bin/waybar-usage action refresh",
    "on-scroll-up": "$HOME/.local/bin/waybar-usage action cycle-provider --prev",
    "on-scroll-down": "$HOME/.local/bin/waybar-usage action cycle-provider"
}
```

2. **编辑 `~/.config/waybar/style.css`**：
   将 [waybar/style.css](waybar/style.css) 中的样式追加到你的 Waybar 样式表末尾，随后重载 Waybar（`killall -SIGUSR2 waybar`）。

---

## 命令行用法

```bash
# 1. 使用内置演示数据预览 GTK Layer-Shell 悬浮面板
waybar-usage --mock popup

# 2. 单次输出 Waybar JSON（测试状态栏文本与 Tooltip）
waybar-usage --mock bar --once | jq .

# 3. 终端查看各工具配额、今日费用与项目排行
waybar-usage status

# 4. 输出兼容 usage status --json (schema_version: 1) 的 JSON（可用于 tmux / Starship）
waybar-usage status --json --pretty

# 5. 安装 / 卸载 Claude Code & Antigravity 状态栏同步 Hook（自动备份并还原原有配置）
waybar-usage setup
waybar-usage setup --uninstall

# 6. 环境与数据源健康自检
waybar-usage doctor
```

---

## 配置文件与缓存目录

- **用户偏好配置**：`~/.config/waybar-usage/config.json`（也可直接在悬浮面板右上角点击 `⚙` 图形化实时切换主题 `Mocha / Latte / Classic / Matrix`、语言 `简中 / 繁中 / EN`、状态栏模式、隐藏区块与通知阈值）。
- **增量解析与状态缓存**：`~/.cache/waybar-usage/`（安全删除即可触发全量重建，绝不修改任何 AI 工具自身的历史数据库或登录凭据）。

## 致谢

本项目的功能设计与本地配额解析思路参考自 [aqua5230/usage](https://github.com/aqua5230/usage)，采用纯 Rust + GTK4 Layer-Shell 针对 Linux Wayland / Waybar 桌面环境全新重写实现。
