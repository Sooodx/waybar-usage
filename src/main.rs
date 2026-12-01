pub mod config;
pub mod hook;
pub mod i18n;
pub mod icons;
pub mod loaders;
pub mod models;
pub mod notify;
pub mod popup;
pub mod pricing;
pub mod quota;
pub mod service_status;
pub mod waybar;

#[cfg(test)]
mod tests;

use std::fs;

use clap::{Parser, Subcommand};

use crate::config::{
    AccountProfileConfig, AppConfig, DataPaths, notify_running_bar, sanitize_account_key,
};
use crate::hook::{current_binary_path, is_claude_hook_installed, setup_hooks, unsetup_hooks};
use crate::loaders::agy::{probe_blocking_all_accounts, probe_blocking_into_cache};
use crate::loaders::is_provider_installed;
use crate::models::{ProviderId, format_tokens_m, format_usd, format_whole_remaining};
use crate::quota::{build_dashboard_state, build_status_json_payload};
use crate::service_status::refresh_blocking;

#[derive(Parser, Debug)]
#[command(
    name = "waybar-usage",
    version,
    about = "Waybar AI coding quota & token cost monitor (Claude Code, Codex, Antigravity, Grok CLI, Muse Code)"
)]
struct Cli {
    /// Use realistic mock data for UI preview & testing
    #[arg(long, global = true)]
    mock: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Output Waybar custom-module JSON (streams updates by default)
    Bar {
        /// Print a single JSON line and exit (for Waybar `interval` mode)
        #[arg(long)]
        once: bool,

        /// Poll interval in seconds when streaming (file events wake immediately)
        #[arg(long, default_value_t = 30)]
        interval: u64,

        /// Disable Pango markup spans in text/tooltip
        #[arg(long)]
        no_pango: bool,
    },

    /// Toggle the GTK4 + gtk4-layer-shell floating quota & cost popover
    Popup,

    /// Print quota & token status in terminal or JSON (compatible with `usage status --json`)
    Status {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,

        /// Pretty-print JSON output
        #[arg(long)]
        pretty: bool,
    },

    /// Execute quick interactive actions from Waybar click/scroll bindings
    Action {
        #[command(subcommand)]
        kind: ActionKind,
    },

    /// Manage read-only monitored subscription accounts (Antigravity, Codex, Claude)
    Account {
        #[command(subcommand)]
        action: AccountCommand,
    },

    /// Install Claude Code & Antigravity statusLine sync hooks
    Setup {
        /// Remove installed statusLine hooks and restore previous configuration
        #[arg(long)]
        uninstall: bool,
    },

    /// Internal statusLine hook receiver called by AI CLIs on stdin
    Hook {
        /// Target CLI ("claude" | "agy")
        target: String,
    },

    /// Inspect local AI tool installations, log paths, caches, and hook health
    Doctor,
}

#[derive(Subcommand, Debug)]
enum ActionKind {
    /// Toggle bar display mode between top-3 summary and single-provider view
    ToggleMode,
    /// Cycle pinned provider (for Waybar scroll-up / scroll-down)
    CycleProvider {
        #[arg(long)]
        prev: bool,
    },
    /// Cycle Antigravity quota pool (Gemini ⇄ Claude/GPT ⇄ Argon)
    CyclePool,
    /// Cycle model leaderboard rolling window (24h -> 7d -> 30d -> 24h)
    CycleWindow,
    /// Toggle visibility of a provider card
    ToggleHide {
        provider: String,
    },
    /// Refresh remote Antigravity quota & service status caches and signal Waybar
    Refresh,
}

#[derive(Subcommand, Debug)]
enum AccountCommand {
    /// List all configured and discovered subscription accounts with remaining quota
    List,
    /// Authorize a new subscription account via local OAuth browser callback (Antigravity)
    Login {
        /// Provider name (currently supports: agy)
        #[arg(default_value = "agy")]
        provider: String,
        /// Friendly display label for the account (defaults to masked email)
        #[arg(long)]
        label: Option<String>,
        /// Print authorization URL without launching xdg-open
        #[arg(long)]
        no_browser: bool,
        /// Callback wait timeout in seconds
        #[arg(long, default_value_t = 180)]
        timeout: u64,
    },
    /// Save local Google OAuth client_id & client_secret to keyring/0600 file (never committed)
    OauthConfig {
        /// Google OAuth desktop client_id
        #[arg(long)]
        client_id: String,
        /// Google OAuth desktop client_secret
        #[arg(long)]
        client_secret: String,
    },
    /// Register an additional read-only account directory or credential file
    Add {
        /// Provider name (agy | codex | claude)
        provider: String,
        /// Friendly display label for the account (e.g. "Work Pro")
        #[arg(long)]
        label: String,
        /// Directory or credential file path (supports ~/)
        #[arg(long)]
        path: String,
        /// Optional stable account ID (auto-derived from label if omitted)
        #[arg(long)]
        id: Option<String>,
    },
    /// Remove a configured account, managed OAuth credentials, or ignore an external read-only account
    Remove {
        /// Provider name (agy | codex | claude)
        provider: String,
        /// Account ID or display label to remove
        target: String,
    },
}

fn main() {
    let cli = Cli::parse();
    let paths = DataPaths::from_env();

    match cli.command.unwrap_or(Commands::Bar {
        once: false,
        interval: 30,
        no_pango: false,
    }) {
        Commands::Bar {
            once,
            interval,
            no_pango,
        } => {
            waybar::run_bar(&paths, !once, interval, !no_pango, cli.mock);
        }
        Commands::Popup => {
            popup::run_popup(paths, cli.mock);
        }
        Commands::Status { json, pretty } => {
            run_status(&paths, json, pretty, cli.mock);
        }
        Commands::Action { kind } => {
            run_action(&paths, kind);
        }
        Commands::Account { action } => {
            run_account(&paths, action, cli.mock);
        }
        Commands::Setup { uninstall } => {
            let res = if uninstall {
                unsetup_hooks(&paths)
            } else {
                let mut actions = Vec::new();
                match icons::ensure_icon_font_installed(&paths) {
                    Ok(changed) => {
                        let status = if changed { "installed" } else { "up-to-date" };
                        actions.push(format!(
                            "Official brand icon font ({}) -> {}",
                            status,
                            icons::user_font_path(&paths).display()
                        ));
                    }
                    Err(e) => eprintln!("Warning: {}", e),
                }
                match setup_hooks(&paths, &current_binary_path()) {
                    Ok(mut hook_actions) => {
                        actions.append(&mut hook_actions);
                        Ok(actions)
                    }
                    Err(err) => Err(err),
                }
            };
            match res {
                Ok(lines) => {
                    if lines.is_empty() {
                        println!("No matching AI CLI configuration directories found.");
                    } else {
                        for l in lines {
                            println!("✓ {}", l);
                        }
                    }
                }
                Err(err) => {
                    eprintln!("Error: {}", err);
                    std::process::exit(1);
                }
            }
        }
        Commands::Hook { target } => match target.as_str() {
            "claude" => hook::run_claude_hook(&paths),
            "agy" | "antigravity" => hook::run_agy_hook(&paths),
            _ => {}
        },
        Commands::Doctor => {
            run_doctor(&paths);
        }
    }
}

fn run_status(paths: &DataPaths, as_json: bool, pretty: bool, mock: bool) {
    if !mock
        && !paths.cache_dir.join("agy_quota_cache.json").exists()
        && loaders::agy::is_installed(paths)
    {
        let _ = probe_blocking_into_cache(paths);
    }
    let cfg = AppConfig::load(paths);
    let state = build_dashboard_state(paths, &cfg, false, mock);
    if as_json {
        let payload = build_status_json_payload(&state);
        let out = if pretty {
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        } else {
            serde_json::to_string(&payload).unwrap_or_default()
        };
        println!("{}", out);
        return;
    }

    println!(
        "waybar-usage  │  24h: {} ({})  │  7d: {} ({})  │  30d: {} ({})",
        format_tokens_m(state.windows.hours_24.totals.total_tokens),
        format_usd(state.windows.hours_24.cost_usd),
        format_tokens_m(state.windows.days_7.totals.total_tokens),
        format_usd(state.windows.days_7.cost_usd),
        format_tokens_m(state.windows.days_30.totals.total_tokens),
        format_usd(state.windows.days_30.cost_usd),
    );
    println!("──────────────────────────────────────────────────────────────────────────────");
    for card in &state.cards {
        if !card.available && !card.installed {
            continue;
        }
        let fmt_slot = |r: Option<&models::QuotaRowView>| -> String {
            let Some(row) = r else {
                return "n/a".to_string();
            };
            format!("{}: {} ({})", row.title, row.percent_text, row.reset_text)
        };
        let multi = card.accounts.len() > 1;
        for acc in &card.accounts {
            let name_col = if multi {
                let marker = if acc.is_active { "●" } else { "○" };
                format!(
                    "{} [{} {}]",
                    card.provider.short_name(),
                    marker,
                    acc.label
                )
            } else {
                card.provider.display_name().to_string()
            };
            println!(
                "{:<22}  │  {}  │  {}",
                name_col,
                fmt_slot(acc.session.as_ref()),
                fmt_slot(acc.weekly.as_ref()),
            );
        }
    }

    let win = state.windows.for_key(&cfg.usage_window);
    if !win.top_models.is_empty() {
        println!("──────────────────────────────────────────────────────────────────────────────");
        println!(
            "Top Models ({} · Total {} tokens / {}):",
            cfg.usage_window,
            format_tokens_m(win.totals.total_tokens),
            format_usd(win.cost_usd)
        );
        for (i, m) in win.top_models.iter().enumerate() {
            println!(
                "  {}. {:<26} {:>10}   {:>8}",
                i + 1,
                m.display_name,
                format_tokens_m(m.tokens.total_tokens),
                format_usd(m.cost_usd)
            );
        }
    }
}

fn run_account(paths: &DataPaths, action: AccountCommand, mock: bool) {
    match action {
        AccountCommand::List => {
            let cfg = AppConfig::load(paths);
            let state = build_dashboard_state(paths, &cfg, false, mock);
            let at_keys: std::collections::HashSet<String> = if mock {
                std::collections::HashSet::new()
            } else {
                loaders::agy::read_antigravity_tools_accounts(paths)
                    .into_iter()
                    .map(|a| a.account_key)
                    .collect()
            };
            println!("Monitored subscription accounts (read-only):");
            println!("──────────────────────────────────────────────────────────────────────────────");
            let mut printed = 0usize;
            for card in &state.cards {
                if !card.available && !card.installed && cfg.accounts_for(card.provider).is_empty()
                {
                    continue;
                }
                for acc in &card.accounts {
                    let marker = if acc.is_active { "● active" } else { "○ ready " };
                    let s_txt = acc
                        .session
                        .as_ref()
                        .and_then(|r| r.remaining_percent())
                        .map(|p| format!("{}%", format_whole_remaining(p)))
                        .unwrap_or_else(|| "--".to_string());
                    let w_txt = acc
                        .weekly
                        .as_ref()
                        .and_then(|r| r.remaining_percent())
                        .map(|p| format!("{}%", format_whole_remaining(p)))
                        .unwrap_or_else(|| "--".to_string());
                    let badge_txt = acc
                        .badge
                        .as_deref()
                        .map(|b| format!(" [{}]", b))
                        .unwrap_or_default();
                    let source_hint = cfg
                        .accounts
                        .iter()
                        .find(|p| {
                            p.provider == card.provider
                                && (p.id == acc.account_id || p.label == acc.label)
                        })
                        .map(|p| {
                            if p.is_oauth() {
                                "  [oauth]".to_string()
                            } else {
                                format!("  [{}]", p.path)
                            }
                        })
                        .unwrap_or_else(|| {
                            if card.provider == ProviderId::Agy
                                && at_keys.contains(&acc.account_id)
                            {
                                "  [antigravity-tools]".to_string()
                            } else {
                                String::new()
                            }
                        });
                    println!(
                        "  {:<12} {:<8} {:<16} id={:<18} 5h={:<5} 7d={:<5}{}{}",
                        card.provider.display_name(),
                        marker,
                        acc.label,
                        acc.account_id,
                        s_txt,
                        w_txt,
                        badge_txt,
                        source_hint,
                    );
                    printed += 1;
                }
            }
            if printed == 0 {
                println!("  (no accounts detected)");
            }
        }
        AccountCommand::Login {
            provider,
            label,
            no_browser,
            timeout,
        } => {
            let Some(prov) = ProviderId::from_str_loose(&provider) else {
                eprintln!(
                    "Error: unknown provider '{}'. Expected: agy (antigravity).",
                    provider
                );
                std::process::exit(1);
            };
            if prov != ProviderId::Agy {
                eprintln!(
                    "Error: built-in OAuth login is currently supported for Antigravity (`agy`)."
                );
                std::process::exit(1);
            }
            let mut cfg = AppConfig::load(paths);
            match loaders::agy::login_oauth_account(
                paths,
                &mut cfg,
                label.as_deref(),
                !no_browser,
                timeout,
            ) {
                Ok(res) => {
                    println!(
                        "✓ Authorized Antigravity account '{}' (id={}, email={}, tier={}, storage={}, quota={})",
                        res.label,
                        res.account_id,
                        res.email_hint,
                        res.tier.as_deref().unwrap_or("unknown"),
                        res.storage_backend,
                        if res.initial_quota_ok { "synced" } else { "pending" }
                    );
                }
                Err(err) => {
                    eprintln!("Error: {}", err);
                    std::process::exit(1);
                }
            }
        }
        AccountCommand::OauthConfig {
            client_id,
            client_secret,
        } => {
            match loaders::agy::save_oauth_client_credentials(paths, &client_id, &client_secret) {
                Ok(backend) => {
                    println!(
                        "✓ Saved Antigravity OAuth client credentials to {} (never written to git or cache).",
                        backend
                    );
                }
                Err(err) => {
                    eprintln!("Error: {}", err);
                    std::process::exit(1);
                }
            }
        }
        AccountCommand::Add {
            provider,
            label,
            path,
            id,
        } => {
            let Some(prov) = ProviderId::from_str_loose(&provider) else {
                eprintln!(
                    "Error: unknown provider '{}'. Expected one of: agy, codex, claude.",
                    provider
                );
                std::process::exit(1);
            };
            if !matches!(prov, ProviderId::Agy | ProviderId::Codex | ProviderId::Claude) {
                eprintln!(
                    "Error: multi-account monitoring is supported for agy, codex, and claude."
                );
                std::process::exit(1);
            }
            let expanded = paths.expand_path(&path);
            if !expanded.exists() {
                eprintln!(
                    "Warning: path '{}' does not exist yet; saving profile anyway.",
                    expanded.display()
                );
            }
            let acct_id = sanitize_account_key(id.as_deref().unwrap_or(&label));
            let mut cfg = AppConfig::load(paths);
            if prov == ProviderId::Agy {
                cfg.ignored_agy_accounts.retain(|k| k != &acct_id);
            }
            if let Some(existing) = cfg
                .accounts
                .iter_mut()
                .find(|a| a.provider == prov && a.id == acct_id)
            {
                existing.label = label.clone();
                existing.path = path.clone();
                existing.source = "path".to_string();
                existing.enabled = true;
            } else {
                cfg.accounts.push(AccountProfileConfig::new_path(
                    prov,
                    acct_id.clone(),
                    label.clone(),
                    path.clone(),
                ));
            }
            if let Err(e) = cfg.save(paths) {
                eprintln!("Error saving config: {}", e);
                std::process::exit(1);
            }
            notify_running_bar(paths);
            println!(
                "✓ Added {} account '{}' (id={}, path={})",
                prov.display_name(),
                label,
                acct_id,
                path
            );
        }
        AccountCommand::Remove { provider, target } => {
            let Some(prov) = ProviderId::from_str_loose(&provider) else {
                eprintln!(
                    "Error: unknown provider '{}'. Expected one of: agy, codex, claude.",
                    provider
                );
                std::process::exit(1);
            };
            let target_lower = target.trim().to_ascii_lowercase();
            let target_sanitized = sanitize_account_key(&target);
            let mut cfg = AppConfig::load(paths);
            let before = cfg.accounts.len();
            let mut removed_ids: Vec<String> = Vec::new();
            let mut removed_oauth_ids: Vec<String> = Vec::new();
            cfg.accounts.retain(|a| {
                let matched = a.provider == prov
                    && (a.id.eq_ignore_ascii_case(&target)
                        || a.id == target_sanitized
                        || a.label.to_ascii_lowercase() == target_lower);
                if matched {
                    removed_ids.push(a.id.clone());
                    if a.is_oauth() {
                        removed_oauth_ids.push(a.id.clone());
                    }
                }
                !matched
            });
            let removed_cfg = before - cfg.accounts.len();

            // Check whether target matches an auto-discovered read-only ~/.antigravity_tools account
            let mut ignored_external = false;
            if prov == ProviderId::Agy {
                for at in loaders::agy::read_antigravity_tools_accounts(paths) {
                    if at.account_key.eq_ignore_ascii_case(&target)
                        || at.account_key == target_sanitized
                        || at.label.to_ascii_lowercase() == target_lower
                        || at.email.eq_ignore_ascii_case(&target)
                    {
                        removed_ids.push(at.account_key.clone());
                        if !cfg.ignored_agy_accounts.contains(&at.account_key) {
                            cfg.ignored_agy_accounts.push(at.account_key);
                            ignored_external = true;
                        }
                    }
                }
            }

            if removed_cfg > 0 || ignored_external {
                if let Err(e) = cfg.save(paths) {
                    eprintln!("Error saving config: {}", e);
                    std::process::exit(1);
                }
            }

            // Clear managed OAuth credentials from keyring / 0600 store
            let mut removed_creds = 0usize;
            if prov == ProviderId::Agy {
                for id in &removed_oauth_ids {
                    if loaders::agy::delete_managed_oauth_creds(paths, id) {
                        removed_creds += 1;
                    }
                }
                if removed_oauth_ids.is_empty()
                    && loaders::agy::delete_managed_oauth_creds(paths, &target_sanitized)
                {
                    removed_creds += 1;
                }
            }

            // Also remove matching cache files under ~/.cache/waybar-usage/accounts/<provider>/
            let mut removed_cache = 0usize;
            let cache_dir = paths.accounts_cache_dir(prov);
            if let Ok(rd) = fs::read_dir(&cache_dir) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                    if stem.starts_with('_') || stem.starts_with('.') {
                        continue;
                    }
                    let mut should_remove =
                        stem == target_sanitized || removed_ids.iter().any(|id| id == stem);
                    if !should_remove
                        && let Ok(raw) = fs::read_to_string(&p)
                        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
                    {
                        let snap_id = val.get("account_id").and_then(|v| v.as_str()).unwrap_or("");
                        let snap_lbl = val.get("label").and_then(|v| v.as_str()).unwrap_or("");
                        if snap_id.eq_ignore_ascii_case(&target)
                            || snap_id == target_sanitized
                            || snap_lbl.to_ascii_lowercase() == target_lower
                        {
                            should_remove = true;
                        }
                    }
                    if should_remove && fs::remove_file(&p).is_ok() {
                        removed_cache += 1;
                    }
                }
            }

            if removed_cfg == 0 && removed_cache == 0 && removed_creds == 0 && !ignored_external {
                eprintln!(
                    "No matching {} account '{}' found in config, credentials, or cache.",
                    prov.display_name(),
                    target
                );
                std::process::exit(1);
            }
            notify_running_bar(paths);
            println!(
                "✓ Removed {} account '{}' ({} config profile(s), {} credential(s), {} cached snapshot(s){})",
                prov.display_name(),
                target,
                removed_cfg,
                removed_creds,
                removed_cache,
                if ignored_external {
                    ", ignored from ~/.antigravity_tools (original untouched)"
                } else {
                    ""
                }
            );
        }
    }
}

fn run_action(paths: &DataPaths, kind: ActionKind) {
    let mut cfg = AppConfig::load(paths);
    match kind {
        ActionKind::ToggleMode => {
            cfg.bar_display_mode = if cfg.bar_display_mode == "single" {
                "top".to_string()
            } else {
                "single".to_string()
            };
            let _ = cfg.save(paths);
            notify_running_bar(paths);
        }
        ActionKind::CycleProvider { prev } => {
            let active: Vec<ProviderId> = cfg
                .card_order
                .iter()
                .copied()
                .filter(|&p| !cfg.is_hidden(p) && is_provider_installed(p, paths))
                .collect();
            if !active.is_empty() {
                let cur = active
                    .iter()
                    .position(|&p| p == cfg.pinned_provider)
                    .unwrap_or(0);
                let next = if prev {
                    (cur + active.len() - 1) % active.len()
                } else {
                    (cur + 1) % active.len()
                };
                cfg.pinned_provider = active[next];
                cfg.bar_display_mode = "single".to_string();
                let _ = cfg.save(paths);
                notify_running_bar(paths);
            }
        }
        ActionKind::CyclePool => {
            cfg.cycle_agy_pool(&[]);
            let _ = cfg.save(paths);
            notify_running_bar(paths);
        }
        ActionKind::CycleWindow => {
            cfg.cycle_usage_window();
            let _ = cfg.save(paths);
            notify_running_bar(paths);
        }
        ActionKind::ToggleHide { provider } => {
            if let Some(p) = ProviderId::from_str_loose(&provider) {
                cfg.toggle_hidden(p);
                let _ = cfg.save(paths);
                notify_running_bar(paths);
            }
        }
        ActionKind::Refresh => {
            probe_blocking_all_accounts(paths, &cfg);
            refresh_blocking(paths);
            notify_running_bar(paths);
        }
    }
}

fn run_doctor(paths: &DataPaths) {
    let cfg = AppConfig::load(paths);
    let agy_diag = loaders::agy::collect_diagnostics(paths, &cfg);
    println!("waybar-usage doctor");
    println!("  Config file       : {}", paths.config_file().display());
    println!("  Cache dir         : {}", paths.cache_dir.display());
    println!("  Usage window      : {}", cfg.usage_window);
    println!("  Configured accts  : {}", cfg.accounts.len());
    println!(
        "  Antigravity Tools : {}",
        if agy_diag.antigravity_tools_detected {
            format!(
                "detected ({} enabled account(s), read-only sync active)",
                agy_diag.antigravity_tools_accounts
            )
        } else {
            "not found".to_string()
        }
    );
    println!("  AGY User-Agent    : {}", agy_diag.user_agent);
    println!(
        "  AGY OAuth Client  : {}",
        agy_diag
            .oauth_client_source
            .unwrap_or("not configured (optional; needed for `account login agy`)")
    );
    println!(
        "  AGY Keyring       : {} (managed OAuth accounts: {})",
        if agy_diag.keyring_available {
            "secret-tool available (isolated service=waybar-usage-agy)"
        } else {
            "0600 file fallback (~/.local/share/waybar-usage/credentials/agy/)"
        },
        agy_diag.managed_oauth_accounts
    );
    println!(
        "  GTK4 Layer-Shell  : {}",
        if gtk4::init().is_ok() && gtk4_layer_shell::is_supported() {
            "supported (Wayland Layer-Shell + native fractional scaling ready)"
        } else {
            "fallback window mode (no active Wayland Layer-Shell session)"
        }
    );
    println!(
        "  Brand Icon Font   : {}",
        if icons::is_icon_font_installed(paths) {
            format!("installed ({})", icons::user_font_path(paths).display())
        } else {
            "not installed (run `waybar-usage setup`)".to_string()
        }
    );
    println!(
        "  Claude Hook       : {}",
        if is_claude_hook_installed(paths) {
            "installed"
        } else {
            "not installed (run `waybar-usage setup`)"
        }
    );
    for p in ProviderId::ALL {
        println!(
            "  Provider {:<12}: {}",
            p.display_name(),
            if is_provider_installed(p, paths) {
                "detected"
            } else {
                "not found"
            }
        );
    }
}
