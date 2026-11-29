use std::collections::HashMap;
use std::fs;

use chrono::{DateTime, Duration, Local, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{AppConfig, DataPaths, atomic_write};
use crate::hook::is_claude_hook_installed;
use crate::i18n::{
    format_burn_warning, format_percent_remaining, format_reset_in, format_stale_age, tr,
};
use crate::loaders::{is_provider_installed, load_all_history_entries, load_all_quotas};
use crate::models::{
    ActivityLevel, DashboardState, PeriodSummary, ProjectRankRow, ProjectWindows,
    ProviderCardView, ProviderId, QuotaRowView, QuotaSeverity, RawQuotaSlot, UsageEntry,
    format_whole_remaining, remaining_percent_from_used,
};
use crate::pricing::PricingEngine;
use crate::service_status::load_service_statuses;

const ROLLING_WINDOW_SECS: f64 = 3600.0;
const SESSION_FORECAST_WINDOW_SECS: f64 = 600.0;
const SESSION_MIN_SPAN_SECS: f64 = 300.0;
const WEEKLY_FORECAST_WINDOW_SECS: f64 = 1800.0;
const WEEKLY_MIN_SPAN_SECS: f64 = 1800.0;
const MIN_FORECAST_SAMPLES: usize = 5;
const RESET_DROP_PERCENT: f64 = 5.0;
const WARNING_PERCENT_FLOOR: f64 = 50.0;
const WEEKLY_WINDOW_SECS: f64 = 7.0 * 86_400.0;
const URGENT_WARNING_SECS: f64 = 3600.0;
const WEEKLY_AVG_RATIO: f64 = 0.8;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct BurnSample {
    pub ts: f64,
    pub pct: f64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct BurnRateStore {
    pub series: HashMap<String, Vec<BurnSample>>,
}

impl BurnRateStore {
    pub fn load(paths: &DataPaths) -> Self {
        let p = paths.cache_dir.join("burn_samples.json");
        fs::read_to_string(&p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, paths: &DataPaths) {
        let p = paths.cache_dir.join("burn_samples.json");
        if let Ok(bytes) = serde_json::to_vec(self) {
            let _ = atomic_write(&p, &bytes);
        }
    }

    pub fn record(&mut self, key: &str, now_ts: f64, pct: f64) {
        let vec = self.series.entry(key.to_string()).or_default();
        if let Some(last) = vec.last() {
            if (last.pct - pct) > RESET_DROP_PERCENT {
                vec.clear();
            } else if (now_ts - last.ts).abs() < 1.0 && (last.pct - pct).abs() < 0.01 {
                return;
            }
        }
        vec.push(BurnSample { ts: now_ts, pct });
        let cutoff = now_ts - ROLLING_WINDOW_SECS;
        vec.retain(|s| s.ts >= cutoff);
    }

    pub fn forecast_seconds(
        &self,
        key: &str,
        window_secs: f64,
        min_span_secs: f64,
    ) -> Option<f64> {
        let vec = self.series.get(key)?;
        if vec.len() < MIN_FORECAST_SAMPLES {
            return None;
        }
        let latest = vec.last()?;
        let cutoff = latest.ts - window_secs;
        let selected: Vec<&BurnSample> = vec.iter().filter(|s| s.ts >= cutoff).collect();
        if selected.len() < MIN_FORECAST_SAMPLES {
            return None;
        }
        let first = selected.first()?;
        let elapsed = latest.ts - first.ts;
        if elapsed < min_span_secs || elapsed <= 0.0 {
            return None;
        }
        let slope = (latest.pct - first.pct) / elapsed;
        if slope <= 0.0 {
            return None;
        }
        let remaining = (100.0 - latest.pct).max(0.0);
        Some(remaining / slope)
    }
}

pub fn assess_weekly_warning(
    pct: f64,
    reset_secs: f64,
    window_secs: f64,
    forecast_secs: Option<f64>,
    max_warn_secs: f64,
) -> Option<f64> {
    let forecast = forecast_secs?;
    if !(pct >= WARNING_PERCENT_FLOOR && forecast > 0.0 && forecast < reset_secs) {
        return None;
    }
    if forecast <= URGENT_WARNING_SECS {
        return Some(forecast);
    }
    if window_secs > 0.0
        && reset_secs > 0.0
        && reset_secs <= window_secs
        && pct > 0.0
        && forecast < max_warn_secs
    {
        let elapsed = window_secs - reset_secs;
        let avg_secs = (100.0 - pct) * elapsed / pct;
        if elapsed > 0.0 && avg_secs < reset_secs * WEEKLY_AVG_RATIO {
            return Some(avg_secs);
        }
    }
    None
}

pub fn build_dashboard_state(
    paths: &DataPaths,
    cfg: &AppConfig,
    allow_network: bool,
    mock: bool,
) -> DashboardState {
    let now = Utc::now();
    let now_ts = now.timestamp();
    let lang = cfg.resolved_language();

    let raw_quotas = load_all_quotas(paths, "gemini", now, allow_network, mock);
    let entries = load_all_history_entries(paths, mock);
    let mut pricing = PricingEngine::load(paths, allow_network && !mock);
    let mut burn_store = BurnRateStore::load(paths);

    let services = if cfg.service_alerts_enabled {
        load_service_statuses(paths, allow_network, mock)
    } else {
        Vec::new()
    };

    let abnormal_providers: Vec<ProviderId> = services
        .iter()
        .filter(|s| s.is_abnormal)
        .map(|s| s.provider)
        .collect();

    let mut cards = Vec::new();
    for &provider in &cfg.card_order {
        let installed = mock || is_provider_installed(provider, paths);
        let raw = raw_quotas.get(&provider).cloned().unwrap_or_default();

        // Auto-hide Grok and Muse if neither installed nor carrying data (matching aqua5230/usage)
        let auto_uninstalled_hide =
            matches!(provider, ProviderId::Grok | ProviderId::Muse) && !installed && !raw.available;
        let hidden = cfg.is_hidden(provider) || auto_uninstalled_hide;

        let scope = raw.active_pool.as_deref().unwrap_or("default");
        let s_key = format!("{}:session:{}", provider.key(), scope);
        let w_key = format!("{}:weekly:{}", provider.key(), scope);

        let sample_ts = raw
            .updated_at
            .map(|u| u.timestamp() as f64)
            .unwrap_or(now_ts as f64);
        if let Some(s) = &raw.session
            && let Some(p) = s.used_percent
        {
            burn_store.record(&s_key, sample_ts, p);
        }
        if let Some(w) = &raw.weekly
            && let Some(p) = w.used_percent
        {
            burn_store.record(&w_key, sample_ts, p);
        }

        let session_row = build_slot_view(
            provider,
            true,
            raw.session.as_ref(),
            &lang,
            now_ts,
            burn_store.forecast_seconds(&s_key, SESSION_FORECAST_WINDOW_SECS, SESSION_MIN_SPAN_SECS),
            &raw.data_source,
        );
        let weekly_row = build_slot_view(
            provider,
            false,
            raw.weekly.as_ref(),
            &lang,
            now_ts,
            burn_store.forecast_seconds(&w_key, WEEKLY_FORECAST_WINDOW_SECS, WEEKLY_MIN_SPAN_SECS),
            &raw.data_source,
        );

        let stale_text = raw
            .updated_at
            .and_then(|u| format_stale_age(&lang, now_ts - u.timestamp()));

        let pool_label = None;

        cards.push(ProviderCardView {
            provider,
            available: raw.available,
            hidden,
            installed,
            session: session_row,
            weekly: weekly_row,
            stale_text,
            badge: raw.badge,
            active_pool: raw.active_pool,
            pool_label,
            available_pools: raw.available_pools,
            needs_hook_setup: raw.needs_hook_setup,
            service_abnormal: abnormal_providers.contains(&provider),
        });
    }

    if !mock {
        burn_store.save(paths);
    }

    let (today, yesterday, projects) = aggregate_history(&entries, &mut pricing, now);
    let (activity_level, rate_tokens_per_min) = compute_activity_level(&entries, now);
    let claude_hook_installed = is_claude_hook_installed(paths);

    let any_available = cards.iter().any(|c| c.available);
    let status_hint = if !claude_hook_installed && paths.claude_dir.is_dir() && !mock {
        tr(&lang, "status_hook_hint").to_string()
    } else if any_available {
        tr(&lang, "status_synced").to_string()
    } else {
        tr(&lang, "status_no_data").to_string()
    };

    let service_alerts = services
        .into_iter()
        .filter(|s| s.is_abnormal && !cfg.is_hidden(s.provider))
        .collect();

    DashboardState {
        generated_at: now,
        language: lang,
        cards,
        today,
        yesterday,
        projects,
        activity_level,
        rate_tokens_per_min,
        service_alerts,
        claude_hook_installed,
        status_hint,
    }
}

fn build_slot_view(
    provider: ProviderId,
    is_session: bool,
    slot: Option<&RawQuotaSlot>,
    lang: &str,
    now_ts: i64,
    forecast_secs: Option<f64>,
    data_source: &str,
) -> Option<QuotaRowView> {
    // Grok only has weekly quota
    if provider == ProviderId::Grok && is_session {
        return None;
    }

    let default_title = if is_session {
        tr(lang, "session_label")
    } else {
        tr(lang, "weekly_label")
    };

    let Some(slot) = slot else {
        let missing_text = if provider == ProviderId::Agy && data_source == "agy-cache" {
            tr(lang, "agy_window_not_reported")
        } else {
            tr(lang, "reset_placeholder")
        };
        return Some(QuotaRowView {
            title: default_title.to_string(),
            raw_percent: None,
            display_percent: None,
            percent_text: "--".to_string(),
            reset_text: missing_text.to_string(),
            resets_at: None,
            reset_done: false,
            available: false,
            severity: QuotaSeverity::Normal,
            burn_warning: false,
            empty_in_secs: None,
        });
    };

    let title = match slot.window_minutes {
        Some(m) if m <= 600.0 => tr(lang, "session_label").to_string(),
        Some(m) if m <= 20_160.0 => tr(lang, "weekly_label").to_string(),
        Some(_) => tr(lang, "monthly_label").to_string(),
        None => default_title.to_string(),
    };

    let Some(pct) = slot.used_percent else {
        return Some(QuotaRowView {
            title,
            raw_percent: None,
            display_percent: None,
            percent_text: "--".to_string(),
            reset_text: tr(lang, "reset_placeholder").to_string(),
            resets_at: None,
            reset_done: false,
            available: false,
            severity: QuotaSeverity::Normal,
            burn_warning: false,
            empty_in_secs: None,
        });
    };

    let allow_unknown_reset = is_session || data_source == "claude-desktop" || data_source == "agy-cache";
    if slot.resets_at.is_none() && !slot.reset_done && !allow_unknown_reset {
        return Some(QuotaRowView {
            title,
            raw_percent: None,
            display_percent: None,
            percent_text: "--".to_string(),
            reset_text: tr(lang, "reset_placeholder").to_string(),
            resets_at: None,
            reset_done: false,
            available: false,
            severity: QuotaSeverity::Normal,
            burn_warning: false,
            empty_in_secs: None,
        });
    }

    let time_to_reset = slot.resets_at.map(|r| (r - now_ts) as f64);
    let reset_done = slot.reset_done || time_to_reset.is_some_and(|t| t <= 0.0);
    let display_pct = if reset_done { 0.0 } else { pct.clamp(0.0, 100.0) };

    let mut burn_warning = false;
    let mut empty_in_secs = None;
    let reset_text = if reset_done {
        tr(lang, "reset_done").to_string()
    } else if let Some(rem) = time_to_reset {
        if rem < 60.0 {
            tr(lang, "reset_imminent").to_string()
        } else {
            let warn_secs = if is_session {
                forecast_secs.filter(|&f| {
                    f > 0.0 && f < rem && display_pct >= WARNING_PERCENT_FLOOR
                })
            } else {
                let win_secs = slot
                    .window_minutes
                    .map(|m| m * 60.0)
                    .unwrap_or(WEEKLY_WINDOW_SECS);
                assess_weekly_warning(display_pct, rem, win_secs, forecast_secs, 86_400.0)
            };
            if let Some(ws) = warn_secs {
                burn_warning = true;
                empty_in_secs = Some(ws);
                format_burn_warning(lang, ws, rem)
            } else {
                format_reset_in(lang, rem)
            }
        }
    } else if display_pct <= 0.0 {
        tr(lang, "quota_full").to_string()
    } else {
        tr(lang, "reset_placeholder").to_string()
    };

    let rem_pct = remaining_percent_from_used(display_pct);
    let whole_rem = format_whole_remaining(rem_pct);
    Some(QuotaRowView {
        title,
        raw_percent: Some(pct),
        display_percent: Some(display_pct),
        percent_text: format_percent_remaining(lang, &whole_rem),
        reset_text,
        resets_at: slot.resets_at,
        reset_done,
        available: true,
        severity: QuotaSeverity::from_percent(Some(display_pct)),
        burn_warning,
        empty_in_secs,
    })
}

fn aggregate_history(
    entries: &[UsageEntry],
    pricing: &mut PricingEngine,
    now: DateTime<Utc>,
) -> (PeriodSummary, PeriodSummary, ProjectWindows) {
    let local_now = now.with_timezone(&Local);
    let today_date = local_now.date_naive();
    let yesterday_date = today_date.pred_opt().unwrap_or(today_date);

    let today_start = Local
        .from_local_datetime(&today_date.and_hms_opt(0, 0, 0).unwrap())
        .earliest()
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or(now - Duration::hours(24));
    let tomorrow_start = today_start + Duration::hours(24);
    let yesterday_start = Local
        .from_local_datetime(&yesterday_date.and_hms_opt(0, 0, 0).unwrap())
        .earliest()
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or(today_start - Duration::hours(24));

    let cutoff_7d = now - Duration::hours(168);
    let cutoff_30d = now - Duration::hours(720);

    let mut today_tokens = 0u64;
    let mut today_cost = 0.0f64;
    let mut today_by_prov: HashMap<ProviderId, (u64, f64)> = HashMap::new();

    let mut yday_tokens = 0u64;
    let mut yday_cost = 0.0f64;
    let mut yday_by_prov: HashMap<ProviderId, (u64, f64)> = HashMap::new();

    let mut p_1d: HashMap<String, (u64, f64)> = HashMap::new();
    let mut p_yday: HashMap<String, (u64, f64)> = HashMap::new();
    let mut p_7d: HashMap<String, (u64, f64)> = HashMap::new();
    let mut p_30d: HashMap<String, (u64, f64)> = HashMap::new();
    let mut p_all: HashMap<String, (u64, f64)> = HashMap::new();

    let add_proj = |map: &mut HashMap<String, (u64, f64)>, name: &str, tok: u64, cost: f64| {
        if name.is_empty() || name == "unknown" {
            return;
        }
        let e = map.entry(name.to_string()).or_insert((0, 0.0));
        e.0 += tok;
        e.1 += cost;
    };

    for entry in entries {
        let tok = entry.total_tokens();
        let cost = pricing.calculate_cost(entry);

        add_proj(&mut p_all, &entry.project, tok, cost);
        if entry.timestamp >= cutoff_30d {
            add_proj(&mut p_30d, &entry.project, tok, cost);
        }
        if entry.timestamp >= cutoff_7d {
            add_proj(&mut p_7d, &entry.project, tok, cost);
        }
        if entry.timestamp >= today_start && entry.timestamp < tomorrow_start {
            today_tokens += tok;
            today_cost += cost;
            let bp = today_by_prov.entry(entry.provider).or_insert((0, 0.0));
            bp.0 += tok;
            bp.1 += cost;
            add_proj(&mut p_1d, &entry.project, tok, cost);
        } else if entry.timestamp >= yesterday_start && entry.timestamp < today_start {
            yday_tokens += tok;
            yday_cost += cost;
            let bp = yday_by_prov.entry(entry.provider).or_insert((0, 0.0));
            bp.0 += tok;
            bp.1 += cost;
            add_proj(&mut p_yday, &entry.project, tok, cost);
        }
    }

    let sort_prov = |map: HashMap<ProviderId, (u64, f64)>| -> Vec<(ProviderId, u64, f64)> {
        let mut v: Vec<_> = ProviderId::ALL
            .into_iter()
            .filter_map(|p| map.get(&p).map(|&(t, c)| (p, t, c)))
            .filter(|&(_, t, _)| t > 0)
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        v
    };

    let rank_projects = |map: HashMap<String, (u64, f64)>| -> Vec<ProjectRankRow> {
        let mut vec: Vec<_> = map.into_iter().collect();
        vec.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
        let max_tok = vec.first().map(|x| x.1.0).unwrap_or(1).max(1) as f64;
        vec.into_iter()
            .take(3)
            .map(|(name, (tokens, cost_usd))| ProjectRankRow {
                name,
                tokens,
                cost_usd,
                share_percent: ((tokens as f64 / max_tok) * 100.0).clamp(4.0, 100.0),
            })
            .collect()
    };

    (
        PeriodSummary {
            tokens: today_tokens,
            cost_usd: today_cost,
            by_provider: sort_prov(today_by_prov),
        },
        PeriodSummary {
            tokens: yday_tokens,
            cost_usd: yday_cost,
            by_provider: sort_prov(yday_by_prov),
        },
        ProjectWindows {
            today: rank_projects(p_1d),
            yesterday: rank_projects(p_yday),
            seven_days: rank_projects(p_7d),
            thirty_days: rank_projects(p_30d),
            all_time: rank_projects(p_all),
        },
    )
}

fn compute_activity_level(entries: &[UsageEntry], now: DateTime<Utc>) -> (ActivityLevel, f64) {
    let cutoff_1h = now - Duration::hours(1);
    let recent: Vec<&UsageEntry> = entries.iter().filter(|e| e.timestamp >= cutoff_1h).collect();
    if recent.is_empty() {
        return (ActivityLevel::Idle, 0.0);
    }

    let active_toks: u64 = recent.iter().map(|e| e.active_tokens()).sum();
    let earliest = recent.first().unwrap().timestamp;
    let elapsed_mins = ((now - earliest).num_seconds() as f64 / 60.0).clamp(5.0, 60.0);
    let rate = active_toks as f64 / elapsed_mins;

    // Personal 30d hourly active-token percentiles (p25, p75, p95), fallback to 500 / 2500 / 6000
    let cutoff_30d = now - Duration::hours(720);
    let mut by_hour: HashMap<i64, u64> = HashMap::new();
    for e in entries.iter().filter(|e| e.timestamp >= cutoff_30d) {
        let hour_bucket = e.timestamp.timestamp().div_euclid(3600);
        *by_hour.entry(hour_bucket).or_insert(0) += e.active_tokens();
    }
    let mut hourly_rates: Vec<f64> = by_hour
        .into_values()
        .filter(|&t| t > 0)
        .map(|t| t as f64 / 60.0)
        .collect();

    let (p25, p75, p95) = if hourly_rates.len() >= 24 {
        hourly_rates.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let pick = |q: f64| -> f64 {
            let idx = ((hourly_rates.len() - 1) as f64 * q).round() as usize;
            hourly_rates[idx.min(hourly_rates.len() - 1)]
        };
        (pick(0.25), pick(0.75), pick(0.95))
    } else {
        (500.0, 2500.0, 6000.0)
    };

    let level = if rate < p25 {
        ActivityLevel::Idle
    } else if rate < p75 {
        ActivityLevel::Normal
    } else if rate < p95 {
        ActivityLevel::Active
    } else {
        ActivityLevel::Heavy
    };
    (level, rate)
}

/// Builds `usage status --json` schema_version 1 compatible payload + summary fields.
pub fn build_status_json_payload(state: &DashboardState) -> Value {
    let now_ts = state.generated_at.timestamp();
    let mut agents = serde_json::Map::new();

    for card in &state.cards {
        let win_json = |row: Option<&QuotaRowView>| -> Value {
            let Some(r) = row else {
                return json!({
                    "used_percent": null,
                    "remaining_percent": null,
                    "resets_at": null,
                    "resets_in_seconds": null,
                });
            };
            json!({
                "used_percent": r.display_percent,
                "remaining_percent": r.remaining_percent(),
                "resets_at": r.resets_at,
                "resets_in_seconds": r.resets_at.map(|ts| (ts - now_ts).max(0)),
            })
        };

        agents.insert(
            card.provider.status_key().to_string(),
            json!({
                "available": card.available,
                "hidden": card.hidden,
                "five_hour": win_json(card.session.as_ref()),
                "seven_day": win_json(card.weekly.as_ref()),
                "active_pool": card.active_pool,
                "badge": card.badge,
                "service_abnormal": card.service_abnormal,
            }),
        );
    }

    json!({
        "schema_version": 1,
        "generated_at": state.generated_at.to_rfc3339(),
        "agents": agents,
        "today": {
            "tokens": state.today.tokens,
            "cost_usd": (state.today.cost_usd * 100.0).round() / 100.0,
        },
        "yesterday": {
            "tokens": state.yesterday.tokens,
            "cost_usd": (state.yesterday.cost_usd * 100.0).round() / 100.0,
        },
        "activity_rate_tokens_per_min": state.rate_tokens_per_min.round(),
    })
}
