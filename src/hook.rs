use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use chrono::Utc;
use serde_json::{Value, json};

use crate::config::{
    DataPaths, atomic_write, detect_system_lang, mask_email_label, notify_running_bar,
};
use crate::loaders::agy::{CachedAgyPool, CachedAgyQuota};
use crate::models::{format_whole_percent, format_whole_remaining, remaining_percent_from_used};

const BACKUP_NAMESPACE: &str = "waybarUsage";
const PREV_STATUSLINE_KEY: &str = "previousStatusLine";

pub fn current_binary_path() -> PathBuf {
    env::current_exe().unwrap_or_else(|_| PathBuf::from("waybar-usage"))
}

pub fn claude_hook_command(bin: &Path) -> String {
    format!(
        "'{}' hook claude",
        bin.to_string_lossy().replace('\'', "'\\''")
    )
}

pub fn agy_hook_command(bin: &Path) -> String {
    format!("'{}' hook agy", bin.to_string_lossy().replace('\'', "'\\''"))
}

pub fn is_claude_hook_installed(paths: &DataPaths) -> bool {
    let settings_path = paths.claude_dir.join("settings.json");
    let Ok(raw) = fs::read_to_string(&settings_path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let Some(cmd) = val
        .get("statusLine")
        .and_then(Value::as_object)
        .and_then(|s| s.get("command"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    cmd.contains("waybar-usage") || cmd.contains("usage-statusline.py")
}

pub fn setup_hooks(paths: &DataPaths, bin: &Path) -> Result<Vec<String>, String> {
    let mut actions = Vec::new();

    // 1. Claude Code ~/.claude/settings.json
    if paths.claude_dir.is_dir() || paths.claude_json.is_file() {
        fs::create_dir_all(&paths.claude_dir).map_err(|e| e.to_string())?;
        let settings_path = paths.claude_dir.join("settings.json");
        let mut root: serde_json::Map<String, Value> = if settings_path.is_file() {
            let raw = fs::read_to_string(&settings_path).map_err(|e| e.to_string())?;
            serde_json::from_str(&raw)
                .map_err(|e| format!("Invalid ~/.claude/settings.json: {}", e))?
        } else {
            serde_json::Map::new()
        };

        let target_cmd = claude_hook_command(bin);
        let existing_sl = root.get("statusLine").cloned();
        let already_ours = existing_sl
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|o| o.get("command"))
            .and_then(Value::as_str)
            .is_some_and(|c| c.contains("hook claude"));

        if !already_ours
            && let Some(prev) = existing_sl
        {
            let ns = root
                .entry(BACKUP_NAMESPACE.to_string())
                .or_insert_with(|| json!({}));
            if let Some(ns_obj) = ns.as_object_mut()
                && !ns_obj.contains_key(PREV_STATUSLINE_KEY)
            {
                ns_obj.insert(PREV_STATUSLINE_KEY.to_string(), prev);
            }
        }

        root.insert(
            "statusLine".to_string(),
            json!({
                "type": "command",
                "command": target_cmd,
                "padding": 0
            }),
        );

        let serialized =
            serde_json::to_vec_pretty(&Value::Object(root)).map_err(|e| e.to_string())?;
        atomic_write(&settings_path, &serialized).map_err(|e| e.to_string())?;
        actions.push(format!(
            "Claude Code statusLine -> {}",
            settings_path.display()
        ));
    }

    // 2. Antigravity CLI ~/.gemini/antigravity-cli/settings.json (only if directory already exists)
    let agy_dir = paths.gemini_dir.join("antigravity-cli");
    if agy_dir.is_dir() {
        let agy_settings = agy_dir.join("settings.json");
        let mut root: serde_json::Map<String, Value> = if agy_settings.is_file() {
            fs::read_to_string(&agy_settings)
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default()
        } else {
            serde_json::Map::new()
        };
        let target_cmd = agy_hook_command(bin);
        let existing = root.get("statusLine").cloned();
        let already_ours = existing
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|o| o.get("command"))
            .and_then(Value::as_str)
            .is_some_and(|c| c.contains("hook agy"));
        if !already_ours
            && let Some(prev) = existing
        {
            let backup_file = agy_dir.join("waybar-usage-prev-statusline.json");
            if !backup_file.exists()
                && let Ok(b) = serde_json::to_vec_pretty(&prev)
            {
                let _ = atomic_write(&backup_file, &b);
            }
        }
        root.insert(
            "statusLine".to_string(),
            json!({
                "type": "command",
                "command": target_cmd
            }),
        );
        if let Ok(serialized) = serde_json::to_vec_pretty(&Value::Object(root)) {
            let _ = atomic_write(&agy_settings, &serialized);
            actions.push(format!(
                "Antigravity CLI statusLine -> {}",
                agy_settings.display()
            ));
        }
    }

    notify_running_bar(paths);
    Ok(actions)
}

pub fn unsetup_hooks(paths: &DataPaths) -> Result<Vec<String>, String> {
    let mut actions = Vec::new();
    let settings_path = paths.claude_dir.join("settings.json");
    if settings_path.is_file() {
        let raw = fs::read_to_string(&settings_path).map_err(|e| e.to_string())?;
        let mut root: serde_json::Map<String, Value> =
            serde_json::from_str(&raw).map_err(|e| e.to_string())?;

        let prev = root
            .get_mut(BACKUP_NAMESPACE)
            .and_then(Value::as_object_mut)
            .and_then(|ns| ns.remove(PREV_STATUSLINE_KEY));
        if root
            .get(BACKUP_NAMESPACE)
            .and_then(Value::as_object)
            .is_some_and(|ns| ns.is_empty())
        {
            root.remove(BACKUP_NAMESPACE);
        }

        if let Some(previous) = prev {
            root.insert("statusLine".to_string(), previous);
        } else if root
            .get("statusLine")
            .and_then(Value::as_object)
            .and_then(|s| s.get("command"))
            .and_then(Value::as_str)
            .is_some_and(|c| c.contains("waybar-usage"))
        {
            root.remove("statusLine");
        }

        let serialized =
            serde_json::to_vec_pretty(&Value::Object(root)).map_err(|e| e.to_string())?;
        atomic_write(&settings_path, &serialized).map_err(|e| e.to_string())?;
        actions.push(format!("Restored {}", settings_path.display()));
    }

    let agy_dir = paths.gemini_dir.join("antigravity-cli");
    let agy_settings = agy_dir.join("settings.json");
    if agy_settings.is_file()
        && let Ok(raw) = fs::read_to_string(&agy_settings)
        && let Ok(mut root) = serde_json::from_str::<serde_json::Map<String, Value>>(&raw)
    {
        let backup_file = agy_dir.join("waybar-usage-prev-statusline.json");
        if backup_file.is_file() {
            if let Ok(b_raw) = fs::read_to_string(&backup_file)
                && let Ok(prev) = serde_json::from_str::<Value>(&b_raw)
            {
                root.insert("statusLine".to_string(), prev);
            }
            let _ = fs::remove_file(&backup_file);
        } else if root
            .get("statusLine")
            .and_then(Value::as_object)
            .and_then(|s| s.get("command"))
            .and_then(Value::as_str)
            .is_some_and(|c| c.contains("waybar-usage"))
        {
            root.remove("statusLine");
        }
        if let Ok(serialized) = serde_json::to_vec_pretty(&Value::Object(root)) {
            let _ = atomic_write(&agy_settings, &serialized);
            actions.push(format!("Restored {}", agy_settings.display()));
        }
    }

    notify_running_bar(paths);
    Ok(actions)
}

pub fn run_claude_hook(paths: &DataPaths) {
    let mut input = String::new();
    let _ = io::stdin().read_to_string(&mut input);
    let Ok(mut val) = serde_json::from_str::<Value>(&input) else {
        return;
    };

    let mut account_uuid: Option<String> = None;
    let mut account_label: Option<String> = None;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("_received_at".to_string(), json!(Utc::now().to_rfc3339()));
        if let Ok(cj_raw) = fs::read_to_string(&paths.claude_json)
            && let Ok(cj_val) = serde_json::from_str::<Value>(&cj_raw)
            && let Some(oauth) = cj_val.get("oauthAccount")
        {
            if let Some(acc) = oauth
                .get("accountUuid")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                obj.insert("_rate_limits_account_uuid".to_string(), json!(acc));
                account_uuid = Some(acc.to_string());
            }
            if let Some(email) = oauth
                .get("emailAddress")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                account_label = Some(mask_email_label(email));
            }
        }
    }

    // Persist ~/.claude/usage-status.json under flock
    let _ = fs::create_dir_all(&paths.claude_dir);
    let lock_path = paths.claude_dir.join("usage-status.lock");
    if let Ok(lock_file) = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
    {
        unsafe {
            libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX);
        }
        if let Ok(bytes) = serde_json::to_vec(&val) {
            let _ = atomic_write(&paths.claude_dir.join("usage-status.json"), &bytes);
        }
        unsafe {
            libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
        }
    }

    // Also persist per-account snapshot in ~/.cache/waybar-usage/accounts/claude/<uuid>.json
    if let Some(ref uuid) = account_uuid {
        let label = account_label.unwrap_or_else(|| "Default".to_string());
        if let Some(snap) = crate::loaders::claude::parse_hook_payload_snapshot(
            &val,
            uuid,
            &label,
            Utc::now().timestamp(),
        ) {
            crate::loaders::claude::save_account_snapshot(paths, &snap);
        }
    }

    notify_running_bar(paths);

    // If user had a previous custom statusLine command backed up, forward stdin to it
    if let Some(prev_out) = forward_previous_claude_statusline(paths, &input)
        && !prev_out.trim().is_empty()
    {
        print!("{}", prev_out);
        return;
    }

    // Render clean ANSI status line for Claude Code terminal footer
    let rendered = render_claude_ansi_statusline(&val, &detect_system_lang());
    if !rendered.is_empty() {
        println!("{}", rendered);
    }
}

fn forward_previous_claude_statusline(paths: &DataPaths, stdin_payload: &str) -> Option<String> {
    let raw = fs::read_to_string(paths.claude_dir.join("settings.json")).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let cmd = val
        .get(BACKUP_NAMESPACE)?
        .get(PREV_STATUSLINE_KEY)?
        .get("command")?
        .as_str()?;
    if cmd.contains("waybar-usage") || cmd.contains("usage-statusline.py") {
        return None;
    }
    let mut child = Command::new("sh")
        .args(["-c", cmd])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut child_in) = child.stdin.take() {
        let _ = child_in.write_all(stdin_payload.as_bytes());
    }
    let out = child.wait_with_output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn render_claude_ansi_statusline(val: &Value, lang: &str) -> String {
    let now_ts = Utc::now().timestamp();
    let rl = val.get("rate_limits").and_then(Value::as_object);
    let five_pct = rl
        .and_then(|r| r.get("five_hour"))
        .and_then(|f| f.get("used_percentage"))
        .and_then(Value::as_f64);
    let seven_pct = rl
        .and_then(|r| r.get("seven_day"))
        .and_then(|s| s.get("used_percentage"))
        .and_then(Value::as_f64);
    let five_rst = rl
        .and_then(|r| r.get("five_hour"))
        .and_then(|f| f.get("resets_at"))
        .and_then(Value::as_i64);

    let ctx_pct = val
        .get("context_window")
        .and_then(|c| c.get("used_percentage"))
        .and_then(Value::as_f64);
    let cost_usd = val
        .get("cost")
        .and_then(|c| c.get("total_cost_usd"))
        .and_then(Value::as_f64);
    let model = val
        .get("model")
        .and_then(|m| {
            m.get("display_name")
                .and_then(Value::as_str)
                .or_else(|| m.get("id").and_then(Value::as_str))
        })
        .unwrap_or("Claude");

    let (l5, l7, lctx) = match lang {
        "en" => ("5h", "7d", "Ctx"),
        "zh-TW" => ("5小時", "7天", "對話窗"),
        _ => ("5小时", "7天", "对话窗"),
    };

    let mut segs = vec![format!("\x1b[38;5;111m{}\x1b[0m", model)];
    if let Some(p5) = five_pct {
        let rem_str = five_rst
            .filter(|&r| r > now_ts)
            .map(|r| {
                let m = (r - now_ts) / 60;
                format!(" ({}h{}m)", m / 60, m % 60)
            })
            .unwrap_or_default();
        segs.push(format!("{}: {}{}", l5, ansi_remaining_bar(p5, 6), rem_str));
    }
    if let Some(p7) = seven_pct {
        segs.push(format!("{}: {}", l7, ansi_remaining_bar(p7, 6)));
    }
    if let Some(cp) = ctx_pct {
        let col = ansi_color(cp);
        let warn = if cp >= 70.0 {
            match lang {
                "en" => " · /compact recommended",
                "zh-TW" => " · 建議 /compact",
                _ => " · 建议 /compact",
            }
        } else {
            ""
        };
        segs.push(format!(
            "{}: {}{}%{}\x1b[0m",
            lctx,
            col,
            format_whole_percent(cp),
            warn
        ));
    }
    if let Some(c) = cost_usd {
        segs.push(format!("\x1b[38;5;78m${:.2}\x1b[0m", c));
    }
    segs.join(" \x1b[2m│\x1b[0m ")
}

pub fn run_agy_hook(paths: &DataPaths) {
    let mut input = String::new();
    let _ = io::stdin().read_to_string(&mut input);
    let Ok(val) = serde_json::from_str::<Value>(&input) else {
        return;
    };

    if let Some(quota_obj) = val.get("quota").and_then(Value::as_object) {
        let parse_q = |key: &str| -> (Option<f64>, Option<i64>) {
            let Some(q) = quota_obj.get(key).and_then(Value::as_object) else {
                return (None, None);
            };
            let rem = q.get("remaining_fraction").and_then(Value::as_f64);
            let used = rem.map(|r| ((1.0 - r.clamp(0.0, 1.0)) * 1000.0).round() / 10.0);
            let reset = q
                .get("reset_time")
                .and_then(Value::as_str)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.timestamp());
            (used, reset)
        };
        let (g5, g5r) = parse_q("gemini-5h");
        let (gw, gwr) = parse_q("gemini-weekly");
        let (c5, c5r) = parse_q("3p-5h");
        let (cw, cwr) = parse_q("3p-weekly");

        let mut pools = Vec::new();
        if g5.is_some() || gw.is_some() {
            pools.push(CachedAgyPool {
                id: "gemini".into(),
                session_used_pct: g5,
                session_resets_at: g5r,
                weekly_used_pct: gw,
                weekly_resets_at: gwr,
            });
        }
        if c5.is_some() || cw.is_some() {
            pools.push(CachedAgyPool {
                id: "claude-gpt".into(),
                session_used_pct: c5,
                session_resets_at: c5r,
                weekly_used_pct: cw,
                weekly_resets_at: cwr,
            });
        }
        if !pools.is_empty() {
            let cached = CachedAgyQuota {
                fetched_at: Utc::now().to_rfc3339(),
                pools,
                tier: None,
                status_note: None,
            };
            if let Ok(bytes) = serde_json::to_vec_pretty(&cached) {
                let _ = atomic_write(&paths.cache_dir.join("agy_hook_status.json"), &bytes);
            }
            if let Some((acct_id, acct_label)) =
                crate::loaders::agy::read_google_account_identity(&paths.gemini_dir)
            {
                crate::loaders::agy::save_account_snapshot(paths, &acct_id, &acct_label, &cached);
            }
            notify_running_bar(paths);
        }
    }

    // Print concise ANSI statusline for Antigravity CLI
    let model = val
        .get("model")
        .and_then(|m| m.get("display_name").and_then(Value::as_str))
        .unwrap_or("Antigravity");
    let ctx_pct = val
        .get("context_window")
        .and_then(|c| c.get("used_percentage"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    println!(
        "\x1b[38;5;75m{}\x1b[0m \x1b[2m│\x1b[0m Ctx: {}{}%\x1b[0m",
        model,
        ansi_color(ctx_pct),
        format_whole_percent(ctx_pct)
    );
}

fn ansi_color(pct: f64) -> &'static str {
    if pct >= 80.0 {
        "\x1b[38;5;196m"
    } else if pct >= 50.0 {
        "\x1b[38;5;214m"
    } else {
        "\x1b[38;5;42m"
    }
}

fn ansi_remaining_bar(used_pct: f64, width: usize) -> String {
    let used = used_pct.clamp(0.0, 100.0);
    let rem = remaining_percent_from_used(used);
    let filled = ((rem / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    let col = ansi_color(used);
    format!(
        "{}{}{}\x1b[2m{}\x1b[0m {}{}%\x1b[0m",
        col,
        "■".repeat(filled),
        "\x1b[0m",
        "□".repeat(width - filled),
        col,
        format_whole_remaining(rem)
    )
}
