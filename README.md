# Ferrite

[![Build and package Ferrite](https://github.com/robang74/ferrite/actions/workflows/build-release.yml/badge.svg)](https://github.com/robang74/ferrite/actions/workflows/build-release.yml)

> [!NOTE]
>
> Ferrite original author [Aleksey Smolenchuk](https://github.com/lxe) did not yet clarify the licence at the time this project forked. In the meantime this fork was managed under the GitHub ToS and for the extension that the "fair use" allows. For the aim below described.
>
> The `CI` workflow came [later](https://github.com/lxe/ferrite/pull/4) this fork start, aims for building, testing and possibly doing a release from the author, which currently is the only one that it is legally entitled to do that, until they clarify the license and/or the terms of use. The MIT licensing [terms](https://github.com/lxe/ferrite/blob/master/LICENSE), also came [later](https://github.com/lxe/ferrite/issues/6).
> 
> Under this perspective, the changes applied (apart this necessary note) are contained in a specific subdirectory ([`scripts/cpio`](https://github.com/robang74/ferrite/tree/devel/scripts/cpio)) which is independent from the rest of the project and can be separated at any time. Because the CI (continuous integration) serves for the *devops* paradigma and automatic CD (continuous deployment), but isn't sufficient for the 3rd-party adoption.
>
> The badge above indicates the ability to build the project by 3rd-party toolchain. It should be **NOT** intended as a certification of compatibility with 3rd-party applications. In my case, related to [test](https://github.com/robang74/working-in-progress/tree/main/uchaosys.qemu#quick-test) uChaoSys RNG and related test suite and verify the integration at `/init` time with [static](https://github.com/robang74/busybox-static/releases/tag/1.38.0) BusyBox or [strace](https://github.com/lxe/ferrite/issues/7).
>
> Since the author chose to put Ferrite under MIT [license](LICENSE), public [releases](https://github.com/robang74/ferrite/releases) became possible and thus available, their date/hash refers to the original project ([codebase](https://github.com/robang74/ferrite/tree/master) tagging). Last but not least, this branch is named `devel` because Ferrite is in early phases of an active development process.
>
> + Roberto A. Foglietta ([@robang74](https://github.com/robang74))

---

A from-scratch, `no_std` x86_64 Linux-ABI-compatible operating system kernel written in Rust (~51k lines of Rust including the UEFI bootloader and vDSO).

Ferrite runs unmodified Linux x86_64 userspace binaries — `zsh`, `curl`, `rustc`/`cargo` (self-hosting its own release kernel), `Sway` + `foot`/`kitty` + `btop` + `fastfetch`, Chromium/Helium browser (hardware-accelerated on NVIDIA RTX 5090 or Mesa `llvmpipe`), `aplay`/`arecord`, `lsusb`, `ffmpeg`, and `evtest` — while stripping out decades of legacy x86 hardware and kernel baggage.

![Ferrite booting from framebuffer console into stock Sway 1.12, Kitty (fastfetch + live HTTPS curl), btop, and Mesa llvmpipe 3D gears](assets/ferrite-sway-desktop.gif)

---

## Priorities & Design Philosophy

1. **Modern Linux x86_64 ABI, no legacy cruft.** Binary compatibility with `x86_64-unknown-linux-gnu` and `-musl` means standard Linux compilers, shells, Wayland compositors, audio tools, and closed userspace libraries run unmodified without a custom toolchain. Legacy surfaces (`i386` compat, `vm86`, `a.out`, 8259 PIC, PIT ticks) are omitted.
2. **Modern x86-64-v3 hardware assumptions.** Targets x2APIC + TSC-deadline tickless timers, invariant TSC, `SYSCALL`/`SYSRET`, `FSGSBASE`, `PCID`/`INVPCID`, `SMEP`/`SMAP`, `XSAVES`, 1 GiB direct-map pages, and hybrid P-core / E-core awareness (`CPUID 0x1A`).
3. **Fast hot paths by construction.** Single per-thread work flags word on syscall exit, zero-bounce per-CPU run queues, vDSO timekeeping (`clock_gettime`, `gettimeofday`, `getcpu`, `getrandom`), VFS path-lookup cache, PAT write-combining framebuffer mappings, zero-copy TCP receive loans, and scatter-gather chained DMA.
4. **Differential correctness against mainline Linux.** Every test binary and shell suite runs identically on both Ferrite and mainline Linux under the same QEMU/KVM configuration via `scripts/compare.sh`, diffing outputs line by line.

---

## Features

- **Core Kernel & SMP**
  - Symmetric multiprocessing (tested up to 24 CPUs), hybrid P-core/E-core topology awareness, per-CPU run queues, tickless TSC-deadline scheduling, adaptive halt-polling, and minimal kernel threads + `kworker` workqueue (`task/kthread.rs`).
  - Demand-paged B-tree VMAs with lock-split SMP page-fault zeroing, copy-on-write `fork`, shared zero page, buddy frame allocator, Bonwick two-sheaf per-CPU + per-class barn slab allocator (`mm/heap.rs`), `mmap`/`munmap`/`mprotect`/`mremap`, `futex`, POSIX signals, `epoll`, `eventfd`, `timerfd`, `signalfd`, `memfd`, UNIX domain sockets, dynamic ELF loading (`glibc` & `musl`).
  - **Self-hosting:** boots `rustc` + `cargo` + `rust-lld` inside Ferrite to compile a verified Stage-2 release `ferrite` kernel (`scripts/selfhost.sh`).
- **Graphics, Console & Wayland**
  - Linear framebuffer (`/dev/fb0`) backed by Bochs VBE (QEMU) or UEFI GOP (`efifb=`), with PAT write-combining `mmap`, plus `simpledrm` KMS (`/dev/dri/card0`) for CPU-rendered desktop fallback.
  - Native **NVIDIA RTX 5090 (Blackwell) DRM/KMS/GEM** (`nvidia/drm_nv/`) with EGL/OpenGL ES 3.2, Vulkan, VA-API/NVDEC hardware video decode, DisplayID 2.0 ultrawide modes (`7680x2160@120Hz`), and automatic secondary iGPU PCI `D3hot` handoff so dual-input monitors switch cleanly to the discrete GPU.
  - Built-in VT102/`TERM=linux` framebuffer console (`fbcon`) with auto 2× HiDPI scaling and UNIX98 PTYs (`/dev/ptmx`, `/dev/pts/N`).
  - Runs stock Wayland compositors (`Sway`), `foot`/`kitty`, `btop`, `fastfetch`, Chromium/Helium, and `Mesa llvmpipe` OpenGL ES 3D rendering.
- **Networking (`net/`)**
  - `virtio-net` (MSI-X, zero-copy RX loans) and Intel I225-V 2.5GbE (`net/igc.rs`, PCIe VFIO & bare-metal tested).
  - Optional UDP netconsole (`netconsole=<IPv4>[:port]`, default UDP port 6666) streams the existing kernel log ring once the NIC has an IP address.
  - `smoltcp`-based IPv4/TCP/UDP stack + loopback fast path + DHCPv4 (`ip=dhcp` auto-configuring IP/gateway/DNS) + `AF_NETLINK` (`NETLINK_ROUTE` link/addr/route queries in `net/netlink.rs`); runs unmodified `curl` and Chromium over HTTPS/TLS.
- **Audio & Camera**
  - Native ALSA character device ABI (`/dev/snd/controlC*`, `/dev/snd/pcmC*D*[pc]`, `/proc/asound/*`) with Linux's `hw_params` refinement engine, `MMAP_INTERLEAVED` & `RW_INTERLEAVED`, `poll`/`epoll`, xrun recovery, **`virtio-sound-pci`**, native **Intel HD Audio 1.0a** (`sound/hda.rs`), and native **USB Audio Class 1.0 / 2.0** (`sound/usb_audio.rs`, full-duplex playback & capture verified on real USB DACs and microphones).
  - Byte-for-byte identical `aplay -l`, `--dump-hw-params`, and `aplay -v` output compared to Linux; verified pure 440 Hz tone playback on `virtio-sound` and `ich9-intel-hda` (`scripts/sound-smoke.sh`).
  - Native **USB Video Class (UVC 1.x)** webcam driver (`usb/uvc.rs`) exposing Linux V4L2 (`/dev/video0`, `VIDIOC_*` + `MMAP` streaming, MJPEG/YUYV) over xHCI high-speed multi-packet isochronous transfers.
- **Storage, Filesystems, USB & Input**
  - Native PCIe **NVMe 1.4/2.0** driver (`nvme/`, `/dev/nvme0n1` major 259) with per-CPU SQ/CQ pairs and PRP scatter-gather lists (up to **3.6 GB/s** sequential read in QEMU), plus **GPT/MBR partition discovery** (`/dev/nvme0n1p1`, `/dev/sda1`, ...). Drives are **read-only unless granted**: `nvme.rw=PARTUUID=<guid>` (one GPT partition, after both GPT copies verify) or `nvme.rw=SERIAL=<serial>` (a whole disk), and every command passes an allowlist at the submission queue (`nvme/policy.rs`, `scripts/nvme-fence-smoke.sh`).
  - Native on-disk filesystems: **read-write extent-only `ext4` with JBD2 crash recovery** (`fs/ext4/`, `fs/jbd2.rs`, `eh_depth 0 -> 1` extent tree promotion, `e2fsck -fn` clean, direct ELF `mmap`/`execve` off disk) and **read-write `FAT32`** (`fs/fat32.rs`, LFN + contiguous cluster coalescing), plus **direct persistent-disk rootfs boot** (`root=/dev/nvme0n1p2` with zero initramfs, `scripts/gpt-ext4-root-smoke.sh`).
  - Native xHCI 1.1 host controller driver (MSI/MSI-X, Control, auto-rearming Interrupt IN, 64 KiB scatter-gather chained Bulk TRBs, HS multi-packet Isochronous, USB Hub class `0x09` with nested TT routing, and runtime hotplug attach/detach via `kworker`).
  - USB Core + `/sys/bus/usb/devices/*` (`lsusb`), Linux `evdev` (`/dev/input/eventN`, `evtest`), USB HID keyboard/mouse/tablet (wired to both `evdev` and interactive console TTY with `Ctrl-C`/`SIGINT`), and USB Mass Storage BOT+SCSI (`/dev/sda`).
- **UEFI Bootloader & Bare-Metal Readiness**
  - Standalone `uefi-rs` loader (`loader/`) with `zstd` initramfs decompression, GOP framebuffer handoff, E820 conversion, and PVH trampoline (`scripts/ovmf-boot.sh`).
  - 128 GiB MMIO-hole-safe memory map, ACPI FADT `PM1a_CNT`/`_S5_` poweroff + `RESET_REG` reboot, Intel VT-d DMAR PMR teardown, xAPIC→x2APIC transition, CPUID-guarded `PCID`/`INVPCID`, warm-reset RAM panic log ring, port `0x80` POST codes, and a hard PCI safety blocklist.
- **NVIDIA GPU & CUDA Stack**
  - Direct Rust OS layer for NVIDIA RM (`--features nvidia`, `kernel/src/nvidia/`) linking `nv-kernel.o` with native DRM/KMS/GEM (`nvidia/drm_nv/`), `/dev/nvidiactl`, `/dev/nvidia0`, and `/dev/nvidia-uvm` — verified on bare-metal RTX 5090 for Wayland/Sway, OpenGL ES, Vulkan, NVDEC, and CUDA.
  - Also includes a Ferrite OS adapter for the clean-room `#![no_std]` Rust driver [nvdriver](https://github.com/nvdriver/nvdriver) (`kernel/src/nv_rs/`, `--features nvdriver`, checked in QEMU against a software GB202 via `scripts/nvdriver-smoke.sh`). See [docs/research/nvidia/nvdriver-architecture.md](docs/research/nvidia/nvdriver-architecture.md).

---

## Architecture Overview

Ferrite is a single monolithic kernel mapped into the upper half of every address space, with all physical RAM direct-mapped at `0xffff_8000_0000_0000`.

- **Boot & Entry (`kernel/src/arch/`, `loader/`):** Under QEMU, Ferrite boots directly via Xen PVH (`-kernel`). On UEFI/OVMF, `loader/` loads the kernel ELF and (optionally `.zst`-compressed) initramfs from `\EFI\ferrite\`, records the UEFI memory map, ACPI RSDP, and GOP framebuffer (`efifb=...`), exits boot services, and jumps to the exact same PVH entry point via a low-memory trampoline.
- **Traps & Syscalls (`arch/syscall.rs`, `arch/trap.rs`, `syscall/`):** Syscalls, exceptions, and IRQs save a unified `TrapFrame`. Fast syscalls return via `SYSRET` and check a single per-thread pending-work word; `execve` and signal delivery fall back to `IRET`.
- **Memory (`mm/`):** Global buddy allocator with per-page refcounts, 4-level paging with `PCID`/`INVPCID`, `ioremap` (UC/WC), `vmalloc`, and per-process B-tree VMA tables with `rep movsb` fault-handled user copies.
- **Scheduling (`task/`):** Per-CPU run queues with work stealing, tickless TSC-deadline preemption, futex waitqueues, and P/E-core-aware scheduling.
- **VFS & Devices (`fs/`, `sysfs.rs`, `tty.rs`, `input.rs`, `blk.rs`, `sound/`, `usb/`):** tmpfs root unpacked from cpio initramfs, path-lookup dcache, `devtmpfs`, `procfs`, `sysfs`, pipes, PTYs, ALSA PCM/CTL, `evdev`, block devices, and PCIe ECAM enumeration.

### Repository Layout

| Path | Description |
|---|---|
| [kernel/](kernel/) | `no_std` x86_64 Rust kernel (`arch`, `mm`, `task`, `fs`, `syscall`, `net`, `nvme`, `sound`, `usb`, `nvidia`, `nv_rs`) |
| [loader/](loader/) | Standalone `x86_64-unknown-uefi` bootloader (`uefi-rs` + `ruzstd`) handing off to PVH |
| [vdso/](vdso/) | Userspace vDSO (`clock_gettime`, `gettimeofday`, `time`, `getcpu`, `getrandom`) |
| [third_party/smoltcp/](third_party/smoltcp/) | Thin `smoltcp` fork with per-address neighbor-discovery rate limiting |
| [user/](user/) | Deterministic syscall tests, shell suites, microbenchmarks, and ALSA C regression tests |
| [scripts/](scripts/) | Build, unified test runner (`test-all.sh`), differential tests (`compare.sh`), fuzzing, benchmark, OVMF, self-host, USB, and sound runners |
| [docs/](docs/) | [ARCHITECTURE.md](docs/ARCHITECTURE.md), benchmark raw logs, and subsystem design docs in [docs/research/](docs/research/) |

---

## Performance Highlights

Measured in identical QEMU/KVM configurations (`-cpu host,+invtsc`, pinned P-cores) against mainline Linux with `mitigations=off nokaslr audit=0 tsc=reliable nowatchdog` (`docs/bench-ferrite.txt` vs `docs/bench-linux-tuned.txt`, `docs/netbench-raw-2026-12-03b.txt`):

| Benchmark | Ferrite | Tuned Linux | Delta |
|---|---:|---:|---|
| Null syscall | **39.2 ns** | 54.4 ns | **1.39× faster** |
| `clock_gettime` (vDSO) | **15.4 ns** | 15.7 ns | **1.02× faster** |
| `pread` 4 KiB (tmpfs) | **94.5 ns** | 144.6 ns | **1.53× faster** |
| `stat` (path cache) | **140.9 ns** | 209.9 ns | **1.49× faster** |
| `open` + `close` | **254.4 ns** | 341.3 ns | **1.34× faster** |
| Page fault (anonymous) | **99.7 ns** | 185.6 ns | **1.86× faster** |
| `mmap` + `munmap` 64 KiB | **339.4 ns** | 610.2 ns | **1.80× faster** |
| Pipe roundtrip | **767.2 ns** | 1,423.1 ns | **1.85× faster** |
| `fork` + `exit` + `wait` | **8.84 µs** | 13.54 µs | **1.53× faster** |
| `fork` + `exec` + `wait` | **17.63 µs** | 27.13 µs | **1.54× faster** |
| Loopback `TCP_RR` (netperf) | **~497k tx/s** | ~313k tx/s | **1.59× faster** |
| `virtio-net` `TCP_CRR` (netperf) | **~52.6k tx/s** | ~43.3k tx/s | **1.21× faster** |
| NVMe PCIe sequential read (`dd` 32 MiB) | **3.5 GB/s** | — | Per-CPU SQ/CQ + 256 KiB PRP lists |
| Intel HDA `START`→first LPIB latency | **1.01 ms** | — | 0.3 ms period jitter (`ich9-intel-hda`) |
| USB 3.0 Mass Storage (`dd` 64 MiB SG-Bulk) | **1.1–1.2 GB/s** | — | 64 KiB chained xHCI TRBs |

---

## Quick Start

### Prerequisites

- Linux x86_64 host with KVM (`/dev/kvm`) and `qemu-system-x86_64`
- Rust nightly toolchain (pinned in [rust-toolchain.toml](rust-toolchain.toml), with `rust-src`, `llvm-tools`, and `x86_64-unknown-none` target; add `x86_64-unknown-uefi` to build `loader/`)
- `busybox`, `gcc`, `cpio` (plus `edk2-ovmf` / `mtools` for UEFI testing, `alsa-utils` / `usbutils` / `evtest` for subsystem smoke tests)

### Build & Test

```sh
# Build the kernel (debug and release)
cargo build
cargo build --release

# Differential test suite: runs 36 tests on both Ferrite and host Linux and diffs output
./scripts/compare.sh

# Full local regression sweep (differential suite + audio, networking, ext4/JBD2, USB, CUDA)
./scripts/test-all.sh

# Syscall and SMP fuzzers
./scripts/fuzz.sh
SMP=8 ./scripts/fuzz-smp.sh

# Subsystem smoke tests
./scripts/gpt-ext4-root-smoke.sh           # Direct GPT NVMe ext4 rootfs boot (no initrd) + e2fsck
./scripts/nvme-fs-smoke.sh                 # NVMe (3.6 GB/s), ext4 (ELF exec), R/W FAT32
./scripts/nvme-fence-smoke.sh              # NVMe write grant: partition fence, read-only default, GPT checks
./scripts/mkrootfs.sh -i build/root.img    # ext4 disk root: Arch userland (pacstrap) + ferrite's init, desktop, branding
./scripts/netconsole-smoke.py target/x86_64-unknown-none/release/ferrite  # verify UDP logs and panic delivery
./scripts/desktop-smoke.py build/root.img  # that root in QEMU: compilers, HTTPS, root/non-root Sway via udev DRM and USB input
./scripts/desktop-smoke.py --autostart build/root-user.img  # preconfigured UID-1000 image: ferrite.desktop + late USB input
./scripts/usb-io-smoke.sh                  # xHCI, lsusb, HID->evdev, USB storage
./scripts/sound-smoke.sh ferrite virtio    # ALSA + virtio-sound 440 Hz FFT check
./scripts/sound-smoke.sh ferrite hda       # ALSA + Intel HD Audio 440 Hz FFT check
./scripts/sound-smoke.sh ferrite virtio tests

# Boot through the Rust UEFI loader under OVMF
./scripts/ovmf-boot.sh -m 4G --smp 4 build/cmp/tests.cpio

# Bare-metal-style smoke test (24 CPUs, 16 GiB, USB hub + keyboard -> zsh on fbcon)
./scripts/bare-metal-smoke.sh

# Self-host: compile the Ferrite release kernel inside Ferrite
STAGE2=1 ./scripts/selfhost.sh
```

---

### UDP netconsole

Add `ip=dhcp netconsole=<receiver-ip>:6666` to the kernel command line, using the IPv4 address of a machine on the same network (or a reachable routed network). On the receiver, listen for UDP datagrams:

```sh
nc -u -l 6666
```

If the port is omitted, it defaults to 6666. With a static kernel IP address, DHCP is unnecessary. Netconsole sends the retained early boot log and live kernel log lines in plain text, splitting long lines into packets of at most 1200 bytes. No userspace service or serial console is needed. It also attempts a bounded synchronous flush on panic, provided the NIC and network stack are still operational. Logs emitted before the NIC has an address are buffered in the existing RAM log ring; an early panic before network initialization cannot be sent.

UDP delivery is best effort; the bounded ring can overwrite unread data during heavy logging, and packets may be lost. Netconsole is disabled unless configured, and its traffic is unencrypted, so use it only on a trusted network.

## Status & Disclaimer

Ferrite is an experimental research OS under active development. It has no security mitigations (`KPTI`, Spectre/Meltdown), no user/permission isolation guarantees, and is not intended for production workloads.

If you experiment with booting Ferrite on real hardware via `loader/`, review the PCI device safety blocklist in `kernel/src/pci.rs` (devices matched by vendor/device/subsystem ID) and the NVMe write grant in `kernel/src/nvme/policy.rs` first: without an `nvme.rw=` grant on the kernel command line every NVMe drive is read-only.

## License

MIT — see [LICENSE](LICENSE).
