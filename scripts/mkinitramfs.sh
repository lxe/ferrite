#!/bin/sh
# Build an initramfs: busybox + test binaries. Usage: mkinitramfs.sh OUT.cpio [INIT]
set -e
OUT=$(realpath -m "$1"); INIT=${2:-}
ROOT=$(mktemp -d)
trap 'rm -rf "$ROOT"' EXIT
mkdir -p "$ROOT"/bin "$ROOT"/sbin "$ROOT"/usr/bin "$ROOT"/usr/sbin "$ROOT"/etc "$ROOT"/tests "$ROOT"/proc "$ROOT"/sys "$ROOT"/dev "$ROOT"/tmp "$ROOT"/root
BUSYBOX=$(command -v busybox)
cp "$BUSYBOX" "$ROOT"/bin/busybox
for a in $("$BUSYBOX" --list-full); do [ -e "$ROOT/$a" ] || ln -s /bin/busybox "$ROOT/$a"; done
cp build/tests/* "$ROOT"/tests/ 2>/dev/null || true
[ -d tests/shell ] && cp tests/shell/* "$ROOT"/tests/ 2>/dev/null || true
# glibc runtime for dynamically linked binaries (Arch: /usr/lib; Debian/Ubuntu: /lib64, /lib/x86_64-linux-gnu)
mkdir -p "$ROOT"/usr/lib
for l in ld-linux-x86-64.so.2 libc.so.6 libm.so.6; do
  found=""
  for dir in /usr/lib /lib/x86_64-linux-gnu /usr/lib/x86_64-linux-gnu /lib64; do
    if [ -e "$dir/$l" ]; then found="$dir/$l"; break; fi
  done
  [ -n "$found" ] || { echo "mkinitramfs: missing $l" >&2; exit 1; }
  cp -L "$found" "$ROOT"/usr/lib/
done
ln -s usr/lib "$ROOT"/lib64; ln -s usr/lib "$ROOT"/lib
# FULL=1: CPython 3 (trimmed stdlib + extension deps) and the tests/py tests
if [ -n "$FULL" ]; then
  PV=$(python3 -c 'import sys;print(f"python{sys.version_info[0]}.{sys.version_info[1]}")')
  cp -L /usr/bin/python3 "$ROOT"/usr/bin/python3
  rsync -a --exclude site-packages --exclude test --exclude idlelib --exclude tkinter --exclude ensurepip \
    --exclude turtledemo --exclude '__pycache__' --exclude 'config-*' /usr/lib/$PV "$ROOT"/usr/lib/
  for so in /usr/bin/python3 /usr/lib/$PV/lib-dynload/*.so; do ldd "$so" | awk '/=> \//{print $3}'; done | sort -u |
    while read -r l; do [ -e "$ROOT/usr/lib/$(basename "$l")" ] || cp -L "$l" "$ROOT"/usr/lib/; done
  for t in tests/py/*.py; do cp "$t" "$ROOT"/tests/py_$(basename "$t" .py); chmod +x "$ROOT"/tests/py_$(basename "$t" .py); done
fi
# BINS="zsh curl ...": host binaries with their shared-library closure
add_libs() { ldd "$1" 2>/dev/null | awk '/=> \//{print $3}' | while read -r l; do [ -e "$ROOT/usr/lib/$(basename "$l")" ] || cp -L "$l" "$ROOT"/usr/lib/; done; }
for b in $BINS; do
  # replace busybox's applet link (an absolute symlink: copying through it would write the host's busybox)
  p=$(command -v "$b"); rm -f "$ROOT/usr/bin/$b" "$ROOT/bin/$b"; cp -L "$p" "$ROOT"/usr/bin/; add_libs "$p"
  case $b in
    zsh) V=$(ls /usr/lib/zsh); mkdir -p "$ROOT"/usr/lib/zsh; cp -a /usr/lib/zsh/$V "$ROOT"/usr/lib/zsh/
         for so in /usr/lib/zsh/$V/zsh/*.so /usr/lib/zsh/$V/zsh/*/*.so; do add_libs "$so"; done
         mkdir -p "$ROOT"/usr/share/terminfo/l "$ROOT"/usr/share/terminfo/v "$ROOT"/usr/share/terminfo/x
         cp /usr/share/terminfo/l/linux "$ROOT"/usr/share/terminfo/l/; cp /usr/share/terminfo/v/vt100 "$ROOT"/usr/share/terminfo/v/
         cp /usr/share/terminfo/x/xterm-256color "$ROOT"/usr/share/terminfo/x/ ;;
    curl) # Linux guests need the virtio-net module (Arch builds it as =m); net-up loads it
          KV=$(file -b /boot/vmlinuz-linux | sed -n 's/.*version \([^ ]*\).*/\1/p'); mkdir -p "$ROOT"/lib/modules/net
          for m in net/core/failover drivers/net/net_failover drivers/net/virtio_net drivers/pps/pps_core drivers/ptp/ptp drivers/net/ethernet/intel/igc/igc; do
            zstd -qdc /lib/modules/$KV/kernel/$m.ko.zst > "$ROOT"/lib/modules/net/$(basename $m).ko; done
          cp tests/net-up.sh "$ROOT"/bin/net-up; chmod +x "$ROOT"/bin/net-up
          mkdir -p "$ROOT"/etc/ssl/certs; cp -L /etc/ssl/certs/ca-certificates.crt "$ROOT"/etc/ssl/certs/
          printf 'nameserver 10.0.2.3\n' > "$ROOT"/etc/resolv.conf
          printf '127.0.0.1 localhost\n::1 localhost\n' > "$ROOT"/etc/hosts
          printf 'hosts: files dns\n' > "$ROOT"/etc/nsswitch.conf
          for l in /usr/lib/libnss_dns.so.2 /usr/lib/libnss_files.so.2 /usr/lib/libresolv.so.2; do [ -e "$l" ] && cp -L "$l" "$ROOT"/usr/lib/; done ;;
  esac
done
# ONLY=<glob>: keep only tests whose name (without .sh) matches the glob.
if [ -n "${ONLY:-}" ]; then
  for f in "$ROOT"/tests/*; do
    n=$(basename "$f"); n=${n%.sh}
    case "$n" in $ONLY) ;; *) rm -f "$f";; esac
  done
fi
# AFTER=<file name>: keep only tests that sort after it (compare.sh resumes
# past a test that hung the kernel this way).
if [ -n "${AFTER:-}" ]; then
  for n in $(ls "$ROOT"/tests | LC_ALL=C sort | LC_ALL=C awk -v a="$AFTER" '$0 <= a'); do
    rm -f "$ROOT/tests/$n"
  done
fi
echo "root:x:0:0:root:/root:/bin/sh" > "$ROOT"/etc/passwd
echo "root:x:0:" > "$ROOT"/etc/group
if [ -n "$INIT" ]; then cp "$INIT" "$ROOT"/init; chmod +x "$ROOT"/init; fi
chmod 755 "$ROOT"
(cd "$ROOT" && find . | sort | cpio -o -H newc -R 0:0 --quiet) > "$OUT"
