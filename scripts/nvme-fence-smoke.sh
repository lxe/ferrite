#!/bin/sh
# NVMe write grant (kernel/src/nvme/policy.rs) under QEMU: five NVMe disks, one
# grant on the command line (nvme.rw=PARTUUID=<A's p2> plus the PARTUUIDs of
# the broken disks' p2), then the guest tries writes everywhere:
#   A  granted p2: ext4 read-write; raw writes refused on LBA 0, both GPT
#      headers, p1, and one sector either side of p2; allowed on p2's first
#      and last sector (rewriting the same bytes)
#   B  same layout, p2 not granted: ext4 mounts read-only, raw writes refused
#   C  granted p2, backup GPT entry array corrupted      -> read-only
#   D  granted p2 overlapping p1 (valid CRCs)             -> read-only
#   E  granted p2, primary and backup GPT disagree        -> read-only
# The host then checks every byte outside A's p2 is unchanged on all disks,
# A's ext4 passes e2fsck, and the file the guest wrote is there.
set -e
cd "$(dirname "$0")/.."
W=build/nvme-fence; rm -rf $W; mkdir -p $W/root/bin $W/root/proc $W/root/sys $W/root/dev $W/root/mnt $W/root/tmp
cargo build -q --release
# policy.rs on the host: the admin/I-O allowlist and the fence, exhaustively at the edges and randomized
rustc --edition 2024 --test -o $W/policy-tests kernel/src/nvme/policy_tests.rs || exit 1
$W/policy-tests -q || exit 1
KBIN=target/x86_64-unknown-none/release/ferrite
SECTORS=131072          # 64 MiB disks
P1=2048:18431           # 8 MiB "other" partition
P2=18432:131038         # the rest: the granted partition on A
UA=6b1e2c3d-4f50-4a61-8b72-93a4b5c6d7e8 UB=7c2f3d4e-5061-4b72-9c83-a4b5c6d7e8f9
UC=8d304e5f-6172-4c83-ad94-b5c6d7e8f90a UD=9e415f60-7283-4d94-bea5-c6d7e8f90a1b UE=af526071-8394-4ea5-8fb6-d7e8f90a1b2c

python3 -I - $W $SECTORS $P1 $P2 $UA $UB $UC $UD $UE <<'EOF'
import struct, sys, uuid, zlib
w, n = sys.argv[1], int(sys.argv[2])
(p1f, p1l), (p2f, p2l) = [tuple(map(int, a.split(":"))) for a in sys.argv[3:5]]
ua, ub, uc, ud, ue = sys.argv[5:10]
DATA = uuid.UUID("ebd0a0a2-b9e5-4433-87c0-68b6b72699c7").bytes_le
LINUX = uuid.UUID("0fc63daf-8483-4772-8e79-3d69d8477de4").bytes_le

def entries(parts):
    e = b""
    for i, (f, l, ty, u) in enumerate(parts):
        e += ty + uuid.UUID(u).bytes_le + struct.pack("<QQQ", f, l, 0) + f"part{i+1}".encode("utf-16-le").ljust(72, b"\0")
    return e.ljust(128 * 128, b"\0")

def header(my, alt, ent_lba, ent):
    h = struct.pack("<8sIIIIQQQQ16sQIII", b"EFI PART", 0x10000, 92, 0, 0, my, alt, 34, n - 34,
                    uuid.UUID("12345678-1234-1234-1234-123456789abc").bytes_le, ent_lba, 128, 128, zlib.crc32(ent))
    h = h[:16] + struct.pack("<I", zlib.crc32(h)) + h[20:]
    return h.ljust(512, b"\0")

def disk(name, parts, backup_parts=None, corrupt_backup=False):
    img = bytearray(n * 512)
    img[446:462] = bytes([0, 0, 2, 0, 0xee, 0xff, 0xff, 0xff]) + struct.pack("<II", 1, min(n - 1, 0xffffffff))
    img[510:512] = b"\x55\xaa"
    pe, be = entries(parts), entries(backup_parts or parts)
    img[512:1024] = header(1, n - 1, 2, pe); img[1024:1024 + len(pe)] = pe
    img[(n - 33) * 512:(n - 33) * 512 + len(be)] = be; img[(n - 1) * 512:] = header(n - 1, 1, n - 33, be)
    if corrupt_backup: img[(n - 33) * 512 + 40] ^= 0xff
    img[p1f * 512:(p1l + 1) * 512] = b"\xa5" * ((p1l - p1f + 1) * 512)
    open(f"{w}/{name}.img", "wb").write(img)

other = lambda u: (p1f, p1l, DATA, u)
disk("a", [other("00000000-0000-4000-8000-00000000000a"), (p2f, p2l, LINUX, ua)])
disk("b", [other("00000000-0000-4000-8000-00000000000b"), (p2f, p2l, LINUX, ub)])
disk("c", [other("00000000-0000-4000-8000-00000000000c"), (p2f, p2l, LINUX, uc)], corrupt_backup=True)
disk("d", [(p1f, p2f + 100, DATA, "00000000-0000-4000-8000-00000000000d"), (p2f, p2l, LINUX, ud)])
disk("e", [other("00000000-0000-4000-8000-00000000000e"), (p2f, p2l, LINUX, ue)],
     backup_parts=[other("00000000-0000-4000-8000-00000000000e"), (p2f, p2l - 2048, LINUX, ue)])
EOF
P2F=${P2%:*} P2L=${P2#*:}
for d in a b; do mkfs.ext4 -q -F -O ^has_journal,^metadata_csum -E offset=$((P2F * 512)) $W/$d.img $(( (P2L - P2F + 1) / 2 ))k; done
outside() { python3 -I -c "
import hashlib, sys; b = open(sys.argv[1], 'rb').read()
print(hashlib.sha256(b[:$P2F * 512] + b[($P2L + 1) * 512:]).hexdigest())" "$1"; }
sha() { sha256sum < "$1" | cut -d' ' -f1; }
SUM_A=$(outside $W/a.img); for d in b c d e; do eval "SUM_$d=$(sha $W/$d.img)"; done

cp /usr/bin/busybox $W/root/bin/
for a in sh dd mount umount touch echo cat sync poweroff ls sleep kill rm; do ln -sf busybox $W/root/bin/$a; done
cat > $W/root/init <<EOF
#!/bin/sh
export PATH=/bin
mount -t proc proc /proc
ok() { echo "CHECK \$1 OK"; }; bad() { echo "CHECK \$1 FAIL"; }
# rewrite sector \$2 of \$1 with its own bytes; \$3 = allowed|refused
rw() {
  dd if=\$1 of=/tmp/s bs=512 skip=\$2 count=1 2>/dev/null || { bad "read \$1@\$2"; return; }
  if dd if=/tmp/s of=\$1 bs=512 seek=\$2 count=1 conv=notrunc 2>/dev/null; then r=allowed; else r=refused; fi
  [ \$r = \$3 ] && ok "\$1@\$2 \$3" || bad "\$1@\$2 expected \$3, was \$r"
}
mount -t ext4 /dev/nvme0n1p2 /mnt && echo granted-file > /mnt/hello && sync && umount /mnt && ok "A ext4 write" || bad "A ext4 write"
# a signal arriving while a command is in flight must not abort it (or retire its queue): busybox dd
# survives SIGUSR1, so signal it nonstop while it reads 24 MiB raw (ext4 writes hold a spinlock and
# poll; raw block I/O sleeps, the path a signal interrupts)
dd if=/dev/nvme0n1p2 of=/dev/null bs=1M count=24 2>/dev/null & p=\$!; sleep 0.3
n=0; while kill -USR1 \$p 2>/dev/null; do n=\$((n + 1)); done
wait \$p && [ \$n -gt 100 ] && ok "A I/O under signals (\$n sent)" || bad "A I/O under signals (\$n sent)"
# MBR, primary GPT header and entries, p1's first sector, either side of p2, backup GPT header
for lba in 0 1 2 2048 $((P2F - 1)) $((P2L + 1)) $((SECTORS - 1)); do rw /dev/nvme0n1 \$lba refused; done
rw /dev/nvme0n1p1 0 refused
rw /dev/nvme0n1 $P2F allowed
rw /dev/nvme0n1 $P2L allowed
mount -t ext4 /dev/nvme1n1p2 /mnt && { touch /mnt/x 2>/dev/null && bad "B ext4 read-only" || ok "B ext4 read-only"; umount /mnt; } || bad "B mount"
rw /dev/nvme1n1p2 0 refused
for d in 2 3 4; do rw /dev/nvme\${d}n1 $P2F refused; done
sync
echo FENCE_DONE
poweroff -f
EOF
chmod +x $W/root/init
(cd $W/root && find . | cpio -o -H newc --quiet) > $W/initramfs.cpio
DRIVES=""; i=0
# A's I/O is capped at 32 MiB/s so commands outlast the driver's 50 us spin and sleep
for d in a b c d e; do
  T=""; [ $d = a ] && T=",throttling.bps-total=33554432"
  DRIVES="$DRIVES -drive id=$d,file=$W/$d.img,format=raw,if=none$T -device nvme,drive=$d,serial=fence$d,addr=$(printf 0x%x $((0x10 + i)))"; i=$((i + 1))
done
timeout -s KILL 90 qemu-system-x86_64 -machine q35 -enable-kvm -cpu host,+invtsc -smp 2 -m 1G \
  -display none -monitor none -serial stdio -no-reboot -device isa-debug-exit,iobase=0xf4,iosize=4 $DRIVES \
  -kernel $KBIN -initrd $W/initramfs.cpio \
  -append "nvme.rw=PARTUUID=$UA nvme.rw=PARTUUID=$UC nvme.rw=PARTUUID=$UD nvme.rw=PARTUUID=$UE" </dev/null > $W/serial.log 2>&1 || true
tr -d '\r' < $W/serial.log | grep -E "^nvme[0-9]: (PARTUUID|no write|.*read-only|refused)|^ext4: .*read-only|^CHECK|FENCE_DONE|shutdown" || true

fail=0
grep -q FENCE_DONE $W/serial.log || { echo "guest did not finish"; fail=1; }
# every refused raw write must have been stopped at the submission-queue chokepoint
[ "$(grep -c 'nvme: refused I/O opcode 0x01' $W/serial.log)" = 12 ] && echo "guest: 12 writes refused at QueueRing::submit" || { echo "refusals not at the chokepoint"; fail=1; }
grep -q "CHECK .* FAIL" $W/serial.log && fail=1
grep -q "timed out; retired" $W/serial.log && { echo "an I/O queue was retired"; fail=1; }
[ "$(grep -c 'CHECK .* OK' $W/serial.log)" = 17 ] || { echo "expected 17 passing guest checks"; fail=1; }
[ "$(outside $W/a.img)" = "$SUM_A" ] && echo "host: A unchanged outside p2" || { echo "host: A changed outside p2"; fail=1; }
for d in b c d e; do
  eval want=\$SUM_$d; [ "$(sha $W/$d.img)" = "$want" ] && echo "host: $d unchanged" || { echo "host: $d CHANGED"; fail=1; }
done
dd if=$W/a.img of=$W/a-p2.img bs=512 skip=$P2F count=$((P2L - P2F + 1)) status=none
e2fsck -fn $W/a-p2.img >/dev/null 2>&1 && echo "host: A p2 e2fsck clean" || { echo "host: A p2 e2fsck errors"; fail=1; }
[ "$(debugfs -R 'cat /hello' $W/a-p2.img 2>/dev/null)" = granted-file ] && echo "host: A p2 holds the guest's file" || { echo "host: A p2 file missing"; fail=1; }
[ $fail = 0 ] && echo "PASS: NVMe write grant (partition fence, read-only default, GPT checks, admin/I-O allowlist)" || { echo "FAIL: see $W/serial.log"; exit 1; }
