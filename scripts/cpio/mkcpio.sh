#!/bin/bash
#
# (c) 2026, Roberto A. Foglietta <roberto.foglietta@gmail.com>, MIT license
#
# Build a small initramfs suitable for booting w/ Ferrite
# Usage: bash scripts/cpio/mkcpio.sh OUTPUT.cpio

set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "Usage: bash $0 OUTPUT.cpio" >&2
  exit 2
fi

bbx=${bbx:-/bin/busybox}
if [[ ! -x "$bbx" ]]; then
  echo "bbx not found at $bbx (install busybox-static or set busybox)" >&2
  exit 1
fi

for applet in init sh mount; do
  if ! "$bbx" --list | grep -Fxq "$applet"; then
    echo "busybox must include the '$applet' applet" >&2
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
touch    "$root"/etc/{init.d/rcS,inittab,fstab}
chmod +x "$root"/etc/init.d/rcS

echo "
PS1='\u@\h:\w\$ '
alias ll='ls -al'
alias quit='halt -f'
alias qq='halt -f'
" > "$root"/etc/profile
echo UTC >/etc/localtime

echo "
       ___  ___  __   __  . ___  ___
      |__  |__  |__) |__) |  |  |__
_____ |    |___ |  \ |  \ |  |  |___ _____
" >"$root"/etc/issue

# These are regular executable files, not symlinks or shebang scripts.
install -m 0755 -s "$bbx" "$root/$bbx"
install -m 0755 scripts/cpio/init "$root/init"
ln -sf $bbx "$root/linuxrc"
ln -sf $bbx "$root/bin/ash"
ln -sf  ash "$root/bin/bash"
ln -sf $bbx "$root/bin/sh"
chmod  1777 "$root/tmp"

cat > "$root/etc/inittab" <<'INITTAB'
::sysinit:/bin/busybox mount -t proc proc /proc
::sysinit:/bin/busybox mount -t sysfs sysfs /sys
::sysinit:/bin/busybox mount -t tmpfs tmpfs /tmp
::shutdown:/bin/umount -a -r
::ctrlaltdel:/sbin/reboot -f
ttyS0::respawn:/bin/ash -i
INITTAB

(
  cd "$root"
  find . -print0 | LC_ALL=C sort -z | cpio --null -o -H newc --owner=0:0 --quiet
) > "$output"

echo "Created $output"
