# AGENTS.md — Ferrite OS Agent Context & Operating Manual

Welcome! If you are running inside **Ferrite OS** (via `agy` or another agent CLI), you are living natively inside a from-scratch **Rust x86-64 Linux-ABI-compatible operating system** that self-hosts its own Rust toolchain, Wayland desktop (Sway + `foot`), Chromium browser (Helium), wired Ethernet, NVMe + ext4/jbd2 root filesystem, and NVIDIA Open GPU Kernel Modules (`620.73.04`).

Read this file and [docs/ROADMAP.md](docs/ROADMAP.md) first so you have the full architecture, steering thesis, verification roadmap, safety rules, and workflows without having to rediscover them.

---

## 1. What Ferrite OS Is

- **Kernel**: `#![no_std]` Rust x86-64 kernel (`kernel/`), ABI-compatible with standard Linux x86-64 ELF userspace (glibc, dynamic linker, Wayland/wlroots, Mesa/GBM/EGL/Vulkan, Rust/Cargo, zsh, Chromium).
- **Bootloader**: Custom UEFI PVH loader (`loader/`, installed at `/boot/EFI/ferrite/loader.efi`) supporting `ferrite.kernel=<name>` selection, GOP mode selection, and zstd/plain initramfs.
- **Userspace Root**: Arch-derived Linux userspace on an ext4/jbd2 NVMe partition (`root=/dev/nvme0n1p5`), with:
  - `zsh`, coreutils, `git`, `ripgrep`, `fd`, `htop`, `fastfetch`, `gcc`/`cc`, `llvm`/`objcopy`, rustup nightly (`x86_64-unknown-none`)
  - **Sway** (`wlroots`) + **`foot`** terminal (IosevkaTerm Nerd Font, `#08050e` / `#e5e0ef` / `#f59fff` theme)
  - **Helium** browser (`/opt/helium-browser-bin`, launched via `~/.local/bin/helium-ferrite`)
  - **Antigravity CLI (`agy`)** at `~/.local/bin/agy`
  - **NVIDIA `620.73.04` userspace & firmware**: `nvidia-smi`, `vulkaninfo`, `libEGL_nvidia`, `libGLESv2_nvidia`, `libGLX_nvidia`, `libcuda`, `nvidia-drm_gbm.so`, `egl-gbm`, `egl-wayland`, and Blackwell firmware in `/usr/lib/firmware/nvidia/620.73.04/{gsp_ga10x.bin,ucodes_ga10x.bin}`.

---

## 2. Hard Safety Rules (NEVER Violate)

1. **PCI Blocklist & NVMe Write Fence**:
   - `kernel/src/pci.rs` (`PCI_BLOCKLIST`) explicitly blocks the host Linux LUKS NVMe drive and motherboard SPI flash controller from BAR sizing, decoding, or driver binding. **Never remove or weaken `PCI_BLOCKLIST`.**
   - `kernel/src/nvme/policy.rs` enforces strict partition-range write grants (`nvme.rw=PARTUUID=...`); all other LBAs remain strictly read-only. **Never bypass NVMe write-grant checks.**
2. **Never Hardcode NVIDIA Header Constants**:
   - Every NVIDIA struct offset and size, enum value, flag bit, ioctl number, status code and version string used in `kernel/src/nvidia/` comes from NVIDIA's headers through `kernel/src/nvidia/layout.c` (plus `probe/rmapi.c`), which `kernel/build.rs` compiles and runs on the host. Need a new one? Add a line to `layout.c`; never write the number in Rust.
   - Struct members are typed `Field<T>` values (`kernel/src/nvidia/layout.rs`): `layout.c` fails to compile if NVIDIA's member is not exactly `size_of::<T>()` bytes, and Rust rejects writing any other type into it. Read and write them with `.get`/`.set` on byte images and `.read`/`.write` on raw pointers.
   - The NVIDIA release is pinned once, in `NV_VERSION` in `kernel/build.rs` (`620.73.04`). `scripts/fetch-nvidia.sh` fetches that tag and checks its commit, and the build stops if `build/nvidia/src` holds any other version. The host's own NVIDIA driver version does not matter.
3. **Keep Serial / `kmsg` / Logs Pure Plain Text**:
   - COM1 serial, `/proc/kmsg`, and `/var/log/ferrite-*.log` must never contain ANSI escape codes. All boot colorization and stage formatting lives strictly in `kernel/src/klog.rs` -> `fbcon`.
4. **Zero PII in the Public Repository**:
   - Never commit personal names, email addresses, OAuth tokens, hardware serials, MAC addresses, or private credentials into `ferrite`.
5. **Always Preserve `.prev` Boot Backups**:
   - When updating `/boot/EFI/ferrite/ferrite-nvidia` or `ferrite`, keep `.prev` backups intact and never alter the default host Arch boot entry.

---

## 3. Repository & Kernel Map (`/home/lxe/ferrite`)

```
kernel/
  build.rs               Selects linker.ld (2 MiB) or linker-nvidia.ld (32 MiB); links
                         nv-kernel.o + nv-modeset-kernel.o + standalone nv_stubs.o; runs the
                         layout.c probe and checks the NVIDIA version (NV_VERSION)
  linker.ld              Standard kernel link script (KVMA + 0x200000)
  linker-nvidia.ld       NVIDIA kernel link script (KVMA + 0x2000000, clears OVMF firmware holes)
  src/
    main.rs              kmain, deferred kthread NVIDIA init, persist_log(), safe bare-metal panic halt
    klog.rs              Structured 5-stage boot logger & #08050e/#f59fff fbcon renderer
    console.rs           COM1 UART, warm-reset RAM log ring (0x80000), fbcon line router
    fb.rs                UEFI GOP / Bochs VBE /dev/fb0 + full VT102 truecolor fbcon
    pci.rs               ECAM enumeration, PCI_BLOCKLIST, MSI/MSI-X, full libdrm-compatible sysfs
    drm/                 DRM core shared by both DRM drivers: minor registry (cardN/renderDN) + sysfs,
                         ioctl plumbing, event queues, master/auth, GEM handles, property tables,
                         modeinfo, dma-buf files and buffer mmaps (mod.rs); simpledrm (simpledrm.rs)
    drm_sync.rs          Binary + 64-bit timeline DRM_IOCTL_SYNCOBJ_* (0xC0..=0xCA) + sync_file FDs
    kexec.rs             In-place kernel hot-reload (`ferrite-kexec`) without firmware reboot
    arch/                PVH boot, GDT/IDT, MSI-X trap routing (vectors 32..=127), SMP, APIC
    mm/                  Buddy allocator (MAX_ORDER=15 -> 64 MiB), SLUB sheaves, vmalloc, 4-level paging, PAT WC/UC
    task/                EEVDF-like SMP scheduler, MWAIT/haltpoll idle, kthreads (64 KiB stacks under nvidia feature)
    fs/                  VFS, tmpfs, procfs, sysfs, devtmpfs, ext4 + jbd2, fat32, inotify
    nvme/                Multi-queue MSI-X NVMe driver + partition write-grant policy
    igc.rs / inet.rs     Intel I225-V 2.5GbE driver + smoltcp TCP/IP + kernel DHCP (/proc/net/pnp)
    usb/                 xHCI USB 3.x + HID inputbridge (/dev/input/event*)
    sound/               Intel HDA + ALSA-compatible PCM
    nvidia/              NVIDIA 620.73.04 OpenRM + NVKMS + nvidia-drm host layer:
      mod.rs             rm_init_rm(), nv_missing() persistent crash hook, /proc/driver/nvidia, /sys/module/*
      os.rs              Core RM OS interface (alloc, locks, printf, timers, MMIO, usercopy)
      gpu.rs             probe_gpus(), rm_init_adapter, MSI-X (9 vectors) + ISR bottom half, os_pci_*, DVSEC3 PDI
      mem.rs             NvAlloc page allocations, kernel/user mappings, user page pinning, identity DMA
      sched.rs           Nano timers, RC watchdog, completion wait queues, workqueues
      firmware.rs        GSP firmware loader (nv_get_firmware / nv_put_firmware)
      platform.rs        Temp files, device logging, and the ACPI/PM/I2C/NUMA/cgroup hooks answered "unsupported"
      dev.rs             /dev/nvidiactl, /dev/nvidia0, /dev/nvidia-uvm, BAR0/BAR1 & sysmem mmap_object
      params.rs          NVreg_* module parameters & /proc/driver/nvidia/params
      modeset.rs         All 61 nvkms_* callbacks, /dev/nvidia-modeset, nvKmsModuleLoad(), NvKmsKapiFunctionsTable
      drm_nv/            "nvidia-drm" Atomic KMS, GEM, PRIME dma-buf, DRM_IOCTL_NVIDIA_* (0x40..=0x5e), semsurf sync
      layout.c           Host C probe: prints NVIDIA's struct layouts, constants and version as Rust
      probe/             layout.c's helpers: probe.h macros, rmapi.c (RM SDK structs), <drm/drm.h> stand-in
      layout.rs          Typed Field<T> accessors + the generated nv_layout.rs
loader/                  UEFI PVH bootloader (ferrite-loader.efi)
user/                    rootfs init script, tools (ferrite-kexec, inputbridge), tests, cuda smoke
scripts/                 QEMU/OVMF boot, compare.sh (30/30 Linux parity), cuda-smoke.sh, fuzz/smoke suites
```

---

## 4. Building, Testing, and Hot-Reloading

Always ensure rustup nightly (`x86_64-unknown-none`) is first in `PATH`:
```sh
export PATH="$HOME/.cargo/bin:$PATH"
```

### Build Standard vs. NVIDIA Kernel
```sh
# NVIDIA RTX 5090 hardware-accelerated kernel (links nv-kernel.o + nv-modeset-kernel.o):
cd ~/ferrite/kernel && cargo build --release --features nvidia
cp ../target/x86_64-unknown-none/release/ferrite ../target/x86_64-unknown-none/release/ferrite-nvidia

# Standard lightweight kernel (no NVIDIA blobs):
cd ~/ferrite/kernel && cargo build --release
```

### Instant Self-Hosted Hot-Reload (Inside Ferrite OS)
Rebuild and jump directly into the new kernel in ~6 seconds without going through UEFI/BIOS:
```sh
cd ~/ferrite/kernel && cargo build --release --features nvidia
sudo ferrite-kexec ../target/x86_64-unknown-none/release/ferrite
```

### Stage to ESP (`/boot/EFI/ferrite/`)
```sh
objcopy --strip-debug target/x86_64-unknown-none/release/ferrite-nvidia /tmp/ferrite-nvidia.stripped
sudo cp /boot/EFI/ferrite/ferrite-nvidia /boot/EFI/ferrite/ferrite-nvidia.prev
sudo install -m 0755 /tmp/ferrite-nvidia.stripped /boot/EFI/ferrite/ferrite-nvidia
rm -f /tmp/ferrite-nvidia.stripped && sync
```

### Verification Suites (On a Host With QEMU/KVM)
```sh
# NVIDIA RM + NVKMS + libcuda smoke test (builds the nvidia kernel into target/nvidia
# unless FERRITE names one; exits non-zero on any failed check):
./scripts/cuda-smoke.sh < /dev/null

# 30/30 Linux ABI & behavior parity suite:
FERRITE=target/x86_64-unknown-none/release/ferrite ./scripts/compare.sh < /dev/null

# Real UEFI OVMF boot test of ferrite-nvidia (loads at 32 MiB):
NO_BUILD=1 FERRITE=target/x86_64-unknown-none/release/ferrite-nvidia \
  OVMF_DIR=build/ovmf-nv-test ./scripts/ovmf-boot.sh --smp 4 -m 2G build/cmp/tests.cpio "nvidia console=ttyS0"

# Additional stress & safety tests:
./scripts/fuzz-smp.sh
./scripts/ext4-jbd2-smoke.sh
./scripts/kexec-smoke.sh
./scripts/nvme-fence-smoke.sh
```

---

## 5. Logs, Diagnostics, and Boot Parameters

### Persistent Logs on Disk (`/var/log/`)
- **`/var/log/ferrite-nvidia.log`**: Written & ext4-checkpointed directly by the kernel at each NVIDIA bring-up stage (`nvidia::init start`, `pre-rm_init_adapter`, `rm_init_adapter OK/FAILED`, `nvidia::init complete`).
- **`/var/log/ferrite-panic.log`**: Written & ext4-checkpointed on any `nv_missing()` call or kernel panic (full `kmsg` + panic location/message).
- **`/var/log/ferrite-boot.log`**: Saved by `/init` on every boot (`cmdline`, `/proc/kmsg`, `lspci`, `lsusb`, `/dev/nvidia*`, `/dev/dri/*`, `nvidia-smi`, `vulkaninfo --summary`).
- **`/var/log/ferrite-sway.log`** / **`/run/user/1000/sway.log`**: Sway & `wlroots` output.
- Live kernel ring buffer: `cat /proc/kmsg` (or `dmesg`).

### Useful Kernel Command-Line Flags
| Flag | Effect |
| --- | --- |
| `ferrite.kernel=<name>` | Tell `loader.efi` which ELF under `\EFI\ferrite\` to boot (e.g. `ferrite-nvidia`) |
| `nvidia` | Initialize NVIDIA `620.73.04` RM + NVKMS + `nvidia-drm` in a dedicated `nvidia_init` kthread |
| `nvtrace` | Log every `/dev/nvidiactl` & `/dev/nvidia0` RM ioctl |
| `nvidia.noprobe` | Load RM/NVKMS core without probing physical PCI GPUs (Pixman/simpledrm fallback) |
| `ferrite.desktop` | Auto-launch Sway (`/usr/local/bin/desktop`) on boot |
| `ferrite.verbose` | Show raw `ram:`, per-device `pci:`, and partition `blk:` lines on `fbcon` |
| `ferrite.poweroff` | Diagnostic boot mode: save `/var/log/ferrite-boot.log` and power off cleanly |
| `ip=dhcp` | Start kernel DHCP client on wired NIC (`igc` / `virtio-net`) and populate `/proc/net/pnp` |
| `strace` | Trace user syscalls to kernel log |

---

## 6. Desktop, Browser, and `agy` Inside Ferrite OS

- **Desktop (`desktop` / `/usr/local/bin/desktop`)**:
  - When `/dev/nvidia0` + `/dev/dri/renderD128` exist, launches `sway --unsupported-gpu` with `WLR_RENDERER=gles2`, `GBM_BACKEND=nvidia-drm`, `WLR_RENDER_DRM_DEVICE=/dev/dri/renderD128`, `__EGL_VENDOR_LIBRARY_FILENAMES`, and `VK_ICD_FILENAMES` at the monitor's native EDID preferred mode (e.g. `7680x2160@120Hz`, `scale 1.333333`).
  - Override renderer/mode/scale via env: `WLR_RENDERER=vulkan|gles2|pixman`, `FERRITE_MODE=WxH@Hz`, `FERRITE_SCALE=1.333333`.
  - Sway keybinds: `Super+Enter` terminal (`foot`), `Super+d` launcher, `Super+Shift+q` close, `Super+Shift+e` exit.
- **Browser (`helium-ferrite`)**:
  - Located at `~/.local/bin/helium-ferrite` (wraps `/opt/helium-browser-bin` with native Wayland + Vulkan/ANGLE GPU acceleration when `/dev/dri/renderD128` is present).
  - `/usr/local/bin/xdg-open` routes `http://` and `https://` URLs directly to `helium-ferrite`.
- **Antigravity CLI (`agy`)**:
  - Installed at `~/.local/bin/agy` (`BROWSER=helium-ferrite`).
  - First-time auth: run `agy` inside Sway — it opens the Google OAuth flow in `helium-ferrite` (or prints the URL for manual browser completion & redirect paste if running on a plain TTY).
  - Config lives in `~/.gemini/antigravity-cli/settings.json`.
- **Networking**:
  - Kernel DHCP brings up the wired Intel I225-V interface automatically (`ip=dhcp`) and publishes DNS at `/proc/net/pnp` (symlinked to `/etc/resolv.conf`).
  - TLS CA certificates are at `/etc/ssl/certs/ca-certificates.crt` (`/etc/ca-certificates/extracted/tls-ca-bundle.pem`).
