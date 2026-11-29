use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::config::DataPaths;
use crate::loaders::project::resolve_project_name;
use crate::models::{ProviderId, ProviderQuotaRaw, RawQuotaSlot, UsageEntry};

const RECENT_JSONL_LIMIT: usize = 30;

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
    let state_db = paths.codex_dir.join("state_5.sqlite");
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
                    model: row.1.filter(|s| !s.is_empty()).unwrap_or_else(|| "unknown".into()),
                    cwd: row.2.unwrap_or_default(),
                },
            );
        }
    }
    map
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
    let now_ts = now.timestamp();
    let thread_meta = load_thread_metadata(paths);

    let sqlite_limits = load_sqlite_rate_limits(&paths.codex_dir.join("logs_2.sqlite"), now_ts);
    let jsonl_limits = load_recent_jsonl_rate_limits(paths, &thread_meta, now_ts);

    let merged = match (sqlite_limits, jsonl_limits) {
        (None, None) => None,
        (Some(s), None) => Some(s),
        (None, Some(j)) => Some(j),
        (Some(s), Some(j)) => Some(merge_codex_limits(s, j, now_ts)),
    };

    let Some(found) = merged else {
        return ProviderQuotaRaw {
            available: false,
            reason: Some("no_data".to_string()),
            data_source: "none".to_string(),
            ..Default::default()
        };
    };

    ProviderQuotaRaw {
        available: true,
        session: found.session,
        weekly: found.weekly,
        model: found.model,
        updated_at: Some(found.updated_at),
        data_source: "codex-local".to_string(),
        badge: found.credits_badge,
        ..Default::default()
    }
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
            Ok((row.get::<_, Option<f64>>(0)?, row.get::<_, Option<String>>(1)?))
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
        let p_pct = headers.get("X-Codex-Primary-Used-Percent").and_then(as_f64_str);
        let s_pct = headers.get("X-Codex-Secondary-Used-Percent").and_then(as_f64_str);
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

fn load_recent_jsonl_rate_limits(
    paths: &DataPaths,
    thread_meta: &HashMap<String, ThreadMeta>,
    now_ts: i64,
) -> Option<ParsedCodexLimits> {
    let mut files = collect_codex_jsonl_files(paths);
    files.sort_by(|a, b| {
        let ma = fs::metadata(a).and_then(|m| m.modified()).ok();
        let mb = fs::metadata(b).and_then(|m| m.modified()).ok();
        mb.cmp(&ma)
    });
    files.truncate(RECENT_JSONL_LIMIT);

    let mut best: Option<ParsedCodexLimits> = None;
    for path in files {
        let Some(candidate) = extract_jsonl_rate_limits(&path, thread_meta, now_ts) else {
            continue;
        };
        if best
            .as_ref()
            .is_none_or(|prev| candidate.updated_at > prev.updated_at)
        {
            best = Some(candidate);
        }
    }
    best
}

fn extract_jsonl_rate_limits(
    path: &Path,
    thread_meta: &HashMap<String, ThreadMeta>,
    now_ts: i64,
) -> Option<ParsedCodexLimits> {
    let file = fs::File::open(path).ok()?;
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
                    if let Some(m) = p.get("model").and_then(Value::as_str).filter(|s| !s.is_empty())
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

    let (rl, updated_at) = last_general.or(last_any)?;
    let resolved_model = thread_meta
        .get(&session_id)
        .map(|m| m.model.clone())
        .unwrap_or(model);
    build_codex_limits_from_rl_map(&rl, updated_at, Some(resolved_model), now_ts, true)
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
    let mut out = Vec::new();
    for sub in ["sessions", "archived_sessions"] {
        let root = paths.codex_dir.join(sub);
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
                    if let Some(m) = p.get("model").and_then(Value::as_str).filter(|s| !s.is_empty())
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
    v.as_str()?.trim().parse::<f64>().ok().filter(|f| f.is_finite())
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
