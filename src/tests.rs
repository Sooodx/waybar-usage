use std::fs;
use std::path::Path;

use chrono::{Duration, Utc};
use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;

use crate::config::{AppConfig, DataPaths};
use crate::hook::{is_claude_hook_installed, setup_hooks, unsetup_hooks};
use crate::loaders;
use crate::models::{ProviderId, QuotaRowView, QuotaSeverity};
use crate::notify::{NotifyKind, NotifierStore};
use crate::pricing::PricingEngine;
use crate::quota::{BurnRateStore, build_dashboard_state, build_status_json_payload};
use crate::waybar::render_waybar_output;

fn isolated_paths() -> (TempDir, DataPaths) {
    let dir = TempDir::new().expect("tempdir");
    let paths = DataPaths::from_home(dir.path());
    fs::create_dir_all(&paths.config_dir).unwrap();
    fs::create_dir_all(&paths.cache_dir).unwrap();
    (dir, paths)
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

    let parsed = loaders::claude::parse_claude_jsonl_file(&jsonl, &paths.claude_dir.join("projects"));
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].output_tokens, 450);
    assert_eq!(parsed[0].project, "my-cool-repo");
    assert_eq!(parsed[1].model, "claude-haiku-4-5");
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

    // Protobuf encode: blob field 1 (chat_model) -> field 4 (usage: f2=500, f5=100, f9=50, f10=200, f11="resp-abc") & field 19 ("gemini-4-carbon")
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

    // Verify `agy -p /usage --output-format json` parsing (including weekly + 0 remaining + epoch-zero)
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
        g_lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n"),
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

    // Muse session journal
    let muse_s = paths.muse_sessions_dir.join("a/b/c/ms1");
    fs::create_dir_all(&muse_s).unwrap();
    let m_lines = [
        json!({"payload_type":"runtime.session.metadata","payload":{"record":{"workspace_root":"/work/muse-app"}}}),
        json!({"id":"rec-1","recorded_at":now.timestamp_micros(),"payload_type":"runtime.session","payload":{"kind":"run","event":{"kind":"model_completed","model":"muse-spark-1.3","usage":{"input_tokens":2000,"output_tokens":300,"cache_read_tokens":500,"cache_write_tokens":100}}}}),
    ];
    fs::write(
        muse_s.join("session.jsonl"),
        m_lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n"),
    )
    .unwrap();

    let me = loaders::muse::parse_muse_session_file(&muse_s.join("session.jsonl"));
    assert_eq!(me.len(), 1);
    assert_eq!(me[0].input_tokens, 1400);
    assert_eq!(me[0].project, "muse-app");
}

#[test]
fn test_pricing_burn_notifier_and_hook_setup() {
    let (_tmp, paths) = isolated_paths();
    let mut engine = PricingEngine::load(&paths, false);
    assert!(engine.lookup("Claude Opus 4.6").is_some());
    assert!(engine.lookup("Gemini 4 Carbon (High)").is_some());
    assert!(engine.lookup("anthropic/claude-sonnet-4-5-20250929-v1:0").is_some());

    // Burn-rate slope forecast
    let mut burn = BurnRateStore::default();
    for i in 0..6 {
        burn.record("claude:session:default", 1000.0 + (i as f64) * 100.0, 50.0 + (i as f64) * 2.0);
    }
    // 10% burned over 500s => 0.02%/s => remaining 40% takes 2000s
    let forecast = burn
        .forecast_seconds("claude:session:default", 600.0, 300.0)
        .expect("forecast");
    assert!((forecast - 2000.0).abs() < 1.0);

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
        notifier
            .update_one("claude:session:default", "Claude", &mk_row(75.0, false), &[80, 90]),
        None
    );
    assert_eq!(
        notifier
            .update_one("claude:session:default", "Claude", &mk_row(92.0, false), &[80, 90])
            .unwrap()
            .kind,
        NotifyKind::Warn(90)
    );
    // Repeat at 94% should NOT re-fire 90%
    assert_eq!(
        notifier.update_one("claude:session:default", "Claude", &mk_row(94.0, false), &[80, 90]),
        None
    );
    // Depleted at 100%
    assert_eq!(
        notifier
            .update_one("claude:session:default", "Claude", &mk_row(100.0, false), &[80, 90])
            .unwrap()
            .kind,
        NotifyKind::Depleted
    );
    // Window reset drops to 0% -> Restored!
    assert_eq!(
        notifier
            .update_one("claude:session:default", "Claude", &mk_row(0.0, false), &[80, 90])
            .unwrap()
            .kind,
        NotifyKind::Restored
    );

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
    let restored: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(paths.claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        restored["statusLine"]["command"].as_str(),
        Some("echo custom-sl")
    );
}

#[test]
fn test_mock_dashboard_waybar_and_status_json() {
    let (_tmp, paths) = isolated_paths();
    let cfg = AppConfig::default();
    let state = build_dashboard_state(&paths, &cfg, false, true);
    assert!(state.today.tokens > 0);
    assert!(state.today.cost_usd > 0.0);

    let wb = render_waybar_output(&state, &cfg, true);
    assert!(wb.text.contains("17%")); // Antigravity 83% used -> 17% remaining (critical)
    assert!(wb.text.contains("WaybarUsageIcons"));
    assert!(wb.class.contains(&"critical".to_string()));
    assert_eq!(wb.percentage, 17);
    assert!(wb.tooltip.contains("Claude Code"));
    assert!(wb.tooltip.contains("waybar-usage"));

    // Verify remaining percent formatting edge cases
    assert_eq!(crate::models::format_whole_remaining(0.0), "0");
    assert_eq!(crate::models::format_whole_remaining(0.2), "0");
    assert_eq!(crate::models::format_whole_remaining(0.6), "1");
    assert_eq!(crate::models::format_whole_remaining(72.1), "72");
    assert_eq!(crate::models::format_whole_remaining(99.4), "99");
    assert_eq!(crate::models::format_whole_remaining(99.8), "100");
    assert_eq!(crate::models::format_whole_remaining(100.0), "100");
    assert_eq!(QuotaSeverity::from_percent(Some(99.8)), QuotaSeverity::Exhausted);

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

    let status_json = build_status_json_payload(&state);
    assert_eq!(status_json["schema_version"], 1);
    assert_eq!(
        status_json["agents"][ProviderId::Claude.status_key()]["available"],
        true
    );
    assert_eq!(
        status_json["agents"][ProviderId::Agy.status_key()]["five_hour"]["remaining_percent"],
        17.0
    );
}
