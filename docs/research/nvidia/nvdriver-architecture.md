# Clean-Room Rust NVIDIA Driver (`nvdriver`) Architecture Analysis

**Source:** [github.com/nvdriver/nvdriver](https://github.com/nvdriver/nvdriver) (MIT License, Rust Edition 2024, `#![no_std]`, `#![forbid(unsafe_code)]`, zero external crate dependencies).

---

## 1. Why This Changes Ferrite's GPU Strategy

Ferrite's earlier NVIDIA plan ([PLAN.md](PLAN.md)) assumed we had to link NVIDIA's ~2M-line C `nv-kernel.o` binary blob plus ~156k lines of C `nvidia-uvm`, supplying ~437 C-ABI OS imports and ~328 Linux kernel shims.

`nvdriver` eliminates that entire C dependency chain:

| Dimension | Old Path (`nv-kernel.o` + C UVM) | New Path (`nvdriver` `nv-rs-core`) |
|---|---|---|
| Language / Safety | ~2.1M lines of C + weak asm stubs | 100% `#![no_std]`, `#![forbid(unsafe_code)]` Rust Edition 2024 |
| License | Dual MIT/GPL C blob + version-pinned binary | Pure MIT |
| Dependencies | Custom C build + `layout.c` + retpoline thunks | Zero external crates (`nv-rs-core` -> `nv-rs-abi` only) |
| OS Boundary | ~437 opaque RM OS callbacks + 328 UVM Linux hooks | Small safe Rust traits (`RegisterIo`, `RmBackend`, byte-buffer ioctl transport) |
| UVM & KMS/DRM | Separate 156k-line C module (`nvidia-uvm`) | Pure Rust `uvm/`, `drm/`, and `nvkms/` inside `nv-rs-core` |
| Blackwell (`GB202` / RTX 5090) | Requires matching exact 620.x RM headers | Native FSP CoT boot (`fsp.rs`), `GspFwWprMeta` (`gsp_boot.rs`), 64 KiB GSP RPC (`gsp_rpc.rs`), 0-gap R620 controls; RTX 5060 Ti already silicon-verified (+11–12% prefill) |

---

## 2. Core Algorithms & Hardware Flow (Blackwell `GB202` / RTX 5090)

1. **BAR0 Identification & `RegisterIo` Trait (`gpu/registers.rs`):**
   - Everything in `nv-rs-core` accesses hardware strictly through a 2-method trait: `read32(offset: u32)` and `write32(offset: u32, value: u32)` (plus optional non-coherent DMA `publish_cmdq` / `refresh_msgq` hooks, which are no-ops on cache-coherent x86_64 PCIe!).
   - Chip identification reads `NV_PMC_BOOT_0` (`0x0000_0000`) and `NV_PMC_BOOT_42` (`0x0000_0a00`, architecture + implementation IDs — Blackwell `GB202` is arch `0x1b`, impl `0x02`).
2. **FSP Chain-of-Trust Boot of GSP-FMC (`gpu/fsp.rs`):**
   - On Blackwell (`GB202`–`GB207`), the host CPU cannot directly start the GSP RISC-V core (`kfspGspFmcIsEnforced == true`).
   - Wait for FSP readiness (`NV_THERM_I2CS_SCRATCH_FSP_BOOT_COMPLETE` at `0x00ad_00bc == 0xff`).
   - Parse the ELF32 `fmc-*.bin` firmware (`image`, `hash`, `publickey`, `signature` sections).
   - Program the coherent sysmem flush register (`NV_PFB_FBHUB0_PCIE_FLUSH_SYSMEM_LO/HI` at `0x008a_1d58` / `0x008a_1d5c`).
   - Construct one 868-byte MCTP+NVDM `NVDM_TYPE_COT` (`0x14`) packet (`COT_VERSION = 2`, SHA-384 hash, 97-byte public key, 96-byte signature, and `GSP_FMC_BOOT_PARAMS` pointing to the coherent sysmem `GspFwWprMeta`) and push it into FSP EMEM channel 0 (`EMEMC=0x008f_2ac0`, `EMEMD=0x008f_2ac4`, `QUEUE_HEAD/TAIL=0x008f_2c00/04`), then read the `NVDM_TYPE_FSP_RESPONSE` (`0x15`) reply from `MSGQ_HEAD/TAIL` (`0x008f_2c80/84`).
3. **Top-Down WPR2 Layout & GSP-RM Boot (`gpu/gsp_boot.rs`):**
   - FSP authenticates and launches GSP-FMC, which builds WPR2 (Write-Protected Region 2) at the top of VRAM from the 256-byte `GspFwWprMeta` (`magic = 0xdc3a_ae21_371a_60b3`, `FRTS = 1 MiB`, `VGA_WORKSPACE = 128 KiB`, `FB_END_RESERVE = 0x22_0000`, radix-3 page table of the GSP-RM ELF in sysmem) and starts GSP-RM.
4. **Live `cmdq`/`msgq` 64 KiB GSP RPC (`gpu/gsp_live.rs`, `gpu/gsp_rpc.rs`):**
   - Shared 4 KiB-element ring buffers in coherent DMA memory synchronized via `NV_PGSP_QUEUE_HEAD_0` (`0x0011_0c00`) and `NV_PGSP_QUEUE_TAIL_0` (`0x0011_0c04`), with circular `LIBOS` log rings (`LOGINIT`, `LOGINTR`, `LOGRM`) for bare-metal diagnostics.
5. **Safe Userspace Transport & In-Tree UVM (`transport.rs`, `uvm/`):**
   - Ferrite's OS adapter copies top-level and nested ioctl buffers from userspace via `mm::uaccess`, calls `nv_rs_core::transport` (`RmAlloc`, `RmControl`, `RmFree`) and `nv_rs_core::uvm::ioctl`, and copies results back, with zero `unsafe` inside the GPU core.

---

## 3. Integration in Ferrite (`kernel/src/nv_rs/`)

| Stage | Status | Where |
|-------|--------|-------|
| 1. BAR0 probe | Always built. Read-only `PMC_BOOT_0/42`, VRAM, FSP boot status for every NVIDIA display controller. | `nv_rs/mod.rs` |
| 2. GB20x GSP bring-up | `--features nvdriver`, cmdline `nv_rs.boot`. Verified against the mock only; untested on silicon. | `nv_rs/gsp.rs`, `nv_rs/dma.rs` |
| 3. Device nodes | `--features nvdriver`. RM clients and UVM file state work; GPU classes return `NV_ERR_NOT_SUPPORTED`. | `nv_rs/dev.rs` |
| Mock GB202 | `--features nvdriver`, cmdline `nv_rs.mock`; `scripts/nvdriver-smoke.sh`. | `nv_rs/mock.rs`, `user/nvrs/` |

### Build

`scripts/fetch-nvdriver.sh` clones nvdriver into `build/nvdriver` (last tested at `e0bcddc`, 2026-12-05). With `--features nvdriver`, `kernel/build.rs` compiles `nv-rs-abi` and `nv-rs-core` into rlibs with the kernel's own rustc, target and rustflags, and the kernel links them with `extern crate`. Cargo has no optional path dependency that may be absent, so the default build never looks at `build/nvdriver`. `nvidia` (NVIDIA's RM object) and `nvdriver` both own `/dev/nvidia*` and refuse to build together.

### Stage 2: GB20x bring-up (`gsp.rs`)

A port of the GB20x order in nvdriver's Linux glue (`src/nvidia/kernel/ga10x_gsp.rs`) onto nv-rs-core's public functions; no RPC or register sequence is Ferrite's own.

1. `BootId` / `ChipProfile`, FB layout (`NV_USABLE_FB_SIZE_IN_MB`, VGA workspace), sysmem flush page.
2. Bootloader (`nvfw_bin_hdr`) and GSP-RM ELF (`.fwimage` in 2 MiB contiguous runs under a radix-3 table, `.fwsignature_gb20x`).
3. LibOS arguments: `LOGINIT`, `LOGINTR`, `LOGRM` rings and `RMARGS` with the shared command/status queues.
4. `GSP_SET_SYSTEM_INFO` and `SET_REGISTRY` queued before boot.
5. WPR2 placement and `GspFwWprMeta` (`init_wpr_meta_gh100`), then the FSP: `NVDM_TYPE_COT` with `GSP_FMC_BOOT_PARAMS`, response, GSP target-mask release, `poll_gh100_bcr_boot_done`, RISC-V active.
6. Wait for `GSP_INIT_DONE` (15 s); afterwards `Gsp::rpc` makes synchronous RPCs and `drain_logs` feeds `/proc/driver/nvidia/libos`.

DMA buffers are physically contiguous buddy allocations, never freed (GSP-RM keeps their addresses); Ferrite has no IOMMU, so bus address = physical address. GSP-RM's `RUN_CPU_SEQUENCER` event is logged and not executed: nv-rs-core has no public sequencer interpreter.

Firmware is read from `/lib/firmware` on the root filesystem, under the names nv-rs-core asks for (not linux-firmware's):

| File | Source |
|------|--------|
| `nvidia/580.178.04/gsp_ga10x.bin` | NVIDIA 580.178.04 driver package (`firmware/gsp_ga10x.bin`) |
| `nvidia/gb202/gsp/fmc-580.bin` | nvdriver `tools/extract_gsp_boot_ucode.py --chip gb202` on the package's `kernel-open/nvidia/nv-kernel.o_binary` |
| `nvidia/gb202/gsp/bootloader-580.bin` | same extractor |

Booting a real GPU is opt-in (`nv_rs.boot`) because once GSP-RM owns the GPU the firmware's GOP framebuffer on it stops being valid.

### Stage 3: device nodes (`dev.rs`)

- `/dev/nvidiactl` (195:255), `/dev/nvidiaN` (195:N), `/dev/nvidia-uvm` and `/dev/nvidia-uvm-tools` (237:0/1).
- `NV_ESC_IOCTL_XFER_CMD` unwrapping, `CHECK_VERSION_STR` (`rmapi::client`), `CARD_INFO`, `SYS_PARAMS`, `WAIT_OPEN_COMPLETE`, `ATTACH_GPUS_TO_FD`.
- `RM_ALLOC` / `RM_CONTROL` / `RM_FREE` through `rmapi::escape::route` and `transport::dispatch` into a per-file `rm::PerFileRm` (freed on close).
- UVM ioctls through `uvm::va_space::KernelFile`.
- `/proc/driver/nvidia/{version,libos,gpus/<bdf>/information}`, `/sys/module/{nvidia,nvidia_uvm}/initstate`.

The resource backend is nv-rs-core's `NoHardware`, and the UVM GPU backend refuses `REGISTER_GPU`. Forwarding GPU objects to a running GSP-RM needs the `GSP_RM_ALLOC` / `GSP_RM_CONTROL` routing in nvdriver's Linux glue (`kernel/gsp_route.rs`), which nv-rs-core does not export. Until it does (or it is ported under nvdriver's REA rules), `nvidia-smi` and CUDA stop at device allocation.

### Mock smoke test

`scripts/nvdriver-smoke.sh` builds `--features nvdriver`, makes test firmware containers (real ELF32/ELF64 layouts with marker payloads, nothing of NVIDIA's), and boots QEMU with `nv_rs.mock`. `mock.rs` plays the FSP, GSP-FMC and GSP-RM behind `RegisterIo` and checks the driver's half of every step: COT packet framing, FMC hash/key/signature, FRTS placement, `GSP_FMC_BOOT_PARAMS`, `GspFwWprMeta`, the radix-3 walk to the first and last `.fwimage` page, LibOS arguments and log PTEs, queue headers, element checksums and sequence numbers. It then answers `GSP_INIT_DONE` and one RPC. `user/nvrs/nvrs_smoke.c` then exercises the device nodes, `/proc` and `/sys`. It does not verify signatures or run RISC-V code, and it cannot show the real FSP accepts what the mock accepts.
