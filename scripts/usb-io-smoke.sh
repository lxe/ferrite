#!/bin/sh
# End-to-end IO/USB verification on Ferrite:
#   1) xHCI 1.1 (qemu-xhci) + stock Arch `lsusb` (Root Hub + USB Kbd + Mouse + Mass Storage)
#   2) USB HID Keyboard + Mouse -> Linux evdev (/dev/input/event0, event1) -> stock Arch `evtest`
#      with live QMP-injected keystrokes and mouse movement/clicks
#   3) USB Mass Storage (BOT + SCSI) -> /dev/sda read & write bit-for-bit sha256 verified against host image
set -e
cd "$(dirname "$0")/.."

KERNEL=${FERRITE:-target/x86_64-unknown-none/debug/ferrite}
cargo build -q

ROOT=$(mktemp -d /tmp/ferrite-usbio.XXXXXX)
DISK=/tmp/ferrite-usb-disk.img
QMP=/tmp/ferrite-usb-qmp.sock
LOG=/tmp/ferrite-usb-smoke.log
CPIO=build/usb-io-smoke.cpio
mkdir -p build
trap 'rm -rf "$ROOT" "$QMP"' EXIT

mkdir -p "$ROOT"/bin "$ROOT"/usr/bin "$ROOT"/usr/lib "$ROOT"/lib "$ROOT"/lib64 \
         "$ROOT"/etc/udev "$ROOT"/proc "$ROOT"/sys "$ROOT"/dev "$ROOT"/tmp
cp /usr/bin/busybox "$ROOT"/bin/busybox
for a in sh ls cat dd sha256sum head grep awk sleep mount poweroff wc hexdump; do
    ln -sf /bin/busybox "$ROOT/bin/$a"
done

cp -a /lib64/ld-linux-x86-64.so.2 "$ROOT"/lib64/
add_libs() {
    ldd "$1" 2>/dev/null | awk '/=> \//{print $3}' | while read -r l; do
        b=$(basename "$l")
        [ -e "$ROOT/usr/lib/$b" ] || cp -L "$l" "$ROOT/usr/lib/$b"
    done
}
for b in /usr/bin/lsusb /usr/bin/evtest; do
    cp -L "$b" "$ROOT/usr/bin/"
    add_libs "$b"
done
for l in "$ROOT"/usr/lib/*.so*; do
    b=$(basename "$l")
    [ -e "$ROOT/lib/$b" ] || ln -s "../usr/lib/$b" "$ROOT/lib/$b"
done
[ -f /etc/udev/hwdb.bin ] && cp -L /etc/udev/hwdb.bin "$ROOT/etc/udev/hwdb.bin" || true

# Create 8 MiB USB backing disk: first 1 MiB random, offset 4 MiB zeroed for guest write-back test
dd if=/dev/urandom of="$DISK" bs=1M count=1 status=none
dd if=/dev/zero of="$DISK" bs=1M seek=1 count=7 status=none
HOST_READ_SHA=$(dd if="$DISK" bs=1M count=1 status=none | sha256sum | awk '{print $1}')

# Known pattern to write from guest at 4 MiB
dd if=/dev/urandom of="$ROOT/tmp/write_pat.bin" bs=64K count=8 status=none
HOST_WRITE_SHA=$(sha256sum "$ROOT/tmp/write_pat.bin" | awk '{print $1}')

cat > "$ROOT/init" <<'INIT'
#!/bin/sh
export PATH=/usr/bin:/bin
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mount -t proc proc /proc
mount -t sysfs sysfs /sys

# Wait for async USB 2.0 debounce + hub/device enumeration (usb_worker)
for _i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
    [ -e /dev/sda ] && [ -e /dev/input/event0 ] && [ -e /dev/input/event1 ] && break
    sleep 0.2
done

echo "=== 1. LSUSB ==="
lsusb
echo "=== 2. /dev/input & /dev/sda ==="
ls -la /dev/input /dev/sda /dev/bus/usb/001 2>&1 || true

echo "=== 3. USB MASS STORAGE READ/WRITE ==="
GUEST_READ_SHA=$(dd if=/dev/sda bs=65536 count=16 2>/dev/null | sha256sum | awk '{print $1}')
echo "GUEST_READ_SHA=$GUEST_READ_SHA"
dd if=/tmp/write_pat.bin of=/dev/sda bs=65536 seek=64 count=8 2>/dev/null
GUEST_VERIFY_SHA=$(dd if=/dev/sda bs=65536 skip=64 count=8 2>/dev/null | sha256sum | awk '{print $1}')
echo "GUEST_VERIFY_SHA=$GUEST_VERIFY_SHA"

echo "=== 4. EVTEST READY ==="
evtest /dev/input/event0 > /tmp/ev0.log 2>&1 &
EV0=$!
evtest /dev/input/event1 > /tmp/ev1.log 2>&1 &
EV1=$!
sleep 2.2
kill $EV0 $EV1 2>/dev/null || true
wait $EV0 $EV1 2>/dev/null || true
echo "--- evtest event0 (USB Keyboard) ---"
cat /tmp/ev0.log
echo "--- evtest event1 (USB Mouse) ---"
cat /tmp/ev1.log
echo "=== USB_IO_DONE ==="
poweroff -f
INIT
chmod +x "$ROOT/init"
(cd "$ROOT" && find . | cpio -o -H newc --quiet) > "$CPIO"

rm -f "$QMP" "$LOG"
timeout -s KILL 30 taskset -c 8-15 qemu-system-x86_64 \
    -machine q35 -enable-kvm -cpu host,+invtsc -smp 2 -m 512M \
    -display none -serial file:"$LOG" -no-reboot \
    -qmp unix:"$QMP",server,nowait \
    -device qemu-xhci,id=xhci \
    -device usb-kbd,bus=xhci.0 \
    -device usb-mouse,bus=xhci.0 \
    -drive file="$DISK",if=none,format=raw,id=usbdisk \
    -device usb-storage,bus=xhci.0,drive=usbdisk \
    -kernel "$KERNEL" -initrd "$CPIO" </dev/null &
QPID=$!

# Wait for EVTEST READY, then inject live USB keyboard + mouse events via QMP!
python3 - "$QMP" "$LOG" <<'PY'
import json, socket, sys, time
qmp_path, log_path = sys.argv[1], sys.argv[2]
deadline = time.time() + 20
while time.time() < deadline:
    try:
        if "EVTEST READY" in open(log_path, errors="ignore").read():
            break
    except FileNotFoundError:
        pass
    time.sleep(0.05)
time.sleep(0.35)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(qmp_path)
s.recv(4096)
def cmd(obj):
    s.sendall((json.dumps(obj) + "\n").encode())
    return s.recv(4096)
cmd({"execute": "qmp_capabilities"})
# Inject real USB keystrokes: f, e, r, ret
for k in ["f", "e", "r", "ret"]:
    cmd({"execute": "send-key", "arguments": {"keys": [{"type": "qcode", "data": k}], "hold-time": 30}})
    time.sleep(0.08)
# Inject real USB mouse movement (+42, -17) and left click
cmd({"execute": "input-send-event", "arguments": {"events": [
    {"type": "rel", "data": {"axis": "x", "value": 42}},
    {"type": "rel", "data": {"axis": "y", "value": -17}},
]}})
time.sleep(0.08)
cmd({"execute": "input-send-event", "arguments": {"events": [
    {"type": "btn", "data": {"down": True, "button": "left"}},
]}})
time.sleep(0.06)
cmd({"execute": "input-send-event", "arguments": {"events": [
    {"type": "btn", "data": {"down": False, "button": "left"}},
]}})
s.close()
PY

wait $QPID || true
cat "$LOG"

HOST_POST_SHA=$(dd if="$DISK" bs=65536 skip=64 count=8 status=none | sha256sum | awk '{print $1}')
echo "=== HOST VERIFICATION ==="
echo "Expected READ  SHA: $HOST_READ_SHA"
echo "Expected WRITE SHA: $HOST_WRITE_SHA"
echo "Host disk @4M  SHA: $HOST_POST_SHA"

grep -q "GUEST_READ_SHA=$HOST_READ_SHA" "$LOG" || { echo "FAIL: USB READ SHA MISMATCH"; exit 1; }
grep -q "GUEST_VERIFY_SHA=$HOST_WRITE_SHA" "$LOG" || { echo "FAIL: USB GUEST VERIFY SHA MISMATCH"; exit 1; }
[ "$HOST_POST_SHA" = "$HOST_WRITE_SHA" ] || { echo "FAIL: HOST DISK WRITE SHA MISMATCH"; exit 1; }
grep -q "KEY_F" "$LOG" || { echo "FAIL: USB KEYBOARD KEY_F NOT RECEIVED"; exit 1; }
grep -q "KEY_ENTER" "$LOG" || { echo "FAIL: USB KEYBOARD KEY_ENTER NOT RECEIVED"; exit 1; }
grep -q "REL_X.*value 42" "$LOG" || { echo "FAIL: USB MOUSE REL_X NOT RECEIVED"; exit 1; }
grep -q "BTN_LEFT.*value 1" "$LOG" || { echo "FAIL: USB MOUSE BTN_LEFT NOT RECEIVED"; exit 1; }
grep -q "Bus 001 Device 002" "$LOG" || { echo "FAIL: lsusb DID NOT LIST USB DEVICES"; exit 1; }
echo "ALL IO/USB SMOKE CHECKS PASS!"
