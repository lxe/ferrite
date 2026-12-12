#!/bin/sh
# Run the test suite on ferrite and on mainline Linux in identical QEMU VMs
# and diff the outputs. Usage: compare.sh [test-name-glob]
# e.g. compare.sh signals   or   compare.sh 'fs_*'   (names without .sh)
#
# If a kernel stops producing serial output for STALL seconds (default 30;
# tests have their own 10 s limit inside the VM, see tests/runner.sh), QEMU is
# killed, the test that was running is marked "--- HUNG", and the VM is booted
# again with only the tests that sort after it, so one kernel hang or panic
# doesn't hide the rest of the results. Per-test diffs land in build/cmp/diff/.
set -e
cd "$(dirname "$0")/.."
cargo build -q 2>&1 | grep -E '^error' && exit 1
./scripts/build-tests.sh
mkdir -p build/cmp
rm -rf build/cmp/diff; mkdir -p build/cmp/diff
ONLY=${1:-} ./scripts/mkinitramfs.sh build/cmp/tests.cpio tests/runner.sh
extract() { sed -n '/@@BEGIN/,/@@END/p' | tr -d '\r' | grep -v '@@' || true; }

# boot KERNEL CPIO RAWFILE: run QEMU, killing it early if output stalls.
boot() {
  TIMEOUT=${TIMEOUT:-120} setsid ./scripts/run.sh "$1" "$2" > "$3" 2>&1 &
  qpid=$!; last=-1; idle=0
  while kill -0 $qpid 2>/dev/null; do
    sleep 1
    sz=$(stat -c %s "$3")
    if [ "$sz" = "$last" ]; then idle=$((idle+1)); else idle=0; last=$sz; fi
    if [ $idle -ge "${STALL:-30}" ]; then kill -KILL -- -$qpid 2>/dev/null || true; break; fi
  done
  wait $qpid 2>/dev/null || true
}

# suite KERNEL: run all tests, rebooting past hangs; writes $K.raw and $K.out.
suite() {
  K=$1; cpio=build/cmp/tests.cpio
  : > build/cmp/$K.raw; : > build/cmp/$K.out
  while :; do
    boot "$K" "$cpio" build/cmp/$K.part
    cat build/cmp/$K.part >> build/cmp/$K.raw
    extract < build/cmp/$K.part >> build/cmp/$K.out
    grep -q '@@END' build/cmp/$K.part && break
    last=$(extract < build/cmp/$K.part | sed -n 's/^=== //p' | tail -1)
    [ -n "$last" ] || break
    echo "--- HUNG" >> build/cmp/$K.out
    echo "[compare] $K stopped responding during $last; rebooting for the remaining tests" >&2
    ONLY=${ONLY_GLOB:-} AFTER=$last ./scripts/mkinitramfs.sh build/cmp/rest.cpio tests/runner.sh
    [ -n "$(cpio -it < build/cmp/rest.cpio 2>/dev/null | grep '^tests/.')" ] || break
    cpio=build/cmp/rest.cpio
  done
  rm -f build/cmp/$K.part build/cmp/rest.cpio
}
ONLY_GLOB=${1:-}
suite linux
suite ferrite

total=$(grep -c '^=== ' build/cmp/linux.out || true)
# per-test verdicts
awk '/^=== /{name=$2} {print > ("build/cmp/l." name)}' build/cmp/linux.out
awk '/^=== /{name=$2} {print > ("build/cmp/f." name)}' build/cmp/ferrite.out
pass=0; fail=""; hung=""
for f in build/cmp/l.*; do
  n=${f#build/cmp/l.}
  if cmp -s "$f" "build/cmp/f.$n" 2>/dev/null; then pass=$((pass+1)); else
    fail="$fail $n"
    diff "$f" "build/cmp/f.$n" > "build/cmp/diff/$n.diff" 2>&1 || true
    grep -q '^--- HUNG' "build/cmp/f.$n" 2>/dev/null && hung="$hung $n"
  fi
done
rm -f build/cmp/l.* build/cmp/f.*
echo "PASS $pass/$total"
[ -n "$hung" ] && echo "HUNG:$hung"
[ -n "$fail" ] && echo "FAIL:$fail" && diff build/cmp/linux.out build/cmp/ferrite.out | head -${DIFFLINES:-60}
[ -z "$fail" ]
