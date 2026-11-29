use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    Claude,
    Codex,
    #[serde(alias = "antigravity")]
    Agy,
    Grok,
    Muse,
}

impl ProviderId {
    pub const ALL: [ProviderId; 5] = [
        ProviderId::Claude,
        ProviderId::Codex,
        ProviderId::Agy,
        ProviderId::Grok,
        ProviderId::Muse,
    ];

    pub fn key(self) -> &'static str {
        match self {
            ProviderId::Claude => "claude",
            ProviderId::Codex => "codex",
            ProviderId::Agy => "agy",
            ProviderId::Grok => "grok",
            ProviderId::Muse => "muse",
        }
    }

    pub fn status_key(self) -> &'static str {
        match self {
            ProviderId::Claude => "claude-code",
            ProviderId::Codex => "codex",
            ProviderId::Agy => "antigravity",
            ProviderId::Grok => "grok",
            ProviderId::Muse => "muse",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            ProviderId::Claude => "Claude Code",
            ProviderId::Codex => "Codex",
            ProviderId::Agy => "Antigravity",
            ProviderId::Grok => "Grok CLI",
            ProviderId::Muse => "Muse Code",
        }
    }

    pub fn short_name(self) -> &'static str {
        match self {
            ProviderId::Claude => "Claude",
            ProviderId::Codex => "Codex",
            ProviderId::Agy => "AGY",
            ProviderId::Grok => "Grok",
            ProviderId::Muse => "Muse",
        }
    }

    /// Nerd Font / FontAwesome glyph compatible with JetBrainsMono NFP.
    pub fn nerd_icon(self) -> &'static str {
        match self {
            ProviderId::Claude => "󰚩",
            ProviderId::Codex => "",
            ProviderId::Agy => "󰊭",
            ProviderId::Grok => "󱙺",
            ProviderId::Muse => "󰠮",
        }
    }

    pub fn brand_hex(self) -> &'static str {
        match self {
            ProviderId::Claude => "#fab387",
            ProviderId::Codex => "#89dceb",
            ProviderId::Agy => "#89b4fa",
            ProviderId::Grok => "#cba6f7",
            ProviderId::Muse => "#74c7ec",
        }
    }

    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "claudecode" => Some(ProviderId::Claude),
            "codex" | "openai" => Some(ProviderId::Codex),
            "agy" | "antigravity" | "gemini" => Some(ProviderId::Agy),
            "grok" | "xai" => Some(ProviderId::Grok),
            "muse" | "muse-code" => Some(ProviderId::Muse),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaSeverity {
    Normal,
    Warning,
    Critical,
    Exhausted,
}

impl QuotaSeverity {
    pub fn from_percent(pct: Option<f64>) -> Self {
        match pct {
            Some(p) if p >= 99.5 => QuotaSeverity::Exhausted,
            Some(p) if p >= 80.0 => QuotaSeverity::Critical,
            Some(p) if p >= 50.0 => QuotaSeverity::Warning,
            _ => QuotaSeverity::Normal,
        }
    }

    pub fn css_class(self) -> &'static str {
        match self {
            QuotaSeverity::Normal => "normal",
            QuotaSeverity::Warning => "warning",
            QuotaSeverity::Critical => "critical",
            QuotaSeverity::Exhausted => "exhausted",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RawQuotaSlot {
    pub used_percent: Option<f64>,
    pub resets_at: Option<i64>,
    pub window_minutes: Option<f64>,
    pub reset_done: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderQuotaRaw {
    pub available: bool,
    pub reason: Option<String>,
    pub session: Option<RawQuotaSlot>,
    pub weekly: Option<RawQuotaSlot>,
    pub model: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
    pub data_source: String,
    pub account_id: Option<String>,
    /// Extra metadata: Codex credits text, Grok subscription tier, AGY active pool, etc.
    pub badge: Option<String>,
    /// Antigravity available pools: e.g. ["gemini", "claude-gpt", "argon"]
    pub available_pools: Vec<String>,
    pub active_pool: Option<String>,
    /// True when Claude hook can be installed to get live rate limits
    pub needs_hook_setup: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaRowView {
    pub title: String,
    /// Raw reported percentage (kept intact before reset adjustment for notifications)
    pub raw_percent: Option<f64>,
    /// Effective percentage shown in UI (0% if reset_done)
    pub display_percent: Option<f64>,
    pub percent_text: String,
    pub reset_text: String,
    pub resets_at: Option<i64>,
    pub reset_done: bool,
    pub available: bool,
    pub severity: QuotaSeverity,
    pub burn_warning: bool,
    pub empty_in_secs: Option<f64>,
}

impl QuotaRowView {
    /// Remaining quota percentage in 0..=100 (100% when reset_done).
    pub fn remaining_percent(&self) -> Option<f64> {
        self.display_percent.map(remaining_percent_from_used)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderCardView {
    pub provider: ProviderId,
    pub available: bool,
    pub hidden: bool,
    pub installed: bool,
    pub session: Option<QuotaRowView>,
    pub weekly: Option<QuotaRowView>,
    pub stale_text: Option<String>,
    pub badge: Option<String>,
    pub active_pool: Option<String>,
    pub pool_label: Option<String>,
    pub available_pools: Vec<String>,
    pub needs_hook_setup: bool,
    pub service_abnormal: bool,
}

impl ProviderCardView {
    /// Primary percentage used for Waybar summary (Session preferred; falls back to Weekly).
    pub fn primary_row(&self) -> Option<&QuotaRowView> {
        if let Some(s) = &self.session
            && s.available
        {
            return Some(s);
        }
        if let Some(w) = &self.weekly
            && w.available
        {
            return Some(w);
        }
        self.session.as_ref().or(self.weekly.as_ref())
    }

    /// Recovery countdown string (e.g. "1h24m") if any active window is effectively exhausted (0% remaining).
    pub fn exhausted_countdown(&self, now_ts: i64) -> Option<String> {
        let mut max_reset: Option<i64> = None;
        for row in [&self.session, &self.weekly].into_iter().flatten() {
            if let Some(pct) = row.display_percent
                && pct >= 99.5
            {
                let reset = row.resets_at?;
                if reset <= now_ts {
                    return None;
                }
                max_reset = Some(max_reset.map_or(reset, |prev| prev.max(reset)));
            }
        }
        max_reset.map(|r| format_compact_countdown((r - now_ts) as f64))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageEntry {
    pub timestamp: DateTime<Utc>,
    pub provider: ProviderId,
    pub session_id: String,
    pub dedup_key: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_creation_1h_tokens: u64,
    pub cache_read_tokens: u64,
    pub thinking_tokens: u64,
    pub cost_usd: Option<f64>,
    pub project: String,
}

impl UsageEntry {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            + self.output_tokens
            + self.cache_creation_tokens
            + self.cache_read_tokens
            + self.thinking_tokens
    }

    /// Excludes cache_read_tokens so resent context does not inflate burn rate to Heavy.
    pub fn active_tokens(&self) -> u64 {
        self.input_tokens
            + self.output_tokens
            + self.cache_creation_tokens
            + self.thinking_tokens
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PeriodSummary {
    pub tokens: u64,
    pub cost_usd: f64,
    pub by_provider: Vec<(ProviderId, u64, f64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRankRow {
    pub name: String,
    pub tokens: u64,
    pub cost_usd: f64,
    pub share_percent: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectWindows {
    pub today: Vec<ProjectRankRow>,
    pub yesterday: Vec<ProjectRankRow>,
    pub seven_days: Vec<ProjectRankRow>,
    pub thirty_days: Vec<ProjectRankRow>,
    pub all_time: Vec<ProjectRankRow>,
}

impl ProjectWindows {
    pub fn for_key(&self, key: &str) -> &[ProjectRankRow] {
        match key {
            "yesterday" => &self.yesterday,
            "7d" => &self.seven_days,
            "30d" => &self.thirty_days,
            "all" => &self.all_time,
            _ => &self.today,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceHealth {
    pub provider: ProviderId,
    pub service_name: String,
    pub status: String,
    pub is_abnormal: bool,
    pub description: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActivityLevel {
    Idle,
    Normal,
    Active,
    Heavy,
}

impl ActivityLevel {
    pub fn index(self) -> usize {
        match self {
            ActivityLevel::Idle => 0,
            ActivityLevel::Normal => 1,
            ActivityLevel::Active => 2,
            ActivityLevel::Heavy => 3,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DashboardState {
    pub generated_at: DateTime<Utc>,
    pub language: String,
    pub cards: Vec<ProviderCardView>,
    pub today: PeriodSummary,
    pub yesterday: PeriodSummary,
    pub projects: ProjectWindows,
    pub activity_level: ActivityLevel,
    pub rate_tokens_per_min: f64,
    pub service_alerts: Vec<ServiceHealth>,
    pub claude_hook_installed: bool,
    pub status_hint: String,
}

/// Rounds down whole used percent so 99.7% never falsely reads as exhausted 100%.
pub fn format_whole_percent(pct: f64) -> String {
    let clamped = pct.clamp(0.0, 100.0);
    format!("{}", clamped.floor() as i64)
}

/// Converts a used percentage (0..=100) into remaining percentage (0..=100).
pub fn remaining_percent_from_used(used_pct: f64) -> f64 {
    (100.0 - used_pct.clamp(0.0, 100.0)).clamp(0.0, 100.0)
}

/// Formats whole remaining percent using standard rounding (so 0.2% remaining reads as 0%, matching agy CLI).
pub fn format_whole_remaining(rem_pct: f64) -> String {
    let clamped = rem_pct.clamp(0.0, 100.0);
    format!("{}", clamped.round() as i64)
}

pub fn format_compact_countdown(seconds: f64) -> String {
    let minutes = (seconds / 60.0).ceil().max(1.0) as i64;
    if minutes >= 1440 {
        format!("{}d{}h", minutes / 1440, (minutes % 1440) / 60)
    } else if minutes >= 60 {
        format!("{}h{}m", minutes / 60, minutes % 60)
    } else {
        format!("{}m", minutes)
    }
}

/// Formats token counts using M (millions) as the unified display unit.
pub fn format_tokens_m(tokens: u64) -> String {
    if tokens == 0 {
        return "0M".to_string();
    }
    let millions = tokens as f64 / 1_000_000.0;
    if millions >= 100.0 {
        format!("{:.1}M", millions)
    } else if millions >= 0.01 {
        format!("{:.2}M", millions)
    } else if millions >= 0.001 {
        format!("{:.3}M", millions)
    } else {
        "<0.001M".to_string()
    }
}

pub fn format_compact_tokens(tokens: u64) -> String {
    format_tokens_m(tokens)
}

pub fn format_exact_tokens(tokens: u64) -> String {
    let s = tokens.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

pub fn format_usd(cost: f64) -> String {
    format!("${:.2}", cost.max(0.0))
}
