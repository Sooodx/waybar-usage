use std::collections::HashMap;
use std::fs;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::config::{DataPaths, atomic_write};
use crate::models::{ProviderId, UsageEntry};

const LITELLM_PRICING_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const CACHE_TTL_SECS: u64 = 7 * 86_400;
const CACHE_WRITE_5M_MULTIPLIER: f64 = 1.25;
const CACHE_WRITE_1H_MULTIPLIER: f64 = 2.0;
const CACHE_READ_MULTIPLIER: f64 = 0.1;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct ModelPrice {
    pub input_per_token: f64,
    pub output_per_token: f64,
    pub cache_write_per_token: Option<f64>,
    pub cache_read_per_token: Option<f64>,
}

pub type PricingMap = HashMap<String, ModelPrice>;

static PRICING_STATE: OnceLock<Mutex<Option<PricingMap>>> = OnceLock::new();
static REFRESH_STARTED: OnceLock<Mutex<bool>> = OnceLock::new();

pub struct PricingEngine {
    table: PricingMap,
    resolved_cache: HashMap<String, Option<ModelPrice>>,
}

impl PricingEngine {
    pub fn load(paths: &DataPaths, allow_background_fetch: bool) -> Self {
        let mutex = PRICING_STATE.get_or_init(|| Mutex::new(None));
        if let Ok(guard) = mutex.lock()
            && let Some(existing) = guard.as_ref()
        {
            return Self {
                table: existing.clone(),
                resolved_cache: HashMap::new(),
            };
        }

        let mut table = builtin_fallback_pricing();
        let cache_file = paths.cache_dir.join("pricing_cache.json");
        let legacy_cache = paths.legacy_usage_dir.join("pricing_cache.json");
        let mut cache_fresh = false;

        for candidate in [&cache_file, &legacy_cache] {
            if let Ok(meta) = fs::metadata(candidate)
                && let Ok(raw) = fs::read_to_string(candidate)
                && let Some(parsed) = parse_pricing_json(&raw)
            {
                for (k, v) in parsed {
                    table.insert(k, v);
                }
                if let Ok(modified) = meta.modified()
                    && SystemTime::now()
                        .duration_since(modified)
                        .unwrap_or(Duration::MAX)
                        < Duration::from_secs(CACHE_TTL_SECS)
                {
                    cache_fresh = true;
                }
                break;
            }
        }

        if let Ok(mut guard) = mutex.lock() {
            *guard = Some(table.clone());
        }

        if allow_background_fetch && !cache_fresh {
            spawn_background_pricing_refresh(cache_file);
        }

        Self {
            table,
            resolved_cache: HashMap::new(),
        }
    }

    pub fn calculate_cost(&mut self, entry: &UsageEntry) -> f64 {
        if let Some(explicit) = entry.cost_usd
            && explicit.is_finite()
            && explicit >= 0.0
        {
            return explicit;
        }
        let Some(price) = self.lookup(&entry.model) else {
            return 0.0;
        };
        let cw_cost = price
            .cache_write_per_token
            .unwrap_or(price.input_per_token * CACHE_WRITE_5M_MULTIPLIER);
        let cr_cost = price
            .cache_read_per_token
            .unwrap_or(price.input_per_token * CACHE_READ_MULTIPLIER);
        let cw_1h = entry.cache_creation_1h_tokens.min(entry.cache_creation_tokens);
        let cw_5m = entry.cache_creation_tokens.saturating_sub(cw_1h);
        let billable_output = entry.output_tokens + entry.thinking_tokens;

        (entry.input_tokens as f64 * price.input_per_token)
            + (billable_output as f64 * price.output_per_token)
            + (cw_5m as f64 * cw_cost)
            + (cw_1h as f64 * price.input_per_token * CACHE_WRITE_1H_MULTIPLIER)
            + (entry.cache_read_tokens as f64 * cr_cost)
    }

    pub fn lookup(&mut self, raw_model: &str) -> Option<ModelPrice> {
        if let Some(cached) = self.resolved_cache.get(raw_model) {
            return *cached;
        }
        let found = resolve_model_price(raw_model, &self.table);
        self.resolved_cache.insert(raw_model.to_string(), found);
        found
    }
}

fn spawn_background_pricing_refresh(cache_file: std::path::PathBuf) {
    let lock = REFRESH_STARTED.get_or_init(|| Mutex::new(false));
    if let Ok(mut started) = lock.lock() {
        if *started {
            return;
        }
        *started = true;
    }
    std::thread::spawn(move || {
        let resp = ureq::get(LITELLM_PRICING_URL)
            .set("User-Agent", "waybar-usage/0.2")
            .timeout(Duration::from_secs(10))
            .call();
        let Ok(resp) = resp else { return };
        let Ok(body) = resp.into_string() else { return };
        if body.len() > 16 * 1024 * 1024 {
            return;
        }
        if let Some(parsed) = parse_pricing_json(&body) {
            if let Ok(serialized) = serde_json::to_vec(&parsed) {
                let _ = atomic_write(&cache_file, &serialized);
            }
            if let Some(mutex) = PRICING_STATE.get()
                && let Ok(mut guard) = mutex.lock()
            {
                let mut merged = builtin_fallback_pricing();
                for (k, v) in parsed {
                    merged.insert(k, v);
                }
                *guard = Some(merged);
            }
        }
    });
}

fn parse_pricing_json(raw: &str) -> Option<PricingMap> {
    if let Ok(direct) = serde_json::from_str::<PricingMap>(raw)
        && !direct.is_empty()
    {
        return Some(direct);
    }
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object()?;
    let mut map = HashMap::new();
    for (k, v) in obj {
        let Some(info) = v.as_object() else { continue };
        let input = info.get("input_cost_per_token").and_then(|x| x.as_f64());
        let output = info.get("output_cost_per_token").and_then(|x| x.as_f64());
        if input.is_none() && output.is_none() {
            continue;
        }
        map.insert(
            k.clone(),
            ModelPrice {
                input_per_token: input.unwrap_or(0.0),
                output_per_token: output.unwrap_or(0.0),
                cache_write_per_token: info
                    .get("cache_creation_input_token_cost")
                    .and_then(|x| x.as_f64()),
                cache_read_per_token: info
                    .get("cache_read_input_token_cost")
                    .and_then(|x| x.as_f64()),
            },
        );
    }
    if map.is_empty() { None } else { Some(map) }
}

pub fn normalize_model_name(raw: &str) -> String {
    let mut s = raw.trim().to_ascii_lowercase();
    // Handle human-readable display names like "Gemini 4 Carbon (High)" or "Claude Sonnet 4.6"
    if let Some((before_paren, _)) = s.split_once('(') {
        s = before_paren.trim().to_string();
    }
    for prefix in [
        "openai/",
        "anthropic/",
        "bedrock/",
        "azure/",
        "vertex_ai/",
        "vertex/",
        "google/",
        "xai/",
        "meta/",
        "gemini/",
    ] {
        if let Some(stripped) = s.strip_prefix(prefix) {
            s = stripped.to_string();
            break;
        }
    }
    s = s.replace(' ', "-");
    // Strip bedrock "-v1:0" suffix
    if let Some((base, ver)) = s.rsplit_once("-v")
        && ver.contains(':')
        && ver.chars().all(|c| c.is_ascii_digit() || c == ':')
    {
        s = base.to_string();
    }
    // Strip trailing YYYYMMDD or YYYY-MM-DD date suffix
    strip_date_suffix(&s)
}

/// Canonicalizes a raw model identifier into `(canonical_key, display_name, provider)` for
/// leaderboard aggregation. Strips provider prefixes, date/Bedrock suffixes, and effort/tier
/// suffixes (`-low`, `-medium`, `-high`, `-xhigh`, `-tiered`, ` (High)`, etc.).
pub fn canonicalize_model(raw_model: &str, fallback_provider: ProviderId) -> (String, String, ProviderId) {
    let key = canonical_model_key(raw_model);
    let provider = infer_model_provider(&key, fallback_provider);
    let display = display_model_name(&key);
    (key, display, provider)
}

pub fn canonical_model_key(raw_model: &str) -> String {
    let mut s = normalize_model_name(raw_model);
    // Strip effort/tier suffixes repeatedly (e.g. "-tiered-high", "-medium", "-xhigh")
    loop {
        let mut stripped_any = false;
        for suffix in [
            "-xhigh",
            "-high",
            "-medium",
            "-low",
            "-minimal",
            "-tiered",
            "-thinking",
            "-reasoning",
            "-latest",
        ] {
            if let Some(base) = s.strip_suffix(suffix)
                && !base.is_empty()
            {
                s = base.to_string();
                stripped_any = true;
                break;
            }
        }
        let next = strip_date_suffix(&s);
        if next != s {
            s = next;
            stripped_any = true;
        }
        if !stripped_any {
            break;
        }
    }
    // Collapse repeated dashes
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    s = s.trim_matches('-').to_string();

    // Unify Claude dotted versions (e.g. "claude-opus-4.6" -> "claude-opus-4-6")
    if s.starts_with("claude-") {
        s = s.replace('.', "-");
    }

    if s.is_empty() {
        "unknown".to_string()
    } else {
        s
    }
}

fn infer_model_provider(canonical_key: &str, fallback: ProviderId) -> ProviderId {
    if canonical_key.starts_with("claude") {
        ProviderId::Claude
    } else if canonical_key.starts_with("gpt-")
        || canonical_key.starts_with("codex")
        || canonical_key == "o1"
        || canonical_key.starts_with("o1-")
        || canonical_key == "o3"
        || canonical_key.starts_with("o3-")
        || canonical_key == "o4"
        || canonical_key.starts_with("o4-")
    {
        ProviderId::Codex
    } else if canonical_key.starts_with("gemini") {
        ProviderId::Agy
    } else if canonical_key.starts_with("grok") {
        ProviderId::Grok
    } else if canonical_key.starts_with("muse") {
        ProviderId::Muse
    } else {
        fallback
    }
}

pub fn display_model_name(canonical_key: &str) -> String {
    if canonical_key.is_empty() || canonical_key == "unknown" {
        return "Unknown".to_string();
    }

    let parts: Vec<&str> = canonical_key.split('-').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return "Unknown".to_string();
    }

    // Claude family: "claude-opus-4-6" -> "Claude Opus 4.6", "claude-3-5-sonnet" -> "Claude 3.5 Sonnet"
    if parts[0] == "claude" {
        let mut out = vec!["Claude".to_string()];
        let mut i = 1;
        while i < parts.len() {
            if is_all_digits(parts[i])
                && i + 1 < parts.len()
                && is_all_digits(parts[i + 1])
                && parts[i + 1].len() <= 2
            {
                out.push(format!("{}.{}", parts[i], parts[i + 1]));
                i += 2;
            } else {
                out.push(capitalize_token(parts[i]));
                i += 1;
            }
        }
        return out.join(" ");
    }

    // GPT family: "gpt-5.3-codex" -> "GPT-5.3 Codex", "gpt-4o-mini" -> "GPT-4o Mini"
    if parts[0] == "gpt" && parts.len() >= 2 {
        let mut out = vec![format!("GPT-{}", parts[1])];
        for &p in &parts[2..] {
            out.push(capitalize_token(p));
        }
        return out.join(" ");
    }

    // O-series models: "o3", "o4-mini"
    if matches!(parts[0], "o1" | "o3" | "o4") {
        return canonical_key.to_string();
    }

    // Gemini / Grok / Muse / generic models
    parts
        .iter()
        .map(|p| capitalize_token(p))
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_all_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn capitalize_token(tok: &str) -> String {
    match tok {
        "gpt" => "GPT".to_string(),
        "ai" => "AI".to_string(),
        "pro" => "Pro".to_string(),
        "mini" => "Mini".to_string(),
        "max" => "Max".to_string(),
        "codex" => "Codex".to_string(),
        "flash" => "Flash".to_string(),
        "opus" => "Opus".to_string(),
        "sonnet" => "Sonnet".to_string(),
        "haiku" => "Haiku".to_string(),
        "gemini" => "Gemini".to_string(),
        "grok" => "Grok".to_string(),
        "muse" => "Muse".to_string(),
        _ => {
            let mut chars = tok.chars();
            match chars.next() {
                Some(first) if first.is_ascii_alphabetic() => {
                    let mut s = String::with_capacity(tok.len());
                    s.push(first.to_ascii_uppercase());
                    s.push_str(chars.as_str());
                    s
                }
                _ => tok.to_string(),
            }
        }
    }
}

fn strip_date_suffix(s: &str) -> String {
    if s.len() > 9 {
        let tail = &s[s.len() - 9..];
        if tail.starts_with('-') && tail[1..].chars().all(|c| c.is_ascii_digit()) {
            return s[..s.len() - 9].to_string();
        }
    }
    if s.len() > 11 {
        let tail = &s[s.len() - 11..];
        let bytes = tail.as_bytes();
        if bytes[0] == b'-'
            && bytes[5] == b'-'
            && bytes[8] == b'-'
            && tail[1..5].chars().all(|c| c.is_ascii_digit())
            && tail[6..8].chars().all(|c| c.is_ascii_digit())
            && tail[9..11].chars().all(|c| c.is_ascii_digit())
        {
            return s[..s.len() - 11].to_string();
        }
    }
    s.to_string()
}

fn resolve_model_price(model: &str, table: &PricingMap) -> Option<ModelPrice> {
    if let Some(p) = table.get(model) {
        return Some(*p);
    }
    let norm = normalize_model_name(model);
    if let Some(p) = table.get(&norm) {
        return Some(*p);
    }
    let canon = canonical_model_key(model);
    if let Some(p) = table.get(&canon) {
        return Some(*p);
    }
    // Convert dots in version numbers (e.g. claude-sonnet-4.6 -> claude-sonnet-4-6)
    let dashed = norm.replace('.', "-");
    if let Some(p) = table.get(&dashed) {
        return Some(*p);
    }
    for prefix in ["meta/", "xai/", "gemini/"] {
        let candidate = format!("{}{}", prefix, norm);
        if let Some(p) = table.get(&candidate) {
            return Some(*p);
        }
    }
    // Prefix match for unversioned aliases while avoiding version jump (claude-opus-4 != claude-opus-4-6)
    let versioned = norm.chars().last().is_some_and(|c| c.is_ascii_digit());
    let needle = format!("{}-", norm);
    let mut best_key: Option<&String> = None;
    for key in table.keys() {
        if key.starts_with(&needle) && key.len() > needle.len() {
            let next_ch = key.as_bytes()[needle.len()] as char;
            if versioned && next_ch.is_ascii_digit() {
                continue;
            }
            match best_key {
                None => best_key = Some(key),
                Some(prev) if key.len() < prev.len() || (key.len() == prev.len() && key > prev) => {
                    best_key = Some(key);
                }
                _ => {}
            }
        }
    }
    best_key.and_then(|k| table.get(k).copied())
}

fn mp(inp: f64, out: f64, cw: f64, cr: f64) -> ModelPrice {
    ModelPrice {
        input_per_token: inp * 1e-6,
        output_per_token: out * 1e-6,
        cache_write_per_token: Some(cw * 1e-6),
        cache_read_per_token: Some(cr * 1e-6),
    }
}

pub fn builtin_fallback_pricing() -> PricingMap {
    let entries: &[(&str, ModelPrice)] = &[
        // Claude models
        ("claude-opus-4", mp(15.0, 75.0, 18.75, 1.5)),
        ("claude-opus-4-1", mp(15.0, 75.0, 18.75, 1.5)),
        ("claude-opus-4-5", mp(5.0, 25.0, 6.25, 0.5)),
        ("claude-opus-4-6", mp(5.0, 25.0, 6.25, 0.5)),
        ("claude-opus-4-7", mp(5.0, 25.0, 6.25, 0.5)),
        ("claude-opus-4-8", mp(5.0, 25.0, 6.25, 0.5)),
        ("claude-opus-5", mp(5.0, 25.0, 6.25, 0.5)),
        ("claude-opus-5-5", mp(4.0, 20.0, 5.0, 0.2)),
        ("claude-sonnet-3-5", mp(3.0, 15.0, 3.75, 0.3)),
        ("claude-sonnet-3-7", mp(3.0, 15.0, 3.75, 0.3)),
        ("claude-sonnet-4", mp(3.0, 15.0, 3.75, 0.3)),
        ("claude-sonnet-4-5", mp(3.0, 15.0, 3.75, 0.3)),
        ("claude-sonnet-4-6", mp(3.0, 15.0, 3.75, 0.3)),
        ("claude-sonnet-5", mp(2.0, 10.0, 2.5, 0.2)),
        ("claude-sonnet-5-5", mp(2.0, 10.0, 2.5, 0.1)),
        ("claude-haiku-3-5", mp(0.8, 4.0, 1.0, 0.08)),
        ("claude-haiku-4-5", mp(1.0, 5.0, 1.25, 0.1)),
        ("claude-haiku-5-5", mp(0.1, 0.5, 0.125, 0.01)),
        ("claude-fable-5", mp(10.0, 50.0, 12.5, 1.0)),
        ("claude-fable-5-1", mp(10.0, 50.0, 12.5, 0.25)),
        ("claude-fable-5-2", mp(8.0, 40.0, 10.0, 0.2)),
        ("claude-mythos-5", mp(10.0, 50.0, 12.5, 1.0)),
        ("claude-mythos-5-1", mp(10.0, 50.0, 12.5, 0.25)),
        ("claude-mythos-5-2", mp(8.0, 40.0, 10.0, 0.2)),
        // OpenAI / Codex models
        ("gpt-4o", mp(2.5, 10.0, 2.5, 1.25)),
        ("gpt-4o-mini", mp(0.15, 0.6, 0.15, 0.075)),
        ("o3", mp(2.0, 8.0, 2.0, 0.5)),
        ("o4-mini", mp(1.1, 4.4, 1.1, 0.275)),
        ("codex-mini-latest", mp(1.5, 6.0, 1.5, 0.375)),
        ("gpt-5", mp(1.25, 10.0, 1.25, 0.125)),
        ("gpt-5-codex", mp(1.25, 10.0, 1.25, 0.125)),
        ("gpt-5.1", mp(1.25, 10.0, 1.25, 0.125)),
        ("gpt-5.1-codex", mp(1.25, 10.0, 1.25, 0.125)),
        ("gpt-5.1-codex-max", mp(1.25, 10.0, 1.25, 0.125)),
        ("gpt-5.2", mp(1.75, 14.0, 1.75, 0.175)),
        ("gpt-5.2-codex", mp(1.75, 14.0, 1.75, 0.175)),
        ("gpt-5.3-codex", mp(1.75, 14.0, 1.75, 0.175)),
        ("gpt-5.4", mp(2.5, 15.0, 2.5, 0.25)),
        ("gpt-5.4-mini", mp(0.75, 4.5, 0.75, 0.075)),
        ("gpt-5.5", mp(5.0, 30.0, 5.0, 0.5)),
        ("gpt-5.6-terra", mp(2.0, 12.0, 2.5, 0.2)),
        ("gpt-5.6-sol", mp(4.0, 20.0, 5.0, 0.4)),
        ("gpt-5.6-luna", mp(0.2, 1.2, 0.25, 0.02)),
        ("gpt-6-astra", mp(10.0, 50.0, 12.5, 1.0)),
        ("gpt-6-sol", mp(2.0, 10.0, 2.5, 0.2)),
        ("gpt-6-luna", mp(0.1, 0.5, 0.125, 0.01)),
        ("gpt-6.1-sol", mp(2.0, 10.0, 2.5, 0.1)),
        ("gpt-6.1-terra", mp(1.0, 5.0, 1.25, 0.05)),
        ("gpt-6.2-astra", mp(8.0, 40.0, 10.0, 0.4)),
        ("gpt-6.2-sol", mp(2.0, 10.0, 2.5, 0.1)),
        // Gemini / Antigravity models
        ("gemini-2.5-pro", mp(1.25, 10.0, 1.25, 0.31)),
        ("gemini-2.5-flash", mp(0.3, 2.5, 0.3, 0.075)),
        ("gemini-3-pro", mp(2.0, 12.0, 2.0, 0.2)),
        ("gemini-3-flash", mp(0.5, 3.0, 0.5, 0.05)),
        ("gemini-3.5-pro", mp(2.0, 12.0, 2.0, 0.2)),
        ("gemini-3.5-flash", mp(0.4, 2.5, 0.4, 0.04)),
        ("gemini-3.6-flash", mp(0.4, 2.5, 0.4, 0.04)),
        ("gemini-3.8-flash", mp(0.3, 2.0, 0.3, 0.03)),
        ("gemini-4-argon", mp(2.5, 15.0, 2.5, 0.25)),
        ("gemini-4-carbon", mp(2.5, 15.0, 2.5, 0.25)),
        ("gemini-4-neon", mp(2.5, 15.0, 2.5, 0.25)),
        ("gemini-4-hydrogen", mp(0.5, 3.0, 0.5, 0.05)),
        ("gemini-4-pro", mp(2.5, 15.0, 2.5, 0.25)),
        ("gemini-4-flash", mp(0.3, 2.0, 0.3, 0.03)),
        // Grok models
        ("grok-3", mp(3.0, 15.0, 3.0, 0.75)),
        ("grok-3-mini", mp(0.3, 0.5, 0.3, 0.075)),
        ("grok-4", mp(3.0, 15.0, 3.0, 0.75)),
        ("grok-4.6", mp(3.0, 15.0, 3.0, 0.75)),
        // Muse models
        ("muse-spark-1.3", mp(1.25, 4.25, 1.25, 0.15)),
        ("muse-spark-1.3-contributor", mp(0.1, 0.2, 0.1, 0.002)),
        ("muse-wonder-1.0", mp(4.0, 20.0, 4.0, 0.2)),
        ("muse-ember-1.0", mp(0.1, 0.5, 0.1, 0.004)),
    ];
    entries.iter().map(|(k, v)| ((*k).to_string(), *v)).collect()
}
