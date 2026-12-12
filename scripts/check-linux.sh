#!/bin/sh
# Determinism check: run the suite twice on mainline Linux and diff the runs.
# Usage: check-linux.sh [test-name-glob]. Outputs land in build/cmp/linux{1,2}.out.
set -e
cd "$(dirname "$0")/.."
./scripts/build-tests.sh
mkdir -p build/cmp
ONLY=${1:-} ./scripts/mkinitramfs.sh build/cmp/linux-check.cpio tests/runner.sh
extract() { sed -n '/@@BEGIN/,/@@END/p' | tr -d '\r' | grep -v '@@'; }
for i in 1 2; do
  TIMEOUT=${TIMEOUT:-120} ./scripts/run.sh linux build/cmp/linux-check.cpio > build/cmp/linux$i.raw 2>&1 || true
  extract < build/cmp/linux$i.raw > build/cmp/linux$i.out
done
echo "tests: $(grep -c '^=== ' build/cmp/linux1.out || true)  checks: $(grep -vcE '^(===|---) ' build/cmp/linux1.out || true)"
# tests that did not exit 0 on Linux
grep -B1 -E '^--- exit=[1-9]' build/cmp/linux1.out | grep '^===' || true
if diff build/cmp/linux1.out build/cmp/linux2.out; then echo "DETERMINISTIC"; else echo "NONDETERMINISTIC"; exit 1; fi
