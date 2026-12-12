#!/bin/sh
# Microbenchmarks on ferrite vs mainline Linux, same VM shape, vCPU pinned to one P-core thread.
set -e
cd "$(dirname "$0")/.."
cargo build -q ${RELEASE:+--release} 2>&1 | grep -E '^error' && exit 1
mkdir -p build/bench/tests
musl-gcc -static -O2 -o build/bench/tests/bench tests/bench/bench.c
musl-gcc -static -O2 -o build/bench/tests/true tests/bench/true.c
ROOT=$(mktemp -d); trap 'rm -rf "$ROOT"' EXIT
mkdir -p "$ROOT"/bin "$ROOT"/sbin "$ROOT"/tests "$ROOT"/proc "$ROOT"/tmp "$ROOT"/dev
cp /usr/bin/busybox "$ROOT"/bin/; for a in sh mount poweroff; do ln -s busybox "$ROOT"/bin/$a; done
cp build/bench/tests/* "$ROOT"/tests/; cp tests/bench-runner.sh "$ROOT"/init
(cd "$ROOT" && find . | cpio -o -H newc --quiet) > build/bench/bench.cpio
CPU=${CPU:-6}
if [ -n "$RELEASE" ]; then K=target/x86_64-unknown-none/release/ferrite; else K=target/x86_64-unknown-none/debug/ferrite; fi
for k in linux ferrite; do
  FERRITE=$K TIMEOUT=120 taskset -c $CPU ./scripts/run.sh $k build/bench/bench.cpio > build/bench/$k.raw 2>&1 || true
  sed -n '/@@BEGIN/,/@@END/p' build/bench/$k.raw | tr -d '\r' | grep -v '@@' > build/bench/$k.out
done
printf "%-22s %12s %12s %8s\n" benchmark linux ferrite ratio
paste build/bench/linux.out build/bench/ferrite.out | awk -F'  +' '{ split($0, a, /[ \t]+/); }
  { n=split($0,f,"\t"); l=f[1]; r=f[2]; name=substr(l,1,22); gsub(/ +$/,"",name); lv=substr(l,23)+0; rv=substr(r,23)+0;
    printf "%-22s %10.1f ns %10.1f ns %7.2fx\n", name, lv, rv, (lv>0? rv/lv : 0) }'
