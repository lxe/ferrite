#!/bin/sh
# Boot a kernel under QEMU/KVM with an initramfs, serial on stdio.
# Usage: run.sh [ferrite|linux] INITRAMFS [extra kernel args]
set -e
K=${1:-ferrite}; RD=${2:-build/initramfs.cpio}; shift 2 || true
TIMEOUT=${TIMEOUT:-60}
# OVMF=1: boot under UEFI firmware instead (ferrite through loader/, Linux
# through its EFI stub); see scripts/ovmf-boot.sh.
if [ -n "${OVMF:-}" ]; then
  L=""; [ "$K" = linux ] && L=--linux
  exec "$(dirname "$0")/ovmf-boot.sh" $L --timeout "$TIMEOUT" --smp "${SMP:-1}" -m "${MEM:-1G}" -- "$RD" "$@"
fi
if [ "$K" = linux ]; then
  KERNEL=${LINUX_KERNEL:-/boot/vmlinuz-linux}; APPEND="console=ttyS0 quiet panic=-1 $*"
else
  KERNEL=${FERRITE:-target/x86_64-unknown-none/debug/ferrite}; APPEND="$*"
fi
# NET=user: QEMU user networking (10.0.2.15, gw 10.0.2.2, DNS 10.0.2.3) on a
# modern-only virtio-net device. NETDEV overrides the backend (e.g. tap).
NETARGS=""
if [ -n "${NET:-}" ]; then
  NETARGS="-netdev ${NETDEV:-user,id=n0} -device virtio-net-pci,netdev=n0,disable-legacy=on"
fi
# NIC=1: pass the spare I225-V through (bind it first with scripts/vfio-nic.sh).
# VFIO pins all guest memory, so QEMU runs as root with no memlock limit.
WRAP=""
if [ -n "${NIC:-}" ]; then
  NETARGS="$NETARGS -device vfio-pci,host=0000:04:00.0,rombar=0"
  WRAP="sudo prlimit --memlock=unlimited:unlimited"
fi
ACCEL_ARGS="-enable-kvm -cpu host,+invtsc"
if [ ! -w /dev/kvm ] || [ -n "${NO_KVM:-}" ]; then
  ACCEL_ARGS="-cpu max"
fi
exec $WRAP timeout -s KILL $TIMEOUT qemu-system-x86_64 -machine q35 $ACCEL_ARGS -smp ${SMP:-1} -m ${MEM:-1G} \
  -display none -monitor none -serial stdio -no-reboot \
  -device isa-debug-exit,iobase=0xf4,iosize=4 $NETARGS \
  -kernel "$KERNEL" -initrd "$RD" -append "$APPEND"
