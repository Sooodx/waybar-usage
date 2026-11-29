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

use clap::{Parser, Subcommand};

use crate::config::{AppConfig, DataPaths, notify_running_bar};
use crate::hook::{current_binary_path, is_claude_hook_installed, setup_hooks, unsetup_hooks};
use crate::loaders::agy::probe_blocking_into_cache;
use crate::loaders::is_provider_installed;
use crate::models::{ProviderId, format_tokens_m, format_usd};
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
    /// Cycle project leaderboard window (1d -> yesterday -> 7d -> 30d -> all)
    CycleWindow,
    /// Toggle visibility of a provider card
    ToggleHide {
        provider: String,
    },
    /// Refresh remote Antigravity quota & service status caches and signal Waybar
    Refresh,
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
        "waybar-usage  │  Today: {} tokens ({})  │  Yesterday: {} tokens ({})",
        format_tokens_m(state.today.tokens),
        format_usd(state.today.cost_usd),
        format_tokens_m(state.yesterday.tokens),
        format_usd(state.yesterday.cost_usd),
    );
    println!("──────────────────────────────────────────────────────────────────────");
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
        println!(
            "{:<14}  │  {}  │  {}",
            card.provider.display_name(),
            fmt_slot(card.session.as_ref()),
            fmt_slot(card.weekly.as_ref()),
        );
    }
    if !state.projects.today.is_empty() {
        println!("──────────────────────────────────────────────────────────────────────");
        println!("Top Projects Today:");
        for (i, p) in state.projects.today.iter().enumerate() {
            println!(
                "  {}. {:<24} {:>10}   {:>8}",
                i + 1,
                p.name,
                format_tokens_m(p.tokens),
                format_usd(p.cost_usd)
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
            cfg.cycle_project_window();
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
            let _ = probe_blocking_into_cache(paths);
            refresh_blocking(paths);
            notify_running_bar(paths);
        }
    }
}

fn run_doctor(paths: &DataPaths) {
    println!("waybar-usage doctor");
    println!("  Config file       : {}", paths.config_file().display());
    println!("  Cache dir         : {}", paths.cache_dir.display());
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
