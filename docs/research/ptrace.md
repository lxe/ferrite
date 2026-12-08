# Zero-Overhead `ptrace` Design for Ferrite

**Goal:** Implement the Linux x86-64 `ptrace(2)` ABI (plus `process_vm_readv`/`process_vm_writev`) cleanly enough to run unmodified stock `strace` (including `strace -f` and `strace -p`) and basic `gdb` workflows (breakpoints, register inspection, single-stepping), while adding **zero cycles of overhead** to untraced processes.

Resolves GitHub Issue #7.

---

## 1. Zero-Overhead Guarantee (Hot-Path Proof)

Ferrite's microbenchmark advantage (`39.2 ns` null syscall, `94.5 ns` `pread`, `8.84 µs` `fork+exit+wait`) depends on keeping the common untraced path free of extra loads, branches, or heap allocations.

### Syscall Entry (`kernel/src/syscall/mod.rs`)
Today, `syscall_handler` already performs **two** checks on every syscall:
1. Global `STRACE.load(Relaxed)` (kernel cmdline debug trace)
2. Per-thread `cur.seccomp_mode.load(Relaxed) != 0`

**Design:** Unify all syscall interception flags into a single per-thread `syscall_work: AtomicU8` on `Task` (mirroring Linux's `SYSCALL_WORK_*`):
- `SW_SECCOMP = 1 << 0` (set when `seccomp_mode != 0`)
- `SW_PTRACE_SYSCALL = 1 << 1` (set only while traced with `PTRACE_SYSCALL` / `PTRACE_SYSEMU`)
- `SW_PTRACE_SINGLESTEP = 1 << 2` (set only for single-step across `SYSCALL`)
- `SW_KSTRACE = 1 << 3` (set on task creation if kernel booted with `strace`)

```rust
let cur = task::current();
let sw = cur.syscall_work.load(Ordering::Relaxed);
if unlikely(sw != 0) {
    if !syscall_enter_slow(f, cur, sw) { return; }
}
```

- **Net hot-path delta for untraced threads:** **<= 0 cycles** (replaces two atomic loads—one global, one per-thread—with a single per-thread relaxed load on an already-hot cache line).
- **Syscall exit:** When `SW_PTRACE_SYSCALL` or `SW_KSTRACE` is set, `syscall_enter_slow` runs the entire `entry_stop -> dispatch -> exit_stop -> exit_to_user` cycle inside a `#[cold] #[inline(never)]` function. The fast inline lanes (`read`/`write`/`getpid`/`gettid`) and `exit_to_user_fast` remain **100% untouched**.

### Return-to-User (`exit_to_user_fast`)
- `UserFlags` (`sig_hint` + `need_fpu`, single 16-bit load) needs **zero new fields**.
- Asynchronous `PTRACE_ATTACH` / `PTRACE_INTERRUPT` stops set a flag inside `PtraceState` and call `task.kick_signals()`, piggybacking on the existing `sig_hint` bit in `UserFlags`.

### `Task` Layout, `fork`/`clone`, and `wait4`
- On `Task`: add only `tracer_tid: AtomicI32` (`0` when untraced) and `ptrace: SpinLock<Option<Box<PtraceState>>>` (`None` when untraced).
- **Zero heap allocations** for untraced tasks in `Task::new` / `clone` / `fork`.
- In `signal::deliver`, `clone`, `execve`, and `exit_thread`: guarded by a single relaxed check `cur.tracer_tid.load(Relaxed) != 0` (zero lock acquisitions when untraced).
- In `Process::wait`: check `mi.tracees.is_empty()` inside the lock `wait()` already acquires (~0.2 ns on an ~8.8 µs syscall).

---

## 2. Core Data Structures (`kernel/src/task/ptrace.rs`)

```rust
pub struct PtraceState {
    pub tracer_proc: Weak<Process>,
    pub tracer_tid: i32,
    pub seized: bool,                  // PTRACE_SEIZE vs PTRACE_ATTACH/TRACEME
    pub options: u32,                  // PTRACE_O_*
    pub eventmsg: u64,                 // PTRACE_GETEVENTMSG payload
    pub stop_kind: PtraceStopKind,     // None | Signal | SyscallEnter | SyscallExit | Event(u32) | GroupStop
    pub stop_sig: u32,                 // WSTOPSIG or encoded (event << 8) | sig
    pub stop_siginfo: SigInfo,         // PTRACE_GETSIGINFO / SETSIGINFO
    pub report_pending: bool,          // unconsumed wait4() status for tracer
    pub interrupt_pending: bool,       // PTRACE_INTERRUPT queued
    pub resume_cmd: Option<ResumeCmd>, // Cont / Syscall / SingleStep / Listen + inject_sig
    pub syscall_info: PtraceSyscallInfo,
    pub stopped_frame: *mut TrapFrame, // valid only while task is parked in ptrace_stop()
    pub regs_dirty: bool,              // force IRET + reload bases/FPU on resume
}
```

And on `ProcessInner`:
- `tracees: Vec<Weak<Task>>` — per-**thread** list of tracees attached to this process (so `wait4(tid, ..., __WALL)` works for both child processes and multi-threaded `CLONE_THREAD` tracees, as well as unrelated processes attached via `PTRACE_ATTACH`/`PTRACE_SEIZE`).

### Register Access Without Copies or Races
Every entry from userspace (syscall, `#DB`, `#BP`, IRQ) already builds the exact same `TrapFrame` on the task's kernel stack, and `syscall_entry` already saves `orig_rax` in `frame.err`.
- Before parking in `ptrace_stop(f, ...)`:
  1. Call `cur.save_user_state()` (flushes live `XSAVE` FPU + `fs_base`/`gs_base` into `Task`).
  2. Store `f as *mut TrapFrame` in `ps.stopped_frame` under the `ptrace` lock and mark `State::Stopped`.
  3. Notify tracer (`tracer_proc.child_wq.wake_all()` + send `SIGCHLD` with `CLD_TRAPPED`).
- While tracee is parked in `ptrace_stop()`, the tracer safely reads/mutates `stopped_frame`, `fs_base`/`gs_base`, and `Task::fpu` under `task.ptrace.lock()`.
- On resume:
  1. Clear `ps.stopped_frame = null_mut()`.
  2. If `ps.regs_dirty` or single-stepping: set `f.vector = 0` (forces `IRET` in `syscall_entry` so arbitrary `rip`/`rflags`/`TF`/`rcx`/`r11` are restored cleanly) and restore `fs_base`/`gs_base` + FPU.
- **Unkillable-stop rule:** `SIGKILL` ALWAYS wakes `stop_wq` and exits `ptrace_stop()` immediately.

---

## 3. Cross-Process Memory (`Mm::access_remote`)

Currently `Mm::read_bytes()` skips non-present pages and `Mm::write_bytes()` cannot write into read-only `PROT_READ|PROT_EXEC` text pages (needed by `PTRACE_POKETEXT` to patch `0xCC` `INT3` breakpoints).

Add `Mm::access_remote(&self, va: u64, buf: &mut [u8], write: bool, force: bool) -> KResult<usize>`:
- Demand-faults valid unmapped VMA pages (`fault_locked`).
- When `write && force` on a read-only private VMA (e.g. `.text` for GDB breakpoints): performs COW if the frame is shared (refcount > 1) or zero page, writes via the direct map, updates the PTE if copied, and issues a TLB shootdown if the target `Mm` is active on another CPU.
- Shared by **three** interfaces:
  1. `PTRACE_PEEKTEXT` / `PTRACE_PEEKDATA` / `PTRACE_POKETEXT` / `PTRACE_POKEDATA`
  2. `process_vm_readv` (syscall 310) & `process_vm_writev` (syscall 311) — used heavily by `strace` to read string/struct syscall arguments in a single call
  3. `/proc/<pid>/mem` (Phase 2, used by `gdb`)

---

## 4. Phased Implementation Plan

### Phase 1 — Full `strace` / `strace -f` / `strace -p` + Core `gdb` (~600 LOC)
1. **Syscall hot-path refactor:** Unify `STRACE` + `seccomp_mode` + `ptrace` into `Task::syscall_work: AtomicU8`.
2. **`Mm::access_remote` + `process_vm_readv`/`process_vm_writev` (310/311).**
3. **`kernel/src/task/ptrace.rs` + syscall `101` (`sys_ptrace`):**
   - Lifecycle: `PTRACE_TRACEME`, `PTRACE_ATTACH`, `PTRACE_SEIZE`, `PTRACE_DETACH`, `PTRACE_INTERRUPT`, `PTRACE_LISTEN`, `PTRACE_KILL`.
   - Execution: `PTRACE_CONT`, `PTRACE_SYSCALL`, `PTRACE_SINGLESTEP` (`RFLAGS.TF` + `#DB` vector 1 handling, including `SYSCALL` single-step trap on exit).
   - Options & events: `PTRACE_SETOPTIONS` (`TRACESYSGOOD`, `TRACEFORK`, `TRACEVFORK`, `TRACECLONE`, `TRACEEXEC`, `TRACEVFORKDONE`, `TRACEEXIT`, `TRACESECCOMP`, `EXITKILL`), `PTRACE_GETEVENTMSG`.
   - Inspection: `PTRACE_GET_SYSCALL_INFO` (`NONE`/`ENTRY`/`EXIT`/`SECCOMP`), `PTRACE_GETREGS`/`SETREGS`, `PTRACE_GETREGSET`/`SETREGSET` (`NT_PRSTATUS`, `NT_PRFPREG`, `NT_X86_XSTATE`), `PTRACE_GETSIGINFO`/`SETSIGINFO`, `PTRACE_GETSIGMASK`/`SETSIGMASK`.
   - Memory: `PTRACE_PEEKTEXT`/`PEEKDATA`/`POKETEXT`/`POKEDATA` (remembering Linux raw syscall ABI writes the `PEEK*` word into `*data` and returns `0`).
4. **Hooks:**
   - `syscall_handler_traced`: syscall-enter stop (`rax = -ENOSYS`, `orig_rax = nr`, allowing tracer syscall-number rewrite or skip via `orig_rax = -1`), syscall-exit stop (`PTRACE_SYSCALL_INFO_EXIT` with `rval`/`is_error`).
   - `signal::deliver`: signal-delivery-stop (tracer can inspect/modify/suppress or inject a different signal on `PTRACE_CONT`/`SYSCALL`).
   - `process::clone`: `CLONE_PTRACE` and `PTRACE_O_TRACE{FORK,VFORK,CLONE}` auto-attach + parent event stop.
   - `exec::execve`: `SIGTRAP` (or `PTRACE_EVENT_EXEC` when `PTRACE_O_TRACEEXEC` is set).
   - `process::exit_thread` / `exit_process`: `PTRACE_EVENT_EXIT` stop + tracer-exit cleanup (auto-detach or `EXITKILL`).
   - `process::wait`: thread-level tracee wait (`__WALL` / `__WCLONE` / `WSTOPPED` / `WNOWAIT`), non-parent tracer visibility.
   - `fs/procfs.rs`: real `TracerPid:` in `/proc/<pid>/status`.

### Phase 2 — Full `gdb` / `lldb` Polish (~150 LOC, follow-up)
- `PTRACE_PEEKUSER` / `PTRACE_POKEUSER` (`struct user` + `DR0..DR7` hardware breakpoints/watchpoints).
- `PTRACE_SYSEMU` / `PTRACE_SYSEMU_SINGLESTEP`.
- `/proc/<pid>/mem` read/write backed by `Mm::access_remote`.

---

## 5. Verification Plan

1. **Linux-differential test (`user/tests/ptrace.c` in `scripts/compare.sh`):**
   - `PTRACE_TRACEME` + `PTRACE_SYSCALL` + `PTRACE_O_TRACESYSGOOD` + `PTRACE_GET_SYSCALL_INFO` (entry + exit + syscall rewrite/skip)
   - `PTRACE_GETREGS`/`SETREGS` + `PTRACE_GETREGSET(NT_PRSTATUS)`
   - `PTRACE_PEEKDATA`/`POKEDATA` + `PTRACE_POKETEXT` (`0xCC` breakpoint) + `PTRACE_SINGLESTEP`
   - `PTRACE_SEIZE` + `PTRACE_INTERRUPT` + `PTRACE_DETACH`
   - `PTRACE_O_TRACEFORK` / `PTRACE_O_TRACEEXEC` / `PTRACE_O_TRACEEXIT` + `PTRACE_GETEVENTMSG`
   - `process_vm_readv` / `process_vm_writev`
   - Tracer death cleanup (`PTRACE_O_EXITKILL` vs auto-detach)
2. **Real stock `strace` smoke test:**
   - Run host Arch `/usr/bin/strace` (and `strace -f`) inside Ferrite on `/bin/true`, `echo`, and a multi-threaded binary; verify clean decoded syscall output with zero `ENOSYS` errors.
3. **Zero-regression microbenchmark check:**
   - Re-run null syscall / `pread` / `fork+exit+wait` benchmarks before & after to confirm **0.0 ns regression** on untraced processes.
