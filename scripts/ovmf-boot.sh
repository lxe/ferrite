#!/bin/sh
# Boot ferrite the way real UEFI hardware will: OVMF firmware runs
# loader/ (\EFI\BOOT\BOOTX64.EFI on a FAT ESP), which loads the kernel ELF,
# the initramfs and cmdline.txt from \EFI\ferrite\ and enters the kernel's PVH
# entry point. Serial on stdio, same as scripts/run.sh.
#
# Usage: ovmf-boot.sh [options] [INITRAMFS] [extra kernel args]
#   INITRAMFS defaults to $INITRD, else build/initramfs.cpio; make one with
#   scripts/mkinitramfs.sh (compare.sh's is build/cmp/tests.cpio). A name
#   ending in .zst (zstd) or .gz (gzip) goes on the ESP as initramfs.cpio.zst
#   or initramfs.cpio.gz and the kernel decompresses it.
# Options (each also settable through the environment variable in brackets):
#   --tcg            TCG instead of KVM (slow)                  [ACCEL=tcg]
#   --smp N          CPUs (default 1)                           [SMP]
#   -m SIZE          RAM, e.g. 4G or 32G (default 1G)           [MEM]
#   --cpu MODEL      -cpu (default host,+invtsc; max under TCG) [CPU]
#   --timeout S      kill QEMU after S seconds (default 60)     [TIMEOUT]
#   --no-build       use the existing kernel and loader builds  [NO_BUILD=1]
#   --esp-only       build the ESP tree and image, print where, exit
#   --linux          boot /boot/vmlinuz-linux (EFI stub) under the same OVMF
#                    through QEMU -kernel: compare.sh's reference kernel
# Other environment: FERRITE=<kernel ELF> (default the debug build, like
# run.sh), NET=1 for user networking as in run.sh, OVMF_DIR=<work dir>
# (default build/ovmf; one boot at a time per work dir).
#
# compare.sh through this path: OVMF=1 ./scripts/compare.sh. run.sh hands
# both kernels to this script when OVMF is set: ferrite through the ESP and
# loader/, Linux through OVMF's own -kernel support. Both then see the PCI
# BARs OVMF assigned (SeaBIOS assigns different ones, which pci.sh prints).
#
# The FAT image is written with mtools (pacman -S mtools). Without mtools the
# ESP directory (build/ovmf/esp, rebuilt every boot) is handed to QEMU as a
# virtual FAT drive instead. It has to be rw: ide-hd refuses read-only drives.
set -e
cd "$(dirname "$0")/.."

ACCEL=${ACCEL:-kvm}; SMP=${SMP:-1}; MEM=${MEM:-1G}; TIMEOUT=${TIMEOUT:-60}
ESP_ONLY=""; LINUX=""
while [ $# -gt 0 ]; do
  case "$1" in
    --tcg) ACCEL=tcg; shift ;;
    --kvm) ACCEL=kvm; shift ;;
    --smp) SMP=$2; shift 2 ;;
    -m) MEM=$2; shift 2 ;;
    --cpu) CPU=$2; shift 2 ;;
    --timeout) TIMEOUT=$2; shift 2 ;;
    --no-build) NO_BUILD=1; shift ;;
    --esp-only) ESP_ONLY=1; shift ;;
    --linux) LINUX=1; shift ;;
    --) shift; break ;;
    -h|--help) sed -n '2,33p' "$0"; exit 0 ;;
    *) break ;;
  esac
done
RD=${1:-${INITRD:-build/initramfs.cpio}}; [ $# -gt 0 ] && shift
APPEND="$*"
if [ "$ACCEL" = tcg ]; then CPU=${CPU:-max}; else CPU=${CPU:-host,+invtsc}; fi

OVMF_CODE=${OVMF_CODE:-/usr/share/edk2/x64/OVMF_CODE.4m.fd}
OVMF_VARS=${OVMF_VARS:-/usr/share/edk2/x64/OVMF_VARS.4m.fd}
W=${OVMF_DIR:-build/ovmf}
KERNEL=${FERRITE:-target/x86_64-unknown-none/debug/ferrite}
LOADER=loader/target/x86_64-unknown-uefi/release/ferrite-loader.efi
mkdir -p "$W"
[ -f "$RD" ] || { echo "ovmf-boot: missing $RD" >&2; exit 1; }

# make_esp: the ESP tree (the same layout copied to /boot on real
# hardware) and a FAT32 image of it; sets ESP, IMG and DRIVE.
make_esp() {
  if [ -z "${NO_BUILD:-}" ]; then
    (cd kernel && cargo build -q)
    (cd loader && cargo build -q --release)
  fi
  for f in "$KERNEL" "$LOADER"; do
    [ -f "$f" ] || { echo "ovmf-boot: missing $f" >&2; exit 1; }
  done
  ESP=$W/esp
  rm -rf "$ESP"; mkdir -p "$ESP/EFI/BOOT" "$ESP/EFI/ferrite"
  cp "$LOADER" "$ESP/EFI/BOOT/BOOTX64.EFI"
  cp "$LOADER" "$ESP/EFI/ferrite/loader.efi"
  # Debug info is ~90% of the ELF and the loader does not need it.
  objcopy --strip-debug "$KERNEL" "$ESP/EFI/ferrite/ferrite"
  case "$RD" in
    *.zst) cp "$RD" "$ESP/EFI/ferrite/initramfs.cpio.zst" ;;
    *.gz) cp "$RD" "$ESP/EFI/ferrite/initramfs.cpio.gz" ;;
    *) cp "$RD" "$ESP/EFI/ferrite/initramfs.cpio" ;;
  esac
  printf '%s\n' "$APPEND" > "$ESP/EFI/ferrite/cmdline.txt"
  IMG=$W/esp.img
  if command -v mcopy >/dev/null 2>&1; then
    # FAT32 like a real ESP: at least 64 MiB (FAT32's cluster-count minimum
    # needs ~33 MiB), with room to spare over the files.
    kib=$(du -sk "$ESP" | cut -f1); kib=$((kib + kib / 4 + 32768)); [ $kib -lt 65536 ] && kib=65536
    rm -f "$IMG"
    mkfs.vfat -F 32 -n FERRITE-ESP -C "$IMG" $kib >/dev/null
    MTOOLS_SKIP_CHECK=1 mcopy -s -i "$IMG" "$ESP/EFI" ::/
    DRIVE="file=$IMG,format=raw"
  else
    echo "ovmf-boot: mtools not installed; using a QEMU virtual FAT drive" >&2
    IMG=""
    DRIVE="file=fat:rw:$ESP,format=raw"
  fi
}

if [ -n "$LINUX" ]; then
  set -- -kernel /boot/vmlinuz-linux -initrd "$RD" -append "console=ttyS0 quiet panic=-1 $APPEND"
else
  make_esp
  if [ -n "$ESP_ONLY" ]; then
    echo "ESP tree: $ESP"; [ -n "$IMG" ] && echo "ESP image: $IMG"
    exit 0
  fi
  # The ESP hangs off q35's built-in AHCI controller (00:1f.2, present in
  # run.sh's VMs too), so the guest sees the same PCI devices as a -kernel
  # boot. bootindex=0 makes OVMF try it before PXE.
  set -- -drive "if=none,id=esp,$DRIVE" -device ide-hd,drive=esp,bus=ide.0,bootindex=0
fi

cp "$OVMF_VARS" "$W/vars.fd"   # scratch copy: firmware may write its variables
NETARGS=""
if [ -n "${NET:-}" ]; then
  NETARGS="-netdev ${NETDEV:-user,id=n0} -device virtio-net-pci,netdev=n0,disable-legacy=on"
fi
exec timeout -s KILL "$TIMEOUT" qemu-system-x86_64 -machine q35 -accel "$ACCEL" -cpu "$CPU" -smp "$SMP" -m "$MEM" \
  -display none -monitor none -serial stdio -no-reboot \
  -device isa-debug-exit,iobase=0xf4,iosize=4 $NETARGS \
  -drive if=pflash,format=raw,unit=0,readonly=on,file="$OVMF_CODE" \
  -drive if=pflash,format=raw,unit=1,file="$W/vars.fd" \
  "$@"
