# ext4 JBD2 Journaling & Self-Hosted Kernel Reload (`kexec`) — Research & Design (2026-12-05)

## Part 1: Minimalist `ext4` JBD2 Journaling (`kernel/src/fs/jbd2.rs`)

### Goal
Give Ferrite's persistent `ext4` root filesystem real power-loss / hard-reset crash consistency (compatible with Linux `e2fsck`, Linux's `ext4` driver, and `tune2fs -j` on existing `^metadata_csum` partitions) without pulling in Linux's legacy `buffer_head` / `jbd2_journal_head` machinery.

### External Research & Format Summary
Sources consulted:
- Linux kernel documentation (`Documentation/filesystems/ext4/journal.rst`, `fs/jbd2/recovery.c`, `include/linux/jbd2.h`)
- Rust pure-`ext4` designs (`rust-fs-ext4`, `ext4-view-rs`): big-endian JBD2 headers, 3-pass recovery, `data=ordered` write barrier semantics.
- Direct host verification with `e2fsprogs 1.47.4` (`mkfs.ext4 -O has_journal,^metadata_csum` + `dumpe2fs` + `debugfs`):
  - Superblock compat flag `EXT4_COMPAT_HAS_JOURNAL = 0x0004`, journal inode `s_journal_inum` (offset 224, typically inode `8`), journal extents mapped via standard extent tree.
  - Journal block 0 is `JBD2_SUPERBLOCK_V2` (`h_magic = 0xC03B3998`, `h_blocktype = 4`, all fields big-endian): `s_blocksize`, `s_maxlen`, `s_first` (`1`), `s_sequence`, `s_start` (`0` when clean), `s_feature_incompat` (`REVOKE=0x01`, `64BIT=0x02`, `CSUM_V2=0x08`, `CSUM_V3=0x10`), `s_uuid` (16 bytes at offset 48).
  - Descriptor tags (non-CSUM_V3): `t_blocknr: be32`, `t_checksum: be16`, `t_flags: be16` (`ESCAPE=0x01`, `SAME_UUID=0x02`, `DELETED=0x04`, `LAST_TAG=0x08`), optional `t_blocknr_high: be32` if `64BIT`, plus 16-byte UUID if `SAME_UUID` is clear.
  - Commit block: `h_magic = 0xC03B3998`, `h_blocktype = 2`, `h_sequence = seq`.
  - Revoke block: `h_magic = 0xC03B3998`, `h_blocktype = 5`, `h_sequence = seq`, `r_count: be32` (total used bytes including 16-byte header), followed by 32-bit or 64-bit (`64BIT`) big-endian block numbers.

### Design Choices & Critique
- **Mode: `data=ordered` metadata-only journaling.**
  - File data blocks are written to disk *before* the metadata transaction (inode size/extents, bitmaps, GDT, superblock) commits. After a crash, files never expose stale uninitialized disk blocks (`data=writeback` flaw), and throughput avoids double-writing bulk file data (`data=journal` flaw, deprecated in Linux).
- **Scoped transactions inside `Ext4Fs::meta_lock`.**
  - Every metadata mutation (`write_at` extent/inode update, `truncate`, `create`, `unlink`/`rmdir`, `symlink`, `rename`, `set_mode`/`set_owner`/`set_times`) already runs under `meta_lock` and writes 4 KiB metadata blocks via `write_block()`.
  - Wrapping each mutation in `with_tx(|| ...)` intercepts metadata writes into a transaction map `BTreeMap<u64, Vec<u8>>` (updating the block cache immediately so subsequent reads in the same op observe the new bytes).
  - Commit sequence (strict ordering with `dev.flush()` barriers):
    1. If `s_start == 0` (journal currently clean): mark `EXT4_INCOMPAT_RECOVER` in ext4 superblock and write journal superblock `s_start = head, s_sequence = seq`, then `dev.flush()`.
    2. Write descriptor block(s) + metadata block copies sequentially into the journal ring (escaping any block whose first 4 bytes equal `0xC03B3998` with `JBD2_FLAG_ESCAPE`).
    3. `dev.flush()` (barrier #1: all descriptor + payload blocks durable before commit).
    4. Write commit block (`h_sequence = seq`) and `dev.flush()` (barrier #2: transaction is now atomic and crash-recoverable by both Ferrite and Linux `e2fsck`).
    5. Checkpoint: write all dirty metadata blocks to their home locations on disk.
    6. Once checkpointed (or on `sync()`/`fsync()`/`shutdown()`), `dev.flush()`, advance journal superblock `s_start = 0, s_sequence = next_seq`, `dev.flush()`, and clear `EXT4_INCOMPAT_RECOVER` on clean unmount/shutdown.
- **Critique (what could go wrong & how we prevent it):**
  - *Reused freed metadata blocks across uncommitted transactions*: Because we checkpoint home blocks before releasing the transaction (or clear `s_start = 0` on checkpoint before reusing the ring), we never leave stale metadata transactions uncheckpointed across block reuse; on recovery we still implement full 3-pass `PASS_SCAN` -> `PASS_REVOKE` -> `PASS_REPLAY` so Linux-generated dirty journals with revoke blocks replay 100% accurately too!
  - *Incompatible journal checksum features (`CSUM_V2`/`CSUM_V3`)*: Mount read-only if `METADATA_CSUM` or `JBD2_FEATURE_INCOMPAT_CSUM_V2/V3` is set, so we never corrupt checksummed Linux volumes. On `has_journal,^metadata_csum` (including `tune2fs -j` on Ferrite's existing p5), `s_incompat` is `0` or `REVOKE | 64BIT` — fully read-write and crash-recoverable.
  - *Performance*: Checkpointing every transaction keeps the implementation ~400 lines with zero background checkpoint threads; we can coalesce `EXT4_INCOMPAT_RECOVER` (set once on first write, cleared on `sync`/shutdown) and batch checkpoint flush on high-water mark or `fsync`/`sync` while keeping crash consistency 100% intact.

---

## Part 2: Self-Hosted Kernel Reload (`kexec_file_load` + `reboot(KEXEC)`)

### Goal
Allow editing and rebuilding Ferrite's kernel *from inside Ferrite itself* and switching into the newly built ELF in ~100 ms — without touching the UEFI ESP, without a 22-second BIOS POST, and without losing the RTX 5090 GOP framebuffer (`efifb`).

### Why `kexec` Works Here (vs. Why Linux->Ferrite `kexec` Was Rejected)
Earlier (`bare-metal-boot.md`), `kexec` *from Linux* was rejected because Linux loads the NVIDIA driver which takes the RTX 5090 out of UEFI GOP mode, and RTX 5090 FLR is broken.
**Ferrite -> Ferrite is fundamentally different** when running on GOP `efifb`:
- The 5090 is *still* in UEFI GOP linear framebuffer mode (`efifb=<phys>,<w>,<h>,<stride>,<fmt>`).
- Ferrite owns every active driver (NVMe, xHCI, `igc`/`virtio-net`, APIC) and can cleanly quiesce all DMA before handoff.
- Ferrite's boot ABI is a tiny, self-contained 32-bit PVH `hvm_start_info` struct, and we already have a proven 64-bit -> 32-bit PVH trampoline in `loader/src/trampoline.rs`.

### Architecture (`kernel/src/kexec.rs`)
1. **Preserve raw boot handoff in `bootinfo.rs`**:
   - At boot (`parse_pvh`), save a static copy of the raw E820 `MemEntry` table (up to 128 entries), `rsdp_paddr`, and original `cmdline` (which carries `efifb=...`, `nvme.rw=...`, `root=...`, `ip=dhcp`).
2. **Syscall interface (Linux-compatible ABI)**:
   - `sys_kexec_file_load(kernel_fd, initrd_fd, cmdline_len, cmdline_ptr, flags)` (Linux x86_64 syscall `320`):
     - Reads the new Ferrite ELF from `kernel_fd` (and optional initramfs from `initrd_fd`, or `-1`/flag `KEXEC_FILE_NO_INITRAMFS = 0x4` for persistent disk-root boots).
     - Parses ELF64 `PT_LOAD` segments and `XEN_ELFNOTE_PHYS32_ENTRY` (type 18). Rejects invalid/non-PVH ELFs cleanly with `ENOEXEC`/`EINVAL`.
     - Allocates contiguous staging physical pages *disjoint* from both the target kernel range (`lo..hi`) and the currently executing kernel (`kernel_phys_range()`), copies all `PT_LOAD` segment bytes there, and builds a new PVH `hvm_start_info` + E820 table + cmdline (defaulting to the current boot cmdline if `cmdline_len == 0`, preserving `efifb=` automatically!) in a low (< 4 GiB) staging buffer.
     - Stages a 1-page identity-mapped **kexec trampoline** (< 4 GiB, outside both old and new kernel ranges) along with a compact descriptor table of `(dst_paddr, src_paddr, filesz, memsz)` copies.
   - `sys_reboot(MAGIC1, MAGIC2, LINUX_REBOOT_CMD_KEXEC = 0x45584543)`:
     - Refuses (`EBUSY`) if NVIDIA RM has taken over the GPU; returns `EINVAL` if no image is staged.
     - Quiesces all subsystems in strict order:
       1. Sync/checkpoint mounted `ext4` journals + `nvme::shutdown(false)` (flushes NVMe write cache cleanly).
       2. Quiesce PCI DMA: clear `PCI_COMMAND_MASTER` (bit 2) and set `INTX_DISABLE` (bit 10) on all enumerated (non-blocklisted) PCI devices so zero stray DMA can hit RAM during segment copy.
       3. Stop all APs via `arch::smp::stop_other_cpus()` (NMI -> `cli; hlt`; Intel SDM guarantees INIT IPI from the new kernel resets halted APs cleanly into wait-for-SIPI).
       4. Mask IOAPIC entries, disarm LAPIC TSC-deadline timer, `cli`.
     - Activates a tiny 1:1 identity-mapped PML4 covering low 4 GiB and jumps to the 1-page trampoline at its physical address.
     - The trampoline switches 64-bit long mode -> 32-bit compatibility mode -> disables `CR0.PG` and `EFER.LME` -> in flat 32-bit protected mode (`paddr == vaddr`), loops over the copy descriptors (`rep movsb` + `rep stosb` for `.bss`) -> sets `EBX = new_start_info_paddr`, `CR4 = 0`, `CR0 = PE | ET` -> **`jmp *new_pvh_entry`**!
3. **Userspace helper (`user/kexec/ferrite-kexec.c`)**:
   - Minimal ~60-line C utility: `ferrite-kexec /path/to/ferrite [--initrd /path/to/initrd] [--cmdline "..."]` (preserves current `/proc/cmdline` by default, or appends/replaces cleanly).

### Critique & Safety Guards
- **Overlap hazard between staging buffer and target `0x200000..~0x500000`**: Staging pages are explicitly allocated above `max(old_kernel_end, new_kernel_end)` (and `< 4 GiB` so 32-bit flat mode `rep movsb` reaches them directly without PAE!). If a segment exceeds low RAM, fail `kexec_file_load` cleanly with `ENOMEM`.
- **Initramfs placement on `kexec`**: Same rule — stage `< 4 GiB` (or preserve existing `root=/dev/nvme0n1p5` with `KEXEC_FILE_NO_INITRAMFS`).
- **NVMe / PCIe safety**: `nvme::shutdown(false)` runs BEFORE clearing `PCI_COMMAND_MASTER`, and the blocklisted devices (`SN850X`, `SPI flash`) are never enumerated in `pci::devices()` so they are never touched at all.
- **No ESP writes ever**: Self-hosting stays 100% inside p5 + RAM.
