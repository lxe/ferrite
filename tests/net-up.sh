#!/bin/sh
# Bring up networking the same way on both kernels. Linux: load virtio-net
# and configure eth0 for QEMU user networking (or $NETIP/$NETGW). ferrite
# configures its interface in the kernel from ip= on the cmdline, so the
# commands below fail harmlessly there.
if [ -d /lib/modules/net ] && [ ! -e /sys/class/net/eth0 ]; then
  for m in failover net_failover virtio_net; do insmod /lib/modules/net/$m.ko 2>/dev/null; done
fi
# ip=ADDR/PREFIX,GW on the kernel command line (ferrite's syntax) applies to Linux too
for a in $(cat /proc/cmdline); do case $a in ip=*/*,*) v=${a#ip=}; NETIP=${v%,*}; NETGW=${v#*,};; esac; done
if [ -e /sys/class/net/eth0 ]; then
  ip link set lo up
  ip link set eth0 up
  ip addr add ${NETIP:-10.0.2.15/24} dev eth0
  ip route add default via ${NETGW:-10.0.2.2}
fi 2>/dev/null
exit 0
