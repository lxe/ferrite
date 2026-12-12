# Ferrite OS Bare-Metal Field Report — 2026-12-12

Collected **natively inside bare-metal Ferrite OS** running `agy`, `labwc`, `foot`, `ferrite-bar-bin`, Helium (Chromium), `btop`, and `nvidia-smi` on an RTX 5090 workstation.

---

## 1. Session Environment & What Worked

- **Kernel booted:** `7.3.6-ferrite #1 SMP PREEMPT_DYNAMIC ferrite 621e3cf x86_64`
  - *Note:* Local git `HEAD` on p5 is already one commit ahead (`1f9458b`: `SleepRwLock` for `Mm::inner`, lock-free per-CPU TLB shootdown, `NetLevel` lock ordering), which was **not** yet built/staged into `/boot/EFI/ferrite/ferrite-nvidia`.
- **Hardware active:**
  - CPU: 24-CPU Intel hybrid P/E (`TSC 2112 MHz`), all 24 CPUs online.
  - RAM: `133,848 MiB` detected (`MemTotal: 137060352 kB`, `free -h`: `130Gi`).
  - GPU: NVIDIA GeForce RTX 5090 (`620.73.04`, `nvidia-drm` + `nvidia-modeset` + `libEGL_nvidia` + `nvidia-smi` reporting 51 °C, 77 W, `1192 MiB / 32607 MiB`, live GPU process list showing `labwc` 42 MiB and `helium` 826 MiB).
  - Display: 57" Samsung Odyssey G95NC at `7680x2160@119.997Hz`, `Scale: 1.332031`.
  - Network: Intel I225-V 2.5GbE (`igc`), DHCP configured automatically, pushed `158.1 MB` RX (`139,734` pkts) and `110.6 MB` TX (`49,508` pkts) with **0 errors, 0 drops, 0 panics**.
  - Storage: Samsung 990 PRO NVMe (`ext4` + JBD2).
  - Self-hosting: Full clean `cargo build -p ferrite --release` compiled **natively inside Ferrite OS in 9.21 s with 0 warnings**.
  - **Zero kernel panics** throughout the entire session (including YouTube playback and heavy browsing).

---

## 2. Issues Observed & Root-Cause Analysis

### Issue 1 (HIGH): Terminal resize froze `agy` (`Ctrl+C` unresponsive)
- **Symptom:** Resizing a `foot` window running `agy` caused `agy` to freeze completely (`Ctrl+C` ignored); closing the window left `agy` (PID 161) alive as an orphan while `foot` logged `warn: terminal.c:2034: slave exited with signal 1 (Hangup)`.
- **Live evidence:** Sent `SIGQUIT` to orphaned PID 161 (whose stderr was still open to its log file). Go dumped all 147 goroutine stacks:
  - `goroutine 1 (m=19)` was stuck in `runtime.gcStart` -> **`[stopping the world]`** called from `viewport.buildScrollbackContent()` (2.3 MiB scrollback re-wrap allocation triggered by resize).
  - Every other goroutine (`goroutine 0` in `exitsyscallNoP -> stopm`, `goroutine 156` in `unix.EpollWait`, `goroutine 189` in `os/signal.signal_recv`, `goroutine 2238` preempted mid-`strings.Index`, `goroutine 2322` in `tea.(*Program).Send`) was already stopped (`m=nil`).
- **Root causes found & patched locally on p5 (uncommitted in `/home/lxe/ferrite`):**
  1. **`kernel/src/task/signal.rs` (`deliver()`):** Cleared `cur.proc.shared_pending` via `fetch_and(!bit(sig))` without checking whether this thread actually won the bit. Under a `SIGWINCH` burst across 27 Go threads, multiple threads simultaneously claimed and delivered the same single process-wide `SIGWINCH`, and non-main threads received a zeroed `SigInfo { signo: 0 }`.
     - *Fix applied:* Loop on `let prev = cur.proc.shared_pending.fetch_and(!bit(sig), Ordering::AcqRel); if prev & bit(sig) == 0 { continue }` and ensure `if info.signo == 0 { info.signo = sig as i32; }`.
  2. **`kernel/src/task/futex.rs` (`wait()`):** Returned `Err(ERESTARTSYS)` even when `deadline.is_some()`. Under Linux `futex(2)`, timed `FUTEX_WAIT` must return `ERESTART_RESTARTBLOCK` (converted to `EINTR`) when interrupted by a signal with `SA_RESTART`, otherwise rapid `SIGWINCH` signals during drag-resize keep restarting Go's 100 µs `stopTheWorldWithSema` relative timeout from scratch.
     - *Fix applied:* `if deadline.is_some() { Err(ERESTART_RESTARTBLOCK) } else { Err(ERESTARTSYS) }`.
- **Action items for the other side:**
  - Review, run `scripts/test-all.sh`, commit, and rebuild/stage `ferrite-nvidia` including both `1f9458b` (`SleepRwLock` + lock-free TLB shootdown) and these fixes.
  - Run a multi-threaded Go `runtime.GC()` + rapid `SIGWINCH` + `SIGURG` soak test to verify `stopTheWorldWithSema` never stalls under continuous window resizing.

---

### Issue 2 (HIGH): 1000 Hz Razer Viper Ultimate mouse `SYN_REPORT` frame tear
- **Symptom:** Repeated errors in `/var/log/ferrite-labwc.log`:
  ```
  [ERROR] [libinput] event2 - Razer Viper Ultimate Dongle: kernel bug: event frame missing SYN_REPORT, forcing frame.
  ```
- **Root cause:** In `kernel/src/input.rs`, `InputDevice::push()` called `self.wq.wake_all()` on *every* individual event (`REL_X`, `REL_Y`) before `sync()` pushed `EV_SYN/SYN_REPORT`. `libinput` woke up mid-frame and read partial event frames without `SYN_REPORT`. Additionally, `RING_CAP = 512` is small for 1000 Hz gaming mice.
- **Patched locally on p5 (uncommitted in `/home/lxe/ferrite/kernel/src/input.rs`):**
  - Added `DevRing::ready_seq` updated only when `typ == EV_SYN && code == SYN_REPORT`.
  - Only call `self.wq.wake_all()` on `SYN_REPORT`; `EvdevOpen::read_at()` and `poll()` only expose events with `s <= ready_seq`.
  - Bumped `RING_CAP` from `512` to `2048`.

---

### Issue 3 (HIGH): YouTube plays, but NO SOUND
- **Symptom:** Video plays in Helium, zero audio output.
- **Live evidence:**
  - `/var/log/ferrite-labwc.log`:
    ```
    [2794:2794:1212/032138.243989:ERROR:media/audio/alsa/alsa_util.cc:204] PcmOpen: default,Device or resource busy
    [2794:2794:1212/032138.244026:ERROR:media/audio/alsa/alsa_util.cc:204] PcmOpen: plug:default,Device or resource busy
    ```
  - No `pipewire`, `wireplumber`, or `pulseaudio` daemon is running.
  - `/proc/asound/cards` & `aplay -l`:
    - `card 0 [Intel]`: `01:00.1` NVIDIA RTX 5090 HDMI/DP audio (`dac [11]`, mislabeled `HDA Intel PCH` in `kernel/src/sound/hda.rs`).
    - `card 1 [Microphones]`: `046d:0ab7` UAC1 USB microphone/speaker.
    - `card 2 [Audio]`: `0db0:124b` UAC2 MSI motherboard USB Audio (`02-00 Speaker`, `02-01 Headphones`, `02-02 SPDIF`). (`00:1f.3` PCH HDA reported `no active output DAC/pin path`.)
  - `/usr/share/alsa/alsa.conf` sets `defaults.pcm.card 0` (HDMI/DP), with no `/etc/asound.conf` or `~/.asoundrc`.
  - Direct `aplay` silence tests on `plughw:0,0`, `plughw:2,0`, and `default` all exit 0 cleanly when nothing else holds the device.
- **Root causes:**
  1. **Single-client `EBUSY` (`kernel/src/sound/pcm.rs:1051`):** `PcmSubstream::open()` enforces exclusive access (`users == 1`) and returns `EBUSY` on `O_NONBLOCK`. Without PipeWire/PulseAudio or ALSA `dmix`, Chromium's audio utility process hits `EBUSY` when opening/probing streams concurrently.
  2. **Wrong default card:** Default ALSA card is `card 0` (GPU HDMI/DP), not `card 2` (`0db0:124b` motherboard USB Audio speakers/headphones).
  3. **Possible UAC2 mixer mute:** Check `kernel/src/sound/usb_audio.rs` to verify UAC2 Feature Unit unmute + default volume initialization on `0db0:124b`.
- **Action items for the other side:**
  - Start PipeWire + `pipewire-pulse` + `wireplumber` (or configure `/etc/asound.conf` with ALSA `dmix` on the right card + verify SysV IPC / shm if `dmix` needs it) so Chromium and multiple apps share audio cleanly without `EBUSY`.
  - Ensure `kernel/src/sound/usb_audio.rs` unmutes UAC2 playback Feature Units (and sets sane volume) on probe, and fix `hda.rs` card naming for non-Intel PCI vendors (`10de` = NVIDIA HDMI/DP).

---

### Issue 4 (MEDIUM-HIGH): Helium temporarily hung, then recovered (plus GPU/GTK/Crashpad errors)
- **Symptom:** Helium froze temporarily during browsing/YouTube, then unstuck on its own.
- **Live evidence from `/var/log/ferrite-labwc.log`:**
  1. **Booted kernel `621e3cf` lacked `1f9458b`:** On `621e3cf`, `Mm::inner` was still a spinning `RawRwLock` and TLB shootdowns still serialized on global `SHOOTDOWN_LOCK` across 24 cores — multi-process Chromium `mmap`/`madvise`/fault storms cause severe lock contention. **`1f9458b` already replaces both** (`SleepRwLock` + lock-free per-CPU `SD_SLOTS`) and just needs to be built/staged into `ferrite-nvidia`.
  2. **Vulkan + Wayland warning:**
     `wayland_surface_factory.cc:248: '--ozone-platform=wayland' is not compatible with Vulkan. Consider switching to '--ozone-platform=x11' or disabling Vulkan`
     `~/.local/bin/helium-ferrite` passes `--disable-features=Vulkan` only in the software fallback branch, **not** in the NVIDIA branch!
  3. **Negative Viz frame latency:**
     `display.cc:271: Frame latency is negative: -0.133 ms` (repeated). Check `nvidia-drm` vblank/pageflip event timestamp (`CLOCK_MONOTONIC` vs vDSO / `time::now()`).
  4. **GTK SVG icon loader crash:**
     `Gtk:ERROR: ensure_surface_for_gicon: Failed to load /usr/share/icons/Adwaita/scalable/status/image-missing.svg: Loader process exited early with status '1'` (likely `glycin` sandbox / `bwrap` failure — see Issue 7).
  5. **Crashpad `/proc/<pid>/status` parse error:**
     `process_info_linux.cc:141: format error: unrecognized Groups format` (currently `Groups:\t1000 998 995 992 983` — verify exact Linux format/whitespace expected by Crashpad).
- **Action items for the other side:**
  - Build/stage `1f9458b` + our `signal.rs`/`futex.rs`/`input.rs` fixes.
  - Add `--disable-features=Vulkan` to the NVIDIA branch of `helium-ferrite` (keep GLES/ANGLE + VA-API).
  - Audit `nvidia-drm` pageflip event timestamp monotonicity and Crashpad's `Groups:` parser expectations.

---

### Issue 5 (MEDIUM): Bottom 1-pixel dark line with flashing colors across the full screen width
- **Symptom:** A 1-pixel dark line spans the very bottom edge of the 57" display from left to right, with flashing colored pixels in the middle.
- **Root cause (math verified from `wlr-randr`):**
  - `wlr-randr` reports `7680x2160 px` at **`Scale: 1.332031`** (`341/256`, because Wayland `wl_fixed_t` uses `1/256` fixed-point and cannot represent `4/3 = 1.333333`).
  - `2160 / 1.33203125 = 1621.584` logical pixels. `labwc` rounds logical output height to `1621`, and `1621 * 1.33203125 = 2159.22` physical pixels — **leaving the bottom physical pixel row `y = 2159` uncovered** by both `swaybg` and `ferrite-bar-bin` (`lround(32 * scale)` + bottom anchor). Uncovered scanline `y = 2159` exposes uninitialized/recycled VRAM/GBM scanout memory (flashing colors when buffers cycle).
- **Action items for the other side:**
  - Change the default 57" (`7680x2160`) scale in `user/rootfs/desktop` from `1.333333` to an **exact binary-fraction integer divisor** of both `7680` and `2160`:
    - **`1.25`** (`5/4` -> `6144x1728` exact, 0 remainder!) or
    - **`1.5`** (`3/2` -> `5120x1440` exact, 0 remainder!).
  - Also check `nvidia-drm` GBM surface zero-init / `labwc` full-output clear on `y = 2159` so fractional scales never expose stale VRAM.

---

### Issue 6 (MEDIUM): `btop` shows constant 50% CPU, no temperatures, and "32 GiB" memory
- **50% CPU on all 24 cores (100% confirmed):**
  - `kernel/src/fs/proc.rs:330-340` hardcodes `/proc/stat`:
    ```rust
    let t = crate::time::now() / 10_000_000;
    s.push_str(&format!("cpu{} {} 0 0 {} 0 0 0 0 0 0\n", c, t, t));
    ```
    Because `user == idle == t`, `user / (user + idle)` is **always 50.0%** on every CPU. `intr`, `ctxt`, `/proc/loadavg`, and per-task `/proc/<pid>/stat` `utime`/`stime` are also hardcoded `0`.
  - *Fix needed:* Track real per-CPU `user_ns`, `sys_ns`, `idle_ns`, `irq_ns`, `ctxt`, `intr` in `PerCpu` and wire `/proc/stat`, `/proc/loadavg`, and `/proc/<pid>/stat`.
- **No temperatures (100% confirmed):**
  - `/sys/class/hwmon` and `/sys/class/thermal` do not exist.
  - *Fix needed:* Expose Intel `coretemp` via `/sys/class/hwmon/hwmon0/` using `MSR_IA32_TEMPERATURE_TARGET` (`0x1A2`), `MSR_IA32_PACKAGE_THERM_STATUS` (`0x1B1`), and per-core `MSR_IA32_THERM_STATUS` (`0x19C`) (`tempN_input` in millidegrees C, `name = coretemp`).
- **"Only 32 GiB RAM" in `btop`:**
  - Verified live: kernel reports all **130.71 GiB** consistently across `/proc/meminfo` (`MemTotal: 137060352 kB`), `free -h` (`130Gi`), `sysconf(_SC_PHYS_PAGES)` (`34265088 * 4096`), and `sysinfo(2)` (`140349800448, mem_unit=1`).
  - Likely either: (a) `btop`'s **GPU VRAM** readout (`32607 MiB` = 32 GiB on RTX 5090 via NVML), or (b) a `btop` `/proc/meminfo` field assumption (e.g. missing `SReclaimable:` / `Active(file):` / `Cached: 0 kB` causing `btop`'s memory calculation/layout quirk). Worth checking `btop` directly under Ferrite/QEMU with >64 GiB or inspecting `btop`'s `Mem::collect()` parser.

---

### Issue 7 (MEDIUM): `agy` built-in command sandbox fails (`connecting to sandbox server: EOF`)
- **Symptom:** Every sandboxed `run_command` inside `agy` failed immediately with `connecting to sandbox server: EOF`, while `BypassSandbox: true` succeeded every time. (Related to the `glycin` SVG loader exit-status-1 failure in GTK, which also uses `bwrap`!)
- **Action item for the other side:** Run `bwrap --ro-bind / / --dev /dev --proc /proc /bin/true` under `strace` on Ferrite (in QEMU) to see which namespace/mount/seccomp/pivot_root syscall fails inside `bwrap`.

---

## 3. Uncommitted Local Changes Currently on p5 (`/home/lxe/ferrite`)

Already edited and verified with `cargo build -p ferrite --release` (**0 warnings, 9.21 s natively on Ferrite OS**):
1. `kernel/src/task/signal.rs` — atomic single-thread claim of `shared_pending` signals + non-zero `info.signo`.
2. `kernel/src/task/futex.rs` — timed `FUTEX_WAIT` returns `ERESTART_RESTARTBLOCK` (`EINTR`) instead of `ERESTARTSYS`.
3. `kernel/src/input.rs` — `SYN_REPORT`-aligned `ready_seq` wakeup/read framing + `RING_CAP = 2048`.
4. `docs/bare-metal-report-2026-12-12.md` — this report.

### Recommended Order of Work on the Other Side
1. **Review, test (`scripts/test-all.sh`), and commit** the 3 local fixes on p5 (`signal.rs`, `futex.rs`, `input.rs`), then build & stage **`1f9458b` + these fixes** to `/boot/EFI/ferrite/ferrite-nvidia`.
2. **Fix bottom flashing line:** Switch 57" scale in `user/rootfs/desktop` from `1.333333` to `1.25` (or `1.5`), and verify `nvidia-drm` scanout clear.
3. **Fix sound:** Add PipeWire (`pipewire` + `pipewire-pulse` + `wireplumber`) or ALSA `dmix` default targeting active audio card + UAC2 unmute in `kernel/src/sound/usb_audio.rs`.
4. **Fix `btop` metrics:** Real per-CPU accounting in `/proc/stat` + `/proc/loadavg` + `/proc/<pid>/stat`, plus Intel `coretemp` MSR hwmon under `/sys/class/hwmon/hwmon0/`.
5. **Fix `bwrap` sandbox** (unblocks both `agy` sandboxed commands and GTK `glycin` SVG icon loading) + add `--disable-features=Vulkan` to `helium-ferrite`'s NVIDIA branch.
