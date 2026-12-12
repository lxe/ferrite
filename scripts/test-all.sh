#!/usr/bin/env bash
# Run Ferrite's full automated QEMU verification suite in one command.
set -euo pipefail
cd "$(dirname "$0")/.."

run_suite() {
  local name="$1"
  shift
  echo "========================================"
  echo "[test-all] Running $name..."
  echo "========================================"
  "$@"
}

run_suite "Linux-differential syscall suite (compare.sh)" ./scripts/compare.sh
run_suite "ALSA / virtio-sound (sound-smoke.sh)"          ./scripts/sound-smoke.sh
run_suite "Networking / DHCP / DNS / netconsole"        bash -c './scripts/dhcp-dns-smoke.sh && ./scripts/netconsole-smoke.py'
run_suite "ext4 + JBD2 journaling (ext4-jbd2-smoke.sh)"   ./scripts/ext4-jbd2-smoke.sh
run_suite "USB xHCI I/O (usb-io-smoke.sh)"                ./scripts/usb-io-smoke.sh
run_suite "CUDA/glibc ABI smoke (cuda-smoke.sh)"          ./scripts/cuda-smoke.sh
run_suite "8-CPU SMP chaos + lockdep (smp-stress.sh)"     ./scripts/smp-stress.sh
run_suite "Parsers, CRC32 & lock-order proofs (verify-parsers.sh)" ./scripts/verify-parsers.sh
run_suite "Loom concurrency & Kani formal proofs (verify-models.sh)" ./scripts/verify-models.sh

echo "========================================"
echo "[test-all] ALL SUITES PASSED"
echo "========================================"
