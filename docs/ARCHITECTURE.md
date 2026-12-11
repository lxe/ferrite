# Ferrite Architecture

Ferrite is a standalone, `no_std` Ring-0 x86_64 operating system kernel written in Rust (~51k lines including the UEFI loader and vDSO). It is not a syscall proxy or wrapper around Linux: firmware or QEMU boots Ferrite directly at Ring 0, where it implements the core hardware-to-userspace stack of the Linux x86_64 ABI for modern `x86-64-v3` hardware.

Because it targets unmodified Linux x86_64 binaries (`glibc` and `musl`) while dropping decades of legacy hardware and kernel-internal compatibility layers, Ferrite runs stock Arch Linux userspace (`zsh`, `curl`, `rustc`/`cargo`, `Sway`, `foot`/`kitty`, `btop`, `fastfetch`, Chromium/Helium, `Mesa llvmpipe`, `aplay`/`arecord`, `lsusb`, `evtest`) while staying lean enough to beat tuned mainline Linux on core microbenchmarks.

---

## Implemented Subsystems (Ring 0 vs. Linux)

### 1. Boot, CPU Bring-Up, and Traps (`arch/`, `loader/`, `vdso/`)
*Linux counterparts: `arch/x86/boot`, `entry_64.S`, `smpboot.c`, `arch/x86/entry/vdso`*

- **Unified PVH entry:** Under QEMU, Ferrite boots directly through Xen PVH (`-kernel`). On UEFI/OVMF, the standalone Rust bootloader ([loader/](../loader/src/main.rs), `uefi-rs` + `ruzstd`) reads the kernel ELF and optionally `.zst`-compressed initramfs from `\EFI\ferrite\`, captures the UEFI memory map, ACPI RSDP, and GOP framebuffer (`efifb=...`), calls `ExitBootServices`, and enters the exact same PVH entry point via a low-memory trampoline. The kernel itself contains zero UEFI runtime code.
- **CPU & SMP:** Brings up long mode, GDT/IDT, x2APIC (with two-step xAPIC→x2APIC transition), tickless TSC-deadline timers, ACPI MADT/MCFG parsing, and secondary CPUs via INIT-SIPI-SIPI (tested to 24 CPUs), identifying hybrid P-cores vs. E-cores via `CPUID 0x1A`.
- **Entry & vDSO:** Syscalls, exceptions, and interrupts all save a unified `TrapFrame`. Fast syscalls return via `SYSRET` and check a single per-thread pending-work flags word; `execve` and signal delivery fall back to `IRET`. A real userspace vDSO ([vdso/](../vdso/vdso.rs)) backed by a shared TSC scale page serves `clock_gettime`, `gettimeofday`, `time`, `getcpu`, and `getrandom` entirely in Ring 3.

### 2. Memory Management (`mm/`)
*Linux counterparts: `mm/page_alloc.c`, `mm/mmap.c`, `mm/memory.c`, `mm/vmalloc.c`*

- **Physical & kernel memory:** All RAM (tested up to 128 GiB layouts) is direct-mapped at `0xffff_8000_0000_0000` using 1 GiB/2 MiB pages (skipping `<4 GiB` MMIO holes). A buddy frame allocator with per-page refcounts and per-CPU order-0 caches backs kernel slabs, `vmalloc`, and `ioremap` (Uncached for MMIO registers, PAT Write-Combining for linear framebuffers).
- **Virtual memory:** Each process owns a 4-level page table (with `PCID`/`INVPCID` to retain TLB entries across context switches) and a B-tree of VMAs supporting demand paging, a shared zero page, copy-on-write `fork`, `mmap`/`munmap`/`mprotect`/`mremap`, and fault-table-protected `rep movsb` (FSRM) user copies.

### 3. Processes, Scheduling, and IPC (`task/`, `syscall/`)
*Linux counterparts: `kernel/sched/`, `kernel/fork.c`, `kernel/futex/`, `fs/exec.c`, `fs/eventpoll.c`*

- **SMP scheduling:** Preemptive per-CPU run queues with work stealing, tickless TSC-deadline preemption, hybrid P-core/E-core wake placement (Intel ITMT order: idle whole P-core → E-core → P-core HT sibling), `MWAIT` idle polling (`TIF_POLLING`-style) to skip wake IPIs, and lock-free remote wake queues.
- **Execution & synchronization:** `clone`/`fork`, dynamic ELF loading (`ld-linux-x86-64.so.2`, `glibc`/`musl` TLS via `FSGSBASE`), POSIX signal delivery and `sigreturn`, per-process private `futex` hash tables, callback-driven `epoll`, `eventfd`, `timerfd`, `signalfd`, `memfd`, pipes, UNIX domain sockets (with `SCM_RIGHTS` fd passing for Wayland), and UNIX98 PTYs (`/dev/ptmx`, `/dev/pts/N`).
- **FPU state:** `XSAVES`/`XRSTORS` with lazy restore on return to userspace (`TIF_NEED_FPU_LOAD`).

### 4. VFS, On-Disk & Synthetic Filesystems (`fs/`, `sysfs.rs`)
*Linux counterparts: `fs/namei.c`, `fs/ext4/`, `fs/jbd2/`, `fs/fat/`, `mm/shmem.c`, `fs/proc/`, `fs/sysfs/`*

- **Root & on-disk filesystems:** Supports both CPIO initramfs unpacked into page-frame-backed `tmpfs` and direct persistent-disk rootfs boot (`root=/dev/nvme0n1pN`). Native extent-only `ext4` (`fs/ext4/{mod,buf,inode}.rs`) with JBD2 crash recovery (`fs/jbd2.rs`) and read-write `FAT32` (`fs/fat32.rs`) back direct `mmap`/`execve` off disk, fronted by a dentry/path-lookup cache.
- **Pseudo-filesystems:** `devtmpfs` (`/dev/*`), `procfs` (`/proc/self/*`, `/proc/stat`, `/proc/meminfo`, `/proc/asound/*`), and `sysfs` (`/sys/bus/pci/*`, `/sys/bus/usb/*`, `/sys/class/drm/*`, `/sys/class/video4linux/*` matching the layout expected by `lsusb`, `btop`, `fastfetch`, `libdrm`, and `libcuda`).

### 5. Hardware Drivers & Subsystems
*Linux counterparts: `drivers/pci/`, `drivers/gpu/drm/`, `drivers/net/`, `sound/core/`, `drivers/usb/`, `drivers/media/usb/uvc/`, `drivers/input/`*

- **PCIe & interrupts (`pci.rs`, `irq.rs`):** ECAM config space enumeration, BAR sizing, MSI (cap `0x05`) and MSI-X (cap `0x11`) routing across a 72-vector pool (`56..=127`), and a hard safety blocklist (matched by vendor/device/subsystem ID) for bare-metal protection.
- **NVMe (`nvme/`):** Every command reaches a submission queue through `QueueRing::submit`, which applies `nvme/policy.rs`: a short admin allowlist (no Format, Sanitize, firmware or security commands), Read/Flush anywhere, and Write only inside the namespace's write grant from the command line (`nvme.rw=PARTUUID=` after both GPT copies verify, or `nvme.rw=SERIAL=`). Drives without a grant are read-only, and ext4 mounts them read-only. A queue's DMA buffer belongs to one command until it completes; a timed-out queue is retired. `sync`/`fsync` flush granted drives and poweroff/reboot/panic perform an NVMe normal shutdown.
- **Graphics, DRM/KMS & console (`fb.rs`, `drm.rs`, `nvidia/drm_nv/`, `console.rs`):** Bochs VBE (QEMU) and UEFI GOP (`efifb=`) linear framebuffer at `/dev/fb0` with PAT Write-Combining `mmap` and `simpledrm` (`/dev/dri/card0`) fallback; native NVIDIA Blackwell DRM/KMS/GEM (`nvidia/drm_nv/{mod,gem,ioctl}.rs`) supporting EGL/GLES 3.2, Vulkan, VA-API/NVDEC, DisplayID 2.0 ultrawide modes (`7680x2160@120Hz`), and secondary iGPU PCI `D3hot` handoff; plus an in-kernel VT102/`TERM=linux` framebuffer console (`fbcon`) with auto 2× HiDPI scaling and a warm-reset RAM panic log ring.
- **Networking (`net/`):** `net/virtio_net.rs` (MSI-X, zero-copy RX buffer loans) and Intel I225-V 2.5GbE (`net/igc.rs`) behind `net/nic.rs`, feeding `net/inet.rs` (a thin `smoltcp` fork for IPv4/TCP/UDP with a 64 KiB-MTU loopback fast path and DHCPv4) alongside `AF_UNIX` (`net/mod.rs`) and `AF_NETLINK` `NETLINK_ROUTE` (`net/netlink.rs`).
- **Audio (`sound/`):** Native ALSA character major 116 (`/dev/snd/controlC*`, `/dev/snd/pcmC*D*[pc]`, `/proc/asound/*`), Linux's 20-rule `hw_params` refinement engine, `MMAP_INTERLEAVED` & `RW_INTERLEAVED` rings, xrun recovery, and three hardware backends behind the `pcm::Backend` trait: `virtio-sound-pci`, native Intel HD Audio (`sound/hda.rs`), and native USB Audio Class 1.0/2.0 (`sound/usb_audio.rs`, full-duplex playback & capture).
- **USB, Camera, Input & Storage (`usb/`, `input.rs`, `blk.rs`):** Native xHCI 1.1 host controller (Control, auto-rearming Interrupt IN, 64 KiB scatter-gather chained Bulk TRBs, HS multi-packet Isochronous, USB Hub class `0x09` with nested TT routing, and hotplug via `kworker`), USB Core + `sysfs` (`lsusb`), USB Video Class 1.x webcam driver (`usb/uvc.rs`) exposing Linux V4L2 (`/dev/video0`), USB HID wired to Linux `evdev` (`/dev/input/eventN`, `evtest`) and the interactive console TTY (`Ctrl-C`/`SIGINT`), and USB Mass Storage (BOT + SCSI) exposing `/dev/sda`.

---

## Key Design Decisions & Rationale

Major subsystems go through a research pass across existing OSes and literature, a written design doc, an adversarial critique pass, and differential testing against mainline Linux (see [docs/research/](research/)):

| Decision | Rationale |
|---|---|
| **Linux x86_64 binary ABI (modern 64-bit only)** | Unmodified `glibc`/`musl` toolchains, Wayland compositors, audio tools, and closed libraries (`libcuda.so`) run with zero porting. Legacy surfaces (`i386`, `vm86`, `a.out`, 8259 PIC, PIT ticks) are omitted; old x86_64 wrappers (`open`, `stat`, `fork`, `poll`) are cheap aliases of modern forms. |
| **Target `x86-64-v3` with no legacy fallbacks** | Relying unconditionally on x2APIC, TSC-deadline, invariant TSC, `PCID`/`INVPCID`, `FSGSBASE`, `XSAVES`, and 1 GiB direct maps removes runtime abstraction layers from every trap, fault, and context switch. |
| **UEFI loader → PVH trampoline** | Chosen over `kexec` (Blackwell GPUs fail FLR on warm handoff and lose GOP), Limine, GRUB, and EFI stub ([bare-metal-boot.md](research/bare-metal-boot.md)). Keeps QEMU and bare metal on one identical kernel entry path with zero UEFI code inside the kernel. |
| **No `io_uring` (`ENOSYS`)** | `libuv`, `tokio`, and standard Linux userspace fall back cleanly to callback-driven `epoll`, avoiding `io_uring`'s large complexity and historical exploit surface ([2026-12-design-research.md](research/2026-12-design-research.md)). |
| **Path-lookup dcache + callback `epoll` + per-process `futex`** | Prevents well-known scaling bottlenecks documented in other clean-slate kernels (e.g., Asterinas's 20–25% `open`/`stat` penalty without a dcache, O(N) `epoll` rescans, and global futex lock contention). |
| **`smoltcp` + zero-copy RX loans** | Reuses a tested TCP state machine rather than spending years re-implementing congestion control, while zero-copy RX loans ([zero-copy-rx.md](research/zero-copy-rx.md)) keep large in-order segments in NIC DMA buffers until `recv()` copies straight to userspace. |
| **ALSA major 116 as the sole audio ABI** | Even modern Linux audio daemons (PipeWire, PulseAudio, JACK) all talk to the kernel through ALSA `/dev/snd/*`. Implementing ALSA's exact ioctl and `hw_params` contract ([sound.md](research/sound.md)) supports both direct `alsa-lib` tools and higher-level audio servers without adding a second sound ABI. |
| **Linear `/dev/fb0` + `llvmpipe` before DRM/KMS** | Gets stock Wayland (`Sway`), GPU-accelerated terminal emulators (`kitty`), and OpenGL ES (`Mesa llvmpipe`) running in days via PAT-WC `/dev/fb0` `mmap` and a thin userspace blit bridge, deferring full DRM/KMS/GEM complexity. |
| **Direct Rust OS layer for NVIDIA RM (`--features nvidia`)** | Instead of building an unstable Linux kernel-module shim to load `nvidia.ko`, Ferrite links NVIDIA's OS-agnostic `nv-kernel.o` core against a small Rust OS layer ([nvidia/PLAN.md](research/nvidia/PLAN.md)), keeping the internal API surface minimal. |

---

## Known Tradeoffs & Architectural Debt

See [docs/ROADMAP.md](ROADMAP.md) for the full architectural steering thesis, comparison against framekernel/verified OS designs (Asterinas/`ostd`, Verus, Kani, seL4), and the multi-milestone hardening plan (typed `uapi`, `#![deny(unsafe_code)]` TCB split, sleeping locks, and formal verification).

Ferrite optimizes for fast iteration on modern hardware; several areas are deliberately simpler than mainline Linux today and remain active engineering tradeoffs:

1. **VMA & frame-allocator locking concurrency:** While the kernel now has a Bonwick two-sheaf per-CPU slab allocator (`mm/heap.rs`) and lock-split SMP page-fault zeroing, the global buddy frame allocator and per-process `Mm` lock can still contend under extreme high-core-count `mmap`/fault storms compared to per-VMA locks / LLFree ([2026-12-design-research.md](research/2026-12-design-research.md)).
2. **Synchronous polling on slow control paths:** High-rate data paths (`virtio-net`, `igc`, ALSA PCM, xHCI Bulk/Interrupt/Isoch, NVMe) are interrupt-driven with waitqueues and `kworker` deferred work, while several low-frequency control/probe paths still spin-poll with bounded timeouts.
3. **Intentional absence of security isolation:** No UID/GID permission enforcement, `seccomp`, namespaces, cgroups, KASLR, KPTI, or CPU speculative-execution mitigations (`VERW` for E-core RFDS / `BHI_DIS_S`). Performance comparisons therefore always report against both stock and `mitigations=off nokaslr` tuned Linux.

---

## Validation

Every differential test runs twice from the exact same initramfs under identical QEMU/KVM flags (`-cpu host,+invtsc`, pinned CPUs) via [scripts/compare.sh](../scripts/compare.sh) (36 tests, also wired into GitHub Actions CI in `.github/workflows/ci.yml`): once on Ferrite and once on host mainline Linux, diffing outputs line by line. [scripts/test-all.sh](../scripts/test-all.sh) runs the full local regression sweep across `compare.sh`, ALSA tone/FFT (`sound-smoke.sh`), DHCP/DNS networking (`dhcp-dns-smoke.sh`), ext4/JBD2 (`ext4-jbd2-smoke.sh`), USB xHCI/HID/storage (`usb-io-smoke.sh`), and CUDA/NVMe stubs (`cuda-smoke.sh`), complemented by syscall/SMP fuzzers (`fuzz.sh`, `fuzz-smp.sh`), OVMF UEFI boot (`ovmf-boot.sh`), bare-metal 24-CPU smoke tests (`bare-metal-smoke.sh`), and Stage-2 kernel self-hosting (`selfhost.sh`).
