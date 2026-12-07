#!/usr/bin/env bash
# Launch Ferrite OS inside QEMU/KVM with live RTX 5090 VFIO passthrough,
# GTK boot UI, VirtIO networking (DHCP + internet), USB HID, and p5 snapshot.
set -euo pipefail

KERNEL="${FERRITE_KERNEL:-/boot/EFI/ferrite/ferrite-nvidia}"
PART="$(readlink -f /dev/disk/by-partuuid/12c846f4-8c10-4f93-be6c-aff62ff5e0a6)"
LOG="${FERRITE_LOG:-/tmp/ferrite-5090-qemu.log}"

# Ensure 01:00.0 + 01:00.1 are bound to vfio-pci
sudo modprobe vfio-pci
for dev in 0000:01:00.0 0000:01:00.1; do
  drv="$(basename "$(readlink "/sys/bus/pci/devices/$dev/driver" 2>/dev/null || echo none)")"
  if [ "$drv" != "vfio-pci" ]; then
    if [ -e "/sys/bus/pci/devices/$dev/driver/unbind" ]; then
      echo "$dev" | sudo tee "/sys/bus/pci/devices/$dev/driver/unbind" >/dev/null
    fi
    echo vfio-pci | sudo tee "/sys/bus/pci/devices/$dev/driver_override" >/dev/null
    echo "$dev" | sudo tee /sys/bus/pci/drivers_probe >/dev/null
  fi
  if [ -e "/sys/bus/pci/devices/$dev/power/control" ]; then
    echo on | sudo tee "/sys/bus/pci/devices/$dev/power/control" >/dev/null
  fi
done

GROUP="$(basename "$(readlink /sys/bus/pci/devices/0000:01:00.0/iommu_group)")"
sudo chown "$USER:$USER" "/dev/vfio/$GROUP"
sudo setfacl -m "u:$USER:r" "$PART"
rm -f "$LOG"

exec sudo prlimit --memlock=unlimited -- sudo -u "$USER" env \
  WAYLAND_DISPLAY="${WAYLAND_DISPLAY:-wayland-1}" \
  DISPLAY="${DISPLAY:-:0}" \
  XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}" \
  GDK_BACKEND=wayland \
  qemu-system-x86_64 \
    -name "Ferrite OS — Live RTX 5090 VFIO" \
    -M q35,accel=kvm \
    -cpu host,kvm=off,hv_vendor_id=ferrite,host-phys-bits=on \
    -m 6G -smp 8 \
    -global q35-pcihost.pci-hole64-size=64G \
    -device pcie-root-port,id=rp0,slot=0,chassis=1,pref64-reserve=64G \
    -device vfio-pci,host=01:00.0,bus=rp0,addr=00.0,multifunction=on,x-vga=off \
    -device vfio-pci,host=01:00.1,bus=rp0,addr=00.1 \
    -device bochs-display,vgamem=16777216 \
    -display gtk,grab-on-hover=off \
    -netdev user,id=n0 \
    -device virtio-net-pci,netdev=n0,disable-legacy=on \
    -device qemu-xhci,id=xhci -device usb-kbd,bus=xhci.0 -device usb-mouse,bus=xhci.0 \
    -drive "file=$PART,if=none,id=d0,format=raw,snapshot=on" \
    -device nvme,serial=ferrite,drive=d0 \
    -kernel "$KERNEL" \
    -append "nvidia ferrite.desktop console=ttyS0 root=/dev/nvme0n1 nvme.rw=SERIAL=ferrite ip=dhcp" \
    -chardev "file,id=ser0,path=$LOG" \
    -serial chardev:ser0 \
    -no-reboot "$@"
