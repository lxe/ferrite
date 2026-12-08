#!/bin/sh
# End-to-end NVMe + ext4 + FAT32 smoke & throughput test under QEMU/KVM.
# Tests:
#   1. Native PCIe NVMe driver (/dev/nvme0n1, /dev/nvme1n1) with SMP=4 per-CPU queues.
#   2. mount -t ext4 /dev/nvme0n1 /mnt/ext4: nested dirs, symlink, 16 MiB sha256sum,
#      and executing a real ELF binary directly off ext4 (mmap/get_page!).
#   3. mount -t vfat /dev/nvme1n1 /mnt/vfat: mkdir, long-filename create/write/read/unlink,
#      plus host-side verification of persisted FAT32 data after guest shutdown.
#   4. Raw NVMe sequential read throughput benchmark.
set -e
cd "$(dirname "$0")/.."

SMP=${SMP:-4}
MEM=${MEM:-2G}
PROFILE=${PROFILE:-release}
DIR=build/nvme-smoke
mkdir -p "$DIR"

if [ "$PROFILE" = release ]; then
    cargo build -q --release
    KBIN=target/x86_64-unknown-none/release/ferrite
else
    cargo build -q
    KBIN=target/x86_64-unknown-none/debug/ferrite
fi

# 1. Build 64 MiB ext4 image populated with dirs, symlink, 16 MiB blob, and an executable
EXT4_SRC=$(mktemp -d /tmp/ferrite-ext4-src.XXXXXX)
trap 'rm -rf "$EXT4_SRC" "$ROOT"' EXIT
mkdir -p "$EXT4_SRC/sub/deep" "$EXT4_SRC/bin"
printf 'hello from ext4 on ferrite nvme!\n' > "$EXT4_SRC/sub/deep/hello.txt"
ln -s sub/deep/hello.txt "$EXT4_SRC/link.txt"
dd if=/dev/urandom of="$EXT4_SRC/blob.bin" bs=1M count=16 status=none
BLOB_SHA=$(sha256sum "$EXT4_SRC/blob.bin" | awk '{print $1}')
cp /usr/bin/busybox "$EXT4_SRC/bin/busybox"
chmod +x "$EXT4_SRC/bin/busybox"

EXT4_IMG="$DIR/nvme-ext4.img"
rm -f "$EXT4_IMG"
truncate -s 64M "$EXT4_IMG"
mkfs.ext4 -q -F -d "$EXT4_SRC" "$EXT4_IMG"

# 2. Build 64 MiB FAT32 image
VFAT_IMG="$DIR/nvme-vfat.img"
rm -f "$VFAT_IMG"
truncate -s 64M "$VFAT_IMG"
mkfs.vfat -F 32 -n FERRITEFAT "$VFAT_IMG" >/dev/null

# 3. Build minimal initramfs
ROOT=$(mktemp -d /tmp/ferrite-nvme-root.XXXXXX)
mkdir -p "$ROOT/bin" "$ROOT/dev" "$ROOT/proc" "$ROOT/sys" "$ROOT/tmp" "$ROOT/mnt/ext4" "$ROOT/mnt/vfat"
cp /usr/bin/busybox "$ROOT/bin/"
for a in sh ls cat cp dd rm mkdir rmdir mount umount sha256sum readlink stat grep head wc echo poweroff; do
    ln -s busybox "$ROOT/bin/$a"
done

cat > "$ROOT/init" <<EOF
#!/bin/sh
export PATH=/bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys

echo "=== NVME DEVICES ==="
ls -l /dev/nvme*

echo "=== EXT4 MOUNT & VERIFY ==="
mount -t ext4 /dev/nvme0n1 /mnt/ext4
ls -la /mnt/ext4
cat /mnt/ext4/sub/deep/hello.txt
echo "SYMLINK_TARGET=\$(readlink /mnt/ext4/link.txt)"
cat /mnt/ext4/link.txt
GOT_SHA=\$(sha256sum /mnt/ext4/blob.bin | awk '{print \$1}')
echo "EXT4_BLOB_SHA=\$GOT_SHA"
echo "EXT4_WANT_SHA=$BLOB_SHA"
if [ "\$GOT_SHA" = "$BLOB_SHA" ]; then echo "EXT4_SHA_OK=1"; else echo "EXT4_SHA_OK=0"; fi

echo "=== EXEC DIRECTLY FROM EXT4 ==="
/mnt/ext4/bin/busybox echo "EXT4_EXEC_OK=1"

echo "=== VFAT MOUNT, WRITE, VERIFY ==="
mount -t vfat /dev/nvme1n1 /mnt/vfat
mkdir /mnt/vfat/ferrite_dir
echo "persisted-from-ferrite-nvme-fat32" > /mnt/vfat/ferrite_dir/long_filename_test.txt
cat /mnt/vfat/ferrite_dir/long_filename_test.txt
echo "temp" > /mnt/vfat/delete_me.txt
rm /mnt/vfat/delete_me.txt
ls -la /mnt/vfat /mnt/vfat/ferrite_dir
dd if=/mnt/ext4/blob.bin of=/mnt/vfat/copy_4m.bin bs=1M count=4 2>/dev/null
VFAT_SHA=\$(sha256sum /mnt/vfat/copy_4m.bin | awk '{print \$1}')
SRC4_SHA=\$(dd if=/mnt/ext4/blob.bin bs=1M count=4 2>/dev/null | sha256sum | awk '{print \$1}')
if [ "\$VFAT_SHA" = "\$SRC4_SHA" ]; then echo "VFAT_4M_SHA_OK=1"; else echo "VFAT_4M_SHA_OK=0"; fi

echo "=== NVME RAW THROUGHPUT (32 MiB read) ==="
dd if=/dev/nvme0n1 of=/dev/null bs=256k count=128 2>&1

echo "=== NVME_FS_SMOKE_DONE ==="
poweroff -f
EOF
chmod +x "$ROOT/init"
RD="$DIR/initramfs.cpio"
(cd "$ROOT" && find . | cpio -o -H newc --quiet) > "$RD"

LOG="$DIR/guest.log"
rm -f "$LOG"
timeout -s KILL 45 qemu-system-x86_64 \
    -machine q35 -enable-kvm -cpu host,+invtsc -smp "$SMP" -m "$MEM" \
    -display none -monitor none -serial stdio -no-reboot \
    -device isa-debug-exit,iobase=0xf4,iosize=4 \
    -drive "id=nv0,file=$EXT4_IMG,format=raw,if=none" \
    -device nvme,drive=nv0,serial=ferrite0 \
    -drive "id=nv1,file=$VFAT_IMG,format=raw,if=none" \
    -device nvme,drive=nv1,serial=ferrite1 \
    -kernel "$KBIN" -initrd "$RD" -append "nvme.rw=SERIAL=ferrite0 nvme.rw=SERIAL=ferrite1" </dev/null | tee "$LOG" || true

echo "=== HOST PERSISTENCE CHECK ==="
grep -q "EXT4_SHA_OK=1" "$LOG" || { echo "FAIL: ext4 sha mismatch"; exit 1; }
grep -q "EXT4_EXEC_OK=1" "$LOG" || { echo "FAIL: ext4 exec failed"; exit 1; }
grep -q "VFAT_4M_SHA_OK=1" "$LOG" || { echo "FAIL: vfat 4M write/read mismatch"; exit 1; }
grep -q "persisted-from-ferrite-nvme-fat32" "$VFAT_IMG" || { echo "FAIL: host did not see persisted FAT32 text on disk image"; exit 1; }
echo "PASS: NVMe + ext4 (16 MiB SHA + direct ELF exec) + FAT32 (R/W + host persistence verified)!"
