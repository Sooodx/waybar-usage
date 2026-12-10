use std::collections::{HashMap, HashSet};
use std::fs;
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::config::{AppConfig, DataPaths, atomic_write};
use crate::models::{DashboardState, QuotaRowView};

const RESET_DROP_PERCENT: f64 = 5.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifyKind {
    Warn(u32),
    Depleted,
    Restored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationEvent {
    pub channel_label: String,
    pub kind: NotifyKind,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ChannelState {
    last_percent: Option<f64>,
    warned_thresholds: HashSet<u32>,
    depleted: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct NotifierStore {
    channels: HashMap<String, ChannelState>,
}

impl NotifierStore {
    pub fn load(paths: &DataPaths) -> Self {
        let p = paths.cache_dir.join("notify_state.json");
        fs::read_to_string(&p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, paths: &DataPaths) {
        let p = paths.cache_dir.join("notify_state.json");
        if let Ok(bytes) = serde_json::to_vec(self) {
            let _ = atomic_write(&p, &bytes);
        }
    }

    pub fn evaluate(
        &mut self,
        state: &DashboardState,
        cfg: &AppConfig,
    ) -> Vec<NotificationEvent> {
        if !cfg.notifications_enabled {
            return Vec::new();
        }
        let thresholds: Vec<u32> = cfg
            .notify_thresholds
            .iter()
            .map(|t| t.round().clamp(1.0, 99.0) as u32)
            .collect();

        let mut events = Vec::new();
        for card in &state.cards {
            if card.hidden || !card.available {
                continue;
            }
            let multi_account = card.accounts.len() > 1;
            for acc in &card.accounts {
                if !acc.available {
                    continue;
                }
                for (slot_key, row_opt) in [("session", &acc.session), ("weekly", &acc.weekly)] {
                    let Some(row) = row_opt else { continue };
                    let key = format!("{}:{}:{}", card.provider.key(), acc.account_id, slot_key);
                    let label = if multi_account {
                        format!(
                            "{} ({}) · {}",
                            card.provider.display_name(),
                            acc.label,
                            row.title
                        )
                    } else {
                        format!("{} · {}", card.provider.display_name(), row.title)
                    };
                    if let Some(ev) = self.update_one(&key, &label, row, &thresholds) {
                        events.push(ev);
                    }
                }
            }
        }
        events
    }

    pub fn update_one(
        &mut self,
        key: &str,
        label: &str,
        row: &QuotaRowView,
        thresholds: &[u32],
    ) -> Option<NotificationEvent> {
        if !row.available {
            return None;
        }
        if row.reset_done {
            let entry = self.channels.entry(key.to_string()).or_default();
            let was_depleted = entry.depleted;
            *entry = ChannelState::default();
            if was_depleted {
                return Some(NotificationEvent {
                    channel_label: label.to_string(),
                    kind: NotifyKind::Restored,
                });
            }
            return None;
        }

        let Some(current) = row.raw_percent else {
            self.channels.remove(key);
            return None;
        };

        let entry = self.channels.entry(key.to_string()).or_default();
        let mut emitted: Option<NotificationEvent> = None;

        if let Some(prev) = entry.last_percent
            && (prev - current) > RESET_DROP_PERCENT
        {
            let was_depleted = entry.depleted;
            entry.warned_thresholds.clear();
            entry.depleted = false;
            if was_depleted && current < 100.0 {
                emitted = Some(NotificationEvent {
                    channel_label: label.to_string(),
                    kind: NotifyKind::Restored,
                });
            }
        }

        if current >= 100.0 {
            if !entry.depleted {
                emitted = Some(NotificationEvent {
                    channel_label: label.to_string(),
                    kind: NotifyKind::Depleted,
                });
            }
            entry.depleted = true;
        } else {
            let prev = entry.last_percent;
            let crossed: Vec<u32> = thresholds
                .iter()
                .copied()
                .filter(|&t| {
                    let tf = t as f64;
                    let hit = match prev {
                        None => tf <= current,
                        Some(p) => p < tf && tf <= current,
                    };
                    hit && !entry.warned_thresholds.contains(&t)
                })
                .collect();
            if let Some(&highest) = crossed.last() {
                for c in crossed {
                    entry.warned_thresholds.insert(c);
                }
                emitted = Some(NotificationEvent {
                    channel_label: label.to_string(),
                    kind: NotifyKind::Warn(highest),
                });
            }
        }

        entry.last_percent = Some(current);
        emitted
    }
}

pub fn dispatch_desktop_notifications(lang: &str, events: &[NotificationEvent]) {
    for ev in events {
        let (urgency, title, body) = match ev.kind {
            NotifyKind::Warn(t) => {
                let rem = 100u32.saturating_sub(t);
                match lang {
                    "en" => (
                        "normal",
                        format!("{} Quota Alert", ev.channel_label),
                        format!("Remaining quota dropped below {}%.", rem),
                    ),
                    "zh-TW" => (
                        "normal",
                        format!("{} 額度預警", ev.channel_label),
                        format!("目前剩餘額度已不足 {}%。", rem),
                    ),
                    _ => (
                        "normal",
                        format!("{} 配额预警", ev.channel_label),
                        format!("当前剩余额度已不足 {}%。", rem),
                    ),
                }
            }
            NotifyKind::Depleted => match lang {
                "en" => (
                    "critical",
                    format!("{} Exhausted", ev.channel_label),
                    "Remaining quota reached 0%. Waiting for window reset.".to_string(),
                ),
                "zh-TW" => (
                    "critical",
                    format!("{} 額度已耗盡", ev.channel_label),
                    "剩餘額度已歸零，請等待窗口重設。".to_string(),
                ),
                _ => (
                    "critical",
                    format!("{} 配额已耗尽", ev.channel_label),
                    "剩余额度已归零，请等待窗口重置。".to_string(),
                ),
            },
            NotifyKind::Restored => match lang {
                "en" => (
                    "normal",
                    format!("{} Restored", ev.channel_label),
                    "Quota window has reset and is ready to use.".to_string(),
                ),
                "zh-TW" => (
                    "normal",
                    format!("{} 額度已恢復", ev.channel_label),
                    "配額窗口已重設，可以繼續使用。".to_string(),
                ),
                _ => (
                    "normal",
                    format!("{} 配额已恢复", ev.channel_label),
                    "配额窗口已重置，可以继续使用。".to_string(),
                ),
            },
        };

        let _ = Command::new("notify-send")
            .args(["-a", "waybar-usage", "-u", urgency, &title, &body])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}
