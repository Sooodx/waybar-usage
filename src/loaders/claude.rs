use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::Value;

use crate::config::DataPaths;
use crate::hook::is_claude_hook_installed;
use crate::loaders::project::{project_from_claude_encoded_path, resolve_project_name};
use crate::models::{ProviderId, ProviderQuotaRaw, RawQuotaSlot, UsageEntry};

pub fn is_installed(paths: &DataPaths) -> bool {
    paths.claude_dir.is_dir()
        || paths.claude_json.is_file()
        || paths.claude_desktop_history.is_file()
        || which_in_path("claude")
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

pub fn load_quota(paths: &DataPaths, now: DateTime<Utc>) -> ProviderQuotaRaw {
    let now_ts = now.timestamp();
    let hook_installed = is_claude_hook_installed(paths);
    let claude_cfg = read_claude_json(&paths.claude_json, now_ts);

    // 1. Try statusLine hook files: usage-status.json -> usag-status.json -> tt-status.json
    let status_candidates = [
        paths.claude_dir.join("usage-status.json"),
        paths.claude_dir.join("usag-status.json"),
        paths.claude_dir.join("tt-status.json"),
    ];
    for candidate in &status_candidates {
        if let Some(mut raw) = read_hook_status_file(candidate, claude_cfg.account.as_deref(), now_ts) {
            // Check if Desktop observation is newer when hook is >2m old and org matches
            if let Some(updated) = raw.updated_at
                && (now_ts - updated.timestamp()) >= 120
                && let Some(org) = claude_cfg.org.as_deref()
                && let Some(desktop) =
                    read_desktop_history(&paths.claude_desktop_history, now_ts, Some(org))
                && desktop
                    .updated_at
                    .is_some_and(|du| du.timestamp() > updated.timestamp())
            {
                return desktop;
            }
            raw.needs_hook_setup = false;
            return raw;
        }
    }

    // 2. Fallback to ~/.claude.json cachedUsageUtilization
    if let Some(mut snap) = claude_cfg.snapshot {
        snap.needs_hook_setup = !hook_installed && paths.claude_dir.is_dir();
        return snap;
    }

    // 3. Fallback to Claude Desktop local plan-usage-history.json
    if let Some(mut desktop) =
        read_desktop_history(&paths.claude_desktop_history, now_ts, claude_cfg.org.as_deref())
    {
        desktop.needs_hook_setup = !hook_installed && paths.claude_dir.is_dir();
        return desktop;
    }

    ProviderQuotaRaw {
        available: false,
        reason: Some("no_data".to_string()),
        needs_hook_setup: !hook_installed && paths.claude_dir.is_dir(),
        data_source: "none".to_string(),
        ..Default::default()
    }
}

struct ClaudeJsonMeta {
    account: Option<String>,
    org: Option<String>,
    snapshot: Option<ProviderQuotaRaw>,
}

fn read_claude_json(path: &Path, now_ts: i64) -> ClaudeJsonMeta {
    let Ok(raw) = fs::read_to_string(path) else {
        return ClaudeJsonMeta {
            account: None,
            org: None,
            snapshot: None,
        };
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return ClaudeJsonMeta {
            account: None,
            org: None,
            snapshot: None,
        };
    };
    let oauth = val.get("oauthAccount");
    let account = oauth
        .and_then(|o| o.get("accountUuid"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let org = oauth
        .and_then(|o| o.get("organizationUuid"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let snapshot = (|| -> Option<ProviderQuotaRaw> {
        let cached = val.get("cachedUsageUtilization")?.as_object()?;
        if let Some(cached_acc) = cached.get("accountUuid").and_then(Value::as_str)
            && account.as_deref() != Some(cached_acc)
        {
            return None;
        }
        let fetched_ms = cached.get("fetchedAtMs").and_then(Value::as_f64)?;
        let util = cached.get("utilization")?.as_object()?;
        let five = parse_util_slot(util.get("five_hour"), now_ts);
        let seven = parse_util_slot(util.get("seven_day"), now_ts);
        if five.is_none() && seven.is_none() {
            return None;
        }
        let updated_at = Utc.timestamp_millis_opt(fetched_ms as i64).single();
        Some(ProviderQuotaRaw {
            available: true,
            session: five,
            weekly: seven,
            updated_at,
            data_source: "claude-json".to_string(),
            account_id: account.clone(),
            ..Default::default()
        })
    })();

    ClaudeJsonMeta {
        account,
        org,
        snapshot,
    }
}

fn parse_util_slot(slot_val: Option<&Value>, now_ts: i64) -> Option<RawQuotaSlot> {
    let obj = slot_val?.as_object()?;
    let pct = obj.get("utilization").and_then(as_finite_f64)?;
    let reset_str = obj.get("resets_at").and_then(Value::as_str)?;
    let reset_dt = DateTime::parse_from_rfc3339(reset_str).ok()?;
    let reset_ts = reset_dt.timestamp();
    let expired = reset_ts < now_ts;
    Some(RawQuotaSlot {
        used_percent: Some(if expired { 0.0 } else { pct.clamp(0.0, 100.0) }),
        resets_at: Some(reset_ts),
        window_minutes: None,
        reset_done: expired,
    })
}

fn read_hook_status_file(
    path: &Path,
    expected_account: Option<&str>,
    now_ts: i64,
) -> Option<ProviderQuotaRaw> {
    let meta = fs::metadata(path).ok()?;
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let obj = val.as_object()?;

    if let Some(hook_acc) = obj.get("_rate_limits_account_uuid").and_then(Value::as_str)
        && !hook_acc.is_empty()
        && let Some(exp) = expected_account
        && hook_acc != exp
    {
        return None;
    }

    let rl = obj.get("rate_limits").and_then(Value::as_object)?;
    let five = parse_hook_slot(rl.get("five_hour"), now_ts);
    let seven = parse_hook_slot(rl.get("seven_day"), now_ts);
    if five.is_none() && seven.is_none() {
        return None;
    }

    let model = obj
        .get("model")
        .and_then(Value::as_object)
        .and_then(|m| {
            m.get("display_name")
                .and_then(Value::as_str)
                .or_else(|| m.get("id").and_then(Value::as_str))
        })
        .map(String::from);

    let updated_at = obj
        .get("_received_at")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
        .or_else(|| {
            meta.modified()
                .ok()
                .map(DateTime::<Utc>::from)
        });

    Some(ProviderQuotaRaw {
        available: true,
        session: five,
        weekly: seven,
        model,
        updated_at,
        data_source: "hook".to_string(),
        account_id: expected_account.map(String::from),
        ..Default::default()
    })
}

fn parse_hook_slot(slot_val: Option<&Value>, now_ts: i64) -> Option<RawQuotaSlot> {
    let obj = slot_val?.as_object()?;
    let pct = obj.get("used_percentage").and_then(as_finite_f64)?;
    let reset_ts = obj.get("resets_at").and_then(as_finite_f64).map(|v| v as i64);
    let expired = reset_ts.is_some_and(|r| r < now_ts);
    Some(RawQuotaSlot {
        used_percent: Some(if expired { 0.0 } else { pct.clamp(0.0, 100.0) }),
        resets_at: reset_ts,
        window_minutes: None,
        reset_done: expired,
    })
}

fn read_desktop_history(
    path: &Path,
    now_ts: i64,
    expected_org: Option<&str>,
) -> Option<ProviderQuotaRaw> {
    let raw = fs::read_to_string(path).ok()?;
    if raw.len() > 4 * 1024 * 1024 {
        return None;
    }
    let val: Value = serde_json::from_str(&raw).ok()?;
    let ver = val.get("version").and_then(Value::as_i64)?;
    if ver != 1 && ver != 2 {
        return None;
    }
    let samples = val.get("samples")?.as_array()?;
    let mut latest: Option<(&serde_json::Map<String, Value>, f64)> = None;
    for item in samples {
        let Some(obj) = item.as_object() else { continue };
        let Some(t) = obj.get("t").and_then(as_finite_f64) else {
            continue;
        };
        if latest.is_none_or(|(_, prev_t)| t >= prev_t) {
            latest = Some((obj, t));
        }
    }
    let (sample, t_ms) = latest?;
    let polled_ts = (t_ms / 1000.0) as i64;
    if now_ts - polled_ts > 2 * 3600 || now_ts - polled_ts < -60 {
        return None;
    }
    let org = sample.get("org").and_then(Value::as_str)?;
    if let Some(exp) = expected_org
        && org != exp
    {
        return None;
    }
    let u = sample.get("u")?.as_object()?;
    let fh = u.get("fh").and_then(as_finite_f64);
    let sd = u.get("sd").and_then(as_finite_f64);
    if fh.is_none() && sd.is_none() {
        return None;
    }
    Some(ProviderQuotaRaw {
        available: true,
        session: fh.map(|p| RawQuotaSlot {
            used_percent: Some(p.clamp(0.0, 100.0)),
            resets_at: None,
            window_minutes: None,
            reset_done: false,
        }),
        weekly: sd.map(|p| RawQuotaSlot {
            used_percent: Some(p.clamp(0.0, 100.0)),
            resets_at: None,
            window_minutes: None,
            reset_done: false,
        }),
        updated_at: Utc.timestamp_opt(polled_ts, 0).single(),
        data_source: "claude-desktop".to_string(),
        ..Default::default()
    })
}

pub fn collect_jsonl_files(paths: &DataPaths) -> Vec<PathBuf> {
    let projects_dir = paths.claude_dir.join("projects");
    let mut out = Vec::new();
    collect_jsonl_recursive(&projects_dir, &mut out, 0);
    out
}

fn collect_jsonl_recursive(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 || !dir.is_dir() {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl_recursive(&path, out, depth + 1);
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(path);
        }
    }
}

pub fn parse_claude_jsonl_file(path: &Path, projects_dir: &Path) -> Vec<UsageEntry> {
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let default_project = project_from_claude_encoded_path(path, projects_dir);
    let reader = BufReader::new(file);
    let mut entries: Vec<UsageEntry> = Vec::new();
    let mut index_by_dedup: HashMap<String, usize> = HashMap::new();

    for line_res in reader.lines() {
        let Ok(line) = line_res else { break };
        if line.len() > 4 * 1024 * 1024 || !line.contains("\"assistant\"") {
            continue;
        }
        for entry in parse_claude_line(&line, &default_project) {
            if let Some(&idx) = index_by_dedup.get(&entry.dedup_key) {
                if entry.output_tokens > entries[idx].output_tokens {
                    entries[idx].output_tokens = entry.output_tokens;
                }
            } else {
                index_by_dedup.insert(entry.dedup_key.clone(), entries.len());
                entries.push(entry);
            }
        }
    }
    entries
}

fn parse_claude_line(line: &str, default_project: &str) -> Vec<UsageEntry> {
    let Ok(val) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    let Some(obj) = val.as_object() else {
        return Vec::new();
    };
    if obj.get("type").and_then(Value::as_str) != Some("assistant") {
        return Vec::new();
    }
    let Some(message) = obj.get("message").and_then(Value::as_object) else {
        return Vec::new();
    };
    let Some(usage) = message.get("usage").and_then(Value::as_object) else {
        return Vec::new();
    };
    let Some(ts_str) = obj.get("timestamp").and_then(Value::as_str) else {
        return Vec::new();
    };
    let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) else {
        return Vec::new();
    };
    let timestamp = ts.with_timezone(&Utc);

    let input_tokens = as_u64(usage.get("input_tokens"));
    let output_tokens = as_u64(usage.get("output_tokens"));
    let cache_creation_tokens = as_u64(usage.get("cache_creation_input_tokens"));
    let cache_read_tokens = as_u64(usage.get("cache_read_input_tokens"));
    let cache_creation_1h_tokens = usage
        .get("cache_creation")
        .and_then(Value::as_object)
        .map(|cc| as_u64(cc.get("ephemeral_1h_input_tokens")))
        .unwrap_or(0);

    let project = obj
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(resolve_project_name)
        .unwrap_or_else(|| default_project.to_string());

    let session_id = obj
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let msg_id = message.get("id").and_then(Value::as_str).unwrap_or("");
    let req_id = obj.get("requestId").and_then(Value::as_str).unwrap_or("");
    let model = message
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();

    let mut out = Vec::new();
    if input_tokens + output_tokens + cache_creation_tokens + cache_read_tokens > 0 {
        let dedup_key = if !msg_id.is_empty() || !req_id.is_empty() {
            format!("claude:msg:{}:{}", msg_id, req_id)
        } else {
            format!(
                "claude:entry:{}:{}:{}:{}:{}",
                session_id,
                timestamp.to_rfc3339(),
                model,
                input_tokens,
                output_tokens
            )
        };
        out.push(UsageEntry {
            timestamp,
            provider: ProviderId::Claude,
            session_id: session_id.clone(),
            dedup_key,
            model: model.clone(),
            input_tokens,
            output_tokens,
            cache_creation_tokens,
            cache_creation_1h_tokens,
            cache_read_tokens,
            thinking_tokens: 0,
            cost_usd: obj.get("costUSD").and_then(as_finite_f64),
            project: project.clone(),
        });
    }

    if let Some(iters) = usage.get("iterations").and_then(Value::as_array) {
        for (idx, iter) in iters.iter().enumerate() {
            let Some(iobj) = iter.as_object() else {
                continue;
            };
            if iobj.get("type").and_then(Value::as_str) != Some("advisor_message") {
                continue;
            }
            let ai = as_u64(iobj.get("input_tokens"));
            let ao = as_u64(iobj.get("output_tokens"));
            let acw = as_u64(iobj.get("cache_creation_input_tokens"));
            let acr = as_u64(iobj.get("cache_read_input_tokens"));
            let acw1h = iobj
                .get("cache_creation")
                .and_then(Value::as_object)
                .map(|cc| as_u64(cc.get("ephemeral_1h_input_tokens")))
                .unwrap_or(0);
            if ai + ao + acw + acr == 0 {
                continue;
            }
            let amodel = iobj
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&model)
                .to_string();
            out.push(UsageEntry {
                timestamp,
                provider: ProviderId::Claude,
                session_id: session_id.clone(),
                dedup_key: format!("claude:msg:{}:{}#advisor{}", msg_id, req_id, idx),
                model: amodel,
                input_tokens: ai,
                output_tokens: ao,
                cache_creation_tokens: acw,
                cache_creation_1h_tokens: acw1h,
                cache_read_tokens: acr,
                thinking_tokens: 0,
                cost_usd: None,
                project: project.clone(),
            });
        }
    }

    out
}

fn as_finite_f64(v: &Value) -> Option<f64> {
    if v.is_boolean() {
        return None;
    }
    v.as_f64().filter(|n| n.is_finite())
}

fn as_u64(v: Option<&Value>) -> u64 {
    let Some(v) = v else { return 0 };
    if v.is_boolean() {
        return 0;
    }
    if let Some(u) = v.as_u64() {
        return u;
    }
    if let Some(i) = v.as_i64() {
        return i.max(0) as u64;
    }
    if let Some(s) = v.as_str()
        && let Ok(parsed) = s.trim().parse::<u64>()
    {
        return parsed;
    }
    0
}
