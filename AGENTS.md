# AGENTS.md — Ferrite OS Agent Context & Operating Manual

Welcome! If you are running inside **Ferrite OS** (via `agy` or another agent CLI), you are living natively inside a from-scratch **Rust x86-64 Linux-ABI-compatible operating system** that self-hosts its own Rust toolchain, Wayland desktop (`labwc` + `foot` + `thunar` + `ferrite-settings`), Chromium browser (Helium), wired Ethernet, NVMe + ext4/jbd2 root filesystem, and NVIDIA Open GPU Kernel Modules (`620.73.04`).

Read this file and [docs/ROADMAP.md](docs/ROADMAP.md) first so you have the full architecture, steering thesis, verification roadmap, safety rules, and workflows without having to rediscover them.

---

## 1. Two-Repository Architecture

- **Kernel (`ferrite`, `github.com/lxe/ferrite`)**: `#![no_std]` Rust x86-64 kernel (`kernel/`), UEFI→PVH bootloader (`loader/`), Ring-3 vDSO (`vdso/`), kernel ABI & benchmark suite (`tests/`), formal concurrency/parser models (`tools/ferrite-model/`), and QEMU verification scripts (`scripts/`).
- **Desktop & Userland (`ferrite-userland`, `github.com/lxe/ferrite-userland`)**: Arch/AUR-style `PKGBUILD`s (`packages/`), patched `wlroots 0.20.2` + `labwc 0.20.3` with quartic squircle corners and drop shadows, `Ferrite-Dark` GTK3/`labwc` theme, `Ferrite-Icons`, `04-Counter` obsidian wallpaper, `ferrite-settings` (GTK3 Rust), `ferrite-yapyap` (push-to-talk Whisper dictation), `ferrite-bar` (Wayland taskbar/tray), `ferrite-bwrap` shim, and rootfs bootstrap (`rootfs/`).
- **Userspace Root (bare metal `nvme0n1p5`)**: Arch-derived Linux userspace with `zsh`, `git`, `ripgrep`, `fd`, `btop`, `fastfetch`, `gcc`/`cc`, `llvm`/`objcopy`, rustup nightly (`x86_64-unknown-none`), patched `labwc`, `foot`, `fuzzel`, `thunar`, Helium (`~/.local/bin/helium-ferrite`), `agy` (`~/.local/bin/agy`), and NVIDIA `620.73.04` userspace + Blackwell GSP firmware.

---

## 2. Hard Safety Rules (NEVER Violate)

1. **PCI Blocklist & NVMe Write Fence**:
   - `kernel/src/pci.rs` (`PCI_BLOCKLIST`) explicitly blocks the host Linux LUKS NVMe drive and motherboard SPI flash controller from BAR sizing, decoding, or driver binding. **Never remove or weaken `PCI_BLOCKLIST`.**
   - `kernel/src/nvme/policy.rs` enforces strict partition-range write grants (`nvme.rw=PARTUUID=...`); all other LBAs remain strictly read-only. **Never bypass NVMe write-grant checks.**
2. **Never Hardcode NVIDIA Header Constants**:
   - Every NVIDIA struct offset and size, enum value, flag bit, ioctl number, status code, and version string used in `kernel/src/nvidia/` comes from NVIDIA's headers through `kernel/src/nvidia/layout.c` (plus `probe/rmapi.c`), compiled and run by `kernel/build.rs`.
   - Struct members are typed `Field<T>` values (`kernel/src/nvidia/layout.rs`). Read and write them with `.get`/`.set` on byte images and `.read`/`.write` on raw pointers.
   - The NVIDIA release is pinned once in `NV_VERSION` in `kernel/build.rs` (`620.73.04`). `scripts/fetch-nvidia.sh` fetches that tag and verifies its commit.
3. **Keep Serial / `kmsg` / Logs Pure Plain Text**:
   - COM1 serial, `/proc/kmsg`, and `/var/log/ferrite-*.log` must never contain ANSI escape codes. All boot colorization lives strictly in `kernel/src/klog.rs` → `fbcon`.
4. **Zero PII in Public Repositories**:
   - Never commit personal names, email addresses, OAuth/API tokens, private LAN IPs, hardware serials, MAC addresses, or credentials into `ferrite` or `ferrite-userland`.
5. **Always Preserve `.prev` Boot Backups**:
   - When updating `/boot/EFI/ferrite/ferrite-nvidia` or `ferrite`, keep `.prev` backups intact and never alter the default host Arch boot entry.

---

## 3. Kernel Repository Map (`/home/lxe/ferrite`)

```
kernel/
  build.rs               Selects linker.ld (2 MiB) or linker-nvidia.ld (32 MiB); links
                         nv-kernel.o + nv-modeset-kernel.o + nv_stubs.o; runs layout.c probe
  src/
    main.rs              kmain, deferred kthread NVIDIA init, persist_log(), safe bare-metal panic halt
    klog.rs              Structured 5-stage boot logger & fbcon renderer
    console.rs           Async COM1 TX ring, warm-reset RAM log ring (0x80000), fbcon line router
    fb.rs                UEFI GOP / Bochs VBE /dev/fb0 + VT102 truecolor fbcon
    pci.rs               ECAM enumeration, PCI_BLOCKLIST, MSI/MSI-X, libdrm-compatible sysfs
    drm/                 Shared DRM core (mod.rs) + simpledrm (simpledrm.rs)
    drm_sync.rs          Binary + 64-bit timeline DRM_IOCTL_SYNCOBJ_* + sync_file FDs
    hwmon.rs             /sys/class/hwmon, thermal_zone, powercap (coretemp, RAPL, NVMe SMART, NCT6687)
    kexec.rs             In-place kernel hot-reload (`ferrite-kexec`) without firmware reboot
    arch/                PVH boot, GDT/IDT, MSI-X trap routing (vectors 32..=127), SMP, x2APIC
    mm/                  Buddy allocator (MAX_ORDER=15), Bonwick sheaf slabs, vmalloc, 4-level paging, PAT
    task/                Per-CPU SMP scheduler, MWAIT/haltpoll idle, kthreads, 2,048 recycled PTYs
    uapi/                Typed Linux x86_64 UAPI structs and constants
    syscall/             Linux x86_64 syscall dispatch & fs/ipc/net/signal/vm implementations
    fs/                  VFS, tmpfs, procfs, sysfs, devtmpfs, extent-based ext4 (depth 0..=5) + jbd2, fat32
    nvme/                Multi-queue MSI-X NVMe driver + partition write-grant policy + yielding SMART
    net/                 virtio-net, Intel I225-V and I225-LM (igc.rs), smoltcp TCP/IP, DHCP, AF_UNIX, AF_NETLINK
    usb/                 xHCI 1.1, hubs, HID -> evdev, USB Mass Storage, UVC webcam
    sound/               ALSA major 116, FerriteMix, virtio-sound, Intel HDA, full-duplex UAC1/UAC2
    nvidia/              NVIDIA 620.73.04 OpenRM + NVKMS + nvidia-drm host layer
    nv_rs/               Clean-room #![no_std] nvdriver adapter (--features nvdriver)
loader/                  UEFI PVH bootloader (ferrite-loader.efi)
vdso/                    Userspace vDSO (clock_gettime, gettimeofday, time, getcpu, getrandom)
tests/                   Kernel ABI regression tests, ALSA tests, microbenchmarks, CUDA/nvrs/kexec smoke
tools/ferrite-model/     Host-side Loom concurrency models and Kani/CBMC formal proofs
third_party/smoltcp/     Thin smoltcp fork with neighbor-discovery rate limiting
scripts/                 QEMU/OVMF boot, test-all.sh, compare.sh, soak-desktop.sh, verify-models.sh, fetch-userland.sh
```

---

## 4. Building, Testing, and Hot-Reloading

Always ensure rustup nightly (`x86_64-unknown-none`) is first in `PATH`:
```sh
export PATH="$HOME/.cargo/bin:$PATH"
```

### Build Kernel Profiles
```sh
cargo build                                   # Debug
cargo build --release                         # Standard lightweight kernel (QEMU / simpledrm)
cargo build --release --features nvidia       # Bare-metal RTX 5090 kernel (OpenRM + NVKMS)
cargo build --release --features lockdep      # Runtime lock-order checking
```

### Instant Self-Hosted Hot-Reload (Inside Ferrite OS)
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

### Verification Suites (Host With QEMU/KVM)
```sh
./scripts/test-all.sh                         # Full 9-suite automated sweep
./scripts/compare.sh                          # 36-test Linux-differential ABI suite
./scripts/soak-desktop.sh                     # 24-vCPU desktop soak under --features lockdep
./scripts/verify-models.sh                    # Host-side Loom + Kani formal checks
./scripts/cuda-smoke.sh                       # NVIDIA RM + NVKMS + libcuda smoke
./scripts/ovmf-boot.sh --smp 4 -m 2G build/cmp/tests.cpio "console=ttyS0"
```

---

## 5. Logs, Diagnostics, and Boot Parameters

### Persistent Logs on Disk (`/var/log/`)
- **`/var/log/ferrite-nvidia.log`**: Checkpointed directly by the kernel at each NVIDIA bring-up stage.
- **`/var/log/ferrite-panic.log`**: Checkpointed on any `nv_missing()` call or kernel panic.
- **`/var/log/ferrite-boot.log`**: Saved by `/init` on every boot (`cmdline`, `/proc/kmsg`, `lspci`, `lsusb`, `/dev/nvidia*`, `/dev/dri/*`, `nvidia-smi`, `vulkaninfo --summary`).
- **`/var/log/ferrite-labwc.log`** / **`/run/user/1000/labwc.log`**: `labwc` + `wlroots` output.
- Live kernel ring buffer: `cat /proc/kmsg` (or `dmesg`).

### Useful Kernel Command-Line Flags
| Flag | Effect |
| --- | --- |
| `ferrite.kernel=<name>` | Tell `loader.efi` which ELF under `\EFI\ferrite\` to boot (e.g. `ferrite-nvidia`) |
| `nvidia` | Initialize NVIDIA `620.73.04` RM + NVKMS + `nvidia-drm` in a dedicated `nvidia_init` kthread |
| `nvtrace` | Log every `/dev/nvidiactl` & `/dev/nvidia0` RM ioctl |
| `nvidia.noprobe` | Load RM/NVKMS core without probing physical PCI GPUs (Pixman/simpledrm fallback) |
| `ferrite.desktop` | Auto-launch `labwc` (`/usr/local/bin/desktop`) on boot |
| `ferrite.scale=<f>` | Override fractional output scaling (default `1.3333334` on 57" ultrawide) |
| `ferrite.verbose` | Show raw `ram:`, per-device `pci:`, and partition `blk:` lines on `fbcon` |
| `ferrite.poweroff` | Diagnostic boot mode: save `/var/log/ferrite-boot.log` and power off cleanly |
| `ip=dhcp` | Start kernel DHCP client on wired NIC (`igc` / `virtio-net`) and populate `/proc/net/pnp` |
| `strace` | Trace user syscalls to kernel log |

---

## 6. Desktop & Userland Workflow (`~/ferrite-userland`)

- **Desktop (`desktop` / `/usr/local/bin/desktop`)**: launches patched `labwc` (`WLR_RENDERER=gles2`, `GBM_BACKEND=nvidia-drm`, `Ferrite-Dark` theme, `ferrite-bar`, `ferrite-yapyap`) with automatic Pixman fallback.
- **Rebuilding desktop apps, themes, or patched `labwc`/`wlroots`**:
  ```sh
  cd ~/ferrite-userland
  make packages                # Build all 5 Arch .pkg.tar.zst packages into dist/
  make install-user            # Install user-local apps/theme/icons/labwc config into ~/.local & ~/.config
  ```
- **Shortcuts**: `Super+Enter` terminal (`foot`), `Super+D` launcher (`fuzzel`), `Super+E` files (`thunar`), `Super+,` Settings (`ferrite-settings`), `Super+B` browser (`helium-ferrite`), `Super+Shift+S` screenshot (`ferrite-shot`), `Super+Q` close, `Super+Shift+E` exit.
