use std::cell::RefCell;
use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::rc::Rc;

use gtk4 as gtk;
use gtk::prelude::*;
use gtk::{cairo, gdk, gdk_pixbuf, gio, glib, graphene, pango};
use gtk4_layer_shell::LayerShell;
use serde_json::Value;

use crate::config::{AppConfig, DataPaths, notify_running_bar};
use crate::hook::{current_binary_path, setup_hooks, unsetup_hooks};
use crate::i18n::{activity_label, tr, window_tab_label};
use crate::icons::{brand_svg_colored, pango_provider_icon};
use crate::loaders::agy::probe_blocking_all_accounts;
use crate::models::{
    AccountQuotaView, ActivityLevel, DashboardState, ProviderCardView, ProviderId, QuotaRowView,
    QuotaSeverity, format_tokens_m, format_usd,
};
use crate::quota::build_dashboard_state;
use crate::service_status::refresh_blocking;

const CARD_WIDTH: i32 = 388;
const SCREEN_GAP: i32 = 8;
const DEFAULT_BAR_BOTTOM: i32 = 45;

#[derive(Clone, Copy)]
struct ThemePalette {
    bg: &'static str,
    surface: &'static str,
    surface_alt: &'static str,
    border: &'static str,
    text: &'static str,
    muted: &'static str,
    dim: &'static str,
    accent: &'static str,
    green: &'static str,
    yellow: &'static str,
    peach: &'static str,
    red: &'static str,
    track_rgb: (f64, f64, f64, f64),
}

fn theme_palette(theme: &str) -> ThemePalette {
    match theme {
        "latte" => ThemePalette {
            bg: "#eff1f5",
            surface: "#e6e9ef",
            surface_alt: "#dce0e8",
            border: "#bcc0cc",
            text: "#4c4f69",
            muted: "#6c6f85",
            dim: "#8c8fa1",
            accent: "#1e66f5",
            green: "#40a02b",
            yellow: "#df8e1d",
            peach: "#fe640b",
            red: "#d20f39",
            track_rgb: (0.30, 0.31, 0.41, 0.14),
        },
        "classic" => ThemePalette {
            bg: "#0e151d",
            surface: "#18222e",
            surface_alt: "#212e3d",
            border: "#2d3d50",
            text: "#f0f4f8",
            muted: "#9fb0c2",
            dim: "#687b8f",
            accent: "#58d6e6",
            green: "#30d158",
            yellow: "#ffc439",
            peach: "#f49164",
            red: "#ff453a",
            track_rgb: (1.0, 1.0, 1.0, 0.10),
        },
        "matrix" => ThemePalette {
            bg: "#050b07",
            surface: "#0b1810",
            surface_alt: "#122619",
            border: "#1e462b",
            text: "#b8ffcb",
            muted: "#64b87d",
            dim: "#3b754d",
            accent: "#00ff66",
            green: "#00ff66",
            yellow: "#d4ff33",
            peach: "#ff9933",
            red: "#ff3355",
            track_rgb: (0.0, 1.0, 0.4, 0.14),
        },
        _ => ThemePalette {
            // Catppuccin Mocha (matches user's Waybar style.css)
            bg: "#1e1e2e",
            surface: "#313244",
            surface_alt: "#45475a",
            border: "#45475a",
            text: "#cdd6f4",
            muted: "#a6adc8",
            dim: "#6c7086",
            accent: "#89b4fa",
            green: "#a6e3a1",
            yellow: "#f9e2af",
            peach: "#fab387",
            red: "#f38ba8",
            track_rgb: (0.42, 0.44, 0.53, 0.25),
        },
    }
}

fn build_css(p: &ThemePalette) -> String {
    format!(
        "
        window.usage-popup {{
            background-color: transparent;
            background-image: none;
        }}
        .usage-root {{
            background-color: {bg};
            color: {text};
            border: 1px solid {border};
            border-radius: 14px;
            padding: 12px;
            font-family: 'JetBrainsMono NFP', 'Noto Sans CJK SC', 'Noto Sans CJK TC', sans-serif;
            font-size: 13px;
        }}
        .usage-root label {{ color: inherit; }}
        .top-title {{ font-size: 15px; font-weight: 800; color: {accent}; }}
        .rate-pill {{
            background-color: {surface};
            color: {muted};
            border-radius: 8px;
            padding: 2px 8px;
            font-size: 11px;
            font-weight: 700;
        }}
        .rate-pill.active {{ color: {peach}; }}
        .rate-pill.heavy {{ color: {red}; }}
        button.icon-btn {{
            min-height: 26px;
            min-width: 26px;
            padding: 0 7px;
            border-radius: 8px;
            border: 1px solid transparent;
            background-color: {surface};
            background-image: none;
            color: {text};
            box-shadow: none;
        }}
        button.icon-btn:hover {{ background-color: {surface_alt}; }}
        button.icon-btn.primary {{
            background-color: {accent};
            color: {bg};
            font-weight: 700;
        }}
        .outage-banner {{
            background-color: {surface};
            border: 1px solid {peach};
            border-radius: 9px;
            padding: 6px 10px;
            color: {peach};
            font-size: 12px;
            font-weight: 700;
        }}
        .quota-card {{
            background-color: {surface};
            border-radius: 10px;
            padding: 10px 11px;
            border: 1px solid transparent;
        }}
        .quota-card.abnormal {{ border-color: {peach}; }}
        .brand-logo-wrap {{
            background-color: {bg};
            border: 1px solid {border};
            border-radius: 7px;
            padding: 3px;
        }}
        .card-brand {{ font-size: 14px; font-weight: 800; }}
        .card-meta {{ font-size: 11px; color: {muted}; }}
        button.acct-drop-btn {{
            min-height: 24px;
            padding: 1px 8px;
            border-radius: 7px;
            border: 1px solid {border};
            background-color: {bg};
            background-image: none;
            color: {text};
            font-size: 11px;
            font-weight: 700;
            box-shadow: none;
        }}
        button.acct-drop-btn:hover {{ background-color: {surface_alt}; }}
        button.acct-drop-btn.open {{
            border-color: {accent};
            color: {accent};
        }}
        .acct-menu-box {{
            background-color: {bg};
            border: 1px solid {border};
            border-radius: 8px;
            padding: 3px;
        }}
        button.acct-menu-item {{
            min-height: 24px;
            padding: 2px 8px;
            border-radius: 6px;
            border: none;
            background-color: transparent;
            background-image: none;
            color: {text};
            font-size: 11px;
            box-shadow: none;
        }}
        button.acct-menu-item:hover {{ background-color: {surface}; }}
        button.acct-menu-item.selected {{
            background-color: {surface_alt};
            color: {accent};
            font-weight: 700;
        }}
        .acct-badge {{
            font-size: 9px;
            font-weight: 800;
            color: {accent};
            background-color: {surface};
            border: 1px solid {border};
            border-radius: 4px;
            padding: 0 4px;
        }}
        .row-title {{ font-size: 12px; font-weight: 600; color: {text}; }}
        .row-pct {{ font-size: 12px; font-weight: 800; }}
        .row-pct.warn {{ color: {yellow}; }}
        .row-pct.crit {{ color: {red}; }}
        .row-reset {{ font-size: 11px; color: {muted}; }}
        .row-reset.burn {{ color: {yellow}; font-weight: 700; }}
        button.seg-btn {{
            min-height: 22px;
            min-width: 28px;
            padding: 0 7px;
            border-radius: 6px;
            background-color: {bg};
            background-image: none;
            color: {muted};
            font-size: 11px;
            border: none;
            box-shadow: none;
        }}
        button.seg-btn:hover {{ color: {text}; background-color: {surface_alt}; }}
        button.seg-btn.selected {{
            background-color: {accent};
            color: {bg};
            font-weight: 700;
        }}
        .proj-rank {{ color: {dim}; font-size: 11px; font-weight: 700; }}
        .proj-name {{ font-size: 12px; font-weight: 700; color: {text}; }}
        .proj-tok {{ font-size: 11px; color: {muted}; }}
        .proj-cost {{ font-size: 12px; font-weight: 700; color: {green}; }}
        .footer-box {{
            border-top: 1px solid {surface};
            padding-top: 7px;
        }}
        .footer-today {{ font-size: 12px; font-weight: 700; color: {text}; }}
        .footer-cost {{ font-size: 13px; font-weight: 800; color: {green}; }}
        .footer-sub {{ font-size: 11px; color: {dim}; }}
        .settings-box {{
            background-color: {surface};
            border-radius: 10px;
            padding: 9px 10px;
        }}
        .settings-hdr {{ font-size: 11px; font-weight: 700; color: {muted}; }}
        ",
        bg = p.bg,
        surface = p.surface,
        surface_alt = p.surface_alt,
        border = p.border,
        text = p.text,
        muted = p.muted,
        dim = p.dim,
        accent = p.accent,
        green = p.green,
        yellow = p.yellow,
        peach = p.peach,
        red = p.red,
    )
}

struct PopupCtx {
    paths: DataPaths,
    cfg: AppConfig,
    mock: bool,
    settings_open: bool,
    refreshing: bool,
    rerender_queued: bool,
    applied_theme: String,
    /// In-memory viewed account selection per provider (pure UI switch, never touches CLI auth)
    selected_accounts: HashMap<ProviderId, String>,
    /// Which provider card currently has its inline account selector menu open
    open_account_menu: Option<ProviderId>,
    css_provider: gtk::CssProvider,
    content_box: gtk::Box,
    window: gtk::ApplicationWindow,
}

pub fn run_popup(paths: DataPaths, mock: bool) {
    let app = gtk::Application::new(
        Some("local.waybar.UsagePopup"),
        gio::ApplicationFlags::FLAGS_NONE,
    );

    app.connect_activate(move |app| {
        let existing = app.windows();
        if let Some(first) = existing.first() {
            first.close();
            return;
        }
        build_popup_window(app, paths.clone(), mock);
    });

    let empty_args: [&str; 0] = [];
    app.run_with_args(&empty_args);
}

fn build_popup_window(app: &gtk::Application, paths: DataPaths, mock: bool) {
    let cfg = AppConfig::load(&paths);
    let palette = theme_palette(&cfg.theme);

    let window = gtk::ApplicationWindow::new(app);
    window.set_title(Some("waybar-usage"));
    window.set_decorated(false);
    window.add_css_class("usage-popup");

    let css_provider = gtk::CssProvider::new();
    css_provider.load_from_string(&build_css(&palette));
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &css_provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    let root_card = gtk::Box::new(gtk::Orientation::Vertical, 8);
    root_card.set_size_request(CARD_WIDTH, -1);
    root_card.add_css_class("usage-root");

    let mut backdrops: Vec<gtk::Window> = Vec::new();
    if gtk4_layer_shell::is_supported() {
        let display = gtk::prelude::WidgetExt::display(&window);
        let (monitor, top_margin, right_margin) = popup_position(&display);
        setup_layer_window(&window.clone().upcast(), monitor.as_ref());

        let overlay = gtk::Overlay::new();
        let w_close = window.clone();
        let card_for_bounds = root_card.clone();
        let dismiss_box = make_dismiss_box(move |area, x, y| {
            if let Some(bounds) = card_for_bounds.compute_bounds(area)
                && bounds.contains_point(&graphene::Point::new(x as f32, y as f32))
            {
                return;
            }
            w_close.close();
        });
        overlay.set_child(Some(&dismiss_box));

        let hitbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
        hitbox.set_halign(gtk::Align::End);
        hitbox.set_valign(gtk::Align::Start);
        hitbox.set_margin_top(top_margin);
        hitbox.set_margin_end(right_margin);
        hitbox.append(&root_card);

        overlay.add_overlay(&hitbox);
        window.set_child(Some(&overlay));

        if let Some(active_mon) = monitor {
            let monitors = display.monitors();
            for idx in 0..monitors.n_items() {
                if let Some(other) = monitors.item(idx).and_downcast::<gdk::Monitor>()
                    && other != active_mon
                {
                    let bd = gtk::Window::new();
                    bd.set_decorated(false);
                    setup_layer_window(&bd, Some(&other));
                    let w_close2 = window.clone();
                    bd.set_child(Some(&make_dismiss_box(move |_, _, _| w_close2.close())));
                    backdrops.push(bd);
                }
            }
        }
    } else {
        window.set_child(Some(&root_card));
        window.connect_is_active_notify(|win| {
            if !win.is_active() {
                win.close();
            }
        });
    }

    // Close on Escape key
    let key_ctrl = gtk::EventControllerKey::new();
    let w_esc = window.clone();
    key_ctrl.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape {
            w_esc.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(key_ctrl);

    for bd in &backdrops {
        let bd_clone = bd.clone();
        window.connect_close_request(move |_| {
            bd_clone.close();
            glib::Propagation::Proceed
        });
        let bd_clone2 = bd.clone();
        window.connect_destroy(move |_| {
            bd_clone2.close();
        });
    }

    let applied_theme = cfg.theme.clone();
    let ctx = Rc::new(RefCell::new(PopupCtx {
        paths,
        cfg,
        mock,
        settings_open: false,
        refreshing: false,
        rerender_queued: false,
        applied_theme,
        selected_accounts: HashMap::new(),
        open_account_menu: None,
        css_provider,
        content_box: root_card,
        window: window.clone(),
    }));

    render_popup_contents(&ctx);
    window.present();
    for bd in backdrops {
        bd.present();
    }
}

fn setup_layer_window(win: &gtk::Window, monitor: Option<&gdk::Monitor>) {
    win.add_css_class("usage-popup");
    win.init_layer_shell();
    win.set_namespace(Some("waybar-usage"));
    win.set_layer(gtk4_layer_shell::Layer::Overlay);
    win.set_keyboard_mode(gtk4_layer_shell::KeyboardMode::OnDemand);
    win.set_exclusive_zone(-1);
    if let Some(m) = monitor {
        win.set_monitor(Some(m));
    }
    for edge in [
        gtk4_layer_shell::Edge::Top,
        gtk4_layer_shell::Edge::Right,
        gtk4_layer_shell::Edge::Bottom,
        gtk4_layer_shell::Edge::Left,
    ] {
        win.set_anchor(edge, true);
    }
}

fn make_dismiss_box<F: Fn(&gtk::Box, f64, f64) + 'static>(on_dismiss: F) -> gtk::Box {
    let area = gtk::Box::new(gtk::Orientation::Vertical, 0);
    area.set_hexpand(true);
    area.set_vexpand(true);
    let click = gtk::GestureClick::new();
    click.set_button(0);
    let area_ref = area.clone();
    click.connect_released(move |_, _, x, y| {
        on_dismiss(&area_ref, x, y);
    });
    area.add_controller(click);
    area
}

fn schedule_rerender(ctx: &Rc<RefCell<PopupCtx>>) {
    let should_schedule = {
        let mut b = ctx.borrow_mut();
        if b.rerender_queued {
            false
        } else {
            b.rerender_queued = true;
            true
        }
    };
    if should_schedule {
        let ctx_ref = Rc::clone(ctx);
        glib::idle_add_local_once(move || {
            ctx_ref.borrow_mut().rerender_queued = false;
            render_popup_contents(&ctx_ref);
        });
    }
}

fn hyprctl_json(subcmd: &str) -> Option<Value> {
    let out = Command::new("hyprctl")
        .args(["-j", subcmd])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| serde_json::from_slice(&out.stdout).ok())
        .flatten()
}

fn monitor_at_point(display: &gdk::Display, x: i32, y: i32) -> Option<gdk::Monitor> {
    let monitors = display.monitors();
    for idx in 0..monitors.n_items() {
        if let Some(mon) = monitors.item(idx).and_downcast::<gdk::Monitor>() {
            let g = mon.geometry();
            if x >= g.x() && x < g.x() + g.width() && y >= g.y() && y < g.y() + g.height() {
                return Some(mon);
            }
        }
    }
    None
}

fn first_monitor(display: &gdk::Display) -> Option<gdk::Monitor> {
    display.monitors().item(0).and_downcast::<gdk::Monitor>()
}

fn popup_position(display: &gdk::Display) -> (Option<gdk::Monitor>, i32, i32) {
    let cursor = hyprctl_json("cursorpos");
    let cx = cursor
        .as_ref()
        .and_then(|c| c.get("x"))
        .and_then(Value::as_i64)
        .map(|v| v as i32);
    let cy = cursor
        .as_ref()
        .and_then(|c| c.get("y"))
        .and_then(Value::as_i64)
        .map(|v| v as i32);

    let monitor = if let (Some(x), Some(y)) = (cx, cy) {
        monitor_at_point(display, x, y).or_else(|| first_monitor(display))
    } else {
        first_monitor(display)
    };

    let Some(mon) = monitor else {
        return (None, DEFAULT_BAR_BOTTOM + SCREEN_GAP, 14);
    };
    let geom = mon.geometry();
    let pointer_rel_x = cx.unwrap_or(geom.x() + geom.width() - 140) - geom.x();
    let mut right = geom.width() - pointer_rel_x - CARD_WIDTH / 2;
    right = right.clamp(
        SCREEN_GAP,
        (geom.width() - CARD_WIDTH - SCREEN_GAP).max(SCREEN_GAP),
    );

    let mut top = DEFAULT_BAR_BOTTOM;
    if let Some(arr) = hyprctl_json("monitors").and_then(|v| v.as_array().cloned()) {
        for m in arr {
            let mx = m.get("x").and_then(Value::as_i64).map(|v| v as i32);
            let my = m.get("y").and_then(Value::as_i64).map(|v| v as i32);
            if mx == Some(geom.x()) && my == Some(geom.y()) {
                if let Some(res_top) = m
                    .get("reserved")
                    .and_then(Value::as_array)
                    .and_then(|r| r.get(1))
                    .and_then(Value::as_i64)
                    .filter(|&v| v > 0)
                {
                    top = res_top as i32;
                }
                break;
            }
        }
    }

    (Some(mon), top + SCREEN_GAP, right)
}

fn render_popup_contents(ctx: &Rc<RefCell<PopupCtx>>) {
    let (paths, cfg, mock, settings_open, refreshing) = {
        let mut borrow = ctx.borrow_mut();
        if borrow.applied_theme != borrow.cfg.theme {
            let pal = theme_palette(&borrow.cfg.theme);
            borrow.css_provider.load_from_string(&build_css(&pal));
            borrow.applied_theme = borrow.cfg.theme.clone();
        }
        while let Some(child) = borrow.content_box.first_child() {
            borrow.content_box.remove(&child);
        }
        (
            borrow.paths.clone(),
            borrow.cfg.clone(),
            borrow.mock,
            borrow.settings_open,
            borrow.refreshing,
        )
    };

    let state = build_dashboard_state(&paths, &cfg, true, mock);
    let palette = theme_palette(&cfg.theme);
    let lang = &state.language;

    let container = ctx.borrow().content_box.clone();

    // ── 1. Top Header Bar ──
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let title_lbl = gtk::Label::new(Some("📊 Usage"));
    title_lbl.add_css_class("top-title");
    header.append(&title_lbl);

    let rate_badge = gtk::Label::new(Some(&format!(
        "⚡ {}",
        activity_label(lang, state.activity_level)
    )));
    rate_badge.add_css_class("rate-pill");
    match state.activity_level {
        ActivityLevel::Active => rate_badge.add_css_class("active"),
        ActivityLevel::Heavy => rate_badge.add_css_class("heavy"),
        _ => {}
    }
    header.append(&rate_badge);

    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    header.append(&spacer);

    let refresh_btn = gtk::Button::with_label(if refreshing { "…" } else { "↻" });
    refresh_btn.add_css_class("icon-btn");
    refresh_btn.set_tooltip_text(Some(tr(lang, "refresh_tip")));
    refresh_btn.set_sensitive(!refreshing);
    {
        let ctx_ref = Rc::clone(ctx);
        refresh_btn.connect_clicked(move |_| {
            trigger_async_refresh(&ctx_ref);
        });
    }
    header.append(&refresh_btn);

    let gear_btn = gtk::Button::with_label("⚙");
    gear_btn.add_css_class("icon-btn");
    if settings_open {
        gear_btn.add_css_class("primary");
    }
    gear_btn.set_tooltip_text(Some(tr(lang, "settings_title")));
    {
        let ctx_ref = Rc::clone(ctx);
        gear_btn.connect_clicked(move |_| {
            {
                let mut b = ctx_ref.borrow_mut();
                b.settings_open = !b.settings_open;
            }
            schedule_rerender(&ctx_ref);
        });
    }
    header.append(&gear_btn);
    container.append(&header);

    // ── 2. Service Outage Banners ──
    for alert in &state.service_alerts {
        let st_txt = match alert.status.as_str() {
            "major_outage" => tr(lang, "service_major_outage"),
            "partial_outage" => tr(lang, "service_partial_outage"),
            _ => tr(lang, "service_degraded"),
        };
        let banner = gtk::Label::new(Some(&format!("⚠ {} · {}", alert.service_name, st_txt)));
        banner.set_xalign(0.0);
        banner.add_css_class("outage-banner");
        container.append(&banner);
    }

    // ── 3. Provider Quota Cards ──
    let visible_cards: Vec<&ProviderCardView> = state
        .cards
        .iter()
        .filter(|c| !c.hidden && (c.available || c.installed))
        .collect();
    let compact = visible_cards.len() >= 4;

    for card in &visible_cards {
        let card_widget = build_provider_card(card, lang, &palette, compact, ctx);
        container.append(&card_widget);
    }

    // ── 4. Top Models Card (24h / 7d / 30d) ──
    let models_card = build_models_card(&state, &cfg, &palette, ctx);
    container.append(&models_card);

    // ── 5. Collapsible Settings Drawer ──
    if settings_open {
        let settings_widget = build_settings_drawer(&state, &cfg, ctx);
        container.append(&settings_widget);
    }

    // ── 6. Footer Summary (follows selected usage_window) ──
    let footer = build_footer(&state, &cfg, ctx);
    container.append(&footer);
}

fn build_provider_card(
    card: &ProviderCardView,
    lang: &str,
    palette: &ThemePalette,
    compact: bool,
    ctx: &Rc<RefCell<PopupCtx>>,
) -> gtk::Box {
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, if compact { 5 } else { 7 });
    vbox.add_css_class("quota-card");
    if card.service_abnormal {
        vbox.add_css_class("abnormal");
    }

    let (selected_id, menu_open) = {
        let b = ctx.borrow();
        (
            b.selected_accounts.get(&card.provider).cloned(),
            b.open_account_menu == Some(card.provider),
        )
    };
    let viewed_acc: Option<&AccountQuotaView> = selected_id
        .as_deref()
        .and_then(|id| card.account_by_id(id))
        .or_else(|| card.active_account());

    // Card header with GPU-scaled official SVG brand logo
    let hdr = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    hdr.set_valign(gtk::Align::Center);
    let logo_widget = build_brand_logo_widget(card.provider);
    hdr.append(&logo_widget);

    let brand_lbl = gtk::Label::new(None);
    brand_lbl.set_markup(&format!(
        "<span foreground=\"{}\" weight=\"heavy\">{}</span>",
        card.provider.brand_hex(),
        glib::markup_escape_text(card.provider.display_name()),
    ));
    brand_lbl.set_valign(gtk::Align::Center);
    brand_lbl.add_css_class("card-brand");
    hdr.append(&brand_lbl);

    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    hdr.append(&spacer);

    let multi_account = card.accounts.len() >= 2;
    if multi_account {
        if let Some(acc) = viewed_acc {
            let dot = if acc.is_active { "●" } else { "○" };
            let arrow = if menu_open { "▴" } else { "▾" };
            let btn_lbl = format!("{} {} {}", dot, acc.label, arrow);
            let drop_btn = gtk::Button::with_label(&btn_lbl);
            drop_btn.add_css_class("acct-drop-btn");
            if menu_open {
                drop_btn.add_css_class("open");
            }
            let ctx_ref = Rc::clone(ctx);
            let provider = card.provider;
            drop_btn.connect_clicked(move |_| {
                {
                    let mut b = ctx_ref.borrow_mut();
                    b.open_account_menu = if b.open_account_menu == Some(provider) {
                        None
                    } else {
                        Some(provider)
                    };
                }
                schedule_rerender(&ctx_ref);
            });
            hdr.append(&drop_btn);
        }
    } else if let Some(acc) = viewed_acc {
        let meta_str = match (&acc.badge, &acc.stale_text) {
            (Some(b), Some(s)) => Some(format!("{} · {}", b, s)),
            (Some(b), None) => Some(b.clone()),
            (None, Some(s)) => Some(s.clone()),
            (None, None) => None,
        };
        if let Some(m) = meta_str {
            let meta_lbl = gtk::Label::new(Some(&m));
            meta_lbl.add_css_class("card-meta");
            hdr.append(&meta_lbl);
        }
    }
    vbox.append(&hdr);

    // Inline themed account switcher menu (compact & right-aligned, avoids gtk4-layer-shell GtkPopover issues)
    if multi_account && menu_open {
        let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        menu_box.add_css_class("acct-menu-box");
        menu_box.set_halign(gtk::Align::End);
        menu_box.set_hexpand(false);
        let current_id = viewed_acc.map(|a| a.account_id.as_str()).unwrap_or("");
        for acc in &card.accounts {
            let is_selected = acc.account_id == current_id;
            let row_btn = gtk::Button::new();
            row_btn.add_css_class("acct-menu-item");
            if is_selected {
                row_btn.add_css_class("selected");
            }
            let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row_box.set_valign(gtk::Align::Center);

            let dot = if acc.is_active { "●" } else { "○" };
            let left_text = format!("{} {}", dot, acc.label);
            let left_lbl = gtk::Label::new(Some(&left_text));
            left_lbl.set_xalign(0.0);
            left_lbl.set_hexpand(true);
            left_lbl.set_max_width_chars(20);
            left_lbl.set_ellipsize(pango::EllipsizeMode::End);
            row_box.append(&left_lbl);

            if let Some(ref badge) = acc.badge
                && !badge.trim().is_empty()
            {
                let badge_lbl = gtk::Label::new(Some(badge));
                badge_lbl.add_css_class("acct-badge");
                badge_lbl.set_valign(gtk::Align::Center);
                row_box.append(&badge_lbl);
            }

            row_btn.set_child(Some(&row_box));

            let ctx_ref = Rc::clone(ctx);
            let provider = card.provider;
            let target_id = acc.account_id.clone();
            row_btn.connect_clicked(move |_| {
                {
                    let mut b = ctx_ref.borrow_mut();
                    b.selected_accounts.insert(provider, target_id.clone());
                    b.open_account_menu = None;
                }
                schedule_rerender(&ctx_ref);
            });
            menu_box.append(&row_btn);
        }
        vbox.append(&menu_box);
    } else if multi_account
        && let Some(acc) = viewed_acc
    {
        let meta_str = match (&acc.badge, &acc.stale_text) {
            (Some(b), Some(s)) => Some(format!("{} · {}", b, s)),
            (Some(b), None) => Some(b.clone()),
            (None, Some(s)) => Some(s.clone()),
            (None, None) => None,
        };
        if let Some(m) = meta_str {
            let meta_lbl = gtk::Label::new(Some(&m));
            meta_lbl.set_xalign(1.0);
            meta_lbl.add_css_class("card-meta");
            vbox.append(&meta_lbl);
        }
    }

    // Rows (2-column grid in compact mode when both session & weekly exist)
    let rows: Vec<&QuotaRowView> = viewed_acc
        .into_iter()
        .flat_map(|a| [&a.session, &a.weekly].into_iter().flatten())
        .collect();
    if compact && rows.len() == 2 {
        let grid = gtk::Grid::new();
        grid.set_column_homogeneous(true);
        grid.set_column_spacing(10);
        for (idx, row) in rows.into_iter().enumerate() {
            let rw = build_quota_row_widget(row, card.provider.brand_hex(), palette);
            grid.attach(&rw, idx as i32, 0, 1, 1);
        }
        vbox.append(&grid);
    } else {
        for row in rows {
            let rw = build_quota_row_widget(row, card.provider.brand_hex(), palette);
            vbox.append(&rw);
        }
    }

    if card.needs_hook_setup {
        let hook_btn = gtk::Button::with_label(&format!("⚡ {}", tr(lang, "install_hook_btn")));
        hook_btn.add_css_class("icon-btn");
        hook_btn.add_css_class("primary");
        let ctx_ref = Rc::clone(ctx);
        hook_btn.connect_clicked(move |_| {
            let paths = ctx_ref.borrow().paths.clone();
            let _ = setup_hooks(&paths, &current_binary_path());
            schedule_rerender(&ctx_ref);
        });
        vbox.append(&hook_btn);
    }

    vbox
}

fn build_brand_logo_widget(provider: ProviderId) -> gtk::Box {
    let wrap = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    wrap.add_css_class("brand-logo-wrap");
    wrap.set_halign(gtk::Align::Center);
    wrap.set_valign(gtk::Align::Center);

    const LOGICAL_PX: i32 = 18;
    const TEXTURE_PX: i32 = 64;
    let svg = brand_svg_colored(provider, provider.brand_hex());

    let rendered_img = (|| -> Option<gtk::Image> {
        let loader = gdk_pixbuf::PixbufLoader::with_type("svg").ok()?;
        loader.set_size(TEXTURE_PX, TEXTURE_PX);
        loader.write(svg.as_bytes()).ok()?;
        loader.close().ok()?;
        let pixbuf = loader.pixbuf()?;
        let texture = gdk::Texture::for_pixbuf(&pixbuf);
        let img = gtk::Image::from_paintable(Some(&texture));
        img.set_pixel_size(LOGICAL_PX);
        img.set_halign(gtk::Align::Center);
        img.set_valign(gtk::Align::Center);
        Some(img)
    })();

    if let Some(img) = rendered_img {
        wrap.append(&img);
    } else {
        let fallback = gtk::Label::new(None);
        fallback.set_markup(&pango_provider_icon(provider, true));
        wrap.append(&fallback);
    }

    wrap
}

fn build_quota_row_widget(
    row: &QuotaRowView,
    brand_hex: &str,
    palette: &ThemePalette,
) -> gtk::Box {
    let box_v = gtk::Box::new(gtk::Orientation::Vertical, 3);

    let top = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let title = gtk::Label::new(Some(&row.title));
    title.set_xalign(0.0);
    title.set_hexpand(true);
    title.add_css_class("row-title");
    top.append(&title);

    let pct_lbl = gtk::Label::new(Some(&row.percent_text));
    pct_lbl.add_css_class("row-pct");
    match row.severity {
        QuotaSeverity::Warning => pct_lbl.add_css_class("warn"),
        QuotaSeverity::Critical | QuotaSeverity::Exhausted => pct_lbl.add_css_class("crit"),
        QuotaSeverity::Normal => {}
    }
    top.append(&pct_lbl);
    box_v.append(&top);

    let fill_hex = match row.severity {
        QuotaSeverity::Critical | QuotaSeverity::Exhausted => palette.red,
        QuotaSeverity::Warning => palette.yellow,
        QuotaSeverity::Normal => brand_hex,
    };
    let bar_pct = row
        .remaining_percent()
        .map(|rem| if rem < 0.5 { 0.0 } else { rem })
        .unwrap_or(0.0);
    let bar = make_cairo_progress_bar(bar_pct, row.available, fill_hex, palette.track_rgb, 7);
    box_v.append(&bar);

    let rst = gtk::Label::new(Some(&row.reset_text));
    rst.set_xalign(0.0);
    rst.set_ellipsize(pango::EllipsizeMode::End);
    rst.add_css_class("row-reset");
    if row.burn_warning {
        rst.add_css_class("burn");
    }
    box_v.append(&rst);

    box_v
}

fn make_cairo_progress_bar(
    pct: f64,
    available: bool,
    fill_hex: &str,
    track_rgba: (f64, f64, f64, f64),
    height: i32,
) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::new();
    area.set_content_height(height);
    area.set_hexpand(true);
    let fill_rgb = parse_hex_rgb(fill_hex);
    let ratio = if available {
        (pct / 100.0).clamp(0.0, 1.0)
    } else {
        0.0
    };

    area.set_draw_func(move |_widget, cr, width, height| {
        let w = width as f64;
        let h = height as f64;
        let r = (h / 2.0).min(w / 2.0);

        draw_rounded_rect(cr, 0.0, 0.0, w, h, r);
        cr.set_source_rgba(track_rgba.0, track_rgba.1, track_rgba.2, track_rgba.3);
        let _ = cr.fill();

        if ratio > 0.0 {
            let fw = (w * ratio).max(h.min(w));
            draw_rounded_rect(cr, 0.0, 0.0, fw, h, r);
            cr.set_source_rgb(fill_rgb.0, fill_rgb.1, fill_rgb.2);
            let _ = cr.fill();
        }
    });
    area
}

fn draw_rounded_rect(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    use std::f64::consts::{FRAC_PI_2, PI};
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -FRAC_PI_2, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, FRAC_PI_2);
    cr.arc(x + r, y + h - r, r, FRAC_PI_2, PI);
    cr.arc(x + r, y + r, r, PI, 3.0 * FRAC_PI_2);
    cr.close_path();
}

fn parse_hex_rgb(hex: &str) -> (f64, f64, f64) {
    let h = hex.trim_start_matches('#');
    if h.len() == 6
        && let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&h[0..2], 16),
            u8::from_str_radix(&h[2..4], 16),
            u8::from_str_radix(&h[4..6], 16),
        )
    {
        return (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
    }
    (0.54, 0.71, 0.98)
}

fn build_models_card(
    state: &DashboardState,
    cfg: &AppConfig,
    palette: &ThemePalette,
    ctx: &Rc<RefCell<PopupCtx>>,
) -> gtk::Box {
    let lang = &state.language;
    let card = gtk::Box::new(gtk::Orientation::Vertical, 6);
    card.add_css_class("quota-card");

    let hdr = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let title = gtk::Label::new(Some(&format!("🧠 {}", tr(lang, "models_title"))));
    title.add_css_class("card-brand");
    title.set_xalign(0.0);
    title.set_hexpand(true);
    hdr.append(&title);

    for (win_key, label_key) in [("24h", "tab_24h"), ("7d", "tab_7d"), ("30d", "tab_30d")] {
        let btn = gtk::Button::with_label(tr(lang, label_key));
        btn.add_css_class("seg-btn");
        if cfg.usage_window == win_key {
            btn.add_css_class("selected");
        }
        let ctx_ref = Rc::clone(ctx);
        let key_owned = win_key.to_string();
        btn.connect_clicked(move |_| {
            {
                let mut b = ctx_ref.borrow_mut();
                b.cfg.usage_window = key_owned.clone();
                let _ = b.cfg.save(&b.paths);
                notify_running_bar(&b.paths);
            }
            schedule_rerender(&ctx_ref);
        });
        hdr.append(&btn);
    }
    card.append(&hdr);

    let win = state.windows.for_key(&cfg.usage_window);
    if win.top_models.is_empty() {
        let empty = gtk::Label::new(Some(tr(lang, "no_models")));
        empty.set_xalign(0.0);
        empty.add_css_class("row-reset");
        card.append(&empty);
    } else {
        for (idx, m) in win.top_models.iter().take(5).enumerate() {
            let mbox = gtk::Box::new(gtk::Orientation::Vertical, 2);
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 6);

            let rank = gtk::Label::new(Some(&format!("{}.", idx + 1)));
            rank.add_css_class("proj-rank");
            line.append(&rank);

            let dot = gtk::Label::new(None);
            dot.set_markup(&format!(
                "<span foreground=\"{}\">●</span>",
                m.provider.brand_hex()
            ));
            line.append(&dot);

            let name = gtk::Label::new(Some(&m.display_name));
            name.set_xalign(0.0);
            name.set_hexpand(true);
            name.set_ellipsize(pango::EllipsizeMode::End);
            name.add_css_class("proj-name");
            line.append(&name);

            let tok = gtk::Label::new(Some(&format_tokens_m(m.tokens.total_tokens)));
            tok.add_css_class("proj-tok");
            line.append(&tok);

            let cost = gtk::Label::new(Some(&format_usd(m.cost_usd)));
            cost.add_css_class("proj-cost");
            line.append(&cost);

            mbox.append(&line);
            let bar = make_cairo_progress_bar(
                m.bar_share_percent,
                true,
                m.provider.brand_hex(),
                palette.track_rgb,
                4,
            );
            mbox.append(&bar);
            card.append(&mbox);
        }
    }
    card
}

fn build_settings_drawer(
    state: &DashboardState,
    cfg: &AppConfig,
    ctx: &Rc<RefCell<PopupCtx>>,
) -> gtk::Box {
    let lang = &state.language;
    let drawer = gtk::Box::new(gtk::Orientation::Vertical, 6);
    drawer.add_css_class("settings-box");

    // Theme row
    let theme_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let t_lbl = gtk::Label::new(Some(tr(lang, "theme_label")));
    t_lbl.set_xalign(0.0);
    t_lbl.set_hexpand(true);
    t_lbl.add_css_class("settings-hdr");
    theme_row.append(&t_lbl);
    for (t_id, t_name) in [
        ("mocha", "Mocha"),
        ("latte", "Latte"),
        ("classic", "Classic"),
        ("matrix", "Matrix"),
    ] {
        let btn = gtk::Button::with_label(t_name);
        btn.add_css_class("seg-btn");
        if cfg.theme == t_id {
            btn.add_css_class("selected");
        }
        let ctx_ref = Rc::clone(ctx);
        let val = t_id.to_string();
        btn.connect_clicked(move |_| {
            {
                let mut b = ctx_ref.borrow_mut();
                b.cfg.theme = val.clone();
                let _ = b.cfg.save(&b.paths);
            }
            schedule_rerender(&ctx_ref);
        });
        theme_row.append(&btn);
    }
    drawer.append(&theme_row);

    // Language row
    let lang_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let l_lbl = gtk::Label::new(Some(tr(lang, "lang_label")));
    l_lbl.set_xalign(0.0);
    l_lbl.set_hexpand(true);
    l_lbl.add_css_class("settings-hdr");
    lang_row.append(&l_lbl);
    for (l_id, l_name) in [("zh-CN", "简中"), ("zh-TW", "繁中"), ("en", "EN")] {
        let btn = gtk::Button::with_label(l_name);
        btn.add_css_class("seg-btn");
        if lang == l_id {
            btn.add_css_class("selected");
        }
        let ctx_ref = Rc::clone(ctx);
        let val = l_id.to_string();
        btn.connect_clicked(move |_| {
            {
                let mut b = ctx_ref.borrow_mut();
                b.cfg.language = val.clone();
                let _ = b.cfg.save(&b.paths);
                notify_running_bar(&b.paths);
            }
            schedule_rerender(&ctx_ref);
        });
        lang_row.append(&btn);
    }
    drawer.append(&lang_row);

    // Bar mode row
    let mode_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let m_lbl = gtk::Label::new(Some(tr(lang, "bar_mode_label")));
    m_lbl.set_xalign(0.0);
    m_lbl.set_hexpand(true);
    m_lbl.add_css_class("settings-hdr");
    mode_row.append(&m_lbl);
    for (m_id, m_key) in [("top", "bar_mode_top"), ("single", "bar_mode_single")] {
        let btn = gtk::Button::with_label(tr(lang, m_key));
        btn.add_css_class("seg-btn");
        if cfg.bar_display_mode == m_id {
            btn.add_css_class("selected");
        }
        let ctx_ref = Rc::clone(ctx);
        let val = m_id.to_string();
        btn.connect_clicked(move |_| {
            {
                let mut b = ctx_ref.borrow_mut();
                b.cfg.bar_display_mode = val.clone();
                let _ = b.cfg.save(&b.paths);
                notify_running_bar(&b.paths);
            }
            schedule_rerender(&ctx_ref);
        });
        mode_row.append(&btn);
    }
    drawer.append(&mode_row);

    // Visible provider toggles (only show providers that are installed or carry quota data)
    let prov_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let p_lbl = gtk::Label::new(Some(tr(lang, "providers_label")));
    p_lbl.set_xalign(0.0);
    p_lbl.set_hexpand(true);
    p_lbl.add_css_class("settings-hdr");
    prov_row.append(&p_lbl);
    for card in state.cards.iter().filter(|c| c.installed || c.available) {
        let p = card.provider;
        let btn = gtk::Button::with_label(p.short_name());
        btn.add_css_class("seg-btn");
        if !cfg.is_hidden(p) {
            btn.add_css_class("selected");
        }
        let ctx_ref = Rc::clone(ctx);
        btn.connect_clicked(move |_| {
            {
                let mut b = ctx_ref.borrow_mut();
                b.cfg.toggle_hidden(p);
                let _ = b.cfg.save(&b.paths);
                notify_running_bar(&b.paths);
            }
            schedule_rerender(&ctx_ref);
        });
        prov_row.append(&btn);
    }
    drawer.append(&prov_row);

    // Notification thresholds
    let notif_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let notif_label = if cfg.notifications_enabled {
        format!("🔔 {}", tr(lang, "notify_label"))
    } else {
        format!("🔕 {}", tr(lang, "notify_label"))
    };
    let n_btn = gtk::Button::with_label(&notif_label);
    n_btn.set_hexpand(true);
    n_btn.add_css_class("seg-btn");
    if cfg.notifications_enabled {
        n_btn.add_css_class("selected");
    }
    {
        let ctx_ref = Rc::clone(ctx);
        n_btn.connect_clicked(move |_| {
            {
                let mut b = ctx_ref.borrow_mut();
                b.cfg.notifications_enabled = !b.cfg.notifications_enabled;
                let _ = b.cfg.save(&b.paths);
            }
            schedule_rerender(&ctx_ref);
        });
    }
    notif_row.append(&n_btn);

    let active_thr = cfg.notify_thresholds.last().copied().unwrap_or(90.0).round() as i32;
    for thr_used in [50, 70, 80, 90, 95] {
        let rem_thr = 100 - thr_used;
        let b_thr = gtk::Button::with_label(&format!("≤{}%", rem_thr));
        b_thr.add_css_class("seg-btn");
        if cfg.notifications_enabled && active_thr == thr_used {
            b_thr.add_css_class("selected");
        }
        let ctx_ref = Rc::clone(ctx);
        b_thr.connect_clicked(move |_| {
            {
                let mut b = ctx_ref.borrow_mut();
                b.cfg.notifications_enabled = true;
                b.cfg.notify_thresholds = vec![thr_used as f64];
                let _ = b.cfg.save(&b.paths);
            }
            schedule_rerender(&ctx_ref);
        });
        notif_row.append(&b_thr);
    }
    drawer.append(&notif_row);

    // Claude / AGY statusLine hook toggle
    let hook_btn = gtk::Button::with_label(if state.claude_hook_installed {
        tr(lang, "uninstall_hook_btn")
    } else {
        tr(lang, "install_hook_btn")
    });
    hook_btn.add_css_class("icon-btn");
    {
        let installed = state.claude_hook_installed;
        let ctx_ref = Rc::clone(ctx);
        hook_btn.connect_clicked(move |_| {
            let paths = ctx_ref.borrow().paths.clone();
            if installed {
                let _ = unsetup_hooks(&paths);
            } else {
                let _ = setup_hooks(&paths, &current_binary_path());
            }
            schedule_rerender(&ctx_ref);
        });
    }
    drawer.append(&hook_btn);

    drawer
}

fn build_footer(
    state: &DashboardState,
    cfg: &AppConfig,
    ctx: &Rc<RefCell<PopupCtx>>,
) -> gtk::Box {
    let lang = &state.language;
    let fbox = gtk::Box::new(gtk::Orientation::Vertical, 3);
    fbox.add_css_class("footer-box");

    let win = state.windows.for_key(&cfg.usage_window);
    let win_tab = window_tab_label(lang, &cfg.usage_window);
    let total_suffix = tr(lang, "total_processed_suffix");

    let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let total_lbl = gtk::Label::new(Some(&format!(
        "{} {}: {} tokens",
        win_tab,
        total_suffix,
        format_tokens_m(win.totals.total_tokens)
    )));
    total_lbl.set_xalign(0.0);
    total_lbl.set_hexpand(true);
    total_lbl.add_css_class("footer-today");
    top.append(&total_lbl);

    let cost_lbl = gtk::Label::new(Some(&format_usd(win.cost_usd)));
    cost_lbl.add_css_class("footer-cost");
    top.append(&cost_lbl);
    fbox.append(&top);

    let bot = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let breakdown = if win.by_provider.is_empty() {
        state.status_hint.clone()
    } else {
        win.by_provider
            .iter()
            .map(|(p, t, _)| format!("{} {}", p.short_name(), format_tokens_m(*t)))
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let sub_lbl = gtk::Label::new(Some(&breakdown));
    sub_lbl.set_xalign(0.0);
    sub_lbl.set_hexpand(true);
    sub_lbl.set_ellipsize(pango::EllipsizeMode::End);
    sub_lbl.add_css_class("footer-sub");
    bot.append(&sub_lbl);

    let close_btn = gtk::Button::with_label(tr(lang, "close_btn"));
    close_btn.add_css_class("seg-btn");
    {
        let win_w = ctx.borrow().window.clone();
        close_btn.connect_clicked(move |_| win_w.close());
    }
    bot.append(&close_btn);
    fbox.append(&bot);

    fbox
}

fn trigger_async_refresh(ctx: &Rc<RefCell<PopupCtx>>) {
    let (paths, cfg) = {
        let mut b = ctx.borrow_mut();
        if b.refreshing {
            return;
        }
        b.refreshing = true;
        (b.paths.clone(), b.cfg.clone())
    };
    schedule_rerender(ctx);

    let (tx, rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        probe_blocking_all_accounts(&paths, &cfg);
        refresh_blocking(&paths);
        notify_running_bar(&paths);
        let _ = tx.send(());
    });

    let ctx_ref = Rc::clone(ctx);
    glib::timeout_add_local(std::time::Duration::from_millis(80), move || {
        match rx.try_recv() {
            Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                ctx_ref.borrow_mut().refreshing = false;
                schedule_rerender(&ctx_ref);
                glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
        }
    });
}
