#!/usr/bin/env python3
"""Arch disk root + labwc desktop on ferrite, end to end in QEMU.

Boots ferrite with root= on an image from `ferrite-userland/rootfs/mkrootfs.sh` (Bochs
framebuffer under /dev/dri/card0, USB keyboard and mouse on xHCI, user networking), then:
  1. console: gcc, cargo, python, pacman, git, curl over HTTPS
  2. `desktop`: labwc on /dev/dri/card0 + native libinput via udev; real USB keystrokes (QMP
     send-key) open a terminal and type into it, USB mouse motion and clicks
     move focus; screenshots go to build/desktop-*.png
  3. Super+Shift+E exits labwc; the text console must come back, and the
     keystrokes typed in labwc must not have reached the console shell
  4. repeat as uid 1000 with supplementary video and input groups; require
     actual udev-managed 0660 root:video/input nodes and prove GUI input works
     without root privileges. A missing test account is created in the guest
     snapshot, so the input image is never modified.
Usage: desktop-smoke.py IMG [KERNEL]
       desktop-smoke.py --autostart IMG [KERNEL]
The optional autostart test expects an image with a UID-1000 login account
already in video/input; it boots with ferrite.desktop and tests the GUI and
the login shell after exiting labwc.
"""
import argparse, json, os, re, socket, subprocess, sys, tempfile, threading, time

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("image")
parser.add_argument("kernel", nargs="?", default="target/x86_64-unknown-none/release/ferrite")
parser.add_argument("--autostart", action="store_true", help="test ferrite.desktop on a preconfigured UID-1000 image")
args = parser.parse_args()
IMG, KERNEL = args.image, args.kernel
CMDLINE = "root=/dev/nvme0n1 nvme.rw=SERIAL=desktoptest console=tty0"
if args.autostart:
    CMDLINE += " ferrite.desktop"
workspace = tempfile.TemporaryDirectory(prefix="ferrite-desktop-")
W = workspace.name
SER, QMP = f"{W}/serial.sock", f"{W}/qmp.sock"
os.makedirs("build", exist_ok=True)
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
     "-kernel", KERNEL, "-append", CMDLINE],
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
reader_thread = threading.Thread(target=reader, daemon=True)
reader_thread.start()

def pump():
    time.sleep(0.1)

def terminal_text(data):
    # Shells can bracket output with CSI and OSC terminal metadata; remove
    # those sequences and CRs so markers cannot be mistaken for echoed input.
    return re.sub(rb"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[[0-?]*[ -/]*[@-~]", b"", data).replace(b"\r", b"")

def wait(pat, t=60):
    end = time.time() + t
    while time.time() < end:
        pump()
        m = re.search(pat.encode(), terminal_text(buf), re.M)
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

def require(cmd, marker, t=30):
    match = run(cmd, marker, t)
    if not match:
        raise RuntimeError(f"required guest check failed: {cmd}")
    return match

def login_uid():
    return int(require("printf 'LOGIN_UID=%s\\n' $(id -u)", r"^LOGIN_UID=(\d+)\r*$").group(1))

def check_nonroot_devices():
    # Membership must be supplementary: a primary video or input GID would
    # let the test pass even if the kernel ignored supplementary groups.
    require(
        "test $(id -u) = 1000 && "
        "test $(id -gn) != video && test $(id -gn) != input && "
        "id -Gn | grep -qw video && id -Gn | grep -qw input && "
        "printf 'CI_%s\\n' GROUPS", r"^CI_GROUPS\r*$")
    require(
        "test $(stat -c '%a:%u:%G' /dev/dri/card0) = 660:0:video && "
        "test -r /run/udev/data/c$(stat -c '%Hr:%Lr' /dev/dri/card0) && "
        "test -r /dev/dri/card0 && test -w /dev/dri/card0 && "
        "printf 'CI_%s\\n' DRM", r"^CI_DRM\r*$")
    require(
        "sh -c 'set -- /dev/input/event*; test $# -ge 2 || exit 1; "
        "for d do test $(stat -c %a:%u:%G \"$d\") = 660:0:input && "
        "test -r /run/udev/data/c$(stat -c %Hr:%Lr \"$d\") && "
        "test -r \"$d\" && test -w \"$d\" || exit 1; done' && "
        "printf 'CI_%s\\n' INPUT", r"^CI_INPUT\r*$")
    print("PASS: uid 1000, supplementary video/input, udev 0660 DRM and input devices", flush=True)

def exercise_desktop(uid, autostart=False):
    global buf
    prefix = "autostart-" if autostart else ("" if uid == 0 else "nonroot-")
    files = f"/tmp/foot-typed-{uid} /tmp/ff-typed-{uid} /tmp/uid-typed-{uid}"
    if autostart:
        # /tmp is fresh at boot. No serial shell is running until Sway exits.
        if not wait(r"drm: mode set", 60):
            raise RuntimeError("automatic labwc startup never set a DRM mode")
    else:
        require(f"rm -f {files} && printf 'CI_%s\\n' CLEAN", r"^CI_CLEAN\r*$")
        ser.sendall(b"desktop\r")
    buf = b""
    time.sleep(10)
    print("screenshot:", shot(prefix + "1-terminal"), flush=True)
    typ(f"echo typed-in-foot > /tmp/foot-typed-{uid}; id -u > /tmp/uid-typed-{uid}")
    keys("ret")
    keys("meta_l", "ret")
    time.sleep(3)
    print("screenshot:", shot(prefix + "2-two-terminals"), flush=True)
    mouse(150, 300); click(); time.sleep(0.5)
    typ(f"fastfetch > /tmp/ff-typed-{uid}; cat /tmp/ff-typed-{uid}")
    keys("ret")
    time.sleep(4)
    print("screenshot:", shot(prefix + "3-fastfetch"), flush=True)
    keys("meta_l", "shift", "e")
    time.sleep(3)
    print("screenshot:", shot(prefix + "4-console-back"), flush=True)

    leaked = terminal_text(buf)
    if b"fastfetch" in leaked or b"typed-in-foot" in leaked:
        fails.append(f"uid {uid}: labwc keystrokes reached the serial shell")
    require(f"test $(cat /tmp/uid-typed-{uid}) = {uid} && "
            f"test $(stat -c %u /tmp/foot-typed-{uid}) = {uid} && "
            f"grep -qx typed-in-foot /tmp/foot-typed-{uid} && "
            f"grep -qi ferrite /tmp/ff-typed-{uid} && "
            "printf 'CI_%s\\n' GUI", r"^CI_GUI\r*$")
    print(f"PASS: uid {uid} labwc, USB keyboard/mouse, foot, and return to console", flush=True)
    run("cat /run/user/$(id -u)/labwc.log /var/log/ferrite-labwc.log 2>/dev/null | "
        "grep -E 'libinput|ERROR' | head -5; printf 'CI_%s\\n' LOGDONE", r"^CI_LOGDONE\r*$", 15)

try:
    if args.autostart:
        exercise_desktop(1000, autostart=True)
        if login_uid() != 1000:
            raise RuntimeError("init did not enter the UID-1000 login shell")
        check_nonroot_devices()
    else:
        wait(r"Type 'desktop'", 60) and wait(r"[#%$] ", 30)
        uid = login_uid()
        if uid not in (0, 1000):
            raise RuntimeError(f"unexpected console uid {uid}")

        # 1. Toolchain and network on the console.
        run("printf '#include <stdio.h>\\nint main(){puts(\"GCC_OK\");}\\n' > /tmp/h.c && gcc -o /tmp/h /tmp/h.c && /tmp/h", r"^GCC_OK\r*$", 60) or fails.append("gcc")
        run("cd /tmp && cargo new -q hello && cd hello && cargo run -q 2>&1 | sed 's/^/CARGO_OK /'; cd", r"^CARGO_OK Hello", 300) or fails.append("cargo")
        run("python3 -c 'import sys,sqlite3,ssl; print(\"PY_OK\", sys.version.split()[0])'", r"^PY_OK 3", 60) or fails.append("python")
        run("echo PKGS $(pacman -Q | wc -l)", r"^PKGS \d{3}", 60) or fails.append("pacman")
        run("curl -sI https://archlinux.org | head -1 | sed 's/^/CURL_OK /'", r"^CURL_OK HTTP", 60) or fails.append("curl https")
        run("git ls-remote https://gitlab.archlinux.org/pacman/pacman.git HEAD | sed 's/^/GIT_OK /'", r"^GIT_OK [0-9a-f]{40}", 90) or fails.append("git https")

        # 2. Keep the original desktop gate, using the actual login identity.
        if uid == 0:
            exercise_desktop(0)
            # Add a disposable fixture account inside the QEMU snapshot. Use
            # chroot's ordinary account/group lookup, just as disk-root init does.
            require("useradd -m -U -u 1000 -G video,input ferrite-ci && "
                    "install -d -m 700 -o ferrite-ci -g ferrite-ci /run/user/1000 && "
                    "printf 'CI_%s\\n' USER", r"^CI_USER\r*$")
            ser.sendall(b"chroot --userspec=ferrite-ci / env HOME=/home/ferrite-ci USER=ferrite-ci LOGNAME=ferrite-ci /bin/sh -i\r")
            time.sleep(1)
            if login_uid() != 1000:
                raise RuntimeError("chroot failed to enter uid 1000 shell")

        # 3. Require non-root access before exercising the real GUI. No chmod,
        # chown, group overrides, or permission bypasses on DRM/input nodes.
        check_nonroot_devices()
        exercise_desktop(1000)
except RuntimeError as exc:
    fails.append(str(exc))
finally:
    try:
        qmp("quit")
    except Exception:
        qemu.kill()
    qemu.wait(10)
    reader_thread.join(5)
    ser.close()
    qf.close()
    q.close()
    LOG.close()
    workspace.cleanup()

if fails:
    print("FAIL: " + "; ".join(fails))
elif args.autostart:
    print("PASS: ferrite.desktop launched UID-1000 Sway via udev DRM/USB input, then returned to the login shell")
else:
    print("PASS: Arch disk root (gcc, cargo, python, pacman, curl/git HTTPS) + non-root Sway via udev DRM and USB input")
sys.exit(1 if fails else 0)
