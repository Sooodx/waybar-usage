#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/bin}"
export PKG_CONFIG_PATH="$HOME/.local/lib/pkgconfig:${PKG_CONFIG_PATH:-}"

echo "==> Building waybar-usage (release)..."
cargo build --release --manifest-path "$ROOT_DIR/Cargo.toml"

mkdir -p "$INSTALL_DIR"
install -m 755 "$ROOT_DIR/target/release/waybar-usage" "$INSTALL_DIR/waybar-usage"
echo "==> Installed binary to $INSTALL_DIR/waybar-usage"

if [[ "${1:-}" == "--setup-hooks" ]]; then
    "$INSTALL_DIR/waybar-usage" setup
fi

cat <<EOF

Done! Next steps:
  1. Optional: sync Claude Code & Antigravity live quota hooks:
       $INSTALL_DIR/waybar-usage setup
  2. Add "custom/usage" from waybar/config.jsonc and styles from waybar/style.css
     into ~/.config/waybar/config.jsonc and ~/.config/waybar/style.css.
  3. Test popup or bar preview anytime:
       $INSTALL_DIR/waybar-usage --mock popup
       $INSTALL_DIR/waybar-usage status
EOF
