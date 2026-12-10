use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{
    AppConfig, DataPaths, atomic_write, mask_email_label, sanitize_account_key,
};
use crate::loaders::project::resolve_project_name;
use crate::models::{ProviderId, ProviderQuotaRaw, RawQuotaSlot, UsageEntry};

const RECENT_JSONL_LIMIT: usize = 30;
const WHAM_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CACHE_FRESH_SECS: i64 = 5 * 60;
const PROBE_COOLDOWN_SECS: u64 = 300;
const PASSIVE_RETENTION_SECS: i64 = 14 * 86_400;

static WHAM_PROBE_COOLDOWN: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
static JSONL_QUOTA_CACHE: OnceLock<Mutex<HashMap<PathBuf, QuotaLogCache>>> = OnceLock::new();

type FileSignature = (u64, u32, u64);
type QuotaLogCache = HashMap<PathBuf, (FileSignature, Option<JsonlQuotaSample>)>;

struct JsonlQuotaSample {
    limits: serde_json::Map<String, Value>,
    updated_at: DateTime<Utc>,
    session_id: String,
    model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedCodexAccountSnapshot {
    pub account_id: String,
    pub label: String,
    pub session: Option<RawQuotaSlot>,
    pub weekly: Option<RawQuotaSlot>,
    pub model: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
    pub badge: Option<String>,
    pub data_source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActiveCodexMarker {
    account_id: String,
    switched_at: i64,
}

#[derive(Debug, Clone)]
pub struct CodexAuthIdentity {
    pub account_id: String,
    pub label: String,
    pub email: Option<String>,
    pub plan_type: Option<String>,
}

struct CodexAuthProbeCreds {
    account_id: String,
    access_token: String,
}

pub fn is_installed(paths: &DataPaths) -> bool {
    paths.codex_dir.is_dir() || which_in_path("codex")
}

fn which_in_path(bin: &str) -> bool {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.join(bin).is_file() {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct ThreadMeta {
    pub model: String,
    pub cwd: String,
}

fn open_readonly_sqlite(path: &Path) -> Option<Connection> {
    if !path.is_file() {
        return None;
    }
    let uri = format!("file:{}?mode=ro", path.display());
    Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()
}

pub fn load_thread_metadata(paths: &DataPaths) -> HashMap<String, ThreadMeta> {
    load_thread_metadata_in_dir(&paths.codex_dir)
}

pub fn load_thread_metadata_for_config(
    paths: &DataPaths,
    cfg: &AppConfig,
) -> HashMap<String, ThreadMeta> {
    let mut merged = load_thread_metadata_in_dir(&paths.codex_dir);
    for prof in cfg.accounts_for(ProviderId::Codex) {
        let dir = paths.expand_path(&prof.path);
        if dir.is_dir() && dir != paths.codex_dir {
            for (k, v) in load_thread_metadata_in_dir(&dir) {
                merged.entry(k).or_insert(v);
            }
        }
    }
    merged
}

pub fn load_thread_metadata_in_dir(codex_dir: &Path) -> HashMap<String, ThreadMeta> {
    let state_db = codex_dir.join("state_5.sqlite");
    let Some(conn) = open_readonly_sqlite(&state_db) else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    let Ok(mut stmt) = conn.prepare("SELECT id, model, cwd FROM threads") else {
        return map;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    }) else {
        return map;
    };
    for row in rows.flatten() {
        if let Some(id) = row.0.filter(|s| !s.is_empty()) {
            map.insert(
                id,
                ThreadMeta {
                    model: row
                        .1
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "unknown".into()),
                    cwd: row.2.unwrap_or_default(),
                },
            );
        }
    }
    map
}

/// Reads non-secret account identity from a Codex `auth.json` file (account_id + JWT email/plan).
/// Raw tokens are NEVER persisted or returned by this function.
pub fn read_codex_auth_identity(auth_path: &Path) -> Option<CodexAuthIdentity> {
    let raw = fs::read_to_string(auth_path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let tokens = val
        .get("tokens")
        .and_then(Value::as_object)
        .or_else(|| val.as_object())?;
    let account_id = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    let jwt_claims = tokens
        .get("id_token")
        .and_then(Value::as_str)
        .and_then(decode_jwt_payload);

    let email = jwt_claims
        .as_ref()
        .and_then(|c| c.get("email").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let plan_type = jwt_claims
        .as_ref()
        .and_then(|c| {
            c.get("https://api.openai.com/auth")
                .and_then(Value::as_object)
                .and_then(|a| a.get("chatgpt_plan_type"))
                .or_else(|| c.get("chatgpt_plan_type"))
                .or_else(|| c.get("plan_type"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let label = if let Some(ref em) = email {
        mask_email_label(em)
    } else {
        let short: String = account_id.chars().take(8).collect();
        format!("codex-{}", short)
    };

    Some(CodexAuthIdentity {
        account_id,
        label,
        email,
        plan_type,
    })
}

fn read_codex_probe_creds(auth_path: &Path) -> Option<CodexAuthProbeCreds> {
    let raw = fs::read_to_string(auth_path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let tokens = val
        .get("tokens")
        .and_then(Value::as_object)
        .or_else(|| val.as_object())?;
    let account_id = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let access_token = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    Some(CodexAuthProbeCreds {
        account_id,
        access_token,
    })
}

pub fn decode_jwt_payload(jwt: &str) -> Option<Value> {
    let mut parts = jwt.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn account_snapshot_path(paths: &DataPaths, account_key: &str) -> PathBuf {
    paths
        .accounts_cache_dir(ProviderId::Codex)
        .join(format!("{}.json", sanitize_account_key(account_key)))
}

fn active_marker_path(paths: &DataPaths) -> PathBuf {
    paths
        .accounts_cache_dir(ProviderId::Codex)
        .join("_active_marker.json")
}

fn read_active_marker(paths: &DataPaths) -> Option<ActiveCodexMarker> {
    let raw = fs::read_to_string(active_marker_path(paths)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_active_marker(paths: &DataPaths, account_id: &str, switched_at: i64) {
    let marker = ActiveCodexMarker {
        account_id: account_id.to_string(),
        switched_at,
    };
    if let Ok(bytes) = serde_json::to_vec(&marker) {
        let _ = atomic_write(&active_marker_path(paths), &bytes);
    }
}

fn read_account_snapshot(path: &Path) -> Option<CachedCodexAccountSnapshot> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_account_snapshot(paths: &DataPaths, snap: &CachedCodexAccountSnapshot) {
    let key = sanitize_account_key(&snap.account_id);
    if let Ok(bytes) = serde_json::to_vec_pretty(snap) {
        let _ = atomic_write(&account_snapshot_path(paths, &key), &bytes);
    }
}

fn refresh_slot_for_now(slot: Option<RawQuotaSlot>, now_ts: i64) -> Option<RawQuotaSlot> {
    let mut s = slot?;
    if let Some(r) = s.resets_at
        && r <= now_ts
    {
        s.used_percent = Some(0.0);
        s.reset_done = true;
    }
    Some(s)
}

fn snapshot_to_raw(
    snap: CachedCodexAccountSnapshot,
    is_active: bool,
    now_ts: i64,
) -> ProviderQuotaRaw {
    let session = refresh_slot_for_now(snap.session, now_ts);
    let weekly = refresh_slot_for_now(snap.weekly, now_ts);
    let available = session.is_some() || weekly.is_some();
    ProviderQuotaRaw {
        available,
        reason: (!available).then(|| "no_data".to_string()),
        session,
        weekly,
        model: snap.model,
        updated_at: snap.updated_at,
        data_source: snap.data_source,
        account_id: Some(snap.account_id),
        account_label: Some(snap.label),
        is_active,
        badge: snap.badge,
        ..Default::default()
    }
}

#[derive(Debug, Clone)]
struct ParsedCodexLimits {
    session: Option<RawQuotaSlot>,
    weekly: Option<RawQuotaSlot>,
    model: Option<String>,
    updated_at: DateTime<Utc>,
    credits_badge: Option<String>,
}

pub fn load_quota(paths: &DataPaths, now: DateTime<Utc>) -> ProviderQuotaRaw {
    load_quotas(paths, &AppConfig::default(), now, false)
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

pub fn load_quotas(
    paths: &DataPaths,
    cfg: &AppConfig,
    now: DateTime<Utc>,
    allow_network_probe: bool,
) -> Vec<ProviderQuotaRaw> {
    let now_ts = now.timestamp();
    let configured = cfg.accounts_for(ProviderId::Codex);
    let default_profile = configured
        .iter()
        .copied()
        .find(|p| paths.expand_path(&p.path) == paths.codex_dir);

    let default_auth_path = paths.codex_dir.join("auth.json");
    let default_ident = read_codex_auth_identity(&default_auth_path);

    let (active_id, active_label) = match (&default_ident, default_profile) {
        (Some(id), Some(prof)) => (sanitize_account_key(&id.account_id), prof.label.clone()),
        (Some(id), None) => (sanitize_account_key(&id.account_id), id.label.clone()),
        (None, Some(prof)) => (sanitize_account_key(&prof.id), prof.label.clone()),
        (None, None) => ("default".to_string(), "Default".to_string()),
    };

    // Detect external `cc-switch` account switch so old logs from account A are never attributed to B
    let mut min_valid_log_ts: Option<i64> = None;
    if default_ident.is_some() {
        let prev_marker = read_active_marker(paths);
        match prev_marker {
            Some(m) if m.account_id == active_id => {
                min_valid_log_ts = Some(m.switched_at);
            }
            Some(_) => {
                let auth_mtime = fs::metadata(&default_auth_path)
                    .and_then(|m| m.modified())
                    .map(|t| DateTime::<Utc>::from(t).timestamp())
                    .unwrap_or(now_ts);
                // Guard against pre-switch logs while tolerating small clock skew
                let switched_at = auth_mtime.min(now_ts);
                write_active_marker(paths, &active_id, switched_at);
                min_valid_log_ts = Some(switched_at);
            }
            None => {
                // First observation: do not filter existing local logs; record switched_at = 0
                write_active_marker(paths, &active_id, 0);
            }
        }
    }

    let mut results: Vec<ProviderQuotaRaw> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    seen_ids.insert(active_id.clone());
    if let Some(prof) = default_profile {
        seen_ids.insert(sanitize_account_key(&prof.id));
    }

    // 1. Load active default `~/.codex` account
    let local_active = load_local_dir_limits(&paths.codex_dir, now_ts).filter(|l| {
        min_valid_log_ts.is_none_or(|min_ts| min_ts == 0 || l.updated_at.timestamp() >= min_ts - 2)
    });
    let cached_active = read_account_snapshot(&account_snapshot_path(paths, &active_id));

    let active_snap = select_freshest_snapshot(
        &active_id,
        &active_label,
        local_active,
        cached_active,
        default_ident.as_ref().and_then(|i| i.plan_type.clone()),
    );

    if let Some(ref snap) = active_snap
        && (default_ident.is_some() || default_profile.is_some())
    {
        save_account_snapshot(paths, snap);
    }

    let active_is_fresh = active_snap
        .as_ref()
        .and_then(|s| s.updated_at)
        .is_some_and(|dt| (now - dt).num_seconds() <= CACHE_FRESH_SECS);
    if allow_network_probe && !active_is_fresh && default_auth_path.is_file() {
        spawn_wham_background_probe(
            paths.clone(),
            active_id.clone(),
            active_label.clone(),
            default_auth_path.clone(),
        );
    }

    let active_raw = match active_snap {
        Some(snap) => snapshot_to_raw(snap, true, now_ts),
        None => ProviderQuotaRaw {
            available: false,
            reason: Some("no_data".to_string()),
            data_source: "none".to_string(),
            account_id: Some(active_id.clone()),
            account_label: Some(active_label.clone()),
            is_active: true,
            ..Default::default()
        },
    };
    results.push(active_raw);

    // 2. Load additional configured Codex profiles (CODEX_HOME directories or auth.json files)
    for prof in configured {
        let expanded = paths.expand_path(&prof.path);
        if expanded == paths.codex_dir {
            continue;
        }
        let auth_file = if expanded.is_dir() {
            expanded.join("auth.json")
        } else {
            expanded.clone()
        };
        let ident = read_codex_auth_identity(&auth_file);
        let key = sanitize_account_key(&prof.id);
        if !seen_ids.insert(key.clone()) {
            continue;
        }
        if let Some(ref id) = ident {
            seen_ids.insert(sanitize_account_key(&id.account_id));
        }

        let local_limits = if expanded.is_dir() {
            load_local_dir_limits(&expanded, now_ts)
        } else {
            None
        };
        let cached = read_account_snapshot(&account_snapshot_path(paths, &key));
        let snap = select_freshest_snapshot(
            &key,
            &prof.label,
            local_limits,
            cached,
            ident.as_ref().and_then(|i| i.plan_type.clone()),
        );
        if let Some(ref s) = snap {
            save_account_snapshot(paths, s);
        }

        let is_fresh = snap
            .as_ref()
            .and_then(|s| s.updated_at)
            .is_some_and(|dt| (now - dt).num_seconds() <= CACHE_FRESH_SECS);
        if allow_network_probe && !is_fresh && auth_file.is_file() {
            spawn_wham_background_probe(paths.clone(), key.clone(), prof.label.clone(), auth_file);
        }

        let raw = match snap {
            Some(s) => snapshot_to_raw(s, false, now_ts),
            None => ProviderQuotaRaw {
                available: false,
                reason: Some("no_data".to_string()),
                data_source: "none".to_string(),
                account_id: Some(key),
                account_label: Some(prof.label.clone()),
                is_active: false,
                ..Default::default()
            },
        };
        results.push(raw);
    }

    // 3. Load passively remembered Codex accounts from previous `cc-switch` switches
    let accounts_dir = paths.accounts_cache_dir(ProviderId::Codex);
    if let Ok(rd) = fs::read_dir(&accounts_dir) {
        let mut passive: Vec<CachedCodexAccountSnapshot> = Vec::new();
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
            if seen_ids.contains(&key) {
                continue;
            }
            let recent = snap
                .updated_at
                .is_some_and(|dt| now_ts - dt.timestamp() <= PASSIVE_RETENTION_SECS);
            let has_unexpired = snap
                .session
                .as_ref()
                .and_then(|s| s.resets_at)
                .is_some_and(|r| r > now_ts)
                || snap
                    .weekly
                    .as_ref()
                    .and_then(|w| w.resets_at)
                    .is_some_and(|r| r > now_ts);
            if recent || has_unexpired {
                seen_ids.insert(key);
                passive.push(snap);
            }
        }
        passive.sort_by(|a, b| a.label.cmp(&b.label));
        for snap in passive {
            results.push(snapshot_to_raw(snap, false, now_ts));
        }
    }

    results
}

fn select_freshest_snapshot(
    account_id: &str,
    label: &str,
    local: Option<ParsedCodexLimits>,
    cached: Option<CachedCodexAccountSnapshot>,
    plan_fallback: Option<String>,
) -> Option<CachedCodexAccountSnapshot> {
    let local_snap = local.map(|found| CachedCodexAccountSnapshot {
        account_id: account_id.to_string(),
        label: label.to_string(),
        session: found.session,
        weekly: found.weekly,
        model: found.model,
        updated_at: Some(found.updated_at),
        badge: found.credits_badge.or_else(|| plan_fallback.clone()),
        data_source: "codex-local".to_string(),
    });

    match (local_snap, cached) {
        (None, None) => None,
        (Some(l), None) => Some(l),
        (None, Some(mut c)) => {
            c.label = label.to_string();
            Some(c)
        }
        (Some(l), Some(mut c)) => {
            let l_ts = l.updated_at.map(|d| d.timestamp()).unwrap_or(0);
            let c_ts = c.updated_at.map(|d| d.timestamp()).unwrap_or(0);
            if l_ts >= c_ts {
                Some(l)
            } else {
                c.label = label.to_string();
                Some(c)
            }
        }
    }
}

fn load_local_dir_limits(codex_dir: &Path, now_ts: i64) -> Option<ParsedCodexLimits> {
    if !codex_dir.is_dir() {
        return None;
    }
    let thread_meta = load_thread_metadata_in_dir(codex_dir);
    let sqlite_limits = load_sqlite_rate_limits(&codex_dir.join("logs_2.sqlite"), now_ts);
    let jsonl_limits = load_recent_jsonl_rate_limits_in_dir(codex_dir, &thread_meta, now_ts);

    match (sqlite_limits, jsonl_limits) {
        (None, None) => None,
        (Some(s), None) => Some(s),
        (None, Some(j)) => Some(j),
        (Some(s), Some(j)) => Some(merge_codex_limits(s, j, now_ts)),
    }
}

fn spawn_wham_background_probe(
    paths: DataPaths,
    account_key: String,
    label: String,
    auth_path: PathBuf,
) {
    let lock = WHAM_PROBE_COOLDOWN.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = lock.lock() {
        if let Some(last) = guard.get(&account_key)
            && last.elapsed() < Duration::from_secs(PROBE_COOLDOWN_SECS)
        {
            return;
        }
        guard.insert(account_key.clone(), Instant::now());
    }
    std::thread::spawn(move || {
        if let Some(snap) = probe_wham_usage(&account_key, &label, &auth_path) {
            save_account_snapshot(&paths, &snap);
            crate::config::notify_running_bar(&paths);
        }
    });
}

fn probe_wham_usage(
    account_key: &str,
    label: &str,
    auth_path: &Path,
) -> Option<CachedCodexAccountSnapshot> {
    let creds = read_codex_probe_creds(auth_path)?;
    let resp = ureq::get(WHAM_USAGE_URL)
        .set("Authorization", &format!("Bearer {}", creds.access_token))
        .set("ChatGPT-Account-Id", &creds.account_id)
        .set("User-Agent", "waybar-usage/0.2")
        .timeout(Duration::from_secs(10))
        .call()
        .ok()?;
    let val: Value = resp.into_json().ok()?;
    let now = Utc::now();
    parse_wham_usage_response(&val, account_key, label, now)
}

pub fn parse_wham_usage_response(
    val: &Value,
    account_key: &str,
    label: &str,
    now: DateTime<Utc>,
) -> Option<CachedCodexAccountSnapshot> {
    let obj = val.as_object()?;
    let rl = obj
        .get("rate_limit")
        .or_else(|| obj.get("rate_limits"))
        .and_then(Value::as_object)?;

    let parse_win = |side: Option<&Value>| -> (Option<f64>, Option<i64>, Option<f64>) {
        let Some(s) = side.and_then(Value::as_object) else {
            return (None, None, None);
        };
        let pct = s.get("used_percent").and_then(as_f64_str);
        let reset = s
            .get("reset_at")
            .or_else(|| s.get("resets_at"))
            .and_then(as_f64_str)
            .map(|v| v as i64)
            .or_else(|| {
                s.get("reset_after_seconds")
                    .and_then(as_f64_str)
                    .map(|after| now.timestamp() + after as i64)
            });
        let win = s
            .get("window_minutes")
            .and_then(as_f64_str)
            .or_else(|| {
                s.get("limit_window_seconds")
                    .and_then(as_f64_str)
                    .map(|secs| secs / 60.0)
            });
        (pct, reset, win)
    };

    let pri = parse_win(rl.get("primary_window").or_else(|| rl.get("primary")));
    let sec = parse_win(rl.get("secondary_window").or_else(|| rl.get("secondary")));

    let credits_badge = obj
        .get("credits")
        .and_then(Value::as_object)
        .and_then(|c| {
            if c.get("has_credits").and_then(Value::as_bool) != Some(true) {
                return None;
            }
            if c.get("unlimited").and_then(Value::as_bool) == Some(true) {
                return Some("Credits: ∞".to_string());
            }
            c.get("balance")
                .and_then(Value::as_str)
                .filter(|b| !b.is_empty() && *b != "0")
                .map(|b| format!("Credits: {}", b))
        })
        .or_else(|| {
            obj.get("plan_type")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|p| p.to_string())
        });

    let parsed = assign_codex_slots(pri, sec, now, None, credits_badge, now.timestamp(), true)?;
    Some(CachedCodexAccountSnapshot {
        account_id: sanitize_account_key(account_key),
        label: label.to_string(),
        session: parsed.session,
        weekly: parsed.weekly,
        model: parsed.model,
        updated_at: Some(now),
        badge: parsed.credits_badge,
        data_source: "codex-wham".to_string(),
    })
}

fn merge_codex_limits(
    sqlite: ParsedCodexLimits,
    jsonl: ParsedCodexLimits,
    now_ts: i64,
) -> ParsedCodexLimits {
    let pick_slot = |s_slot: Option<RawQuotaSlot>, j_slot: Option<RawQuotaSlot>| -> Option<RawQuotaSlot> {
        match (&s_slot, &j_slot) {
            (None, _) => j_slot,
            (_, None) => s_slot,
            (Some(s), Some(j)) => {
                // Keep active 100% exhaustion from sqlite unless jsonl moved to a newer window
                if s.used_percent.is_some_and(|p| p >= 100.0)
                    && s.resets_at.is_none_or(|sr| {
                        sr > now_ts && j.resets_at.is_none_or(|jr| jr <= sr + 60)
                    })
                {
                    return s_slot;
                }
                if jsonl.updated_at >= sqlite.updated_at {
                    j_slot
                } else {
                    s_slot
                }
            }
        }
    };

    let newer = if jsonl.updated_at >= sqlite.updated_at {
        &jsonl
    } else {
        &sqlite
    };

    ParsedCodexLimits {
        session: pick_slot(sqlite.session.clone(), jsonl.session.clone()),
        weekly: pick_slot(sqlite.weekly.clone(), jsonl.weekly.clone()),
        model: newer.model.clone(),
        updated_at: sqlite.updated_at.max(jsonl.updated_at),
        credits_badge: newer
            .credits_badge
            .clone()
            .or(sqlite.credits_badge)
            .or(jsonl.credits_badge),
    }
}

fn load_sqlite_rate_limits(logs_db: &Path, now_ts: i64) -> Option<ParsedCodexLimits> {
    let conn = open_readonly_sqlite(logs_db)?;
    let query = "SELECT ts, feedback_log_body FROM logs \
        WHERE target = 'codex_api::endpoint::responses_websocket' \
        AND (feedback_log_body LIKE '%websocket event: {\"type\":\"codex.rate_limits\"%' \
             OR feedback_log_body LIKE '%websocket event: {\"type\":\"error\"%usage_limit_reached%') \
        ORDER BY ts DESC, ts_nanos DESC, id DESC LIMIT 50";
    let mut stmt = conn.prepare(query).ok()?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, Option<f64>>(0)?,
                row.get::<_, Option<String>>(1)?,
            ))
        })
        .ok()?;

    for row in rows.flatten() {
        let (Some(ts), Some(body)) = row else { continue };
        let Some(updated_at) = Utc.timestamp_opt(ts as i64, 0).single() else {
            continue;
        };
        if let Some(parsed) = parse_websocket_rate_limits(&body, updated_at, now_ts) {
            return Some(parsed);
        }
    }
    None
}

fn parse_websocket_rate_limits(
    body: &str,
    updated_at: DateTime<Utc>,
    now_ts: i64,
) -> Option<ParsedCodexLimits> {
    let marker = "websocket event: ";
    let idx = body.find(marker)?;
    let val: Value = serde_json::from_str(&body[idx + marker.len()..]).ok()?;
    let obj = val.as_object()?;
    let ev_type = obj.get("type").and_then(Value::as_str)?;

    if ev_type == "codex.rate_limits" {
        let rl = obj.get("rate_limits")?.as_object()?;
        return build_codex_limits_from_rl_map(rl, updated_at, None, now_ts, false);
    }
    if ev_type == "error" {
        let headers = obj.get("headers")?.as_object()?;
        let p_pct = headers
            .get("X-Codex-Primary-Used-Percent")
            .and_then(as_f64_str);
        let s_pct = headers
            .get("X-Codex-Secondary-Used-Percent")
            .and_then(as_f64_str);
        let p_reset = headers
            .get("X-Codex-Primary-Reset-At")
            .and_then(as_f64_str)
            .or_else(|| {
                headers
                    .get("X-Codex-Primary-Reset-After-Seconds")
                    .and_then(as_f64_str)
                    .map(|after| updated_at.timestamp() as f64 + after)
            });
        let s_reset = headers
            .get("X-Codex-Secondary-Reset-At")
            .and_then(as_f64_str)
            .or_else(|| {
                headers
                    .get("X-Codex-Secondary-Reset-After-Seconds")
                    .and_then(as_f64_str)
                    .map(|after| updated_at.timestamp() as f64 + after)
            });
        return assign_codex_slots(
            (p_pct, p_reset.map(|v| v as i64), None),
            (s_pct, s_reset.map(|v| v as i64), None),
            updated_at,
            None,
            None,
            now_ts,
            false,
        );
    }
    None
}

fn load_recent_jsonl_rate_limits_in_dir(
    codex_dir: &Path,
    thread_meta: &HashMap<String, ThreadMeta>,
    now_ts: i64,
) -> Option<ParsedCodexLimits> {
    let mut files: Vec<_> = collect_codex_jsonl_files_in_dir(codex_dir)
        .into_iter()
        .filter_map(|path| Some((super::file_stat_sig(&path)?, path)))
        .collect();
    files.sort_by_key(|&((secs, nanos, _), _)| std::cmp::Reverse((secs, nanos)));
    files.truncate(RECENT_JSONL_LIMIT);

    let mut caches = JSONL_QUOTA_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let cache = caches.entry(codex_dir.to_path_buf()).or_default();
    let mut previous = std::mem::take(cache);

    let mut best: Option<ParsedCodexLimits> = None;
    for (signature, path) in files {
        let sample = if let Some((cached_sig, sample)) = previous.remove(&path)
            && cached_sig == signature
        {
            sample
        } else {
            let Ok(sample) = read_jsonl_quota_sample(&path) else {
                continue;
            };
            sample
        };
        // Cache only the raw sample: model metadata and quota expiry can change
        // independently of the JSONL file.
        if let Some(sample) = &sample {
            let model = thread_meta
                .get(&sample.session_id)
                .map_or(&sample.model, |m| &m.model);
            if let Some(candidate) = build_codex_limits_from_rl_map(
                &sample.limits,
                sample.updated_at,
                Some(model.clone()),
                now_ts,
                true,
            ) && best
                .as_ref()
                .is_none_or(|prev| candidate.updated_at > prev.updated_at)
            {
                best = Some(candidate);
            }
        }
        cache.insert(path, (signature, sample));
    }
    best
}

fn read_jsonl_quota_sample(path: &Path) -> std::io::Result<Option<JsonlQuotaSample>> {
    let file = fs::File::open(path)?;
    let reader = BufReader::new(file);
    let mut session_id = String::new();
    let mut model = String::from("unknown");
    let mut last_general: Option<(serde_json::Map<String, Value>, DateTime<Utc>)> = None;
    let mut last_any: Option<(serde_json::Map<String, Value>, DateTime<Utc>)> = None;

    for line_res in reader.lines() {
        let Ok(line) = line_res else { break };
        if line.len() > 4 * 1024 * 1024 {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(obj) = val.as_object() else { continue };
        match obj.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                if let Some(p) = obj.get("payload").and_then(Value::as_object) {
                    if let Some(id) = p.get("id").and_then(Value::as_str) {
                        session_id = id.to_string();
                    }
                    if let Some(m) = p
                        .get("model")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        model = m.to_string();
                    }
                }
            }
            Some("turn_context") => {
                if let Some(m) = obj
                    .get("payload")
                    .and_then(Value::as_object)
                    .and_then(|p| p.get("model"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    model = m.to_string();
                }
            }
            Some("event_msg") => {
                let Some(payload) = obj.get("payload").and_then(Value::as_object) else {
                    continue;
                };
                if payload.get("type").and_then(Value::as_str) != Some("token_count") {
                    continue;
                }
                let Some(rl) = payload.get("rate_limits").and_then(Value::as_object) else {
                    continue;
                };
                if rl.is_empty() {
                    continue;
                }
                let Some(ts_str) = obj.get("timestamp").and_then(Value::as_str) else {
                    continue;
                };
                let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) else {
                    continue;
                };
                let dt = ts.with_timezone(&Utc);
                last_any = Some((rl.clone(), dt));
                if rl.get("limit_id").and_then(Value::as_str) == Some("codex") {
                    last_general = Some((rl.clone(), dt));
                }
            }
            _ => {}
        }
    }

    Ok(last_general
        .or(last_any)
        .map(|(limits, updated_at)| JsonlQuotaSample {
            limits,
            updated_at,
            session_id,
            model,
        }))
}

fn build_codex_limits_from_rl_map(
    rl: &serde_json::Map<String, Value>,
    updated_at: DateTime<Utc>,
    model: Option<String>,
    now_ts: i64,
    zero_expired: bool,
) -> Option<ParsedCodexLimits> {
    let primary = rl.get("primary").and_then(Value::as_object);
    let secondary = rl.get("secondary").and_then(Value::as_object);

    let parse_side = |side: Option<&serde_json::Map<String, Value>>| {
        let Some(s) = side else {
            return (None, None, None);
        };
        let pct = s.get("used_percent").and_then(as_f64_str);
        let reset = s
            .get("resets_at")
            .or_else(|| s.get("reset_at"))
            .and_then(as_f64_str)
            .map(|v| v as i64);
        let win = s.get("window_minutes").and_then(as_f64_str);
        (pct, reset, win)
    };

    let credits_badge = rl
        .get("credits")
        .and_then(Value::as_object)
        .and_then(|c| {
            if c.get("has_credits").and_then(Value::as_bool) != Some(true) {
                return None;
            }
            if c.get("unlimited").and_then(Value::as_bool) == Some(true) {
                return Some("Credits: ∞".to_string());
            }
            c.get("balance")
                .and_then(Value::as_str)
                .filter(|b| !b.is_empty())
                .map(|b| format!("Credits: {}", b))
        });

    assign_codex_slots(
        parse_side(primary),
        parse_side(secondary),
        updated_at,
        model,
        credits_badge,
        now_ts,
        zero_expired,
    )
}

fn assign_codex_slots(
    mut pri: (Option<f64>, Option<i64>, Option<f64>),
    mut sec: (Option<f64>, Option<i64>, Option<f64>),
    updated_at: DateTime<Utc>,
    model: Option<String>,
    credits_badge: Option<String>,
    now_ts: i64,
    zero_expired: bool,
) -> Option<ParsedCodexLimits> {
    let pri_is_session = pri.2.is_some_and(|w| w <= 600.0);
    let sec_is_session = sec.2.is_some_and(|w| w <= 600.0);
    let classify_by_win = (pri.2.is_some() && sec.2.is_some() && pri_is_session != sec_is_session)
        || (pri.2.is_some() && sec.0.is_none() && sec.2.is_none())
        || (sec.2.is_some() && pri.0.is_none() && pri.2.is_none());
    if classify_by_win && !pri_is_session {
        std::mem::swap(&mut pri, &mut sec);
    }

    let make_slot = |side: (Option<f64>, Option<i64>, Option<f64>)| -> Option<RawQuotaSlot> {
        let (pct, reset, win) = side;
        let pct = pct?;
        if let Some(r) = reset
            && r < now_ts
        {
            if zero_expired {
                return Some(RawQuotaSlot {
                    used_percent: Some(0.0),
                    resets_at: None,
                    window_minutes: win,
                    reset_done: true,
                });
            }
            return None;
        }
        Some(RawQuotaSlot {
            used_percent: Some(pct.clamp(0.0, 100.0)),
            resets_at: reset,
            window_minutes: win,
            reset_done: false,
        })
    };

    let session = make_slot(pri);
    let weekly = make_slot(sec);
    if session.is_none() && weekly.is_none() {
        return None;
    }

    Some(ParsedCodexLimits {
        session,
        weekly,
        model,
        updated_at,
        credits_badge,
    })
}

pub fn collect_codex_jsonl_files(paths: &DataPaths) -> Vec<PathBuf> {
    collect_codex_jsonl_files_in_dir(&paths.codex_dir)
}

pub fn collect_codex_jsonl_files_for_config(paths: &DataPaths, cfg: &AppConfig) -> Vec<PathBuf> {
    let mut dirs = vec![paths.codex_dir.clone()];
    for prof in cfg.accounts_for(ProviderId::Codex) {
        let p = paths.expand_path(&prof.path);
        if p.is_dir() && !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in dirs {
        for f in collect_codex_jsonl_files_in_dir(&dir) {
            if seen.insert(f.clone()) {
                out.push(f);
            }
        }
    }
    out
}

fn collect_codex_jsonl_files_in_dir(codex_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for sub in ["sessions", "archived_sessions"] {
        let root = codex_dir.join(sub);
        collect_visible_jsonl(&root, &mut out, 0);
    }
    out
}

fn collect_visible_jsonl(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 || !dir.is_dir() {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let fname = entry.file_name();
        if fname.to_str().is_some_and(|s| s.starts_with('.')) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_visible_jsonl(&path, out, depth + 1);
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(path);
        }
    }
}

pub fn parse_codex_jsonl_file(
    path: &Path,
    thread_meta: &HashMap<String, ThreadMeta>,
) -> Vec<UsageEntry> {
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut session_id = String::new();
    let mut project = String::from("unknown");
    let mut session_model = String::from("unknown");
    let mut turn_model = String::new();
    let mut prev_in = 0u64;
    let mut prev_out = 0u64;
    let mut prev_cached = 0u64;
    let mut has_prev = false;
    let mut idx = 0u64;
    let mut entries = Vec::new();

    for line_res in reader.lines() {
        let Ok(line) = line_res else { break };
        if line.len() > 4 * 1024 * 1024 {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(obj) = val.as_object() else { continue };
        match obj.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                if let Some(p) = obj.get("payload").and_then(Value::as_object) {
                    if session_id.is_empty()
                        && let Some(id) = p.get("id").and_then(Value::as_str)
                    {
                        session_id = id.to_string();
                    }
                    if project == "unknown"
                        && let Some(cwd) = p.get("cwd").and_then(Value::as_str)
                        && !cwd.is_empty()
                    {
                        project = resolve_project_name(cwd);
                    }
                    if let Some(m) = p
                        .get("model")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        session_model = m.to_string();
                    }
                }
            }
            Some("turn_context") => {
                if let Some(m) = obj
                    .get("payload")
                    .and_then(Value::as_object)
                    .and_then(|p| p.get("model"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    turn_model = m.to_string();
                }
            }
            Some("event_msg") => {
                let Some(payload) = obj.get("payload").and_then(Value::as_object) else {
                    continue;
                };
                if payload.get("type").and_then(Value::as_str) != Some("token_count") {
                    continue;
                }
                let Some(usage) = payload
                    .get("info")
                    .and_then(Value::as_object)
                    .and_then(|i| i.get("total_token_usage"))
                    .and_then(Value::as_object)
                else {
                    continue;
                };
                let Some(ts_str) = obj.get("timestamp").and_then(Value::as_str) else {
                    continue;
                };
                let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) else {
                    continue;
                };
                if session_id.is_empty() {
                    continue;
                }

                let cached = as_u64(usage.get("cached_input_tokens"));
                let raw_in = as_u64(usage.get("input_tokens"));
                let cur_in = raw_in.saturating_sub(cached);
                let cur_out = as_u64(usage.get("output_tokens"));

                let (d_in, d_out, d_cached) = if has_prev {
                    (
                        cur_in.saturating_sub(prev_in),
                        cur_out.saturating_sub(prev_out),
                        cached.saturating_sub(prev_cached),
                    )
                } else {
                    (cur_in, cur_out, cached)
                };
                prev_in = cur_in;
                prev_out = cur_out;
                prev_cached = cached;
                has_prev = true;

                if d_in + d_out + d_cached == 0 {
                    continue;
                }
                idx += 1;
                let effective_model = if !turn_model.is_empty() {
                    turn_model.clone()
                } else if let Some(tm) = thread_meta.get(&session_id) {
                    tm.model.clone()
                } else {
                    session_model.clone()
                };
                let effective_project = if project != "unknown" {
                    project.clone()
                } else if let Some(tm) = thread_meta.get(&session_id)
                    && !tm.cwd.is_empty()
                {
                    resolve_project_name(&tm.cwd)
                } else {
                    project.clone()
                };

                entries.push(UsageEntry {
                    timestamp: ts.with_timezone(&Utc),
                    provider: ProviderId::Codex,
                    session_id: session_id.clone(),
                    dedup_key: format!("codex:{}:{}", session_id, idx),
                    model: effective_model,
                    input_tokens: d_in,
                    output_tokens: d_out,
                    cache_creation_tokens: 0,
                    cache_creation_1h_tokens: 0,
                    cache_read_tokens: d_cached,
                    thinking_tokens: 0,
                    cost_usd: None,
                    project: effective_project,
                });
            }
            _ => {}
        }
    }
    entries
}

fn as_f64_str(v: &Value) -> Option<f64> {
    if v.is_boolean() {
        return None;
    }
    if let Some(f) = v.as_f64() {
        return f.is_finite().then_some(f);
    }
    v.as_str()?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|f| f.is_finite())
}

fn as_u64(v: Option<&Value>) -> u64 {
    let Some(v) = v else { return 0 };
    if v.is_boolean() {
        return 0;
    }
    if let Some(u) = v.as_u64() {
        return u;
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f >= 0.0
    {
        return f as u64;
    }
    0
}
