# Bare-metal boot plan (research and critique, 2026-12-03)

**Recommendation:** a small Rust UEFI loader (uefi-rs; built as `loader/`, about 900 lines with zstd support), launched as a one-shot systemd-boot entry. It hands ferrite the same `start_info` struct as PVH plus the GOP framebuffer. kexec is rejected for anything that touches the GPU.

## Host facts (read-only inspection)

- **Board and boot:** MSI MEG Z690 ACE, BIOS 1.E0. systemd-boot 257.7 on the 1 GiB ESP at `/boot` (nvme0n1p1 on the SN850X).
- **Secure Boot:** reported "enabled (user)", but unsigned images run because MSI's image execution policy is "Always Execute" ([BleepingComputer](https://www.bleepingcomputer.com/news/security/msi-accidentally-breaks-secure-boot-for-hundreds-of-motherboards/)).
- **Disk encryption:** the root disk is LUKS with a typed passphrase and no TPM binding. Every return to Arch needs someone at the keyboard.
- **One-shot boot:** `LoaderEntryOneShot` is cleared once read ([systemd.io](https://systemd.io/BOOT_LOADER_INTERFACE/)), so pressing reset returns to Arch.
- **Round trip time:** firmware takes 22 s and the loader 3 s. A ferrite-to-Arch round trip is about 2 minutes plus typing the passphrase, so most work stays in QEMU.
- **Graphics and console:** no integrated GPU is visible, so the GOP framebuffer is on the RTX 5090. Linux sees a 16550A at 0x3f8, but whether the board has a COM header is unconfirmed.

## Paths compared

| Path | Verdict | Reason |
|---|---|---|
| (a) uefi-rs loader | Chosen | Small; already planned in ARCHITECTURE.md; no third-party code on the ESP |
| (b) Limine | Rejected | Its only advantage is SMP startup, and ferrite needs its own INIT-SIPI path for QEMU anyway |
| (c) EFI stub | Rejected | Option (a) built into the kernel image, gaining only `kexec_file_load` |
| (d) kexec | Rejected | Leaves the 5090 used; recovering needs FLR, which is broken on this card and needs a power cycle ([Tom's Hardware](https://www.tomshardware.com/pc-components/gpus/rtx-5090-pro-6000-bug-forces-host-reboot)); no GOP framebuffer |
| (e) GRUB multiboot2 | Rejected | Legacy |

A cold UEFI boot leaves the GPU in the state NVIDIA's RM expects. The GOP framebuffer disappears once RM takes the display.

## Seeing panics

In order of effort:
1. GOP framebuffer console.
2. Port 0x80 codes.
3. A RAM log ring at a fixed address that survives a warm reset (MemoryOverwriteRequestControl=0), replayed at the next ferrite boot.
4. COM1, if the board has a header.
5. UDP logging over the I225-V.

Ferrite must never call `SetVariable` and never write the ESP.

## Stages

| Stage | Work | Test |
|---|---|---|
| 0 | Loader and PVH entry, tested in QEMU with OVMF | Done 2026-12-04: suite passes under OVMF and PVH (see below) |
| 1 | Bare-metal hello | Banner on screen; reset returns to Arch |
| 2 | Panic path | Panic visible; ring replayed at next boot |
| 3 | ACPI and timers; IOMMU protected-memory regions cleared | Ticks |
| 4 | PCI with a hard blocklist by model (vendor/device/subsystem ID): the SN850X Linux drive and the SPI flash controller are never touched. The Samsung 990 PRO is no longer blocked (2026-12-05): its 1 TiB `ferrite` partition (p5) is the only part of it ferrite may write, via `nvme.rw=PARTUUID=`. The on-board Intel I225-V Ethernet ports are unblocked (2026-12-05): `igc` never writes NIC flash/EEPROM and automatically selects the link-up port (`igc.bdf=` overrides), with `ip=dhcp` supplying IPv4/route/DNS via `/proc/net/pnp` and `/etc/resolv.conf` | Device list matches `lspci -nn` from Arch; `ip=dhcp` brings up network + DNS |
| 5 | 5090 handed to RM | RM reports VRAM and GSP; `nvidia-smi` |

## Needs the owner's approval

- Writing `EFI/ferrite/loader.efi` and `loader/entries/ferrite.conf` to the ESP, once.
- `bootctl set-oneshot` before each test boot.
- Any BIOS change.
- Each reboot.

## Stage 0 status (2026-12-04)

### How the loader boots ferrite

`loader/` is a UEFI application (Rust, uefi-rs 0.41, ruzstd 0.9). systemd-boot starts it; it reads `\EFI\ferrite\` on the same volume and enters the kernel through the PVH entry that QEMU's `-kernel` uses, so the kernel needs no UEFI code.

| Step | What the loader does |
|---|---|
| Files | Reads `ferrite` (kernel ELF), `initramfs.cpio.zst` or else `initramfs.cpio`, and `cmdline.txt`. Reads print their time and MB/s. Options passed by the boot manager (a systemd-boot entry's `options` line) replace `cmdline.txt`. |
| Kernel | Allocates the exact physical pages of the PT_LOAD segments (today 0x200000–0x3d1000) with AllocatePages(AllocateAddress). If the firmware holds any of them, it prints the firmware's map for that range and returns to systemd-boot after 15 s. The entry point comes from the Xen ELF note of type 18. |
| Initramfs | A `.zst` file is decompressed before ExitBootServices, straight into allocated pages. The plain cpio goes below 4 GiB if it fits there, else into the lowest free range above 4 GiB. |
| start_info | PVH `hvm_start_info` (magic 0x336ec578, version 1) with the cmdline, one module, the ACPI 2.0 RSDP and an E820 map converted from the UEFI map. Free, boot-services and loader memory become RAM (1); ACPI reclaim becomes 3, ACPI NVS 4, unusable 5, and everything else 2. The pages holding start_info and the cmdline are marked reserved, because the kernel keeps a pointer into the cmdline for its whole life. |
| Framebuffer | Keeps the firmware's GOP mode and appends `efifb=<base>,<width>,<height>,<stride px>,<bgrx\|rgbx>` to the cmdline. It prints every GOP handle's mode. |
| Hand-off | ExitBootServices, retried once with a fresh map key, then a trampoline page below 4 GiB. The trampoline switches to compatibility mode, turns paging off, clears EFER.LME, sets CR4=0 and CR0=PE\|ET, and jumps to the entry with EBX = start_info. One line goes to COM1 just before the jump. |

The loader never calls SetVariable and never writes to a disk. It disarms the boot manager's 5-minute watchdog.

### What QEMU with OVMF has proven

Commands, run from the repo root (pin with `taskset -c 0-7` on the shared box):

```sh
./scripts/ovmf-boot.sh -m 4G --smp 4 build/cmp/tests.cpio    # one boot, serial on stdio
OVMF=1 ./scripts/compare.sh                                   # the suite, both kernels under OVMF
INITRD=build/devroot/initramfs.cpio.zst ./scripts/ovmf-boot.sh -m 12G --smp 4 --timeout 300
./scripts/ovmf-boot.sh --tcg -m 2G build/cmp/tests.cpio      # TCG smoke
```

Every row below boots through the loader and runs the 30-test suite from `/init`.

| Configuration | Result |
|---|---|
| KVM, `-cpu host,+invtsc`, smp 1 and 4, 4 GiB | 30 of 30 tests ran, all exit 0 |
| KVM, smp 1 and 4, 32 GiB (RAM above 4 GiB, holes) | 30 of 30. The boot takes 30 s, but the PVH boot of the same kernel at 32 GiB does too, so the time is in the kernel or host, not the loader |
| KVM, `-cpu host,-kvmclock`; `host,+invtsc,-kvmclock`; `host,+invtsc,-kvmclock,-hypervisor` (smp 4) | 30 of 30; TSC still read as 2112 MHz |
| 2.67 GB initramfs (tests plus gcc, /usr/include and rustlib), zstd -19 --long=27 to 394 MB, 12 GiB, smp 4 | Read 1.2 s, decompression 15.8 s (about 170 MB/s on this i7-13700), placed above 4 GiB, 92,052 entries unpacked, 30 of 30 |
| `OVMF=1 ./scripts/compare.sh` | PASS 30/30 (was 29/30 until 2026-12-05: pci.sh differed because ferrite printed the e1000e's unassigned ROM BAR, 0xfffc0000; ferrite now assigns it as Linux does) |
| `./scripts/compare.sh` (PVH, unchanged path) | PASS 30/30 |
| TCG, `-cpu max`, smp 1 and 2 | The loader and the early kernel work; the kernel panics with #UD on INVPCID before `/init`. The PVH boot under TCG fails the same way |

Under OVMF the kernel prints the same lines as under PVH, with three differences. The RAM list has more pieces (nine ranges against three with 1 GiB of RAM). The cmdline carries `efifb=0x80000000,1280,800,1280,bgrx`. Bochs VBE sits at OVMF's BAR address, 0x80000000 rather than 0xfd000000.

### Kernel issues found (kernel/src belongs to the kernel session)

| Where | Problem | Suggested fix |
|---|---|---|
| kernel/src/main.rs:55 | Fixed 2026-12-04 (`895c729`). `max_phys` is the end of the highest *usable* RAM range, which excludes the initramfs. An initramfs at the top of RAM lies outside the direct map, and cpio unpack page-faults (seen at 0xffff800300000000). The loader now avoids the top of RAM. | `max_phys = max(max_phys, bi.initrd.0 + bi.initrd.1)` |
| kernel/src/mm/paging.rs:46 (and :75) | Fixed 2026-12-04 (`169c64d`). INVPCID is used without checking CPUID.(7,0):EBX[10]; CR4.PCIDE is set without checking CPUID.1:ECX[17] on the BSP (smp.rs:208 checks it for APs). #UD under TCG. The i7-13700 has both, so tomorrow is unaffected. | Check both bits. Without INVPCID, flush with a CR3 write; without PCID, leave PCIDE clear. |
| kernel/src/pci.rs (`assign_roms`) | Fixed 2026-12-05. A ROM BAR the firmware left unassigned (0xfffc0000 under OVMF, inside the flash) now gets the lowest size-aligned address in the 32-bit host bridge window that no memory-map range or BAR uses, as Linux's `pci_assign_unassigned_resources` does; decode stays off. | Without AML the window is inferred: from the end of the memory map below the lowest 32-bit BAR up to ECAM |
| kernel/src/bootinfo.rs:16-19 | The RAM list holds at most 32 ranges and drops the rest silently. OVMF gives 10, and this board's E820 has 4 RAM ranges, so it is fine today. | Warn when a range is dropped |
| kernel/src/power.rs:7-10 | Panic and poweroff write QEMU's ports (0xf4, 0x604, 0xB004). On real hardware the PM1a block is elsewhere (FADT), so a panic just halts. | Use FADT PM1a_CNT and SLP_TYP from \_S5 |
| kernel/src/fb.rs (efifb) | Fixed 2026-12-04 (`895c729`: `paging::ioremap`, write-combining). On this machine the GOP framebuffer lies in the 5090's BAR1 at 0x40_0000_0000 (256 GiB), above all RAM, so the direct map does not cover it. | Map the efifb range explicitly (write-combining) rather than through `p2v` |

### Host facts for the real boot (read without root)

- E820 under Linux: RAM is 0x100000–0x44ef4fff (about 1.1 GiB) and 0x1_0000_0000–0x20_ad7f_ffff (about 126 GiB), so a big initramfs lands above 4 GiB as in the test. The kernel's physical range 0x200000–0x3d1000 lies inside that first RAM range, but the firmware may still hold pages there as boot-services data. If it does, the loader stops with a map of the conflict.
- The firmware hands off in xAPIC mode (Linux enables x2APIC itself), and APIC IDs fit in 8 bits.
- VT-d is on with "platform opt in" (DMA protection). Protected-memory regions may block device DMA (xHCI, NVMe) until the kernel clears them; that is Stage 3.
- COM1 at 0x3f8 is a 16550A. TSC is 2112 MHz.

## Ferrite's disk (2026-12-05)

The Samsung 990 PRO (Windows) was shrunk from Linux to make a 1 TiB GPT partition named `ferrite` (p5, between the Windows volume and its recovery partition). Windows' own `chkdsk /f` ran first, from the drive's WinRE image booted in a QEMU VM, because `ntfsresize` found free-space bitmap errors; it needed 0 data relocations. p5 is ext4 made with `mkfs.ext4 -L ferrite -b 4096 -m 0 -O ^has_journal,^metadata_csum -E lazy_itable_init=0`, the features ferrite writes.

Ferrite sees the drive as `/dev/nvme0n1` (the SN850X is blocked) and the partition as `/dev/nvme0n1p5`. It may write only there, and only with `nvme.rw=PARTUUID=<p5's PARTUUID>` in `cmdline.txt` (`blkid -s PARTUUID -o value /dev/<p5>` under Linux). Without it, or if the two GPT copies disagree, the drive is read-only. Tested without risk by booting ferrite in QEMU on the whole real drive with `-drive ...,snapshot=on`: the grant covered exactly p5's sectors, raw writes to the MBR, the Windows and recovery partitions and the sector before p5 were refused, and ext4 on p5 mounted read-write.

p5 is also ferrite's root filesystem, a real Arch userland: `scripts/mkrootfs.sh <mounted p5>` (from Linux, as a normal user; pacstrap runs through sudo) installs the packages in `user/rootfs/packages` (base-devel, Rust, Python, git, curl, openssh, nvim, tmux, Sway, foot, ...) and ferrite's own files: `/init` (mounts /proc, /sys, tmpfs /tmp and /run, links /etc/resolv.conf to /proc/net/pnp when the kernel's DHCP client provides it, and keeps a zsh on the console), the `desktop` command, Sway and foot configs, `inputbridge`, and the Ferrite name and logo (`/usr/lib/os-release`, kept across `pacman -Syu` by `NoUpgrade`). `mkrootfs.sh -f` reinstalls only ferrite's files.

`desktop` starts Sway on `/dev/dri/card0`, the kernel's KMS driver on the firmware framebuffer (`kernel/src/drm.rs`, like Linux's `simpledrm`: dumb buffers, PRIME, legacy modesetting, 60 Hz flip events), rendering on the CPU (pixman). `user/inputbridge` grabs the USB keyboard and mouse (EVIOCGRAB, so keystrokes stop reaching the console) and replays them into Sway (virtual-keyboard, virtual-pointer); there is no udev, so libinput is not used. When the compositor closes the device, the text console takes the screen back. Super+Return opens a terminal, Super+D the launcher, Super+Shift+E returns to the console. `scripts/desktop-smoke.py <image>` checks all of it in QEMU with real USB key and mouse events. GPU rendering on the RTX 5090 needs the NVIDIA driver's display engine behind the same KMS interface; until then everything is drawn by the CPU.

Two systemd-boot entries share the loader:

| Entry | Command line | Userland |
|---|---|---|
| `ferrite` | `cmdline.txt`: `console=tty0 ip=dhcp nvme.rw=PARTUUID=<p5> root=/dev/nvme0n1p5` | p5, persistent |
| `ferrite (initramfs)` | entry `options`: `console=tty0 ip=dhcp nvme.rw=PARTUUID=<p5>` | the in-memory initramfs, the fallback if the disk root fails to mount |
| `ferrite: RTX 5090 GSP boot test` | entry `options`: the `cmdline.txt` line plus `nv_rs.boot ferrite.poweroff` | p5; boots the GPU, saves the log, powers off |

**RTX 5090 GSP boot test.** The `/boot` kernel is built with `--features nvdriver`; without `nv_rs.boot` that only probes the GPU read-only. With it, `nv_rs::init` (after the root mounts, before `/init`) first calls `fb::detach()`, which ends every write to the firmware framebuffer (it lives in the 5090's BAR1, which GSP-RM takes over: fbcon, `/dev/fb0` and DRM presents stop), then runs the FSP/GSP-FMC/GSP-RM boot (`nv_rs/gsp.rs`) with the 580.178.04 firmware under p5's `/usr/lib/firmware/nvidia` (extracted from NVIDIA's driver package as in nvdriver-architecture.md, never committed). `/init` writes the kernel log to `/var/log/ferrite-boot.log` and, because of `ferrite.poweroff`, powers off. The screen goes dark at the GSP boot; read the log from Linux afterwards (`debugfs -R 'cat /var/log/ferrite-boot.log' <p5>`). Power the machine off fully before going back to Linux's driver: the 5090 does not recover reliably from a warm reset.

Both were booted end to end in QEMU with OVMF, systemd-boot and the real drive attached with `snapshot=on`. Known issue: `tty` reports "not a tty" on the console because `/dev/ttyS0`'s device and inode numbers differ from the console's; job control and Ctrl-C work.

Known limits: no journal, so after a crash run `e2fsck` on p5 from Linux; each I/O copies through a 256 KiB DMA buffer per queue; ferrite has no IOMMU driver, so a buggy DMA address could still corrupt RAM (never disk outside the grant).

## Bare-metal boot steps

1. Build the ESP files in the ferrite checkout (no root). Use the initramfs you want, for example the interactive zsh one that `scripts/bare-metal-smoke.sh` builds, with the release kernel:
   ```sh
   ./scripts/bare-metal-smoke.sh </dev/null
   FERRITE=target/x86_64-unknown-none/release/ferrite ./scripts/ovmf-boot.sh --esp-only build/bare-metal-smoke.cpio console=tty0
   ```
   This leaves `build/ovmf/esp/EFI/ferrite/` holding `loader.efi`, `ferrite` (debug info stripped), `initramfs.cpio.zst` and `cmdline.txt`. Optionally boot the same files once more under OVMF first by running the same command without `--esp-only`. The ESP has about 750 MB free.
2. Copy them to the ESP:
   ```sh
   sudo mkdir -p /boot/EFI/ferrite
   sudo cp build/ovmf/esp/EFI/ferrite/* /boot/EFI/ferrite/
   ```
   If both `initramfs.cpio.zst` and `initramfs.cpio` end up there, the loader uses the `.zst`.
3. Add the boot entry, once:
   ```sh
   printf 'title   ferrite\nefi     /EFI/ferrite/loader.efi\n' | sudo tee /boot/loader/entries/ferrite.conf
   ```
4. Arm a single boot of it, then reboot:
   ```sh
   sudo bootctl set-oneshot ferrite.conf
   sync; systemctl reboot
   ```
5. To get back to Arch, press reset: the one-shot entry is used up, so systemd-boot boots `arch-linux.conf`. If the loader fails, it prints why and returns to systemd-boot after 15 s.

What to look for on screen: the `ferrite-loader:` lines, especially the `GOP n:` lines, the kernel range and the initramfs read and decompression times. After ExitBootServices the screen keeps the last firmware image until the kernel draws on the efifb framebuffer. With a COM1 cable, the line `ferrite-loader: N E820 entries; entering ferrite` and the kernel's serial console follow.
