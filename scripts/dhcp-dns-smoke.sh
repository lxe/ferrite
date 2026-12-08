#!/bin/sh
# End-to-end DHCPv4 + DNS smoke test under QEMU user-mode networking (SLIRP).
# Tests three modes with ZERO baked-in /etc/resolv.conf:
#   1. ip=dhcp (auto-populated /proc/net/pnp + deferred kworker /etc/resolv.conf)
#   2. ip=dhcp with /etc/resolv.conf -> /proc/net/pnp symlink preserved
#   3. static ip=10.0.2.15/24,10.0.2.2 dns=10.0.2.3,1.1.1.1 (multi-DNS)
set -e
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$HOME/.forge/bin:$PATH"

W=build/dhcp-dns-smoke
rm -rf "$W"
mkdir -p "$W"

if [ -n "${RELEASE:-}" ]; then
  cargo build -q --release --manifest-path kernel/Cargo.toml
  KBIN=target/x86_64-unknown-none/release/ferrite
else
  cargo build -q --manifest-path kernel/Cargo.toml
  KBIN=target/x86_64-unknown-none/debug/ferrite
fi

build_initrd() {
  local mode="$1" out="$2"
  local root="$W/root-$mode"
  rm -rf "$root"
  mkdir -p "$root"/bin "$root"/usr/bin "$root"/usr/lib "$root"/etc/ssl/certs "$root"/proc "$root"/sys "$root"/dev "$root"/tmp "$root"/root
  cp /usr/bin/busybox "$root"/bin/busybox
  for a in sh mount cat grep ls readlink sleep echo poweroff head tr; do
    ln -sf /bin/busybox "$root/bin/$a"
  done
  ln -s usr/lib "$root"/lib64
  ln -s usr/lib "$root"/lib
  for l in ld-linux-x86-64.so.2 libc.so.6 libm.so.6 libnss_dns.so.2 libnss_files.so.2 libresolv.so.2; do
    [ -e "/usr/lib/$l" ] && cp -L "/usr/lib/$l" "$root"/usr/lib/
  done
  local curlbin
  curlbin=$(command -v curl)
  cp -L "$curlbin" "$root"/usr/bin/curl
  ldd "$curlbin" 2>/dev/null | awk '/=> \//{print $3}' | while read -r lib; do
    [ -e "$root/usr/lib/$(basename "$lib")" ] || cp -L "$lib" "$root"/usr/lib/
  done
  cp -L /etc/ssl/certs/ca-certificates.crt "$root"/etc/ssl/certs/
  printf '127.0.0.1 localhost\n::1 localhost\n' > "$root"/etc/hosts
  printf 'hosts: files dns\n' > "$root"/etc/nsswitch.conf
  echo "root:x:0:0:root:/root:/bin/sh" > "$root"/etc/passwd
  echo "root:x:0:" > "$root"/etc/group

  if [ "$mode" = "symlink" ]; then
    ln -s /proc/net/pnp "$root"/etc/resolv.conf
  fi

  cat > "$root"/init <<EOF
#!/bin/sh
export PATH=/usr/bin:/bin
mount -t proc proc /proc
ok()  { echo "CHECK \$1 OK"; }
bad() { echo "CHECK \$1 FAIL"; }

# Wait up to 5s for DNS nameserver to appear in /proc/net/pnp
i=0
while [ \$i -lt 50 ]; do
  grep -q '^nameserver ' /proc/net/pnp 2>/dev/null && break
  sleep 0.1
  i=\$((i + 1))
done

echo "--- /proc/net/pnp ---"
cat /proc/net/pnp
echo "--- /etc/resolv.conf ---"
if [ -L /etc/resolv.conf ]; then
  echo "SYMLINK -> \$(readlink /etc/resolv.conf)"
fi
cat /etc/resolv.conf 2>/dev/null || echo "(missing)"

case "$mode" in
  dhcp)
    grep -q '^#PROTO: DHCP$' /proc/net/pnp && ok "pnp-proto" || bad "pnp-proto"
    grep -q '^nameserver 10\.0\.2\.3$' /proc/net/pnp && ok "pnp-dns" || bad "pnp-dns"
    grep -q '^bootserver 10\.0\.2\.2$' /proc/net/pnp && ok "pnp-server" || bad "pnp-server"
    # Give kworker a brief moment if lease just arrived
    j=0
    while [ \$j -lt 20 ]; do
      grep -q '^nameserver 10\.0\.2\.3$' /etc/resolv.conf 2>/dev/null && break
      sleep 0.05
      j=\$((j + 1))
    done
    [ ! -L /etc/resolv.conf ] && grep -q '^nameserver 10\.0\.2\.3$' /etc/resolv.conf && ok "resolv-file" || bad "resolv-file"
    ;;
  symlink)
    grep -q '^#PROTO: DHCP$' /proc/net/pnp && ok "pnp-proto" || bad "pnp-proto"
    grep -q '^nameserver 10\.0\.2\.3$' /proc/net/pnp && ok "pnp-dns" || bad "pnp-dns"
    # Wait briefly to make sure deferred kworker sync does NOT overwrite the symlink
    sleep 0.2
    [ -L /etc/resolv.conf ] && [ "\$(readlink /etc/resolv.conf)" = "/proc/net/pnp" ] && ok "symlink-kept" || bad "symlink-kept"
    ;;
  static)
    grep -q '^#PROTO: STATIC$' /proc/net/pnp && ok "pnp-proto" || bad "pnp-proto"
    grep -q '^nameserver 10\.0\.2\.3$' /proc/net/pnp && ok "pnp-dns1" || bad "pnp-dns1"
    grep -q '^nameserver 1\.1\.1\.1$' /proc/net/pnp && ok "pnp-dns2" || bad "pnp-dns2"
    j=0
    while [ \$j -lt 20 ]; do
      grep -q '^nameserver 1\.1\.1\.1$' /etc/resolv.conf 2>/dev/null && break
      sleep 0.05
      j=\$((j + 1))
    done
    grep -q '^nameserver 10\.0\.2\.3$' /etc/resolv.conf && grep -q '^nameserver 1\.1\.1\.1$' /etc/resolv.conf && ok "resolv-multi" || bad "resolv-multi"
    ;;
esac

if curl -sS -I --max-time 10 https://example.com 2>&1 | head -n 1 | tr -d '\r' | grep -Eq '^HTTP/[0-9.]+ 200'; then
  ok "https-example"
else
  bad "https-example"
fi

echo "SMOKE_DONE_$mode"
poweroff -f
EOF
  chmod +x "$root"/init
  (cd "$root" && find . | sort | cpio -o -H newc -R 0:0 --quiet) > "$out"
}

run_case() {
  local mode="$1" cmdline="$2"
  local cpio="$W/$mode.cpio" log="$W/$mode.log"
  build_initrd "$mode" "$cpio"
  timeout -s KILL 30 qemu-system-x86_64 \
    -machine q35 -enable-kvm -cpu host,+invtsc -smp 2 -m 512M \
    -display none -monitor none -serial stdio -no-reboot \
    -device isa-debug-exit,iobase=0xf4,iosize=4 \
    -netdev user,id=n0 -device virtio-net-pci,netdev=n0,disable-legacy=on \
    -kernel "$KBIN" -initrd "$cpio" -append "$cmdline" </dev/null > "$log" 2>&1 || true

  echo "=== CASE: $mode ($cmdline) ==="
  tr -d '\r' < "$log" > "$log.clean"
  grep -E "^inet:|^CHECK |^SMOKE_DONE_|^SYMLINK |^#PROTO:|^nameserver |^bootserver " "$log.clean" || true
  if ! grep -q "^SMOKE_DONE_$mode$" "$log.clean" || grep -q " FAIL$" "$log.clean"; then
    echo "FAILED CASE: $mode (see $log)"
    tail -n 40 "$log.clean"
    exit 1
  fi
}

run_case dhcp    "ip=dhcp"
run_case symlink "ip=dhcp"
run_case static  "ip=10.0.2.15/24,10.0.2.2 dns=10.0.2.3,1.1.1.1"

echo "ALL DHCP+DNS SMOKE TESTS PASSED"
