#!/usr/bin/env bash
# Build a small initramfs suitable for booting Ferrite.
# Usage: bash scripts/mk-release-initramfs.sh OUTPUT.cpio
set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "Usage: bash $0 OUTPUT.cpio" >&2
  exit 2
fi

BUSYBOX=${BUSYBOX:-/bin/busybox}
if [[ ! -x "$BUSYBOX" ]]; then
  echo "BusyBox not found at $BUSYBOX (install busybox-static or set BUSYBOX)" >&2
  exit 1
fi

for applet in init sh mount; do
  if ! "$BUSYBOX" --list | grep -Fxq "$applet"; then
    echo "BusyBox must include the '$applet' applet" >&2
    exit 1
  fi
done

output=$(realpath -m "$1")
mkdir -p "$(dirname "$output")"
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

# Directories the system expect to have
mkdir -p "$root"/{bin,dev,etc,proc,root,sys,tmp,usr/bin}
mkdir -p "$root"/{sbin,var/log,etc/init.d,usr/sbin,home}

# These are regular executable files, not symlinks or shebang scripts.
install -s -m 0755 "$BUSYBOX" "$root/bin/busybox"
install -m 0755 scripts/init "$root/init"
ln -sf /bin/busybox "$root/linuxrc"
ln -sf busybox "$root/bin/ash"
ln -sf busybox "$root/bin/sh"
chmod 1777 "$root/tmp"

cat > "$root/etc/inittab" <<'INITTAB'
::sysinit:/bin/busybox mount -t proc proc /proc
::sysinit:/bin/busybox mount -t sysfs sysfs /sys
::sysinit:/bin/busybox mount -t tmpfs tmpfs /tmp
::shutdown:/bin/umount -a -r
::ctrlaltdel:/sbin/reboot -f
ttyS0::respawn:/bin/sh -i
INITTAB

(
  cd "$root"
  find . -print0 | LC_ALL=C sort -z | cpio --null -o -H newc --owner=0:0 --quiet
) > "$output"

echo "Created $output"
