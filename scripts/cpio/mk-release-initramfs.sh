#!/bin/bash
#
# (c) 2026, Roberto A. Foglietta <roberto.foglietta@gmail.com>, GPLv3 license
#
# Build a small initramfs suitable for booting w/ Ferrite
# Configuration imported from github.com/robang74/uchaosys
# Usage: bash scripts/cpio/mkcpio.sh OUTPUT.cpio

set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "Usage: bash $0 OUTPUT.cpio" >&2
  exit 2
fi

output=$(realpath -m "$1")
mkdir -p "$(dirname "$output")"
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

bbx="$root/bin/busybox"
# install -m 0755 -s "$bbx" "$root/$bbx"
# replace and check the new busybox file
rm -f "$bbx"; mkdir -p $(dirname "$bbx")
url="github.com/robang74/busybox-zig/releases/download"
ver="1_38_0/busybox-x86_64-linux-musl-1.38.0.tar.gz"
wget "https://${url}/${ver}" -O-| tar -xzvf - -C "$root/bin"

if [[ ! -x "$bbx" ]]; then
  echo "busybox not found at $bbx" >&2
  exit 1
fi

# Arch mismatch can kick in here (ferrite is x86)
for applet in init sh mount; do
  if ! "$bbx" --list | grep -Fxq "$applet"; then
    echo "busybox must include the '$applet' applet" >&2
    exit 1
  fi
done

cadir="$root/etc/ssl/certs"
canme="$cadir/ca-certificates.crt"
url="https://curl.se/ca/cacert.pem"
mkdir -p "$cadir"
wget -O "$canme" "$url"
chmod 644 "$canme"
ln -sf certs/ca-certificates.crt "$cadir/../cert.pem"

# once installed and checked, properly refer to it
bbx="/bin/busybox"

# Directories the system expect to have
mkdir -p "$root"/{bin,dev,etc,proc,root,sys,tmp,usr/bin}
mkdir -p "$root"/{sbin,var/log,etc/init.d,usr/sbin,home}
touch    "$root"/etc/{init.d/rcS,inittab,fstab}
chmod +x "$root"/etc/init.d/rcS

cat > "$root"/etc/group <<'EOF'
root:x:0:
guest:x:1000:
nobody:x:65534:
EOF
cat > "$root"/etc/passwd <<'EOF'
root:x:0:0:root:/root:/bin/ash
guest:x:1000:1000:guest:/home/guest:/bin/ash
nobody:x:65534:65534:nobody:/proc/self:/dev/null
EOF
# RAF: this implies to have a full/not-proxyed network access
# echo "nameserver 8.8.8.8 1.1.1.1" > "$root"/etc/resolv.conf
cat > "$root"/etc/profile <<'EOF'
PS1='\u@\h:\w\$ '
alias ll='ls -al'
alias quit='halt -f'
alias qq='halt -f'
EOF
echo UTC >"$root"/etc/localtime
echo "while true; do /bin/ash -i; sleep 1; done" >"$root"/etc/init.d/rcS

echo "
       ___  ___  __   __  . ___  ___
      |__  |__  |__) |__) |  |  |__
_____ |    |___ |  \ |  \ |  |  |___ _____
" >"$root"/etc/issue

# These are regular executable files, not symlinks or shebang scripts.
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
