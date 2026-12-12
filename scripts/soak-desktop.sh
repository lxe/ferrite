#!/usr/bin/env bash
# Pre-flight 24-vCPU bare-metal-parity desktop soak gate for Ferrite OS:
#   - Boots the real p5 rootfs image (-snapshot, read-only to host disk)
#   - Uses --features lockdep (runtime lock-order DAG, might_sleep, might_fault)
#   - Uses 24 vCPUs + `-kvm-pv-ipi` + `-overcommit cpu-pm=on` + `ferrite.hybrid=16`
#     so QEMU exercises the REAL bare-metal x2APIC ICR IPI path (`wrmsr(0x830)`),
#     REAL `MONITOR`/`MWAIT` (`mwait=true`), and hybrid 16 P-core / 8 E-core
#     scheduling topology!
#   - Attaches `qemu-xhci` + USB HID keyboard/mouse + `intel-hda` so USB/HID/HDA
#     interrupts run concurrently under `--features lockdep`.
#   - Runs a 15s idle warmup past WATCHDOG_TIMEOUT_NS, then a 24-thread burst,
#     then labwc + foot + agy CLI + helium-ferrite + concurrent HTTP/VFS/MM
#     stress for SOAK_SECS (default 45s).
#   - Fails immediately on ANY kernel panic, lockdep violation, BUG: message,
#     watchdog strike warning, or hung workload.
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

PART="${FERRITE_PART:-/dev/disk/by-partuuid/12c846f4-8c10-4f93-be6c-aff62ff5e0a6}"
SMPS="${SOAK_SMP:-24}"
MEM="${SOAK_MEM:-6G}"
SOAK_SECS="${SOAK_SECS:-45}"
LOG="build/soak-desktop.log"
mkdir -p build

if [ ! -b "$PART" ]; then
  echo "[soak-desktop] ERROR: rootfs partition $PART not found"
  exit 1
fi

echo "[soak-desktop] Building kernel with --features lockdep..."
cargo build -q -p ferrite --features lockdep

echo "[soak-desktop] Booting p5 (-snapshot) on ${SMPS} vCPUs (-kvm-pv-ipi, real x2APIC ICR) + lockdep for ${SOAK_SECS}s..."
python3 - "$PART" "$SMPS" "$MEM" "$SOAK_SECS" "$LOG" << 'PY'
import base64, os, select, subprocess, sys, time

part, smps, mem, soak_secs, log_path = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4]), sys.argv[5]

soak_script = f"""#!/bin/sh
set +e
export XDG_RUNTIME_DIR=/run/user/1000 WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman
mkdir -p -m 700 "$XDG_RUNTIME_DIR"
labwc -C /etc/xdg/labwc >/tmp/soak-labwc.log 2>&1 &
LPID=$!
# Let idle CPUs sit parked past the 12 s WATCHDOG_TIMEOUT_NS before unleashing
# a 24-CPU burst (reproduces bare-metal E-cores idling until agy/Helium launch).
sleep 15
export WAYLAND_DISPLAY=$(ls "$XDG_RUNTIME_DIR"/wayland-* 2>/dev/null | head -1 | xargs -r basename)
echo "SOAK_WAYLAND=$WAYLAND_DISPLAY"

# 1. Launch foot terminal + Helium (Chromium) with two HTTPS tabs to hammer
#    24-CPU SMP TLB shootdowns + Wayland SHM + threads + net
foot -e sh -c 'sleep 40' >/tmp/soak-foot.log 2>&1 &
FPID=$!
helium-ferrite https://example.com https://fast.com >/tmp/soak-helium.log 2>&1 &
HPID=$!

# 2. Launch Antigravity CLI check + version/help/models in parallel
(agy --version >/dev/null 2>&1; agy login --status >/tmp/soak-agy.log 2>&1; agy models >/dev/null 2>&1; echo "SOAK_AGY_RC=$?") &
APID=$!

# 3. Launch concurrent network + VFS + /proc pressure loop across 24 CPUs
(
  END=$(( $(date +%s) + {soak_secs} ))
  ITERS=0
  while [ "$(date +%s)" -lt "$END" ]; do
    curl -sS --max-time 5 -o /dev/null https://example.com &
    find /usr/bin /etc -maxdepth 2 >/dev/null 2>&1 &
    cat /proc/timer_list >/dev/null 2>&1
    cat /proc/stat >/dev/null 2>&1
    wait
    ITERS=$((ITERS + 1))
  done
  echo "SOAK_LOOP_ITERS=$ITERS"
) &
WPID=$!

# 4. Launch a 16-thread C madvise/mmap/mprotect/membarrier storm concurrently with Helium!
cat > /tmp/soak_mm.c << 'CEOF'
#define _GNU_SOURCE
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <unistd.h>
static atomic_int stop = 0;
static atomic_long ops = 0;
static void *w(void *arg) {{
    int id = (int)(intptr_t)arg;
    size_t sz = 32 * 4096;
    while (!atomic_load(&stop)) {{
        char *p = mmap(NULL, sz, PROT_READ|PROT_WRITE, MAP_PRIVATE|MAP_ANONYMOUS, -1, 0);
        if (p == MAP_FAILED) break;
        for (size_t i = 0; i < sz; i += 4096) p[i] = (char)id;
        madvise(p, sz, MADV_DONTNEED);
        if ((id & 3) == 0) syscall(SYS_membarrier, 0x08, 0);
        mprotect(p, 4096, PROT_READ);
        munmap(p, sz);
        atomic_fetch_add(&ops, 1);
    }}
    return NULL;
}}
int main(void) {{
    syscall(SYS_membarrier, 0x10, 0);
    // Brief 24-thread burst wakes all 24 CPUs simultaneously after the 15s idle warmup
    // without starving labwc/helium/curl on a 24-vCPU VM for the full 45s soak.
    pthread_t burst[24];
    for (int i = 0; i < 24; i++) pthread_create(&burst[i], NULL, w, (void*)(intptr_t)i);
    sleep(2);
    atomic_store(&stop, 1);
    for (int i = 0; i < 24; i++) pthread_join(burst[i], NULL);
    atomic_store(&stop, 0);
    pthread_t t[16];
    for (int i = 0; i < 16; i++) pthread_create(&t[i], NULL, w, (void*)(intptr_t)i);
    sleep({soak_secs});
    atomic_store(&stop, 1);
    for (int i = 0; i < 16; i++) pthread_join(t[i], NULL);
    printf("SOAK_MM_OPS=%ld\\n", atomic_load(&ops));
    return 0;
}}
CEOF
gcc -O2 -pthread -o /tmp/soak_mm /tmp/soak_mm.c && /tmp/soak_mm &
MPID=$!

wait "$APID" "$WPID" "$MPID"
echo "SOAK_HELIUM_ALIVE=$(kill -0 "$HPID" 2>/dev/null && echo YES || echo NO)"
echo "SOAK_LABWC_ALIVE=$(kill -0 "$LPID" 2>/dev/null && echo YES || echo NO)"
kill "$FPID" "$HPID" "$LPID" 2>/dev/null || true
sleep 1
printf 'SOAK_%s\\n' 'DONE_OK'
"""
b64 = base64.b64encode(soak_script.encode()).decode()

cmd = [
    "sudo", "qemu-system-x86_64",
    "-machine", "q35",
    "-enable-kvm", "-cpu", "host,+invtsc,-kvm-pv-ipi",
    "-overcommit", "cpu-pm=on",
    "-smp", smps, "-m", mem,
    "-display", "none", "-monitor", "none",
    "-serial", "stdio", "-no-reboot",
    "-netdev", "user,id=n0",
    "-device", "virtio-net-pci,netdev=n0,disable-legacy=on",
    "-device", "qemu-xhci,id=xhci",
    "-device", "usb-kbd,bus=xhci.0",
    "-device", "usb-mouse,bus=xhci.0",
    "-audiodev", "none,id=snd0",
    "-device", "intel-hda",
    "-device", "hda-output,audiodev=snd0",
    "-drive", f"id=d0,file={part},format=raw,if=none,snapshot=on",
    "-device", "nvme,drive=d0,serial=ferritesoak",
    "-kernel", "target/x86_64-unknown-none/debug/ferrite",
    "-append", "console=ttyS0 ip=dhcp root=/dev/nvme0n1 nvme.rw=SERIAL=ferritesoak ferrite.hybrid=16",
]

p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
fd = p.stdout.fileno()
os.set_blocking(fd, False)

buf = b""
stage = 0
t0 = time.time()
deadline = t0 + soak_secs + 90
failed = False

def send_paced(s: str):
    data = s.encode()
    for i in range(0, len(data), 48):
        p.stdin.write(data[i:i+48])
        p.stdin.flush()
        time.sleep(0.015)

try:
    while time.time() < deadline:
        r, _, _ = select.select([fd], [], [], 0.5)
        if r:
            try:
                chunk = os.read(fd, 65536)
            except BlockingIOError:
                chunk = b""
            if not chunk:
                break
            buf += chunk
            text = chunk.decode("utf-8", errors="replace").replace("\r", "")
            print(text, end="", flush=True)
            if b"KERNEL PANIC" in buf or b"BUG:" in buf:
                failed = True
                time.sleep(2.0)
                try:
                    rest = os.read(fd, 65536)
                    if rest:
                        buf += rest
                        print(rest.decode("utf-8", errors="replace").replace("\r", ""), end="", flush=True)
                except BlockingIOError:
                    pass
                break
        if stage == 0 and (b"lxe@ferrite" in buf or (time.time() - t0 > 8.0 and b"USERSPACE" in buf)):
            stage = 1
            # Chunk base64 into short lines so the 16550 UART FIFO never overflows
            lines = ["cat > /tmp/soak.b64 << 'EOF'"]
            for i in range(0, len(b64), 60):
                lines.append(b64[i:i+60])
            lines.append("EOF")
            lines.append("base64 -d /tmp/soak.b64 > /tmp/soak.sh && sh /tmp/soak.sh")
            send_paced("\n".join(lines) + "\n")
        if b"SOAK_DONE_OK" in buf:
            break
finally:
    p.terminate()
    try:
        p.wait(timeout=3)
    except subprocess.TimeoutExpired:
        p.kill()

with open(log_path, "wb") as f:
    f.write(buf)

if failed or b"KERNEL PANIC" in buf or b"BUG:" in buf or b"ferrite: watchdog:" in buf:
    print(f"\n[soak-desktop] FAIL: kernel panic, BUG, or watchdog stall detected! Full log: {log_path}")
    sys.exit(1)
if b"16 P-core, 8 E-core, 0 uniform, mwait=true" not in buf:
    print(f"\n[soak-desktop] FAIL: bare-metal hybrid+mwait parity did not activate! Full log: {log_path}")
    sys.exit(1)
if b"SOAK_DONE_OK" not in buf or b"SOAK_HELIUM_ALIVE=YES" not in buf or b"SOAK_LABWC_ALIVE=YES" not in buf:
    print(f"\n[soak-desktop] FAIL: soak did not complete cleanly! Full log: {log_path}")
    sys.exit(1)
print(f"\n[soak-desktop] PASS ({smps} vCPUs, 16P/8E hybrid, mwait=true, -kvm-pv-ipi, xhci+hda, --features lockdep, {soak_secs}s)")
PY
