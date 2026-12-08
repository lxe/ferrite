# Real-OS & Performance Roadmap: Algorithms and Design Plan

**Goal:** Move Ferrite from a QEMU/initramfs demo to a bare-metal-capable, persistent-storage, high-scalability Rust OS kernel — adopting modern, low-complexity algorithms without importing Linux's legacy abstractions (`kobject`, `workqueue.c`, `blk-mq` elevators, `ACPICA`, `ext2` indirect blocks, or `SLUB` lockless complexity).

---

## 1. Algorithmic Foundations (Primary-Source Research)

### 1.1 Bare-Metal Firmware & Power (`bootinfo.rs`, `power.rs`, `paging.rs`)
- **ACPI FADT `PM1a_CNT` / `_S5_` Poweroff (no AML interpreter):**
  1. Locate FADT (`"FACP"`) via existing `bootinfo::acpi_table(rsdp, b"FACP")`.
  2. Read `PM1a_CNT_BLK` (offset 64, u32), `PM1b_CNT_BLK` (offset 68, u32), `DSDT` (offset 40, u32; or `X_DSDT` at offset 140 if revision >= 2 and non-zero), `SMI_CMD` (offset 48, u32), `ACPI_ENABLE` (offset 52, u8), `Flags` (offset 112, u32), `RESET_REG` GAS (offset 116, 12 bytes), and `RESET_VALUE` (offset 128, u8).
  3. Scan the DSDT bytes (starting at offset 36) for `b"_S5_"` preceded by NameOp (`0x08`) or scope prefix, then decode the immediately following `PackageOp` (`0x12`): skip PkgLength (1–4 bytes encoded in bits `[7:6]` of lead byte) and NumElements (1 byte), then decode the first two integer elements (`ZeroOp=0x00`, `OneOp=0x01`, `BytePrefix=0x0A + u8`, `WordPrefix=0x0B + u16`) as `slp_typ_a` and `slp_typ_b`.
  4. On `poweroff`: write `((slp_typ_a & 7) << 10) | (1 << 13)` to `PM1a_CNT_BLK` (and `PM1b_CNT_BLK` if non-zero), keeping QEMU `0xf4`/`0x604`/`0xB004` fallbacks.
  5. On `reboot`: if `Flags & (1 << 10)` (`RESET_REG_SUP`), write `RESET_VALUE` to `RESET_REG` (space ID `1` = I/O port, `0` = MMIO), falling back to `0xcf9` / `0x64`.
- **Intel VT-d DMAR PMR Disable (prevents firmware DMA blocks on bare metal):**
  1. Locate `"DMAR"` ACPI table (`bootinfo::acpi_table(rsdp, b"DMAR")`).
  2. Walk remapping structures starting at offset 48; for each DRHD (`type == 0`), map its 4 KiB MMIO register base (`offset + 8`, u64) uncached via `ioremap`.
  3. Check `CAP_REG` (`+0x08`, u64): bits 39 (`PLMR`) and 40 (`PHMR`). If either is set, read `PMEN_REG` (`+0x64`, u32); if bit 31 (`EPM`) or bit 0 (`PRS`) is set, clear bit 31 (`EPM = 0`), write `PMEN_REG`, and poll until bit 0 (`PRS`) clears (bounded timeout).
- **CPUID Guards for `PCID` / `INVPCID` (`paging.rs`):**
  - Cache `HAS_PCID` (`CPUID.(1,0):ECX[17]`) and `HAS_INVPCID` (`CPUID.(7,0):EBX[10]`) once on BSP boot. Skip `CR4.PCIDE` when `!HAS_PCID`; fall back to a CR3 reload in `invpcid_single()` when `!HAS_INVPCID` (fixes `#UD` under QEMU TCG).

### 1.2 Minimal Kernel Threads & Per-CPU Workqueue (`task/kthread.rs`)
- **Avoid Linux `workqueue.c`:** No unbound pools, rescuer threads, or workqueue flags.
- **Algorithm:**
  - `kthread::spawn(name, fn_ptr)`: creates a `Task` attached to `KERNEL_MM` with a fresh kernel stack whose initial `switch_stack` frame lands in a tiny `kthread_trampoline` (enables interrupts, runs the boxed closure `Box<dyn FnOnce() + Send>`, then exits cleanly).
  - One lightweight `WorkQueue`: a single `SpinLock<VecDeque<Box<dyn FnOnce() + Send>>>` + `WaitQueue` drained by a single sleeping `kworker` kernel thread. IRQ handlers (xHCI Port Status Change, ALSA xruns, NVMe recovery) push a job and `wake_one()` without holding any driver lock across execution.

### 1.3 Native PCIe NVMe 1.4/2.0 Driver (`nvme.rs`)
- **Algorithm (per-CPU lock-free I/O queues, zero SCSI/elevator midlayer):**
  1. Probe PCI class `0x010802` (NVMe), enable bus mastering, `ioremap` BAR0 uncached.
  2. Read `CAP` (`+0x00`, u64): `MQES` (bits 15:0, max queue entries - 1), `DSTRD` (bits 35:32, doorbell stride = `4 << DSTRD`), `TO` (bits 31:24, timeout in 500ms units).
  3. Controller reset: clear `CC.EN` (`+0x14` bit 0), poll `CSTS.RDY` (`+0x1C` bit 0) == 0.
  4. Allocate physically contiguous 4 KiB Admin SQ (64 × 64B) and Admin CQ (64 × 16B). Program `AQA` (`+0x24`), `ASQ` (`+0x28`), `ACQ` (`+0x30`). Set `CC` = `EN | IOSQES(6) | IOCQES(4)` (`(4 << 20) | (6 << 16) | 1`), poll `CSTS.RDY == 1`.
  5. Admin commands: `Identify Controller` (CNS=1), `Identify Namespace 1` (CNS=0, NSID=1 → sector count `NSZE`, active LBA format `FLBAS` → `LBADS` sector size), `Set Features (0x07 Number of Queues)` requesting `ncpus` SQ/CQ pairs.
  6. Allocate per-CPU I/O CQ + SQ pairs (up to `min(ncpus, controller_max)`), each with its own MSI-X vector (or shared NVMe MSI-X vector), `Create IO CQ` (opcode `0x05`, `PC | IEN`), `Create IO SQ` (opcode `0x01`, `PC`, bound to matching CQ ID).
  7. **PRP1/PRP2 scatter-gather:** For transfers spanning >2 pages, populate a per-queue DMA PRP list page (512 × u64 = up to 2 MiB per single NVMe command!).
  8. **Phase-tag completion:** Hardware toggles bit 0 of CQE `status` on each CQ wrap; ring CQ head doorbell `0x1000 + (2*qid + 1) * stride` after draining completions.
  9. Register `/dev/nvme0n1` (block major `259`, minor `0`) via `blk::register_named`.

### 1.4 Minimal Modern On-Disk Filesystems (`fs/ext4.rs`, `fs/fat32.rs`)
- **Extent-Only `ext4` (no legacy ext2 indirect blocks, no `buffer_head`):**
  - Parse superblock at byte offset `1024`: magic `0xEF53`, `s_log_block_size` (`1024 << n`), `s_blocks_per_group`, `s_inodes_per_group`, `s_inode_size`, `s_desc_size` (64-byte BGDs when `INCOMPAT_64BIT`), `s_feature_incompat`.
  - Inode lookup: `group = (ino - 1) / inodes_per_group`, `index = (ino - 1) % inodes_per_group`, read `bg_inode_table_{lo,hi}` from group descriptor table (starts at block `1` if `bs >= 4096` else block `2`).
  - **Extent Tree Traversal (`eh_magic == 0xF30A`):** Binary search internal `ext4_extent_idx` nodes down from `eh_depth` to `0`, then binary search leaf `ext4_extent` entries (`ee_block <= lblock < ee_block + len`; lengths `> 32768` represent unwritten/zeroed extents).
  - **Directories:** Support both linear `ext4_dir_entry_2` scans and inline/fast symlinks (`i_size <= 60` stored directly in `i_block`), plus read-only `mmap` via page-aligned block reads cached per inode.
  - **Write support (Phase 2):** Block/inode bitmap allocation, extent append, dir entry insert/unlink, superblock/BGD update (without journal complexity initially, cleanly flagging/flushing).
- **FAT32 (`fs/fat32.rs`, read-write):**
  - Parse BPB (`bytes_per_sec`, `sec_per_clus`, `rsvd_sec_cnt`, `num_fats`, `fat_sz_32`, `root_clus`), walk FAT32 cluster chains (`& 0x0FFF_FFFF`, EOC `>= 0x0FFF_FFF8`), 8.3 + LFN UTF-16LE directory entries, cluster allocation & writes for USB drives and ESP inspection.
- Wire `mount -t ext4 /dev/nvme0n1 /mnt` and `mount -t vfat /dev/sda /mnt` into `syscall::fs::sys_mount`.

### 1.5 Intel HD Audio (`sound/hda.rs`)
- Plugs directly into existing `sound::pcm::Backend` trait (zero ALSA core rewrites!).
- **Algorithm:**
  1. Probe PCI class `0x040300` (Intel Z690 `8086:7ad0` and QEMU `ich9-intel-hda`), enable bus mastering + PCI MSI (`dev.enable_msi(vec)`), `ioremap` BAR0 uncached.
  2. Controller reset: clear `GCTL.CRST` (`+0x08` bit 0) → poll 0 → set `GCTL.CRST = 1` → poll 1 → wait ≥521 µs for codec enumeration → read `STATESTS` (`+0x0E`) bitmask of present codecs.
  3. Configure 256-entry 128B-aligned **CORB** (`+0x40..0x4E`) and **RIRB** (`+0x50..0x5E`), reset CORB RP (`CORBRP.RST`), set `RINTCNT = 1`, enable `CORBCTL.RUN` and `RIRBCTL.DMAEN`.
  4. **AFG Widget Graph Discovery:** Query root node `F00/04` (subordinate count) → find AFG (`F00/05` type `0x01`) → power on AFG (`705/00` D0) → enumerate all widgets (`F00/04`) → inspect type (`F00/09`: `0x0`=Audio Output DAC, `0x1`=ADC, `0x2`=Mixer, `0x3`=Selector, `0x4`=Pin Complex) and connection lists (`F00/0E`, `F02`).
  5. **Path Setup:** Pick an output Pin Complex (Line-Out / Speaker / HP via default config `F1C`), BFS/DFS backwards through Mixers/Selectors to an Audio Output DAC, power every node to D0, unmute output amps (`300` set amp gain/mute to 0 dB), enable Pin Widget Control (`707` bit 6 OUT_EN + bit 7 HP_EN), enable EAPD (`70C` bit 1) if supported.
  6. **Streaming DMA (BDL + LPIB):** Use first output stream descriptor (`base = 0x80 + num_iss * 0x20`). Build 128B-aligned BDL entries (1 per ALSA period over `ring.phys()`, IOC=1 on every entry). Program `SDBDPL/U`, `SDCBL` (buffer bytes), `SDLVI` (`periods - 1`), `SDFMT` (rate/bits/channels encoding), `SDCTL` (`STRM=1 | IOCE | RUN`), and codec DAC stream/channel (`706`) + format (`200`). `pointer()` reads `SDLPIB` (`base + 0x04`) directly; MSI handler clears `SDSTS.BCIS` and calls `Substream::period_elapsed()`.

### 1.6 High-Payoff Concurrency: Slab Sheaves & Lock-Split Page Faults (`mm/heap.rs`, `mm/vm.rs`)
- **Bonwick Slab Sheaves (`mm/heap.rs`):**
  - Replace the single global `GLOBAL_HEAP` lock with **per-class barns** (`[Barn; CLASSES]`) and **two per-CPU sheaves** (`main` + `spare`, fixed-capacity pointer arrays) per size class (Linux 7.0 SLUB sheaves / Bonwick 2001 magazine exchange algorithm).
  - Alloc pops from `main`; if empty, swaps `main <-> spare` in O(1); if both empty, swaps with a full sheaf from that class's barn (or carves a fresh 4 KiB slab page).
  - Free pushes to `main`; if full, swaps `main <-> spare`; if both full, returns the full sheaf to the barn (and caps barn depth by freeing surplus completely empty slabs back to `frame::free_page()`). Zero cross-class lock contention and zero permanent slab hoarding.
- **Lock-Split Anonymous Page Faults (`mm/vm.rs`):**
  - Pre-allocate and zero the anonymous 4 KiB page (`rep stosb`) **before** taking the exclusive `Mm` / page-table lock (taking `Mm` read-locked first to validate VMA permissions and fault address, releasing it during allocation+zeroing if needed, or holding only a fine-grained page-table spinlock while installing the PTE and re-checking if another thread already faulted the same address).

### 1.7 Bare-Metal DHCPv4 (`inet.rs`)
- Minimal RFC 2131 UDP client (`DISCOVER` → `OFFER` → `REQUEST` → `ACK` on ports 68/67) triggered by `ip=dhcp` on kernel cmdline so bare-metal Intel `igc` configures IPv4 address, prefix length, default gateway, and DNS (`/etc/resolv.conf`) automatically.

---

## 2. Work Division (Zero File Overlap)

### Track 1 — Antigravity (worktree `agy/main`, CPUs 8–15)
**Owned files:**
- `kernel/src/bootinfo.rs`, `kernel/src/power.rs`, `kernel/src/mm/paging.rs` (ACPI FADT `_S5` + `RESET_REG`, Intel VT-d DMAR PMR disable, CPUID `PCID`/`INVPCID` guard)
- `kernel/src/task/kthread.rs` (+ 1-line `pub mod kthread;` in `task/mod.rs`)
- `kernel/src/usb/xhci.rs`, `kernel/src/usb/mod.rs` (xHCI Port Status Change Event TRB → `kthread` workqueue hotplug attach/detach)
- `kernel/src/blk.rs`, `kernel/src/nvme.rs` (native PCIe NVMe with per-CPU SQ/CQ + PRP lists + `/dev/nvme0n1`)
- `kernel/src/fs/ext4.rs`, `kernel/src/fs/fat32.rs`, `kernel/src/syscall/fs.rs` (extent-only `ext4` + read-write `FAT32` + `mount -t ext4/vfat`)
- `scripts/nvme-fs-smoke.sh`

**Proofs of Life:**
1. ACPI FADT poweroff/reboot + VT-d DMAR parser + TCG-safe `PCID`/`INVPCID` (`ovmf-boot.sh --tcg` gets past `INVPCID`!).
2. `kthread` + workqueue running live background jobs + USB hotplug smoke test (QMP `device_del`/`device_add` updates `lsusb` and `/dev/input/event*` without reboot!).
3. QEMU `-device nvme` formatting `ext4` + `vfat` images on host, booting Ferrite, `mount -t ext4 /dev/nvme0n1 /mnt` + `mount -t vfat ...`, verifying multi-MiB file reads/writes with `sha256sum`, plus NVMe sequential & random IOPS benchmark vs Linux.

### Track 2 — Claude Worker (repo `master`, CPUs 0–7)
**Owned files:**
- `kernel/src/sound/hda.rs`, `kernel/src/sound/mod.rs` (Intel HD Audio 1.0a driver plugging into `sound::pcm::Backend`, verified on QEMU `ich9-intel-hda` + `hda-duplex` via `scripts/sound-smoke.sh ferrite hda` — 440.00 Hz FFT + 10/10 ALSA tests!)
- `kernel/src/mm/heap.rs` (Bonwick two-sheaf per-CPU + per-class barn slab allocator with empty-slab reclamation)
- `kernel/src/mm/vm.rs` (lock-split anonymous page fault zeroing outside exclusive `Mm` lock + `bench-smp.sh` proof)
- `kernel/src/inet.rs` (minimal DHCPv4 client for `ip=dhcp`, tested under QEMU `-netdev user` where slirp serves DHCP `10.0.2.15/24`, gw `10.0.2.2`, DNS `10.0.2.3`)

**Proofs of Life:**
1. `scripts/sound-smoke.sh ferrite hda` passes 440 Hz tone FFT (`0 gaps`) AND `scripts/sound-smoke.sh ferrite hda tests` passes 10/10 ALSA C regression tests (both 1 CPU and `SMP=4`).
2. `bench-smp.sh` shows improved multi-core heap & page-fault scaling with zero regressions on `compare.sh` (`PASS 30/30`), `fuzz.sh`, and `SMP=8 fuzz-smp.sh`.
3. `ip=dhcp` on QEMU `-netdev user` obtains lease `10.0.2.15/24` + gateway `10.0.2.2` + DNS `10.0.2.3` and runs `curl https://example.com` without static `ip=` args.

---

## 3. Clean-Code & Anti-Bloat Rules (Both Tracks)
- **Zero compiler warnings** across `cargo build`, `cargo build --release`, and `cargo build --features nvidia`.
- **Zero PII** in code, docs, scripts, or commit messages (repo is public on GitHub).
- **Keep code concise and direct:** no generic driver frameworks, no legacy fallbacks unless needed for real hardware/TCG safety, no dead code.
- **No overlapping edits:** Track 1 never touches `sound/`, `mm/heap.rs`, `mm/vm.rs`, or `inet.rs`; Track 2 never touches `bootinfo.rs`, `power.rs`, `mm/paging.rs`, `task/kthread.rs`, `usb/`, `blk.rs`, `nvme.rs`, `fs/ext4.rs`, `fs/fat32.rs`, or `syscall/fs.rs`.
- **CPU pinning:** Track 1 pins QEMU/tests to `taskset -c 8-15`; Track 2 pins QEMU/tests to `taskset -c 0-7`.
