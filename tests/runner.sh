#!/bin/sh
# PID 1 for comparison runs: run every test and print delimited output.
# Each test gets a wall-clock limit (TEST_TIMEOUT seconds, default 10) so one
# hanging test is killed with SIGKILL (reported as exit=137) and the run goes on.
export PATH=/bin:/sbin:/usr/bin:/usr/sbin HOME=/root
# devtmpfs first: on mainline the initramfs /dev is empty, and "2>/dev/null"
# would otherwise create /dev/null as a regular file.
mount -t devtmpfs devtmpfs /dev
mount -t proc proc /proc 2>/dev/null
mount -t sysfs sysfs /sys 2>/dev/null
mount -t tmpfs tmpfs /tmp 2>/dev/null
cd /tmp
T=${TEST_TIMEOUT:-10}
echo "@@BEGIN"
for t in $(ls /tests | sort); do
  case "$t" in *.sh) cmd="sh /tests/$t";; *) cmd="/tests/$t";; esac
  echo "=== $t"
  timeout -s KILL $T $cmd </dev/null 2>&1
  echo "--- exit=$?"
  cd /tmp
done
echo "@@END"
poweroff -f
