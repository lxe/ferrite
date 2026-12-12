#!/bin/sh
# Install Ferrite OS desktop apps, GTK3/labwc Ferrite-Dark theme, XDG .desktop
# entries, and configs into user-local directories (~/.local and ~/.config).
#
# Usage:
#   scripts/install-user-desktop.sh [TARGET_HOME]
# Defaults to $HOME when run directly inside Ferrite OS or on the host.
set -eu

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET_HOME="${1:-$HOME}"

BIN_DIR="$TARGET_HOME/.local/bin"
APP_DIR="$TARGET_HOME/.local/share/applications"
THEME_DIR="$TARGET_HOME/.local/share/themes/Ferrite-Dark"
ICON_DIR="$TARGET_HOME/.local/share/icons/Ferrite-Icons"
GTK3_CFG="$TARGET_HOME/.config/gtk-3.0"
LABWC_CFG="$TARGET_HOME/.config/labwc"
FUZZEL_CFG="$TARGET_HOME/.config/fuzzel"
FOOT_CFG="$TARGET_HOME/.config/foot"

mkdir -p "$BIN_DIR" "$APP_DIR" "$THEME_DIR/gtk-3.0" "$THEME_DIR/openbox-3" \
         "$ICON_DIR/symbolic/actions" "$ICON_DIR/scalable/apps" \
         "$TARGET_HOME/.local/share/ferrite" \
         "$GTK3_CFG" "$LABWC_CFG" "$FUZZEL_CFG" "$FOOT_CFG"

# 1. Build & install native Rust apps into ~/.local/bin
if [ -r "$REPO_ROOT/user/settings/Cargo.toml" ] && command -v cargo >/dev/null 2>&1; then
  (cd "$REPO_ROOT/user/settings" && cargo build --release)
  install -m 755 "$REPO_ROOT/user/settings/target/x86_64-unknown-linux-gnu/release/ferrite-settings" \
    "$BIN_DIR/ferrite-settings"
fi

if [ -r "$REPO_ROOT/user/yapyap/Cargo.toml" ] && command -v cargo >/dev/null 2>&1; then
  (cd "$REPO_ROOT/user/yapyap" && cargo build --release)
  install -m 755 "$REPO_ROOT/user/yapyap/target/x86_64-unknown-linux-gnu/release/ferrite-yapyap" \
    "$BIN_DIR/ferrite-yapyap"
  ln -sf ferrite-yapyap "$BIN_DIR/yapyap"
fi

# 2. Screenshot helper script & bwrap passthrough shim (for gdk-pixbuf/glycin on Ferrite OS)
install -m 755 "$REPO_ROOT/user/rootfs/bin/ferrite-shot" "$BIN_DIR/ferrite-shot"
if [ -r "$REPO_ROOT/user/rootfs/bin/ferrite-bwrap.c" ] && command -v gcc >/dev/null 2>&1; then
  gcc -O2 -Wall -Wextra "$REPO_ROOT/user/rootfs/bin/ferrite-bwrap.c" -o "$BIN_DIR/bwrap"
  chmod 755 "$BIN_DIR/bwrap"
fi

# 3. Native fractional-scale Wayland shortcut bar (if wayland-scanner + pangocairo available)
if command -v wayland-scanner >/dev/null 2>&1 && pkg-config --exists wayland-client pangocairo cairo 2>/dev/null; then
  BAR_TMP=$(mktemp -d)
  wayland-scanner client-header /usr/share/wayland-protocols/stable/viewporter/viewporter.xml "$BAR_TMP/viewporter-client-protocol.h"
  wayland-scanner private-code  /usr/share/wayland-protocols/stable/viewporter/viewporter.xml "$BAR_TMP/viewporter-protocol.c"
  wayland-scanner client-header /usr/share/wayland-protocols/staging/fractional-scale/fractional-scale-v1.xml "$BAR_TMP/fractional-scale-v1-client-protocol.h"
  wayland-scanner private-code  /usr/share/wayland-protocols/staging/fractional-scale/fractional-scale-v1.xml "$BAR_TMP/fractional-scale-v1-protocol.c"
  wayland-scanner client-header /usr/share/wlr-protocols/unstable/wlr-layer-shell-unstable-v1.xml "$BAR_TMP/wlr-layer-shell-unstable-v1-client-protocol.h"
  wayland-scanner private-code  /usr/share/wlr-protocols/unstable/wlr-layer-shell-unstable-v1.xml "$BAR_TMP/wlr-layer-shell-unstable-v1-protocol.c"
  wayland-scanner client-header /usr/share/wlr-protocols/unstable/wlr-foreign-toplevel-management-unstable-v1.xml "$BAR_TMP/wlr-foreign-toplevel-management-unstable-v1-client-protocol.h"
  wayland-scanner private-code  /usr/share/wlr-protocols/unstable/wlr-foreign-toplevel-management-unstable-v1.xml "$BAR_TMP/wlr-foreign-toplevel-management-unstable-v1-protocol.c"
  wayland-scanner client-header /usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml "$BAR_TMP/xdg-shell-client-protocol.h"
  wayland-scanner private-code  /usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml "$BAR_TMP/xdg-shell-protocol.c"
  gcc -O2 -Wall -Wextra -I"$BAR_TMP" "$REPO_ROOT/user/rootfs/labwc/ferrite-bar.c" \
    "$BAR_TMP/viewporter-protocol.c" "$BAR_TMP/fractional-scale-v1-protocol.c" \
    "$BAR_TMP/wlr-layer-shell-unstable-v1-protocol.c" \
    "$BAR_TMP/wlr-foreign-toplevel-management-unstable-v1-protocol.c" \
    "$BAR_TMP/xdg-shell-protocol.c" \
    $(pkg-config --cflags --libs wayland-client pangocairo cairo) -lm -o "$BAR_TMP/ferrite-bar-bin"
  install -m 755 "$BAR_TMP/ferrite-bar-bin" "$BIN_DIR/ferrite-bar-bin"
  rm -rf "$BAR_TMP"
fi

# 4. Ferrite-Dark GTK3 + labwc theme & cohesive Ferrite-Icons SVG icon theme
install -m 644 "$REPO_ROOT/user/rootfs/theme/index.theme" "$THEME_DIR/index.theme"
install -m 644 "$REPO_ROOT/user/rootfs/theme/gtk-3.0/gtk.css" "$THEME_DIR/gtk-3.0/gtk.css"
install -m 644 "$REPO_ROOT/user/rootfs/labwc/themerc" "$THEME_DIR/openbox-3/themerc"
install -m 644 "$REPO_ROOT/user/rootfs/icons/Ferrite-Icons/index.theme" "$ICON_DIR/index.theme"
install -m 644 "$REPO_ROOT/user/rootfs/icons/Ferrite-Icons/symbolic/actions/"*.svg "$ICON_DIR/symbolic/actions/"
install -m 644 "$REPO_ROOT/user/rootfs/icons/Ferrite-Icons/scalable/apps/"*.svg "$ICON_DIR/scalable/apps/"
[ -r "$REPO_ROOT/user/rootfs/wallpaper.png" ] && install -m 644 "$REPO_ROOT/user/rootfs/wallpaper.png" "$TARGET_HOME/.local/share/ferrite/wallpaper.png"
install -m 644 "$REPO_ROOT/user/rootfs/theme/gtk-3.0/settings.ini" "$GTK3_CFG/settings.ini"

# 5. XDG desktop entries (~/.local/share/applications)
install -m 644 "$REPO_ROOT/user/rootfs/applications/"*.desktop "$APP_DIR/"

# 6. User-local labwc, fuzzel, and foot configs
install -m 644 "$REPO_ROOT/user/rootfs/labwc/rc.xml" "$LABWC_CFG/rc.xml"
install -m 644 "$REPO_ROOT/user/rootfs/labwc/menu.xml" "$LABWC_CFG/menu.xml"
install -m 755 "$REPO_ROOT/user/rootfs/labwc/autostart" "$LABWC_CFG/autostart"
install -m 755 "$REPO_ROOT/user/rootfs/labwc/ferrite-bar" "$LABWC_CFG/ferrite-bar"
install -m 644 "$REPO_ROOT/user/rootfs/fuzzel.ini" "$FUZZEL_CFG/fuzzel.ini"
install -m 644 "$REPO_ROOT/user/rootfs/foot.ini" "$FOOT_CFG/foot.ini"

# 7. Ensure default YapYap config exists (never overwrites existing user token/config)
if [ ! -f "$TARGET_HOME/.config/yapyap/config.toml" ] && [ -x "$BIN_DIR/ferrite-yapyap" ]; then
  HOME="$TARGET_HOME" XDG_CONFIG_HOME="$TARGET_HOME/.config" "$BIN_DIR/ferrite-yapyap" init-config >/dev/null 2>&1 || true
fi

# 8. Pre-install native whisperd runtime into ~/.local/share/ferrite/dictation/runtime/ if not already present
WHISPERD_TAG="${WHISPERD_TAG:-v0.1.4}"
WHISPERD_BACKEND="${WHISPERD_BACKEND:-$([ -e /dev/nvidia0 ] && echo cuda || echo cpu)}"
WHISPERD_DIR="$TARGET_HOME/.local/share/ferrite/dictation/runtime/linux-x64-$WHISPERD_BACKEND"
if [ ! -x "$WHISPERD_DIR/whisperd" ] && [ "${FERRITE_SKIP_WHISPERD:-0}" != "1" ] && command -v curl >/dev/null 2>&1; then
  mkdir -p "$WHISPERD_DIR"
  WHISPERD_URL="https://github.com/lxe/whisperd/releases/download/$WHISPERD_TAG/whisperd-linux-x64-$WHISPERD_BACKEND.tar.gz"
  if curl -fSL --connect-timeout 10 --max-time 120 "$WHISPERD_URL" | tar -xz -C "$WHISPERD_DIR" 2>/dev/null; then
    chmod 755 "$WHISPERD_DIR/whisperd" 2>/dev/null || true
    echo "install-user-desktop: installed whisperd ($WHISPERD_BACKEND $WHISPERD_TAG)"
  else
    echo "install-user-desktop: whisperd pre-download skipped (offline or unavailable; downloadable in Settings)"
  fi
fi

echo "install-user-desktop: installed into $TARGET_HOME/.local and $TARGET_HOME/.config"
