//! GB20x (GeForce RTX 50, RTX PRO Blackwell) GSP-RM bring-up and RPC transport.
//!
//! Each step is the one nvdriver's own Linux glue takes for this family
//! (src/nvidia/kernel/ga10x_gsp.rs: `init`, `program_sysmem_flush`,
//! `bootloader_load`, `gsprm_load`, `libos_init`, `system_info`, `boot`,
//! `fsp_boot`, `push`/`recv`/`wait`), with every format and register sequence
//! coming from nv-rs-core. Only the OS side is Ferrite's: DMA memory, firmware
//! from the VFS, time. Upstream marks GB20x "verified offline, untested on
//! physical silicon" (docs/PARITY_AND_UNLOCKS.md); so is this port, which the
//! mock GPU (`mock.rs`) exercises in QEMU.
//!
//! Firmware, under /lib/firmware (names from nv-rs-core, 580.178.04 release):
//! `nvidia/gb202/gsp/fmc-580.bin`, `nvidia/gb202/gsp/bootloader-580.bin`,
//! `nvidia/580.178.04/gsp_ga10x.bin`.
use alloc::{boxed::Box, string::String, vec, vec::Vec};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::chip_arch::{BootId, ChipProfile};
use nv_rs_core::gpu::ga10x_gsp::{self as fw, function, GSP_PAGE};
use nv_rs_core::gpu::gsp_boot::{self, GspFirmwareChipFamily};
use nv_rs_core::gpu::gsp_image::{self, GspFirmware, GspFwRelease};
use nv_rs_core::gpu::gsp_live::LibosLogCursor;
use nv_rs_core::gpu::gsp_rpc::GspAbiVersion;
use nv_rs_core::gpu::{fsp, gsp_ucode, registers::RegisterIo};
use crate::pci::Dev;
use super::dma::Dma;

pub const GSP: u32 = 0x11_0000;
pub const RV: u32 = 0x1000;
/// The release whose GB20x firmware names and RPC framing (legacy element,
/// XOR checksum) nv-rs-core's GA10x-family path speaks.
pub const RELEASE: GspFwRelease = GspFwRelease::V580_178_04;
pub const ABI: GspAbiVersion = GspAbiVersion::R580;
pub const QUEUE_BYTES: u64 = 0x4_0000;
const IMAGE_RUN: usize = 0x20_0000;
pub const LOGS: [&[u8]; 3] = [b"LOGINIT", b"LOGINTR", b"LOGRM"];
const INIT_DONE_MS: u64 = 15_000;
const RPC_MS: u64 = 10_000;

#[derive(Debug)]
pub enum Error {
    Unsupported(&'static str),
    Firmware(&'static str),
    Format(&'static str, fw::Error),
    Bus(NvStatus),
    Timeout(&'static str),
    Fsp { error: u32, command: u32, scratch: [u32; 4] },
    Gsp(&'static str, u32),
    NoMemory,
}
impl From<NvStatus> for Error { fn from(s: NvStatus) -> Self { Error::Bus(s) } }
fn fmt(what: &'static str) -> impl Fn(fw::Error) -> Error { move |e| Error::Format(what, e) }
fn dma(len: u64) -> Result<Dma, Error> { Dma::new(len).ok_or(Error::NoMemory) }
fn dma_with(b: &[u8]) -> Result<Dma, Error> { Dma::with(b).ok_or(Error::NoMemory) }

fn now_us() -> u64 { crate::time::now() / 1000 }
/// Spins until `f` holds or `us` microseconds pass; the last word is `f`'s.
fn poll(us: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = now_us() + us;
    loop {
        if f() { return true }
        if now_us() > end { return f() }
        core::hint::spin_loop();
    }
}

/// `/lib/firmware/<name>` from the root filesystem (initramfs or ext4).
pub fn firmware(name: &'static str) -> Result<Vec<u8>, Error> {
    let path = [b"/lib/firmware/", name.as_bytes()].concat();
    let ino = crate::fs::resolve_inode(None, &path, true).map_err(|_| Error::Firmware(name))?;
    let mut v = vec![0u8; ino.stat().size as usize];
    let mut off = 0;
    while off < v.len() {
        match ino.read_at(off as u64, &mut crate::fs::IoBuf::K(&mut v[off..]), None) {
            Ok(0) => break,
            Ok(n) => off += n,
            Err(_) => return Err(Error::Firmware(name)),
        }
    }
    v.truncate(off);
    crate::println!("nv_rs: firmware {} ({} bytes)", name, off);
    Ok(v)
}

/// What GSP-RM is told about the GPU's PCI function (`nv_rs_ga10x_pci_info`).
pub struct PciFacts {
    pub name: String,
    pub bus: u8, pub dev: u8,
    pub vendor: u16, pub device: u16, pub sub_vendor: u16, pub sub_device: u16, pub rev: u8,
    /// BAR 0, 1 and 3 addresses.
    pub bars: [u64; 3],
    pub bar0_64b: bool,
    pub link_cap: u32,
    pub flr: bool,
    /// The firmware console runs on it (`bIsPrimary`).
    pub primary: bool,
}

impl PciFacts {
    pub fn of(pci: &Dev) -> Self {
        let pcie = |off: u16| pci.cap(0x10).map_or(0, |c| pci.r32(c + off));
        Self {
            name: pci.name(), bus: pci.bus, dev: pci.dev,
            vendor: pci.vendor, device: pci.device, sub_vendor: pci.sub_vendor, sub_device: pci.sub_device, rev: pci.rev,
            bars: [pci.bars[0].addr, pci.bars[1].addr, pci.bars[3].addr],
            bar0_64b: pci.bars[0].is64,
            link_cap: pcie(0x0c),
            flr: pcie(0x04) & (1 << 28) != 0,
            primary: crate::pci::boot_vga() == Some(pci.name()),
        }
    }
}

/// One GPU whose GSP-RM is up, and the queues to talk to it.
pub struct Gsp<I: RegisterIo> {
    pub io: I,
    pub profile: ChipProfile,
    pub fb_mib: u32,
    libos: Dma,
    logs: [Dma; 3],
    cursors: [LibosLogCursor; 3],
    shm: Dma,
    q: fw::Queues,
    elem: Box<[u8]>,
    cmdq_seq: u32,
    rpc_seq: u32,
    /// Replies to requests sent without waiting (`(function, sequence)`): dropped when they arrive.
    stale: [(u32, u32); 8],
    stale_next: usize,
    running: bool,
}

impl<I: RegisterIo> Gsp<I> {
    /// The whole bring-up: init, boot and GSP_INIT_DONE (`ga10x_gsp.rs` `init` + `boot`).
    pub fn boot(mut io: I, pci: &PciFacts) -> Result<Self, Error> {
        let t0 = now_us();
        let id = BootId::from_pmc_boot(io.read32(0)?, io.read32(0xa00)?);
        let family = GspFirmwareChipFamily::from_boot_id(&id);
        if !fsp::boots_through_fsp(family) { return Err(Error::Unsupported("only GB20x's FSP boot path is ported")) }
        let profile = id.profile().ok_or(Error::Unsupported("no chip profile"))?;
        // kmemsysReadUsableFbSize_GA102, then the FB layout (an FMC boot has no FWSEC-FRTS)
        let usable = io.read32(0x11_83a4)?;
        let fb_mib = if usable != 0 && usable != u32::MAX { usable } else {
            id.arch_family()
                .and_then(|f| nv_rs_core::mmu::vram::read_vram_bytes_for_family(f, |r| io.read32(r).ok()))
                .map_or(0, |b| (b >> 20) as u32)
        };
        let mut layout = fw::fb_layout_for_family(fb_mib, io.read32(0x62_5f04)?, false).map_err(fmt("FB layout"))?;

        // program_sysmem_flush: kmemsysProgramSysmemFlushBuffer_GB10B
        let flush = dma(GSP_PAGE)?;
        fsp::program_sysmem_flush(&mut io, flush.addr())?;

        // bootloader_load
        let file = firmware(gsp_ucode::bootloader_firmware_name(family))?;
        let (img, code, data, manifest) = fw::parse_riscv_bootloader(&file).map_err(fmt("bootloader"))?;
        let boot = dma_with(img)?;
        let boot_len = img.len() as u64;

        // gsprm_load: the ELF's .fwimage into 2 MiB runs behind a radix-3 table, and its signature
        let name = gsp_image::firmware_filename_cstr_for_release(family, RELEASE).ok_or(Error::Unsupported("no GSP-RM image"))?;
        let name = core::str::from_utf8(&name[..name.len() - 1]).map_err(|_| Error::Unsupported("GSP-RM name"))?;
        let file = firmware(name)?;
        let elf = GspFirmware::parse(&file).map_err(|_| Error::Firmware("GSP-RM ELF"))?;
        if !elf.validate_version(RELEASE.fw_version()) { return Err(Error::Firmware("GSP-RM .fwversion is not 580.178.04")) }
        let image = elf.fwimage().ok_or(Error::Firmware("GSP-RM .fwimage"))?;
        let sig = elf.signature_for(&profile, false).ok_or(Error::Firmware("GSP-RM .fwsignature_gb20x"))?;
        let r3 = fw::Radix3::new(image.len() as u64).map_err(fmt("radix3"))?;
        let radix3 = dma(r3.table_bytes())?;
        r3.write_upper(radix3.bytes(), radix3.addr()).map_err(fmt("radix3"))?;
        let mut page = 0;
        for chunk in image.chunks(IMAGE_RUN) {
            let run = dma_with(chunk)?;
            for i in 0..(chunk.len() as u64).div_ceil(GSP_PAGE) {
                fw::wr64(radix3.bytes(), r3.l2_entry(page) as usize, run.addr() + i * GSP_PAGE).map_err(fmt("radix3"))?;
                page += 1;
            }
            core::mem::forget(run);
        }
        let sig_len = fw::align_up(sig.len() as u64, 256);
        let sigbuf = dma(sig_len)?;
        sigbuf.bytes()[..sig.len()].copy_from_slice(sig);
        crate::println!("nv_rs: GSP-RM .fwimage {} bytes ({} pages), signature {} bytes", image.len(), page, sig.len());

        // libos_init: the log buffers, the queues' shared memory and RMARGS
        let libos = dma(GSP_PAGE)?;
        let logs = [dma(fw::LIBOS_LOG_BYTES)?, dma(fw::LIBOS_LOG_BYTES)?, dma(fw::LIBOS_LOG_BYTES)?];
        for (i, (name, log)) in LOGS.iter().zip(&logs).enumerate() {
            fw::write_libos_arg(libos.bytes(), i, fw::libos_id8(name), log.addr(), fw::LIBOS_LOG_BYTES).map_err(fmt("LibOS args"))?;
            fw::write_log_ptes(log.bytes(), log.addr(), fw::LIBOS_LOG_BYTES).map_err(fmt("LibOS log"))?;
        }
        let q = fw::Queues::new(QUEUE_BYTES);
        let shm = dma(q.total_bytes())?;
        let rmargs = dma(GSP_PAGE)?;
        fw::write_libos_arg(libos.bytes(), LOGS.len(), fw::libos_id8(b"RMARGS"), rmargs.addr(), GSP_PAGE).map_err(fmt("LibOS args"))?;
        q.write_headers(shm.bytes(), shm.addr()).map_err(fmt("queues"))?;
        q.write_rm_args(rmargs.bytes(), shm.addr()).map_err(fmt("RMARGS"))?;

        let mut g = Gsp {
            io, profile, fb_mib, libos, logs, cursors: [LibosLogCursor::new(); 3], shm, q,
            elem: vec![0u8; fw::MAX_ELEMENT_BYTES].into_boxed_slice(),
            cmdq_seq: 0, rpc_seq: 0, stale: [(0, 0); 8], stale_next: 0, running: false,
        };
        g.system_info(pci, family)?;

        // WPR2 and GspFwWprMeta (kgspPopulateWprMeta for GH100/GB20x)
        layout.place_wpr2(boot_len, image.len() as u64, false).map_err(fmt("WPR2 layout"))?;
        let wp = gsp_boot::wpr_params_for_profile(&profile, false);
        let heap = gsp_boot::calculate_wpr_heap_size(layout.fb_size, 0, wp.heap_min_mb, wp.heap_max_mb, wp.heap_max_mb, wp.heap_extra_bytes, 0);
        let inp = gsp_boot::Gh100WprInputs {
            pmu_reserved_size: wp.pmu_reserved_size as u32,
            sysmem_addr_of_radix3_elf: radix3.addr(), size_of_radix3_elf: image.len() as u64,
            sysmem_addr_of_bootloader: boot.addr(), size_of_bootloader: boot_len,
            bootloader_code_offset: code as u64, bootloader_data_offset: data as u64, bootloader_manifest_offset: manifest as u64,
            sysmem_addr_of_signature: sigbuf.addr(), size_of_signature: sig_len,
            non_wpr_heap_size: wp.non_wpr_heap_size, gsp_fw_heap_size: heap, frts_size: wp.frts_size,
            vf_partition_count: 0, sysmem_addr_of_crash_report: 0, size_of_crash_report: 0, sriov_enabled: false,
        };
        let meta = if profile.boot42_impl == 0xb { gsp_boot::init_wpr_meta_gb10b(&inp) } else { gsp_boot::init_wpr_meta_gh100(&inp) };
        let wpr = dma(GSP_PAGE)?;
        meta.write_le_bytes(wpr.bytes()).ok_or(Error::Unsupported("GspFwWprMeta"))?;

        g.fsp_boot(wpr.addr(), wp.pmu_reserved_size)?;
        g.running = true;
        let (res, _) = g.wait(function::EVENT_GSP_INIT_DONE, u32::MAX, &mut [], INIT_DONE_MS)?;
        g.drain_logs();
        if res != 0 { g.running = false; return Err(Error::Gsp("GSP_INIT_DONE status", res)) }
        crate::println!("nv_rs: {}: GSP-RM up in {} ms ({} MiB FB, WPR2 at {:#x})", pci.name, (now_us() - t0) / 1000, fb_mib, layout.wpr2_addr);
        // every buffer the GPU was handed stays allocated for as long as the GPU runs
        core::mem::forget((flush, boot, radix3, sigbuf, rmargs, wpr));
        Ok(g)
    }

    /// `kgspBootstrap_GH100` on GB20x: the FSP authenticates the GSP-FMC and starts it; the FMC starts GSP-RM.
    fn fsp_boot(&mut self, wpr_meta: u64, pmu_reserved: u64) -> Result<(), Error> {
        let io = &mut self.io;
        if !poll(5_000_000, || fsp::boot_complete(io) == Ok(true)) { return Err(Error::Timeout("FSP secure boot")) }
        let file = firmware(gsp_ucode::FMC_GB202_FIRMWARE)?;
        let fmc = fsp::parse_fmc(&file).map_err(fmt("GSP-FMC"))?;
        let image = dma_with(fmc.image)?;
        let args = dma(GSP_PAGE)?;
        let mut packet = vec![0u8; fsp::COT_PACKET_BYTES];
        fsp::write_fmc_args(&mut packet, wpr_meta, self.libos.addr()).map_err(fmt("FMC args"))?;
        args.bytes()[..fsp::FMC_ARGS_BYTES].copy_from_slice(&packet[..fsp::FMC_ARGS_BYTES]);
        fsp::write_cot_packet(&mut packet, &fmc, image.addr(), args.addr(), fsp::frts_offset_from_fb_end(pmu_reserved)).map_err(fmt("COT packet"))?;
        core::mem::forget(image);
        if !poll(1_000_000, || fsp::can_send(io) == Ok(true)) { return Err(Error::Timeout("FSP message queue busy")) }
        fsp::send(io, &packet)?;
        let mut reply = Ok(None);
        poll(5_000_000, || { reply = fsp::take_reply(io); reply != Ok(None) });
        let scratch = |io: &mut I| core::array::from_fn(|i| io.read32(fsp::SCRATCH_GROUP_2 + i as u32 * 4).unwrap_or(u32::MAX));
        match reply {
            Ok(Some(r)) if r.error == 0 => {}
            Ok(Some(r)) => return Err(Error::Fsp { error: r.error, command: r.command, scratch: scratch(io) }),
            _ => return Err(Error::Timeout("FSP reply to the COT message")),
        }
        crate::println!("nv_rs: FSP accepted the GSP-FMC (chain of trust)");
        // kfspWaitForGspTargetMaskReleased_GH100, then _kgspLockdownReleasedOrFmcError
        if !poll(5_000_000, || fsp::gsp_released(io) == Ok(true)) { return Err(Error::Timeout("GSP target mask release")) }
        let mut done = Ok(false);
        poll(5_000_000, || { done = gsp_boot::poll_gh100_bcr_boot_done(io, args.addr()); done != Ok(false) });
        if done != Ok(true) { return Err(Error::Gsp("GSP-FMC failed: mailbox0", io.read32(GSP + 0x040).unwrap_or(u32::MAX))) }
        core::mem::forget(args);
        io.write32(GSP + 0x080, 0)?; // the bootloader's appVersion
        if io.read32(GSP + RV + 0x388)? & 0x80 == 0 { return Err(Error::Gsp("RISC-V not active after the GSP-FMC", 0)) }
        Ok(())
    }

    /// `GSP_SET_SYSTEM_INFO` and `SET_REGISTRY`, queued before boot (`system_info`).
    fn system_info(&mut self, pci: &PciFacts, family: GspFirmwareChipFamily) -> Result<(), Error> {
        let (mirror_base, mirror_size) = fw::pci_config_mirror_for_family(family);
        let s = fw::SystemInfo {
            bar0: pci.bars[0], bar1: pci.bars[1], bar3: pci.bars[2], io: 0,
            // gpuEncodeDomainBusDevice: (domain << 32) | (bus << 8) | slot
            bdf: ((pci.bus as u64) << 8) | pci.dev as u64,
            max_user_va: 0x7fff_ffff_f000,
            pci_config_mirror_base: mirror_base, pci_config_mirror_size: mirror_size,
            vendor: pci.vendor, device: pci.device, subsystem_vendor: pci.sub_vendor, subsystem_device: pci.sub_device,
            revision: pci.rev,
            behind_bridge: pci.bus != 0,
            flr_supported: pci.flr,
            bar0_64b: pci.bar0_64b,
            is_passthru: core::arch::x86_64::__cpuid(1).ecx & (1 << 31) != 0,
            link_cap: pci.link_cap, host_page_size: 4096,
        };
        let mut b = vec![0u8; fw::SYSTEM_INFO_BYTES];
        fw::write_system_info(&mut b, &s).map_err(fmt("GspSystemInfo"))?;
        // bIsPrimary: the GPU the firmware set up as the console (nv_rs_ga10x_fill_acpi_sysinfo)
        b[0x380] = pci.primary as u8;
        self.send(function::GSP_SET_SYSTEM_INFO, &b)?;
        let mut r = vec![0u8; 512];
        let n = fw::write_registry_with_options(&mut r, &fw::BootRegistryOptions::default()).map_err(fmt("registry"))?;
        self.send(function::SET_REGISTRY, &r[..n])
    }

    // ---- RPC transport over the shared-memory queues ----

    /// One element into the command queue, then the doorbell (`push`).
    fn push(&mut self, function: u32, payload: &[u8], rpc_seq: u32) -> Result<(), Error> {
        if payload.len() > fw::max_rpc_payload(ABI) { return Err(Error::Unsupported("RPC payload too large")) }
        let len = fw::frame_element_abi(&mut self.elem, function, payload, rpc_seq, self.cmdq_seq, ABI).map_err(fmt("RPC element"))?;
        self.cmdq_seq = self.cmdq_seq.wrapping_add(1);
        let (q, cnt) = (self.q, self.q.count);
        let mut wptr = self.shm.rd32(q.cmdq_write_ptr());
        if wptr >= cnt { return Err(Error::Gsp("cmdq write pointer", wptr)) }
        let (mut off, mut left) = (0usize, len);
        while left > 0 {
            let mut free = 0;
            let shm = &self.shm;
            if !poll(1_000_000, || { free = (shm.rd32(q.cmdq_read_ptr()) % cnt + cnt - wptr - 1) % cnt; free >= 1 }) {
                return Err(Error::Timeout("command queue full"));
            }
            let size = left.min(free.min(cnt - wptr) as usize * GSP_PAGE as usize);
            let at = q.cmdq_entry(wptr) as usize;
            self.shm.bytes()[at..at + size].copy_from_slice(&self.elem[off..off + size]);
            wptr += (size as u64).div_ceil(GSP_PAGE) as u32;
            if wptr == cnt { wptr = 0 }
            off += size;
            left -= size;
        }
        self.shm.wr32(q.cmdq_write_ptr(), wptr);
        self.io.write32(GSP + 0xc00, 0)?; // NV_PGSP_QUEUE_HEAD(0)
        Ok(())
    }

    fn msgq_used(&self) -> u32 {
        let (q, cnt) = (self.q, self.q.count);
        (self.shm.rd32(q.msgq_write_ptr()) % cnt + cnt - self.shm.rd32(q.msgq_read_ptr()) % cnt) % cnt
    }

    /// The next status-queue message into `elem` (RPC header first), or None within `us` (`recv`).
    /// A malformed message is skipped by its element's page count, or stops the transport when even that is bad.
    fn recv(&mut self, us: u64) -> Result<Option<fw::RpcReply>, Error> {
        if !poll(us, || self.msgq_used() >= 1) { return Ok(None) }
        let (q, cnt) = (self.q, self.q.count);
        let hdr = fw::element_header_bytes(ABI);
        let rptr = self.shm.rd32(q.msgq_read_ptr()) % cnt;
        let mut head = [0u8; fw::ELEMENT_HEADER_BYTES + fw::RPC_HEADER_BYTES];
        let at = q.msgq_entry(rptr) as usize;
        let n = head.len();
        head.copy_from_slice(&self.shm.bytes()[at..at + n]);
        let max_pages = (fw::MAX_ELEMENT_BYTES as u64 / GSP_PAGE) as u32;
        let rpc = match fw::parse_reply_abi(&head, ABI) {
            Ok(r) if (r.length as usize) <= fw::MAX_ELEMENT_BYTES - hdr => r,
            _ => {
                let pages = fw::element_pages(&head, ABI).unwrap_or(0);
                if pages == 0 || pages > max_pages || pages > self.msgq_used() {
                    self.running = false;
                    return Err(Error::Gsp("bad status-queue message: transport stopped at", rptr));
                }
                crate::println!("nv_rs: status queue: bad message dropped at {}", rptr);
                self.shm.wr32(q.msgq_read_ptr(), (rptr + pages) % cnt);
                return Ok(None);
            }
        };
        let pages = match fw::element_pages(&head, ABI) {
            Ok(p) if p as usize * GSP_PAGE as usize >= hdr + rpc.length as usize => p,
            _ => (hdr + rpc.length as usize).div_ceil(GSP_PAGE as usize) as u32,
        };
        if !poll(1_000_000, || self.msgq_used() >= pages) { return Err(Error::Timeout("rest of a status-queue message")) }
        let len = rpc.length as usize;
        let first = len.min((cnt - rptr) as usize * GSP_PAGE as usize - hdr);
        let src = self.shm.bytes();
        self.elem[..first].copy_from_slice(&src[at + hdr..at + hdr + first]);
        if first < len {
            let wrap = q.msgq_entry(0) as usize;
            self.elem[first..len].copy_from_slice(&src[wrap..wrap + len - first]);
        }
        self.shm.wr32(q.msgq_read_ptr(), (rptr + pages) % cnt);
        Ok(Some(rpc))
    }

    fn take_stale(&mut self, function: u32, seq: u32) -> bool {
        let Some(s) = self.stale.iter_mut().find(|s| s.0 != 0 && **s == (function, seq)) else { return false };
        *s = (0, 0);
        true
    }

    /// The reply to `function` (sequence `seq`; events carry none), handling events meanwhile (`wait`).
    /// Returns its RPC result and payload length; the payload is copied into `rx`.
    fn wait(&mut self, function: u32, seq: u32, rx: &mut [u8], ms: u64) -> Result<(u32, usize), Error> {
        let end = now_us() + ms * 1000;
        loop {
            if !self.running { return Err(Error::Gsp("transport stopped", function)) }
            let left = end.saturating_sub(now_us());
            if left == 0 { return Err(Error::Timeout("GSP-RM reply")) }
            let Some(m) = self.recv(left)? else { continue };
            let n = m.payload_len();
            if m.function == function && (function >= 0x1000 || m.sequence == seq) {
                let c = n.min(rx.len());
                rx[..c].copy_from_slice(&self.elem[fw::RPC_HEADER_BYTES..fw::RPC_HEADER_BYTES + c]);
                return Ok((m.result, n));
            }
            if self.take_stale(m.function, m.sequence) {
                if m.result != 0 { crate::println!("nv_rs: GSP-RM: RPC {} answered {:#x}", m.function, m.result) }
                continue;
            }
            let p = &self.elem[fw::RPC_HEADER_BYTES..fw::RPC_HEADER_BYTES + n];
            match m.function {
                function::EVENT_OS_ERROR_LOG if n >= 16 => {
                    let text = &p[16..];
                    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len()).min(256);
                    crate::println!("nv_rs: GSP-RM error log: Xid {} {}", fw::rd32(p, 0).unwrap_or(0), core::str::from_utf8(&text[..end]).unwrap_or("?"));
                }
                function::EVENT_RUN_CPU_SEQUENCER => crate::println!("nv_rs: GSP-RM asked for the CPU sequencer, which is not ported (GB20x boots without it)"),
                f => crate::println!("nv_rs: GSP-RM event {:#x} ({} bytes)", f, n),
            }
        }
    }

    fn send(&mut self, function: u32, tx: &[u8]) -> Result<(), Error> {
        let seq = self.rpc_seq;
        self.rpc_seq = self.rpc_seq.wrapping_add(1);
        self.push(function, tx, seq)?;
        self.stale[self.stale_next % self.stale.len()] = (function, seq);
        self.stale_next += 1;
        Ok(())
    }

    /// One RPC and its reply: `(rpc_result, payload length)`.
    pub fn rpc(&mut self, function: u32, tx: &[u8], rx: &mut [u8]) -> Result<(u32, usize), Error> {
        let seq = self.rpc_seq;
        self.rpc_seq = self.rpc_seq.wrapping_add(1);
        self.push(function, tx, seq)?;
        self.wait(function, seq, rx, RPC_MS)
    }

    /// New words of the LOGINIT / LOGINTR / LOGRM rings into the RAM log (`/proc/driver/nvidia/gpus/*/libos`).
    pub fn drain_logs(&mut self) {
        let mut out = [0u64; 512];
        for i in 0..LOGS.len() {
            let n = self.cursors[i].drain_words(self.logs[i].bytes(), &mut out);
            if n == 0 { continue }
            crate::println!("nv_rs: {}: {} new words", core::str::from_utf8(LOGS[i]).unwrap_or("?"), n);
            super::dev::log_words(LOGS[i], &out[..n]);
        }
    }
}
