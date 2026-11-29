use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone, Utc};
use serde_json::Value;

use crate::config::{DataPaths, atomic_write};
use crate::loaders::project::resolve_project_name;
use crate::models::{ProviderId, ProviderQuotaRaw, RawQuotaSlot, UsageEntry};

static MUSE_PROBE_LOCK: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

pub fn is_installed(paths: &DataPaths) -> bool {
    paths.muse_sessions_dir.is_dir() || find_muse_binary().is_some()
}

pub fn find_muse_binary() -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let p = dir.join("muse");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub fn load_quota(
    paths: &DataPaths,
    now: DateTime<Utc>,
    allow_cli_probe: bool,
) -> ProviderQuotaRaw {
    let cache_path = paths.cache_dir.join("muse_quota.json");
    let legacy_path = paths.legacy_usage_dir.join("muse_quota.json");
    let now_ts = now.timestamp();

    let mut cached = read_muse_cache(&cache_path, now_ts)
        .or_else(|| read_muse_cache(&legacy_path, now_ts));

    let stale = cached
        .as_ref()
        .and_then(|c| c.updated_at)
        .is_none_or(|dt| (now - dt).num_seconds() > 300);

    if allow_cli_probe
        && stale
        && let Some(bin) = find_muse_binary()
    {
        spawn_muse_usage_probe(bin, cache_path, paths.clone());
    }

    if let Some(raw) = cached.take() {
        return raw;
    }

    ProviderQuotaRaw {
        available: false,
        reason: Some("no_data".to_string()),
        data_source: "none".to_string(),
        ..Default::default()
    }
}

fn read_muse_cache(path: &Path, now_ts: i64) -> Option<ProviderQuotaRaw> {
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let obj = val.as_object()?;
    let observed = obj
        .get("observed_at")
        .or_else(|| obj.get("checked_at"))
        .and_then(Value::as_f64)?;
    let parse_win = |w: Option<&Value>| -> Option<RawQuotaSlot> {
        let wobj = w?.as_object()?;
        let pct = wobj.get("used_percent")?.as_f64()?;
        let reset = wobj.get("resets_at")?.as_f64()? as i64;
        let expired = reset < now_ts;
        Some(RawQuotaSlot {
            used_percent: Some(if expired { 0.0 } else { pct.clamp(0.0, 100.0) }),
            resets_at: Some(reset),
            window_minutes: None,
            reset_done: expired,
        })
    };
    let session = parse_win(obj.get("window"));
    let weekly = parse_win(obj.get("weekly"));
    if session.is_none() && weekly.is_none() {
        return None;
    }
    Some(ProviderQuotaRaw {
        available: true,
        session,
        weekly,
        updated_at: Utc.timestamp_opt(observed as i64, 0).single(),
        data_source: "muse-cache".to_string(),
        ..Default::default()
    })
}

fn spawn_muse_usage_probe(bin: PathBuf, cache_path: PathBuf, paths: DataPaths) {
    let lock = MUSE_PROBE_LOCK.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        if let Some(last) = *guard
            && last.elapsed() < Duration::from_secs(300)
        {
            return;
        }
        *guard = Some(Instant::now());
    }
    std::thread::spawn(move || {
        // Model-free `muse usage --json` only; never runs paid `muse exec`.
        let Ok(out) = Command::new(bin)
            .args(["usage", "--json"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return;
        };
        if !out.status.success() {
            return;
        }
        let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) else {
            return;
        };
        let Some(allowance) = val.get("allowance").and_then(Value::as_object) else {
            return;
        };
        let now_s = Utc::now().timestamp() as f64;
        let obs_s = allowance
            .get("asOfMs")
            .or_else(|| allowance.get("observedAtMs"))
            .and_then(Value::as_f64)
            .map(|ms| ms / 1000.0)
            .unwrap_or(now_s);
        let extract = |k: &str| -> Option<Value> {
            let w = allowance.get(k)?.as_object()?;
            Some(serde_json::json!({
                "used_percent": w.get("usedPercent")?.as_f64()?,
                "resets_at": w.get("resetsAtMs")?.as_f64()? / 1000.0,
            }))
        };
        if let (Some(win), Some(wk)) = (extract("window"), extract("weekly")) {
            let payload = serde_json::json!({
                "checked_at": now_s,
                "observed_at": obs_s,
                "window": win,
                "weekly": wk,
            });
            if let Ok(bytes) = serde_json::to_vec(&payload) {
                let _ = atomic_write(&cache_path, &bytes);
                crate::config::notify_running_bar(&paths);
            }
        }
    });
}

pub fn collect_muse_session_files(paths: &DataPaths) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_session_jsonl(&paths.muse_sessions_dir, &mut out, 0);
    out
}

fn collect_session_jsonl(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 5 || !dir.is_dir() {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_session_jsonl(&p, out, depth + 1);
        } else if p.file_name().and_then(|n| n.to_str()) == Some("session.jsonl") {
            out.push(p);
        }
    }
}

pub fn parse_muse_session_file(path: &Path) -> Vec<UsageEntry> {
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let session_id = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("muse")
        .to_string();
    let reader = BufReader::new(file);
    let mut workspace = String::new();
    let mut route_cwd = String::new();
    let mut entries = Vec::new();

    for line_res in reader.lines() {
        let Ok(line) = line_res else { break };
        if !line.contains("model_completed")
            && !line.contains("automated_review_completed")
            && !line.contains("runtime.session.metadata")
            && !line.contains("runtime.session.route_facts")
        {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let mut records = vec![val.clone()];
        if let Some(children) = val.get("children").and_then(Value::as_array) {
            for ch in children {
                if let Some(rj) = ch.get("record_json").and_then(Value::as_str)
                    && let Ok(nested) = serde_json::from_str::<Value>(rj)
                {
                    records.push(nested);
                }
            }
        }
        for item in records {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let Some(payload) = obj.get("payload").and_then(Value::as_object) else {
                continue;
            };
            if let Some(rec_data) = payload.get("record").and_then(Value::as_object) {
                match obj.get("payload_type").and_then(Value::as_str) {
                    Some("runtime.session.metadata") => {
                        if let Some(w) = rec_data.get("workspace_root").and_then(Value::as_str)
                            && !w.is_empty()
                        {
                            workspace = w.to_string();
                        }
                    }
                    Some("runtime.session.route_facts") => {
                        if let Some(c) = rec_data.get("cwd").and_then(Value::as_str)
                            && !c.is_empty()
                        {
                            route_cwd = c.to_string();
                        }
                    }
                    _ => {}
                }
            }
            if obj.get("payload_type").and_then(Value::as_str) != Some("runtime.session") {
                continue;
            }
            let Some(ev) = payload.get("event").and_then(Value::as_object) else {
                continue;
            };
            let kind = ev.get("kind").and_then(Value::as_str);
            let pkind = payload.get("kind").and_then(Value::as_str);
            let is_run = pkind == Some("run") && kind == Some("model_completed");
            let is_rev = pkind == Some("approval") && kind == Some("automated_review_completed");
            if !is_run && !is_rev {
                continue;
            }
            let Some(rec_id) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(micros) = obj.get("recorded_at").and_then(Value::as_i64) else {
                continue;
            };
            let Some(usage) = ev.get("usage").and_then(Value::as_object) else {
                continue;
            };
            let model_str = if is_rev {
                ev.get("model")
                    .and_then(|m| m.as_str().or_else(|| m.get("model_id").and_then(Value::as_str)))
            } else {
                ev.get("model").and_then(Value::as_str)
            };
            let Some(model) = model_str.filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(ts) = Utc
                .timestamp_opt(
                    micros.div_euclid(1_000_000),
                    (micros.rem_euclid(1_000_000) * 1000) as u32,
                )
                .single()
            else {
                continue;
            };
            let raw_in = usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
            let out_tok = usage.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
            let cr = usage
                .get("cache_read_tokens")
                .or_else(|| usage.get("cached_input_tokens"))
                .or_else(|| usage.get("cached_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cw = usage
                .get("cache_write_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if cr + cw > raw_in {
                continue;
            }
            entries.push(UsageEntry {
                timestamp: ts,
                provider: ProviderId::Muse,
                session_id: session_id.clone(),
                dedup_key: format!("muse:{}", rec_id),
                model: model.to_string(),
                input_tokens: raw_in - cr - cw,
                output_tokens: out_tok,
                cache_creation_tokens: cw,
                cache_creation_1h_tokens: 0,
                cache_read_tokens: cr,
                thinking_tokens: 0,
                cost_usd: None,
                project: String::new(),
            });
        }
    }

    let proj_root = if !workspace.is_empty() {
        &workspace
    } else {
        &route_cwd
    };
    let project = if proj_root.is_empty() {
        "unknown".to_string()
    } else {
        resolve_project_name(proj_root)
    };
    for e in &mut entries {
        e.project = project.clone();
    }
    entries
}
