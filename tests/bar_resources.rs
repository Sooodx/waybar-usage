#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

struct Bar(Child);

impl Drop for Bar {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn config(home: &Path, lang: &str) {
    let dir = home.join(".config/waybar-usage");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("config.json"),
        serde_json::json!({"service_alerts_enabled": false, "language": lang}).to_string(),
    )
    .unwrap();
}

fn quota_log(home: &Path, percent: u32) -> File {
    let dir = home.join(".codex/sessions");
    fs::create_dir_all(&dir).unwrap();
    let mut file = File::create(dir.join("rollout.jsonl")).unwrap();
    write_quota(&mut file, percent);
    file
}

fn write_quota(file: &mut File, percent: u32) {
    writeln!(
        file,
        "{}",
        serde_json::json!({
            "type": "event_msg", "timestamp": chrono::Utc::now().to_rfc3339(),
            "payload": {"type": "token_count", "rate_limits": {"limit_id": "codex",
                "primary": {"used_percent": percent, "window_minutes": 300}}}
        })
    )
    .unwrap();
}

fn start_bar(home: &Path) -> (Bar, Receiver<String>) {
    // A fresh cache keeps pricing deterministic and avoids background HTTP I/O.
    let cache = home.join(".cache/waybar-usage");
    fs::create_dir_all(&cache).unwrap();
    fs::write(
        cache.join("pricing_cache.json"),
        r#"{"fixture":{"input_cost_per_token":0.0}}"#,
    )
    .unwrap();
    let mut bar = Bar(Command::new(env!("CARGO_BIN_EXE_waybar-usage"))
        .args(["bar", "--interval", "60", "--no-pango"])
        .env_clear()
        .env("HOME", home)
        .env("PATH", home)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap());
    let stdout = bar.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    (bar, rx)
}

fn next_output(rx: &Receiver<String>) -> serde_json::Value {
    serde_json::from_str(&rx.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap()
}

fn bytes_read(bar: &Bar) -> u64 {
    fs::read_to_string(format!("/proc/{}/io", bar.0.id()))
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("rchar: "))
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn notification_child_is_reaped_while_bar_runs() {
    let home = tempfile::tempdir().unwrap();
    config(home.path(), "en");
    quota_log(home.path(), 100);
    let notify = home.path().join("notify-send");
    fs::write(
        &notify,
        "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"$HOME/notified\"\n",
    )
    .unwrap();
    fs::set_permissions(&notify, fs::Permissions::from_mode(0o755)).unwrap();
    let (_bar, rx) = start_bar(home.path());
    next_output(&rx);

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut child_pid = None;
    while Instant::now() < deadline {
        child_pid = child_pid.or_else(|| {
            fs::read_to_string(home.path().join("notified"))
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()
        });
        if let Some(pid) = child_pid
            && !Path::new(&format!("/proc/{pid}")).exists()
        {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("notify-send did not run or was not reaped: {child_pid:?}");
}

#[test]
fn idle_codex_sqlite_reads_do_not_trigger_refreshes() {
    let home = tempfile::tempdir().unwrap();
    config(home.path(), "en");
    quota_log(home.path(), 20);
    let db = rusqlite::Connection::open(home.path().join(".codex/state_5.sqlite")).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE threads(id, model, cwd);")
        .unwrap();

    let (bar, rx) = start_bar(home.path());
    next_output(&rx);
    let before = bytes_read(&bar);
    thread::sleep(Duration::from_secs(1));
    assert_eq!(bytes_read(&bar), before, "idle bar kept reading its inputs");

    // Explicit file changes must still wake the bar without waiting for its poll.
    config(home.path(), "zh-CN");
    next_output(&rx);
}

#[test]
fn refresh_reuses_unchanged_codex_quota_logs() {
    let home = tempfile::tempdir().unwrap();
    config(home.path(), "en");
    let mut log = quota_log(home.path(), 20);
    let padding = "x".repeat(4096);
    for _ in 0..512 {
        writeln!(log, "{{\"type\":\"irrelevant\",\"data\":\"{padding}\"}}").unwrap();
    }
    let (bar, rx) = start_bar(home.path());
    assert_eq!(next_output(&rx)["percentage"], 80);

    let before = bytes_read(&bar);
    config(home.path(), "zh-CN");
    assert_eq!(next_output(&rx)["percentage"], 80);
    let read = bytes_read(&bar) - before;
    assert!(
        read < 1_000_000,
        "unchanged log was read again: {read} bytes"
    );

    write_quota(&mut log, 35);
    drop(log);
    config(home.path(), "en");
    assert_eq!(next_output(&rx)["percentage"], 65);
}
