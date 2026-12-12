#!/bin/sh
# Fair benchmark harness: ferrite vs tuned Linux on the EXACT same QEMU VM shape.
#
# Fairness controls:
# - Identical QEMU machine/CPU flags for both kernels, with KVM paravirt shortcuts
#   disabled (-kvm-pv-eoi, -kvm-pv-ipi, -kvm-pv-tlb-flush, -kvm-pv-unhalt,
#   -kvm-asyncpf, -kvm-steal-time, -kvmclock, -kvm-poll-control) so neither kernel
#   gets hypervisor fast paths the other doesn't use.
# - Linux booted with mitigations=off nokaslr audit=0 clocksource=tsc tsc=reliable
#   nowatchdog nmi_watchdog=0 to match ferrite's no-mitigations direct-TSC setup.
# - Both pinned to the same P-core thread (CPU=6 by default).
# - Optional NET=1 adds TCP loopback benchmarks (tests/bench/netbench.c).
# - Optional WRITE_DOCS=1 writes docs/bench-linux-tuned.txt and docs/bench-ferrite.txt.
set -e
cd "$(dirname "$0")/.."

RELEASE=${RELEASE:-1}
CPU=${CPU:-6}
SMP=${SMP:-1}
TIMEOUT=${TIMEOUT:-120}

cargo build -q ${RELEASE:+--release} 2>&1 | grep -E '^error' && exit 1
mkdir -p build/bench-fair/tests
musl-gcc -static -O2 -o build/bench-fair/tests/bench tests/bench/bench.c
musl-gcc -static -O2 -o build/bench-fair/tests/true tests/bench/true.c
if [ -n "$NET" ]; then
  musl-gcc -static -O2 -o build/bench-fair/tests/netbench tests/bench/netbench.c
fi

ROOT=$(mktemp -d)
trap 'rm -rf "$ROOT"' EXIT
mkdir -p "$ROOT"/bin "$ROOT"/sbin "$ROOT"/tests "$ROOT"/proc "$ROOT"/tmp "$ROOT"/dev
cp /usr/bin/busybox "$ROOT"/bin/
for a in sh mount poweroff ip ifconfig; do ln -s busybox "$ROOT"/bin/$a; done
cp build/bench-fair/tests/* "$ROOT"/tests/
cat > "$ROOT"/init <<EOF
#!/bin/sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mount -t proc proc /proc 2>/dev/null
mount -t tmpfs tmpfs /tmp 2>/dev/null
cd /tmp
echo "@@BEGIN"
/tests/bench
if [ -x /tests/netbench ]; then
  ip link set lo up 2>/dev/null || ifconfig lo 127.0.0.1 up 2>/dev/null || true
  /tests/netbench || true
fi
echo "@@END"
poweroff -f
EOF
chmod +x "$ROOT"/init
(cd "$ROOT" && find . | cpio -o -H newc --quiet) > build/bench-fair/bench.cpio

if [ -n "$RELEASE" ]; then
  FERRITE_BIN=target/x86_64-unknown-none/release/ferrite
else
  FERRITE_BIN=target/x86_64-unknown-none/debug/ferrite
fi

# Identical QEMU hardware shape for both kernels: KVM paravirt shortcuts disabled
QEMU_CPU="host,+invtsc,-kvm-pv-eoi,-kvm-pv-ipi,-kvm-pv-tlb-flush,-kvm-pv-unhalt,-kvm-asyncpf,-kvm-asyncpf-int,-kvm-steal-time,-kvmclock,-kvmclock-stable-bit,-kvm-poll-control"
LINUX_TUNED_APPEND="console=ttyS0 quiet panic=-1 mitigations=off nokaslr audit=0 clocksource=tsc tsc=reliable nowatchdog nmi_watchdog=0"
LINUX_STOCK_APPEND="console=ttyS0 quiet panic=-1"

run_vm() {
  tag=$1; kernel=$2; append=$3
  taskset -c "$CPU" timeout -s KILL "$TIMEOUT" qemu-system-x86_64 \
    -machine q35 -enable-kvm -cpu "$QEMU_CPU" -smp "$SMP" -m 1G \
    -display none -monitor none -serial stdio -no-reboot \
    -device isa-debug-exit,iobase=0xf4,iosize=4 \
    -kernel "$kernel" -initrd build/bench-fair/bench.cpio -append "$append" \
    </dev/null > "build/bench-fair/$tag.raw" 2>&1 || true
  sed -n '/@@BEGIN/,/@@END/p' "build/bench-fair/$tag.raw" | tr -d '\r' | grep -v '@@' > "build/bench-fair/$tag.out"
}

run_vm linux-stock /boot/vmlinuz-linux "$LINUX_STOCK_APPEND"
run_vm linux-tuned /boot/vmlinuz-linux "$LINUX_TUNED_APPEND"
run_vm ferrite "$FERRITE_BIN" ""

printf "%-22s %13s %13s %13s %9s\n" benchmark linux-stock linux-tuned ferrite vs-tuned
paste build/bench-fair/linux-stock.out build/bench-fair/linux-tuned.out build/bench-fair/ferrite.out | awk -F'\t' '{
  name = substr($1, 1, 22); gsub(/ +$/, "", name);
  s = substr($1, 23); t = substr($2, 23); f = substr($3, 23);
  gsub(/^ +/, "", s); gsub(/^ +/, "", t); gsub(/^ +/, "", f);
  split(s, sa, " "); split(t, ta, " "); split(f, fa, " ");
  sv = sa[1] + 0; tv = ta[1] + 0; fv = fa[1] + 0; u = ta[2];
  ratio = (tv > 0) ? (fv / tv) : 0;
  printf "%-22s %9.1f %-4s %9.1f %-4s %9.1f %-4s %8.2fx\n", name, sv, u, tv, u, fv, u, ratio;
}'

if [ -n "$WRITE_DOCS" ]; then
  cp build/bench-fair/linux-tuned.out docs/bench-linux-tuned.txt
  cp build/bench-fair/ferrite.out docs/bench-ferrite.txt
  echo "Updated docs/bench-linux-tuned.txt and docs/bench-ferrite.txt"
fi
