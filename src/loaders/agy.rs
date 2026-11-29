use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{DataPaths, atomic_write};
use crate::loaders::project::resolve_project_name;
use crate::models::{ProviderId, ProviderQuotaRaw, RawQuotaSlot, UsageEntry};

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const QUOTA_URL: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary";
const MODELS_URL: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels";
const CACHE_FRESH_SECS: i64 = 5 * 60;
const PROBE_COOLDOWN_SECS: u64 = 180;
const CLI_PROBE_TIMEOUT_SECS: u64 = 20;
const CLI_AUTH_COOLDOWN_SECS: u64 = 30 * 60;
const MAX_CLI_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

static TOKEN_MEM_CACHE: OnceLock<Mutex<Option<(String, Instant)>>> = OnceLock::new();
static PROBE_IN_FLIGHT: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
static CLI_AUTH_COOLDOWN_UNTIL: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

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
}

pub fn is_installed(paths: &DataPaths) -> bool {
    paths.gemini_dir.join("antigravity-cli").is_dir()
        || paths.gemini_dir.join("antigravity").is_dir()
        || paths.gemini_dir.join("oauth_creds.json").is_file()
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

pub fn load_quota(
    paths: &DataPaths,
    preferred_pool: &str,
    now: DateTime<Utc>,
    allow_network_probe: bool,
) -> ProviderQuotaRaw {
    let cache_path = paths.cache_dir.join("agy_quota_cache.json");
    let hook_cache_path = paths.cache_dir.join("agy_hook_status.json");
    let legacy_cache = paths.legacy_usage_dir.join("agy_quota_cache.json");

    let mut best_cached: Option<CachedAgyQuota> = read_agy_cache(&hook_cache_path);
    for candidate in [&cache_path, &legacy_cache] {
        if let Some(c) = read_agy_cache(candidate)
            && best_cached
                .as_ref()
                .is_none_or(|prev| parse_rfc3339(&c.fetched_at) > parse_rfc3339(&prev.fetched_at))
        {
            best_cached = Some(c);
        }
    }

    let is_fresh = best_cached
        .as_ref()
        .and_then(|c| parse_rfc3339(&c.fetched_at))
        .is_some_and(|dt| (now - dt).num_seconds() <= CACHE_FRESH_SECS);

    if allow_network_probe && !is_fresh {
        spawn_agy_background_probe(paths.clone(), best_cached.clone());
    }

    let Some(cached) = best_cached else {
        return ProviderQuotaRaw {
            available: false,
            reason: Some("no_data".to_string()),
            data_source: "none".to_string(),
            ..Default::default()
        };
    };

    render_cached_agy(cached, preferred_pool, now)
}

pub fn probe_blocking_into_cache(paths: &DataPaths) -> Option<CachedAgyQuota> {
    let existing = read_agy_cache(&paths.cache_dir.join("agy_quota_cache.json"));
    let probed = probe_quota(paths)?;
    let merged = merge_carried_pools(probed, existing.as_ref());
    if let Ok(bytes) = serde_json::to_vec_pretty(&merged) {
        let _ = atomic_write(&paths.cache_dir.join("agy_quota_cache.json"), &bytes);
    }
    Some(merged)
}

fn spawn_agy_background_probe(paths: DataPaths, existing: Option<CachedAgyQuota>) {
    let lock = PROBE_IN_FLIGHT.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        if let Some(last) = *guard
            && last.elapsed() < Duration::from_secs(PROBE_COOLDOWN_SECS)
        {
            return;
        }
        *guard = Some(Instant::now());
    }
    std::thread::spawn(move || {
        if let Some(probed) = probe_quota(&paths) {
            let merged = merge_carried_pools(probed, existing.as_ref());
            if let Ok(bytes) = serde_json::to_vec_pretty(&merged) {
                let _ = atomic_write(&paths.cache_dir.join("agy_quota_cache.json"), &bytes);
                crate::config::notify_running_bar(&paths);
            }
        }
    });
}

fn probe_quota(paths: &DataPaths) -> Option<CachedAgyQuota> {
    if let Some(cli_res) = probe_via_cli(paths) {
        return Some(cli_res);
    }
    probe_via_oauth(paths)
}

fn probe_via_cli(paths: &DataPaths) -> Option<CachedAgyQuota> {
    let agy = find_agy_binary()?;
    let cooldown_lock = CLI_AUTH_COOLDOWN_UNTIL.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cooldown_lock.lock()
        && let Some(until) = *guard
        && Instant::now() < until
    {
        return None;
    }

    let _ = fs::create_dir_all(&paths.cache_dir);
    let log_path = paths.cache_dir.join("agy_usage_cli.log");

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

    // When a desktop D-Bus session is available, clear SSH_* markers so agy uses the desktop
    // keyring instead of switching to file-based token storage and failing silent auth.
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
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
            *guard = Some(Instant::now() + Duration::from_secs(CLI_AUTH_COOLDOWN_SECS));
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
        *guard = None;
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
) -> ProviderQuotaRaw {
    let now_ts = now.timestamp();
    let updated_at = parse_rfc3339(&cached.fetched_at);
    let available_pools: Vec<String> = cached.pools.iter().map(|p| p.id.clone()).collect();
    let chosen = cached
        .pools
        .iter()
        .find(|p| p.id == preferred_pool)
        .or_else(|| cached.pools.first());

    let Some(pool) = chosen else {
        return ProviderQuotaRaw {
            available: false,
            reason: Some("no_data".to_string()),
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
        data_source: "agy-cache".to_string(),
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
        Some(CachedAgyQuota { fetched_at, pools })
    }
}

fn merge_carried_pools(
    mut fresh: CachedAgyQuota,
    previous: Option<&CachedAgyQuota>,
) -> CachedAgyQuota {
    let Some(prev) = previous else { return fresh };
    let now_ts = Utc::now().timestamp();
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
}

fn read_json_nonempty_str(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn read_linux_agy_credentials(paths: &DataPaths) -> Option<OAuthTokenBundle> {
    // 1. Try Linux libsecret keyring via secret-tool (used by Antigravity CLI go-keyring)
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

    // 2. Try ~/.gemini/antigravity-cli/antigravity-oauth-token
    let legacy_token = paths
        .gemini_dir
        .join("antigravity-cli")
        .join("antigravity-oauth-token");
    if let Ok(bytes) = fs::read(&legacy_token)
        && let Some(bundle) = parse_keyring_payload(&bytes)
    {
        return Some(bundle);
    }

    // 3. Try ~/.gemini/antigravity-acp/acp_token.json (contains client_id/client_secret/refresh_token)
    let acp_token = paths.gemini_dir.join("antigravity-acp").join("acp_token.json");
    if let Ok(raw) = fs::read_to_string(&acp_token)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(obj) = val.as_object()
    {
        let refresh = read_json_nonempty_str(obj, "refresh_token");
        let access = read_json_nonempty_str(obj, "access_token");
        let client_id = read_json_nonempty_str(obj, "client_id");
        let client_secret = read_json_nonempty_str(obj, "client_secret");
        if access.is_some() || refresh.is_some() {
            return Some(OAuthTokenBundle {
                access_token: access,
                refresh_token: refresh,
                expires_at_ts: None,
                client_id,
                client_secret,
            });
        }
    }

    // 4. Try ~/.gemini/oauth_creds.json (Gemini / Antigravity Linux shared OAuth file)
    let oauth_creds = paths.gemini_dir.join("oauth_creds.json");
    if let Ok(raw) = fs::read_to_string(&oauth_creds)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(obj) = val.as_object()
    {
        let access = read_json_nonempty_str(obj, "access_token");
        let refresh = read_json_nonempty_str(obj, "refresh_token");
        let client_id = read_json_nonempty_str(obj, "client_id");
        let client_secret = read_json_nonempty_str(obj, "client_secret");
        let exp = obj
            .get("expiry_date")
            .and_then(Value::as_i64)
            .map(|ms| if ms > 10_000_000_000 { ms / 1000 } else { ms });
        if access.is_some() || refresh.is_some() {
            return Some(OAuthTokenBundle {
                access_token: access,
                refresh_token: refresh,
                expires_at_ts: exp,
                client_id,
                client_secret,
            });
        }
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
    let exp = tok
        .get("expiry")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339)
        .map(|d| d.timestamp());
    if access.is_none() && refresh.is_none() {
        None
    } else {
        Some(OAuthTokenBundle {
            access_token: access,
            refresh_token: refresh,
            expires_at_ts: exp,
            client_id,
            client_secret,
        })
    }
}

fn resolve_oauth_client_credentials(
    paths: &DataPaths,
    bundle: &OAuthTokenBundle,
) -> Option<(String, String)> {
    if let (Ok(id), Ok(secret)) = (
        std::env::var("AGY_OAUTH_CLIENT_ID"),
        std::env::var("AGY_OAUTH_CLIENT_SECRET"),
    ) && !id.is_empty()
        && !secret.is_empty()
    {
        return Some((id, secret));
    }
    if let (Some(id), Some(secret)) = (&bundle.client_id, &bundle.client_secret) {
        return Some((id.clone(), secret.clone()));
    }
    let acp_token = paths.gemini_dir.join("antigravity-acp").join("acp_token.json");
    if let Ok(raw) = fs::read_to_string(&acp_token)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(obj) = val.as_object()
        && let (Some(id), Some(secret)) = (
            read_json_nonempty_str(obj, "client_id"),
            read_json_nonempty_str(obj, "client_secret"),
        )
    {
        return Some((id, secret));
    }
    None
}

fn resolve_access_token(paths: &DataPaths) -> Option<String> {
    let mem = TOKEN_MEM_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = mem.lock()
        && let Some((tok, exp)) = guard.as_ref()
        && exp.saturating_duration_since(Instant::now()) > Duration::from_secs(60)
    {
        return Some(tok.clone());
    }

    let bundle = read_linux_agy_credentials(paths)?;
    let now_ts = Utc::now().timestamp();
    if let (Some(acc), Some(exp)) = (&bundle.access_token, bundle.expires_at_ts)
        && exp - now_ts > 60
    {
        return Some(acc.clone());
    }

    if let Some(refresh) = &bundle.refresh_token
        && let Some((client_id, client_secret)) = resolve_oauth_client_credentials(paths, &bundle)
        && let Some((new_tok, expires_in)) =
            refresh_google_token(&client_id, &client_secret, refresh)
    {
        if let Ok(mut guard) = mem.lock() {
            *guard = Some((new_tok.clone(), Instant::now() + Duration::from_secs(expires_in)));
        }
        return Some(new_tok);
    }

    bundle.access_token
}

fn refresh_google_token(
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Option<(String, u64)> {
    let form = [
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ];
    let resp = ureq::post(TOKEN_URL)
        .timeout(Duration::from_secs(10))
        .send_form(&form)
        .ok()?;
    let val: Value = resp.into_json().ok()?;
    let obj = val.as_object()?;
    let acc = obj.get("access_token")?.as_str()?.to_string();
    let exp = obj.get("expires_in")?.as_u64()?;
    Some((acc, exp))
}

fn probe_via_oauth(paths: &DataPaths) -> Option<CachedAgyQuota> {
    let token = resolve_access_token(paths)?;
    let ua = format!("antigravity/1.11.3 Linux/{}", std::env::consts::ARCH);
    let summary_val: Value = ureq::post(QUOTA_URL)
        .set("Authorization", &format!("Bearer {}", token))
        .set("User-Agent", &ua)
        .timeout(Duration::from_secs(10))
        .send_json(serde_json::json!({}))
        .ok()?
        .into_json()
        .ok()?;

    let groups = extract_agy_groups(&summary_val)?;
    let has_gemini = groups.iter().any(|g| {
        g.get("displayName")
            .or_else(|| g.get("name"))
            .and_then(Value::as_str)
            .and_then(classify_group_id)
            .as_deref()
            == Some("gemini")
    });

    let models_val: Option<Value> = if !has_gemini {
        ureq::post(MODELS_URL)
            .set("Authorization", &format!("Bearer {}", token))
            .set("User-Agent", &ua)
            .timeout(Duration::from_secs(10))
            .send_json(serde_json::json!({}))
            .ok()
            .and_then(|r| r.into_json().ok())
    } else {
        None
    };

    build_agy_quota_from_api(&groups, models_val.as_ref())
}

fn extract_agy_groups(val: &Value) -> Option<Vec<&serde_json::Map<String, Value>>> {
    let obj = val.as_object()?;
    if let Some(arr) = obj.get("groups").and_then(Value::as_array) {
        return Some(arr.iter().filter_map(Value::as_object).collect());
    }
    for key in ["response", "summary"] {
        if let Some(arr) = obj
            .get(key)
            .and_then(Value::as_object)
            .and_then(|w| w.get("groups"))
            .and_then(Value::as_array)
        {
            return Some(arr.iter().filter_map(Value::as_object).collect());
        }
    }
    None
}

fn build_agy_quota_from_api(
    groups: &[&serde_json::Map<String, Value>],
    models_val: Option<&Value>,
) -> Option<CachedAgyQuota> {
    let mut map: HashMap<String, CachedAgyPool> = HashMap::new();
    for g in groups {
        let name = g
            .get("displayName")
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
                b.get("id"),
                b.get("displayName"),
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
        fetched_at: Utc::now().to_rfc3339(),
        pools,
    })
}

fn extract_gemini_from_models(models_val: Option<&Value>) -> Option<CachedAgyPool> {
    let models = models_val?.as_object()?.get("models")?.as_object()?;
    let mut lowest: Option<(f64, i64)> = None;
    for (model_id, mval) in models {
        if !model_id.starts_with("gemini-") {
            continue;
        }
        let Some(info) = mval.as_object().and_then(|o| o.get("quotaInfo")).and_then(Value::as_object) else {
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
    let dir = paths.gemini_dir.join("antigravity-cli").join("conversations");
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("db"))
        .collect()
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
