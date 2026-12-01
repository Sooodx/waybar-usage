use std::collections::HashMap;
use std::fs;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{AppConfig, DataPaths, atomic_write};
use crate::hook::is_claude_hook_installed;
use crate::i18n::{
    format_burn_warning, format_percent_remaining, format_reset_in, format_stale_age, tr,
};
use crate::loaders::{is_provider_installed, load_all_history_entries, load_all_quotas};
use crate::models::{
    AccountQuotaView, ActivityLevel, DashboardState, ModelRankRow, ProviderCardView, ProviderId,
    ProviderQuotaRaw, QuotaRowView, QuotaSeverity, RawQuotaSlot, TokenBreakdown, UsageEntry,
    UsageWindows, WindowUsageSummary, format_whole_remaining, remaining_percent_from_used,
};
use crate::pricing::{PricingEngine, canonicalize_model};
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

    let raw_quotas = load_all_quotas(paths, cfg, &cfg.agy_pool, now, allow_network, mock);
    let entries = load_all_history_entries(paths, cfg, mock);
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
        let installed =
            mock || is_provider_installed(provider, paths) || !cfg.accounts_for(provider).is_empty();
        let mut raw_list = raw_quotas.get(&provider).cloned().unwrap_or_default();
        if raw_list.is_empty() {
            raw_list.push(ProviderQuotaRaw {
                available: false,
                account_id: Some("default".to_string()),
                account_label: Some("Default".to_string()),
                is_active: true,
                ..Default::default()
            });
        }

        let mut accounts: Vec<AccountQuotaView> = Vec::with_capacity(raw_list.len());
        let mut any_available = false;
        let mut needs_hook_setup = false;
        let mut active_pool: Option<String> = None;
        let mut available_pools: Vec<String> = Vec::new();

        for raw in raw_list {
            let account_id = raw
                .account_id
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "default".to_string());
            let label = raw
                .account_label
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| account_id.clone());

            let s_key = format!("{}:{}:session", provider.key(), account_id);
            let w_key = format!("{}:{}:weekly", provider.key(), account_id);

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
                burn_store.forecast_seconds(
                    &s_key,
                    SESSION_FORECAST_WINDOW_SECS,
                    SESSION_MIN_SPAN_SECS,
                ),
                &raw.data_source,
            );
            let weekly_row = build_slot_view(
                provider,
                false,
                raw.weekly.as_ref(),
                &lang,
                now_ts,
                burn_store.forecast_seconds(
                    &w_key,
                    WEEKLY_FORECAST_WINDOW_SECS,
                    WEEKLY_MIN_SPAN_SECS,
                ),
                &raw.data_source,
            );

            let stale_text = raw
                .updated_at
                .and_then(|u| format_stale_age(&lang, now_ts - u.timestamp()));

            if raw.available {
                any_available = true;
            }
            if raw.needs_hook_setup {
                needs_hook_setup = true;
            }
            if active_pool.is_none() && raw.active_pool.is_some() {
                active_pool = raw.active_pool.clone();
            }
            if available_pools.is_empty() && !raw.available_pools.is_empty() {
                available_pools = raw.available_pools.clone();
            }

            accounts.push(AccountQuotaView {
                account_id,
                label,
                is_active: raw.is_active,
                available: raw.available,
                session: session_row,
                weekly: weekly_row,
                badge: raw.badge,
                stale_text,
            });
        }

        // Keep active account first, preserving relative order among non-active accounts
        accounts.sort_by_key(|a| !a.is_active);

        // Auto-hide Grok and Muse if neither installed nor carrying data
        let auto_uninstalled_hide = matches!(provider, ProviderId::Grok | ProviderId::Muse)
            && !installed
            && !any_available;
        let hidden = cfg.is_hidden(provider) || auto_uninstalled_hide;

        cards.push(ProviderCardView {
            provider,
            available: any_available,
            hidden,
            installed,
            accounts,
            active_pool,
            pool_label: None,
            available_pools,
            needs_hook_setup,
            service_abnormal: abnormal_providers.contains(&provider),
        });
    }

    if !mock {
        burn_store.save(paths);
    }

    let windows = aggregate_history(&entries, &mut pricing, now);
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
        windows,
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

    let allow_unknown_reset =
        is_session || data_source == "claude-desktop" || data_source == "agy-cache";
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
    let display_pct = if reset_done {
        0.0
    } else {
        pct.clamp(0.0, 100.0)
    };

    let mut burn_warning = false;
    let mut empty_in_secs = None;
    let reset_text = if reset_done {
        tr(lang, "reset_done").to_string()
    } else if let Some(rem) = time_to_reset {
        if rem < 60.0 {
            tr(lang, "reset_imminent").to_string()
        } else {
            let warn_secs = if is_session {
                forecast_secs
                    .filter(|&f| f > 0.0 && f < rem && display_pct >= WARNING_PERCENT_FLOOR)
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

#[derive(Default)]
struct ModelBucket {
    display_name: String,
    provider: ProviderIdPlaceholder,
    tokens: TokenBreakdown,
    cost_usd: f64,
}

#[derive(Clone, Copy)]
struct ProviderIdPlaceholder(ProviderId);

impl Default for ProviderIdPlaceholder {
    fn default() -> Self {
        Self(ProviderId::Claude)
    }
}

#[derive(Default)]
struct WindowAcc {
    totals: TokenBreakdown,
    cost_usd: f64,
    by_provider: HashMap<ProviderId, (u64, f64)>,
    models: HashMap<String, ModelBucket>,
}

impl WindowAcc {
    fn add(
        &mut self,
        entry_provider: ProviderId,
        model_key: &str,
        display_name: &str,
        model_provider: ProviderId,
        tb: TokenBreakdown,
        cost: f64,
    ) {
        self.totals += tb;
        self.cost_usd += cost;
        let bp = self.by_provider.entry(entry_provider).or_insert((0, 0.0));
        bp.0 = bp.0.saturating_add(tb.total_tokens);
        bp.1 += cost;

        if model_key.is_empty() || model_key == "unknown" {
            return;
        }
        let bucket = self
            .models
            .entry(model_key.to_string())
            .or_insert_with(|| ModelBucket {
                display_name: display_name.to_string(),
                provider: ProviderIdPlaceholder(model_provider),
                tokens: TokenBreakdown::default(),
                cost_usd: 0.0,
            });
        bucket.tokens += tb;
        bucket.cost_usd += cost;
    }

    fn finish(self) -> WindowUsageSummary {
        let mut by_provider: Vec<(ProviderId, u64, f64)> = ProviderId::ALL
            .into_iter()
            .filter_map(|p| self.by_provider.get(&p).map(|&(t, c)| (p, t, c)))
            .filter(|&(_, t, _)| t > 0)
            .collect();
        by_provider.sort_by(|a, b| b.1.cmp(&a.1));

        let mut vec: Vec<(String, ModelBucket)> = self.models.into_iter().collect();
        vec.sort_by(|a, b| {
            b.1.tokens
                .total_tokens
                .cmp(&a.1.tokens.total_tokens)
                .then_with(|| {
                    b.1.cost_usd
                        .partial_cmp(&a.1.cost_usd)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.0.cmp(&b.0))
        });

        let max_tok = vec
            .first()
            .map(|(_, b)| b.tokens.total_tokens)
            .unwrap_or(1)
            .max(1) as f64;
        let win_total = self.totals.total_tokens;

        let top_models = vec
            .into_iter()
            .take(5)
            .map(|(model_key, b)| {
                let total_share_percent = if win_total > 0 {
                    ((b.tokens.total_tokens as f64 / win_total as f64) * 100.0).clamp(0.0, 100.0)
                } else {
                    0.0
                };
                ModelRankRow {
                    model_key,
                    display_name: b.display_name,
                    provider: b.provider.0,
                    tokens: b.tokens,
                    cost_usd: b.cost_usd,
                    bar_share_percent: ((b.tokens.total_tokens as f64 / max_tok) * 100.0)
                        .clamp(4.0, 100.0),
                    total_share_percent,
                }
            })
            .collect();

        WindowUsageSummary {
            totals: self.totals,
            cost_usd: self.cost_usd,
            by_provider,
            top_models,
        }
    }
}

pub fn aggregate_history(
    entries: &[UsageEntry],
    pricing: &mut PricingEngine,
    now: DateTime<Utc>,
) -> UsageWindows {
    let cutoff_24h = now - Duration::hours(24);
    let cutoff_7d = now - Duration::hours(168);
    let cutoff_30d = now - Duration::hours(720);

    let mut acc_24h = WindowAcc::default();
    let mut acc_7d = WindowAcc::default();
    let mut acc_30d = WindowAcc::default();

    for entry in entries {
        if entry.timestamp < cutoff_30d {
            continue;
        }
        let tb = TokenBreakdown::from_entry(entry);
        let cost = pricing.calculate_cost(entry);
        let (model_key, display_name, model_provider) =
            canonicalize_model(&entry.model, entry.provider);

        acc_30d.add(
            entry.provider,
            &model_key,
            &display_name,
            model_provider,
            tb,
            cost,
        );
        if entry.timestamp >= cutoff_7d {
            acc_7d.add(
                entry.provider,
                &model_key,
                &display_name,
                model_provider,
                tb,
                cost,
            );
        }
        if entry.timestamp >= cutoff_24h {
            acc_24h.add(
                entry.provider,
                &model_key,
                &display_name,
                model_provider,
                tb,
                cost,
            );
        }
    }

    UsageWindows {
        hours_24: acc_24h.finish(),
        days_7: acc_7d.finish(),
        days_30: acc_30d.finish(),
    }
}

fn compute_activity_level(entries: &[UsageEntry], now: DateTime<Utc>) -> (ActivityLevel, f64) {
    let cutoff_1h = now - Duration::hours(1);
    let recent: Vec<&UsageEntry> = entries
        .iter()
        .filter(|e| e.timestamp >= cutoff_1h)
        .collect();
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

/// Builds `waybar-usage status --json` payload (schema_version 2, backward-compatible top-level keys).
pub fn build_status_json_payload(state: &DashboardState) -> Value {
    let now_ts = state.generated_at.timestamp();
    let mut agents = serde_json::Map::new();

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

    for card in &state.cards {
        let active = card.active_account();
        let accounts_json: Vec<Value> = card
            .accounts
            .iter()
            .map(|a| {
                json!({
                    "account_id": a.account_id,
                    "label": a.label,
                    "is_active": a.is_active,
                    "available": a.available,
                    "five_hour": win_json(a.session.as_ref()),
                    "seven_day": win_json(a.weekly.as_ref()),
                    "badge": a.badge,
                    "stale_text": a.stale_text,
                })
            })
            .collect();

        agents.insert(
            card.provider.status_key().to_string(),
            json!({
                "available": card.available,
                "hidden": card.hidden,
                "five_hour": win_json(active.and_then(|a| a.session.as_ref())),
                "seven_day": win_json(active.and_then(|a| a.weekly.as_ref())),
                "accounts": accounts_json,
                "active_pool": card.active_pool,
                "badge": active.and_then(|a| a.badge.as_ref()),
                "service_abnormal": card.service_abnormal,
            }),
        );
    }

    let round2 = |v: f64| (v * 100.0).round() / 100.0;
    let window_json = |w: &WindowUsageSummary| -> Value {
        json!({
            "totals": {
                "input_tokens": w.totals.input_tokens,
                "cached_input_tokens": w.totals.cached_input_tokens,
                "cache_write_tokens": w.totals.cache_write_tokens,
                "output_tokens": w.totals.output_tokens,
                "thinking_tokens": w.totals.thinking_tokens,
                "total_tokens": w.totals.total_tokens,
            },
            "cost_usd": round2(w.cost_usd),
            "by_provider": w.by_provider.iter().map(|(p, tok, c)| {
                json!({
                    "provider": p.key(),
                    "tokens": tok,
                    "cost_usd": round2(*c),
                })
            }).collect::<Vec<_>>(),
            "top_models": w.top_models.iter().map(|m| {
                json!({
                    "model_key": m.model_key,
                    "display_name": m.display_name,
                    "provider": m.provider.key(),
                    "tokens": {
                        "input_tokens": m.tokens.input_tokens,
                        "cached_input_tokens": m.tokens.cached_input_tokens,
                        "cache_write_tokens": m.tokens.cache_write_tokens,
                        "output_tokens": m.tokens.output_tokens,
                        "thinking_tokens": m.tokens.thinking_tokens,
                        "total_tokens": m.tokens.total_tokens,
                    },
                    "cost_usd": round2(m.cost_usd),
                    "total_share_percent": round2(m.total_share_percent),
                })
            }).collect::<Vec<_>>(),
        })
    };

    json!({
        "schema_version": 2,
        "generated_at": state.generated_at.to_rfc3339(),
        "agents": agents,
        "windows": {
            "24h": window_json(&state.windows.hours_24),
            "7d": window_json(&state.windows.days_7),
            "30d": window_json(&state.windows.days_30),
        },
        "today": {
            "tokens": state.windows.hours_24.totals.total_tokens,
            "cost_usd": round2(state.windows.hours_24.cost_usd),
        },
        "activity_rate_tokens_per_min": state.rate_tokens_per_min.round(),
    })
}
