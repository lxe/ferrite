#!/bin/sh
# End-to-end ext4 JBD2 journaling + crash-recovery smoke test under QEMU NVMe:
#   1. Live R/W mount of `mkfs.ext4 -O has_journal,^metadata_csum`: file/dir/
#      symlink/truncate/unlink writes, clean shutdown, verified by host `e2fsck -fn`.
#   2. Simulated power-loss crash injection into the real JBD2 journal (inode 8):
#      - Tx 1 (committed): modifies target file data block (with 0xC03B3998 magic
#        escaped via JBD2_FLAG_ESCAPE) + a second block B_revoked.
#      - Tx 2 (committed): contains a JBD2_REVOKE_BLOCK revoking B_revoked.
#      - Tx 3 (uncommitted tail, NO commit block): tries to overwrite sentinel block.
#      Ferrite mounts the dirty image, replays Tx 1..2, honors REVOKE, discards
#      Tx 3, clears INCOMPAT_RECOVER, and host `e2fsck -fn` passes with 0 errors.
set -e
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$HOME/.forge/bin:$PATH"

W=build/ext4-jbd2-smoke
rm -rf "$W"
mkdir -p "$W"

if [ -n "${RELEASE:-}" ]; then
  cargo build -q --release --manifest-path kernel/Cargo.toml
  KBIN=target/x86_64-unknown-none/release/ferrite
else
  cargo build -q --manifest-path kernel/Cargo.toml
  KBIN=target/x86_64-unknown-none/debug/ferrite
fi

IMG="$W/disk.img"
truncate -s 64M "$IMG"
mkfs.ext4 -q -F -b 4096 -O has_journal,^metadata_csum "$IMG"

build_initrd() {
  local name="$1" script="$2"
  local root="$W/root-$name"
  rm -rf "$root"
  mkdir -p "$root"/bin "$root"/proc "$root"/dev "$root"/mnt "$root"/tmp
  cp /usr/bin/busybox "$root"/bin/busybox
  for a in sh mount umount mkdir touch rm rmdir mv ln readlink cat echo dd sync poweroff ls cmp hexdump od head tr grep; do
    ln -sf /bin/busybox "$root/bin/$a"
  done
  printf '%s\n' "$script" > "$root"/init
  chmod +x "$root"/init
  (cd "$root" && find . | sort | cpio -o -H newc -R 0:0 --quiet) > "$W/$name.cpio"
}

run_vm() {
  local name="$1"
  timeout -s KILL 45 qemu-system-x86_64 \
    -machine q35 -enable-kvm -cpu host,+invtsc -smp 2 -m 512M \
    -display none -monitor none -serial stdio -no-reboot \
    -device isa-debug-exit,iobase=0xf4,iosize=4 \
    -drive id=d0,file="$IMG",format=raw,if=none \
    -device nvme,drive=d0,serial=jbd2test \
    -kernel "$KBIN" -initrd "$W/$name.cpio" \
    -append "nvme.rw=SERIAL=jbd2test" </dev/null > "$W/$name.log" 2>&1 || true
  tr -d '\r' < "$W/$name.log" > "$W/$name.clean"
}

# ---- Phase 1: live JBD2 read-write workload ----
build_initrd phase1 '#!/bin/sh
export PATH=/bin
mount -t proc proc /proc
ok()  { echo "CHECK $1 OK"; }
bad() { echo "CHECK $1 FAIL"; }

mount -t ext4 /dev/nvme0n1 /mnt || { bad "mount"; poweroff -f; }
mkdir /mnt/sub
echo "hello-jbd2" > /mnt/sub/file1
dd if=/dev/zero of=/mnt/sub/big bs=4096 count=32 2>/dev/null
echo "sentinel-orig" > /mnt/sentinel
echo "revoked-keep" > /mnt/revoked
echo "magic-before" > /mnt/magic
ln -s sub/file1 /mnt/fastlink
ln -s /a/very/long/symlink/target/path/that/exceeds/sixty/bytes/for/slow/ext4/symlink /mnt/slowlink
rm /mnt/sub/big
echo "temp" > /mnt/tmpdel && rm /mnt/tmpdel
mkdir /mnt/emptydir && rmdir /mnt/emptydir
# Test rename (same-dir, atomic replace, cross-dir file & directory) and hardlink
echo "v1" > /mnt/ren_a
mv /mnt/ren_a /mnt/ren_b
echo "v2" > /mnt/ren_tmp
mv /mnt/ren_tmp /mnt/ren_b
[ "$(cat /mnt/ren_b)" = "v2" ] && ok "rename-replace" || bad "rename-replace"
ln /mnt/ren_b /mnt/ren_hard
rm /mnt/ren_b
[ "$(cat /mnt/ren_hard)" = "v2" ] && ok "hardlink" || bad "hardlink"
mkdir /mnt/d1 /mnt/d2 /mnt/d1/child
echo "inside" > /mnt/d1/child/f
mv /mnt/d1/child /mnt/d2/moved
[ "$(cat /mnt/d2/moved/f)" = "inside" ] && ok "rename-dir-xdir" || bad "rename-dir-xdir"
[ "$(cat /mnt/sub/file1)" = "hello-jbd2" ] && ok "readback" || bad "readback"
[ "$(readlink /mnt/fastlink)" = "sub/file1" ] && ok "fastlink" || bad "fastlink"
sync
umount /mnt
echo PHASE1_DONE
poweroff -f'

run_vm phase1
echo "=== PHASE 1: LIVE JBD2 R/W ==="
grep -E "^ext4:|^CHECK |^PHASE1_DONE|^nvme0:" "$W/phase1.clean" || true
if ! grep -q "^PHASE1_DONE$" "$W/phase1.clean" || grep -q " FAIL$" "$W/phase1.clean" || ! grep -q "jbd2 journal enabled" "$W/phase1.clean"; then
  echo "PHASE 1 FAILED"
  tail -n 40 "$W/phase1.clean"
  exit 1
fi

echo "=== HOST e2fsck AFTER PHASE 1 ==="
e2fsck -fn "$IMG"

# ---- Phase 2: inject real dirty JBD2 journal (committed+escape, revoke, uncommitted tail) ----
python3 - "$IMG" <<'PYEOF'
import struct, subprocess, sys

img = sys.argv[1]
BS = 4096
JBD2_MAGIC = 0xC03B3998

def blocks_of(spec):
    out = subprocess.check_output(["debugfs", "-R", f"blocks {spec}", img], text=True).strip()
    return [int(x) for x in out.split()]

jblks = blocks_of("<8>")
blk_magic = blocks_of("/magic")[0]
blk_revoked = blocks_of("/revoked")[0]
blk_sentinel = blocks_of("/sentinel")[0]
print(f"INJECT: journal_len={len(jblks)} magic_blk={blk_magic} revoked_blk={blk_revoked} sentinel_blk={blk_sentinel}")

with open(img, "r+b") as f:
    # Read journal superblock (jblk 0)
    f.seek(jblks[0] * BS)
    jsb = bytearray(f.read(BS))
    magic, btype, _, jbs, maxlen, first, seq, start = struct.unpack(">8I", jsb[:32])
    assert magic == JBD2_MAGIC and jbs == BS
    uuid = bytes(jsb[48:64])
    incompat = struct.unpack(">I", jsb[40:44])[0]
    incompat |= 0x01  # JBD2_FEATURE_INCOMPAT_REVOKE
    struct.pack_into(">I", jsb, 40, incompat)
    is_64 = (incompat & 0x02) != 0

    # Set EXT4_INCOMPAT_RECOVER (0x4) in ext4 superblock
    f.seek(1024 + 96)
    ext_incompat = struct.unpack("<I", f.read(4))[0]
    f.seek(1024 + 96)
    f.write(struct.pack("<I", ext_incompat | 0x4))

    def put_tag(buf, off, fs_blk, flags, with_uuid):
        struct.pack_into(">IHH", buf, off, fs_blk & 0xffffffff, 0, flags)
        off += 8
        if is_64:
            struct.pack_into(">I", buf, off, fs_blk >> 32)
            off += 4
        if with_uuid:
            buf[off:off+16] = uuid
            off += 16
        return off

    cur = first
    def write_jblk(idx, data):
        f.seek(jblks[idx] * BS)
        f.write(data)

    # Set s_start = first, s_sequence = seq in journal SB
    struct.pack_into(">II", jsb, 24, seq, first)
    write_jblk(0, jsb)

    # --- Tx 1 (seq): COMMITTED ---
    # Tag 0: blk_magic -> starts with JBD2_MAGIC bytes (0xC03B3998) + "RECOVERED_MAGIC\n" (escaped!)
    # Tag 1: blk_revoked -> "SHOULD_BE_REVOKED\n" (will be revoked by Tx 2!)
    desc1 = bytearray(BS)
    struct.pack_into(">III", desc1, 0, JBD2_MAGIC, 1, seq)
    o = put_tag(desc1, 12, blk_magic, 0x01, True)           # ESCAPE, !SAME_UUID
    o = put_tag(desc1, o, blk_revoked, 0x02 | 0x08, False)  # SAME_UUID | LAST_TAG
    write_jblk(cur, desc1); cur += 1

    # Escaped payload: first 4 bytes zeroed in journal (restored to 0xC03B3998 on replay!)
    data_magic = bytearray(BS)
    data_magic[4:20] = b"RECOVERED_MAGIC\n"
    write_jblk(cur, data_magic); cur += 1

    data_rev = bytearray(BS)
    data_rev[0:18] = b"SHOULD_BE_REVOKED\n"
    write_jblk(cur, data_rev); cur += 1

    commit1 = bytearray(BS)
    struct.pack_into(">III", commit1, 0, JBD2_MAGIC, 2, seq)
    write_jblk(cur, commit1); cur += 1

    # --- Tx 2 (seq+1): COMMITTED REVOKE for blk_revoked ---
    rev2 = bytearray(BS)
    struct.pack_into(">III", rev2, 0, JBD2_MAGIC, 5, seq + 1)
    if is_64:
        struct.pack_into(">I", rev2, 12, 16 + 8)
        struct.pack_into(">Q", rev2, 16, blk_revoked)
    else:
        struct.pack_into(">I", rev2, 12, 16 + 4)
        struct.pack_into(">I", rev2, 16, blk_revoked)
    write_jblk(cur, rev2); cur += 1

    commit2 = bytearray(BS)
    struct.pack_into(">III", commit2, 0, JBD2_MAGIC, 2, seq + 1)
    write_jblk(cur, commit2); cur += 1

    # --- Tx 3 (seq+2): UNCOMMITTED CRASH TAIL (NO COMMIT BLOCK!) ---
    desc3 = bytearray(BS)
    struct.pack_into(">III", desc3, 0, JBD2_MAGIC, 1, seq + 2)
    put_tag(desc3, 12, blk_sentinel, 0x08, True)
    write_jblk(cur, desc3); cur += 1

    data_sent = bytearray(BS)
    data_sent[0:18] = b"CORRUPTED_BY_TAIL\n"
    write_jblk(cur, data_sent); cur += 1
    # Intentionally leave next block zeroed (no commit block for Tx 3!)
    write_jblk(cur, bytearray(BS))
    f.flush()
PYEOF

build_initrd phase2 '#!/bin/sh
export PATH=/bin
mount -t proc proc /proc
ok()  { echo "CHECK $1 OK"; }
bad() { echo "CHECK $1 FAIL"; }

mount -t ext4 /dev/nvme0n1 /mnt || { bad "mount"; poweroff -f; }

# 1. Tx 1 committed + escaped magic bytes restored (c0 3b 39 98) + payload
HEX=$(dd if=/mnt/magic bs=4 count=1 2>/dev/null | od -An -tx1 | tr -d " \n")
echo "MAGIC_HEX=$HEX"
[ "$HEX" = "c03b3998" ] && ok "escape-magic" || bad "escape-magic"

# 2. Tx 2 revoked blk_revoked -> original content preserved
REV=$(cat /mnt/revoked)
echo "REVOKED_CONTENT=$REV"
[ "$REV" = "revoked-keep" ] && ok "revoke-honored" || bad "revoke-honored"

# 3. Tx 3 uncommitted tail discarded -> sentinel untouched
SENT=$(cat /mnt/sentinel)
echo "SENTINEL_CONTENT=$SENT"
[ "$SENT" = "sentinel-orig" ] && ok "uncommitted-discarded" || bad "uncommitted-discarded"

# 4. Still writable after recovery!
echo "post-recovery-write" > /mnt/after
[ "$(cat /mnt/after)" = "post-recovery-write" ] && ok "post-recovery-rw" || bad "post-recovery-rw"

sync
umount /mnt
echo PHASE2_DONE
poweroff -f'

run_vm phase2
echo "=== PHASE 2: JBD2 CRASH RECOVERY ==="
grep -E "^ext4:|^CHECK |^PHASE2_DONE|^MAGIC_HEX=|^REVOKED_CONTENT=|^SENTINEL_CONTENT=" "$W/phase2.clean" || true
if ! grep -q "^PHASE2_DONE$" "$W/phase2.clean" || grep -q " FAIL$" "$W/phase2.clean" || ! grep -q "jbd2 recovered 2 tx(s)" "$W/phase2.clean"; then
  echo "PHASE 2 FAILED"
  tail -n 40 "$W/phase2.clean"
  exit 1
fi

echo "=== HOST e2fsck AFTER PHASE 2 ==="
e2fsck -fn "$IMG"

echo "ALL EXT4 JBD2 JOURNALING + RECOVERY TESTS PASSED"
