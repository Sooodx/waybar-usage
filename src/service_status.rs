use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{DataPaths, atomic_write};
use crate::models::{ProviderId, ServiceHealth};

const CACHE_TTL_SECS: u64 = 300;
const MONITORING_SETTLED_SECS: i64 = 4 * 3600;
const OBSERVED_STALE_SECS: i64 = 24 * 3600;

struct EndpointSpec {
    provider: ProviderId,
    service_name: &'static str,
    components_url: &'static str,
    incidents_url: &'static str,
    watched_components: &'static [&'static str],
    cache_filename: &'static str,
}

const SPECS: &[EndpointSpec] = &[
    EndpointSpec {
        provider: ProviderId::Claude,
        service_name: "Claude",
        components_url: "https://status.claude.com/api/v2/components.json",
        incidents_url: "https://status.claude.com/api/v2/incidents.json",
        watched_components: &["Claude Code", "Claude API (api.anthropic.com)"],
        cache_filename: "anthropic_status_cache.json",
    },
    EndpointSpec {
        provider: ProviderId::Codex,
        service_name: "Codex",
        components_url: "https://status.openai.com/api/v2/components.json",
        incidents_url: "https://status.openai.com/api/v2/incidents.json",
        watched_components: &["Codex API"],
        cache_filename: "openai_status_cache.json",
    },
];

#[derive(Debug, Default, Serialize, Deserialize)]
struct AlertSeenEntry {
    status: String,
    first_seen_ts: i64,
}

static FETCH_GATE: OnceLock<Mutex<HashMap<&'static str, Instant>>> = OnceLock::new();

pub fn load_service_statuses(
    paths: &DataPaths,
    allow_network: bool,
    mock: bool,
) -> Vec<ServiceHealth> {
    if mock {
        return Vec::new();
    }
    let mut out = Vec::new();
    for spec in SPECS {
        let cache_path = paths.cache_dir.join(spec.cache_filename);
        let fresh = fs::metadata(&cache_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age < Duration::from_secs(CACHE_TTL_SECS));

        if allow_network && !fresh {
            spawn_status_fetch(spec, cache_path.clone(), paths.clone());
        }

        if let Ok(raw) = fs::read_to_string(&cache_path)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(health) = evaluate_status_payload(spec, &val, paths)
        {
            out.push(health);
        }
    }
    out
}

pub fn refresh_blocking(paths: &DataPaths) {
    for spec in SPECS {
        let cache_path = paths.cache_dir.join(spec.cache_filename);
        fetch_into_cache(spec, &cache_path);
    }
}

fn spawn_status_fetch(spec: &'static EndpointSpec, cache_path: PathBuf, paths: DataPaths) {
    let gate = FETCH_GATE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut map) = gate.lock() {
        if let Some(prev) = map.get(spec.service_name)
            && prev.elapsed() < Duration::from_secs(60)
        {
            return;
        }
        map.insert(spec.service_name, Instant::now());
    }
    std::thread::spawn(move || {
        if fetch_into_cache(spec, &cache_path) {
            crate::config::notify_running_bar(&paths);
        }
    });
}

fn fetch_into_cache(spec: &EndpointSpec, cache_path: &PathBuf) -> bool {
    let Ok(resp) = ureq::get(spec.components_url)
        .set("User-Agent", "waybar-usage/0.1")
        .timeout(Duration::from_secs(10))
        .call()
    else {
        return false;
    };
    let Ok(mut payload) = resp.into_json::<Value>() else {
        return false;
    };
    let (worst, abnormal) = worst_component_status(spec, &payload);
    if abnormal
        && worst == "degraded_performance"
        && let Ok(inc_resp) = ureq::get(spec.incidents_url)
            .set("User-Agent", "waybar-usage/0.1")
            .timeout(Duration::from_secs(10))
            .call()
        && let Ok(inc_val) = inc_resp.into_json::<Value>()
        && let Some(arr) = inc_val.get("incidents").and_then(Value::as_array)
    {
        let open: Vec<Value> = arr
            .iter()
            .filter(|inc| {
                let st = inc.get("status").and_then(Value::as_str).unwrap_or("");
                st != "resolved" && st != "postmortem"
            })
            .cloned()
            .collect();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("incidents".to_string(), Value::Array(open));
        }
    }
    if let Ok(bytes) = serde_json::to_vec(&payload) {
        return atomic_write(cache_path, &bytes).is_ok();
    }
    false
}

fn severity_rank(status: &str) -> Option<u8> {
    match status {
        "operational" => Some(0),
        "degraded_performance" => Some(1),
        "partial_outage" => Some(2),
        "major_outage" => Some(3),
        _ => None,
    }
}

fn worst_component_status(spec: &EndpointSpec, payload: &Value) -> (String, bool) {
    let Some(comps) = payload.get("components").and_then(Value::as_array) else {
        return ("unknown".into(), false);
    };
    let mut map: HashMap<&str, &str> = HashMap::new();
    for c in comps {
        if let (Some(n), Some(s)) = (
            c.get("name").and_then(Value::as_str),
            c.get("status").and_then(Value::as_str),
        ) {
            map.insert(n, s);
        }
    }
    let mut worst_rank = 0u8;
    let mut worst_name = "operational";
    for &watched in spec.watched_components {
        let Some(&st) = map.get(watched) else {
            return ("unknown".into(), false);
        };
        let Some(r) = severity_rank(st) else {
            return ("unknown".into(), false);
        };
        if r > worst_rank {
            worst_rank = r;
            worst_name = st;
        }
    }
    (worst_name.to_string(), worst_rank > 0)
}

fn evaluate_status_payload(
    spec: &EndpointSpec,
    payload: &Value,
    paths: &DataPaths,
) -> Option<ServiceHealth> {
    let (status, mut abnormal) = worst_component_status(spec, payload);
    if status == "unknown" {
        return None;
    }

    let seen_stale = record_and_check_stale(paths, spec.service_name, &status);
    if abnormal && status == "degraded_performance" {
        if let Some(incidents) = payload.get("incidents").and_then(Value::as_array) {
            let any_active = incidents.iter().any(|i| {
                matches!(
                    i.get("status").and_then(Value::as_str),
                    Some("investigating" | "identified")
                )
            });
            if !any_active && !incidents.is_empty() {
                let all_monitoring = incidents
                    .iter()
                    .all(|i| i.get("status").and_then(Value::as_str) == Some("monitoring"));
                if all_monitoring {
                    let latest_upd = incidents
                        .iter()
                        .filter_map(|i| i.get("updated_at").and_then(Value::as_str))
                        .filter_map(|s| DateTime::parse_from_rfc3339(s).ok())
                        .map(|d| d.with_timezone(&Utc))
                        .max();
                    if let Some(upd) = latest_upd
                        && (Utc::now() - upd).num_seconds() > MONITORING_SETTLED_SECS
                    {
                        abnormal = false;
                    }
                }
            }
        }
        if seen_stale {
            abnormal = false;
        }
    }

    Some(ServiceHealth {
        provider: spec.provider,
        service_name: spec.service_name.to_string(),
        description: format!("{}: {}", spec.service_name, status),
        status,
        is_abnormal: abnormal,
    })
}

fn record_and_check_stale(paths: &DataPaths, service: &str, status: &str) -> bool {
    let state_path = paths.cache_dir.join("service_alert_state.json");
    let mut map: HashMap<String, AlertSeenEntry> = fs::read_to_string(&state_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let now_ts = Utc::now().timestamp();
    if let Some(prev) = map.get(service)
        && prev.status == status
    {
        return now_ts - prev.first_seen_ts > OBSERVED_STALE_SECS;
    }
    map.insert(
        service.to_string(),
        AlertSeenEntry {
            status: status.to_string(),
            first_seen_ts: now_ts,
        },
    );
    if let Ok(bytes) = serde_json::to_vec(&map) {
        let _ = atomic_write(&state_path, &bytes);
    }
    false
}
