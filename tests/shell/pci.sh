#!/bin/sh
# /sys/bus/pci as libcuda and lspci-style tools read it. Command/status
# bytes are left out (drivers bound on Linux change them).

[ -d /sys/bus/pci/devices ] || mount -t sysfs sysfs /sys 2>/dev/null || true
for d in $(ls /sys/bus/pci/devices); do
  p=/sys/bus/pci/devices/$d
  echo "$d $(cat $p/vendor) $(cat $p/device) $(cat $p/class) $(cat $p/revision) sub=$(cat $p/subsystem_vendor):$(cat $p/subsystem_device)"
  head -c 64 $p/config | od -An -tx1 -j 8 | head -1
  awk '$1 != "0x0000000000000000"' $p/resource
done
