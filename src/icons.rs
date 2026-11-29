use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use crate::config::{DataPaths, atomic_write};
use crate::models::ProviderId;

pub const ICON_FONT_FAMILY: &str = "WaybarUsageIcons";
pub const ICON_FONT_FILENAME: &str = "WaybarUsageIcons.ttf";
pub const ICON_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/WaybarUsageIcons.ttf");

const CLAUDE_SVG: &str = include_str!("../assets/icons/claude.svg");
const CODEX_SVG: &str = include_str!("../assets/icons/codex.svg");
const AGY_SVG: &str = include_str!("../assets/icons/agy.svg");
const GROK_SVG: &str = include_str!("../assets/icons/grok.svg");
const MUSE_SVG: &str = include_str!("../assets/icons/muse.svg");

/// Private Use Area glyph in `WaybarUsageIcons.ttf` containing each AI tool's official vector logo.
pub fn brand_font_glyph(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::Claude => "\u{E900}",
        ProviderId::Codex => "\u{E901}",
        ProviderId::Agy => "\u{E902}",
        ProviderId::Grok => "\u{E903}",
        ProviderId::Muse => "\u{E904}",
    }
}

/// Raw official monochrome SVG source (uses `currentColor`).
pub fn brand_svg_raw(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::Claude => CLAUDE_SVG,
        ProviderId::Codex => CODEX_SVG,
        ProviderId::Agy => AGY_SVG,
        ProviderId::Grok => GROK_SVG,
        ProviderId::Muse => MUSE_SVG,
    }
}

/// Official SVG tinted to a specific hex color (for GTK3 PixbufLoader rendering).
pub fn brand_svg_colored(provider: ProviderId, color_hex: &str) -> String {
    brand_svg_raw(provider).replace("currentColor", color_hex)
}

/// Pango markup span for the provider icon, using `WaybarUsageIcons` when installed
/// or falling back gracefully to Nerd Font icons.
pub fn pango_provider_icon(provider: ProviderId, use_brand_font: bool) -> String {
    let color = provider.brand_hex();
    if use_brand_font {
        format!(
            "<span font_family=\"{}\" size=\"115%\" foreground=\"{}\">{}</span>",
            ICON_FONT_FAMILY,
            color,
            brand_font_glyph(provider)
        )
    } else {
        format!(
            "<span foreground=\"{}\">{}</span>",
            color,
            provider.nerd_icon()
        )
    }
}

pub fn user_font_path(paths: &DataPaths) -> PathBuf {
    let data_home = env::var_os("XDG_DATA_HOME")
        .filter(|_| env::var_os("WAYBAR_USAGE_HOME").is_none())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.home_dir.join(".local/share"));
    data_home.join("fonts").join(ICON_FONT_FILENAME)
}

pub fn is_icon_font_installed(paths: &DataPaths) -> bool {
    if user_font_path(paths).is_file() {
        return true;
    }
    for sys_dir in [
        "/usr/local/share/fonts",
        "/usr/share/fonts",
        "/usr/share/fonts/TTF",
    ] {
        if PathBuf::from(sys_dir).join(ICON_FONT_FILENAME).is_file() {
            return true;
        }
    }
    false
}

/// Installs or updates `WaybarUsageIcons.ttf` into `~/.local/share/fonts/` and refreshes fontconfig cache.
/// Returns `Ok(true)` if the font file was written/updated, or `Ok(false)` if already up-to-date.
pub fn ensure_icon_font_installed(paths: &DataPaths) -> Result<bool, String> {
    let target = user_font_path(paths);
    if let Ok(existing) = fs::read(&target)
        && existing == ICON_FONT_BYTES
    {
        return Ok(false);
    }

    atomic_write(&target, ICON_FONT_BYTES).map_err(|e| {
        format!(
            "Failed to install {} to {}: {}",
            ICON_FONT_FILENAME,
            target.display(),
            e
        )
    })?;

    if let Some(dir) = target.parent() {
        let _ = Command::new("fc-cache")
            .arg("-f")
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    Ok(true)
}
