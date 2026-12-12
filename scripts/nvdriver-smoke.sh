#!/bin/sh
# nvdriver (nv-rs-core) inside ferrite, without a GPU: boot the --features
# nvdriver kernel under QEMU with `nv_rs.mock`, which runs the GB20x (RTX 50)
# bring-up of kernel/src/nv_rs/gsp.rs against a software GB202
# (kernel/src/nv_rs/mock.rs) playing the FSP, the GSP-FMC and GSP-RM: FSP
# chain-of-trust message, GSP_FMC_BOOT_PARAMS, WPR meta and the radix-3
# GSP-RM image, LibOS arguments and logs, the RPC queues, GSP_INIT_DONE and
# one RPC round trip. Then tests/nvrs/nvrs_smoke.c drives /dev/nvidiactl,
# /dev/nvidia0 and /dev/nvidia-uvm through nv-rs-core's transport and UVM.
#
# The firmware files are test containers made here (real ELF32/ELF64 layouts,
# marker payloads the mock checks), never NVIDIA's.
# Needs scripts/fetch-nvdriver.sh first. Run it pinned, e.g.
#   WRAP="taskset -c 0-7" scripts/nvdriver-smoke.sh
set -e
cd "$(dirname "$0")/.."
[ -d build/nvdriver/src ] || { echo "build/nvdriver missing: run scripts/fetch-nvdriver.sh" >&2; exit 1; }
S=build/nvdriver-smoke; rm -rf $S; mkdir -p $S/root/lib/firmware/nvidia/gb202/gsp $S/root/lib/firmware/nvidia/580.178.04 $S/root/usr/bin
cargo build -q --features nvdriver
musl-gcc -static -O2 -Wall -o $S/root/usr/bin/nvrs_smoke tests/nvrs/nvrs_smoke.c

python3 -I - $S/root/lib/firmware/nvidia <<'EOF'
import struct, sys
fw = sys.argv[1]

def elf32(sections):
    """ELF32 LE with a section header table: (name, bytes) each, plus .shstrtab."""
    names = b"\0.shstrtab\0"; offs = []
    for n, _ in sections: offs.append(len(names)); names += n + b"\0"
    data = b""; placed = []
    for _, b in sections: placed.append(52 + len(data)); data += b
    shstr_off = 52 + len(data); data += names
    shoff = 52 + len(data); n = len(sections) + 2
    h = b"\x7fELF" + bytes([1, 1, 1]) + bytes(9) + struct.pack("<HHIIIIIHHHHHH", 2, 3, 1, 0, 0, shoff, 0, 52, 0, 0, 40, n, 1)
    sh = bytes(40) + struct.pack("<IIIIIIIIII", 1, 3, 0, 0, shstr_off, len(names), 0, 0, 1, 0)
    for (nm, b), o, p in zip(sections, offs, placed): sh += struct.pack("<IIIIIIIIII", o, 1, 0, 0, p, len(b), 0, 0, 1, 0)
    return h + data + sh

def elf64(sections):
    names = b"\0.shstrtab\0"; offs = []
    for n, _ in sections: offs.append(len(names)); names += n + b"\0"
    data = b""; placed = []
    for _, b in sections: placed.append(64 + len(data)); data += b
    shstr_off = 64 + len(data); data += names
    shoff = 64 + len(data); n = len(sections) + 2
    h = b"\x7fELF" + bytes([2, 1, 1]) + bytes(9) + struct.pack("<HHIQQQIHHHHHH", 2, 0xf3, 1, 0, 0, shoff, 0, 64, 0, 0, 64, n, 1)
    sh = bytes(64) + struct.pack("<IIQQQQIIQQ", 1, 3, 0, 0, shstr_off, len(names), 0, 0, 1, 0)
    for (nm, b), o, p in zip(sections, offs, placed): sh += struct.pack("<IIQQQQIIQQ", o, 1, 0, 0, p, len(b), 0, 0, 1, 0)
    return h + data + sh

pattern = bytes((i * 7 + 3) & 0xff for i in range(48))
fmc_image = b"FERRITE-MOCK-FMC" + pattern + bytes(4096 - 64)
fmc = elf32([(b"image", fmc_image), (b"hash", pattern), (b"publickey", b"\x04" + bytes(range(1, 97))), (b"signature", bytes(range(96, 0, -1)))])
open(f"{fw}/gb202/gsp/fmc-580.bin", "wb").write(fmc)
open(f"{fw}/gb202/gsp/bootloader-580.bin", "wb").write(b"FERRITE-MOCK-BL" + bytes(8192 - 15))
# 5 MiB + 1 page of .fwimage: three 2 MiB runs, a partly filled last run and level-2 page
image = b"FERRITE-MOCK-GSP" + bytes(5 * 1024 * 1024 + 4096 - 16)
gsp = elf64([(b".fwimage", image), (b".fwversion", b"580.178.04\0"), (b".fwsignature_gb20x", b"FERRITE-MOCK-SIG" + bytes(4096 - 16))])
open(f"{fw}/580.178.04/gsp_ga10x.bin", "wb").write(gsp)
EOF

cat > $S/init <<'EOI'
#!/bin/sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
mount -t proc proc /proc; mount -t sysfs sysfs /sys
echo "@@BEGIN"
ls -l /dev/nvidia*
nvrs_smoke; echo "nvrs_smoke rc=$?"
echo "@@END"
poweroff -f
EOI
./scripts/mkinitramfs.sh $S/base.cpio $S/init
(cd $S/root && find . | cpio -o -H newc --quiet) > $S/extra.cpio
cat $S/base.cpio $S/extra.cpio > $S/initramfs.cpio
TIMEOUT=${TIMEOUT:-60} ${WRAP:-} ./scripts/run.sh ferrite $S/initramfs.cpio nv_rs.mock </dev/null > $S/serial.log 2>&1 || true
tr -d '\r' < $S/serial.log | grep -E "^nv_rs|PASS|FAIL|^    |rc=" || true
if grep -q "nv_rs: mock: PASS" $S/serial.log && grep -q "nvrs_smoke rc=0" $S/serial.log; then
  echo "PASS: nvdriver GB202 mock bring-up (FSP COT -> GSP-FMC -> WPR2 -> GSP-RM -> RPC) + /dev/nvidia* via nv-rs-core"
else
  echo "FAIL: see $S/serial.log"; exit 1
fi
