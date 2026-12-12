# Ferrite Steering Thesis & Verification Roadmap

This document captures the long-term architectural thesis behind Ferrite, an honest audit of where the codebase stands today, how we think about formal verification in the presence of real hardware, and the concrete milestones steering future work.

---

## 1. The Thesis (and Its Real Limits)

Ferrite exists because writing an operating system in a typed, memory-safe language like Rust should be a concrete step toward **principled, auditable, and progressively formally verified systems software** — not just "Linux rewritten hastily in Rust."

At the same time, building a kernel that actually boots real consumer desktop hardware (24-core hybrid x86-64, NVMe + ext4/JBD2, 2.5GbE I225-V, USB xHCI/HID/audio/webcam, RTX 5090 Blackwell GSP-RM + NVKMS, Wayland, Chromium) exposes a hard reality well known across SOSP/OSDI 2024–2026 systems research: **the Hardware Specification Gap**.

### What *Cannot* Be Formally Verified End-to-End
- **Real x86-64 microarchitecture & errata:** Processor manuals are thousands of pages of prose with subtle weak-ordering behaviors (for example, Intel SDM Vol 3A §10.12.9: `WRMSR` to the x2APIC ICR is non-serializing and requires `mfence; lfence` so prior PTE/shootdown stores drain before remote cores take the IPI).
- **Proprietary & C-blob hardware stacks:** Linking NVIDIA's `nv-kernel.o` and `nv-modeset-kernel.o` (hundreds of thousands of lines of C talking to a closed-source RISC-V GSP firmware blob) places that driver outside any formal software proof boundary.
- **Even seL4 draws this line:** seL4's Isabelle/HOL proofs verify a ~10k LOC microkernel against an idealized hardware model; real PCIe/GPU/USB/NVMe drivers live outside the proof boundary.

### What *Can* (and Should) Be Verified or Enforced Structurally
Drawing the boundary honestly makes the goal achievable rather than naive:

| Layer | Proof / Assurance Mechanism |
|---|---|
| **Trusted Computing Base (`ferrite-hal` / OSTD-style)** | Small, quarantined crate owning all `unsafe` (page tables, physical frames, DMA rings, `uaccess`, trap/IRQ entry, lock primitives). Target for **Kani** (bounded model checking) and **Verus** (SMT-backed inductive proofs, following Asterinas's `vostd` and CortenMM). |
| **Upper Kernel (`syscall/`, `fs/`, `net/`, `drm/`, `task/`)** | **`#![deny(unsafe_code)]`** + **`#![deny(clippy::unwrap_used, clippy::expect_used)]`**. Zero raw pointers, zero accidental panics, typed ABI constants & bitflags with POSIX/Linux citations. |
| **Concurrency & Lock Safety** | Zero-cost compile-time lock-ordering tokens (`sync::lock_order`), sleeping locks (`SleepMutex`/`SleepRwLock`) everywhere above true IRQ handlers, plus zero-release-cost **`--features lockdep`** (`might_sleep`, `might_fault`, runtime lock-order DAG) verified under multi-core soak tests. |
| **Linux ABI Compatibility** | Mainline Linux itself is the executable specification: differential testing ([scripts/compare.sh](../scripts/compare.sh)) runs identical workloads on mainline Linux and Ferrite and diffs every byte of output. |
| **Real Hardware & C-Blob Drivers (`nvidia/`, `igc`, `xhci`, `hda`)** | Strict isolation rules (never hold spinlocks across `uaccess`, sleep, `Drop`, or firmware polling; defer async drops via `kworker`), NMI holder backtraces on any stall, and mandatory 24-vCPU `-kvm-pv-ipi` `--features lockdep` desktop soak gates ([scripts/soak-desktop.sh](../scripts/soak-desktop.sh)) before staging bare-metal kernels. |

---

## 2. Honest State of the Codebase (Baseline Snapshot)

Sprinting to a working bare-metal RTX 5090 Wayland + Chromium desktop in ~55k LOC proved the design viable, but left clear architectural debt that explains both the readability friction and the multi-core bugs we hit:

- **Flat crate / `unsafe` sprawl:** ~55,300 LOC in a single `kernel/` crate with ~1,000 `unsafe` occurrences mixed across `mm/`, `fs/`, `net/`, `syscall/`, `usb/`, and `nvidia/`. Compare with **Asterinas**, whose framekernel architecture isolates all `unsafe` into `ostd` (~14% of the kernel) so the remaining ~86% compiles under `#![deny(unsafe_code)]`.
- **Magic numbers & under-documented invariants:** Raw Linux/POSIX literals (`40` for `MAXSYMLINKS`, `0o7777` for `ALLPERMS`, `0x541B` for `FIONREAD`, raw ioctl codes) appear inline instead of in a typed `uapi` module with spec citations (e.g., `POSIX.1-2017 open(2)` / Linux `fs/namei.c`). Even when the logic is 100% spec-compliant, missing names and rationale make it look ad-hoc and harder to audit.
- **Oversized monolithic files:** Several core files (`net/inet.rs` 2.3k LOC, `fs/ext4/inode.rs` 2.2k LOC, `mm/vm.rs` 1.8k LOC, `fs/ext4/mod.rs` 1.7k LOC, `syscall/fs.rs` 1.1k LOC) mix ABI decoding, locking, and core state machines together.
- **Spinlock-heavy SMP legacy:** Ferrite grew from single-core (UP) to 24-core SMP while retaining spinning locks (`SpinLock`, `RawSpinLock`, `RawRwLock`) on broad subsystem boundaries (`Mm::inner`, `NET`, `SHOOTDOWN_LOCK`). Rust's borrow checker prevents data races and UAF, but **does not prevent deadlocks or IRQ-disabled stalls**.

---

## 3. Foundations Already in Place

Before adding new features, we have already established several permanent structural invariants:

1. **Zero `.unwrap()` / `.expect()` in `kernel/src/`:** All 178 call sites eliminated and permanently enforced by `#![deny(clippy::unwrap_used, clippy::expect_used)]` in [kernel/src/main.rs](../kernel/src/main.rs).
2. **Zero-release-cost `--features lockdep`:** Per-CPU `atomic_depth`, `might_sleep()`, `might_fault()`, immediate same-address recursive deadlock detection, and 128-class directed lock-order DAG cycle checking ([kernel/src/sync.rs](../kernel/src/sync.rs)). Compiles to 0 instructions in release builds.
3. **Compile-time lock ordering (`sync::lock_order`):** Zero-sized capability tokens (`Unlocked < MmLevel < FsLevel < FutexLevel < NetLevel < TimerLevel < SchedLevel`) with negative compile-fail proof in [scripts/verify-parsers.sh](../scripts/verify-parsers.sh).
4. **No blind hangs:** Release-mode 5 s spinlock/OpenRM timeout, 3 s TLB shootdown timeout with per-CPU idempotent ACK bitmask, 12 s cross-CPU NMI hard-lockup watchdog, automatic NMI holder RIP + 12-frame backtrace capture, panic-safe ext4 log persistence (`/var/log/ferrite-panic.log`), and 5 s auto-reboot.
5. **Host-tested pure `no_std` parsers:** Shared zero-dependency kernel modules ([usb/hid_parse.rs](../kernel/src/usb/hid_parse.rs), [fs/crc32.rs](../kernel/src/fs/crc32.rs)) verified directly on the host with unit tests and 10,000-input fuzzing via [scripts/verify-parsers.sh](../scripts/verify-parsers.sh).
6. **Real 24-vCPU pre-flight soak gate:** [scripts/soak-desktop.sh](../scripts/soak-desktop.sh) boots the actual ext4 desktop image (`-snapshot`) on **24 vCPUs** with **`-kvm-pv-ipi`** (forcing the real bare-metal x2APIC ICR path) under **`--features lockdep`**, simultaneously running `labwc`, Helium/Chromium, `agy`, concurrent `curl`/VFS loops, and a 16-thread `mmap`/`madvise`/`membarrier` storm.

---

## 4. Steering Roadmap

No bare-metal kernel should be staged to `/boot/EFI/ferrite/` unless all 4 builds have 0 warnings, [scripts/test-all.sh](../scripts/test-all.sh) passes, and [scripts/soak-desktop.sh](../scripts/soak-desktop.sh) passes cleanly.

### Milestone 1 — Spec Hygiene, Typed `uapi`, and Module Clarity *(Completed)*
*Goal: Make every syscall and driver readable against its spec with zero mystery constants.*
- Introduce a dedicated `kernel/src/uapi/` module (Linux x86-64 ABI constants, ioctl numbers, `MAXSYMLINKS`, `ALLPERMS`, `O_*`, `PROT_*`, `MAP_*`, `FIONREAD`, etc.) using typed newtypes / bitflags instead of raw `u32`/`u64` magic numbers.
- Document non-obvious POSIX/Linux edge cases directly at the rule with brief spec citations (e.g., `POSIX.1-2017 open(2)`, `Intel SDM Vol 3A §10.12.9`, `xHCI §4.9.4`).
- Break oversized files (`syscall/fs.rs`, `mm/vm.rs`, `net/inet.rs`, `fs/ext4/inode.rs`) into cohesive, single-purpose submodules (`path.rs`, `open.rs`, `tlb.rs`, `fault.rs`, etc.).
- **Exit gate:** Zero raw hex ioctl/magic numbers in `syscall/`; every non-trivial invariant has a one-line spec/safety comment.

### Milestone 2 — Framekernel TCB Split (`ferrite-hal` + `#![deny(unsafe_code)]`) *(Completed — 30+ upper-kernel modules enforced)*
*Goal: Match Asterinas's core safety guarantee without sacrificing bare-metal hardware support.*
- Split the workspace into:
  1. `ferrite-hal` (small, audited TCB): `arch/`, `mm/frame.rs`, `mm/paging.rs`, `mm/uaccess.rs`, `mm/dma.rs`, `sync/`, `irq.rs`. Every `unsafe` block carries an explicit `// SAFETY:` invariant.
  2. `ferrite-kernel` (`#![deny(unsafe_code)]`): `syscall/`, `fs/`, `net/` (socket/protocol layer), `task/` (scheduler/signals/ptrace), `drm_sync.rs`, `drm/`.
  3. `ferrite-drivers` (narrow, explicitly audited hardware boundary): `nvme/`, `usb/`, `net/igc.rs`, `sound/`, `nvidia/` (C FFI boundary quarantined behind safe Rust wrappers).
- Turn on `#![deny(unsafe_code)]` incrementally module-by-module (`syscall/` → `fs/` → `drm_sync` → `net/` → `task/`) so regressions are impossible.
- **Exit gate:** `syscall/`, `fs/`, `net/` (excluding NIC DMA drivers), and `drm_sync` compile with `#![deny(unsafe_code)]` and 0 warnings.

### Milestone 3 — Sleeping Locks & Lock-Free SMP Scaling *(Completed)*
*Goal: Eliminate spinlock-on-SMP fragility structurally at 24+ cores.*
- Implement `SleepRwLock<T>` (reader-writer sleeping lock, Linux `rw_semaphore` semantics) and convert `Mm::inner` from spinning `RawRwLock` to `SleepRwLock` (matching Linux `mmap_lock`).
- Replace global `SHOOTDOWN_LOCK` with per-CPU lock-free shootdown descriptors (or per-`Mm` shootdown serialization) to eliminate cross-process contention on 24 cores.
- Expand `sync::lock_order` compile-time tokens across `NET`, `TIMERS`, `RQS`, `PROCS`, and `BUCKETS`, and keep `SpinLock` strictly restricted to O(1) IRQ-shared critical sections.
- **Exit gate:** Zero sleeping or multi-millisecond paths behind any spinlock; 24-vCPU soak shows zero `SHOOTDOWN_LOCK` / `Mm::inner` stalls.

### Milestone 4 — Formal Verification on the Small TCB (Kani & Verus) *(Tier 1 Active: 9 Loom + 4 Kani harnesses in `scripts/verify-models.sh`)*
*Goal: Turn the quarantined `ferrite-hal` TCB and pure parsers into mathematically checked code.*
- **Tier 1 (Kani bounded model checking — fast, automated in CI):**
  - Prove panic-freedom, no integer overflow, and bounds safety for all pure parsers (`usb/hid_parse.rs`, `fs/crc32.rs`, ext4 extent/directory/superblock decoders, ELF loader header checks, netlink/cmsg parsers) and ring-buffer math (`igc`, `nvme`, `xhci`, `virtio`).
- **Tier 2 (Verus inductive proofs — high-assurance TCB core):**
  - Verify core `ferrite-hal` invariants modeled after Asterinas `vostd` / CortenMM:
    - Physical frame allocator (no double-alloc, no free-while-refcounted, buddy coalescing conservation).
    - 4-level page-table walker / mapper / 2 MiB THP splitter (no aliasing kernel direct-map, proper present/refcount invariants, TLB generation monotonicity).
    - Lock state machines (`SleepMutex` / `SleepRwLock` Dekker wakeup liveness — zero lost wakeups).
- **Exit gate:** Automated `scripts/verify-formal.sh` (Kani harnesses + Verus TCB proofs) running alongside `scripts/test-all.sh`.

---

## 5. Guiding Principles for Contributors & Agents

1. **No feature lands without a spec or differential test.** If it implements Linux ABI behavior, test it against mainline Linux in `scripts/compare.sh`.
2. **Never hold a `SpinLock` across `uaccess`, I/O, sleep, C FFI, or `Arc` drops.** Drop the lock first, or defer cleanup via `kworker`.
3. **Never guess about bare-metal crashes.** Reproduce under `--features lockdep` + 24-vCPU `-kvm-pv-ipi` (`scripts/soak-desktop.sh`), inspect `/var/log/ferrite-panic.log` + NMI holder backtraces, and add a regression test so the entire bug class stays dead.
4. **Name constants and cite specs.** Future readers should immediately see *why* a check exists (`POSIX.1-2017`, `Linux namei.c`, `Intel SDM §10.12.9`, `xHCI §4.9.4`) without having to reverse-engineer magic numbers.
5. **Shrink `unsafe`, never grow it.** New subsystem code belongs above the `unsafe` boundary unless it is genuinely touching hardware registers, page tables, or CPU instructions.
