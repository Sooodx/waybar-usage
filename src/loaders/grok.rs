use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::config::DataPaths;
use crate::loaders::project::resolve_project_name;
use crate::models::{ProviderId, ProviderQuotaRaw, RawQuotaSlot, UsageEntry};

const MAX_TAIL_BYTES: u64 = 4 * 1024 * 1024;
const MAX_HISTORY_BYTES: u64 = 8 * 1024 * 1024;

pub fn is_installed(paths: &DataPaths) -> bool {
    paths.grok_dir.is_dir() || which_in_path("grok")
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
    let log_path = paths.grok_dir.join("logs").join("unified.jsonl");
    if !log_path.is_file() {
        return ProviderQuotaRaw {
            available: false,
            reason: Some("no_data".to_string()),
            data_source: "none".to_string(),
            ..Default::default()
        };
    }

    let Ok(mut file) = fs::File::open(&log_path) else {
        return ProviderQuotaRaw::default();
    };
    let Ok(size) = file.seek(SeekFrom::End(0)) else {
        return ProviderQuotaRaw::default();
    };
    let start = size.saturating_sub(MAX_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return ProviderQuotaRaw::default();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return ProviderQuotaRaw::default();
    }

    for line in buf.split(|&b| b == b'\n').rev().take(10_000) {
        if line.is_empty() || !twoway_contains(line, b"billing: fetched credits config") {
            continue;
        }
        let Ok(val) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let Some(obj) = val.as_object() else { continue };
        if obj.get("msg").and_then(Value::as_str) != Some("billing: fetched credits config") {
            continue;
        }
        let Some(ts_str) = obj.get("ts").and_then(Value::as_str) else {
            continue;
        };
        let Ok(fetched_at) = DateTime::parse_from_rfc3339(ts_str) else {
            continue;
        };
        let Some(ctx) = obj.get("ctx").and_then(Value::as_object) else {
            continue;
        };
        let Some(cfg) = ctx.get("config").and_then(Value::as_object) else {
            continue;
        };
        let used_pct = cfg
            .get("creditUsagePercent")
            .and_then(|v| (!v.is_boolean()).then(|| v.as_f64()).flatten())
            .unwrap_or(0.0);
        if !used_pct.is_finite() || !(0.0..=100.0).contains(&used_pct) {
            continue;
        }
        let Some(end_str) = cfg
            .get("currentPeriod")
            .and_then(Value::as_object)
            .and_then(|p| p.get("end"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Ok(period_end) = DateTime::parse_from_rfc3339(end_str) else {
            continue;
        };
        let period_end_utc = period_end.with_timezone(&Utc);
        if period_end_utc < now {
            // Latest snapshot belongs to an already-ended week
            break;
        }
        let tier = ctx
            .get("subscriptionTier")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);

        return ProviderQuotaRaw {
            available: true,
            session: None,
            weekly: Some(RawQuotaSlot {
                used_percent: Some(used_pct),
                resets_at: Some(period_end_utc.timestamp()),
                window_minutes: Some(10_080.0),
                reset_done: false,
            }),
            updated_at: Some(fetched_at.with_timezone(&Utc)),
            data_source: "grok-log".to_string(),
            badge: tier,
            ..Default::default()
        };
    }

    ProviderQuotaRaw {
        available: false,
        reason: Some("no_data".to_string()),
        data_source: "none".to_string(),
        ..Default::default()
    }
}

pub fn load_entries(paths: &DataPaths) -> Vec<UsageEntry> {
    let log_path = paths.grok_dir.join("logs").join("unified.jsonl");
    if !log_path.is_file() {
        return Vec::new();
    }
    let default_model = read_grok_default_model(&paths.grok_dir.join("config.toml"));

    let Ok(mut file) = fs::File::open(&log_path) else {
        return Vec::new();
    };
    let Ok(size) = file.seek(SeekFrom::End(0)) else {
        return Vec::new();
    };
    let start = size.saturating_sub(MAX_HISTORY_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }

    let mut lines_iter = buf.split(|&b| b == b'\n');
    if start > 0 {
        let _ = lines_iter.next(); // discard partial first line
    }

    let mut last_model: HashMap<String, String> = HashMap::new();
    let mut last_cwd: HashMap<String, String> = HashMap::new();
    let mut entries = Vec::new();

    for line in lines_iter.take(50_000) {
        if line.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let Some(obj) = val.as_object() else { continue };
        let Some(msg) = obj.get("msg").and_then(Value::as_str) else {
            continue;
        };
        let Some(sid) = obj.get("sid").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(ctx) = obj.get("ctx").and_then(Value::as_object) else {
            continue;
        };

        match msg {
            "model changed" => {
                if let Some(m) = ctx.get("model").and_then(Value::as_str).filter(|s| !s.is_empty())
                {
                    last_model.insert(sid.to_string(), m.to_string());
                }
            }
            "session created" => {
                if let Some(cwd) = ctx.get("cwd").and_then(Value::as_str) {
                    last_cwd.insert(sid.to_string(), cwd.to_string());
                }
            }
            "shell.turn.inference_done" => {
                let Some(ts_str) = obj.get("ts").and_then(Value::as_str) else {
                    continue;
                };
                let Ok(ts) = DateTime::parse_from_rfc3339(ts_str) else {
                    continue;
                };
                let Some(loop_idx) = ctx.get("loop_index").and_then(Value::as_i64) else {
                    continue;
                };
                let prompt = ctx.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
                let cached = ctx
                    .get("cached_prompt_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let out_tok = ctx
                    .get("completion_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let in_tok = prompt.saturating_sub(cached);
                if in_tok + out_tok + cached == 0 {
                    continue;
                }
                let model = last_model
                    .get(sid)
                    .cloned()
                    .unwrap_or_else(|| default_model.clone());
                let project = last_cwd
                    .get(sid)
                    .filter(|s| !s.is_empty())
                    .map(|c| resolve_project_name(c))
                    .unwrap_or_else(|| "unknown".to_string());

                entries.push(UsageEntry {
                    timestamp: ts.with_timezone(&Utc),
                    provider: ProviderId::Grok,
                    session_id: sid.to_string(),
                    dedup_key: format!("grok:{}:{}", sid, loop_idx),
                    model,
                    input_tokens: in_tok,
                    output_tokens: out_tok,
                    cache_creation_tokens: 0,
                    cache_creation_1h_tokens: 0,
                    cache_read_tokens: cached,
                    thinking_tokens: 0,
                    cost_usd: None,
                    project,
                });
            }
            _ => {}
        }
    }
    entries
}

fn read_grok_default_model(config_path: &Path) -> String {
    let Ok(raw) = fs::read_to_string(config_path) else {
        return "grok-4".to_string();
    };
    let Ok(parsed) = raw.parse::<toml::Table>() else {
        return "grok-4".to_string();
    };
    parsed
        .get("models")
        .and_then(toml::Value::as_table)
        .and_then(|m| m.get("default"))
        .and_then(toml::Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("grok-4")
        .to_string()
}

fn twoway_contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}
