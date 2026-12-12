#!/usr/bin/env bash
# Host-side formal verification & concurrency model checking for Ferrite OS:
#   1. Exhaustive Loom concurrency proofs on lock-free SMP protocols
#      (watchdog, TLB shootdown, idle_loop Dekker, SleepMutex, LazyBrRwLock,
#       seccomp TSYNC).
#   2. Kani/CBMC bounded formal verification proofs directly on kernel parser
#      and DMA ring math (`kernel/src/usb/hid_parse.rs`, `kernel/src/fs/crc32.rs`).
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

echo "[verify-models] Running Loom exhaustive SMP concurrency proofs..."
(cd tools/ferrite-model && cargo test --release)

if command -v cargo-kani >/dev/null 2>&1; then
  echo "[verify-models] Running Kani/CBMC formal verification proofs..."
  (cd tools/ferrite-model && cargo kani --output-format terse)
else
  echo "[verify-models] NOTE: cargo-kani not installed; skipping Kani proofs (install via: cargo install --locked kani-verifier && cargo kani setup)"
fi

echo "[verify-models] PASS"
