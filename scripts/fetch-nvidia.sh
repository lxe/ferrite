#!/bin/sh
# Fetch NVIDIA's open GPU kernel modules into build/nvidia/src, at the release
# Ferrite is written against (NV_VERSION in kernel/build.rs). The RM core and
# UVM must match the NVIDIA userspace on Ferrite's root filesystem exactly, and
# kernel/src/nvidia/layout.c reads its struct layouts from these headers.
#
# The tree is not vendored: Ferrite links NVIDIA's code unmodified, so the
# release tag plus the commit checked below pin it completely.
set -e
cd "$(dirname "$0")/.."
PIN_V=$(sed -n 's/^const NV_VERSION: &str = "\(.*\)";$/\1/p' kernel/build.rs)
PIN_COMMIT=a4b95f6a2db0bba10ccaccef79190a3c18dcf14a # tag $PIN_V
V=${NV_VERSION:-$PIN_V}
D=build/nvidia/src-$V
[ -d "$D/.git" ] || git clone -q --depth 1 --branch "$V" https://github.com/NVIDIA/open-gpu-kernel-modules "$D"
if [ "$V" = "$PIN_V" ] && [ "$(git -C "$D" rev-parse HEAD)" != "$PIN_COMMIT" ]; then
    echo "$D: tag $V is not commit $PIN_COMMIT" >&2
    exit 1
fi
ln -sfn "src-$V" build/nvidia/src
echo "$D"
