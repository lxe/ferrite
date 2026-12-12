# Ferrite

Ferrite is a standalone `#![no_std]` x86_64 operating system kernel written in Rust (~60k lines of Rust across the kernel, UEFI loader, and vDSO) that implements the Linux x86_64 userspace ABI directly.

Because it speaks the standard Linux ELF and syscall ABI, unmodified `x86_64-unknown-linux-gnu` and `-musl` binaries run without a custom toolchain or libc port. On bare metal and in QEMU, it boots a Wayland desktop (`labwc` or `sway`, `foot`, `fuzzel`, Chromium/Helium, `btop`), runs `rustc`/`cargo` to compile its own release kernel, and drives an NVIDIA RTX 5090 over DRM/KMS/GEM and CUDA.

![Ferrite booting into a Wayland desktop with terminal, btop, HTTPS curl, and 3D rendering](assets/ferrite-sway-desktop.gif)

## Scope and current state

Ferrite targets modern x86-64-v3 machines (x2APIC, invariant TSC, TSC-deadline timers, `SYSCALL`/`SYSRET`, `FSGSBASE`, `PCID`/`INVPCID`, `XSAVES`, hybrid P/E-core topology) and omits legacy x86 hardware such as 8259 PIC, PIT ticks, `i386` compat, and `a.out`.

What works today:

- **Kernel, VM, and SMP.** Tested up to 24 CPUs with per-CPU run queues, work stealing, tickless TSC-deadline scheduling, demand-paged B-tree VMAs, copy-on-write `fork`, buddy and slab allocators, futexes, POSIX signals, `epoll`, `eventfd`, `timerfd`, `signalfd`, `memfd`, UNIX domain sockets, dynamic glibc/musl ELF loading, and 2,048 recycled UNIX98 PTYs.
- **Storage and filesystems.** Native PCIe NVMe driver with per-CPU submission/completion queues, GPT/MBR partition discovery, read-write extent-based `ext4` (multi-depth extent trees `0..=5`, JBD2 journal replay, direct persistent root boot), read-write `FAT32`, `tmpfs`, `procfs`, `sysfs`, and `devtmpfs`.
- **Graphics and desktop.** UEFI GOP / Bochs VBE framebuffer (`fbcon`) and `simpledrm` for QEMU, plus a native Rust OS layer for NVIDIA RM (`--features nvidia`) with DRM/KMS/GEM, OpenGL ES, Vulkan, NVDEC, and CUDA on bare-metal RTX 5090. Also includes a `#![no_std]` adapter for [nvdriver](https://github.com/nvdriver/nvdriver) (`--features nvdriver`). The userland ships `labwc`, `foot`, `fuzzel`, `thunar`, a `Ferrite-Dark` GTK3/desktop theme, `Ferrite-Icons`, a unified GTK3 settings app (`user/settings`), and push-to-talk dictation (`user/yapyap` with remote server or local `whisperd`).
- **Audio, USB, input, and sensors.** Native ALSA character devices (`/dev/snd/*`) with a kernel software mixer (`FerriteMix`), `virtio-sound-pci`, Intel HD Audio, and full-duplex USB Audio Class 1.0/2.0 (playback, capture, hot-unplug/replug). Native xHCI 1.1 with USB hubs, HID keyboards/mice (`evdev`), USB Mass Storage, and UVC webcams (`/dev/video0`). Hardware telemetry over `/sys/class/hwmon` and `/sys/class/powercap` (Intel `coretemp`, RAPL package wattage, CPU frequencies, NVMe SMART temperatures, and NCT6687 fans/voltages).
- **Networking.** `virtio-net` and Intel I225-V 2.5GbE (`net/igc.rs`) backed by `smoltcp` (IPv4, TCP, UDP, DHCPv4, loopback fast path, `AF_NETLINK`) plus optional UDP netconsole logging.

## Quick start

Prerequisites: a Linux x86_64 host with `/dev/kvm`, `qemu-system-x86_64`, the pinned nightly Rust toolchain in [rust-toolchain.toml](rust-toolchain.toml) (`rust-src`, `llvm-tools`, `x86_64-unknown-none`, plus `x86_64-unknown-uefi` for `loader/`), `busybox`, `gcc`, and `cpio`.

```sh
# Build the kernel
cargo build --release

# Run 36 tests on both Ferrite and host Linux and diff stdout
./scripts/compare.sh

# Run the full 9-suite verification sweep (differential, audio, net, ext4/JBD2, USB, CUDA, SMP lockdep, parsers, Loom/Kani)
./scripts/test-all.sh

# Build a persistent Arch-based desktop rootfs image
./scripts/mkrootfs.sh -i build/root.img
```

See [docs/TESTING.md](docs/TESTING.md) for individual smoke runners, `soak-desktop.sh`, fuzzers, OVMF UEFI boot, self-hosting (`selfhost.sh`), and UDP netconsole setup.

## Repository layout

| Path | Contents |
|---|---|
| [kernel/](kernel/) | `#![no_std]` x86_64 kernel (`arch`, `mm`, `task`, `fs`, `syscall`, `net`, `nvme`, `sound`, `usb`, `hwmon`, `nvidia`, `nv_rs`) |
| [loader/](loader/) | Standalone `x86_64-unknown-uefi` bootloader (`uefi-rs`) handing off to PVH |
| [vdso/](vdso/) | Userspace vDSO (`clock_gettime`, `gettimeofday`, `time`, `getcpu`, `getrandom`) |
| [user/](user/) | Syscall tests, benchmarks, desktop rootfs configs/theme/icons (`user/rootfs`), GTK3 settings (`user/settings`), and dictation daemon (`user/yapyap`) |
| [tools/ferrite-model/](tools/ferrite-model/) | Host-side Loom concurrency models and Kani/CBMC proofs |
| [third_party/smoltcp/](third_party/smoltcp/) | Thin `smoltcp` fork with per-address neighbor-discovery rate limiting |
| [scripts/](scripts/) | Build, differential test, soak, fuzz, benchmark, rootfs, and UEFI boot scripts |
| [docs/](docs/) | Architecture notes, roadmap, test guide, benchmarks, and subsystem research |

## Documentation

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): kernel layout, boot handoff, memory map, lock hierarchy, and subsystem design.
- [docs/ROADMAP.md](docs/ROADMAP.md): stability milestones, verification discipline, and open design work.
- [docs/TESTING.md](docs/TESTING.md): test suites, smoke scripts, soak tests, formal models, self-hosting, and UDP netconsole.
- [docs/BENCHMARKS.md](docs/BENCHMARKS.md): QEMU/KVM latency and throughput comparisons against tuned mainline Linux.
- [docs/bare-metal-report-2026-12-12.md](docs/bare-metal-report-2026-12-12.md): bare-metal bring-up notes on Z690 / i7-13700 / RTX 5090.
- [docs/research/](docs/research/): deeper subsystem notes (NVIDIA/nvdriver, audio, USB, storage).

## Status and hardware safety

Ferrite is an experimental research OS. It has no side-channel mitigations (no KPTI, no Spectre/Meltdown mitigations) and no multi-user security isolation; do not run untrusted workloads on it.

Before booting on real hardware via `loader/`, check two safeguards:

1. `kernel/src/pci.rs` enforces a PCI vendor/device blocklist so Ferrite will not touch specified host drives or platform flash controllers.
2. `kernel/src/nvme/policy.rs` mounts every NVMe device read-only by default. Writes are only permitted when explicitly granted on the kernel command line with `nvme.rw=PARTUUID=<guid>` (after verifying both GPT header copies) or `nvme.rw=SERIAL=<serial>`.

## License

MIT. See [LICENSE](LICENSE).
