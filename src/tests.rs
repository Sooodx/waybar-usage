use std::fs;
use std::path::Path;

use base64::Engine;
use chrono::{Duration, Utc};
use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;

use crate::config::{AccountProfileConfig, AppConfig, DataPaths, expand_tilde};
use crate::hook::{is_claude_hook_installed, setup_hooks, unsetup_hooks};
use crate::loaders;
use crate::models::{
    ProviderId, QuotaRowView, QuotaSeverity, TokenBreakdown, UsageEntry,
};
use crate::notify::{NotifyKind, NotifierStore};
use crate::pricing::{PricingEngine, canonicalize_model};
use crate::quota::{
    BurnRateStore, aggregate_history, build_dashboard_state, build_status_json_payload,
};
use crate::waybar::render_waybar_output;

fn isolated_paths() -> (TempDir, DataPaths) {
    let dir = TempDir::new().expect("tempdir");
    let paths = DataPaths::from_home(dir.path());
    fs::create_dir_all(&paths.config_dir).unwrap();
    fs::create_dir_all(&paths.cache_dir).unwrap();
    (dir, paths)
}

fn make_fake_jwt(payload: &serde_json::Value) -> String {
    let hdr = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{\"alg\":\"none\"}");
    let body = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(payload).unwrap());
    format!("{}.{}.sig", hdr, body)
}

#[test]
fn test_claude_hook_quota_and_streaming_jsonl_dedup() {
    let (_tmp, paths) = isolated_paths();
    let now = Utc::now();
    let future_5h = (now + Duration::hours(3)).timestamp();
    let future_7d = (now + Duration::days(4)).timestamp();

    fs::create_dir_all(&paths.claude_dir).unwrap();
    fs::write(
        paths.claude_dir.join("usage-status.json"),
        serde_json::to_vec(&json!({
            "model": { "display_name": "Claude Opus 4.6" },
            "rate_limits": {
                "five_hour": { "used_percentage": 58.4, "resets_at": future_5h },
                "seven_day": { "used_percentage": 31.9, "resets_at": future_7d }
            },
            "_received_at": now.to_rfc3339()
        }))
        .unwrap(),
    )
    .unwrap();

    let raw = loaders::claude::load_quota(&paths, now);
    assert!(raw.available);
    assert_eq!(raw.session.as_ref().unwrap().used_percent, Some(58.4));
    assert_eq!(raw.weekly.as_ref().unwrap().used_percent, Some(31.9));

    // Streaming assistant messages with identical message.id + requestId keep largest output_tokens
    let proj_dir = paths.claude_dir.join("projects").join("-tmp-demo-app");
    fs::create_dir_all(&proj_dir).unwrap();
    let jsonl = proj_dir.join("s1.jsonl");
    let line1 = json!({
        "type": "assistant",
        "timestamp": now.to_rfc3339(),
        "sessionId": "sess-1",
        "requestId": "req-1",
        "cwd": "/tmp/my-cool-repo",
        "message": {
            "id": "msg-1",
            "model": "claude-opus-4-6",
            "usage": {
                "input_tokens": 1000,
                "output_tokens": 120,
                "cache_creation_input_tokens": 200,
                "cache_read_input_tokens": 5000
            }
        }
    });
    let line2 = json!({
        "type": "assistant",
        "timestamp": now.to_rfc3339(),
        "sessionId": "sess-1",
        "requestId": "req-1",
        "cwd": "/tmp/my-cool-repo",
        "message": {
            "id": "msg-1",
            "model": "claude-opus-4-6",
            "usage": {
                "input_tokens": 1000,
                "output_tokens": 450,
                "cache_creation_input_tokens": 200,
                "cache_read_input_tokens": 5000,
                "iterations": [
                    {
                        "type": "advisor_message",
                        "model": "claude-haiku-4-5",
                        "input_tokens": 300,
                        "output_tokens": 50
                    }
                ]
            }
        }
    });
    fs::write(&jsonl, format!("{}\n{}\n", line1, line2)).unwrap();

    let parsed =
        loaders::claude::parse_claude_jsonl_file(&jsonl, &paths.claude_dir.join("projects"));
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].output_tokens, 450);
    assert_eq!(parsed[0].project, "my-cool-repo");
    assert_eq!(parsed[1].model, "claude-haiku-4-5");

    let tb = TokenBreakdown::from_entry(&parsed[0]);
    assert_eq!(tb.input_tokens, 1000);
    assert_eq!(tb.cached_input_tokens, 5000);
    assert_eq!(tb.cache_write_tokens, 200);
    assert_eq!(tb.output_tokens, 450);
    assert_eq!(tb.thinking_tokens, 0);
    assert_eq!(tb.total_tokens, 6650);
    assert_eq!(tb.total_tokens, parsed[0].total_tokens());
}

#[test]
fn test_codex_delta_tokens_and_slot_classification() {
    let (_tmp, paths) = isolated_paths();
    let now = Utc::now();
    let reset_weekly = (now + Duration::days(5)).timestamp();
    let reset_session = (now + Duration::hours(4)).timestamp();

    let sess_dir = paths.codex_dir.join("sessions").join("2026");
    fs::create_dir_all(&sess_dir).unwrap();
    let fpath = sess_dir.join("rollout-1.jsonl");
    // Notice primary is weekly (10080m) and secondary is session (300m): slot classifier must swap them!
    let lines = [
        json!({"type":"session_meta","payload":{"id":"cx-1","timestamp":now.to_rfc3339(),"cwd":"/work/alpha","model":"gpt-5.3-codex"}}),
        json!({"type":"event_msg","timestamp":now.to_rfc3339(),"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":120,"cached_input_tokens":20,"output_tokens":30}}}}),
        json!({"type":"event_msg","timestamp":now.to_rfc3339(),"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":300,"cached_input_tokens":70,"output_tokens":90}},"rate_limits":{"limit_id":"codex","primary":{"used_percent":44.0,"resets_at":reset_weekly,"window_minutes":10080},"secondary":{"used_percent":19.0,"resets_at":reset_session,"window_minutes":300},"credits":{"has_credits":true,"balance":"$12.00"}}}}),
    ];
    let content = lines
        .iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&fpath, content).unwrap();

    let quota = loaders::codex::load_quota(&paths, now);
    assert!(quota.available);
    assert_eq!(quota.session.as_ref().unwrap().used_percent, Some(19.0));
    assert_eq!(quota.weekly.as_ref().unwrap().used_percent, Some(44.0));
    assert_eq!(quota.badge.as_deref(), Some("Credits: $12.00"));

    let entries = loaders::codex::parse_codex_jsonl_file(&fpath, &Default::default());
    assert_eq!(entries.len(), 2);
    // Turn 1: non-cached input = 120 - 20 = 100, cached = 20, output = 30
    assert_eq!(entries[0].input_tokens, 100);
    assert_eq!(entries[0].cache_read_tokens, 20);
    assert_eq!(entries[0].output_tokens, 30);
    // Turn 2 cumulative: non-cached = 300 - 70 = 230 -> delta = 130; cached delta = 50; out delta = 60
    assert_eq!(entries[1].input_tokens, 130);
    assert_eq!(entries[1].cache_read_tokens, 50);
    assert_eq!(entries[1].output_tokens, 60);
    assert_eq!(entries[1].project, "alpha");

    let tb1 = TokenBreakdown::from_entry(&entries[1]);
    assert_eq!(tb1.input_tokens, 130);
    assert_eq!(tb1.cached_input_tokens, 50);
    assert_eq!(tb1.cache_write_tokens, 0);
    assert_eq!(tb1.output_tokens, 60);
    assert_eq!(tb1.total_tokens, 240);
}

#[test]
fn test_agy_legacy_and_native_cache_and_protobuf_db() {
    let (_tmp, paths) = isolated_paths();
    let now = Utc::now();
    fs::create_dir_all(&paths.legacy_usage_dir).unwrap();
    // Write aqua5230/usage format cache
    fs::write(
        paths.legacy_usage_dir.join("agy_quota_cache.json"),
        serde_json::to_vec(&json!({
            "fetched_at": now.to_rfc3339(),
            "groups": [
                {
                    "name": "GEMINI MODELS",
                    "models": ["Gemini Pro"],
                    "five_hour": { "remaining_percent": 72.0, "resets_in": "2h 0m", "resets_in_minutes": 120 },
                    "weekly": { "remaining_percent": 40.0, "resets_in": "50h 0m", "resets_in_minutes": 3000 }
                },
                {
                    "name": "CLAUDE AND GPT MODELS",
                    "models": ["Claude Sonnet"],
                    "five_hour": { "remaining_percent": 85.0, "resets_in": "4h 0m", "resets_in_minutes": 240 },
                    "weekly": { "remaining_percent": 90.0, "resets_in": "80h 0m", "resets_in_minutes": 4800 }
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let q_gem = loaders::agy::load_quota(&paths, "gemini", now, false);
    assert!(q_gem.available);
    assert_eq!(q_gem.session.as_ref().unwrap().used_percent, Some(28.0));
    assert_eq!(q_gem.weekly.as_ref().unwrap().used_percent, Some(60.0));

    let q_3p = loaders::agy::load_quota(&paths, "claude-gpt", now, false);
    assert_eq!(q_3p.session.as_ref().unwrap().used_percent, Some(15.0));
    assert_eq!(q_3p.weekly.as_ref().unwrap().used_percent, Some(10.0));

    // Create minimal Antigravity SQLite conversation DB with protobuf gen_metadata
    let conv_dir = paths.gemini_dir.join("antigravity-cli").join("conversations");
    fs::create_dir_all(&conv_dir).unwrap();
    let db_path = conv_dir.join("conv1.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE steps (idx INTEGER, step_type INTEGER, metadata BLOB, step_payload BLOB);
         CREATE TABLE gen_metadata (idx INTEGER, data BLOB);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO steps VALUES (1, 1, NULL, ?)",
        [b"{\"Cwd\":\"/tmp/proto-proj\"}".as_slice()],
    )
    .unwrap();

    fn pb_varint(field: u64, mut val: u64) -> Vec<u8> {
        let mut out = vec![((field << 3) | 0) as u8];
        loop {
            let mut b = (val & 0x7F) as u8;
            val >>= 7;
            if val != 0 {
                b |= 0x80;
            }
            out.push(b);
            if val == 0 {
                break;
            }
        }
        out
    }
    fn pb_bytes(field: u64, data: &[u8]) -> Vec<u8> {
        let mut tag = Vec::new();
        let mut t = (field << 3) | 2;
        loop {
            let mut b = (t & 0x7F) as u8;
            t >>= 7;
            if t != 0 {
                b |= 0x80;
            }
            tag.push(b);
            if t == 0 {
                break;
            }
        }
        let mut len = data.len();
        loop {
            let mut b = (len & 0x7F) as u8;
            len >>= 7;
            if len != 0 {
                b |= 0x80;
            }
            tag.push(b);
            if len == 0 {
                break;
            }
        }
        tag.extend_from_slice(data);
        tag
    }

    let mut usage_pb = Vec::new();
    usage_pb.extend(pb_varint(2, 500));
    usage_pb.extend(pb_varint(5, 100));
    usage_pb.extend(pb_varint(9, 50));
    usage_pb.extend(pb_varint(10, 200));
    usage_pb.extend(pb_bytes(11, b"resp-abc"));

    let mut chat_pb = Vec::new();
    chat_pb.extend(pb_bytes(4, &usage_pb));
    chat_pb.extend(pb_bytes(19, b"gemini-4-carbon"));
    let root_pb = pb_bytes(1, &chat_pb);

    conn.execute("INSERT INTO gen_metadata VALUES (0, ?)", [&root_pb])
        .unwrap();
    drop(conn);

    let db_entries = loaders::agy::parse_agy_db_file(&db_path);
    assert_eq!(db_entries.len(), 1);
    assert_eq!(db_entries[0].input_tokens, 500);
    assert_eq!(db_entries[0].output_tokens, 200);
    assert_eq!(db_entries[0].thinking_tokens, 50);
    assert_eq!(db_entries[0].project, "proto-proj");

    // Verify TokenBreakdown merges regular output + thinking without double-counting
    let agy_tb = TokenBreakdown::from_entry(&db_entries[0]);
    assert_eq!(agy_tb.input_tokens, 500);
    assert_eq!(agy_tb.cached_input_tokens, 100);
    assert_eq!(agy_tb.cache_write_tokens, 0);
    assert_eq!(agy_tb.output_tokens, 250);
    assert_eq!(agy_tb.thinking_tokens, 50);
    assert_eq!(agy_tb.total_tokens, 850);
    assert_eq!(agy_tb.total_tokens, db_entries[0].total_tokens());

    // Also verify discovery across ~/.gemini/antigravity/conversations and T3 Code ACP conversations
    let agy_core_dir = paths.gemini_dir.join("antigravity").join("conversations");
    let t3_acp_dir = paths
        .home_dir
        .join(".t3/userdata/providers/antigravity/inst1/antigravity-acp/conversations");
    fs::create_dir_all(&agy_core_dir).unwrap();
    fs::create_dir_all(&t3_acp_dir).unwrap();
    let core_db = agy_core_dir.join("conv2.db");
    let t3_db = t3_acp_dir.join("conv3.db");
    fs::copy(&db_path, &core_db).unwrap();
    fs::copy(&db_path, &t3_db).unwrap();

    let found_dbs = loaders::agy::collect_agy_db_files_for_config(&paths, &AppConfig::default());
    assert!(found_dbs.contains(&db_path));
    assert!(found_dbs.contains(&core_db));
    assert!(found_dbs.contains(&t3_db));

    // Verify `agy -p /usage --output-format json` parsing
    let cli_json = json!({
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [
                            {
                                "id": "gemini-weekly",
                                "window": "weekly",
                                "remaining_fraction": 0.7209358811378479,
                                "reset_time": "2026-12-06T05:08:06Z"
                            },
                            {
                                "id": "gemini-5h",
                                "window": "5h",
                                "remaining_fraction": 0,
                                "reset_time": "2026-11-29T20:08:06Z"
                            }
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "buckets": [
                            {
                                "id": "3p-weekly",
                                "window": "weekly",
                                "remaining_fraction": 1,
                                "reset_time": "1970-01-01T00:00:00Z"
                            },
                            {
                                "id": "3p-5h",
                                "window": "5h",
                                "remaining_fraction": 1,
                                "reset_time": "1970-01-01T00:00:00Z"
                            }
                        ]
                    }
                ]
            }
        }
    })
    .to_string();
    let parsed_cli = loaders::agy::parse_agy_cli_usage_json(&cli_json).expect("cli usage json");
    let gem = parsed_cli
        .pools
        .iter()
        .find(|p| p.id == "gemini")
        .expect("gemini pool");
    assert_eq!(gem.session_used_pct, Some(100.0));
    assert!(gem.session_resets_at.is_some());
    assert_eq!(gem.weekly_used_pct, Some(27.9));
    assert!(gem.weekly_resets_at.is_some());

    let c3p = parsed_cli
        .pools
        .iter()
        .find(|p| p.id == "claude-gpt")
        .expect("claude-gpt pool");
    assert_eq!(c3p.weekly_used_pct, Some(0.0));
    assert_eq!(c3p.weekly_resets_at, None);
}

#[test]
fn test_grok_and_muse_loaders() {
    let (_tmp, paths) = isolated_paths();
    let now = Utc::now();
    let period_end = (now + Duration::days(3)).to_rfc3339();

    let grok_logs = paths.grok_dir.join("logs");
    fs::create_dir_all(&grok_logs).unwrap();
    let g_lines = [
        json!({"msg":"session created","sid":"gs1","ts":now.to_rfc3339(),"ctx":{"cwd":"/work/grok-repo"}}),
        json!({"msg":"model changed","sid":"gs1","ts":now.to_rfc3339(),"ctx":{"model":"grok-4.6"}}),
        json!({"msg":"shell.turn.inference_done","sid":"gs1","ts":now.to_rfc3339(),"ctx":{"loop_index":0,"prompt_tokens":1000,"cached_prompt_tokens":400,"completion_tokens":250}}),
        json!({"msg":"billing: fetched credits config","ts":now.to_rfc3339(),"ctx":{"subscriptionTier":"SuperGrok","config":{"creditUsagePercent":37.5,"currentPeriod":{"end":period_end}}}}),
    ];
    fs::write(
        grok_logs.join("unified.jsonl"),
        g_lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();

    let gq = loaders::grok::load_quota(&paths, now);
    assert!(gq.available);
    assert_eq!(gq.weekly.as_ref().unwrap().used_percent, Some(37.5));
    assert_eq!(gq.badge.as_deref(), Some("SuperGrok"));
    let ge = loaders::grok::load_entries(&paths);
    assert_eq!(ge.len(), 1);
    assert_eq!(ge[0].input_tokens, 600);
    assert_eq!(ge[0].output_tokens, 250);
    assert_eq!(TokenBreakdown::from_entry(&ge[0]).total_tokens, 1250);

    // Muse session journal
    let muse_s = paths.muse_sessions_dir.join("a/b/c/ms1");
    fs::create_dir_all(&muse_s).unwrap();
    let m_lines = [
        json!({"payload_type":"runtime.session.metadata","payload":{"record":{"workspace_root":"/work/muse-app"}}}),
        json!({"id":"rec-1","recorded_at":now.timestamp_micros(),"payload_type":"runtime.session","payload":{"kind":"run","event":{"kind":"model_completed","model":"muse-spark-1.3","usage":{"input_tokens":2000,"output_tokens":300,"cache_read_tokens":500,"cache_write_tokens":100}}}}),
    ];
    fs::write(
        muse_s.join("session.jsonl"),
        m_lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();

    let me = loaders::muse::parse_muse_session_file(&muse_s.join("session.jsonl"));
    assert_eq!(me.len(), 1);
    assert_eq!(me[0].input_tokens, 1400);
    assert_eq!(me[0].project, "muse-app");
    let mtb = TokenBreakdown::from_entry(&me[0]);
    assert_eq!(mtb.input_tokens, 1400);
    assert_eq!(mtb.cached_input_tokens, 500);
    assert_eq!(mtb.cache_write_tokens, 100);
    assert_eq!(mtb.output_tokens, 300);
    assert_eq!(mtb.total_tokens, 2300);
}

#[test]
fn test_model_canonicalization_and_rolling_windows_and_config_migration() {
    let (_tmp, paths) = isolated_paths();

    // 1. Model canonicalization & friendly display naming
    assert_eq!(
        canonicalize_model("anthropic/claude-sonnet-4-5-20250929-v1:0", ProviderId::Claude),
        (
            "claude-sonnet-4-5".into(),
            "Claude Sonnet 4.5".into(),
            ProviderId::Claude
        )
    );
    assert_eq!(
        canonicalize_model("claude-opus-4-6-20260215", ProviderId::Claude),
        (
            "claude-opus-4-6".into(),
            "Claude Opus 4.6".into(),
            ProviderId::Claude
        )
    );
    assert_eq!(
        canonicalize_model("Gemini 4 Carbon (High)", ProviderId::Agy),
        (
            "gemini-4-carbon".into(),
            "Gemini 4 Carbon".into(),
            ProviderId::Agy
        )
    );
    assert_eq!(
        canonicalize_model("google/gemini-4-neon-xhigh", ProviderId::Agy),
        (
            "gemini-4-neon".into(),
            "Gemini 4 Neon".into(),
            ProviderId::Agy
        )
    );
    assert_eq!(
        canonicalize_model("vertex_ai/gemini-3.8-flash-medium", ProviderId::Agy),
        (
            "gemini-3.8-flash".into(),
            "Gemini 3.8 Flash".into(),
            ProviderId::Agy
        )
    );
    assert_eq!(
        canonicalize_model("openai/gpt-5.3-codex-tiered", ProviderId::Codex),
        (
            "gpt-5.3-codex".into(),
            "GPT-5.3 Codex".into(),
            ProviderId::Codex
        )
    );
    assert_eq!(
        canonicalize_model("claude-opus-5-5-medium", ProviderId::Claude),
        (
            "claude-opus-5-5".into(),
            "Claude Opus 5.5".into(),
            ProviderId::Claude
        )
    );

    // 2. Rolling 24h / 7d / 30d window aggregation + merging variants of same model
    let now = Utc::now();
    let entries = vec![
        UsageEntry {
            timestamp: now - Duration::hours(2),
            provider: ProviderId::Agy,
            session_id: "a1".into(),
            dedup_key: "k1".into(),
            model: "Gemini 4 Carbon (High)".into(),
            input_tokens: 100_000,
            output_tokens: 20_000,
            cache_creation_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_read_tokens: 500_000,
            thinking_tokens: 10_000,
            cost_usd: None,
            project: "p".into(),
        },
        UsageEntry {
            timestamp: now - Duration::hours(5),
            provider: ProviderId::Agy,
            session_id: "a2".into(),
            dedup_key: "k2".into(),
            model: "google/gemini-4-carbon-low".into(),
            input_tokens: 50_000,
            output_tokens: 10_000,
            cache_creation_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_read_tokens: 200_000,
            thinking_tokens: 5_000,
            cost_usd: None,
            project: "p".into(),
        },
        UsageEntry {
            timestamp: now - Duration::hours(72), // 3d ago: in 7d & 30d, outside 24h
            provider: ProviderId::Codex,
            session_id: "c1".into(),
            dedup_key: "k3".into(),
            model: "gpt-5.3-codex".into(),
            input_tokens: 400_000,
            output_tokens: 100_000,
            cache_creation_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_read_tokens: 1_500_000,
            thinking_tokens: 0,
            cost_usd: None,
            project: "p".into(),
        },
        UsageEntry {
            timestamp: now - Duration::days(20), // 20d ago: in 30d only
            provider: ProviderId::Claude,
            session_id: "l1".into(),
            dedup_key: "k4".into(),
            model: "claude-opus-4-6-20260215".into(),
            input_tokens: 200_000,
            output_tokens: 50_000,
            cache_creation_tokens: 50_000,
            cache_creation_1h_tokens: 0,
            cache_read_tokens: 3_000_000,
            thinking_tokens: 0,
            cost_usd: None,
            project: "p".into(),
        },
        UsageEntry {
            timestamp: now - Duration::days(35), // 35d ago: outside all rolling windows
            provider: ProviderId::Claude,
            session_id: "l2".into(),
            dedup_key: "k5".into(),
            model: "claude-sonnet-4-5".into(),
            input_tokens: 999_999,
            output_tokens: 999_999,
            cache_creation_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_read_tokens: 0,
            thinking_tokens: 0,
            cost_usd: None,
            project: "p".into(),
        },
    ];

    let mut pricing = PricingEngine::load(&paths, false);
    let windows = aggregate_history(&entries, &mut pricing, now);

    // 24h has only merged Gemini 4 Carbon: (100k+20k+500k+10k) + (50k+10k+200k+5k) = 895_000
    assert_eq!(windows.hours_24.totals.total_tokens, 895_000);
    assert_eq!(windows.hours_24.totals.thinking_tokens, 15_000);
    assert_eq!(windows.hours_24.totals.output_tokens, 45_000);
    assert_eq!(windows.hours_24.top_models.len(), 1);
    assert_eq!(windows.hours_24.top_models[0].model_key, "gemini-4-carbon");
    assert_eq!(windows.hours_24.top_models[0].display_name, "Gemini 4 Carbon");
    assert_eq!(windows.hours_24.top_models[0].tokens.total_tokens, 895_000);

    // 7d adds GPT-5.3 Codex (2,000,000), which becomes #1
    assert_eq!(windows.days_7.totals.total_tokens, 2_895_000);
    assert_eq!(windows.days_7.top_models.len(), 2);
    assert_eq!(windows.days_7.top_models[0].model_key, "gpt-5.3-codex");
    assert_eq!(windows.days_7.top_models[1].model_key, "gemini-4-carbon");

    // 30d adds Claude Opus 4.6 (3,300,000), excludes 35d-old Sonnet
    assert_eq!(windows.days_30.totals.total_tokens, 6_195_000);
    assert_eq!(windows.days_30.top_models.len(), 3);
    assert_eq!(windows.days_30.top_models[0].model_key, "claude-opus-4-6");
    assert!(windows.days_30.cost_usd > windows.days_7.cost_usd);

    // 3. Legacy `project_window` migration and `cycle_usage_window`
    for (raw, expected) in [
        ("1d", "24h"),
        ("today", "24h"),
        ("yesterday", "24h"),
        ("7d", "7d"),
        ("30d", "30d"),
        ("all", "30d"),
    ] {
        fs::write(
            paths.config_file(),
            serde_json::to_vec(&json!({ "project_window": raw })).unwrap(),
        )
        .unwrap();
        let loaded = AppConfig::load(&paths);
        assert_eq!(loaded.usage_window, expected, "migration failed for {}", raw);
    }

    let mut cfg = AppConfig::default();
    assert_eq!(cfg.usage_window, "24h");
    cfg.cycle_usage_window();
    assert_eq!(cfg.usage_window, "7d");
    cfg.cycle_usage_window();
    assert_eq!(cfg.usage_window, "30d");
    cfg.cycle_usage_window();
    assert_eq!(cfg.usage_window, "24h");

    assert_eq!(
        expand_tilde("~/.gemini-work", Path::new("/home/alice")),
        Path::new("/home/alice/.gemini-work")
    );
}

#[test]
fn test_multi_account_isolation_passive_retention_and_multi_dir() {
    let (_tmp, paths) = isolated_paths();
    let now = Utc::now();
    let fut_5h = (now + Duration::hours(3)).timestamp();
    let fut_7d = (now + Duration::days(4)).timestamp();

    // --- A. Antigravity passive retention across google_accounts.json switch ---
    fs::create_dir_all(&paths.gemini_dir).unwrap();
    fs::write(
        paths.gemini_dir.join("google_accounts.json"),
        serde_json::to_vec(&json!({ "active": "alice@gmail.com" })).unwrap(),
    )
    .unwrap();
    let agy_quota_a = loaders::agy::CachedAgyQuota {
        fetched_at: now.to_rfc3339(),
        pools: vec![loaders::agy::CachedAgyPool {
            id: "gemini".into(),
            session_used_pct: Some(42.0),
            session_resets_at: Some(fut_5h),
            weekly_used_pct: Some(25.0),
            weekly_resets_at: Some(fut_7d),
        }],
        tier: None,
        status_note: None,
    };
    fs::write(
        paths.cache_dir.join("agy_quota_cache.json"),
        serde_json::to_vec(&agy_quota_a).unwrap(),
    )
    .unwrap();

    let cfg = AppConfig::default();
    let first_agy = loaders::agy::load_quotas(&paths, &cfg, "gemini", now, false);
    assert_eq!(first_agy.len(), 1);
    assert!(first_agy[0].is_active);
    assert_eq!(first_agy[0].account_label.as_deref(), Some("alice@…"));
    assert_eq!(first_agy[0].session.as_ref().unwrap().used_percent, Some(42.0));

    // Switch ~/.gemini/google_accounts.json to bob@work.com
    fs::write(
        paths.gemini_dir.join("google_accounts.json"),
        serde_json::to_vec(&json!({ "active": "bob@work.com" })).unwrap(),
    )
    .unwrap();
    let agy_quota_b = loaders::agy::CachedAgyQuota {
        fetched_at: now.to_rfc3339(),
        pools: vec![loaders::agy::CachedAgyPool {
            id: "gemini".into(),
            session_used_pct: Some(10.0),
            session_resets_at: Some(fut_5h),
            weekly_used_pct: Some(5.0),
            weekly_resets_at: Some(fut_7d),
        }],
        tier: None,
        status_note: None,
    };
    loaders::agy::save_account_snapshot(&paths, "bob@work.com", "bob@…", &agy_quota_b);

    let after_switch = loaders::agy::load_quotas(&paths, &cfg, "gemini", now, false);
    assert_eq!(after_switch.len(), 2);
    assert!(after_switch[0].is_active);
    assert_eq!(after_switch[0].account_label.as_deref(), Some("bob@…"));
    assert_eq!(
        after_switch[0].session.as_ref().unwrap().used_percent,
        Some(10.0)
    );
    // Account A is preserved passively with its original 42% used quota
    let alice = after_switch
        .iter()
        .find(|a| a.account_label.as_deref() == Some("alice@…"))
        .expect("passive alice account retained");
    assert!(!alice.is_active);
    assert_eq!(alice.session.as_ref().unwrap().used_percent, Some(42.0));

    // --- B. Codex auth.json JWT decoding, cc-switch isolation, and configured multi-CODEX_HOME ---
    fs::create_dir_all(paths.codex_dir.join("sessions")).unwrap();
    let jwt_a = make_fake_jwt(&json!({
        "email": "plus1@example.com",
        "https://api.openai.com/auth": { "chatgpt_plan_type": "plus" }
    }));
    fs::write(
        paths.codex_dir.join("auth.json"),
        serde_json::to_vec(&json!({
            "tokens": {
                "account_id": "acct-alpha-111",
                "access_token": "SECRET_ACCESS_TOKEN_MUST_NOT_LEAK",
                "refresh_token": "SECRET_REFRESH_TOKEN_MUST_NOT_LEAK",
                "id_token": jwt_a
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let old_ts = (now - Duration::minutes(10)).to_rfc3339();
    let cx_line_a = [
        json!({"type":"session_meta","payload":{"id":"cx-a","timestamp":old_ts,"cwd":"/work/a","model":"gpt-5.3-codex"}}),
        json!({"type":"event_msg","timestamp":old_ts,"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":500,"cached_input_tokens":100,"output_tokens":50}},"rate_limits":{"limit_id":"codex","primary":{"used_percent":33.0,"resets_at":fut_5h,"window_minutes":300},"secondary":{"used_percent":20.0,"resets_at":fut_7d,"window_minutes":10080}}}}),
    ];
    fs::write(
        paths.codex_dir.join("sessions").join("rollout-a.jsonl"),
        cx_line_a
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();

    // Add a second independent CODEX_HOME directory via AppConfig::accounts
    let codex_dir_2 = paths.home_dir.join(".codex-team");
    fs::create_dir_all(codex_dir_2.join("sessions")).unwrap();
    let cx_line_2 = [
        json!({"type":"session_meta","payload":{"id":"cx-team","timestamp":now.to_rfc3339(),"cwd":"/work/b","model":"gpt-5.4"}}),
        json!({"type":"event_msg","timestamp":now.to_rfc3339(),"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":800,"cached_input_tokens":200,"output_tokens":100}},"rate_limits":{"limit_id":"codex","primary":{"used_percent":77.0,"resets_at":fut_5h,"window_minutes":300},"secondary":{"used_percent":55.0,"resets_at":fut_7d,"window_minutes":10080}}}}),
    ];
    fs::write(
        codex_dir_2.join("sessions").join("rollout-b.jsonl"),
        cx_line_2
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();

    let mut multi_cfg = AppConfig::default();
    multi_cfg.accounts.push(AccountProfileConfig::new_path(
        ProviderId::Codex,
        "team".into(),
        "Team Dir".into(),
        "~/.codex-team".into(),
    ));
    multi_cfg.normalize();

    let codex_q1 = loaders::codex::load_quotas(&paths, &multi_cfg, now, false);
    assert_eq!(codex_q1.len(), 2);
    assert!(codex_q1[0].is_active);
    assert_eq!(codex_q1[0].account_label.as_deref(), Some("plus1@…"));
    assert_eq!(codex_q1[0].session.as_ref().unwrap().used_percent, Some(33.0));
    assert!(!codex_q1[1].is_active);
    assert_eq!(codex_q1[1].account_label.as_deref(), Some("Team Dir"));
    assert_eq!(codex_q1[1].session.as_ref().unwrap().used_percent, Some(77.0));

    // Verify ZERO secret tokens were written into ~/.cache/waybar-usage/accounts/codex/
    for entry in fs::read_dir(paths.accounts_cache_dir(ProviderId::Codex))
        .unwrap()
        .flatten()
    {
        let content = fs::read_to_string(entry.path()).unwrap();
        assert!(!content.contains("SECRET_ACCESS_TOKEN"));
        assert!(!content.contains("SECRET_REFRESH_TOKEN"));
    }

    // Verify history entries are collected across BOTH CODEX_HOME directories
    let all_cx_files = loaders::codex::collect_codex_jsonl_files_for_config(&paths, &multi_cfg);
    assert_eq!(all_cx_files.len(), 2);

    // Simulate external `cc-switch` replacing ~/.codex/auth.json with account B (no new logs yet)
    let jwt_b = make_fake_jwt(&json!({ "email": "plus2@example.com" }));
    fs::write(
        paths.codex_dir.join("auth.json"),
        serde_json::to_vec(&json!({
            "tokens": {
                "account_id": "acct-beta-222",
                "access_token": "SECRET_BETA",
                "id_token": jwt_b
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let codex_q2 = loaders::codex::load_quotas(&paths, &multi_cfg, now, false);
    // Account B is now active, does NOT inherit A's 10m-old 33% log, while A is retained passively!
    assert_eq!(codex_q2.len(), 3);
    assert!(codex_q2[0].is_active);
    assert_eq!(codex_q2[0].account_label.as_deref(), Some("plus2@…"));
    assert!(!codex_q2[0].available);
    let retained_a = codex_q2
        .iter()
        .find(|a| a.account_label.as_deref() == Some("plus1@…"))
        .expect("plus1 retained after cc-switch");
    assert!(!retained_a.is_active);
    assert_eq!(retained_a.session.as_ref().unwrap().used_percent, Some(33.0));

    // Verify Codex wham/usage JSON parser
    let wham_payload = json!({
        "plan_type": "pro",
        "rate_limit": {
            "primary_window": { "used_percent": 18.0, "limit_window_seconds": 18000, "reset_at": fut_5h },
            "secondary_window": { "used_percent": 42.0, "limit_window_seconds": 604800, "reset_at": fut_7d }
        }
    });
    let wham_snap =
        loaders::codex::parse_wham_usage_response(&wham_payload, "beta", "Beta", now).unwrap();
    assert_eq!(wham_snap.session.as_ref().unwrap().used_percent, Some(18.0));
    assert_eq!(wham_snap.weekly.as_ref().unwrap().used_percent, Some(42.0));
    assert_eq!(wham_snap.badge.as_deref(), Some("pro"));

    // --- C. Claude multi-account UUID snapshot + configured additional CLAUDE_CONFIG_DIR ---
    fs::create_dir_all(&paths.claude_dir).unwrap();
    fs::write(
        &paths.claude_json,
        serde_json::to_vec(&json!({
            "oauthAccount": {
                "accountUuid": "uuid-claude-main",
                "emailAddress": "main@anthropic.test"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        paths.claude_dir.join("usage-status.json"),
        serde_json::to_vec(&json!({
            "rate_limits": {
                "five_hour": { "used_percentage": 25.0, "resets_at": fut_5h },
                "seven_day": { "used_percentage": 40.0, "resets_at": fut_7d }
            },
            "_received_at": now.to_rfc3339(),
            "_rate_limits_account_uuid": "uuid-claude-main"
        }))
        .unwrap(),
    )
    .unwrap();

    let claude_work = paths.home_dir.join(".claude-work");
    fs::create_dir_all(&claude_work).unwrap();
    fs::write(
        claude_work.join("usage-status.json"),
        serde_json::to_vec(&json!({
            "rate_limits": {
                "five_hour": { "used_percentage": 60.0, "resets_at": fut_5h },
                "seven_day": { "used_percentage": 15.0, "resets_at": fut_7d }
            },
            "_received_at": now.to_rfc3339()
        }))
        .unwrap(),
    )
    .unwrap();

    let mut claude_cfg = AppConfig::default();
    claude_cfg.accounts.push(AccountProfileConfig::new_path(
        ProviderId::Claude,
        "work".into(),
        "Work Claude".into(),
        "~/.claude-work".into(),
    ));
    claude_cfg.normalize();

    let claude_qs = loaders::claude::load_quotas(&paths, &claude_cfg, now);
    assert_eq!(claude_qs.len(), 2);
    assert!(claude_qs[0].is_active);
    assert_eq!(claude_qs[0].account_label.as_deref(), Some("main@…"));
    assert_eq!(claude_qs[0].session.as_ref().unwrap().used_percent, Some(25.0));
    assert!(!claude_qs[1].is_active);
    assert_eq!(claude_qs[1].account_label.as_deref(), Some("Work Claude"));
    assert_eq!(claude_qs[1].session.as_ref().unwrap().used_percent, Some(60.0));
}

#[test]
fn test_pricing_burn_notifier_and_hook_setup() {
    let (_tmp, paths) = isolated_paths();
    let mut engine = PricingEngine::load(&paths, false);
    assert!(engine.lookup("Claude Opus 4.6").is_some());
    assert!(engine.lookup("Gemini 4 Carbon (High)").is_some());
    assert!(engine.lookup("Gemini 4 Neon").is_some());
    assert!(engine.lookup("anthropic/claude-sonnet-4-5-20250929-v1:0").is_some());

    // Burn-rate slope forecast isolated per account key
    let mut burn = BurnRateStore::default();
    for i in 0..6 {
        burn.record(
            "codex:plus1:session",
            1000.0 + (i as f64) * 100.0,
            50.0 + (i as f64) * 2.0,
        );
        burn.record(
            "codex:plus2:session",
            1000.0 + (i as f64) * 100.0,
            10.0,
        );
    }
    let forecast_p1 = burn
        .forecast_seconds("codex:plus1:session", 600.0, 300.0)
        .expect("forecast plus1");
    assert!((forecast_p1 - 2000.0).abs() < 1.0);
    assert!(burn.forecast_seconds("codex:plus2:session", 600.0, 300.0).is_none());

    // Notifier threshold crossings & reset recovery
    let mut notifier = NotifierStore::default();
    let mk_row = |pct: f64, reset_done: bool| QuotaRowView {
        title: "5h".into(),
        raw_percent: Some(pct),
        display_percent: Some(if reset_done { 0.0 } else { pct }),
        percent_text: format!("{}%", pct as i32),
        reset_text: String::new(),
        resets_at: Some(9999999999),
        reset_done,
        available: true,
        severity: QuotaSeverity::from_percent(Some(pct)),
        burn_warning: false,
        empty_in_secs: None,
    };

    assert_eq!(
        notifier.update_one("claude:acc1:session", "Claude", &mk_row(75.0, false), &[80, 90]),
        None
    );
    assert_eq!(
        notifier
            .update_one("claude:acc1:session", "Claude", &mk_row(92.0, false), &[80, 90])
            .unwrap()
            .kind,
        NotifyKind::Warn(90)
    );
    // Repeat at 94% should NOT re-fire 90%
    assert_eq!(
        notifier.update_one("claude:acc1:session", "Claude", &mk_row(94.0, false), &[80, 90]),
        None
    );
    // Depleted at 100%
    assert_eq!(
        notifier
            .update_one("claude:acc1:session", "Claude", &mk_row(100.0, false), &[80, 90])
            .unwrap()
            .kind,
        NotifyKind::Depleted
    );
    // Window reset drops to 0% -> Restored!
    assert_eq!(
        notifier
            .update_one("claude:acc1:session", "Claude", &mk_row(0.0, false), &[80, 90])
            .unwrap()
            .kind,
        NotifyKind::Restored
    );

    // Multi-account notifications include account label in channel_label
    let cfg = AppConfig {
        notify_thresholds: vec![80.0],
        ..AppConfig::default()
    };
    let mock_state = build_dashboard_state(&paths, &cfg, false, true);
    let mut multi_notif = NotifierStore::default();
    let events = multi_notif.evaluate(&mock_state, &cfg);
    // Antigravity "Personal" is at 83% used (>= 80% threshold) and AGY has 2 mock accounts
    let agy_ev = events
        .iter()
        .find(|e| e.channel_label.contains("Antigravity"))
        .expect("AGY multi-account alert");
    assert!(agy_ev.channel_label.contains("Personal"));

    // Hook setup & backup restoration
    fs::create_dir_all(&paths.claude_dir).unwrap();
    fs::write(
        paths.claude_dir.join("settings.json"),
        serde_json::to_vec(&json!({
            "statusLine": { "type": "command", "command": "echo custom-sl" }
        }))
        .unwrap(),
    )
    .unwrap();

    setup_hooks(&paths, Path::new("/usr/local/bin/waybar-usage")).unwrap();
    assert!(is_claude_hook_installed(&paths));

    unsetup_hooks(&paths).unwrap();
    assert!(!is_claude_hook_installed(&paths));
    let restored: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(paths.claude_dir.join("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        restored["statusLine"]["command"].as_str(),
        Some("echo custom-sl")
    );
}

#[test]
fn test_mock_dashboard_waybar_active_only_and_status_json() {
    let (_tmp, paths) = isolated_paths();
    let cfg = AppConfig::default();
    let state = build_dashboard_state(&paths, &cfg, false, true);

    assert!(state.windows.hours_24.totals.total_tokens > 0);
    assert!(state.windows.hours_24.cost_usd > 0.0);
    assert!(
        state.windows.days_7.totals.total_tokens > state.windows.hours_24.totals.total_tokens
    );
    assert!(
        state.windows.days_30.totals.total_tokens > state.windows.days_7.totals.total_tokens
    );

    // Mock mode exposes 2 accounts for Antigravity and 2 accounts for Codex
    let agy_card = state
        .cards
        .iter()
        .find(|c| c.provider == ProviderId::Agy)
        .unwrap();
    assert_eq!(agy_card.accounts.len(), 2);
    assert_eq!(agy_card.active_account().unwrap().label, "Personal");

    let codex_card = state
        .cards
        .iter()
        .find(|c| c.provider == ProviderId::Codex)
        .unwrap();
    assert_eq!(codex_card.accounts.len(), 2);
    assert_eq!(codex_card.active_account().unwrap().label, "Plus #1");

    // Waybar top bar & hover tooltip MUST render active account ONLY and show Model Leaderboard
    let wb = render_waybar_output(&state, &cfg, true);
    assert!(wb.text.contains("17%")); // Antigravity Personal: 83% used -> 17% remaining (critical)
    assert!(wb.text.contains("WaybarUsageIcons"));
    assert!(wb.class.contains(&"critical".to_string()));
    assert_eq!(wb.percentage, 17);
    assert!(wb.tooltip.contains("Claude Code"));
    assert!(wb.tooltip.contains("Claude Opus 4.6"));
    assert!(wb.tooltip.contains("GPT-5.3 Codex"));
    assert!(wb.tooltip.contains("Gemini 4 Carbon"));
    // Non-active accounts must NEVER be listed in Waybar bar or hover tooltip
    assert!(!wb.text.contains("Work Pro"));
    assert!(!wb.tooltip.contains("Work Pro"));
    assert!(!wb.tooltip.contains("Plus #2"));

    // Verify remaining percent formatting edge cases
    assert_eq!(crate::models::format_whole_remaining(0.0), "0");
    assert_eq!(crate::models::format_whole_remaining(0.2), "0");
    assert_eq!(crate::models::format_whole_remaining(0.6), "1");
    assert_eq!(crate::models::format_whole_remaining(72.1), "72");
    assert_eq!(crate::models::format_whole_remaining(99.4), "99");
    assert_eq!(crate::models::format_whole_remaining(99.8), "100");
    assert_eq!(crate::models::format_whole_remaining(100.0), "100");
    assert_eq!(
        QuotaSeverity::from_percent(Some(99.8)),
        QuotaSeverity::Exhausted
    );

    // Verify embedded brand icon font and SVG coloring
    assert!(crate::icons::ICON_FONT_BYTES.starts_with(&[0x00, 0x01, 0x00, 0x00]));
    for p in ProviderId::ALL {
        let svg = crate::icons::brand_svg_colored(p, p.brand_hex());
        assert!(svg.contains("<svg") && svg.contains(p.brand_hex()));
        assert!(!svg.contains("currentColor"));
    }

    // Verify M-unit token formatting
    assert_eq!(crate::models::format_tokens_m(0), "0M");
    assert_eq!(crate::models::format_tokens_m(500), "<0.001M");
    assert_eq!(crate::models::format_tokens_m(4_200), "0.004M");
    assert_eq!(crate::models::format_tokens_m(450_000), "0.45M");
    assert_eq!(crate::models::format_tokens_m(12_340_000), "12.34M");
    assert_eq!(crate::models::format_tokens_m(125_600_000), "125.6M");

    // Verify status --json schema v2 (multi-account + 24h/7d/30d TokenBreakdown + backward-compatible keys)
    let status_json = build_status_json_payload(&state);
    assert_eq!(status_json["schema_version"], 2);
    assert_eq!(
        status_json["agents"][ProviderId::Claude.status_key()]["available"],
        true
    );
    assert_eq!(
        status_json["agents"][ProviderId::Agy.status_key()]["five_hour"]["remaining_percent"],
        17.0
    );
    assert_eq!(
        status_json["agents"][ProviderId::Agy.status_key()]["accounts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        status_json["agents"][ProviderId::Codex.status_key()]["accounts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(status_json["windows"]["24h"]["totals"]["total_tokens"].as_u64().unwrap() > 0);
    assert!(status_json["windows"]["7d"]["totals"]["total_tokens"].as_u64().unwrap() > 0);
    assert!(status_json["windows"]["30d"]["totals"]["total_tokens"].as_u64().unwrap() > 0);
    assert!(status_json["windows"]["24h"]["totals"]["cached_input_tokens"].is_u64());
    assert!(status_json["today"]["tokens"].as_u64().unwrap() > 0);
}

#[test]
fn test_antigravity_tools_interop_oauth_callback_and_dedup() {
    let (_tmp, paths) = isolated_paths();
    let now = Utc::now();
    let fut_5h = (now + Duration::hours(4)).to_rfc3339();
    let fut_7d = (now + Duration::days(6)).to_rfc3339();

    // 1. Create realistic ~/.antigravity_tools/accounts.json + 3 per-account files (1 disabled)
    let at_accounts_dir = paths.antigravity_tools_dir.join("accounts");
    fs::create_dir_all(&at_accounts_dir).unwrap();
    fs::write(
        paths.antigravity_tools_dir.join("accounts.json"),
        serde_json::to_vec_pretty(&json!({
            "version": "2.0",
            "current_account_id": "uuid-acc-1",
            "current_agy_account_id": "uuid-acc-1",
            "accounts": [
                { "id": "uuid-acc-1", "email": "alpha@gmail.com", "name": "Alpha", "disabled": false },
                { "id": "uuid-acc-2", "email": "beta@gmail.com", "name": "Beta", "disabled": false },
                { "id": "uuid-acc-3", "email": "disabled@gmail.com", "name": "Disabled", "disabled": true }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    fs::write(
        at_accounts_dir.join("uuid-acc-1.json"),
        serde_json::to_vec_pretty(&json!({
            "id": "uuid-acc-1",
            "email": "alpha@gmail.com",
            "disabled": false,
            "token": {
                "access_token": "SECRET_AT_ACCESS_ALPHA",
                "refresh_token": "SECRET_AT_REFRESH_ALPHA",
                "expiry_timestamp": (now + Duration::hours(1)).timestamp(),
                "project_id": "proj-alpha-1"
            },
            "quota": {
                "last_updated": (now - Duration::seconds(60)).timestamp(),
                "subscription_tier": "PRO",
                "is_forbidden": false,
                "quota_groups": [
                    {
                        "display_name": "Gemini Models",
                        "buckets": [
                            { "bucket_id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.60, "reset_time": fut_7d },
                            { "bucket_id": "gemini-5h", "window": "5h", "remaining_fraction": 0.40, "reset_time": fut_5h }
                        ]
                    },
                    {
                        "display_name": "Claude and GPT models",
                        "buckets": [
                            { "bucket_id": "3p-weekly", "window": "weekly", "remaining_fraction": 1.0, "reset_time": "" },
                            { "bucket_id": "3p-5h", "window": "5h", "remaining_fraction": 1.0, "reset_time": "" }
                        ]
                    }
                ]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    fs::write(
        at_accounts_dir.join("uuid-acc-2.json"),
        serde_json::to_vec_pretty(&json!({
            "id": "uuid-acc-2",
            "email": "beta@gmail.com",
            "disabled": false,
            "token": {
                "access_token": "SECRET_AT_ACCESS_BETA",
                "refresh_token": "SECRET_AT_REFRESH_BETA",
                "expiry_timestamp": (now + Duration::hours(1)).timestamp(),
                "project_id": "proj-beta-2"
            },
            "quota": {
                "last_updated": (now - Duration::seconds(30)).timestamp(),
                "subscription_tier": "ULTRA",
                "is_forbidden": false,
                "quota_groups": [
                    {
                        "display_name": "Gemini Models",
                        "buckets": [
                            { "bucket_id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.90, "reset_time": fut_7d },
                            { "bucket_id": "gemini-5h", "window": "5h", "remaining_fraction": 0.85, "reset_time": fut_5h }
                        ]
                    }
                ]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Also set ~/.gemini/google_accounts.json to alpha@gmail.com to verify exact email deduplication!
    fs::create_dir_all(&paths.gemini_dir).unwrap();
    fs::write(
        paths.gemini_dir.join("google_accounts.json"),
        serde_json::to_vec(&json!({ "active": "alpha@gmail.com" })).unwrap(),
    )
    .unwrap();

    let cfg = AppConfig::default();
    let loaded = loaders::agy::load_quotas(&paths, &cfg, "gemini", now, false);
    assert_eq!(loaded.len(), 2, "disabled account skipped and alpha deduplicated");
    assert!(loaded[0].is_active);
    assert_eq!(loaded[0].account_label.as_deref(), Some("alpha@…"));
    assert_eq!(loaded[0].badge.as_deref(), Some("PRO"));
    assert_eq!(loaded[0].session.as_ref().unwrap().used_percent, Some(60.0));
    assert_eq!(loaded[0].weekly.as_ref().unwrap().used_percent, Some(40.0));

    assert!(!loaded[1].is_active);
    assert_eq!(loaded[1].account_label.as_deref(), Some("beta@…"));
    assert_eq!(loaded[1].badge.as_deref(), Some("ULTRA"));
    assert_eq!(loaded[1].session.as_ref().unwrap().used_percent, Some(15.0));
    assert_eq!(loaded[1].weekly.as_ref().unwrap().used_percent, Some(10.0));

    // Verify ZERO tokens leaked into ~/.cache/waybar-usage/accounts/agy/
    for entry in fs::read_dir(paths.accounts_cache_dir(ProviderId::Agy))
        .unwrap()
        .flatten()
    {
        let txt = fs::read_to_string(entry.path()).unwrap();
        assert!(!txt.contains("SECRET_AT_ACCESS"));
        assert!(!txt.contains("SECRET_AT_REFRESH"));
    }

    // 2. Verify ignored_agy_accounts hides external read-only account without touching ~/.antigravity_tools
    let mut cfg_ignore = AppConfig::default();
    cfg_ignore
        .ignored_agy_accounts
        .push("beta_gmail_com".to_string());
    cfg_ignore.normalize();
    let after_ignore = loaders::agy::load_quotas(&paths, &cfg_ignore, "gemini", now, false);
    assert_eq!(after_ignore.len(), 1);
    assert_eq!(after_ignore[0].account_label.as_deref(), Some("alpha@…"));
    assert!(at_accounts_dir.join("uuid-acc-2.json").is_file());

    // 3. Verify built-in OAuth config profile normalization & User-Agent override
    let mut oauth_cfg = AppConfig {
        agy_user_agent: Some("antigravity/4.5.0 linux/amd64".to_string()),
        ..AppConfig::default()
    };
    oauth_cfg.accounts.push(AccountProfileConfig {
        provider: ProviderId::Agy,
        id: "alpha@gmail.com".into(),
        label: "Alpha Custom".into(),
        path: String::new(),
        source: "oauth".into(),
        email_hint: Some("alpha@…".into()),
        project_id: Some("proj-alpha-1".into()),
        tier: Some("PRO".into()),
        enabled: true,
    });
    oauth_cfg.normalize();
    assert_eq!(oauth_cfg.accounts.len(), 1);
    assert!(oauth_cfg.accounts[0].is_oauth());
    assert_eq!(oauth_cfg.accounts[0].id, "alpha_gmail_com");
    assert_eq!(
        loaders::agy::resolve_agy_user_agent(Some(&oauth_cfg)),
        "antigravity/4.5.0 linux/amd64"
    );

    // Merged view picks up custom label from OAuth profile while deduplicating with alpha@gmail.com
    let merged_custom = loaders::agy::load_quotas(&paths, &oauth_cfg, "gemini", now, false);
    assert_eq!(merged_custom.len(), 2);
    assert_eq!(merged_custom[0].account_label.as_deref(), Some("Alpha Custom"));
    assert!(merged_custom[0].is_active);

    // 4. Verify OAuth HTTP callback parser
    assert_eq!(
        loaders::agy::parse_oauth_callback_request(
            "GET /oauth-callback?code=4%2F0AfJohX_test&state=abc123 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "abc123"
        ),
        Ok(Some("4/0AfJohX_test".to_string()))
    );
    assert_eq!(
        loaders::agy::parse_oauth_callback_request("GET /favicon.ico HTTP/1.1\r\n", "abc123"),
        Ok(None)
    );
    assert!(
        loaders::agy::parse_oauth_callback_request(
            "GET /oauth-callback?code=abc&state=wrong HTTP/1.1\r\n",
            "abc123"
        )
        .is_err()
    );
    assert!(
        loaders::agy::parse_oauth_callback_request(
            "GET /oauth-callback?error=access_denied&state=abc123 HTTP/1.1\r\n",
            "abc123"
        )
        .is_err()
    );
}
