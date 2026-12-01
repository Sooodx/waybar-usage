pub mod agy;
pub mod claude;
pub mod codex;
pub mod grok;
pub mod muse;
pub mod project;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{AppConfig, DataPaths, atomic_write};
use crate::models::{ProviderId, ProviderQuotaRaw, RawQuotaSlot, UsageEntry};

const HISTORY_CACHE_SCHEMA: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedFileEntries {
    mtime_secs: u64,
    mtime_nanos: u32,
    size: u64,
    entries: Vec<UsageEntry>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DiskHistoryCache {
    schema: u32,
    files: HashMap<String, CachedFileEntries>,
}

static MEM_HISTORY_CACHE: OnceLock<Mutex<Option<DiskHistoryCache>>> = OnceLock::new();

pub fn is_provider_installed(provider: ProviderId, paths: &DataPaths) -> bool {
    match provider {
        ProviderId::Claude => claude::is_installed(paths),
        ProviderId::Codex => codex::is_installed(paths),
        ProviderId::Agy => agy::is_installed(paths),
        ProviderId::Grok => grok::is_installed(paths),
        ProviderId::Muse => muse::is_installed(paths),
    }
}

pub fn load_all_quotas(
    paths: &DataPaths,
    cfg: &AppConfig,
    agy_pool: &str,
    now: DateTime<Utc>,
    allow_probes: bool,
    mock: bool,
) -> HashMap<ProviderId, Vec<ProviderQuotaRaw>> {
    if mock {
        return mock_quotas(agy_pool, now);
    }
    let mut out = HashMap::new();
    out.insert(ProviderId::Claude, claude::load_quotas(paths, cfg, now));
    out.insert(
        ProviderId::Codex,
        codex::load_quotas(paths, cfg, now, allow_probes),
    );
    out.insert(
        ProviderId::Agy,
        agy::load_quotas(paths, cfg, agy_pool, now, allow_probes),
    );

    let mut grok_raw = grok::load_quota(paths, now);
    grok_raw.account_id = Some("default".to_string());
    grok_raw.account_label = Some("Default".to_string());
    grok_raw.is_active = true;
    out.insert(ProviderId::Grok, vec![grok_raw]);

    let mut muse_raw = muse::load_quota(paths, now, allow_probes);
    muse_raw.account_id = Some("default".to_string());
    muse_raw.account_label = Some("Default".to_string());
    muse_raw.is_active = true;
    out.insert(ProviderId::Muse, vec![muse_raw]);

    out
}

pub fn load_all_history_entries(
    paths: &DataPaths,
    cfg: &AppConfig,
    mock: bool,
) -> Vec<UsageEntry> {
    if mock {
        return mock_entries(Utc::now());
    }
    let cache_file = paths.cache_dir.join("entries_cache_v1.json");
    let mutex = MEM_HISTORY_CACHE.get_or_init(|| Mutex::new(None));
    let mut cache_guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    if cache_guard.is_none() {
        let loaded = fs::read_to_string(&cache_file)
            .ok()
            .and_then(|s| serde_json::from_str::<DiskHistoryCache>(&s).ok())
            .filter(|c| c.schema == HISTORY_CACHE_SCHEMA)
            .unwrap_or_else(|| DiskHistoryCache {
                schema: HISTORY_CACHE_SCHEMA,
                files: HashMap::new(),
            });
        *cache_guard = Some(loaded);
    }
    let cache = cache_guard.as_mut().unwrap();
    let mut dirty = false;
    let mut all_entries: Vec<UsageEntry> = Vec::new();
    let mut seen_dedup: HashSet<String> = HashSet::new();

    for (projects_dir, path) in claude::collect_jsonl_files_for_config(paths, cfg) {
        let parsed = cached_parse(cache, &path, &mut dirty, || {
            claude::parse_claude_jsonl_file(&path, &projects_dir)
        });
        extend_dedup(&mut all_entries, &mut seen_dedup, parsed);
    }

    let codex_meta = codex::load_thread_metadata_for_config(paths, cfg);
    for path in codex::collect_codex_jsonl_files_for_config(paths, cfg) {
        let parsed = cached_parse(cache, &path, &mut dirty, || {
            codex::parse_codex_jsonl_file(&path, &codex_meta)
        });
        extend_dedup(&mut all_entries, &mut seen_dedup, parsed);
    }

    for path in agy::collect_agy_db_files_for_config(paths, cfg) {
        let parsed = cached_parse_with_wal(cache, &path, &mut dirty, || {
            agy::parse_agy_db_file(&path)
        });
        extend_dedup(&mut all_entries, &mut seen_dedup, parsed);
    }

    let grok_log = paths.grok_dir.join("logs").join("unified.jsonl");
    if grok_log.is_file() {
        let parsed = cached_parse(cache, &grok_log, &mut dirty, || grok::load_entries(paths));
        extend_dedup(&mut all_entries, &mut seen_dedup, parsed);
    }

    for path in muse::collect_muse_session_files(paths) {
        let parsed = cached_parse(cache, &path, &mut dirty, || {
            muse::parse_muse_session_file(&path)
        });
        extend_dedup(&mut all_entries, &mut seen_dedup, parsed);
    }

    if dirty && let Ok(bytes) = serde_json::to_vec(cache) {
        let _ = atomic_write(&cache_file, &bytes);
    }

    all_entries.sort_by_key(|e| e.timestamp);
    all_entries
}

fn extend_dedup(
    dest: &mut Vec<UsageEntry>,
    seen: &mut HashSet<String>,
    items: Vec<UsageEntry>,
) {
    for item in items {
        if seen.insert(item.dedup_key.clone()) {
            dest.push(item);
        }
    }
}

fn file_stat_sig(path: &Path) -> Option<(u64, u32, u64)> {
    let meta = fs::metadata(path).ok()?;
    let dur = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((dur.as_secs(), dur.subsec_nanos(), meta.len()))
}

fn cached_parse<F>(
    cache: &mut DiskHistoryCache,
    path: &Path,
    dirty: &mut bool,
    parse_fn: F,
) -> Vec<UsageEntry>
where
    F: FnOnce() -> Vec<UsageEntry>,
{
    let Some((secs, nanos, size)) = file_stat_sig(path) else {
        return Vec::new();
    };
    let key = path.to_string_lossy().into_owned();
    if let Some(hit) = cache.files.get(&key)
        && hit.mtime_secs == secs
        && hit.mtime_nanos == nanos
        && hit.size == size
    {
        return hit.entries.clone();
    }
    let entries = parse_fn();
    cache.files.insert(
        key,
        CachedFileEntries {
            mtime_secs: secs,
            mtime_nanos: nanos,
            size,
            entries: entries.clone(),
        },
    );
    *dirty = true;
    entries
}

fn cached_parse_with_wal<F>(
    cache: &mut DiskHistoryCache,
    path: &Path,
    dirty: &mut bool,
    parse_fn: F,
) -> Vec<UsageEntry>
where
    F: FnOnce() -> Vec<UsageEntry>,
{
    let Some((mut secs, mut nanos, mut size)) = file_stat_sig(path) else {
        return Vec::new();
    };
    let wal_path = PathBuf::from(format!("{}-wal", path.display()));
    if let Some((ws, wn, wz)) = file_stat_sig(&wal_path) {
        if (ws, wn) > (secs, nanos) {
            secs = ws;
            nanos = wn;
        }
        size = size.wrapping_add(wz);
    }
    let key = path.to_string_lossy().into_owned();
    if let Some(hit) = cache.files.get(&key)
        && hit.mtime_secs == secs
        && hit.mtime_nanos == nanos
        && hit.size == size
    {
        return hit.entries.clone();
    }
    let entries = parse_fn();
    cache.files.insert(
        key,
        CachedFileEntries {
            mtime_secs: secs,
            mtime_nanos: nanos,
            size,
            entries: entries.clone(),
        },
    );
    *dirty = true;
    entries
}

fn mock_quotas(agy_pool: &str, now: DateTime<Utc>) -> HashMap<ProviderId, Vec<ProviderQuotaRaw>> {
    let ts = now.timestamp();
    let mut m = HashMap::new();
    m.insert(
        ProviderId::Claude,
        vec![ProviderQuotaRaw {
            available: true,
            session: Some(RawQuotaSlot {
                used_percent: Some(64.0),
                resets_at: Some(ts + 2 * 3600 + 18 * 60),
                window_minutes: Some(300.0),
                reset_done: false,
            }),
            weekly: Some(RawQuotaSlot {
                used_percent: Some(41.0),
                resets_at: Some(ts + 4 * 86_400 + 6 * 3600),
                window_minutes: Some(10_080.0),
                reset_done: false,
            }),
            model: Some("Claude Opus 4.6".into()),
            updated_at: Some(now),
            data_source: "mock".into(),
            account_id: Some("default".into()),
            account_label: Some("Default".into()),
            is_active: true,
            ..Default::default()
        }],
    );
    m.insert(
        ProviderId::Codex,
        vec![
            ProviderQuotaRaw {
                available: true,
                session: Some(RawQuotaSlot {
                    used_percent: Some(22.0),
                    resets_at: Some(ts + 3 * 3600 + 45 * 60),
                    window_minutes: Some(300.0),
                    reset_done: false,
                }),
                weekly: Some(RawQuotaSlot {
                    used_percent: Some(35.0),
                    resets_at: Some(ts + 5 * 86_400),
                    window_minutes: Some(10_080.0),
                    reset_done: false,
                }),
                model: Some("gpt-5.3-codex".into()),
                updated_at: Some(now),
                data_source: "mock".into(),
                account_id: Some("plus1".into()),
                account_label: Some("Plus #1".into()),
                is_active: true,
                badge: Some("Credits: $18.50".into()),
                ..Default::default()
            },
            ProviderQuotaRaw {
                available: true,
                session: Some(RawQuotaSlot {
                    used_percent: Some(74.0),
                    resets_at: Some(ts + 75 * 60),
                    window_minutes: Some(300.0),
                    reset_done: false,
                }),
                weekly: Some(RawQuotaSlot {
                    used_percent: Some(58.0),
                    resets_at: Some(ts + 3 * 86_400 + 12 * 3600),
                    window_minutes: Some(10_080.0),
                    reset_done: false,
                }),
                model: Some("gpt-5.3-codex".into()),
                updated_at: Some(now),
                data_source: "mock".into(),
                account_id: Some("plus2".into()),
                account_label: Some("Plus #2".into()),
                is_active: false,
                badge: Some("Team".into()),
                ..Default::default()
            },
        ],
    );
    let (agy_s, agy_w) = if agy_pool == "claude-gpt" {
        (48.0, 52.0)
    } else {
        (83.0, 61.0)
    };
    m.insert(
        ProviderId::Agy,
        vec![
            ProviderQuotaRaw {
                available: true,
                session: Some(RawQuotaSlot {
                    used_percent: Some(agy_s),
                    resets_at: Some(ts + 95 * 60),
                    window_minutes: Some(300.0),
                    reset_done: false,
                }),
                weekly: Some(RawQuotaSlot {
                    used_percent: Some(agy_w),
                    resets_at: Some(ts + 3 * 86_400 + 4 * 3600),
                    window_minutes: Some(10_080.0),
                    reset_done: false,
                }),
                model: Some("Gemini 4 Carbon".into()),
                updated_at: Some(now),
                data_source: "mock".into(),
                account_id: Some("personal".into()),
                account_label: Some("Personal".into()),
                is_active: true,
                available_pools: vec!["gemini".into(), "claude-gpt".into()],
                active_pool: Some(agy_pool.to_string()),
                ..Default::default()
            },
            ProviderQuotaRaw {
                available: true,
                session: Some(RawQuotaSlot {
                    used_percent: Some(15.0),
                    resets_at: Some(ts + 4 * 3600 + 10 * 60),
                    window_minutes: Some(300.0),
                    reset_done: false,
                }),
                weekly: Some(RawQuotaSlot {
                    used_percent: Some(6.0),
                    resets_at: Some(ts + 6 * 86_400 + 2 * 3600),
                    window_minutes: Some(10_080.0),
                    reset_done: false,
                }),
                model: Some("Gemini 4 Neon".into()),
                updated_at: Some(now),
                data_source: "mock".into(),
                account_id: Some("work".into()),
                account_label: Some("Work Pro".into()),
                is_active: false,
                available_pools: vec!["gemini".into(), "claude-gpt".into()],
                active_pool: Some(agy_pool.to_string()),
                ..Default::default()
            },
        ],
    );
    m.insert(
        ProviderId::Grok,
        vec![ProviderQuotaRaw {
            available: true,
            session: None,
            weekly: Some(RawQuotaSlot {
                used_percent: Some(15.0),
                resets_at: Some(ts + 6 * 86_400),
                window_minutes: Some(10_080.0),
                reset_done: false,
            }),
            updated_at: Some(now),
            data_source: "mock".into(),
            account_id: Some("default".into()),
            account_label: Some("Default".into()),
            is_active: true,
            badge: Some("SuperGrok".into()),
            ..Default::default()
        }],
    );
    m.insert(
        ProviderId::Muse,
        vec![ProviderQuotaRaw {
            available: false,
            reason: Some("no_data".into()),
            data_source: "mock".into(),
            account_id: Some("default".into()),
            account_label: Some("Default".into()),
            is_active: true,
            ..Default::default()
        }],
    );
    m
}

fn mock_entries(now: DateTime<Utc>) -> Vec<UsageEntry> {
    vec![
        UsageEntry {
            timestamp: now - Duration::minutes(18),
            provider: ProviderId::Claude,
            session_id: "s1".into(),
            dedup_key: "m1".into(),
            model: "claude-opus-4-6-20260215".into(),
            input_tokens: 180_000,
            output_tokens: 42_000,
            cache_creation_tokens: 95_000,
            cache_creation_1h_tokens: 0,
            cache_read_tokens: 2_800_000,
            thinking_tokens: 0,
            cost_usd: None,
            project: "waybar-usage".into(),
        },
        UsageEntry {
            timestamp: now - Duration::minutes(40),
            provider: ProviderId::Codex,
            session_id: "s2".into(),
            dedup_key: "m2".into(),
            model: "gpt-5.3-codex".into(),
            input_tokens: 210_000,
            output_tokens: 38_000,
            cache_creation_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_read_tokens: 1_450_000,
            thinking_tokens: 0,
            cost_usd: None,
            project: "hypr-dotfiles".into(),
        },
        UsageEntry {
            timestamp: now - Duration::minutes(8),
            provider: ProviderId::Agy,
            session_id: "s3".into(),
            dedup_key: "m3".into(),
            model: "Gemini 4 Carbon (High)".into(),
            input_tokens: 120_000,
            output_tokens: 24_000,
            cache_creation_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_read_tokens: 920_000,
            thinking_tokens: 11_000,
            cost_usd: None,
            project: "waybar-usage".into(),
        },
        UsageEntry {
            timestamp: now - Duration::hours(72),
            provider: ProviderId::Agy,
            session_id: "s4".into(),
            dedup_key: "m4".into(),
            model: "gemini-4-neon-high".into(),
            input_tokens: 320_000,
            output_tokens: 80_000,
            cache_creation_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_read_tokens: 4_200_000,
            thinking_tokens: 45_000,
            cost_usd: None,
            project: "waybar-usage".into(),
        },
        UsageEntry {
            timestamp: now - Duration::hours(120),
            provider: ProviderId::Claude,
            session_id: "s0".into(),
            dedup_key: "m0".into(),
            model: "anthropic/claude-sonnet-4-5-20250929-v1:0".into(),
            input_tokens: 340_000,
            output_tokens: 68_000,
            cache_creation_tokens: 120_000,
            cache_creation_1h_tokens: 0,
            cache_read_tokens: 4_100_000,
            thinking_tokens: 0,
            cost_usd: None,
            project: "kernel-lab".into(),
        },
        UsageEntry {
            timestamp: now - Duration::hours(360),
            provider: ProviderId::Codex,
            session_id: "s5".into(),
            dedup_key: "m5".into(),
            model: "gpt-5.3-codex".into(),
            input_tokens: 580_000,
            output_tokens: 120_000,
            cache_creation_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_read_tokens: 6_800_000,
            thinking_tokens: 0,
            cost_usd: None,
            project: "rust-lab".into(),
        },
    ]
}
