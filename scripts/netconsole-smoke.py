#!/usr/bin/env python3
"""Receive real UDP kernel logs over QEMU's virtio-net device and SLIRP."""
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import threading

os.chdir(Path(__file__).resolve().parent.parent)
work = Path("build/netconsole-smoke")
work.mkdir(parents=True, exist_ok=True)
kernel = sys.argv[1] if len(sys.argv) > 1 else "target/x86_64-unknown-none/debug/ferrite"
init = work / "init"
init.write_text("#!/bin/sh\nsleep 1\n/bin/true\nsleep 1\necho NETCONSOLE_SMOKE_DONE\npoweroff -f\n")
subprocess.run(["./scripts/mkinitramfs.sh", str(work / "root.cpio"), str(init)], check=True)

def case(name, cmdline, port, required):
    packets = []
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.bind(("127.0.0.1", port))
        sock.settimeout(0.1)
        port = sock.getsockname()[1]
        stop = threading.Event()

        def receive():
            while not stop.is_set():
                try:
                    packets.append(sock.recv(2048))
                except TimeoutError:
                    pass
        thread = threading.Thread(target=receive)
        thread.start()
        try:
            with (work / (name + ".serial")).open("wb") as log:
                result = subprocess.run([
                    "qemu-system-x86_64", "-machine", "q35", "-enable-kvm",
                    "-cpu", "host,+invtsc", "-smp", "2", "-m", "512M",
                    "-display", "none", "-monitor", "none", "-serial", "stdio",
                    "-no-reboot", "-device", "isa-debug-exit,iobase=0xf4,iosize=4",
                    "-netdev", "user,id=n0",
                    "-device", "virtio-net-pci,netdev=n0,disable-legacy=on",
                    "-kernel", kernel, "-initrd", str(work / "root.cpio"),
                    "-append", cmdline.format(port=port),
                ], stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT, timeout=30)
            if result.returncode not in (0, 1, 255):
                raise RuntimeError(f"{name}: QEMU exited {result.returncode}")
        finally:
            stop.set()
            thread.join()

    serial = (work / (name + ".serial")).read_bytes()
    marker = b"KERNEL PANIC" if name == "panic" else b"NETCONSOLE_SMOKE_DONE"
    if marker not in serial:
        raise RuntimeError(f"{name}: guest did not reach expected end state; see {work}")
    data = b"".join(packets)
    (work / (name + ".udp")).write_bytes(data)
    if any(len(packet) > 1200 or b"\x1b" in packet for packet in packets):
        raise RuntimeError(f"{name}: oversized or ANSI-styled packet")
    for pattern in required:
        if not re.search(pattern, data, re.M):
            raise RuntimeError(f"{name}: missing {pattern!r}; see {work}")
    if not required and packets:
        raise RuntimeError(f"{name}: received packets without netconsole=")
    print(f"PASS netconsole {name}: {len(packets)} UDP datagrams, {len(data)} bytes")

# DHCP and static IP exercise both address acquisition paths. The early RAM
# log predates NIC initialization; strace emits lines from post-boot tasks.
case("dhcp", "ip=dhcp netconsole=10.0.2.2:{port} strace", 0,
     [rb"^ram:", rb"inet: dhcp configured", rb"^\[\d+\]"])
case("default-port", "netconsole=10.0.2.2 strace", 6666,
     [rb"^ram:", rb"^\[\d+\]"])
# With the default static address, a missing PID 1 executable panics after
# net initialization, before the normal scheduler/network timer can run.
case("panic", "netconsole=10.0.2.2:{port} init=/missing", 0,
     [rb"KERNEL PANIC", rb"cannot exec init"])
case("disabled", "", 6666, [])
