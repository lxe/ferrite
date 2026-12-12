#!/bin/sh
# Extended microbenchmark & scaling comparison: ferrite vs tuned Linux.
# Uses the exact same KVM-PV-disabled VM shape as scripts/bench-fair.sh.
set -e
cd "$(dirname "$0")/.."

RELEASE=${RELEASE:-1}
CPU=${CPU:-10}
TIMEOUT=${TIMEOUT:-120}

cargo build -q ${RELEASE:+--release} 2>&1 | grep -E '^error' && exit 1
mkdir -p build/bench-ext/tests
musl-gcc -static -O2 -pthread -o build/bench-ext/tests/bench-ext tests/bench/bench-ext.c

ROOT=$(mktemp -d)
trap 'rm -rf "$ROOT"' EXIT
mkdir -p "$ROOT"/bin "$ROOT"/sbin "$ROOT"/tests "$ROOT"/proc "$ROOT"/tmp "$ROOT"/dev
cp /usr/bin/busybox "$ROOT"/bin/
for a in sh mount poweroff; do ln -s busybox "$ROOT"/bin/$a; done
cp build/bench-ext/tests/bench-ext "$ROOT"/tests/
cat > "$ROOT"/init <<EOF
#!/bin/sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mount -t proc proc /proc 2>/dev/null
mount -t tmpfs tmpfs /tmp 2>/dev/null
cd /tmp
echo "@@BEGIN"
/tests/bench-ext
echo "@@END"
poweroff -f
EOF
chmod +x "$ROOT"/init
(cd "$ROOT" && find . | cpio -o -H newc --quiet) > build/bench-ext/ext.cpio

FERRITE_BIN=target/x86_64-unknown-none/${RELEASE:+release}
[ -z "$RELEASE" ] && FERRITE_BIN=target/x86_64-unknown-none/debug/ferrite || FERRITE_BIN="$FERRITE_BIN/ferrite"

QEMU_CPU="host,+invtsc,-kvm-pv-eoi,-kvm-pv-ipi,-kvm-pv-tlb-flush,-kvm-pv-unhalt,-kvm-asyncpf,-kvm-asyncpf-int,-kvm-steal-time,-kvmclock,-kvmclock-stable-bit,-kvm-poll-control"
LINUX_TUNED_APPEND="console=ttyS0 quiet panic=-1 mitigations=off nokaslr audit=0 clocksource=tsc tsc=reliable nowatchdog nmi_watchdog=0"

run_vm() {
  tag=$1; kernel=$2; append=$3
  taskset -c "$CPU" timeout -s KILL "$TIMEOUT" qemu-system-x86_64 \
    -machine q35 -enable-kvm -cpu "$QEMU_CPU" -smp 1 -m 1G \
    -display none -monitor none -serial stdio -no-reboot \
    -device isa-debug-exit,iobase=0xf4,iosize=4 \
    -kernel "$kernel" -initrd build/bench-ext/ext.cpio -append "$append" \
    </dev/null > "build/bench-ext/$tag.raw" 2>&1 || true
  sed -n '/@@BEGIN/,/@@END/p' "build/bench-ext/$tag.raw" | tr -d '\r' | grep -v '@@' > "build/bench-ext/$tag.out"
}

run_vm linux-tuned /boot/vmlinuz-linux "$LINUX_TUNED_APPEND"
run_vm ferrite "$FERRITE_BIN" ""

printf "%-24s %13s %13s %9s %9s\n" benchmark linux-tuned ferrite vs-tuned speedup
paste build/bench-ext/linux-tuned.out build/bench-ext/ferrite.out | awk -F'\t' '{
  name = substr($1, 1, 24); gsub(/ +$/, "", name);
  t = substr($1, 25); f = substr($2, 25);
  gsub(/^ +/, "", t); gsub(/^ +/, "", f);
  split(t, ta, " "); split(f, fa, " ");
  tv = ta[1] + 0; fv = fa[1] + 0; u = ta[2];
  ratio = (tv > 0) ? (fv / tv) : 0;
  spd = (fv > 0) ? (tv / fv) : 0;
  flag = (ratio > 1.05) ? "  <-- SLOWER" : "";
  printf "%-24s %9.1f %-4s %9.1f %-4s %8.2fx %8.2fx%s\n", name, tv, u, fv, u, ratio, spd, flag;
}'
