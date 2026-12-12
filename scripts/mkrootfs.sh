#!/bin/sh
# Build ferrite's disk root filesystem: a real Arch userland from pacstrap
# (user/rootfs/packages: base-devel, Rust, Python, git, Sway, ...) plus
# ferrite's own files from user/: /init, the `desktop` launcher, and its Sway
# and foot configs (input runs natively via udev + libinput).
#   mkrootfs.sh DIR          install into DIR, a mounted ext4 partition
#   mkrootfs.sh -i IMG [SZ]  make an ext4 image of SZ (default 8G) for QEMU,
#                            with the features ferrite writes
#   mkrootfs.sh -f DIR|IMG   only reinstall ferrite's own files (no pacstrap)
# Needs arch-install-scripts and sudo; packages come through the host's pacman
# cache and mirrors. Run it again on the same DIR to update.
set -e
cd "$(dirname "$0")/.."
[ "$(id -u)" = 0 ] && { echo "mkrootfs: run as a normal user (it uses sudo)" >&2; exit 1; }
PKGS=$(sed 's/#.*//' user/rootfs/packages)
T=$(mktemp -d)
# never delete anything here: if the unmount fails, the image is still mounted under $T
trap 'if mountpoint -q "$T/mnt"; then sudo umount "$T/mnt" || exit 1; fi; rmdir "$T/mnt" 2>/dev/null; rmdir "$T"' EXIT
FILES_ONLY=; [ "$1" = -f ] && { FILES_ONLY=1; shift; [ -f "$1" ] && set -- -m "$1"; }
if [ "$1" = -m ]; then
  mkdir "$T/mnt"; sudo mount -o loop "$2" "$T/mnt"; D=$T/mnt
elif [ "$1" = -i ]; then
  IMG=$2; rm -f "$IMG"; truncate -s "${3:-8G}" "$IMG"
  mkfs.ext4 -q -F -L ferrite -b 4096 -m 0 -O ^has_journal,^metadata_csum "$IMG"
  mkdir "$T/mnt"; sudo mount -o loop "$IMG" "$T/mnt"; D=$T/mnt
else
  D=$(realpath "$1"); mountpoint -q "$D" || { echo "usage: mkrootfs.sh DIR | -i IMG [SIZE] (DIR must be a mount point)" >&2; exit 1; }
fi
# -c: use the host's package cache; -K: a fresh pacman keyring in the target
if [ -z "$FILES_ONLY" ]; then
  sudo pacstrap -c -K "$D" $PKGS
  sudo gpgconf --homedir "$D/etc/pacman.d/gnupg" --kill all  # pacman-key's agent holds the mount
fi
sudo install -m 755 user/rootfs/init "$D/init"
sudo install -m 644 user/rootfs/motd "$D/etc/motd"
sudo install -m 755 user/rootfs/desktop user/rootfs/ferrite-status "$D/usr/local/bin/"
cc -O2 -Wall -Wextra user/rootfs/powerctl.c -o "$T/poweroff"
sudo install -D -m 755 "$T/poweroff" "$D/usr/local/sbin/poweroff"
rm -f "$T/poweroff"
for cmd in reboot halt shutdown; do
  sudo ln -sf poweroff "$D/usr/local/sbin/$cmd"
done
# Ensure `sudo poweroff/reboot/shutdown` resolves /usr/local/sbin ahead of /usr/bin (systemctl)
sudo install -d -m 750 "$D/etc/sudoers.d"
printf 'Defaults secure_path="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"\n' \
  | sudo tee "$D/etc/sudoers.d/ferrite-path" >/dev/null
sudo chmod 440 "$D/etc/sudoers.d/ferrite-path"
sudo rm -f "$D/usr/local/bin/inputbridge"
sudo install -D -m 644 user/rootfs/zshrc "$D/root/.zshrc"
# system-wide, so every user gets the current version (per-user copies would go stale)
sudo install -D -m 644 user/rootfs/sway.config "$D/etc/sway/config"
sudo install -D -m 644 user/rootfs/foot.ini "$D/etc/xdg/foot/foot.ini"
sudo install -D -m 644 user/rootfs/fuzzel.ini "$D/etc/xdg/fuzzel/fuzzel.ini"
sudo install -D -m 644 user/rootfs/labwc/rc.xml "$D/etc/xdg/labwc/rc.xml"
sudo install -D -m 644 user/rootfs/labwc/menu.xml "$D/etc/xdg/labwc/menu.xml"
sudo install -D -m 755 user/rootfs/labwc/autostart "$D/etc/xdg/labwc/autostart"
sudo install -D -m 755 user/rootfs/labwc/ferrite-bar "$D/etc/xdg/labwc/ferrite-bar"
sudo install -D -m 644 user/rootfs/theme/index.theme "$D/usr/share/themes/Ferrite-Dark/index.theme"
sudo install -D -m 644 user/rootfs/theme/gtk-3.0/gtk.css "$D/usr/share/themes/Ferrite-Dark/gtk-3.0/gtk.css"
sudo install -D -m 644 user/rootfs/labwc/themerc "$D/usr/share/themes/Ferrite-Dark/openbox-3/themerc"
sudo install -D -m 644 user/rootfs/icons/Ferrite-Icons/index.theme "$D/usr/share/icons/Ferrite-Icons/index.theme"
sudo install -d -m 755 "$D/usr/share/icons/Ferrite-Icons/symbolic/actions" "$D/usr/share/icons/Ferrite-Icons/scalable/apps"
sudo install -m 644 user/rootfs/icons/Ferrite-Icons/symbolic/actions/*.svg "$D/usr/share/icons/Ferrite-Icons/symbolic/actions/"
sudo install -m 644 user/rootfs/icons/Ferrite-Icons/scalable/apps/*.svg "$D/usr/share/icons/Ferrite-Icons/scalable/apps/"
[ -r user/rootfs/wallpaper.png ] && sudo install -D -m 644 user/rootfs/wallpaper.png "$D/usr/share/ferrite/wallpaper.png"
sudo install -D -m 644 user/rootfs/theme/gtk-3.0/settings.ini "$D/etc/gtk-3.0/settings.ini"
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
  gcc -O2 -Wall -Wextra -I"$BAR_TMP" user/rootfs/labwc/ferrite-bar.c \
    "$BAR_TMP/viewporter-protocol.c" "$BAR_TMP/fractional-scale-v1-protocol.c" \
    "$BAR_TMP/wlr-layer-shell-unstable-v1-protocol.c" \
    "$BAR_TMP/wlr-foreign-toplevel-management-unstable-v1-protocol.c" \
    "$BAR_TMP/xdg-shell-protocol.c" \
    $(pkg-config --cflags --libs wayland-client pangocairo cairo) -lm -o "$BAR_TMP/ferrite-bar-bin"
  sudo install -D -m 755 "$BAR_TMP/ferrite-bar-bin" "$D/usr/local/bin/ferrite-bar-bin"
  rm -rf "$BAR_TMP"
fi
if [ -r user/rootfs/labwc/ferrite-exact-scale.c ] && command -v gcc >/dev/null 2>&1; then
  SCALE_SO=$(mktemp --suffix=.so)
  gcc -O2 -Wall -Wextra -shared -fPIC user/rootfs/labwc/ferrite-exact-scale.c -ldl -lm -o "$SCALE_SO"
  sudo install -D -m 755 "$SCALE_SO" "$D/usr/local/lib/libferrite-exact-scale.so"
  rm -f "$SCALE_SO"
fi
if [ -r user/yapyap/Cargo.toml ] && command -v cargo >/dev/null 2>&1; then
  (cd user/yapyap && cargo build --release)
  sudo install -D -m 755 user/yapyap/target/x86_64-unknown-linux-gnu/release/ferrite-yapyap "$D/usr/local/bin/ferrite-yapyap"
  sudo ln -sf ferrite-yapyap "$D/usr/local/bin/yapyap"
fi
if [ -r user/settings/Cargo.toml ] && command -v cargo >/dev/null 2>&1; then
  (cd user/settings && cargo build --release)
  sudo install -D -m 755 user/settings/target/x86_64-unknown-linux-gnu/release/ferrite-settings "$D/usr/local/bin/ferrite-settings"
fi
sudo install -D -m 755 user/rootfs/bin/ferrite-shot "$D/usr/local/bin/ferrite-shot"
if [ -r user/rootfs/bin/ferrite-bwrap.c ] && command -v gcc >/dev/null 2>&1; then
  BWRAP_BIN=$(mktemp)
  gcc -O2 -Wall -Wextra user/rootfs/bin/ferrite-bwrap.c -o "$BWRAP_BIN"
  sudo install -D -m 755 "$BWRAP_BIN" "$D/usr/local/bin/bwrap"
  rm -f "$BWRAP_BIN"
fi
sudo install -D -m 644 user/rootfs/applications/ferrite-settings.desktop "$D/usr/share/applications/ferrite-settings.desktop"
sudo install -D -m 644 user/rootfs/applications/ferrite-shot.desktop "$D/usr/share/applications/ferrite-shot.desktop"
sudo install -D -m 644 user/rootfs/fonts-local.conf "$D/etc/fonts/local.conf"
sudo rm -f "$D/root/.config/sway/config" "$D/root/.config/foot/foot.ini" # where older versions put them
echo ferrite | sudo tee "$D/etc/hostname" >/dev/null
# Ferrite's name and logo, kept across `pacman -Syu` (the filesystem package owns os-release)
sudo install -m 644 user/rootfs/branding/os-release "$D/usr/lib/os-release"
sudo install -D -m 644 user/rootfs/branding/logo.txt "$D/usr/share/ferrite/logo.txt"
sudo install -D -m 644 user/rootfs/branding/fastfetch.jsonc "$D/etc/xdg/fastfetch/config.jsonc"
printf 'Ferrite \\r (\\l)\n\n' | sudo tee "$D/etc/issue" >/dev/null
grep -q '^NoUpgrade.*os-release' "$D/etc/pacman.conf" || sudo sed -i 's|^#NoUpgrade.*|NoUpgrade   = usr/lib/os-release etc/issue|' "$D/etc/pacman.conf"
# no systemd-resolved on ferrite: names come from /etc/hosts, then DNS
sudo sed -i 's/^hosts:.*/hosts: files myhostname dns/' "$D/etc/nsswitch.conf"
sudo sed -i 's|^root:\([^:]*:[^:]*:[^:]*:[^:]*:[^:]*\):.*|root:\1:/usr/bin/zsh|' "$D/etc/passwd"
[ -n "$FILES_ONLY" ] || { sudo sed -i 's/^#\(en_US.UTF-8 UTF-8\)/\1/' "$D/etc/locale.gen" && sudo arch-chroot "$D" locale-gen >/dev/null; }
echo 'LANG=en_US.UTF-8' | sudo tee "$D/etc/locale.conf" >/dev/null
sync
echo "mkrootfs: $(sudo du -sh --exclude=proc --exclude=sys "$D" 2>/dev/null | cut -f1) in $D"
