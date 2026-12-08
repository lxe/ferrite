#!/usr/bin/env python3
"""Arch disk root + Sway desktop on ferrite, end to end in QEMU.

Boots ferrite with root= on an image from `scripts/mkrootfs.sh -i` (Bochs
framebuffer under /dev/dri/card0, USB keyboard and mouse on xHCI, user networking), then:
  1. console: gcc, cargo, python, pacman, git, curl over HTTPS
  2. `desktop`: Sway on /dev/dri/card0 + native libinput via udev; real USB keystrokes (QMP
     send-key) open a terminal and type into it, USB mouse motion and clicks
     move focus; screenshots go to build/desktop-*.png
  3. Super+Shift+E exits Sway; the text console must come back, and the
     keystrokes typed in Sway must not have reached the console shell
Usage: desktop-smoke.py IMG [KERNEL]
"""
import json, os, re, socket, subprocess, sys, tempfile, threading, time

IMG = sys.argv[1]
KERNEL = sys.argv[2] if len(sys.argv) > 2 else "target/x86_64-unknown-none/release/ferrite"
W = tempfile.mkdtemp(prefix="ferrite-desktop-")
SER, QMP = f"{W}/serial.sock", f"{W}/qmp.sock"
LOG = open("build/desktop-serial.log", "wb")
fails = []

qemu = subprocess.Popen(
    ["taskset", "-c", "0-7", "qemu-system-x86_64", "-machine", "q35", "-enable-kvm", "-cpu", "host,+invtsc",
     "-smp", "8", "-m", "8G", "-display", "none", "-vga", "std", "-no-reboot",
     "-device", "isa-debug-exit,iobase=0xf4,iosize=4",
     "-chardev", f"socket,id=s0,path={SER},server=on,wait=on", "-serial", "chardev:s0",
     "-qmp", f"unix:{QMP},server=on,wait=off",
     "-drive", f"id=root,file={IMG},format=raw,if=none,snapshot=on", "-device", "nvme,drive=root,serial=desktoptest",
     "-device", "qemu-xhci,id=xhci", "-device", "usb-kbd,bus=xhci.0", "-device", "usb-mouse,bus=xhci.0",
     "-netdev", "user,id=n0", "-device", "virtio-net-pci,netdev=n0,disable-legacy=on",
     "-kernel", KERNEL, "-append", "root=/dev/nvme0n1 nvme.rw=SERIAL=desktoptest console=tty0"],
    stdin=subprocess.DEVNULL, stdout=LOG, stderr=subprocess.STDOUT)

def connect(path):
    for _ in range(100):
        try:
            s = socket.socket(socket.AF_UNIX); s.connect(path); return s
        except OSError:
            time.sleep(0.1)
    raise SystemExit(f"cannot connect {path}")

ser = connect(SER)
buf = b""

def reader():
    """Drain the serial port all the time, so the guest never stalls on a full socket."""
    global buf
    while True:
        try:
            d = ser.recv(65536)
        except OSError:
            return
        if not d:
            return
        buf += d; LOG.write(d); LOG.flush()
threading.Thread(target=reader, daemon=True).start()

def pump():
    time.sleep(0.1)

def wait(pat, t=60):
    end = time.time() + t
    while time.time() < end:
        pump()
        m = re.search(pat.encode(), buf)
        if m:
            return m
    fails.append(f"timeout waiting for {pat!r}")
    return None

def run(cmd, marker, t=120):
    """Type a console command, wait for `marker` in its output."""
    global buf
    buf = b""
    ser.sendall(cmd.encode() + b"\r")
    return wait(marker, t)

q = connect(QMP); qf = q.makefile("rw")
def qmp(cmd, **args):
    qf.write(json.dumps({"execute": cmd, "arguments": args}) + "\n"); qf.flush()
    while True:
        r = json.loads(qf.readline())
        if "return" in r or "error" in r:
            return r
qf.readline(); qmp("qmp_capabilities")

def keys(*names, hold=80):
    qmp("send-key", keys=[{"type": "qcode", "data": n} for n in names], **{"hold-time": hold})
    time.sleep(0.15)

PLAIN = {" ": "spc", "-": "minus", ".": "dot", "/": "slash", "=": "equal", "'": "apostrophe", ";": "semicolon"}
SHIFTED = {"&": "7", ">": "dot", "<": "comma", "|": "backslash", "_": "minus", '"': "apostrophe", ":": "semicolon"}
def typ(text):
    for ch in text:
        if ch in SHIFTED: keys("shift", SHIFTED[ch])
        elif ch.isupper(): keys("shift", ch.lower())
        else: keys(PLAIN.get(ch, ch))

def mouse(dx, dy):
    qmp("input-send-event", events=[{"type": "rel", "data": {"axis": "x", "value": dx}}, {"type": "rel", "data": {"axis": "y", "value": dy}}])
    time.sleep(0.1)

def click():
    for down in (True, False):
        qmp("input-send-event", events=[{"type": "btn", "data": {"down": down, "button": "left"}}]); time.sleep(0.1)

def shot(name):
    path = os.path.abspath(f"build/desktop-{name}.ppm")
    qmp("screendump", filename=path)
    subprocess.run(["magick", path, path[:-4] + ".png"], check=False); os.unlink(path)
    return path[:-4] + ".png"

try:
    wait(r"Type 'desktop'", 60) and wait(r"[#%] ", 30)  # root or the uid-1000 login
    # 1. toolchain and network on the console
    run("printf '#include <stdio.h>\\nint main(){puts(\"GCC_OK\");}\\n' > /tmp/h.c && gcc -o /tmp/h /tmp/h.c && /tmp/h", r"GCC_OK\r?\n", 60) or fails.append("gcc")
    run("cd /tmp && cargo new -q hello && cd hello && cargo run -q 2>&1 | sed 's/^/CARGO_OK /'; cd", r"CARGO_OK Hello", 300) or fails.append("cargo")
    run("python3 -c 'import sys,sqlite3,ssl; print(\"PY_OK\", sys.version.split()[0])'", r"PY_OK 3", 60) or fails.append("python")
    run("echo PKGS $(pacman -Q | wc -l)", r"PKGS \d{3}", 60) or fails.append("pacman")
    run("curl -sI https://archlinux.org | head -1 | sed 's/^/CURL_OK /'", r"CURL_OK HTTP", 60) or fails.append("curl https")
    run("git ls-remote https://gitlab.archlinux.org/pacman/pacman.git HEAD | sed 's/^/GIT_OK /'", r"GIT_OK [0-9a-f]{40}", 90) or fails.append("git https")

    # 2. desktop
    ser.sendall(b"desktop\r")
    time.sleep(10)
    print("screenshot:", shot("1-terminal"))
    typ("echo typed-in-foot > /tmp/foot-typed"); keys("ret")
    keys("meta_l", "ret"); time.sleep(3)           # Super+Return: a second terminal, tiled
    print("screenshot:", shot("2-two-terminals"))
    mouse(150, 300); click(); time.sleep(0.5)      # the pointer starts top left: into the left terminal, click
    typ("fastfetch > /tmp/ff-typed; cat /tmp/ff-typed"); keys("ret"); time.sleep(4)
    print("screenshot:", shot("3-fastfetch"))
    keys("meta_l", "shift", "e"); time.sleep(3)    # Super+Shift+E: exit Sway
    print("screenshot:", shot("4-console-back"))

    # 3. back on the console: file typed in foot exists, nothing leaked into the console shell
    leaked = re.sub(rb"\x1b\[[0-9;?]*[a-zA-Z]", b"", buf)
    "fastfetch" in leaked.decode(errors="replace") and fails.append("keystrokes typed in Sway reached the console shell")
    run("cat /tmp/foot-typed; grep -c ferrite /tmp/ff-typed; echo AFTER_DESKTOP", r"AFTER_DESKTOP", 30)
    out = buf.decode(errors="replace")
    "typed-in-foot" in out or fails.append("typing into foot did not reach the terminal")
    re.search(r"^[1-9]\d*\r?$", out, re.M) or fails.append("fastfetch typed into the clicked terminal did not run")
    run("cat /run/user/$(id -u)/sway.log 2>/dev/null | grep -E 'libinput|ERROR' | head -5; echo LOGDONE", r"LOGDONE", 15)
    print(re.sub(r"\x1b\[[0-9;?]*[a-zA-Z]", "", buf.decode(errors="replace"))[-1500:])
finally:
    try:
        qmp("quit")
    except Exception:
        qemu.kill()
    qemu.wait(10)

print("FAIL: " + "; ".join(fails) if fails else "PASS: Arch disk root (gcc, cargo, python, pacman, curl/git HTTPS) + Sway on /dev/dri/card0 with USB keyboard and mouse")
sys.exit(1 if fails else 0)
