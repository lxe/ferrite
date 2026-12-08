#!/bin/sh
# Fetch the MIT-licensed clean-room Rust NVIDIA GPU core (`nvdriver/nvdriver`,
# `nv-rs-abi` + `nv-rs-core`, `#![no_std]` Rust Edition 2024) into `build/nvdriver`
# for bare-metal Blackwell/Ada/Ampere bring-up without bloating the main repo.
set -e
cd "$(dirname "$0")/.."
DST=build/nvdriver
if [ -d "$DST/.git" ]; then
    git -C "$DST" pull --ff-only
else
    mkdir -p build
    git clone --depth 1 https://github.com/nvdriver/nvdriver.git "$DST"
fi
echo "nvdriver ready at $DST (HEAD $(git -C "$DST" rev-parse --short HEAD))"
