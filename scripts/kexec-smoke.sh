#!/bin/sh
# End-to-end self-hosted `kexec` reload smoke test (3 consecutive generations,
# SMP=4, persistent NVMe + JBD2 ext4 root with NO -initrd!).
#   Gen 1 -> writes /gen1.txt -> ferrite-kexec /boot/ferrite (gen 2)
#   Gen 2 -> verifies /gen1.txt & 4 CPUs -> writes /gen2.txt -> ferrite-kexec (gen 3)
#   Gen 3 -> verifies /gen1.txt, /gen2.txt & 4 CPUs -> poweroff -> host e2fsck -fn
set -e
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$HOME/.forge/bin:$PATH"

W=build/kexec-smoke
rm -rf "$W"
mkdir -p "$W/root/bin" "$W/root/boot" "$W/root/proc" "$W/root/sys" "$W/root/dev" "$W/root/tmp" "$W/root/usr/lib"

if [ -n "${RELEASE:-}" ]; then
  cargo build -q --release --manifest-path kernel/Cargo.toml
  KBIN=target/x86_64-unknown-none/release/ferrite
else
  cargo build -q --manifest-path kernel/Cargo.toml
  KBIN=target/x86_64-unknown-none/debug/ferrite
fi

gcc -O2 -Wall -Wextra -o "$W/root/bin/ferrite-kexec" tests/kexec/ferrite-kexec.c
cp /usr/bin/busybox "$W/root/bin/busybox"
for a in sh mount cat echo grep nproc sync poweroff ls; do
  ln -sf /bin/busybox "$W/root/bin/$a"
done
for l in ld-linux-x86-64.so.2 libc.so.6; do
  cp -L "/usr/lib/$l" "$W/root/usr/lib/"
done
ln -s usr/lib "$W/root/lib64"
ln -s usr/lib "$W/root/lib"
cp "$KBIN" "$W/root/boot/ferrite"

cat > "$W/root/init" <<'EOF'
#!/bin/sh
export PATH=/bin
mount -t proc proc /proc
CMD=$(cat /proc/cmdline)
CPUS=$(grep -c '^processor' /proc/cpuinfo)
echo "BOOT_CMDLINE=$CMD CPUS=$CPUS"

case "$CMD" in
  *kexec_gen=1*)
    [ "$CPUS" = "4" ] || { echo "CHECK gen1-cpus FAIL ($CPUS)"; poweroff -f; }
    echo "hello-from-gen1" > /gen1.txt
    echo "CHECK gen1 OK"
    ferrite-kexec /boot/ferrite --cmdline "nvme.rw=SERIAL=kexectest root=/dev/nvme0n1 kexec_gen=2"
    echo "CHECK gen1-kexec FAIL"
    poweroff -f
    ;;
  *kexec_gen=2*)
    [ "$CPUS" = "4" ] || { echo "CHECK gen2-cpus FAIL ($CPUS)"; poweroff -f; }
    [ "$(cat /gen1.txt)" = "hello-from-gen1" ] && echo "CHECK gen2-saw-gen1 OK" || { echo "CHECK gen2-saw-gen1 FAIL"; poweroff -f; }
    echo "hello-from-gen2" > /gen2.txt
    echo "CHECK gen2 OK"
    ferrite-kexec /boot/ferrite --cmdline "nvme.rw=SERIAL=kexectest root=/dev/nvme0n1 kexec_gen=3"
    echo "CHECK gen2-kexec FAIL"
    poweroff -f
    ;;
  *kexec_gen=3*)
    [ "$CPUS" = "4" ] || { echo "CHECK gen3-cpus FAIL ($CPUS)"; poweroff -f; }
    [ "$(cat /gen1.txt)" = "hello-from-gen1" ] && echo "CHECK gen3-saw-gen1 OK" || { echo "CHECK gen3-saw-gen1 FAIL"; poweroff -f; }
    [ "$(cat /gen2.txt)" = "hello-from-gen2" ] && echo "CHECK gen3-saw-gen2 OK" || { echo "CHECK gen3-saw-gen2 FAIL"; poweroff -f; }
    echo "KEXEC_ALL_OK"
    sync
    poweroff -f
    ;;
  *)
    echo "UNKNOWN CMDLINE: $CMD"
    poweroff -f
    ;;
esac
EOF
chmod +x "$W/root/init"

IMG="$W/disk.img"
truncate -s 64M "$IMG"
mkfs.ext4 -q -F -b 4096 -O has_journal,^metadata_csum -d "$W/root" "$IMG"

timeout -s KILL 60 qemu-system-x86_64 \
  -machine q35 -enable-kvm -cpu host,+invtsc -smp 4 -m 512M \
  -display none -monitor none -serial stdio -no-reboot \
  -device isa-debug-exit,iobase=0xf4,iosize=4 \
  -drive id=d0,file="$IMG",format=raw,if=none \
  -device nvme,drive=d0,serial=kexectest \
  -kernel "$KBIN" \
  -append "nvme.rw=SERIAL=kexectest root=/dev/nvme0n1 kexec_gen=1" </dev/null > "$W/serial.log" 2>&1 || true

tr -d '\r' < "$W/serial.log" > "$W/serial.clean"
echo "=== KEXEC 3-GEN SMP=4 NVME+JBD2 LOG ==="
grep -E "^ferrite: (smp|mounted)|^kexec:|^ext4:|^BOOT_CMDLINE=|^CHECK |^KEXEC_ALL_OK|^nvme0: shutdown" "$W/serial.clean" || true

if ! grep -q "^KEXEC_ALL_OK$" "$W/serial.clean" || grep -q " FAIL" "$W/serial.clean"; then
  echo "KEXEC SMOKE FAILED"
  tail -n 50 "$W/serial.clean"
  exit 1
fi

echo "=== HOST e2fsck AFTER 3-GEN KEXEC ==="
e2fsck -fn "$IMG"

echo "ALL SELF-HOSTED KEXEC TESTS PASSED"
