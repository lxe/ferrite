#!/bin/sh
# Run the adversarial syscall fuzzer inside debug ferrite (with Stage 0 lock
# deadlock watchdog + !in_irq() assertions active).
set -e
cd "$(dirname "$0")/.."

RELEASE=${RELEASE:-}
CPU=${CPU:-10}
TIMEOUT=${TIMEOUT:-60}

cargo build -q ${RELEASE:+--release} 2>&1 | grep -E '^error' && exit 1
mkdir -p build/fuzz/tests
musl-gcc -static -O2 -pthread -o build/fuzz/tests/fuzz tests/bench/fuzz.c

ROOT=$(mktemp -d)
trap 'rm -rf "$ROOT"' EXIT
mkdir -p "$ROOT"/bin "$ROOT"/sbin "$ROOT"/tests "$ROOT"/proc "$ROOT"/tmp "$ROOT"/dev
cp /usr/bin/busybox "$ROOT"/bin/
for a in sh mount poweroff; do ln -s busybox "$ROOT"/bin/$a; done
cp build/fuzz/tests/fuzz "$ROOT"/tests/
cat > "$ROOT"/init <<EOF
#!/bin/sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mount -t proc proc /proc 2>/dev/null
mount -t tmpfs tmpfs /tmp 2>/dev/null
cd /tmp
/tests/fuzz
echo "FUZZ_EXIT=\$?"
poweroff -f
EOF
chmod +x "$ROOT"/init
(cd "$ROOT" && find . | cpio -o -H newc --quiet) > build/fuzz/fuzz.cpio

if [ -n "$RELEASE" ]; then
  BIN=target/x86_64-unknown-none/release/ferrite
else
  BIN=target/x86_64-unknown-none/debug/ferrite
fi

taskset -c "$CPU" timeout -s KILL "$TIMEOUT" qemu-system-x86_64 \
  -machine q35 -enable-kvm -cpu host,+invtsc -smp "${SMP:-1}" -m 1G \
  -display none -monitor none -serial stdio -no-reboot \
  -device isa-debug-exit,iobase=0xf4,iosize=4 \
  -kernel "$BIN" -initrd build/fuzz/fuzz.cpio -append "" </dev/null | tee build/fuzz/fuzz.log || true
grep -q "FUZZ_EXIT=0" build/fuzz/fuzz.log
