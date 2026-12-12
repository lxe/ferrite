# Testing, verification, and debugging

Ferrite validates kernel behavior through differential tests against mainline Linux, subsystem smoke tests under QEMU/KVM, runtime lock-order checking (`--features lockdep`), and host-side Loom and Kani formal models.

## Unified suite

Run the full automated sweep:

```sh
./scripts/test-all.sh
```

`test-all.sh` runs nine suites in order:

1. `scripts/compare.sh`: runs 36 deterministic syscall, VM, signal, epoll, and pipe tests on both Ferrite and host Linux under identical QEMU/KVM settings and diffs stdout line by line.
2. `scripts/sound-smoke.sh`: boots Ferrite with `virtio-sound-pci`, captures ALSA output, and verifies a 440 Hz tone via FFT plus `aplay -l` and `--dump-hw-params` parity.
3. `scripts/dhcp-dns-smoke.sh` and `scripts/netconsole-smoke.py`: checks DHCPv4, DNS resolution, HTTPS traffic, and UDP netconsole log and panic delivery.
4. `scripts/ext4-jbd2-smoke.sh`: tests extent-based ext4 reads, writes, multi-depth extent splits, JBD2 journal replay, and `e2fsck -fn` cleanliness.
5. `scripts/usb-io-smoke.sh`: exercises xHCI enumeration, `lsusb`, USB HID to `/dev/input/event*`, and USB Mass Storage BOT/SCSI I/O.
6. `scripts/cuda-smoke.sh`: checks the glibc and CUDA userspace ABI surface.
7. `scripts/smp-stress.sh`: runs an 8-vCPU SMP stress workload built with `--features lockdep`.
8. `scripts/verify-parsers.sh`: checks kernel parser invariants, CRC32C tables, and lock-order rules.
9. `scripts/verify-models.sh`: runs exhaustive Loom concurrency models and Kani/CBMC bounded formal proofs in `tools/ferrite-model/`.

## Desktop soak and fuzzing

```sh
# 24-vCPU hybrid P/E-core desktop soak with xHCI, HDA, labwc, Helium, and --features lockdep
./scripts/soak-desktop.sh

# Single-CPU and SMP syscall fuzzers
./scripts/fuzz.sh
SMP=8 ./scripts/fuzz-smp.sh
```

## Individual subsystem tests

```sh
# Storage and rootfs
./scripts/gpt-ext4-root-smoke.sh             # Direct GPT NVMe ext4 root boot (no initramfs) + e2fsck
./scripts/nvme-fs-smoke.sh                   # NVMe sequential read, ext4 ELF exec, R/W FAT32
./scripts/nvme-fence-smoke.sh                # Read-only default and nvme.rw= partition write fence
./scripts/mkrootfs.sh -i build/root.img      # Build Arch-based ext4 desktop rootfs image

# Desktop and audio
./scripts/desktop-smoke.py build/root.img
./scripts/desktop-smoke.py --autostart build/root-user.img
./scripts/sound-smoke.sh ferrite virtio
./scripts/sound-smoke.sh ferrite hda
./scripts/sound-smoke.sh ferrite virtio tests

# UEFI boot, bare-metal simulation, NVIDIA adapter, and self-hosting
./scripts/ovmf-boot.sh -m 4G --smp 4 build/cmp/tests.cpio
./scripts/bare-metal-smoke.sh
./scripts/nvdriver-smoke.sh
STAGE2=1 ./scripts/selfhost.sh               # Compile the Ferrite release kernel inside Ferrite
```

## Kernel build configurations

Before staging a kernel for bare metal, verify all four build profiles compile without warnings:

```sh
cargo build
cargo build --release
cargo build --release --features nvidia
cargo build --release --features lockdep
```

## UDP netconsole

Pass `ip=dhcp netconsole=<receiver-ip>:6666` on the kernel command line using an IPv4 address reachable from the NIC. Listen on the receiving machine with:

```sh
nc -u -l 6666
```

If you omit the port, it defaults to `6666`. If you configure a static kernel IP, DHCP is not required.

Netconsole streams the early RAM log ring and live kernel log lines as plain text, splitting long lines at 1200 bytes. On panic, it attempts a bounded synchronous flush if the NIC and network stack are still usable. Delivery is best effort: the ring can wrap under heavy logging, packets can drop, and traffic is unencrypted, so use it only on a trusted network.
