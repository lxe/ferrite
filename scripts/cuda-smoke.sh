#!/bin/sh
# Stage 2 proof: boot ferrite (build it with --features nvidia) with NVIDIA's
# user-space libcuda in the initramfs and run tests/cuda/cuinit.c twice (the
# second run checks that closing the first one's files cleaned up). With no
# GPU in QEMU, cuInit must return CUDA_ERROR_NO_DEVICE (100).
# NVARGS=nvtrace logs every NVIDIA ioctl; STRACE=1 adds ferrite's syscall trace.
# Run it pinned, e.g. WRAP="taskset -c 16-23" scripts/cuda-smoke.sh
# FERRITE=path picks the kernel; without it, the --features nvidia kernel is
# built into target/nvidia so it never replaces the standard build.
# Exits non-zero unless nvdev passes and both cuInit runs report NO_DEVICE.
set -e
cd "$(dirname "$0")/.."
S=build/cuda-smoke; mkdir -p $S
if [ -z "${FERRITE:-}" ]; then
  (cd kernel && cargo build -q --release --features nvidia --target-dir ../target/nvidia)
  FERRITE=target/nvidia/x86_64-unknown-none/release/ferrite
fi
export FERRITE
cc -O2 -o $S/cuinit tests/cuda/cuinit.c -ldl
cc -O2 -o $S/nvdev tests/cuda/nvdev.c
cat > $S/init <<'EOI'
#!/bin/sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin HOME=/root
mount -t proc proc /proc; mount -t sysfs sysfs /sys; mount -t tmpfs tmpfs /tmp
echo "@@BEGIN"
ls -l /dev/nvidia*; head -3 /proc/driver/nvidia/params; grep nvidia /proc/devices
/tests/nvdev; /tests/cuinit; /tests/cuinit
echo "@@END"
poweroff -f
EOI
./scripts/mkinitramfs.sh $S/base.cpio $S/init
# libcuda and the glibc pieces it links that mkinitramfs.sh doesn't copy.
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
mkdir -p $T/usr/lib $T/tests
cp $S/cuinit $S/nvdev $T/tests/
for l in /usr/lib/libcuda.so.1 /usr/lib/libdl.so.2 /usr/lib/libpthread.so.0 /usr/lib/librt.so.1; do cp -L $l $T/usr/lib/; done
(cd $T && find . | sort | cpio -o -H newc -R 0:0 --quiet) > $S/extra.cpio
cat $S/base.cpio $S/extra.cpio > $S/cuda.cpio
A="nvidia ${NVARGS:-}"; [ -n "${STRACE:-}" ] && A="$A strace"
MEM=${MEM:-2G} TIMEOUT=${TIMEOUT:-60} ${WRAP:-} ./scripts/run.sh ferrite $S/cuda.cpio $A </dev/null 2>&1 | tr -d '\r' | grep -v '^$' > $S/out.txt || true
tail -${LINES:-40} $S/out.txt
fail() { echo "cuda-smoke: FAIL: $*"; exit 1; }
grep -q '^@@END' $S/out.txt || fail "the guest did not finish (no @@END)"
grep -q '^nvdev: 0 failed' $S/out.txt || fail "nvdev checks failed"
[ "$(grep -c '^cuInit(0) = 100 CUDA_ERROR_NO_DEVICE' $S/out.txt)" = 2 ] || fail "cuInit did not return CUDA_ERROR_NO_DEVICE twice"
echo "cuda-smoke: PASS ($FERRITE)"
