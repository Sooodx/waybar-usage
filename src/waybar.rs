use std::fs;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use notify::{RecursiveMode, Watcher};
use serde::Serialize;

use crate::config::{AppConfig, DataPaths, atomic_write};
use crate::i18n::{activity_label, tr, window_tab_label};
use crate::icons::{ensure_icon_font_installed, is_icon_font_installed, pango_provider_icon};
use crate::models::{
    DashboardState, ProviderCardView, ProviderId, QuotaSeverity, format_tokens_m, format_usd,
    format_whole_remaining,
};
use crate::notify::{NotifierStore, dispatch_desktop_notifications};
use crate::quota::build_dashboard_state;

static SIGUSR1_RECEIVED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigusr1(_sig: libc::c_int) {
    SIGUSR1_RECEIVED.store(true, Ordering::Relaxed);
}

#[derive(Debug, Clone, Serialize)]
pub struct WaybarOutput {
    pub text: String,
    pub tooltip: String,
    pub class: Vec<String>,
    pub percentage: u8,
    pub alt: String,
}

pub fn render_waybar_output(
    state: &DashboardState,
    cfg: &AppConfig,
    use_pango: bool,
) -> WaybarOutput {
    render_waybar_output_with_icons(state, cfg, use_pango, use_pango)
}

pub fn render_waybar_output_with_icons(
    state: &DashboardState,
    cfg: &AppConfig,
    use_pango: bool,
    use_brand_font: bool,
) -> WaybarOutput {
    let now_ts = state.generated_at.timestamp();
    let visible_cards: Vec<&ProviderCardView> = state
        .cards
        .iter()
        .filter(|c| !c.hidden && (c.available || c.provider == ProviderId::Claude))
        .collect();

    let selected_cards: Vec<&ProviderCardView> = if cfg.bar_display_mode == "single" {
        visible_cards
            .iter()
            .copied()
            .find(|c| c.provider == cfg.pinned_provider)
            .or_else(|| visible_cards.first().copied())
            .into_iter()
            .collect()
    } else if visible_cards.len() > cfg.bar_max_items {
        // Pick highest-usage providers (using active account only) while preserving configured order
        let mut indexed: Vec<(usize, f64)> = visible_cards
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let rank = if c.exhausted_countdown(now_ts).is_some() {
                    101.0
                } else {
                    c.primary_row()
                        .and_then(|r| r.display_percent)
                        .unwrap_or(-1.0)
                };
                (i, rank)
            })
            .collect();
        indexed.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let mut keep: Vec<usize> = indexed
            .into_iter()
            .take(cfg.bar_max_items)
            .map(|(i, _)| i)
            .collect();
        keep.sort_unstable();
        keep.into_iter().map(|i| visible_cards[i]).collect()
    } else {
        visible_cards.clone()
    };

    let mut worst_severity = QuotaSeverity::Normal;
    let mut min_rem_pct: Option<f64> = None;
    let mut parts: Vec<String> = Vec::new();

    for card in &selected_cards {
        // Waybar top bar strictly displays the active account only
        let countdown = card.exhausted_countdown(now_ts);
        let row = card.primary_row();
        let used_pct = row.and_then(|r| r.display_percent);
        let rem_pct = row.and_then(|r| r.remaining_percent());
        let sev = if countdown.is_some() {
            QuotaSeverity::Exhausted
        } else {
            QuotaSeverity::from_percent(used_pct)
        };
        if sev > worst_severity {
            worst_severity = sev;
        }
        if let Some(rem) = rem_pct {
            min_rem_pct = Some(min_rem_pct.map_or(rem, |prev| prev.min(rem)));
        }

        let value_str = if let Some(cd) = countdown {
            format!("⏳{}", cd)
        } else if let Some(rem) = rem_pct {
            format!("{}%", format_whole_remaining(rem))
        } else {
            "--".to_string()
        };

        if use_pango {
            let icon_span = pango_provider_icon(card.provider, use_brand_font);
            let val_color = match sev {
                QuotaSeverity::Exhausted | QuotaSeverity::Critical => "#f38ba8",
                QuotaSeverity::Warning => "#f9e2af",
                QuotaSeverity::Normal => "#cdd6f4",
            };
            parts.push(format!(
                "{} <span foreground=\"{}\" weight=\"bold\">{}</span>",
                icon_span,
                val_color,
                pango_escape(&value_str)
            ));
        } else {
            parts.push(format!("{} {}", card.provider.nerd_icon(), value_str));
        }
    }

    if parts.is_empty() {
        parts.push(if use_pango {
            format!(
                "{} --",
                pango_provider_icon(ProviderId::Claude, use_brand_font)
            )
        } else {
            "󰚩 --".to_string()
        });
    }

    if cfg.bar_show_cost && state.windows.hours_24.cost_usd > 0.0 {
        let cost_txt = format_usd(state.windows.hours_24.cost_usd);
        if use_pango {
            parts.push(format!(
                "<span foreground=\"#a6e3a1\">{}</span>",
                pango_escape(&cost_txt)
            ));
        } else {
            parts.push(cost_txt);
        }
    }

    if !state.service_alerts.is_empty() {
        if use_pango {
            parts.insert(0, "<span foreground=\"#fab387\">⚠</span>".to_string());
        } else {
            parts.insert(0, "⚠".to_string());
        }
    }

    let mut classes = vec![worst_severity.css_class().to_string()];
    if !state.service_alerts.is_empty() {
        classes.push("outage".to_string());
    }

    let alt = selected_cards
        .first()
        .map(|c| c.provider.key())
        .unwrap_or("claude")
        .to_string();

    WaybarOutput {
        text: parts.join("  "),
        tooltip: render_pango_tooltip(state, cfg, use_pango, use_brand_font),
        class: classes,
        percentage: min_rem_pct.unwrap_or(0.0).round().clamp(0.0, 100.0) as u8,
        alt,
    }
}

fn render_pango_tooltip(
    state: &DashboardState,
    cfg: &AppConfig,
    use_pango: bool,
    use_brand_font: bool,
) -> String {
    let lang = &state.language;
    let mut lines: Vec<String> = Vec::new();

    // Header: 24h rolling total tokens, cost, and activity level
    let rate_lbl = activity_label(lang, state.activity_level);
    let hdr_title = tr(lang, "tooltip_title");
    let h24_tok = format_tokens_m(state.windows.hours_24.totals.total_tokens);
    let h24_usd = format_usd(state.windows.hours_24.cost_usd);
    if use_pango {
        lines.push(format!(
            "<b><span foreground=\"#89b4fa\">📊 {}</span></b>  <span foreground=\"#585b70\">│</span>  <span foreground=\"#cdd6f4\">24h: {}</span> <span foreground=\"#585b70\">·</span> <span foreground=\"#a6e3a1\" weight=\"bold\">{}</span> <span foreground=\"#585b70\">·</span> <span foreground=\"#a6adc8\">{}</span>",
            pango_escape(hdr_title),
            pango_escape(&h24_tok),
            pango_escape(&h24_usd),
            pango_escape(rate_lbl),
        ));
    } else {
        lines.push(format!(
            "{} │ 24h: {} · {} · {}",
            hdr_title, h24_tok, h24_usd, rate_lbl
        ));
    }

    // Service alerts
    for alert in &state.service_alerts {
        let st_label = match alert.status.as_str() {
            "major_outage" => tr(lang, "service_major_outage"),
            "partial_outage" => tr(lang, "service_partial_outage"),
            _ => tr(lang, "service_degraded"),
        };
        if use_pango {
            lines.push(format!(
                "<span foreground=\"#fab387\" weight=\"bold\">⚠ {} · {}</span>",
                pango_escape(&alert.service_name),
                pango_escape(st_label)
            ));
        } else {
            lines.push(format!("⚠ {} · {}", alert.service_name, st_label));
        }
    }

    lines.push(sep_line(use_pango));

    // Provider cards: hover tooltip strictly renders active_account() only (never lists secondary accounts)
    let label_width = if lang == "en" { 15 } else { 11 };
    let mut any_card = false;
    for card in state
        .cards
        .iter()
        .filter(|c| !c.hidden && (c.available || c.installed))
    {
        let Some(active) = card.active_account() else {
            continue;
        };
        if any_card {
            lines.push(String::new());
        }
        any_card = true;
        let mut header_extra = Vec::new();
        if let Some(pool) = &card.pool_label {
            header_extra.push(pool.trim_end_matches(" ⇄").to_string());
        }
        if let Some(badge) = &active.badge {
            header_extra.push(badge.clone());
        }
        if let Some(stale) = &active.stale_text {
            header_extra.push(stale.clone());
        }
        let suffix = if header_extra.is_empty() {
            String::new()
        } else {
            format!(" ({})", header_extra.join(" · "))
        };

        if use_pango {
            lines.push(format!(
                "{} <span foreground=\"{}\" weight=\"bold\">{}</span><span foreground=\"#6c7086\">{}</span>",
                pango_provider_icon(card.provider, use_brand_font),
                card.provider.brand_hex(),
                pango_escape(card.provider.display_name()),
                pango_escape(&suffix),
            ));
        } else {
            lines.push(format!(
                "{} {}{}",
                card.provider.nerd_icon(),
                card.provider.display_name(),
                suffix
            ));
        }

        for row in [&active.session, &active.weekly].into_iter().flatten() {
            let rem_pct = row.remaining_percent();
            let bar = unicode_bar(
                rem_pct,
                row.severity,
                10,
                card.provider.brand_hex(),
                use_pango,
            );
            let pct_txt = rem_pct
                .map(|rem| format!("{:>3}%", format_whole_remaining(rem)))
                .unwrap_or_else(|| "  --".to_string());
            if use_pango {
                let title_markup = pango_mono_padded(&row.title, label_width);
                let pct_col = if rem_pct.is_none() {
                    "#6c7086"
                } else {
                    match row.severity {
                        QuotaSeverity::Critical | QuotaSeverity::Exhausted => "#f38ba8",
                        QuotaSeverity::Warning => "#f9e2af",
                        QuotaSeverity::Normal => "#cdd6f4",
                    }
                };
                let reset_col = if row.burn_warning {
                    "#f9e2af"
                } else {
                    "#a6adc8"
                };
                lines.push(format!(
                    "<tt>  </tt><span foreground=\"#cdd6f4\">{}</span>{}<tt>  <span foreground=\"{}\" weight=\"bold\">{}</span>  <span foreground=\"#585b70\">·</span>  </tt><span foreground=\"{}\">{}</span>",
                    title_markup,
                    bar,
                    pct_col,
                    pango_escape(&pct_txt),
                    reset_col,
                    pango_escape(&row.reset_text),
                ));
            } else {
                let padded_title = pad_display_width(&row.title, label_width);
                lines.push(format!(
                    "  {}{}  {}  ·  {}",
                    padded_title, bar, pct_txt, row.reset_text
                ));
            }
        }
    }

    if !any_card {
        lines.push(tr(lang, "status_no_data").to_string());
    }

    // Top models leaderboard in selected rolling window (24h / 7d / 30d)
    let win = state.windows.for_key(&cfg.usage_window);
    if !win.top_models.is_empty() {
        lines.push(sep_line(use_pango));
        let win_tab = window_tab_label(lang, &cfg.usage_window);
        let total_prefix = tr(lang, "tooltip_total_prefix");
        let win_tok = format_tokens_m(win.totals.total_tokens);
        let win_usd = format_usd(win.cost_usd);
        if use_pango {
            lines.push(format!(
                "<span foreground=\"#a6e3a1\" weight=\"bold\">🧠 {} ({} · {} {} / {})</span>",
                pango_escape(tr(lang, "models_title")),
                pango_escape(win_tab),
                pango_escape(total_prefix),
                pango_escape(&win_tok),
                pango_escape(&win_usd),
            ));
        } else {
            lines.push(format!(
                "{} ({} · {} {} / {})",
                tr(lang, "models_title"),
                win_tab,
                total_prefix,
                win_tok,
                win_usd,
            ));
        }
        for (i, m) in win.top_models.iter().take(5).enumerate() {
            let tok_col = format!("{:>8}", format_tokens_m(m.tokens.total_tokens));
            let usd_col = format!("{:>9}", format_usd(m.cost_usd));
            if use_pango {
                let name_markup = pango_mono_padded(&m.display_name, 22);
                lines.push(format!(
                    "<tt>  <span foreground=\"#6c7086\">{}.</span> </tt><b>{}</b><tt>  <span foreground=\"#a6adc8\">{}</span>  <span foreground=\"#a6e3a1\">{}</span></tt>",
                    i + 1,
                    name_markup,
                    pango_escape(&tok_col),
                    pango_escape(&usd_col),
                ));
            } else {
                let name_col = pad_display_width(&m.display_name, 22);
                lines.push(format!(
                    "  {}. {}  {}  {}",
                    i + 1,
                    name_col,
                    tok_col,
                    usd_col
                ));
            }
        }
    }

    lines.push(sep_line(use_pango));
    if use_pango {
        lines.push(format!(
            "<span foreground=\"#6c7086\" size=\"small\">{}</span>",
            pango_escape(tr(lang, "tooltip_footer"))
        ));
    } else {
        lines.push(tr(lang, "tooltip_footer").to_string());
    }

    lines.join("\n")
}

fn sep_line(use_pango: bool) -> String {
    if use_pango {
        "<span foreground=\"#313244\">────────────────────────────────────────────────</span>"
            .to_string()
    } else {
        "------------------------------------------------".to_string()
    }
}

fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    let wide = matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
    );
    if wide { 2 } else { 1 }
}

fn pad_display_width(s: &str, target_cols: usize) -> String {
    let mut out = String::new();
    let mut cols = 0usize;
    let total_cols: usize = s.chars().map(char_display_width).sum();
    if total_cols > target_cols && target_cols >= 2 {
        for ch in s.chars() {
            let w = char_display_width(ch);
            if cols + w + 1 > target_cols {
                break;
            }
            out.push(ch);
            cols += w;
        }
        out.push('…');
        cols += 1;
    } else {
        out.push_str(s);
        cols = total_cols;
    }
    while cols < target_cols {
        out.push(' ');
        cols += 1;
    }
    out
}

/// Pads `s` to `target_cols` and wraps ASCII/space runs in `<tt>` so Pango never assigns
/// narrow CJK-font spaces next to Han characters (guaranteeing 0px alignment error).
fn pango_mono_padded(s: &str, target_cols: usize) -> String {
    let padded = pad_display_width(s, target_cols);
    let mut out = String::new();
    let mut run = String::new();
    let mut run_is_ascii: Option<bool> = None;

    let flush = |out: &mut String, run: &mut String, is_ascii: bool| {
        if run.is_empty() {
            return;
        }
        let esc = pango_escape(run);
        if is_ascii {
            out.push_str("<tt>");
            out.push_str(&esc);
            out.push_str("</tt>");
        } else {
            out.push_str(&esc);
        }
        run.clear();
    };

    for ch in padded.chars() {
        let is_ascii = ch.is_ascii();
        if run_is_ascii.is_some_and(|prev| prev != is_ascii) {
            flush(&mut out, &mut run, run_is_ascii.unwrap());
        }
        run_is_ascii = Some(is_ascii);
        run.push(ch);
    }
    if let Some(is_ascii) = run_is_ascii {
        flush(&mut out, &mut run, is_ascii);
    }
    out
}

fn unicode_bar(
    rem_pct: Option<f64>,
    severity: QuotaSeverity,
    width: usize,
    brand_hex: &str,
    use_pango: bool,
) -> String {
    let Some(p) = rem_pct else {
        let empty = "░".repeat(width);
        return if use_pango {
            format!("<span foreground=\"#45475a\">{}</span>", empty)
        } else {
            empty
        };
    };
    let clamped = if p < 0.5 { 0.0 } else { p.clamp(0.0, 100.0) };
    let filled = ((clamped / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    let empty = width - filled;
    if !use_pango {
        return format!("{}{}", "█".repeat(filled), "░".repeat(empty));
    }
    let fill_col = match severity {
        QuotaSeverity::Critical | QuotaSeverity::Exhausted => "#f38ba8",
        QuotaSeverity::Warning => "#f9e2af",
        QuotaSeverity::Normal => brand_hex,
    };
    let mut out = String::new();
    if filled > 0 {
        out.push_str(&format!(
            "<span foreground=\"{}\">{}</span>",
            fill_col,
            "█".repeat(filled)
        ));
    }
    if empty > 0 {
        out.push_str(&format!(
            "<span foreground=\"#45475a\">{}</span>",
            "░".repeat(empty)
        ));
    }
    out
}

pub fn pango_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn is_bar_refresh_path(path: &std::path::Path, codex_dir: &std::path::Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    // SQLite readers can emit modify/close-write events on WAL/SHM files.
    // Let the regular poll pick up changes in these files.
    if path.parent() == Some(codex_dir)
        && matches!(
            name,
            "state_5.sqlite-wal" | "state_5.sqlite-shm" | "logs_2.sqlite-wal" | "logs_2.sqlite-shm"
        )
    {
        return false;
    }
    // Ignore our own bookkeeping writes to avoid refresh loops.
    !name.starts_with('.')
        && !name.starts_with('_')
        && !matches!(
            name,
            "entries_cache_v1.json" | "burn_samples.json" | "notify_state.json" | "bar.pid"
        )
}

pub fn run_bar(paths: &DataPaths, watch: bool, interval_secs: u64, use_pango: bool, mock: bool) {
    if use_pango && !mock {
        let _ = ensure_icon_font_installed(paths);
    }
    let use_brand_font = use_pango && is_icon_font_installed(paths);

    if !watch {
        emit_once(paths, use_pango, use_brand_font, mock);
        return;
    }

    let _ = atomic_write(&paths.pid_file(), std::process::id().to_string().as_bytes());
    unsafe {
        libc::signal(
            libc::SIGUSR1,
            handle_sigusr1 as *const () as libc::sighandler_t,
        );
    }

    let (tx, rx) = mpsc::channel();
    let codex_dir = paths.codex_dir.clone();
    let mut watcher = notify::recommended_watcher(move |res: Result<notify::Event, _>| {
        if let Ok(ev) = res
            && ev.paths.iter().any(|p| is_bar_refresh_path(p, &codex_dir))
        {
            let _ = tx.send(());
        }
    })
    .ok();

    if let Some(w) = watcher.as_mut() {
        let _ = fs::create_dir_all(&paths.config_dir);
        let _ = fs::create_dir_all(&paths.cache_dir);
        let at_accounts_dir = paths.antigravity_tools_dir.join("accounts");
        for dir in [
            &paths.config_dir,
            &paths.cache_dir,
            &paths.claude_dir,
            &paths.codex_dir,
            &paths.gemini_dir,
            &paths.antigravity_tools_dir,
            &at_accounts_dir,
            &paths.grok_dir,
        ] {
            if dir.is_dir() {
                let _ = w.watch(dir, RecursiveMode::NonRecursive);
            }
        }
        for conv_dir in crate::loaders::agy::collect_agy_conversation_dirs(paths, None) {
            let _ = w.watch(&conv_dir, RecursiveMode::NonRecursive);
        }
    }

    let base_interval = Duration::from_secs(interval_secs.max(5));
    let mut last_json = String::new();

    loop {
        let cfg = AppConfig::load(paths);
        let state = build_dashboard_state(paths, &cfg, true, mock);

        if !mock {
            let mut notifier = NotifierStore::load(paths);
            let events = notifier.evaluate(&state, &cfg);
            if !events.is_empty() {
                notifier.save(paths);
                let lang = state.language.clone();
                std::thread::spawn(move || dispatch_desktop_notifications(&lang, &events));
            }
        }

        let output = render_waybar_output_with_icons(&state, &cfg, use_pango, use_brand_font);
        if let Ok(json_line) = serde_json::to_string(&output)
            && json_line != last_json
        {
            let mut stdout = io::stdout().lock();
            if writeln!(stdout, "{}", json_line).is_err() || stdout.flush().is_err() {
                break;
            }
            last_json = json_line;
        }

        // Adaptive wait: poll faster (15s) if any provider is in countdown/critical state
        let any_urgent = state.cards.iter().any(|c| {
            !c.hidden
                && c.primary_row().is_some_and(|r| {
                    r.severity >= QuotaSeverity::Critical || r.burn_warning
                })
        });
        let wait_dur = if any_urgent {
            base_interval.min(Duration::from_secs(15))
        } else {
            base_interval
        };

        let deadline = Instant::now() + wait_dur;
        while Instant::now() < deadline {
            if SIGUSR1_RECEIVED.swap(false, Ordering::Relaxed) {
                break;
            }
            let slice = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(500));
            match rx.recv_timeout(slice) {
                Ok(()) => {
                    // Coalesce burst file writes (150ms debounce)
                    std::thread::sleep(Duration::from_millis(150));
                    while rx.try_recv().is_ok() {}
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                // Fall back to polling if the file watcher is unavailable.
                Err(mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(slice),
            }
        }
    }
}

fn emit_once(paths: &DataPaths, use_pango: bool, use_brand_font: bool, mock: bool) {
    let cfg = AppConfig::load(paths);
    if !mock
        && !paths.cache_dir.join("agy_quota_cache.json").exists()
        && crate::loaders::agy::is_installed(paths)
    {
        let _ = crate::loaders::agy::probe_blocking_into_cache(paths);
    }
    let state = build_dashboard_state(paths, &cfg, true, mock);
    if !mock {
        let mut notifier = NotifierStore::load(paths);
        let events = notifier.evaluate(&state, &cfg);
        if !events.is_empty() {
            notifier.save(paths);
            dispatch_desktop_notifications(&state.language, &events);
        }
    }
    let output = render_waybar_output_with_icons(&state, &cfg, use_pango, use_brand_font);
    if let Ok(line) = serde_json::to_string(&output) {
        println!("{}", line);
    }
}
