use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::models::ProviderId;

#[derive(Debug, Clone)]
pub struct DataPaths {
    pub home_dir: PathBuf,
    pub claude_dir: PathBuf,
    pub claude_json: PathBuf,
    pub claude_desktop_history: PathBuf,
    pub codex_dir: PathBuf,
    pub gemini_dir: PathBuf,
    pub grok_dir: PathBuf,
    pub muse_sessions_dir: PathBuf,
    pub legacy_usage_dir: PathBuf,
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl DataPaths {
    pub fn from_env() -> Self {
        let home = env::var_os("WAYBAR_USAGE_HOME")
            .or_else(|| env::var_os("HOME"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        Self::from_home(&home)
    }

    pub fn from_home(home: &Path) -> Self {
        let xdg_config = env::var_os("WAYBAR_USAGE_CONFIG_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                env::var_os("XDG_CONFIG_HOME")
                    .filter(|_| env::var_os("WAYBAR_USAGE_HOME").is_none())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".config"))
                    .join("waybar-usage")
            });
        let xdg_cache = env::var_os("WAYBAR_USAGE_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                env::var_os("XDG_CACHE_HOME")
                    .filter(|_| env::var_os("WAYBAR_USAGE_HOME").is_none())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(".cache"))
                    .join("waybar-usage")
            });
        let desktop_cfg = env::var_os("XDG_CONFIG_HOME")
            .filter(|_| env::var_os("WAYBAR_USAGE_HOME").is_none())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));

        let claude_dir = env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|_| env::var_os("WAYBAR_USAGE_HOME").is_none())
            .map(|v| PathBuf::from(v.to_string_lossy().split(',').next().unwrap_or("")))
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| home.join(".claude"));

        let codex_dir = env::var_os("CODEX_HOME")
            .filter(|_| env::var_os("WAYBAR_USAGE_HOME").is_none())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));

        Self {
            home_dir: home.to_path_buf(),
            claude_dir,
            claude_json: home.join(".claude.json"),
            claude_desktop_history: desktop_cfg.join("Claude").join("plan-usage-history.json"),
            codex_dir,
            gemini_dir: home.join(".gemini"),
            grok_dir: home.join(".grok"),
            muse_sessions_dir: home.join(".local/share/muse/sessions"),
            legacy_usage_dir: home.join(".usage"),
            config_dir: xdg_config,
            cache_dir: xdg_cache,
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.json")
    }

    pub fn pid_file(&self) -> PathBuf {
        self.cache_dir.join("bar.pid")
    }

    pub fn refresh_trigger_file(&self) -> PathBuf {
        self.cache_dir.join("refresh.stamp")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// "auto" | "zh-CN" | "zh-TW" | "en"
    pub language: String,
    /// "mocha" | "latte" | "classic" | "matrix"
    pub theme: String,
    /// "top" (up to bar_max_items providers) | "single" (pinned_provider only)
    pub bar_display_mode: String,
    pub bar_max_items: usize,
    pub pinned_provider: ProviderId,
    /// "gemini" | "claude-gpt" | "argon"
    pub agy_pool: String,
    /// "1d" | "yesterday" | "7d" | "30d" | "all"
    pub project_window: String,
    pub card_order: Vec<ProviderId>,
    pub hidden_providers: HashSet<ProviderId>,
    pub notifications_enabled: bool,
    pub notify_thresholds: Vec<f64>,
    pub service_alerts_enabled: bool,
    pub bar_show_cost: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            language: "auto".to_string(),
            theme: "mocha".to_string(),
            bar_display_mode: "top".to_string(),
            bar_max_items: 3,
            pinned_provider: ProviderId::Claude,
            agy_pool: "gemini".to_string(),
            project_window: "1d".to_string(),
            card_order: ProviderId::ALL.to_vec(),
            hidden_providers: HashSet::new(),
            notifications_enabled: true,
            notify_thresholds: vec![90.0],
            service_alerts_enabled: true,
            bar_show_cost: false,
        }
    }
}

impl AppConfig {
    pub fn load(paths: &DataPaths) -> Self {
        let path = paths.config_file();
        let Ok(raw) = fs::read_to_string(&path) else {
            return Self::default();
        };
        let mut cfg: Self = serde_json::from_str(&raw).unwrap_or_default();
        cfg.normalize();
        cfg
    }

    pub fn save(&self, paths: &DataPaths) -> std::io::Result<()> {
        let mut clean = self.clone();
        clean.normalize();
        let json = serde_json::to_string_pretty(&clean)?;
        atomic_write(&paths.config_file(), json.as_bytes())
    }

    pub fn normalize(&mut self) {
        self.bar_max_items = self.bar_max_items.clamp(1, 5);
        for p in ProviderId::ALL {
            if !self.card_order.contains(&p) {
                self.card_order.push(p);
            }
        }
        self.notify_thresholds.retain(|v| v.is_finite() && *v > 0.0 && *v < 100.0);
        self.notify_thresholds
            .sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        self.notify_thresholds.dedup_by(|a, b| (*a - *b).abs() < 0.01);
        if self.notify_thresholds.is_empty() {
            self.notify_thresholds.push(90.0);
        }
        if !matches!(self.theme.as_str(), "mocha" | "latte" | "classic" | "matrix") {
            self.theme = "mocha".to_string();
        }
        if !matches!(self.agy_pool.as_str(), "gemini" | "claude-gpt" | "argon") {
            self.agy_pool = "gemini".to_string();
        }
        if !matches!(
            self.project_window.as_str(),
            "1d" | "yesterday" | "7d" | "30d" | "all"
        ) {
            self.project_window = "1d".to_string();
        }
    }

    pub fn resolved_language(&self) -> String {
        if matches!(self.language.as_str(), "zh-CN" | "zh-TW" | "en") {
            return self.language.clone();
        }
        detect_system_lang()
    }

    pub fn is_hidden(&self, provider: ProviderId) -> bool {
        self.hidden_providers.contains(&provider)
    }

    pub fn toggle_hidden(&mut self, provider: ProviderId) {
        if !self.hidden_providers.remove(&provider) {
            self.hidden_providers.insert(provider);
        }
    }

    pub fn cycle_agy_pool(&mut self, available: &[String]) {
        let pools: Vec<&str> = if available.is_empty() {
            vec!["gemini", "claude-gpt"]
        } else {
            available.iter().map(String::as_str).collect()
        };
        let idx = pools
            .iter()
            .position(|p| *p == self.agy_pool)
            .map(|i| (i + 1) % pools.len())
            .unwrap_or(0);
        self.agy_pool = pools[idx].to_string();
    }

    pub fn cycle_project_window(&mut self) {
        let windows = ["1d", "yesterday", "7d", "30d", "all"];
        let idx = windows
            .iter()
            .position(|w| *w == self.project_window)
            .map(|i| (i + 1) % windows.len())
            .unwrap_or(0);
        self.project_window = windows[idx].to_string();
    }
}

pub fn detect_system_lang() -> String {
    for key in ["USAGE_LANG", "LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = env::var(key) {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                continue;
            }
            let base = trimmed.split('.').next().unwrap_or(trimmed).replace('_', "-");
            let lower = base.to_ascii_lowercase();
            if lower.starts_with("zh-tw") || lower.starts_with("zh-hk") {
                return "zh-TW".to_string();
            }
            if lower.starts_with("zh") {
                return "zh-CN".to_string();
            }
            if lower.starts_with("en") {
                return "en".to_string();
            }
        }
    }
    "zh-CN".to_string()
}

pub fn atomic_write(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    {
        let mut f = fs::File::create(&tmp_path)?;
        f.write_all(content)?;
        f.sync_all()?;
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub fn notify_running_bar(paths: &DataPaths) {
    let stamp = format!("{}", chrono::Utc::now().timestamp_millis());
    let _ = atomic_write(&paths.refresh_trigger_file(), stamp.as_bytes());
    if let Ok(pid_str) = fs::read_to_string(paths.pid_file())
        && let Ok(pid) = pid_str.trim().parse::<i32>()
        && pid > 1
    {
        unsafe {
            libc::kill(pid, libc::SIGUSR1);
        }
    }
}
