#!/bin/sh
# Multi-core scaling benchmark: Ferrite vs. tuned Linux at SMP=1, 4, 8.
set -e
cd "$(dirname "$0")/.."
mkdir -p build/bench-smp

cargo build -q --release
musl-gcc -O2 -static -pthread -Wall -Wextra -o build/bench-smp/bench-smp tests/bench/bench-smp.c

ROOT=$(mktemp -d)
trap 'rm -rf "$ROOT"' EXIT
mkdir -p "$ROOT"/bin "$ROOT"/proc "$ROOT"/sys "$ROOT"/tmp "$ROOT"/dev
cp /usr/bin/busybox "$ROOT"/bin/
for a in sh mount poweroff; do ln -s busybox "$ROOT"/bin/$a; done
cp build/bench-smp/bench-smp "$ROOT"/bin/bench-smp
cat > "$ROOT"/init <<'EOF'
#!/bin/sh
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t tmpfs tmpfs /tmp
/bin/bench-smp
poweroff -f
EOF
chmod +x "$ROOT"/init
(cd "$ROOT" && find . | cpio -o -H newc --quiet) > build/bench-smp/initramfs.cpio

CPUS_PIN=${CPUS_PIN:-8-15}
LAPP="console=ttyS0 quiet panic=-1 mitigations=off no_kvmclock nokaslr no_kvm_pv_unhalt no_kvm_pv_tlb_flush no_kvm_pv_eoi"

for s in 1 4 8; do
    echo "================ SMP=$s FERRITE ================"
    taskset -c "$CPUS_PIN" timeout -s KILL 60 qemu-system-x86_64 \
        -machine q35 -enable-kvm -cpu host,+invtsc,-kvm-pv-eoi,-kvm-pv-ipi,-kvm-pv-sched-yield,-kvm-steal-time,-kvm-asyncpf,-kvm-asyncpf-int \
        -smp "$s" -m 2G -display none -monitor none -serial stdio -no-reboot \
        -device isa-debug-exit,iobase=0xf4,iosize=4 \
        -kernel target/x86_64-unknown-none/release/ferrite \
        -initrd build/bench-smp/initramfs.cpio -append "" </dev/null 2>&1 | grep -E "NCPUS=|parallel " || true

    echo "================ SMP=$s LINUX (tuned) ================"
    taskset -c "$CPUS_PIN" timeout -s KILL 60 qemu-system-x86_64 \
        -machine q35 -enable-kvm -cpu host,+invtsc,-kvm-pv-eoi,-kvm-pv-ipi,-kvm-pv-sched-yield,-kvm-steal-time,-kvm-asyncpf,-kvm-asyncpf-int \
        -smp "$s" -m 2G -display none -monitor none -serial stdio -no-reboot \
        -kernel /boot/vmlinuz-linux \
        -initrd build/bench-smp/initramfs.cpio -append "$LAPP" </dev/null 2>&1 | grep -E "NCPUS=|parallel " || true
done
