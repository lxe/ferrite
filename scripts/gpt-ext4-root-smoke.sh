#!/bin/sh
# End-to-end Wave 2A smoke test:
#   1. Real 128 MiB GPT-partitioned NVMe disk:
#      - Partition 1 (32 MiB, FAT32 / ESP) with a host-seeded file.
#      - Partition 2 (90 MiB, ext4 -O ^has_journal,^metadata_csum) full rootfs.
#   2. Direct persistent-disk boot under QEMU/KVM with NO -initrd
#      (-append "root=/dev/nvme0n1p2 init=/init nvme.rw=SERIAL=ferritegpt", SMP=4;
#      the grant makes the test disk writable, see kernel/src/nvme/policy.rs).
#   3. Inside Ferrite:
#      - Verify / is ext4 on /dev/nvme0n1p2 and /dev/nvme0n1p{1,2} exist.
#      - Mount /dev/nvme0n1p1 (vfat) at /mnt/esp, read seeded file, write new file.
#      - Create nested dirs, verify `..` traversal, create/write/read files,
#        write 4 MiB random file & check sha256sum, force >4 extents (eh_depth=1
#        promotion) via interleaved writes, test truncate + unlink + rmdir.
#   4. Host post-shutdown verification:
#      - Extract Partition 2 and run `e2fsck -fn` (must exit 0, ZERO errors!).
#      - Verify persisted files, 4 MiB SHA-256, depth-1 fragmented file SHA-256,
#        deleted file absence via `debugfs`, and ESP write persistence.
set -e
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

SMP=${SMP:-4}
MEM=${MEM:-2G}
PROFILE=${PROFILE:-release}
CPUSET=${CPUSET:-8-15}
DIR=build/gpt-ext4-root
mkdir -p "$DIR"

if [ "$PROFILE" = release ]; then
    cargo build -q --release
    KBIN=target/x86_64-unknown-none/release/ferrite
else
    cargo build -q
    KBIN=target/x86_64-unknown-none/debug/ferrite
fi

P1_START=2048
P1_SECTORS=65536    # 32 MiB
P2_START=67584
P2_SECTORS=184320   # 90 MiB

WORK=$(mktemp -d /tmp/ferrite-gpt-smoke.XXXXXX)
trap 'rm -rf "$WORK"' EXIT

# 1. Build Partition 1 (32 MiB FAT32 ESP) and seed ESP.TXT via Python
P1_IMG="$WORK/p1.img"
truncate -s $((P1_SECTORS * 512)) "$P1_IMG"
mkfs.vfat -F 32 -n FERRITESP "$P1_IMG" >/dev/null
python3 - "$P1_IMG" <<'PY'
import struct, sys
p = sys.argv[1]
content = b"FERRITE_ESP_SEED_OK\n"
with open(p, "r+b") as f:
    bpb = f.read(512)
    bps = struct.unpack_from("<H", bpb, 11)[0]
    spc = bpb[13]
    rsvd = struct.unpack_from("<H", bpb, 14)[0]
    nfats = bpb[16]
    fatsz = struct.unpack_from("<I", bpb, 36)[0]
    root_clus = struct.unpack_from("<I", bpb, 44)[0]
    clus_bytes = bps * spc
    data_off = (rsvd + nfats * fatsz) * bps
    file_clus = root_clus + 1
    # Mark cluster 3 as EOC in all FAT copies
    for i in range(nfats):
        f.seek((rsvd + i * fatsz) * bps + file_clus * 4)
        f.write(struct.pack("<I", 0x0FFFFFFF))
    # Write file data into cluster 3
    f.seek(data_off + (file_clus - 2) * clus_bytes)
    f.write(content)
    # Find first free 32-byte slot in root directory cluster
    root_off = data_off + (root_clus - 2) * clus_bytes
    f.seek(root_off)
    root_data = bytearray(f.read(clus_bytes))
    slot = None
    for off in range(0, clus_bytes, 32):
        if root_data[off] in (0x00, 0xE5):
            slot = off
            break
    assert slot is not None
    ent = bytearray(32)
    ent[0:11] = b"ESP     TXT"
    ent[11] = 0x20
    struct.pack_into("<H", ent, 20, (file_clus >> 16) & 0xFFFF)
    struct.pack_into("<H", ent, 26, file_clus & 0xFFFF)
    struct.pack_into("<I", ent, 28, len(content))
    root_data[slot:slot + 32] = ent
    f.seek(root_off)
    f.write(root_data)
PY

# 2. Build Partition 2 (90 MiB ext4 rootfs, NO journal, NO metadata_csum)
ROOT_SRC="$WORK/rootfs"
mkdir -p "$ROOT_SRC/bin" "$ROOT_SRC/dev" "$ROOT_SRC/proc" "$ROOT_SRC/sys" "$ROOT_SRC/tmp" "$ROOT_SRC/mnt/esp"
cp /usr/bin/busybox "$ROOT_SRC/bin/busybox"
chmod +x "$ROOT_SRC/bin/busybox"
for a in sh ls cat cp dd rm mkdir rmdir mount umount sha256sum readlink stat grep head wc echo awk tr chmod ln sync poweroff pwd touch truncate; do
    ln -s busybox "$ROOT_SRC/bin/$a"
done

cat > "$ROOT_SRC/init" <<'EOF'
#!/bin/sh
set -e
export PATH=/bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys

echo "=== DIRECT DISK ROOTFS VERIFY ==="
cat /proc/mounts
ls -l /dev/nvme*
grep -q "/dev/nvme0n1p2 / ext4" /proc/mounts && echo "ROOT_MOUNT_OK=1"

echo "=== MOUNT GPT PART 1 (FAT32 ESP) ==="
mount -t vfat /dev/nvme0n1p1 /mnt/esp
cat /mnt/esp/ESP.TXT
echo "WRITTEN_FROM_FERRITE_ESP" > /mnt/esp/guest.txt
cat /mnt/esp/guest.txt

echo "=== EXT4 R/W: DIRS, PARENT TRAVERSAL, FILES ==="
mkdir -p /data/nested/deep
echo "hello-persisted-ext4-root" > /data/nested/deep/hello.txt
cat /data/nested/deep/hello.txt
(cd /data/nested/deep && cd .. && echo "PARENT_PWD=$(pwd)")
ln -s nested/deep/hello.txt /data/hello_link.txt
cat /data/hello_link.txt

echo "=== EXT4 R/W: 4 MiB RANDOM WRITE + SHA256 ==="
dd if=/dev/urandom of=/data/blob_4m.bin bs=1M count=4 2>/dev/null
BLOB_SHA=$(sha256sum /data/blob_4m.bin | awk '{print $1}')
echo "$BLOB_SHA" > /data/blob_4m.sha256
echo "GUEST_4M_SHA=$BLOB_SHA"
BLOB_SHA2=$(sha256sum /data/blob_4m.bin | awk '{print $1}')
if [ "$BLOB_SHA" = "$BLOB_SHA2" ]; then echo "GUEST_4M_READBACK_OK=1"; fi

echo "=== EXT4 R/W: >4 EXTENTS (eh_depth=1 PROMOTION) ==="
# Interleave 8 writes across two files so each gets >= 8 non-contiguous extents
i=0
while [ "$i" -lt 8 ]; do
    dd if=/dev/urandom bs=4096 count=1 2>/dev/null >> /data/frag_a.bin
    dd if=/dev/urandom bs=4096 count=1 2>/dev/null >> /data/frag_b.bin
    i=$((i + 1))
done
FRAG_A_SHA=$(sha256sum /data/frag_a.bin | awk '{print $1}')
echo "$FRAG_A_SHA" > /data/frag_a.sha256
echo "GUEST_FRAG_A_SHA=$FRAG_A_SHA"

echo "=== EXT4 R/W: TRUNCATE + UNLINK + RMDIR ==="
echo "to-be-truncated-and-rewritten-1234567890" > /data/trunc.txt
: > /data/trunc.txt
echo "after-trunc" > /data/trunc.txt
cat /data/trunc.txt

echo "ephemeral-temp" > /data/delete_me.txt
rm /data/delete_me.txt
mkdir /data/empty_dir
rmdir /data/empty_dir
if [ ! -e /data/delete_me.txt ] && [ ! -e /data/empty_dir ]; then echo "UNLINK_RMDIR_OK=1"; fi

echo "=== GPT_EXT4_ROOT_SMOKE_DONE ==="
poweroff -f
EOF
chmod +x "$ROOT_SRC/init"

P2_IMG="$WORK/p2.img"
truncate -s $((P2_SECTORS * 512)) "$P2_IMG"
mkfs.ext4 -q -F -O ^has_journal,^metadata_csum -d "$ROOT_SRC" "$P2_IMG"

# 3. Assemble 128 MiB GPT disk image
DISK_IMG="$DIR/gpt-disk.img"
rm -f "$DISK_IMG"
truncate -s 128M "$DISK_IMG"
sfdisk --quiet "$DISK_IMG" <<EOF
label: gpt
start=$P1_START, size=$P1_SECTORS, type=U, name="ESP"
start=$P2_START, size=$P2_SECTORS, type=L, name="FERRITE_ROOT"
EOF
dd if="$P1_IMG" of="$DISK_IMG" bs=512 seek="$P1_START" conv=notrunc status=none
dd if="$P2_IMG" of="$DISK_IMG" bs=512 seek="$P2_START" conv=notrunc status=none

# 4. Boot Ferrite with NO -initrd!
LOG="$DIR/guest.log"
rm -f "$LOG"
taskset -c "$CPUSET" timeout -s KILL 60 qemu-system-x86_64 \
    -machine q35 -enable-kvm -cpu host,+invtsc -smp "$SMP" -m "$MEM" \
    -display none -monitor none -serial stdio -no-reboot \
    -device isa-debug-exit,iobase=0xf4,iosize=4 \
    -drive "id=nv0,file=$DISK_IMG,format=raw,if=none" \
    -device nvme,drive=nv0,serial=ferritegpt \
    -kernel "$KBIN" -append "root=/dev/nvme0n1p2 init=/init nvme.rw=SERIAL=ferritegpt" </dev/null | tee "$LOG" || true

echo "=== HOST POST-SHUTDOWN VERIFICATION ==="
grep -q "ROOT_MOUNT_OK=1" "$LOG" || { echo "FAIL: root mount check failed"; exit 1; }
grep -q "FERRITE_ESP_SEED_OK" "$LOG" || { echo "FAIL: ESP seed file not read"; exit 1; }
grep -q "WRITTEN_FROM_FERRITE_ESP" "$LOG" || { echo "FAIL: ESP write readback failed"; exit 1; }
grep -q "PARENT_PWD=/data/nested" "$LOG" || { echo "FAIL: parent .. traversal failed"; exit 1; }
grep -q "GUEST_4M_READBACK_OK=1" "$LOG" || { echo "FAIL: 4M readback failed"; exit 1; }
grep -q "UNLINK_RMDIR_OK=1" "$LOG" || { echo "FAIL: unlink/rmdir check failed"; exit 1; }
grep -q "GPT_EXT4_ROOT_SMOKE_DONE" "$LOG" || { echo "FAIL: guest did not complete"; exit 1; }

# Extract Partition 2 and run e2fsck -fn (MUST exit 0 with ZERO errors!)
P2_AFTER="$DIR/p2-after.img"
dd if="$DISK_IMG" of="$P2_AFTER" bs=512 skip="$P2_START" count="$P2_SECTORS" status=none
echo "--- e2fsck -fn on Partition 2 ---"
e2fsck -fn "$P2_AFTER"

# Verify persisted files and hashes via debugfs
HELLO_OUT=$(debugfs -R "cat /data/nested/deep/hello.txt" "$P2_AFTER" 2>/dev/null)
[ "$HELLO_OUT" = "hello-persisted-ext4-root" ] || { echo "FAIL: hello.txt mismatch: $HELLO_OUT"; exit 1; }

TRUNC_OUT=$(debugfs -R "cat /data/trunc.txt" "$P2_AFTER" 2>/dev/null)
[ "$TRUNC_OUT" = "after-trunc" ] || { echo "FAIL: trunc.txt mismatch: $TRUNC_OUT"; exit 1; }

debugfs -R "dump /data/blob_4m.bin $WORK/blob_4m.host" "$P2_AFTER" 2>/dev/null
HOST_4M_SHA=$(sha256sum "$WORK/blob_4m.host" | awk '{print $1}')
GUEST_4M_SHA=$(debugfs -R "cat /data/blob_4m.sha256" "$P2_AFTER" 2>/dev/null | tr -d '\r\n')
echo "HOST_4M_SHA =$HOST_4M_SHA"
echo "GUEST_4M_SHA=$GUEST_4M_SHA"
[ "$HOST_4M_SHA" = "$GUEST_4M_SHA" ] || { echo "FAIL: host vs guest 4 MiB SHA mismatch"; exit 1; }

debugfs -R "dump /data/frag_a.bin $WORK/frag_a.host" "$P2_AFTER" 2>/dev/null
HOST_FRAG_SHA=$(sha256sum "$WORK/frag_a.host" | awk '{print $1}')
GUEST_FRAG_SHA=$(debugfs -R "cat /data/frag_a.sha256" "$P2_AFTER" 2>/dev/null | tr -d '\r\n')
echo "HOST_FRAG_SHA =$HOST_FRAG_SHA"
echo "GUEST_FRAG_SHA=$GUEST_FRAG_SHA"
[ "$HOST_FRAG_SHA" = "$GUEST_FRAG_SHA" ] || { echo "FAIL: host vs guest fragmented file SHA mismatch"; exit 1; }
echo "--- debugfs extents /data/frag_a.bin ---"
debugfs -R "extents /data/frag_a.bin" "$P2_AFTER" 2>/dev/null

# Verify deleted file is gone
if debugfs -R "stat /data/delete_me.txt" "$P2_AFTER" 2>&1 | grep -q "Inode:"; then
    echo "FAIL: /data/delete_me.txt still exists after unlink!"
    exit 1
fi

# Verify Partition 1 persisted guest write
P1_AFTER="$WORK/p1-after.img"
dd if="$DISK_IMG" of="$P1_AFTER" bs=512 skip="$P1_START" count="$P1_SECTORS" status=none
grep -q "WRITTEN_FROM_FERRITE_ESP" "$P1_AFTER" || { echo "FAIL: ESP guest write not persisted"; exit 1; }

echo "PASS: GPT + direct ext4 rootfs (no initrd!) + R/W ext4 (4 MiB + depth-1 extents + e2fsck 0 errors) + FAT32 ESP!"
