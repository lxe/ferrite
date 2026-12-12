#!/bin/sh
# Build and run the multi-threaded SMP fuzzer under QEMU/KVM.
# Usage: SMP=4 RELEASE=0 ./scripts/fuzz-smp.sh
set -e
cd "$(dirname "$0")/.."
mkdir -p build/fuzz-smp

SMP=${SMP:-4}
RELEASE=${RELEASE:-0}
TIMEOUT=${TIMEOUT:-45}

if [ "$RELEASE" = 1 ]; then
    cargo build -q --release
    FERRITE=target/x86_64-unknown-none/release/ferrite
else
    cargo build -q
    FERRITE=target/x86_64-unknown-none/debug/ferrite
fi

musl-gcc -O2 -static -pthread -Wall -Wextra -Wno-clobbered -o build/fuzz-smp/fuzz-smp tests/bench/fuzz-smp.c

ROOT=$(mktemp -d)
trap 'rm -rf "$ROOT"' EXIT
mkdir -p "$ROOT"/bin "$ROOT"/proc "$ROOT"/sys "$ROOT"/tmp "$ROOT"/dev
cp /usr/bin/busybox "$ROOT"/bin/
for a in sh mount poweroff true; do ln -s busybox "$ROOT"/bin/$a; done
cp build/fuzz-smp/fuzz-smp "$ROOT"/bin/fuzz-smp
cat > "$ROOT"/init <<'EOF'
#!/bin/sh
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t tmpfs tmpfs /tmp
/bin/fuzz-smp
rc=$?
echo "FUZZ_SMP_EXIT=$rc"
poweroff -f
EOF
chmod +x "$ROOT"/init
(cd "$ROOT" && find . | cpio -o -H newc --quiet) > build/fuzz-smp/initramfs.cpio

out=$(SMP=$SMP FERRITE=$FERRITE TIMEOUT=$TIMEOUT ./scripts/run.sh ferrite build/fuzz-smp/initramfs.cpio </dev/null 2>&1 || true)
echo "$out"
echo "$out" | grep -q "FUZZ_SMP_EXIT=0"
