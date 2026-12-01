use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{
    AccountProfileConfig, AppConfig, DataPaths, atomic_write, mask_email_label,
    notify_running_bar, sanitize_account_key,
};
use crate::loaders::project::resolve_project_name;
use crate::models::{ProviderId, ProviderQuotaRaw, RawQuotaSlot, UsageEntry};

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
const OAUTH_SCOPES: &str = "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/aicode https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile openid";

const DEFAULT_AGY_USER_AGENT: &str = "antigravity/hub/2.37.0 (linux; amd64)";
const QUOTA_ENDPOINTS: [&str; 2] = [
    "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
    "https://daily-cloudcode-pa.sandbox.googleapis.com/v1internal:retrieveUserQuotaSummary",
];
const MODELS_ENDPOINTS: [&str; 2] = [
    "https://daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels",
    "https://daily-cloudcode-pa.sandbox.googleapis.com/v1internal:fetchAvailableModels",
];
const LOAD_CODE_ASSIST_ENDPOINTS: [&str; 3] = [
    "https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist",
    "https://daily-cloudcode-pa.sandbox.googleapis.com/v1internal:loadCodeAssist",
    "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist",
];

const KEYRING_MANAGED_SERVICE: &str = "waybar-usage-agy";
const KEYRING_CLIENT_SERVICE: &str = "waybar-usage-agy-client";

const CACHE_FRESH_SECS: i64 = 5 * 60;
const PROBE_COOLDOWN_SECS: u64 = 180;
const CLI_PROBE_TIMEOUT_SECS: u64 = 20;
const AUTH_ERROR_COOLDOWN_SECS: u64 = 30 * 60;
const PASSIVE_RETENTION_SECS: i64 = 14 * 86_400;
const MAX_CLI_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

static TOKEN_MEM_CACHE: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
static PROBE_IN_FLIGHT: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
static CLI_AUTH_COOLDOWN_UNTIL: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
static HTTP_AUTH_COOLDOWN_UNTIL: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedAgyPool {
    pub id: String,
    pub session_used_pct: Option<f64>,
    pub session_resets_at: Option<i64>,
    pub weekly_used_pct: Option<f64>,
    pub weekly_resets_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedAgyQuota {
    pub fetched_at: String,
    pub pools: Vec<CachedAgyPool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedAgyAccountSnapshot {
    pub account_id: String,
    pub label: String,
    pub quota: CachedAgyQuota,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActiveAccountMarker {
    account_id: String,
    updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredOAuthCreds {
    access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at_ts: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AntigravityToolsAccount {
    pub uuid: String,
    pub account_key: String,
    pub email: String,
    pub label: String,
    pub is_current: bool,
    pub is_forbidden: bool,
    pub tier: Option<String>,
    pub project_id: Option<String>,
    pub quota: Option<CachedAgyQuota>,
    pub file_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct OAuthLoginResult {
    pub account_id: String,
    pub label: String,
    pub email_hint: String,
    pub project_id: Option<String>,
    pub tier: Option<String>,
    pub storage_backend: &'static str,
    pub initial_quota_ok: bool,
}

#[derive(Debug, Clone)]
pub struct AgyDiagnostics {
    pub antigravity_tools_detected: bool,
    pub antigravity_tools_accounts: usize,
    pub oauth_client_source: Option<&'static str>,
    pub keyring_available: bool,
    pub managed_oauth_accounts: usize,
    pub user_agent: String,
}

#[derive(Debug, Clone)]
enum AgyProbeTarget {
    DefaultDir,
    CustomDir(PathBuf),
    CredFile(PathBuf),
    AntigravityToolsFile {
        file_path: PathBuf,
        project_id: Option<String>,
        tier: Option<String>,
    },
    ManagedOAuth {
        account_id: String,
        project_id: Option<String>,
        tier: Option<String>,
    },
}

pub fn resolve_agy_user_agent(cfg: Option<&AppConfig>) -> String {
    if let Ok(env_ua) = std::env::var("AGY_USER_AGENT") {
        let trimmed = env_ua.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(ua) = cfg.and_then(|c| c.agy_user_agent.as_deref()) {
        let trimmed = ua.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    DEFAULT_AGY_USER_AGENT.to_string()
}

pub fn is_installed(paths: &DataPaths) -> bool {
    paths.gemini_dir.join("antigravity-cli").is_dir()
        || paths.gemini_dir.join("antigravity").is_dir()
        || paths.gemini_dir.join("oauth_creds.json").is_file()
        || paths.antigravity_tools_dir.join("accounts.json").is_file()
        || find_agy_binary().is_some()
}

pub fn find_agy_binary() -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("agy");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for fallback in ["/usr/bin/agy", "/usr/local/bin/agy"] {
        let p = PathBuf::from(fallback);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Resolves a configured Antigravity account directory to its inner `.gemini` directory.
/// Supports both isolated-HOME layouts (`~/.agy-accounts/acc2/.gemini`) and direct `.gemini` dirs (`~/.gemini-2`).
pub fn resolve_gemini_subdir(dir: &Path) -> PathBuf {
    let nested = dir.join(".gemini");
    if nested.is_dir() {
        nested
    } else {
        dir.to_path_buf()
    }
}

fn prepare_isolated_agy_home(
    paths: &DataPaths,
    account_key: &str,
    custom_dir: &Path,
) -> Option<PathBuf> {
    if custom_dir.join(".gemini").is_dir() {
        return Some(custom_dir.to_path_buf());
    }
    let looks_like_gemini_dir = custom_dir.join("antigravity-cli").is_dir()
        || custom_dir.join("antigravity-acp").is_dir()
        || custom_dir.join("antigravity").is_dir()
        || custom_dir.join("oauth_creds.json").is_file()
        || custom_dir.join("google_accounts.json").is_file();
    if !looks_like_gemini_dir {
        return Some(custom_dir.to_path_buf());
    }

    let bridge_home = paths
        .cache_dir
        .join("agy_home_bridge")
        .join(sanitize_account_key(account_key));
    fs::create_dir_all(&bridge_home).ok()?;
    let link_path = bridge_home.join(".gemini");
    let target = fs::canonicalize(custom_dir).unwrap_or_else(|_| custom_dir.to_path_buf());
    let needs_link = match fs::read_link(&link_path) {
        Ok(existing) => existing != target,
        Err(_) => true,
    };
    if needs_link {
        let _ = fs::remove_file(&link_path);
        let _ = fs::remove_dir_all(&link_path);
        std::os::unix::fs::symlink(&target, &link_path).ok()?;
    }
    Some(bridge_home)
}

/// Reads `<gemini_dir>/google_accounts.json` to derive a stable non-secret account key and label.
pub fn read_google_account_identity(dir: &Path) -> Option<(String, String)> {
    let gemini_dir = resolve_gemini_subdir(dir);
    let path = gemini_dir.join("google_accounts.json");
    let raw = fs::read_to_string(&path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let active = val.get("active")?;
    let email = active
        .as_str()
        .or_else(|| active.get("email").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some((sanitize_account_key(email), mask_email_label(email)))
}

fn account_snapshot_path(paths: &DataPaths, account_key: &str) -> PathBuf {
    paths
        .accounts_cache_dir(ProviderId::Agy)
        .join(format!("{}.json", sanitize_account_key(account_key)))
}

fn active_marker_path(paths: &DataPaths) -> PathBuf {
    paths
        .accounts_cache_dir(ProviderId::Agy)
        .join("_active_marker.json")
}

fn read_active_marker(paths: &DataPaths) -> Option<ActiveAccountMarker> {
    let raw = fs::read_to_string(active_marker_path(paths)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_active_marker(paths: &DataPaths, account_id: &str, now_ts: i64) {
    let marker = ActiveAccountMarker {
        account_id: account_id.to_string(),
        updated_at: now_ts,
    };
    if let Ok(bytes) = serde_json::to_vec(&marker) {
        let _ = atomic_write(&active_marker_path(paths), &bytes);
    }
}

pub fn save_account_snapshot(
    paths: &DataPaths,
    account_id: &str,
    label: &str,
    quota: &CachedAgyQuota,
) {
    let snap = CachedAgyAccountSnapshot {
        account_id: sanitize_account_key(account_id),
        label: label.to_string(),
        quota: quota.clone(),
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&snap) {
        let _ = atomic_write(&account_snapshot_path(paths, &snap.account_id), &bytes);
    }
}

fn read_account_snapshot(path: &Path) -> Option<CachedAgyAccountSnapshot> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<CachedAgyAccountSnapshot>(&raw).ok()
}

pub fn load_quota(
    paths: &DataPaths,
    preferred_pool: &str,
    now: DateTime<Utc>,
    allow_network_probe: bool,
) -> ProviderQuotaRaw {
    load_quotas(
        paths,
        &AppConfig::default(),
        preferred_pool,
        now,
        allow_network_probe,
    )
    .into_iter()
    .next()
    .unwrap_or_else(|| ProviderQuotaRaw {
        available: false,
        reason: Some("no_data".to_string()),
        data_source: "none".to_string(),
        account_id: Some("default".to_string()),
        account_label: Some("Default".to_string()),
        is_active: true,
        ..Default::default()
    })
}

/// Reads `~/.antigravity_tools/accounts.json` and per-account `accounts/<uuid>.json` strictly read-only.
/// Never writes back to `~/.antigravity_tools/` and never copies tokens into `waybar-usage` caches.
pub fn read_antigravity_tools_accounts(paths: &DataPaths) -> Vec<AntigravityToolsAccount> {
    let index_path = paths.antigravity_tools_dir.join("accounts.json");
    let Ok(raw) = fs::read_to_string(&index_path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(obj) = val.as_object() else {
        return Vec::new();
    };
    let current_id = obj
        .get("current_agy_account_id")
        .or_else(|| obj.get("current_account_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(items) = obj.get("accounts").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in items.iter().filter_map(Value::as_object) {
        let Some(uuid) = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if item.get("disabled").and_then(Value::as_bool) == Some(true)
            || item.get("banned").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let file_path = paths
            .antigravity_tools_dir
            .join("accounts")
            .join(format!("{}.json", uuid));
        let detail_val = fs::read_to_string(&file_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok());
        let detail_obj = detail_val.as_ref().and_then(Value::as_object);
        if let Some(dobj) = detail_obj
            && (dobj.get("disabled").and_then(Value::as_bool) == Some(true)
                || dobj.get("banned").and_then(Value::as_bool) == Some(true))
        {
            continue;
        }

        let email = detail_obj
            .and_then(|d| d.get("email").and_then(Value::as_str))
            .or_else(|| item.get("email").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();
        let name = detail_obj
            .and_then(|d| d.get("name").and_then(Value::as_str))
            .or_else(|| item.get("name").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let key_seed = if !email.is_empty() {
            email.as_str()
        } else {
            uuid
        };
        let account_key = sanitize_account_key(key_seed);
        let label = if !email.is_empty() {
            mask_email_label(&email)
        } else {
            name.unwrap_or(uuid).to_string()
        };

        let project_id = detail_obj
            .and_then(|d| d.get("token"))
            .and_then(Value::as_object)
            .and_then(|t| read_json_nonempty_str(t, "project_id"));

        let quota_obj = detail_obj
            .and_then(|d| d.get("quota"))
            .and_then(Value::as_object);
        let is_forbidden = quota_obj
            .and_then(|q| q.get("is_forbidden").and_then(Value::as_bool))
            .unwrap_or(false);
        let tier = quota_obj
            .and_then(|q| read_json_nonempty_str(q, "subscription_tier"))
            .map(|t| t.to_ascii_uppercase());
        let quota = quota_obj.and_then(|q| parse_antigravity_tools_quota(q, tier.clone(), is_forbidden));

        out.push(AntigravityToolsAccount {
            uuid: uuid.to_string(),
            account_key,
            email,
            label,
            is_current: current_id == Some(uuid),
            is_forbidden,
            tier,
            project_id,
            quota,
            file_path,
        });
    }
    out
}

pub fn parse_antigravity_tools_quota(
    quota_obj: &serde_json::Map<String, Value>,
    tier: Option<String>,
    is_forbidden: bool,
) -> Option<CachedAgyQuota> {
    let fetched_at = quota_obj
        .get("last_updated")
        .and_then(Value::as_i64)
        .and_then(|ts| Utc.timestamp_opt(ts, 0).single())
        .or_else(|| {
            quota_obj
                .get("fetched_at")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339)
        })
        .unwrap_or_else(Utc::now);
    let val = Value::Object(quota_obj.clone());
    let groups = extract_agy_groups(&val)?;
    let mut parsed = build_agy_quota_from_api_at(&groups, None, fetched_at, tier)?;
    if is_forbidden {
        parsed.status_note = Some("forbidden".to_string());
    }
    Some(parsed)
}

#[derive(Debug, Clone)]
struct MergedAgyEntry {
    account_key: String,
    label: String,
    label_priority: u8,
    is_active: bool,
    is_default_dir: bool,
    source_tag: &'static str,
    tier: Option<String>,
    quota: Option<CachedAgyQuota>,
    probe_target: Option<AgyProbeTarget>,
    probe_priority: u8,
    sort_group: u8,
}

fn is_newer_quota(candidate: &CachedAgyQuota, existing: Option<&CachedAgyQuota>) -> bool {
    let Some(prev) = existing else {
        return true;
    };
    parse_rfc3339(&candidate.fetched_at) > parse_rfc3339(&prev.fetched_at)
}

fn upsert_merged_entry(
    entries: &mut HashMap<String, MergedAgyEntry>,
    incoming: MergedAgyEntry,
) {
    if let Some(cur) = entries.get_mut(&incoming.account_key) {
        if incoming.label_priority > cur.label_priority {
            cur.label = incoming.label;
            cur.label_priority = incoming.label_priority;
        }
        cur.is_active |= incoming.is_active;
        cur.is_default_dir |= incoming.is_default_dir;
        if cur.tier.is_none() && incoming.tier.is_some() {
            cur.tier = incoming.tier;
        }
        if incoming.sort_group < cur.sort_group {
            cur.sort_group = incoming.sort_group;
            cur.source_tag = incoming.source_tag;
        }
        if let Some(inc_q) = incoming.quota {
            if is_newer_quota(&inc_q, cur.quota.as_ref()) {
                let carried_tier = inc_q
                    .tier
                    .clone()
                    .or_else(|| cur.quota.as_ref().and_then(|q| q.tier.clone()))
                    .or_else(|| cur.tier.clone());
                let mut merged = merge_carried_pools(inc_q, cur.quota.as_ref());
                if merged.tier.is_none() {
                    merged.tier = carried_tier;
                }
                cur.quota = Some(merged);
            } else if let Some(ref mut cur_q) = cur.quota
                && cur_q.tier.is_none()
                && inc_q.tier.is_some()
            {
                cur_q.tier = inc_q.tier;
            }
        }
        if incoming.probe_target.is_some()
            && (cur.probe_target.is_none() || incoming.probe_priority > cur.probe_priority)
        {
            cur.probe_target = incoming.probe_target;
            cur.probe_priority = incoming.probe_priority;
        }
    } else {
        entries.insert(incoming.account_key.clone(), incoming);
    }
}

pub fn load_quotas(
    paths: &DataPaths,
    cfg: &AppConfig,
    preferred_pool: &str,
    now: DateTime<Utc>,
    allow_network_probe: bool,
) -> Vec<ProviderQuotaRaw> {
    let now_ts = now.timestamp();
    let ua = resolve_agy_user_agent(Some(cfg));
    let configured = cfg.accounts_for(ProviderId::Agy);
    let ignored: HashSet<&str> = cfg.ignored_agy_accounts.iter().map(String::as_str).collect();

    // Check whether a configured path profile explicitly maps to the default `~/.gemini` directory
    let default_profile = configured
        .iter()
        .copied()
        .find(|p| !p.is_oauth() && paths.expand_path(&p.path) == paths.gemini_dir);

    let detected_identity = read_google_account_identity(&paths.gemini_dir);
    let at_accounts = read_antigravity_tools_accounts(paths);
    let has_at_accounts = at_accounts
        .iter()
        .any(|a| !ignored.contains(a.account_key.as_str()));

    let (default_id, default_label, default_label_prio) = match (&detected_identity, default_profile)
    {
        (Some((det_id, _)), Some(prof)) => (det_id.clone(), prof.label.clone(), 3),
        (Some((det_id, det_lbl)), None) => (det_id.clone(), det_lbl.clone(), 2),
        (None, Some(prof)) => (sanitize_account_key(&prof.id), prof.label.clone(), 3),
        (None, None) => ("default".to_string(), "Default".to_string(), 1),
    };

    let active_key: Option<String> = if detected_identity.is_some() || default_profile.is_some() {
        Some(default_id.clone())
    } else {
        at_accounts
            .iter()
            .find(|a| a.is_current && !ignored.contains(a.account_key.as_str()))
            .or_else(|| {
                at_accounts
                    .iter()
                    .find(|a| !ignored.contains(a.account_key.as_str()))
            })
            .map(|a| a.account_key.clone())
    };

    let prev_marker = read_active_marker(paths);
    let switched_away_from_prev = prev_marker
        .as_ref()
        .is_some_and(|m| m.account_id != default_id);
    if detected_identity.is_some() || default_profile.is_some() {
        write_active_marker(paths, &default_id, now_ts);
    }

    let mut merged_map: HashMap<String, MergedAgyEntry> = HashMap::new();

    // 1. Default `~/.gemini` account (include when ~/.gemini identity/cache exists, or as fallback when no other accounts exist)
    let per_acct_path = account_snapshot_path(paths, &default_id);
    let existing_per_acct = read_account_snapshot(&per_acct_path).map(|s| s.quota);
    let existing_per_acct_ts = existing_per_acct
        .as_ref()
        .and_then(|c| parse_rfc3339(&c.fetched_at));
    let mut best_default: Option<CachedAgyQuota> = existing_per_acct;

    if !switched_away_from_prev {
        let cache_path = paths.cache_dir.join("agy_quota_cache.json");
        let hook_cache_path = paths.cache_dir.join("agy_hook_status.json");
        let legacy_cache = paths.legacy_usage_dir.join("agy_quota_cache.json");
        for candidate in [&hook_cache_path, &cache_path, &legacy_cache] {
            if let Some(c) = read_agy_cache(candidate)
                && is_newer_quota(&c, best_default.as_ref())
            {
                best_default = Some(c);
            }
        }
    } else if let Some(hook_c) = read_agy_cache(&paths.cache_dir.join("agy_hook_status.json"))
        && let Some(marker) = &prev_marker
        && parse_rfc3339(&hook_c.fetched_at).is_some_and(|dt| dt.timestamp() >= marker.updated_at)
    {
        best_default = Some(hook_c);
    }

    if let Some(ref cached) = best_default
        && (detected_identity.is_some() || default_profile.is_some())
        && existing_per_acct_ts.is_none_or(|old_dt| {
            parse_rfc3339(&cached.fetched_at).is_some_and(|new_dt| new_dt > old_dt)
        })
    {
        save_account_snapshot(paths, &default_id, &default_label, cached);
    }

    let include_default = detected_identity.is_some()
        || default_profile.is_some()
        || best_default.is_some()
        || (!has_at_accounts && configured.is_empty());
    if include_default {
        let is_active = active_key.as_deref() == Some(default_id.as_str()) || active_key.is_none();
        upsert_merged_entry(
            &mut merged_map,
            MergedAgyEntry {
                account_key: default_id.clone(),
                label: default_label.clone(),
                label_priority: default_label_prio,
                is_active,
                is_default_dir: true,
                source_tag: "default",
                tier: best_default.as_ref().and_then(|q| q.tier.clone()),
                quota: best_default,
                probe_target: Some(AgyProbeTarget::DefaultDir),
                probe_priority: 1,
                sort_group: 0,
            },
        );
    }

    // 2. Zero-config read-only `~/.antigravity_tools/` accounts
    for at in at_accounts {
        if ignored.contains(at.account_key.as_str()) {
            continue;
        }
        let cached_snap =
            read_account_snapshot(&account_snapshot_path(paths, &at.account_key)).map(|s| s.quota);
        let mut best_q = cached_snap.clone();
        if let Some(at_q) = at.quota
            && is_newer_quota(&at_q, best_q.as_ref())
        {
            let mut merged = merge_carried_pools(at_q, best_q.as_ref());
            if merged.tier.is_none() {
                merged.tier = at.tier.clone();
            }
            save_account_snapshot(paths, &at.account_key, &at.label, &merged);
            best_q = Some(merged);
        }
        let is_active = active_key.as_deref() == Some(at.account_key.as_str());
        upsert_merged_entry(
            &mut merged_map,
            MergedAgyEntry {
                account_key: at.account_key.clone(),
                label: at.label.clone(),
                label_priority: 2,
                is_active,
                is_default_dir: false,
                source_tag: "antigravity-tools",
                tier: at.tier.clone(),
                quota: best_q,
                probe_target: Some(AgyProbeTarget::AntigravityToolsFile {
                    file_path: at.file_path,
                    project_id: at.project_id,
                    tier: at.tier,
                }),
                probe_priority: 2,
                sort_group: 1,
            },
        );
    }

    // 3. Configured Antigravity profiles (built-in OAuth accounts, isolated directories, or OAuth JSON files)
    for prof in configured {
        if prof.is_oauth() {
            let prof_key = sanitize_account_key(&prof.id);
            let cached =
                read_account_snapshot(&account_snapshot_path(paths, &prof_key)).map(|s| s.quota);
            let is_active = active_key.as_deref() == Some(prof_key.as_str());
            upsert_merged_entry(
                &mut merged_map,
                MergedAgyEntry {
                    account_key: prof_key.clone(),
                    label: prof.label.clone(),
                    label_priority: 3,
                    is_active,
                    is_default_dir: false,
                    source_tag: "oauth",
                    tier: prof.tier.clone(),
                    quota: cached,
                    probe_target: Some(AgyProbeTarget::ManagedOAuth {
                        account_id: prof_key,
                        project_id: prof.project_id.clone(),
                        tier: prof.tier.clone(),
                    }),
                    probe_priority: 3,
                    sort_group: 1,
                },
            );
            continue;
        }

        let expanded = paths.expand_path(&prof.path);
        if expanded == paths.gemini_dir {
            continue;
        }
        let dir_identity = if expanded.is_dir() {
            read_google_account_identity(&expanded)
        } else {
            None
        };
        let prof_key = dir_identity
            .as_ref()
            .map(|(det_id, _)| det_id.clone())
            .unwrap_or_else(|| sanitize_account_key(&prof.id));

        let cached = read_account_snapshot(&account_snapshot_path(paths, &prof_key))
            .or_else(|| {
                read_account_snapshot(&account_snapshot_path(
                    paths,
                    &sanitize_account_key(&prof.id),
                ))
            })
            .map(|s| s.quota);
        let target = if expanded.is_dir() {
            AgyProbeTarget::CustomDir(expanded)
        } else {
            AgyProbeTarget::CredFile(expanded)
        };
        let is_active = active_key.as_deref() == Some(prof_key.as_str());
        upsert_merged_entry(
            &mut merged_map,
            MergedAgyEntry {
                account_key: prof_key,
                label: prof.label.clone(),
                label_priority: 3,
                is_active,
                is_default_dir: false,
                source_tag: "profile",
                tier: prof.tier.clone(),
                quota: cached,
                probe_target: Some(target),
                probe_priority: 2,
                sort_group: 1,
            },
        );
    }

    // 4. Passively remembered snapshots from previous external switches
    let accounts_dir = paths.accounts_cache_dir(ProviderId::Agy);
    if let Ok(rd) = fs::read_dir(&accounts_dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if fname.starts_with('_')
                || fname.starts_with('.')
                || path.extension().and_then(|e| e.to_str()) != Some("json")
            {
                continue;
            }
            let Some(snap) = read_account_snapshot(&path) else {
                continue;
            };
            let key = sanitize_account_key(&snap.account_id);
            if merged_map.contains_key(&key) || ignored.contains(key.as_str()) {
                continue;
            }
            let recent = parse_rfc3339(&snap.quota.fetched_at)
                .is_some_and(|dt| now_ts - dt.timestamp() <= PASSIVE_RETENTION_SECS);
            let has_unexpired = snap.quota.pools.iter().any(|p| {
                p.session_resets_at.is_some_and(|r| r > now_ts)
                    || p.weekly_resets_at.is_some_and(|r| r > now_ts)
            });
            if recent || has_unexpired {
                upsert_merged_entry(
                    &mut merged_map,
                    MergedAgyEntry {
                        account_key: key,
                        label: snap.label,
                        label_priority: 1,
                        is_active: false,
                        is_default_dir: false,
                        source_tag: "cached",
                        tier: snap.quota.tier.clone(),
                        quota: Some(snap.quota),
                        probe_target: None,
                        probe_priority: 0,
                        sort_group: 2,
                    },
                );
            }
        }
    }

    let mut ordered: Vec<MergedAgyEntry> = merged_map.into_values().collect();
    ordered.sort_by(|a, b| {
        b.is_active
            .cmp(&a.is_active)
            .then_with(|| a.sort_group.cmp(&b.sort_group))
            .then_with(|| a.label.cmp(&b.label))
            .then_with(|| a.account_key.cmp(&b.account_key))
    });

    if !ordered.is_empty() && !ordered.iter().any(|e| e.is_active) {
        ordered[0].is_active = true;
    }

    let mut results = Vec::with_capacity(ordered.len());
    for entry in ordered {
        let is_fresh = entry
            .quota
            .as_ref()
            .and_then(|c| parse_rfc3339(&c.fetched_at))
            .is_some_and(|dt| (now - dt).num_seconds() <= CACHE_FRESH_SECS);

        if allow_network_probe
            && !is_fresh
            && let Some(target) = entry.probe_target.clone()
        {
            spawn_agy_background_probe(
                paths.clone(),
                entry.account_key.clone(),
                entry.label.clone(),
                target,
                entry.is_default_dir,
                entry.quota.clone(),
                ua.clone(),
            );
        }

        let mut raw = match entry.quota {
            Some(mut cached) => {
                if cached.tier.is_none() {
                    cached.tier = entry.tier.clone();
                }
                render_cached_agy(cached, preferred_pool, now, entry.source_tag)
            }
            None => ProviderQuotaRaw {
                available: false,
                reason: Some("no_data".to_string()),
                data_source: format!("agy-{}", entry.source_tag),
                badge: entry.tier.clone(),
                ..Default::default()
            },
        };
        raw.account_id = Some(entry.account_key);
        raw.account_label = Some(entry.label);
        raw.is_active = entry.is_active;
        results.push(raw);
    }

    results
}

pub fn probe_blocking_into_cache(paths: &DataPaths) -> Option<CachedAgyQuota> {
    let cfg = AppConfig::load(paths);
    let ua = resolve_agy_user_agent(Some(&cfg));
    let (active_id, active_label) = read_google_account_identity(&paths.gemini_dir)
        .unwrap_or_else(|| ("default".to_string(), "Default".to_string()));
    let existing = read_account_snapshot(&account_snapshot_path(paths, &active_id))
        .map(|s| s.quota)
        .or_else(|| read_agy_cache(&paths.cache_dir.join("agy_quota_cache.json")));
    let probed = probe_quota_for_target(paths, &active_id, &AgyProbeTarget::DefaultDir, &ua)?;
    let merged = merge_carried_pools(probed, existing.as_ref());
    if let Ok(bytes) = serde_json::to_vec_pretty(&merged) {
        let _ = atomic_write(&paths.cache_dir.join("agy_quota_cache.json"), &bytes);
    }
    save_account_snapshot(paths, &active_id, &active_label, &merged);
    Some(merged)
}

pub fn probe_blocking_all_accounts(paths: &DataPaths, cfg: &AppConfig) {
    let ua = resolve_agy_user_agent(Some(cfg));
    let ignored: HashSet<&str> = cfg.ignored_agy_accounts.iter().map(String::as_str).collect();
    let mut jobs: HashMap<String, (String, AgyProbeTarget, bool, u8)> = HashMap::new();

    if let Some((det_id, det_lbl)) = read_google_account_identity(&paths.gemini_dir) {
        jobs.insert(det_id, (det_lbl, AgyProbeTarget::DefaultDir, true, 1));
    } else if paths.gemini_dir.join("antigravity-cli").is_dir()
        || paths.gemini_dir.join("oauth_creds.json").is_file()
    {
        jobs.insert(
            "default".to_string(),
            ("Default".to_string(), AgyProbeTarget::DefaultDir, true, 1),
        );
    }

    for at in read_antigravity_tools_accounts(paths) {
        if ignored.contains(at.account_key.as_str()) {
            continue;
        }
        let is_default = jobs
            .get(&at.account_key)
            .is_some_and(|(_, _, is_def, _)| *is_def);
        jobs.entry(at.account_key.clone())
            .and_modify(|e| {
                if 2 > e.3 {
                    e.1 = AgyProbeTarget::AntigravityToolsFile {
                        file_path: at.file_path.clone(),
                        project_id: at.project_id.clone(),
                        tier: at.tier.clone(),
                    };
                    e.3 = 2;
                }
            })
            .or_insert_with(|| {
                (
                    at.label.clone(),
                    AgyProbeTarget::AntigravityToolsFile {
                        file_path: at.file_path,
                        project_id: at.project_id,
                        tier: at.tier,
                    },
                    is_default,
                    2,
                )
            });
    }

    for prof in cfg.accounts_for(ProviderId::Agy) {
        if prof.is_oauth() {
            let key = sanitize_account_key(&prof.id);
            let is_default = jobs.get(&key).is_some_and(|(_, _, is_def, _)| *is_def);
            jobs.insert(
                key.clone(),
                (
                    prof.label.clone(),
                    AgyProbeTarget::ManagedOAuth {
                        account_id: key,
                        project_id: prof.project_id.clone(),
                        tier: prof.tier.clone(),
                    },
                    is_default,
                    3,
                ),
            );
            continue;
        }
        let expanded = paths.expand_path(&prof.path);
        if expanded == paths.gemini_dir {
            continue;
        }
        let key = if expanded.is_dir() {
            read_google_account_identity(&expanded)
                .map(|(k, _)| k)
                .unwrap_or_else(|| sanitize_account_key(&prof.id))
        } else {
            sanitize_account_key(&prof.id)
        };
        let target = if expanded.is_dir() {
            AgyProbeTarget::CustomDir(expanded)
        } else {
            AgyProbeTarget::CredFile(expanded)
        };
        jobs.entry(key).or_insert((prof.label.clone(), target, false, 2));
    }

    std::thread::scope(|scope| {
        for (account_key, (label, target, is_default, _)) in jobs {
            let ua_ref = &ua;
            scope.spawn(move || {
                let existing = read_account_snapshot(&account_snapshot_path(paths, &account_key))
                    .map(|s| s.quota);
                if let Some(probed) = probe_quota_for_target(paths, &account_key, &target, ua_ref) {
                    let merged = merge_carried_pools(probed, existing.as_ref());
                    save_account_snapshot(paths, &account_key, &label, &merged);
                    if is_default
                        && let Ok(bytes) = serde_json::to_vec_pretty(&merged)
                    {
                        let _ =
                            atomic_write(&paths.cache_dir.join("agy_quota_cache.json"), &bytes);
                    }
                }
            });
        }
    });
}

fn spawn_agy_background_probe(
    paths: DataPaths,
    account_id: String,
    account_label: String,
    target: AgyProbeTarget,
    is_default: bool,
    existing: Option<CachedAgyQuota>,
    ua: String,
) {
    let lock = PROBE_IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = lock.lock() {
        if let Some(last) = guard.get(&account_id)
            && last.elapsed() < Duration::from_secs(PROBE_COOLDOWN_SECS)
        {
            return;
        }
        guard.insert(account_id.clone(), Instant::now());
    }
    std::thread::spawn(move || {
        if let Some(probed) = probe_quota_for_target(&paths, &account_id, &target, &ua) {
            let merged = merge_carried_pools(probed, existing.as_ref());
            save_account_snapshot(&paths, &account_id, &account_label, &merged);
            if is_default
                && let Ok(bytes) = serde_json::to_vec_pretty(&merged)
            {
                let _ = atomic_write(&paths.cache_dir.join("agy_quota_cache.json"), &bytes);
            }
            notify_running_bar(&paths);
        }
    });
}

fn has_complete_gemini_quota(q: &CachedAgyQuota) -> bool {
    q.pools.iter().any(|p| {
        p.id == "gemini" && p.session_used_pct.is_some() && p.weekly_used_pct.is_some()
    })
}

fn probe_quota_for_target(
    paths: &DataPaths,
    account_key: &str,
    target: &AgyProbeTarget,
    ua: &str,
) -> Option<CachedAgyQuota> {
    match target {
        AgyProbeTarget::DefaultDir => {
            // Try fast modern-UA HTTP probe first (~200ms); fall back to `agy -p /usage` if incomplete
            let http_res = probe_via_oauth(paths, account_key, &paths.gemini_dir, None, None, None, ua);
            if let Some(ref q) = http_res
                && has_complete_gemini_quota(q)
            {
                return http_res;
            }
            probe_via_cli(paths, account_key, None).or(http_res)
        }
        AgyProbeTarget::CustomDir(dir) => {
            let gemini_dir = resolve_gemini_subdir(dir);
            let http_res = probe_via_oauth(paths, account_key, &gemini_dir, None, None, None, ua);
            if let Some(ref q) = http_res
                && has_complete_gemini_quota(q)
            {
                return http_res;
            }
            probe_via_cli(paths, account_key, Some(dir)).or(http_res)
        }
        AgyProbeTarget::CredFile(file) => {
            let parent = file.parent().unwrap_or(&paths.gemini_dir);
            probe_via_oauth(paths, account_key, parent, Some(file), None, None, ua)
        }
        AgyProbeTarget::AntigravityToolsFile {
            file_path,
            project_id,
            tier,
        } => probe_via_antigravity_tools_token(
            paths,
            account_key,
            file_path,
            project_id.as_deref(),
            tier.clone(),
            ua,
        ),
        AgyProbeTarget::ManagedOAuth {
            account_id,
            project_id,
            tier,
        } => probe_via_managed_oauth(
            paths,
            account_id,
            project_id.as_deref(),
            tier.clone(),
            ua,
        ),
    }
}

fn probe_via_cli(
    paths: &DataPaths,
    account_key: &str,
    custom_gemini_dir: Option<&Path>,
) -> Option<CachedAgyQuota> {
    let agy = find_agy_binary()?;
    let cooldown_lock = CLI_AUTH_COOLDOWN_UNTIL.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cooldown_lock.lock()
        && let Some(&until) = guard.get(account_key)
        && Instant::now() < until
    {
        return None;
    }

    let _ = fs::create_dir_all(&paths.cache_dir);
    let log_path = paths
        .cache_dir
        .join(format!("agy_usage_cli_{}.log", sanitize_account_key(account_key)));

    let mut cmd = Command::new(&agy);
    cmd.args([
        "-p",
        "/usage",
        "--output-format",
        "json",
        "--log-file",
        &log_path.to_string_lossy(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .env("BROWSER", "/bin/true");

    if let Some(dir) = custom_gemini_dir {
        // `agy -p /usage` resolves credentials via `$HOME/.gemini`; set an isolated HOME and
        // `SSH_CONNECTION=1` so `agy` reads that profile's file-based token instead of colliding
        // with the desktop keyring's primary account.
        let isolated_home = prepare_isolated_agy_home(paths, account_key, dir)?;
        cmd.env("HOME", isolated_home).env("SSH_CONNECTION", "1");
    } else if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
        // Default account: clear SSH_* markers on a desktop D-Bus session so `agy` reads the
        // desktop keyring cleanly even when invoked from an SSH or remote terminal.
        cmd.env_remove("SSH_CLIENT")
            .env_remove("SSH_CONNECTION")
            .env_remove("SSH_TTY");
    }

    let mut child = cmd.spawn().ok()?;
    let stdout_pipe = child.stdout.take()?;
    let stderr_pipe = child.stderr.take()?;

    let auth_required = Arc::new(AtomicBool::new(false));
    let auth_out = Arc::clone(&auth_required);
    let out_handle = std::thread::spawn(move || read_capped_stream(stdout_pipe, auth_out));
    let auth_err = Arc::clone(&auth_required);
    let err_handle = std::thread::spawn(move || read_capped_stream(stderr_pipe, auth_err));

    let deadline = Instant::now() + Duration::from_secs(CLI_PROBE_TIMEOUT_SECS);
    let status = loop {
        if auth_required.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();

    let saw_auth = auth_required.load(Ordering::Relaxed)
        || contains_auth_required(&stdout_bytes)
        || contains_auth_required(&stderr_bytes);
    if saw_auth {
        if let Ok(mut guard) = cooldown_lock.lock() {
            guard.insert(
                account_key.to_string(),
                Instant::now() + Duration::from_secs(AUTH_ERROR_COOLDOWN_SECS),
            );
        }
        return None;
    }

    let st = status?;
    if !st.success() {
        return None;
    }
    let raw = String::from_utf8(stdout_bytes).ok()?;
    let parsed = parse_agy_cli_usage_json(&raw)?;
    if let Ok(mut guard) = cooldown_lock.lock() {
        guard.remove(account_key);
    }
    Some(parsed)
}

fn read_capped_stream<R: Read>(mut reader: R, auth_flag: Arc<AtomicBool>) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(MAX_CLI_OUTPUT_BYTES.saturating_sub(buf.len()));
                if take > 0 {
                    buf.extend_from_slice(&chunk[..take]);
                }
                if contains_auth_required(&chunk[..n]) || contains_auth_required(&buf) {
                    auth_flag.store(true, Ordering::Relaxed);
                }
                if buf.len() >= MAX_CLI_OUTPUT_BYTES {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    buf
}

fn contains_auth_required(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    text.contains("Authentication required") || text.contains("not authenticated")
}

pub fn parse_agy_cli_usage_json(raw: &str) -> Option<CachedAgyQuota> {
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
    let data = val
        .as_object()?
        .get("command")
        .and_then(Value::as_object)
        .and_then(|c| c.get("data"))
        .unwrap_or(&val);
    let groups = extract_agy_groups(data)?;
    build_agy_quota_from_api(&groups, None)
}

fn render_cached_agy(
    cached: CachedAgyQuota,
    preferred_pool: &str,
    now: DateTime<Utc>,
    source_tag: &str,
) -> ProviderQuotaRaw {
    let now_ts = now.timestamp();
    let updated_at = parse_rfc3339(&cached.fetched_at);
    let available_pools: Vec<String> = cached.pools.iter().map(|p| p.id.clone()).collect();
    let chosen = cached
        .pools
        .iter()
        .find(|p| p.id == preferred_pool)
        .or_else(|| cached.pools.first());

    let badge = match (&cached.tier, &cached.status_note) {
        (Some(t), Some(note)) if note == "reauth_required" => Some(format!("{} · 需重登", t)),
        (Some(t), Some(note)) if note == "forbidden" => Some(format!("{} · 受限", t)),
        (Some(t), _) => Some(t.clone()),
        (None, Some(note)) if note == "reauth_required" => Some("需重登".to_string()),
        (None, Some(note)) if note == "forbidden" => Some("受限".to_string()),
        _ => None,
    };

    let Some(pool) = chosen else {
        return ProviderQuotaRaw {
            available: false,
            reason: Some("no_data".to_string()),
            badge,
            ..Default::default()
        };
    };

    let make_slot = |pct: Option<f64>, reset: Option<i64>| -> Option<RawQuotaSlot> {
        let pct = pct?;
        let expired = reset.is_some_and(|r| r <= now_ts);
        Some(RawQuotaSlot {
            used_percent: Some(if expired { 0.0 } else { pct.clamp(0.0, 100.0) }),
            resets_at: reset,
            window_minutes: None,
            reset_done: expired,
        })
    };

    ProviderQuotaRaw {
        available: true,
        session: make_slot(pool.session_used_pct, pool.session_resets_at),
        weekly: make_slot(pool.weekly_used_pct, pool.weekly_resets_at),
        updated_at,
        data_source: format!("agy-{}", source_tag),
        badge,
        available_pools,
        active_pool: Some(pool.id.clone()),
        ..Default::default()
    }
}

fn read_agy_cache(path: &Path) -> Option<CachedAgyQuota> {
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    // Support both our native schema ("pools") and aqua5230/usage schema ("groups")
    if val.get("pools").is_some() {
        return serde_json::from_value::<CachedAgyQuota>(val).ok();
    }
    let obj = val.as_object()?;
    let fetched_at = obj.get("fetched_at")?.as_str()?.to_string();
    let fetched_dt = parse_rfc3339(&fetched_at)?;
    let groups = obj.get("groups")?.as_array()?;
    let mut pools = Vec::new();
    for g in groups {
        let Some(gobj) = g.as_object() else { continue };
        let name = gobj.get("name").and_then(Value::as_str).unwrap_or("");
        let id = classify_group_id(name)?;
        let parse_win = |w: Option<&Value>| -> (Option<f64>, Option<i64>) {
            let Some(wobj) = w.and_then(Value::as_object) else {
                return (None, None);
            };
            let rem = wobj.get("remaining_percent").and_then(Value::as_f64);
            let used = rem.map(|r| (100.0 - r).clamp(0.0, 100.0));
            let mins = wobj.get("resets_in_minutes").and_then(Value::as_i64);
            let reset = mins.map(|m| fetched_dt.timestamp() + m * 60);
            (used, reset)
        };
        let (s_pct, s_rst) = parse_win(gobj.get("five_hour"));
        let (w_pct, mut w_rst) = parse_win(gobj.get("weekly"));
        if let Some(explicit) = gobj
            .get("weekly_resets_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339)
        {
            w_rst = Some(explicit.timestamp());
        }
        pools.push(CachedAgyPool {
            id,
            session_used_pct: s_pct,
            session_resets_at: s_rst,
            weekly_used_pct: w_pct,
            weekly_resets_at: w_rst,
        });
    }
    if pools.is_empty() {
        None
    } else {
        Some(CachedAgyQuota {
            fetched_at,
            pools,
            tier: None,
            status_note: None,
        })
    }
}

fn merge_carried_pools(
    mut fresh: CachedAgyQuota,
    previous: Option<&CachedAgyQuota>,
) -> CachedAgyQuota {
    let Some(prev) = previous else { return fresh };
    let now_ts = Utc::now().timestamp();
    if fresh.tier.is_none() {
        fresh.tier = prev.tier.clone();
    }
    for pool in &mut fresh.pools {
        if pool.weekly_used_pct.is_none()
            && let Some(old) = prev.pools.iter().find(|p| p.id == pool.id)
            && old.weekly_resets_at.is_some_and(|r| r > now_ts)
        {
            pool.weekly_used_pct = old.weekly_used_pct;
            pool.weekly_resets_at = old.weekly_resets_at;
        }
    }
    fresh
}

#[derive(Debug)]
struct OAuthTokenBundle {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_at_ts: Option<i64>,
    client_id: Option<String>,
    client_secret: Option<String>,
    project_id: Option<String>,
}

fn read_json_nonempty_str(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn keyring_allowed() -> bool {
    std::env::var_os("WAYBAR_USAGE_HOME").is_none()
        && std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
        && find_in_path("secret-tool").is_some()
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn write_private_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    atomic_write(path, content)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn keyring_lookup(service: &str, account: &str) -> Option<String> {
    if !keyring_allowed() {
        return None;
    }
    let out = Command::new("secret-tool")
        .args(["lookup", "service", service, "account", account])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

fn keyring_store(label: &str, service: &str, account: &str, secret: &str) -> bool {
    if !keyring_allowed() {
        return false;
    }
    let Ok(mut child) = Command::new("secret-tool")
        .args([
            "store",
            &format!("--label={}", label),
            "service",
            service,
            "account",
            account,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(secret.as_bytes());
    }
    child.wait().is_ok_and(|st| st.success())
}

fn keyring_clear(service: &str, account: &str) -> bool {
    if !keyring_allowed() {
        return false;
    }
    Command::new("secret-tool")
        .args(["clear", "service", service, "account", account])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|st| st.success())
}

fn managed_creds_file_path(paths: &DataPaths, account_id: &str) -> PathBuf {
    paths
        .provider_credentials_dir(ProviderId::Agy)
        .join(format!("{}.json", sanitize_account_key(account_id)))
}

fn store_managed_oauth_creds(
    paths: &DataPaths,
    account_id: &str,
    creds: &StoredOAuthCreds,
) -> Result<&'static str, String> {
    let key = sanitize_account_key(account_id);
    let payload = serde_json::to_string(creds).map_err(|e| format!("serialize creds: {}", e))?;
    let label = format!("waybar-usage Antigravity ({})", key);
    if keyring_store(&label, KEYRING_MANAGED_SERVICE, &key, &payload) {
        let _ = fs::remove_file(managed_creds_file_path(paths, &key));
        return Ok("keyring");
    }
    write_private_file(&managed_creds_file_path(paths, &key), payload.as_bytes())
        .map_err(|e| format!("write private credential file: {}", e))?;
    Ok("file(0600)")
}

fn load_managed_oauth_creds(paths: &DataPaths, account_id: &str) -> Option<OAuthTokenBundle> {
    let key = sanitize_account_key(account_id);
    let raw = keyring_lookup(KEYRING_MANAGED_SERVICE, &key)
        .or_else(|| fs::read_to_string(managed_creds_file_path(paths, &key)).ok())?;
    let creds: StoredOAuthCreds = serde_json::from_str(&raw).ok()?;
    Some(OAuthTokenBundle {
        access_token: Some(creds.access_token).filter(|s| !s.is_empty()),
        refresh_token: creds.refresh_token.filter(|s| !s.is_empty()),
        expires_at_ts: creds.expires_at_ts,
        client_id: None,
        client_secret: None,
        project_id: creds.project_id.filter(|s| !s.is_empty()),
    })
}

pub fn delete_managed_oauth_creds(paths: &DataPaths, account_id: &str) -> bool {
    let key = sanitize_account_key(account_id);
    let cleared_kr = keyring_clear(KEYRING_MANAGED_SERVICE, &key);
    let cleared_file = fs::remove_file(managed_creds_file_path(paths, &key)).is_ok();
    if let Some(mem) = TOKEN_MEM_CACHE.get()
        && let Ok(mut guard) = mem.lock()
    {
        guard.remove(&key);
    }
    cleared_kr || cleared_file
}

pub fn save_oauth_client_credentials(
    paths: &DataPaths,
    client_id: &str,
    client_secret: &str,
) -> Result<&'static str, String> {
    let id = client_id.trim();
    let secret = client_secret.trim();
    if id.is_empty() || secret.is_empty() {
        return Err("client_id and client_secret must both be non-empty".to_string());
    }
    let payload = serde_json::to_string_pretty(&json!({
        "client_id": id,
        "client_secret": secret,
    }))
    .map_err(|e| format!("serialize client config: {}", e))?;
    if keyring_store(
        "waybar-usage Antigravity OAuth Client",
        KEYRING_CLIENT_SERVICE,
        "default",
        &payload,
    ) {
        return Ok("keyring");
    }
    write_private_file(&paths.oauth_client_config_file(), payload.as_bytes())
        .map_err(|e| format!("write oauth client config: {}", e))?;
    Ok("file(0600)")
}

fn read_oauth_file(path: &Path) -> Option<OAuthTokenBundle> {
    let bytes = fs::read(path).ok()?;
    if let Some(bundle) = parse_keyring_payload(&bytes) {
        return Some(bundle);
    }
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    let obj = val.as_object()?;
    let tok = obj.get("token").and_then(Value::as_object).unwrap_or(obj);
    let access = read_json_nonempty_str(tok, "access_token");
    let refresh = read_json_nonempty_str(tok, "refresh_token");
    let client_id = read_json_nonempty_str(tok, "client_id")
        .or_else(|| read_json_nonempty_str(obj, "client_id"));
    let client_secret = read_json_nonempty_str(tok, "client_secret")
        .or_else(|| read_json_nonempty_str(obj, "client_secret"));
    let project_id = read_json_nonempty_str(tok, "project_id")
        .or_else(|| read_json_nonempty_str(obj, "project_id"));
    let exp = tok
        .get("expiry_timestamp")
        .and_then(Value::as_i64)
        .or_else(|| {
            tok.get("expiry_date")
                .and_then(Value::as_i64)
                .map(|ms| if ms > 10_000_000_000 { ms / 1000 } else { ms })
        })
        .or_else(|| {
            tok.get("expiry")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339)
                .map(|d| d.timestamp())
        });
    if access.is_some() || refresh.is_some() {
        Some(OAuthTokenBundle {
            access_token: access,
            refresh_token: refresh,
            expires_at_ts: exp,
            client_id,
            client_secret,
            project_id,
        })
    } else {
        None
    }
}

fn read_linux_agy_credentials(
    paths: &DataPaths,
    gemini_dir: &Path,
    explicit_file: Option<&Path>,
) -> Option<OAuthTokenBundle> {
    if let Some(file) = explicit_file {
        return read_oauth_file(file);
    }

    // 1. Only check desktop libsecret keyring for the default `~/.gemini` directory
    if gemini_dir == paths.gemini_dir && keyring_allowed() {
        for attr_key in ["account", "user"] {
            if let Ok(out) = Command::new("secret-tool")
                .args(["lookup", "service", "gemini", attr_key, "antigravity"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                && out.status.success()
                && !out.stdout.is_empty()
                && let Some(bundle) = parse_keyring_payload(&out.stdout)
            {
                return Some(bundle);
            }
        }
    }

    // 2. Try <gemini_dir>/antigravity-cli/antigravity-oauth-token
    let legacy_token = gemini_dir
        .join("antigravity-cli")
        .join("antigravity-oauth-token");
    if let Ok(bytes) = fs::read(&legacy_token)
        && let Some(bundle) = parse_keyring_payload(&bytes)
    {
        return Some(bundle);
    }

    // 3. Try <gemini_dir>/antigravity-acp/acp_token.json
    let acp_token = gemini_dir.join("antigravity-acp").join("acp_token.json");
    if let Some(bundle) = read_oauth_file(&acp_token) {
        return Some(bundle);
    }

    // 4. Try <gemini_dir>/oauth_creds.json
    let oauth_creds = gemini_dir.join("oauth_creds.json");
    if let Some(bundle) = read_oauth_file(&oauth_creds) {
        return Some(bundle);
    }

    None
}

fn parse_keyring_payload(raw: &[u8]) -> Option<OAuthTokenBundle> {
    let trimmed = raw.trim_ascii();
    let decoded_vec;
    let json_bytes: &[u8] = if let Some(b64) = trimmed.strip_prefix(b"go-keyring-base64:") {
        decoded_vec = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
        &decoded_vec
    } else {
        trimmed
    };
    let val: Value = serde_json::from_slice(json_bytes).ok()?;
    let obj = val.as_object()?;
    let tok = obj.get("token").and_then(Value::as_object).unwrap_or(obj);
    let access = read_json_nonempty_str(tok, "access_token");
    let refresh = read_json_nonempty_str(tok, "refresh_token");
    let client_id = read_json_nonempty_str(tok, "client_id")
        .or_else(|| read_json_nonempty_str(obj, "client_id"));
    let client_secret = read_json_nonempty_str(tok, "client_secret")
        .or_else(|| read_json_nonempty_str(obj, "client_secret"));
    let project_id = read_json_nonempty_str(tok, "project_id")
        .or_else(|| read_json_nonempty_str(obj, "project_id"));
    let exp = tok
        .get("expiry")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339)
        .map(|d| d.timestamp())
        .or_else(|| tok.get("expiry_timestamp").and_then(Value::as_i64))
        .or_else(|| {
            tok.get("expiry_date")
                .and_then(Value::as_i64)
                .map(|ms| if ms > 10_000_000_000 { ms / 1000 } else { ms })
        });
    if access.is_none() && refresh.is_none() {
        None
    } else {
        Some(OAuthTokenBundle {
            access_token: access,
            refresh_token: refresh,
            expires_at_ts: exp,
            client_id,
            client_secret,
            project_id,
        })
    }
}

fn resolve_oauth_client_credentials_with_source(
    paths: &DataPaths,
    gemini_dir: Option<&Path>,
    bundle: Option<&OAuthTokenBundle>,
) -> Option<(String, String, &'static str)> {
    // 1. Environment variables
    if let (Ok(id), Ok(secret)) = (
        std::env::var("AGY_OAUTH_CLIENT_ID"),
        std::env::var("AGY_OAUTH_CLIENT_SECRET"),
    ) && !id.trim().is_empty()
        && !secret.trim().is_empty()
    {
        return Some((id.trim().to_string(), secret.trim().to_string(), "env"));
    }

    // 2. Inline bundle client credentials (if provided by token file)
    if let Some(b) = bundle
        && let (Some(id), Some(secret)) = (&b.client_id, &b.client_secret)
    {
        return Some((id.clone(), secret.clone(), "bundle"));
    }

    // 3. Dedicated keyring / 0600 local client config
    if let Some(raw) = keyring_lookup(KEYRING_CLIENT_SERVICE, "default")
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(obj) = val.as_object()
        && let (Some(id), Some(secret)) = (
            read_json_nonempty_str(obj, "client_id"),
            read_json_nonempty_str(obj, "client_secret"),
        )
    {
        return Some((id, secret, "keyring"));
    }

    if let Ok(raw) = fs::read_to_string(paths.oauth_client_config_file())
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(obj) = val.as_object()
        && let (Some(id), Some(secret)) = (
            read_json_nonempty_str(obj, "client_id"),
            read_json_nonempty_str(obj, "client_secret"),
        )
    {
        return Some((id, secret, "config-file"));
    }

    // 4. Existing local Antigravity ACP token file
    let mut dirs: Vec<&Path> = Vec::new();
    if let Some(d) = gemini_dir {
        dirs.push(d);
    }
    dirs.push(paths.gemini_dir.as_path());
    for dir in dirs {
        let acp_token = dir.join("antigravity-acp").join("acp_token.json");
        if let Ok(raw) = fs::read_to_string(&acp_token)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(obj) = val.as_object()
            && let (Some(id), Some(secret)) = (
                read_json_nonempty_str(obj, "client_id"),
                read_json_nonempty_str(obj, "client_secret"),
            )
        {
            return Some((id, secret, "acp_token.json"));
        }
    }

    None
}

enum RefreshOutcome {
    Refreshed(String, u64),
    InvalidGrant,
    Failed,
}

fn refresh_google_token_detailed(
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> RefreshOutcome {
    let form = [
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ];
    match ureq::post(TOKEN_URL)
        .timeout(Duration::from_secs(10))
        .send_form(&form)
    {
        Ok(resp) => {
            let Ok(val) = resp.into_json::<Value>() else {
                return RefreshOutcome::Failed;
            };
            let Some(obj) = val.as_object() else {
                return RefreshOutcome::Failed;
            };
            let Some(acc) = obj.get("access_token").and_then(Value::as_str) else {
                return RefreshOutcome::Failed;
            };
            let exp = obj.get("expires_in").and_then(Value::as_u64).unwrap_or(3600);
            RefreshOutcome::Refreshed(acc.to_string(), exp)
        }
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            if code == 400 && body.contains("invalid_grant") {
                RefreshOutcome::InvalidGrant
            } else {
                RefreshOutcome::Failed
            }
        }
        Err(_) => RefreshOutcome::Failed,
    }
}

fn is_http_auth_cooled_down(account_key: &str) -> bool {
    let lock = HTTP_AUTH_COOLDOWN_UNTIL.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = lock.lock()
        && let Some(&until) = guard.get(account_key)
        && Instant::now() < until
    {
        return true;
    }
    false
}

fn set_http_auth_cooldown(account_key: &str) {
    let lock = HTTP_AUTH_COOLDOWN_UNTIL.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = lock.lock() {
        guard.insert(
            account_key.to_string(),
            Instant::now() + Duration::from_secs(AUTH_ERROR_COOLDOWN_SECS),
        );
    }
}

fn clear_http_auth_cooldown(account_key: &str) {
    let lock = HTTP_AUTH_COOLDOWN_UNTIL.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = lock.lock() {
        guard.remove(account_key);
    }
}

fn resolve_access_token_from_bundle(
    paths: &DataPaths,
    account_key: &str,
    gemini_dir: Option<&Path>,
    bundle: &OAuthTokenBundle,
    force_refresh: bool,
    persist_managed: bool,
) -> Result<String, &'static str> {
    let mem = TOKEN_MEM_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if !force_refresh
        && let Ok(guard) = mem.lock()
        && let Some((tok, exp)) = guard.get(account_key)
        && exp.saturating_duration_since(Instant::now()) > Duration::from_secs(60)
    {
        return Ok(tok.clone());
    }

    let now_ts = Utc::now().timestamp();
    if !force_refresh
        && let (Some(acc), Some(exp)) = (&bundle.access_token, bundle.expires_at_ts)
        && exp - now_ts > 60
    {
        return Ok(acc.clone());
    }

    if let Some(refresh) = &bundle.refresh_token
        && let Some((client_id, client_secret, _)) =
            resolve_oauth_client_credentials_with_source(paths, gemini_dir, Some(bundle))
    {
        match refresh_google_token_detailed(&client_id, &client_secret, refresh) {
            RefreshOutcome::Refreshed(new_tok, expires_in) => {
                if let Ok(mut guard) = mem.lock() {
                    guard.insert(
                        account_key.to_string(),
                        (
                            new_tok.clone(),
                            Instant::now() + Duration::from_secs(expires_in),
                        ),
                    );
                }
                if persist_managed {
                    let updated = StoredOAuthCreds {
                        access_token: new_tok.clone(),
                        refresh_token: Some(refresh.clone()),
                        expires_at_ts: Some(now_ts + expires_in as i64),
                        project_id: bundle.project_id.clone(),
                    };
                    let _ = store_managed_oauth_creds(paths, account_key, &updated);
                }
                clear_http_auth_cooldown(account_key);
                return Ok(new_tok);
            }
            RefreshOutcome::InvalidGrant => {
                set_http_auth_cooldown(account_key);
                return Err("reauth_required");
            }
            RefreshOutcome::Failed => {}
        }
    }

    if !force_refresh
        && let Some(acc) = &bundle.access_token
    {
        return Ok(acc.clone());
    }
    Err("no_token")
}

enum HttpQuotaOutcome {
    Ok(CachedAgyQuota),
    Unauthorized,
    Forbidden,
    Failed,
}

fn fetch_quota_http_once(
    access_token: &str,
    project_id: Option<&str>,
    tier: Option<String>,
    ua: &str,
) -> HttpQuotaOutcome {
    let body = match project_id.filter(|s| !s.trim().is_empty()) {
        Some(pid) => json!({ "project": pid }),
        None => json!({}),
    };

    let mut summary_val: Option<Value> = None;
    let mut saw_401 = false;
    let mut saw_403 = false;

    let response_has_gemini = |val: &Value| -> bool {
        extract_agy_groups(val).is_some_and(|gs| {
            gs.iter().any(|g| {
                g.get("displayName")
                    .or_else(|| g.get("display_name"))
                    .or_else(|| g.get("name"))
                    .and_then(Value::as_str)
                    .and_then(classify_group_id)
                    .as_deref()
                    == Some("gemini")
            })
        })
    };

    for endpoint in QUOTA_ENDPOINTS {
        match ureq::post(endpoint)
            .set("Authorization", &format!("Bearer {}", access_token))
            .set("Content-Type", "application/json")
            .set("User-Agent", ua)
            .timeout(Duration::from_secs(10))
            .send_json(body.clone())
        {
            Ok(resp) => {
                if let Ok(val) = resp.into_json::<Value>() {
                    if response_has_gemini(&val) {
                        summary_val = Some(val);
                        break;
                    }
                    if summary_val.is_none() {
                        summary_val = Some(val);
                    }
                }
            }
            Err(ureq::Error::Status(401, _)) => {
                saw_401 = true;
                break;
            }
            Err(ureq::Error::Status(403, _)) => {
                saw_403 = true;
                break;
            }
            Err(_) => continue,
        }
    }

    if saw_401 {
        return HttpQuotaOutcome::Unauthorized;
    }
    if saw_403 {
        return HttpQuotaOutcome::Forbidden;
    }
    let Some(summary_val) = summary_val else {
        return HttpQuotaOutcome::Failed;
    };

    let Some(groups) = extract_agy_groups(&summary_val) else {
        return HttpQuotaOutcome::Failed;
    };
    let has_gemini = groups.iter().any(|g| {
        g.get("displayName")
            .or_else(|| g.get("display_name"))
            .or_else(|| g.get("name"))
            .and_then(Value::as_str)
            .and_then(classify_group_id)
            .as_deref()
            == Some("gemini")
    });

    let mut models_val: Option<Value> = None;
    if !has_gemini {
        for endpoint in MODELS_ENDPOINTS {
            if let Ok(resp) = ureq::post(endpoint)
                .set("Authorization", &format!("Bearer {}", access_token))
                .set("Content-Type", "application/json")
                .set("User-Agent", ua)
                .timeout(Duration::from_secs(10))
                .send_json(body.clone())
                && let Ok(val) = resp.into_json::<Value>()
            {
                models_val = Some(val);
                break;
            }
        }
    }

    match build_agy_quota_from_api_at(&groups, models_val.as_ref(), Utc::now(), tier) {
        Some(q) => HttpQuotaOutcome::Ok(q),
        None => HttpQuotaOutcome::Failed,
    }
}

fn probe_with_bundle(
    paths: &DataPaths,
    account_key: &str,
    gemini_dir: Option<&Path>,
    bundle: &OAuthTokenBundle,
    project_id_override: Option<&str>,
    tier: Option<String>,
    ua: &str,
    persist_managed: bool,
) -> Option<CachedAgyQuota> {
    if is_http_auth_cooled_down(account_key) {
        return None;
    }
    let project_id = project_id_override.or(bundle.project_id.as_deref());
    let token = match resolve_access_token_from_bundle(
        paths,
        account_key,
        gemini_dir,
        bundle,
        false,
        persist_managed,
    ) {
        Ok(t) => t,
        Err(_) => return None,
    };

    match fetch_quota_http_once(&token, project_id, tier.clone(), ua) {
        HttpQuotaOutcome::Ok(q) => {
            clear_http_auth_cooldown(account_key);
            Some(q)
        }
        HttpQuotaOutcome::Unauthorized => {
            // Force a single refresh_token exchange and retry once
            let refreshed = resolve_access_token_from_bundle(
                paths,
                account_key,
                gemini_dir,
                bundle,
                true,
                persist_managed,
            )
            .ok()?;
            match fetch_quota_http_once(&refreshed, project_id, tier, ua) {
                HttpQuotaOutcome::Ok(q) => {
                    clear_http_auth_cooldown(account_key);
                    Some(q)
                }
                HttpQuotaOutcome::Unauthorized | HttpQuotaOutcome::Forbidden => {
                    set_http_auth_cooldown(account_key);
                    None
                }
                HttpQuotaOutcome::Failed => None,
            }
        }
        HttpQuotaOutcome::Forbidden => {
            set_http_auth_cooldown(account_key);
            None
        }
        HttpQuotaOutcome::Failed => None,
    }
}

fn probe_via_oauth(
    paths: &DataPaths,
    account_key: &str,
    gemini_dir: &Path,
    explicit_file: Option<&Path>,
    project_id: Option<&str>,
    tier: Option<String>,
    ua: &str,
) -> Option<CachedAgyQuota> {
    let bundle = read_linux_agy_credentials(paths, gemini_dir, explicit_file)?;
    probe_with_bundle(
        paths,
        account_key,
        Some(gemini_dir),
        &bundle,
        project_id,
        tier,
        ua,
        false,
    )
}

fn probe_via_antigravity_tools_token(
    paths: &DataPaths,
    account_key: &str,
    file_path: &Path,
    project_id: Option<&str>,
    tier: Option<String>,
    ua: &str,
) -> Option<CachedAgyQuota> {
    let bundle = read_oauth_file(file_path)?;
    probe_with_bundle(
        paths,
        account_key,
        None,
        &bundle,
        project_id,
        tier,
        ua,
        false,
    )
}

fn probe_via_managed_oauth(
    paths: &DataPaths,
    account_id: &str,
    project_id: Option<&str>,
    tier: Option<String>,
    ua: &str,
) -> Option<CachedAgyQuota> {
    let bundle = load_managed_oauth_creds(paths, account_id)?;
    probe_with_bundle(
        paths,
        account_id,
        None,
        &bundle,
        project_id,
        tier,
        ua,
        true,
    )
}

fn load_code_assist(access_token: &str, ua: &str) -> (Option<String>, Option<String>) {
    let body = json!({
        "metadata": {
            "ideType": "IDE_UNSPECIFIED",
            "platform": "PLATFORM_UNSPECIFIED",
            "pluginType": "GEMINI"
        }
    });
    for endpoint in LOAD_CODE_ASSIST_ENDPOINTS {
        if let Ok(resp) = ureq::post(endpoint)
            .set("Authorization", &format!("Bearer {}", access_token))
            .set("Content-Type", "application/json")
            .set("User-Agent", ua)
            .timeout(Duration::from_secs(10))
            .send_json(body.clone())
            && let Ok(val) = resp.into_json::<Value>()
            && let Some(obj) = val.as_object()
        {
            let project = obj
                .get("cloudaicompanionProject")
                .and_then(|v| {
                    v.as_str()
                        .or_else(|| v.get("id").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                });
            let tier = obj
                .get("paidTier")
                .or_else(|| obj.get("currentTier"))
                .and_then(Value::as_object)
                .and_then(|t| {
                    read_json_nonempty_str(t, "id")
                        .or_else(|| read_json_nonempty_str(t, "name"))
                })
                .map(|raw| normalize_tier_badge(&raw));
            if project.is_some() || tier.is_some() {
                return (project, tier);
            }
        }
    }
    (None, None)
}

fn normalize_tier_badge(raw: &str) -> String {
    let upper = raw.trim().to_ascii_uppercase();
    if upper.contains("ULTRA") {
        "ULTRA".to_string()
    } else if upper.contains("PRO") {
        "PRO".to_string()
    } else if upper.contains("FREE") {
        "FREE".to_string()
    } else {
        upper.chars().take(12).collect()
    }
}

fn fetch_google_userinfo(access_token: &str) -> Option<(String, Option<String>)> {
    let resp = ureq::get(USERINFO_URL)
        .set("Authorization", &format!("Bearer {}", access_token))
        .timeout(Duration::from_secs(10))
        .call()
        .ok()?;
    let val: Value = resp.into_json().ok()?;
    let obj = val.as_object()?;
    let email = read_json_nonempty_str(obj, "email")?;
    let name = read_json_nonempty_str(obj, "name");
    Some((email, name))
}

fn generate_oauth_state() -> String {
    let mut buf = [0u8; 16];
    if let Ok(mut f) = fs::File::open("/dev/urandom")
        && f.read_exact(&mut buf).is_ok()
    {
        return buf.iter().map(|b| format!("{:02x}", b)).collect();
    }
    format!(
        "{:x}{:x}",
        Utc::now().timestamp_nanos_opt().unwrap_or(0),
        std::process::id()
    )
}

fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                    && let Ok(v) = u8::from_str_radix(hex, 16)
                {
                    out.push(v);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses an HTTP GET callback request line for `/oauth-callback?code=...&state=...`.
/// Returns `Ok(Some(code))` on valid callback, `Ok(None)` for unrelated paths (like `/favicon.ico`),
/// or `Err(reason)` on state mismatch or OAuth error.
pub fn parse_oauth_callback_request(
    request: &str,
    expected_state: &str,
) -> Result<Option<String>, String> {
    let first_line = request.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if method != "GET" {
        return Ok(None);
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/oauth-callback" {
        return Ok(None);
    }

    let mut code: Option<String> = None;
    let mut state: Option<String> = None;
    let mut error: Option<String> = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let val = url_decode(v);
        match k {
            "code" if !val.is_empty() => code = Some(val),
            "state" if !val.is_empty() => state = Some(val),
            "error" if !val.is_empty() => error = Some(val),
            _ => {}
        }
    }
    if let Some(err) = error {
        return Err(format!("Google OAuth returned error: {}", err));
    }
    if state.as_deref() != Some(expected_state) {
        return Err("OAuth state mismatch (possible stale callback)".to_string());
    }
    code.ok_or_else(|| "OAuth callback missing authorization code".to_string())
        .map(Some)
}

fn write_http_html(stream: &mut std::net::TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

pub fn login_oauth_account(
    paths: &DataPaths,
    cfg: &mut AppConfig,
    custom_label: Option<&str>,
    open_browser: bool,
    timeout_secs: u64,
) -> Result<OAuthLoginResult, String> {
    let Some((client_id, client_secret, _src)) =
        resolve_oauth_client_credentials_with_source(paths, None, None)
    else {
        return Err(
            "No Google OAuth client credentials found (never hardcoded in public source).\n\
             Configure once via one of:\n\
               1) waybar-usage account oauth-config --client-id <ID> --client-secret <SECRET>\n\
               2) AGY_OAUTH_CLIENT_ID=... AGY_OAUTH_CLIENT_SECRET=... waybar-usage account login agy\n\
               3) Or install/login Antigravity CLI so ~/.gemini/antigravity-acp/acp_token.json exists."
                .to_string(),
        );
    };

    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("Failed to bind local OAuth callback port: {}", e))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("Failed to configure OAuth callback socket: {}", e))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("Failed to inspect callback port: {}", e))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{}/oauth-callback", port);
    let state = generate_oauth_state();

    let auth_url = format!(
        "{}?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&state={}",
        AUTH_URL,
        url_encode(&client_id),
        url_encode(&redirect_uri),
        url_encode(OAUTH_SCOPES),
        url_encode(&state),
    );

    println!("Authorize Antigravity account (read-only quota monitoring):");
    println!("  {}", auth_url);
    if open_browser {
        if find_in_path("xdg-open").is_some() {
            let _ = Command::new("xdg-open")
                .arg(&auth_url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            println!("Opened browser automatically. Waiting for OAuth callback...");
        } else {
            println!("Open the URL above in your browser. Waiting for OAuth callback...");
        }
    } else {
        println!("Open the URL above in your browser (e.g. an incognito window). Waiting...");
    }

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(30));
    let auth_code = loop {
        if Instant::now() >= deadline {
            return Err("Timed out waiting for Google OAuth browser callback.".to_string());
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                match parse_oauth_callback_request(&req, &state) {
                    Ok(Some(code)) => {
                        write_http_html(
                            &mut stream,
                            "200 OK",
                            "<!doctype html><html><body style='font-family:sans-serif;padding:32px;background:#1e1e2e;color:#cdd6f4'><h2>waybar-usage 授权成功</h2><p>可以关闭此页面并返回终端。</p></body></html>",
                        );
                        break code;
                    }
                    Ok(None) => {
                        write_http_html(&mut stream, "404 Not Found", "Not Found");
                    }
                    Err(err) => {
                        write_http_html(
                            &mut stream,
                            "400 Bad Request",
                            "<!doctype html><html><body style='font-family:sans-serif;padding:32px;background:#1e1e2e;color:#f38ba8'><h2>waybar-usage 授权失败</h2><p>请返回终端查看错误信息。</p></body></html>",
                        );
                        return Err(err);
                    }
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(80));
            }
            Err(e) => {
                return Err(format!("OAuth callback accept error: {}", e));
            }
        }
    };

    // Exchange authorization code for tokens
    let form = [
        ("client_id", client_id.as_str()),
        ("client_secret", client_secret.as_str()),
        ("code", auth_code.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("grant_type", "authorization_code"),
    ];
    let token_resp = ureq::post(TOKEN_URL)
        .timeout(Duration::from_secs(15))
        .send_form(&form)
        .map_err(|e| format!("Google token exchange failed: {}", e))?;
    let token_val: Value = token_resp
        .into_json()
        .map_err(|e| format!("Parse Google token response failed: {}", e))?;
    let tok_obj = token_val
        .as_object()
        .ok_or_else(|| "Unexpected Google token JSON".to_string())?;
    let access_token = read_json_nonempty_str(tok_obj, "access_token")
        .ok_or_else(|| "Token response missing access_token".to_string())?;
    let refresh_token = read_json_nonempty_str(tok_obj, "refresh_token");
    let expires_in = tok_obj
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let expires_at_ts = Utc::now().timestamp() + expires_in;

    let (email, _name) = fetch_google_userinfo(&access_token)
        .ok_or_else(|| "Failed to fetch Google userinfo email".to_string())?;
    let account_id = sanitize_account_key(&email);
    let email_hint = mask_email_label(&email);
    let label = custom_label
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| email_hint.clone());

    let ua = resolve_agy_user_agent(Some(cfg));
    let (project_id, tier) = load_code_assist(&access_token, &ua);

    let creds = StoredOAuthCreds {
        access_token: access_token.clone(),
        refresh_token,
        expires_at_ts: Some(expires_at_ts),
        project_id: project_id.clone(),
    };
    let storage_backend = store_managed_oauth_creds(paths, &account_id, &creds)?;

    // Upsert non-secret profile metadata into config.json
    cfg.ignored_agy_accounts.retain(|k| k != &account_id);
    if let Some(existing) = cfg
        .accounts
        .iter_mut()
        .find(|a| a.provider == ProviderId::Agy && a.id == account_id)
    {
        existing.label = label.clone();
        existing.source = "oauth".to_string();
        existing.path.clear();
        existing.email_hint = Some(email_hint.clone());
        existing.project_id = project_id.clone();
        existing.tier = tier.clone();
        existing.enabled = true;
    } else {
        cfg.accounts.push(AccountProfileConfig {
            provider: ProviderId::Agy,
            id: account_id.clone(),
            label: label.clone(),
            path: String::new(),
            source: "oauth".to_string(),
            email_hint: Some(email_hint.clone()),
            project_id: project_id.clone(),
            tier: tier.clone(),
            enabled: true,
        });
    }
    cfg.save(paths)
        .map_err(|e| format!("Failed to save config.json: {}", e))?;

    // Immediately probe quota and cache sanitized percentages
    let initial_quota_ok = match fetch_quota_http_once(
        &access_token,
        project_id.as_deref(),
        tier.clone(),
        &ua,
    ) {
        HttpQuotaOutcome::Ok(q) => {
            save_account_snapshot(paths, &account_id, &label, &q);
            true
        }
        _ => false,
    };
    notify_running_bar(paths);

    Ok(OAuthLoginResult {
        account_id,
        label,
        email_hint,
        project_id,
        tier,
        storage_backend,
        initial_quota_ok,
    })
}

pub fn collect_diagnostics(paths: &DataPaths, cfg: &AppConfig) -> AgyDiagnostics {
    let at_accounts = read_antigravity_tools_accounts(paths);
    let oauth_client_source =
        resolve_oauth_client_credentials_with_source(paths, None, None).map(|(_, _, src)| src);
    let managed_oauth_accounts = cfg
        .accounts_for(ProviderId::Agy)
        .into_iter()
        .filter(|a| a.is_oauth())
        .count();
    AgyDiagnostics {
        antigravity_tools_detected: paths.antigravity_tools_dir.join("accounts.json").is_file(),
        antigravity_tools_accounts: at_accounts.len(),
        oauth_client_source,
        keyring_available: keyring_allowed(),
        managed_oauth_accounts,
        user_agent: resolve_agy_user_agent(Some(cfg)),
    }
}

fn extract_agy_groups(val: &Value) -> Option<Vec<&serde_json::Map<String, Value>>> {
    let obj = val.as_object()?;
    for key in ["groups", "quota_groups", "quotaGroups"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            return Some(arr.iter().filter_map(Value::as_object).collect());
        }
    }
    for wrapper in ["response", "summary", "quota"] {
        if let Some(w) = obj.get(wrapper).and_then(Value::as_object) {
            for key in ["groups", "quota_groups", "quotaGroups"] {
                if let Some(arr) = w.get(key).and_then(Value::as_array) {
                    return Some(arr.iter().filter_map(Value::as_object).collect());
                }
            }
        }
    }
    None
}

fn build_agy_quota_from_api(
    groups: &[&serde_json::Map<String, Value>],
    models_val: Option<&Value>,
) -> Option<CachedAgyQuota> {
    build_agy_quota_from_api_at(groups, models_val, Utc::now(), None)
}

fn build_agy_quota_from_api_at(
    groups: &[&serde_json::Map<String, Value>],
    models_val: Option<&Value>,
    fetched_at: DateTime<Utc>,
    tier: Option<String>,
) -> Option<CachedAgyQuota> {
    let mut map: HashMap<String, CachedAgyPool> = HashMap::new();
    for g in groups {
        let name = g
            .get("displayName")
            .or_else(|| g.get("display_name"))
            .or_else(|| g.get("name"))
            .and_then(Value::as_str)?;
        let Some(id) = classify_group_id(name) else {
            continue;
        };
        let Some(buckets) = g.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        let entry = map.entry(id.clone()).or_insert_with(|| CachedAgyPool {
            id: id.clone(),
            session_used_pct: if id == "argon" { None } else { Some(0.0) },
            session_resets_at: None,
            weekly_used_pct: Some(0.0),
            weekly_resets_at: None,
        });

        for b in buckets.iter().filter_map(Value::as_object) {
            if b.get("disabled").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let reset_ts = extract_reset_ts(b);
            // Protobuf3 JSON omits remainingFraction when 0.0 (100% depleted), leaving only resetTime.
            let frac = match extract_remaining_fraction(b) {
                Some(v) => v,
                None if reset_ts.is_some() => 0.0,
                None => continue,
            };
            let used = ((1.0 - frac.clamp(0.0, 1.0)) * 1000.0).round() / 10.0;
            let label = [
                b.get("bucketId"),
                b.get("bucket_id"),
                b.get("id"),
                b.get("displayName"),
                b.get("display_name"),
                b.get("name"),
                b.get("window"),
            ]
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();

            if label.contains("week") || label.contains("7d") || label.contains("seven") {
                entry.weekly_used_pct = Some(used);
                entry.weekly_resets_at = reset_ts;
            } else if label.contains("session") || label.contains('5') || label.contains("hour") {
                entry.session_used_pct = Some(used);
                entry.session_resets_at = reset_ts;
            }
        }
    }

    if !map.contains_key("gemini")
        && let Some(gemini_pool) = extract_gemini_from_models(models_val)
    {
        map.insert("gemini".to_string(), gemini_pool);
    }

    let mut pools = Vec::new();
    for id in ["gemini", "claude-gpt", "argon"] {
        if let Some(p) = map.remove(id) {
            pools.push(p);
        }
    }
    if pools.is_empty() {
        return None;
    }
    Some(CachedAgyQuota {
        fetched_at: fetched_at.to_rfc3339(),
        pools,
        tier,
        status_note: None,
    })
}

fn extract_gemini_from_models(models_val: Option<&Value>) -> Option<CachedAgyPool> {
    let models = models_val?.as_object()?.get("models")?.as_object()?;
    let mut lowest: Option<(f64, i64)> = None;
    for (model_id, mval) in models {
        if !model_id.starts_with("gemini-") {
            continue;
        }
        let Some(info) = mval
            .as_object()
            .and_then(|o| o.get("quotaInfo"))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let Some(reset_ts) = extract_reset_ts(info) else {
            continue;
        };
        // Protobuf3 omits remainingFraction when 0.0 (100% depleted), leaving only resetTime.
        let frac = extract_remaining_fraction(info).unwrap_or(0.0);
        if lowest.is_none_or(|(prev_f, _)| frac < prev_f) {
            lowest = Some((frac, reset_ts));
        }
    }
    let (frac, reset_ts) = lowest?;
    let used = ((1.0 - frac.clamp(0.0, 1.0)) * 1000.0).round() / 10.0;
    let now_ts = Utc::now().timestamp();
    let is_session = (reset_ts - now_ts) <= 5 * 3600 + 300;
    Some(CachedAgyPool {
        id: "gemini".to_string(),
        session_used_pct: is_session.then_some(used),
        session_resets_at: is_session.then_some(reset_ts),
        weekly_used_pct: (!is_session).then_some(used),
        weekly_resets_at: (!is_session).then_some(reset_ts),
    })
}

fn extract_remaining_fraction(b: &serde_json::Map<String, Value>) -> Option<f64> {
    for k in ["remainingFraction", "remaining_fraction"] {
        if let Some(v) = b.get(k).and_then(Value::as_f64) {
            return Some(v);
        }
    }
    let rem = b.get("remaining")?.as_object()?;
    for k in ["remainingFraction", "remaining_fraction", "value"] {
        if let Some(v) = rem.get(k).and_then(Value::as_f64) {
            return Some(v);
        }
    }
    None
}

fn extract_reset_ts(b: &serde_json::Map<String, Value>) -> Option<i64> {
    for k in ["resetTime", "reset_time", "resetAt", "reset_at"] {
        if let Some(s) = b.get(k).and_then(Value::as_str)
            && let Some(dt) = parse_rfc3339(s)
        {
            let ts = dt.timestamp();
            // Treat Unix epoch (1970-01-01T00:00:00Z) returned for untouched 100% buckets as None.
            if ts > 0 {
                return Some(ts);
            }
        }
    }
    None
}

fn classify_group_id(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if lower.contains("argon") {
        Some("argon".to_string())
    } else if lower.contains("gemini") {
        Some("gemini".to_string())
    } else if lower.contains("claude") || lower.contains("gpt") {
        Some("claude-gpt".to_string())
    } else {
        None
    }
}

fn parse_rfc3339(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

// ── Antigravity local SQLite + Protobuf generation usage loader ──

pub fn collect_agy_db_files(paths: &DataPaths) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in collect_agy_conversation_dirs(paths, None) {
        collect_db_files_in_conv_dir(&dir, &mut seen, &mut out);
    }
    out
}

pub fn collect_agy_db_files_for_config(paths: &DataPaths, cfg: &AppConfig) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in collect_agy_conversation_dirs(paths, Some(cfg)) {
        collect_db_files_in_conv_dir(&dir, &mut seen, &mut out);
    }
    out
}

/// Returns all existing Antigravity/Gemini `conversations` directories across:
/// - `~/.gemini/{antigravity-cli,antigravity,antigravity-acp,antigravity-ide}/conversations`
/// - `~/.t3/userdata/providers/antigravity/*/{antigravity-acp,antigravity-cli,antigravity}/conversations`
/// - Any additional user-configured Antigravity profile directories
pub fn collect_agy_conversation_dirs(paths: &DataPaths, cfg: Option<&AppConfig>) -> Vec<PathBuf> {
    let mut roots = vec![paths.gemini_dir.clone()];
    if let Some(cfg) = cfg {
        for prof in cfg.accounts_for(ProviderId::Agy) {
            if prof.is_oauth() || prof.path.is_empty() {
                continue;
            }
            let p = paths.expand_path(&prof.path);
            if p.is_dir() {
                let gdir = resolve_gemini_subdir(&p);
                if !roots.contains(&gdir) {
                    roots.push(gdir);
                }
            }
        }
    }

    // Also discover T3 Code managed Antigravity instances under ~/.t3/userdata/providers/antigravity/*
    let t3_agy_root = paths
        .home_dir
        .join(".t3")
        .join("userdata")
        .join("providers")
        .join("antigravity");
    if let Ok(rd) = fs::read_dir(&t3_agy_root) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() && !roots.contains(&p) {
                roots.push(p);
            }
        }
    }

    let mut conv_dirs = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        for sub in [
            "antigravity-cli",
            "antigravity",
            "antigravity-acp",
            "antigravity-ide",
        ] {
            let candidate = root.join(sub).join("conversations");
            if candidate.is_dir() && seen.insert(candidate.clone()) {
                conv_dirs.push(candidate);
            }
        }
        let direct = root.join("conversations");
        if direct.is_dir() && seen.insert(direct.clone()) {
            conv_dirs.push(direct);
        }
    }
    conv_dirs
}

fn collect_db_files_in_conv_dir(dir: &Path, seen: &mut HashSet<PathBuf>, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) == Some("db") && seen.insert(p.clone()) {
            out.push(p);
        }
    }
}

pub fn parse_agy_db_file(path: &Path) -> Vec<UsageEntry> {
    let uri = format!("file:{}?mode=ro", path.display());
    let Ok(conn) = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };

    let session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("agy")
        .to_string();
    let session_ts = read_session_timestamp(&conn, path);
    let project = read_session_project(&conn);

    let mut by_resp_id: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut by_gen_idx: HashMap<i64, DateTime<Utc>> = HashMap::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT metadata FROM steps WHERE step_type = 15 AND metadata IS NOT NULL")
        && let Ok(rows) = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))
    {
        for blob in rows.flatten() {
            let Some(ts) = proto_timestamp(proto_message_field(&blob, 1)) else {
                continue;
            };
            if let Some(resp_meta) = proto_message_field(&blob, 9)
                && let Some(resp_id) = proto_string_field(resp_meta, 11)
                && !resp_id.trim().is_empty()
            {
                by_resp_id.insert(resp_id.trim().to_string(), ts);
            }
            if let Some(gen_meta) = proto_message_field(&blob, 20)
                && let Some(gidx) = proto_varint_field(gen_meta, 3)
            {
                by_gen_idx.insert(gidx as i64, ts);
            }
        }
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Ok(mut stmt) = conn.prepare("SELECT idx, data FROM gen_metadata ORDER BY idx") else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))
    else {
        return out;
    };

    for (gen_idx, blob) in rows.flatten() {
        let Some(chat_model) = proto_message_field(&blob, 1) else {
            continue;
        };
        let Some(usage) = proto_message_field(chat_model, 4) else {
            continue;
        };
        let input_tokens = proto_varint_field(usage, 2).unwrap_or(0);
        let cache_read_tokens = proto_varint_field(usage, 5).unwrap_or(0);
        let thinking_tokens = proto_varint_field(usage, 9).unwrap_or(0);
        let output_tokens = proto_varint_field(usage, 10).unwrap_or_else(|| {
            proto_varint_field(usage, 3)
                .unwrap_or(0)
                .saturating_sub(thinking_tokens)
        });
        if input_tokens + cache_read_tokens + output_tokens + thinking_tokens == 0 {
            continue;
        }
        let Some(dedup) = proto_string_field(usage, 11).filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        if !seen.insert(dedup.clone()) {
            continue;
        }
        let timestamp = proto_message_field(chat_model, 9)
            .and_then(|m| proto_timestamp(proto_message_field(m, 4)))
            .or_else(|| by_resp_id.get(dedup.trim()).copied())
            .or_else(|| by_gen_idx.get(&gen_idx).copied())
            .unwrap_or(session_ts);
        let model = proto_string_field(chat_model, 19).unwrap_or_else(|| "gemini-pro".to_string());

        out.push(UsageEntry {
            timestamp,
            provider: ProviderId::Agy,
            session_id: session_id.clone(),
            dedup_key: format!("agy:{}", dedup),
            model,
            input_tokens,
            output_tokens,
            cache_creation_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_read_tokens,
            thinking_tokens,
            cost_usd: None,
            project: project.clone(),
        });
    }
    out
}

fn read_session_timestamp(conn: &Connection, path: &Path) -> DateTime<Utc> {
    if let Ok(blob) =
        conn.query_row("SELECT data FROM trajectory_metadata_blob LIMIT 1", [], |r| {
            r.get::<_, Vec<u8>>(0)
        })
        && let Some(ts) = proto_timestamp(proto_message_field(&blob, 2))
    {
        return ts;
    }
    fs::metadata(path)
        .and_then(|m| m.modified())
        .map(DateTime::<Utc>::from)
        .unwrap_or_else(|_| Utc.timestamp_opt(0, 0).unwrap())
}

fn read_session_project(conn: &Connection) -> String {
    let Ok(payload) = conn.query_row(
        "SELECT step_payload FROM steps WHERE step_payload LIKE '%\"Cwd\":\"%' ORDER BY idx LIMIT 1",
        [],
        |r| r.get::<_, Vec<u8>>(0),
    ) else {
        return "unknown".to_string();
    };
    let text = String::from_utf8_lossy(&payload);
    let marker = "\"Cwd\":\"";
    let Some(start) = text.find(marker).map(|i| i + marker.len()) else {
        return "unknown".to_string();
    };
    let mut raw = String::new();
    let mut escaped = false;
    for ch in text[start..].chars() {
        if escaped {
            raw.push(ch);
            escaped = false;
        } else if ch == '\\' {
            raw.push(ch);
            escaped = true;
        } else if ch == '"' {
            break;
        } else {
            raw.push(ch);
        }
    }
    let unescaped = serde_json::from_str::<String>(&format!("\"{}\"", raw)).unwrap_or(raw);
    if unescaped.is_empty() {
        "unknown".to_string()
    } else {
        resolve_project_name(&unescaped)
    }
}

fn proto_timestamp(blob: Option<&[u8]>) -> Option<DateTime<Utc>> {
    let b = blob?;
    let secs = proto_varint_field(b, 1)? as i64;
    let nanos = proto_varint_field(b, 2).unwrap_or(0) as u32;
    if nanos > 999_999_999 {
        return None;
    }
    Utc.timestamp_opt(secs, nanos).single()
}

fn proto_message_field(blob: &[u8], target: u64) -> Option<&[u8]> {
    let mut pos = 0;
    while pos < blob.len() {
        let (tag, next) = read_varint(blob, pos)?;
        pos = next;
        let field = tag >> 3;
        let wire = tag & 7;
        if field == 0 {
            return None;
        }
        match wire {
            0 => {
                let (_, n) = read_varint(blob, pos)?;
                pos = n;
            }
            1 => {
                pos = pos.checked_add(8)?;
                if pos > blob.len() {
                    return None;
                }
            }
            2 => {
                let (len, n) = read_varint(blob, pos)?;
                pos = n;
                let end = pos.checked_add(len as usize)?;
                if end > blob.len() {
                    return None;
                }
                if field == target {
                    return Some(&blob[pos..end]);
                }
                pos = end;
            }
            5 => {
                pos = pos.checked_add(4)?;
                if pos > blob.len() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    None
}

fn proto_varint_field(blob: &[u8], target: u64) -> Option<u64> {
    let mut pos = 0;
    while pos < blob.len() {
        let (tag, next) = read_varint(blob, pos)?;
        pos = next;
        let field = tag >> 3;
        let wire = tag & 7;
        if field == 0 {
            return None;
        }
        match wire {
            0 => {
                let (val, n) = read_varint(blob, pos)?;
                pos = n;
                if field == target {
                    return Some(val);
                }
            }
            1 => {
                pos = pos.checked_add(8)?;
                if pos > blob.len() {
                    return None;
                }
            }
            2 => {
                let (len, n) = read_varint(blob, pos)?;
                pos = n.checked_add(len as usize)?;
                if pos > blob.len() {
                    return None;
                }
            }
            5 => {
                pos = pos.checked_add(4)?;
                if pos > blob.len() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    None
}

fn proto_string_field(blob: &[u8], target: u64) -> Option<String> {
    let bytes = proto_message_field(blob, target)?;
    std::str::from_utf8(bytes).ok().map(String::from)
}

fn read_varint(blob: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut val = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *blob.get(pos)?;
        pos += 1;
        val |= ((byte & 0x7F) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some((val, pos));
        }
    }
    None
}
