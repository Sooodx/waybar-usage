use crate::models::ActivityLevel;

pub fn tr<'a>(lang: &str, key: &'a str) -> &'a str {
    match lang {
        "zh-TW" => tr_zh_tw(key),
        "en" => tr_en(key),
        _ => tr_zh_cn(key),
    }
}

fn tr_zh_cn(key: &str) -> &str {
    match key {
        "session_label" => "5小时会话",
        "weekly_label" => "每周限额",
        "monthly_label" => "每月限额",
        "reset_done" => "已重置",
        "reset_imminent" => "即将重置",
        "reset_placeholder" => "等待数据",
        "quota_full" => "额度已满",
        "agy_window_not_reported" => "Google 未回报此项",
        "models_title" => "模型用量排行",
        "tab_24h" => "24h",
        "tab_7d" => "7天",
        "tab_30d" => "30天",
        "no_models" => "当前时间段暂无模型记录",
        "total_processed_suffix" => "总处理",
        "tooltip_total_prefix" => "共",
        "account_active_tag" => "当前激活",
        "short_session" => "5h",
        "short_weekly" => "周",
        "rate_idle" => "空闲",
        "rate_normal" => "常规",
        "rate_active" => "活跃",
        "rate_heavy" => "高负载",
        "status_synced" => "数据已同步",
        "status_no_data" => "暂无本地额度数据",
        "status_hook_hint" => "未安装 Claude 状态栏同步 Hook",
        "install_hook_btn" => "安装 Claude 状态栏同步",
        "uninstall_hook_btn" => "移除 Claude 状态栏同步",
        "hook_installed_badge" => "Hook 已启用",
        "settings_title" => "偏好设置",
        "theme_label" => "主题",
        "lang_label" => "语言",
        "bar_mode_label" => "状态栏模式",
        "bar_mode_top" => "最低剩余前 3",
        "bar_mode_single" => "单来源轮换",
        "providers_label" => "显示区块",
        "notify_label" => "低余量提醒",
        "threshold_label" => "提醒阈值",
        "refresh_tip" => "立即刷新配额与状态",
        "close_btn" => "关闭",
        "service_degraded" => "性能降级",
        "service_partial_outage" => "部分故障",
        "service_major_outage" => "严重故障",
        "tooltip_title" => "AI 额度监控 (剩余)",
        "tooltip_footer" => "左键: 悬浮面板  ·  右键: 切换模式  ·  滚轮: 切换来源",
        "pool_gemini" => "Gemini ⇄",
        "pool_claude_gpt" => "Claude/GPT ⇄",
        "pool_argon" => "Argon ⇄",
        "credits_unlimited" => "Credits: 无限",
        _ => key,
    }
}

fn tr_zh_tw(key: &str) -> &str {
    match key {
        "session_label" => "5小時會話",
        "weekly_label" => "每週限額",
        "monthly_label" => "每月限額",
        "reset_done" => "已重設",
        "reset_imminent" => "即將重設",
        "reset_placeholder" => "等待資料",
        "quota_full" => "額度全滿",
        "agy_window_not_reported" => "Google 未回報此項",
        "models_title" => "模型用量排行",
        "tab_24h" => "24h",
        "tab_7d" => "7天",
        "tab_30d" => "30天",
        "no_models" => "目前時段暫無模型紀錄",
        "total_processed_suffix" => "總處理",
        "tooltip_total_prefix" => "共",
        "account_active_tag" => "目前啟用",
        "short_session" => "5h",
        "short_weekly" => "週",
        "rate_idle" => "閒置",
        "rate_normal" => "一般",
        "rate_active" => "活躍",
        "rate_heavy" => "高負載",
        "status_synced" => "資料已同步",
        "status_no_data" => "暫無本機額度資料",
        "status_hook_hint" => "尚未安裝 Claude 狀態列同步 Hook",
        "install_hook_btn" => "設定 Claude 狀態列同步",
        "uninstall_hook_btn" => "移除 Claude 狀態列同步",
        "hook_installed_badge" => "Hook 已啟用",
        "settings_title" => "偏好設定",
        "theme_label" => "主題",
        "lang_label" => "語言",
        "bar_mode_label" => "狀態列模式",
        "bar_mode_top" => "最低剩餘前 3",
        "bar_mode_single" => "單來源切換",
        "providers_label" => "顯示區塊",
        "notify_label" => "低餘量提醒",
        "threshold_label" => "提醒門檻",
        "refresh_tip" => "立即重新整理額度與狀態",
        "close_btn" => "關閉",
        "service_degraded" => "效能降級",
        "service_partial_outage" => "部分中斷",
        "service_major_outage" => "嚴重中斷",
        "tooltip_title" => "AI 額度監控 (剩餘)",
        "tooltip_footer" => "左鍵: 懸浮面板  ·  右鍵: 切換模式  ·  滾輪: 切換來源",
        "pool_gemini" => "Gemini ⇄",
        "pool_claude_gpt" => "Claude/GPT ⇄",
        "pool_argon" => "Argon ⇄",
        "credits_unlimited" => "Credits: 無限",
        _ => key,
    }
}

fn tr_en(key: &str) -> &str {
    match key {
        "session_label" => "5-Hour Session",
        "weekly_label" => "Weekly Limit",
        "monthly_label" => "Monthly Limit",
        "reset_done" => "Reset complete",
        "reset_imminent" => "Resetting <1m",
        "reset_placeholder" => "Awaiting data",
        "quota_full" => "Quota full",
        "agy_window_not_reported" => "Not reported by Google",
        "models_title" => "Top Models",
        "tab_24h" => "24h",
        "tab_7d" => "7d",
        "tab_30d" => "30d",
        "no_models" => "No model usage in this window",
        "total_processed_suffix" => "Total",
        "tooltip_total_prefix" => "Total",
        "account_active_tag" => "Active",
        "short_session" => "5h",
        "short_weekly" => "7d",
        "rate_idle" => "Idle",
        "rate_normal" => "Normal",
        "rate_active" => "Active",
        "rate_heavy" => "Heavy",
        "status_synced" => "Synced",
        "status_no_data" => "No local quota data yet",
        "status_hook_hint" => "Claude statusLine hook not installed",
        "install_hook_btn" => "Set Up Claude Status Line",
        "uninstall_hook_btn" => "Remove Claude Status Line",
        "hook_installed_badge" => "Hook Active",
        "settings_title" => "Preferences",
        "theme_label" => "Theme",
        "lang_label" => "Language",
        "bar_mode_label" => "Bar Mode",
        "bar_mode_top" => "Top 3 Lowest",
        "bar_mode_single" => "Single Source",
        "providers_label" => "Visible Cards",
        "notify_label" => "Low Quota Alert",
        "threshold_label" => "Alert At",
        "refresh_tip" => "Refresh quotas & service status now",
        "close_btn" => "Close",
        "service_degraded" => "Degraded",
        "service_partial_outage" => "Partial Outage",
        "service_major_outage" => "Major Outage",
        "tooltip_title" => "AI Quota Monitor (Left)",
        "tooltip_footer" => "LClick: Panel  ·  RClick: Mode  ·  Scroll: Cycle Source",
        "pool_gemini" => "Gemini ⇄",
        "pool_claude_gpt" => "Claude/GPT ⇄",
        "pool_argon" => "Argon ⇄",
        "credits_unlimited" => "Credits: Unlimited",
        _ => key,
    }
}

pub fn window_tab_label<'a>(lang: &str, window_key: &str) -> &'a str {
    match window_key {
        "7d" => tr(lang, "tab_7d"),
        "30d" | "all" => tr(lang, "tab_30d"),
        _ => tr(lang, "tab_24h"),
    }
}

pub fn format_human_duration(lang: &str, seconds: f64) -> String {
    let total = seconds.max(0.0) as i64;
    let days = total / 86_400;
    let hours = (total % 86_400) / 3600;
    let minutes = (total % 3600) / 60;
    match lang {
        "en" => {
            if days > 0 {
                format!("{}d {}h", days, hours)
            } else if hours > 0 {
                format!("{}h {}m", hours, minutes)
            } else {
                format!("{}m", minutes)
            }
        }
        "zh-TW" => {
            if days > 0 {
                format!("{}天{}小時", days, hours)
            } else if hours > 0 {
                format!("{}小時{}分", hours, minutes)
            } else {
                format!("{}分鐘", minutes)
            }
        }
        _ => {
            if days > 0 {
                format!("{}天{}小时", days, hours)
            } else if hours > 0 {
                format!("{}小时{}分", hours, minutes)
            } else {
                format!("{}分钟", minutes)
            }
        }
    }
}

pub fn format_reset_in(lang: &str, seconds: f64) -> String {
    let dur = format_human_duration(lang, seconds);
    match lang {
        "en" => format!("Resets in {}", dur),
        "zh-TW" => format!("{}後重設", dur),
        _ => format!("{}后重置", dur),
    }
}

pub fn format_burn_warning(lang: &str, empty_secs: f64, reset_secs: f64) -> String {
    let empty = format_human_duration(lang, empty_secs);
    let reset = format_human_duration(lang, reset_secs);
    match lang {
        "en" => format!("⚠ Empty in ~{} · resets in {}", empty, reset),
        "zh-TW" => format!("⚠ 約{}用盡 · {}後重設", empty, reset),
        _ => format!("⚠ 约{}用尽 · {}后重置", empty, reset),
    }
}

pub fn format_stale_age(lang: &str, age_secs: i64) -> Option<String> {
    if age_secs <= 900 {
        return None;
    }
    if age_secs < 3600 {
        let m = (age_secs / 60).max(1);
        return Some(match lang {
            "en" => format!("{}m ago", m),
            "zh-TW" => format!("{}分鐘前", m),
            _ => format!("{}分钟前", m),
        });
    }
    let h = (age_secs / 3600).max(1);
    Some(match lang {
        "en" => format!("{}h ago", h),
        "zh-TW" => format!("{}小時前", h),
        _ => format!("{}小时前", h),
    })
}

pub fn format_percent_remaining(lang: &str, whole_rem_pct: &str) -> String {
    match lang {
        "en" => format!("{}% left", whole_rem_pct),
        "zh-TW" => format!("剩餘 {}%", whole_rem_pct),
        _ => format!("剩余 {}%", whole_rem_pct),
    }
}

pub fn activity_label(lang: &str, level: ActivityLevel) -> &'static str {
    match level {
        ActivityLevel::Idle => tr(lang, "rate_idle"),
        ActivityLevel::Normal => tr(lang, "rate_normal"),
        ActivityLevel::Active => tr(lang, "rate_active"),
        ActivityLevel::Heavy => tr(lang, "rate_heavy"),
    }
}
