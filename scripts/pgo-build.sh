#!/bin/sh
# Bare-metal LLVM Profile-Guided Optimization (PGO) + Fat-LTO build for Ferrite.
#
# Stage 1: Builds an instrumented kernel (`--features pgo`, `-Z no-profiler-runtime`,
#          `-C profile-generate`) using `--profile release-fat` so pre-LTO CFG hashes
#          match Stage 3 identically (zero hash mismatches).
# Stage 2: Boots the instrumented kernel under QEMU/KVM to run `bench-fair`
#          (`bench` + `netbench`), captures `/proc/pgo` (LLVM 23 raw profile v11),
#          and merges it (plus any `$EXTRA_PROFRAW`) with `llvm-profdata merge`.
# Stage 3: Rebuilds the final kernel (`--profile release-fat` + `-C profile-use`)
#          with optional extra features (`FEATURES=nvdriver`).
#
# Usage:
#   scripts/pgo-build.sh
#   FEATURES=nvdriver EXTRA_PROFRAW=/tmp/pgo-gauntlet.profraw scripts/pgo-build.sh
set -e
cd "$(dirname "$0")/.."

FEATURES=${FEATURES:-}
EXTRA_PROFRAW=${EXTRA_PROFRAW:-}
CPU=${CPU:-8}
OUT_DIR=${OUT_DIR:-build/pgo}
mkdir -p "$OUT_DIR"

BASE_RUSTFLAGS="-C relocation-model=static -C code-model=kernel -C force-frame-pointers=yes -C target-cpu=x86-64-v3"
GEN_FEATURES="pgo${FEATURES:+,$FEATURES}"
USE_FEAT_ARG=${FEATURES:+--features "$FEATURES"}

echo "=== [1/3] Building PGO-instrumented kernel (--profile release-fat --features $GEN_FEATURES) ==="
RUSTC_BOOTSTRAP=1 RUSTFLAGS="$BASE_RUSTFLAGS -Z no-profiler-runtime -C profile-generate=$OUT_DIR/gen" \
  cargo build --profile release-fat --features "$GEN_FEATURES" --target-dir "$OUT_DIR/target-gen"

GEN_BIN="$OUT_DIR/target-gen/x86_64-unknown-none/release-fat/ferrite"

echo "=== [2/3] Collecting live kernel profile via /proc/pgo (bench + netbench) ==="
mkdir -p "$OUT_DIR/tests"
musl-gcc -static -O2 -o "$OUT_DIR/tests/bench" tests/bench/bench.c
musl-gcc -static -O2 -o "$OUT_DIR/tests/true" tests/bench/true.c
musl-gcc -static -O2 -o "$OUT_DIR/tests/netbench" tests/bench/netbench.c

ROOT=$(mktemp -d)
trap 'rm -rf "$ROOT"' EXIT
mkdir -p "$ROOT"/bin "$ROOT"/sbin "$ROOT"/tests "$ROOT"/proc "$ROOT"/tmp "$ROOT"/dev
cp /usr/bin/busybox "$ROOT"/bin/
for a in sh mount poweroff ip ifconfig base64; do ln -s busybox "$ROOT"/bin/"$a"; done
cp "$OUT_DIR"/tests/* "$ROOT"/tests/
cat > "$ROOT"/init <<'EOF'
#!/bin/sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mount -t proc proc /proc 2>/dev/null || true
mount -t tmpfs tmpfs /tmp 2>/dev/null || true
cd /tmp
echo 0 > /proc/pgo
/tests/bench
ip link set lo up 2>/dev/null || ifconfig lo 127.0.0.1 up 2>/dev/null || true
/tests/netbench || true
echo "@@PGO_BEGIN"
base64 /proc/pgo
echo "@@PGO_END"
poweroff -f
EOF
chmod +x "$ROOT"/init
(cd "$ROOT" && find . | cpio -o -H newc --quiet) > "$OUT_DIR/train.cpio"

taskset -c "$CPU" timeout -s KILL 120 qemu-system-x86_64 \
  -machine q35 -enable-kvm -cpu host,+invtsc -smp 1 -m 1G \
  -display none -monitor none -serial stdio -no-reboot \
  -device isa-debug-exit,iobase=0xf4,iosize=4 \
  -kernel "$GEN_BIN" -initrd "$OUT_DIR/train.cpio" -append "" \
  </dev/null > "$OUT_DIR/train.raw" 2>&1 || true

sed -n '/@@PGO_BEGIN/,/@@PGO_END/p' "$OUT_DIR/train.raw" | tr -d '\r' | grep -v '@@PGO_' | base64 -d > "$OUT_DIR/bench.profraw"
PROFDATA="$OUT_DIR/ferrite.profdata"
# shellcheck disable=SC2086
llvm-profdata merge -o "$PROFDATA" "$OUT_DIR/bench.profraw" $EXTRA_PROFRAW
llvm-profdata show --topn=10 "$PROFDATA"

echo "=== [3/3] Building final PGO + Fat-LTO kernel (--profile release-fat ${USE_FEAT_ARG}) ==="
# shellcheck disable=SC2086
RUSTFLAGS="$BASE_RUSTFLAGS -C profile-use=$(pwd)/$PROFDATA -C llvm-args=-pgo-warn-missing-function=false" \
  cargo build --profile release-fat $USE_FEAT_ARG --target-dir "$OUT_DIR/target-use"

FINAL_BIN="$OUT_DIR/target-use/x86_64-unknown-none/release-fat/ferrite"
llvm-strip -o "$OUT_DIR/ferrite-pgo-lto" "$FINAL_BIN"
ls -lh "$FINAL_BIN" "$OUT_DIR/ferrite-pgo-lto"
echo "Done: $OUT_DIR/ferrite-pgo-lto"
