//! A software GB202 (RTX 5090) behind `RegisterIo`, for QEMU (cmdline `nv_rs.mock`,
//! scripts/nvdriver-smoke.sh). It plays the FSP, the GSP-FMC and GSP-RM and
//! checks what the driver hands each of them, so `gsp.rs` and the nv-rs-core
//! code under it run end to end without silicon.
//!
//! It checks the driver's half of each contract, not the firmware's: there is
//! no SHA-384/ECDSA verification and no RISC-V. Instead the test firmware
//! (real containers: an ELF32 FMC with image/hash/publickey/signature sections,
//! a raw RISC-V bootloader, an ELF64 GSP-RM with .fwimage/.fwversion/
//! .fwsignature_gb20x) carries markers the mock looks for at the DMA addresses
//! it is given:
//! - the FMC image starts with `FERRITE-MOCK-FMC`; the COT hash equals image[16..64];
//! - the bootloader starts with `FERRITE-MOCK-BL`;
//! - .fwimage starts with `FERRITE-MOCK-GSP` (found by walking the radix-3 table)
//!   and its last page is mapped;
//! - .fwsignature_gb20x starts with `FERRITE-MOCK-SIG`.
use alloc::{boxed::Box, collections::BTreeMap, format, string::String, vec, vec::Vec};
use nv_rs_abi::NvStatus;
use nv_rs_core::gpu::fsp;
use nv_rs_core::gpu::ga10x_gsp::{self as fw, function, GSP_PAGE};
use nv_rs_core::gpu::gsp_boot::{riscv_reg, GB20X_PMU_RESERVED, GSP_FW_WPR_META_MAGIC};
use nv_rs_core::gpu::gsp_rpc::mctp_create_nvdm_header;
use nv_rs_core::gpu::registers::RegisterIo;
use super::dma::phys;
use super::gsp::{Gsp, PciFacts, ABI, GSP, LOGS, RV};

const BOOT0: u32 = 0x1b20_00a1;
/// arch 0x1b (Blackwell 2), implementation 2 (GB202)
const BOOT42: u32 = 0x1b20_0000;
const FB_MIB: u32 = 32607;
const THERM_FSP_BOOT_COMPLETE: u32 = 0x00ad_00bc;
const EMEMC: u32 = 0x008f_2ac0;
const EMEMD: u32 = 0x008f_2ac4;
const QUEUE_HEAD: u32 = 0x008f_2c00;
const QUEUE_TAIL: u32 = 0x008f_2c04;
const MSGQ_HEAD: u32 = 0x008f_2c80;
const MSGQ_TAIL: u32 = 0x008f_2c84;
const RISCV_CPUCTL: u32 = GSP + RV + 0x388;
const DOORBELL: u32 = GSP + 0xc00;

/// GSP-RM's view of the queues once the GSP-FMC "started" it.
#[derive(Clone, Copy)]
struct Rm { cmdq: u64, msgq: u64, count: u32, logs: [u64; 3] }

pub struct MockGb202 {
    regs: BTreeMap<u32, u32>,
    emem: [u32; 256],
    emem_off: usize,
    emem_inc: (bool, bool),
    rm: Option<Rm>,
    cmd_seq: u32,
    elem_seq: u32,
}

/// What the mock checked, in order; a line starting with "FAIL" fails the test.
static LOG: crate::sync::SpinLock<Vec<String>> = crate::sync::SpinLock::new(Vec::new());

fn rd32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).and_then(|s| <[u8; 4]>::try_from(s).ok()).map(u32::from_le_bytes).unwrap_or(0)
}
fn rd64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).and_then(|s| <[u8; 8]>::try_from(s).ok()).map(u64::from_le_bytes).unwrap_or(0)
}
fn at64(pa: u64, i: u64) -> u64 { rd64(phys(pa + i * 8, 8), 0) }
fn need(ok: bool, what: &'static str) -> Result<(), &'static str> { if ok { Ok(()) } else { Err(what) } }

/// The legacy element checksum: XOR of every u64, folded, with the checksum word itself zero.
fn checksum(e: &[u8]) -> u32 {
    let s = (0..e.len() / 8).fold(0u64, |s, i| s ^ (rd64(e, i * 8) & if i == 4 { !0xffff_ffff } else { !0 }));
    (s >> 32) as u32 ^ s as u32
}

impl MockGb202 {
    pub fn new() -> Self {
        let regs = [(0, BOOT0), (0xa00, BOOT42), (0x11_83a4, FB_MIB), (THERM_FSP_BOOT_COMPLETE, 0xff)].into_iter().collect();
        Self { regs, emem: [0; 256], emem_off: 0, emem_inc: (false, false), rm: None, cmd_seq: 0, elem_seq: 0 }
    }

    fn note(&mut self, s: String) { LOG.lock().push(s) }

    /// The FSP takes the message in its EMEM queue (the driver rang QUEUE_HEAD) and answers it.
    fn fsp_message(&mut self) {
        let words = (self.regs.get(&QUEUE_TAIL).copied().unwrap_or(0) / 4 + 1) as usize;
        let pkt: Vec<u8> = self.emem[..words.min(256)].iter().flat_map(|w| w.to_le_bytes()).collect();
        self.regs.insert(QUEUE_HEAD, 0);
        self.regs.insert(QUEUE_TAIL, 0);
        let error = match self.cot(&pkt) {
            Ok(()) => {
                // the GSP-FMC reports success by clearing MAILBOX0
                self.regs.insert(riscv_reg::NV_PGSP_FALCON_MAILBOX0, 0);
                self.note(format!("FSP: COT message ({} bytes) accepted; GSP-FMC started GSP-RM", pkt.len()));
                0
            }
            Err(why) => { self.note(format!("FAIL FSP: {why}")); 1 }
        };
        self.emem[..5].copy_from_slice(&[0xc000_0000, mctp_create_nvdm_header(0x15), 0, 0x14, error]);
        self.regs.insert(MSGQ_HEAD, 0);
        self.regs.insert(MSGQ_TAIL, 16);
    }

    /// `NVDM_TYPE_COT`: the FMC, its hash/key/signature and `GSP_FMC_BOOT_PARAMS`.
    fn cot(&mut self, pkt: &[u8]) -> Result<(), &'static str> {
        need(pkt.len() == fsp::COT_PACKET_BYTES, "COT packet length")?;
        need(rd32(pkt, 0) == 0xc000_0000 && rd32(pkt, 4) == mctp_create_nvdm_header(0x14), "MCTP/NVDM header")?;
        let p = &pkt[8..];
        need(rd32(p, 0) == 2 | 860 << 16, "COT version/size")?;
        let image = phys(rd64(p, 4), 64);
        need(&image[..16] == b"FERRITE-MOCK-FMC", "FMC image at its DMA address")?;
        need(p[36..84] == image[16..64], "COT hash is the FMC's")?;
        need(p[84..181].iter().any(|&b| b != 0) && p[468..564].iter().any(|&b| b != 0), "FMC public key and signature")?;
        need(rd64(p, 24) == fsp::frts_offset_from_fb_end(GB20X_PMU_RESERVED) && rd32(p, 32) == fsp::FRTS_BYTES, "FRTS placement")?;
        let args = phys(rd64(p, 852), fsp::FMC_ARGS_BYTES);
        need(rd32(args, 8) == 1 && rd32(args, 12) == 256 && rd32(args, 36) == 1 && rd32(args, 40) == 1, "GSP_FMC_BOOT_PARAMS")?;
        self.note(format!("FSP: FMC image, hash, key, signature, FRTS at FB end - {:#x}", rd64(p, 24)));
        self.wpr(rd64(args, 16))?;
        self.libos(rd64(args, 48))
    }

    /// `GspFwWprMeta`, and the images it points at (what the GSP-FMC loads into WPR2).
    fn wpr(&mut self, pa: u64) -> Result<(), &'static str> {
        let m = phys(pa, 256);
        need(rd64(m, 0) == GSP_FW_WPR_META_MAGIC, "GspFwWprMeta magic")?;
        // GH100/GB20x leave fbSize and the WPR2 offsets to the FMC; the PMU reserve is the driver's
        need(rd64(m, 0xb0) == 0 && rd32(m, 0xf4) as u64 == GB20X_PMU_RESERVED as u64, "GspFwWprMeta GH100 fields")?;
        // radix 3: level 0 -> the level-1 page -> level-2 pages -> .fwimage pages
        let (table, len) = (rd64(m, 0x10), rd64(m, 0x18));
        let l1 = at64(table, 0);
        let page = |n: u64| at64(at64(l1, n / 512), n % 512);
        need(&phys(page(0), 16)[..] == b"FERRITE-MOCK-GSP", ".fwimage through the radix-3 table")?;
        need(page(len.div_ceil(GSP_PAGE) - 1) != 0, "last .fwimage page mapped")?;
        need(&phys(rd64(m, 0x20), 15)[..] == b"FERRITE-MOCK-BL", "bootloader")?;
        need(&phys(rd64(m, 0x48), 16)[..] == b"FERRITE-MOCK-SIG" && rd64(m, 0x50) % 256 == 0, ".fwsignature_gb20x")?;
        self.note(format!("GSP-FMC: WPR meta ok: .fwimage {} bytes via radix 3, heap {} MiB, PMU reserve {:#x}", len, rd64(m, 0x80) >> 20, rd32(m, 0xf4)));
        Ok(())
    }

    /// LibOS arguments: the three log rings and RMARGS, then GSP-RM comes up on the queues.
    fn libos(&mut self, pa: u64) -> Result<(), &'static str> {
        let a = phys(pa, GSP_PAGE as usize);
        let mut logs = [0u64; 3];
        for (i, name) in LOGS.iter().enumerate() {
            let e = &a[i * 0x20..];
            need(rd64(e, 0) == fw::libos_id8(name) && rd64(e, 0x10) == fw::LIBOS_LOG_BYTES && e[0x18] == 1 && e[0x19] == 1, "LibOS log argument")?;
            logs[i] = rd64(e, 8);
            need(at64(logs[i], 1) == logs[i], "LibOS log PTEs")?;
        }
        let e = &a[3 * 0x20..];
        need(rd64(e, 0) == fw::libos_id8(b"RMARGS"), "RMARGS argument")?;
        let rmargs = phys(rd64(e, 8), 0x20);
        let shm = rd64(rmargs, 0);
        need(at64(shm, 0) == shm, "queue PTE array")?;
        let (cmdq, msgq) = (shm + rd64(rmargs, 0x10), shm + rd64(rmargs, 0x18));
        let count = rd32(phys(cmdq, 16), 12);
        need(count > 0 && rd32(phys(cmdq, 16), 8) == GSP_PAGE as u32, "command queue header")?;
        self.rm = Some(Rm { cmdq, msgq, count, logs });
        self.note(format!("GSP-RM: queues at {:#x} ({} pages each), LibOS logs at {:#x}", shm, count, logs[0]));
        // GSP-RM's boot: the queued requests, a few log words, GSP_INIT_DONE
        self.serve();
        for (i, w) in [fw::libos_id8(b"MOCKINIT"), 0x5090, 0x1b2].iter().enumerate() {
            let l = phys(logs[0], 32);
            l[8 + i * 8..16 + i * 8].copy_from_slice(&w.to_le_bytes());
            l[..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
        }
        self.post(function::EVENT_GSP_INIT_DONE, 0, 0, &[]);
        Ok(())
    }

    /// Takes every element the driver published since the last call and answers it.
    fn serve(&mut self) {
        let Some(rm) = self.rm else { return };
        let page = GSP_PAGE as usize;
        let rptr_at = phys(rm.msgq + 0x20, 4);
        let mut r = rd32(rptr_at, 0);
        let w = rd32(phys(rm.cmdq + 0x10, 4), 0);
        while r != w {
            let first = phys(rm.cmdq + GSP_PAGE + r as u64 * GSP_PAGE, page);
            let pages = rd32(first, 40).max(1);
            let mut e = Vec::with_capacity(pages as usize * page);
            for i in 0..pages { e.extend_from_slice(phys(rm.cmdq + GSP_PAGE + ((r + i) % rm.count) as u64 * GSP_PAGE, page)) }
            r = (r + pages) % rm.count;
            let (len, func, seq) = (rd32(&e, 48 + 8) as usize, rd32(&e, 48 + 12), rd32(&e, 48 + 24));
            if checksum(&e) != rd32(&e, 32) || rd32(&e, 36) != self.cmd_seq || len < 32 || 48 + len > e.len() {
                self.note(format!("FAIL GSP-RM: bad element (function {func}, element seq {} want {})", rd32(&e, 36), self.cmd_seq));
                continue;
            }
            self.cmd_seq += 1;
            let payload = &e[48 + 32..48 + len];
            match func {
                function::GSP_SET_SYSTEM_INFO => {
                    let ok = payload.len() == fw::SYSTEM_INFO_BYTES;
                    self.note(format!("{}GSP-RM: GSP_SET_SYSTEM_INFO ({} bytes)", if ok { "" } else { "FAIL " }, payload.len()));
                }
                function::SET_REGISTRY => self.note(format!("GSP-RM: SET_REGISTRY ({} bytes)", payload.len())),
                f => self.note(format!("GSP-RM: RPC {f} seq {seq} ({} bytes)", payload.len())),
            }
            // GET_GSP_STATIC_INFO answers with a recognisable block; everything else with an empty OK
            let reply: &[u8] = if func == function::GET_GSP_STATIC_INFO { b"FERRITE-MOCK GB202 static info" } else { &[] };
            self.post(func, seq, 0, reply);
        }
        rptr_at.copy_from_slice(&r.to_le_bytes());
    }

    /// One message into the status queue, as GSP-RM writes it.
    fn post(&mut self, func: u32, seq: u32, result: u32, payload: &[u8]) {
        let Some(rm) = self.rm else { return };
        let mut e = vec![0u8; fw::MAX_ELEMENT_BYTES];
        let Ok(len) = fw::frame_element_abi(&mut e, func, payload, seq, self.elem_seq, ABI) else { return };
        self.elem_seq += 1;
        e[48 + 16..48 + 24].copy_from_slice(&[result.to_le_bytes(), [0; 4]].concat());
        e[32..36].fill(0);
        let sum = checksum(&e[..len]);
        e[32..36].copy_from_slice(&sum.to_le_bytes());
        let wp = phys(rm.msgq + 0x10, 4);
        let mut w = rd32(wp, 0);
        for chunk in e[..len].chunks(GSP_PAGE as usize) {
            phys(rm.msgq + GSP_PAGE + w as u64 * GSP_PAGE, chunk.len()).copy_from_slice(chunk);
            w = (w + 1) % rm.count;
        }
        wp.copy_from_slice(&w.to_le_bytes());
    }
}

impl RegisterIo for MockGb202 {
    fn read32(&mut self, off: u32) -> Result<u32, NvStatus> {
        Ok(match off {
            // the GSP's registers answer only the FSP until it released them
            // released, BR privilege lockdown clear
            riscv_reg::NV_PGSP_FALCON_HWCFG2 => if self.rm.is_some() { riscv_reg::FALCON_HWCFG2_RESET_READY } else { 0xbadf_4100 },
            RISCV_CPUCTL => if self.rm.is_some() { 0x80 } else { 0 },
            EMEMD => {
                let v = self.emem[self.emem_off / 4 % 256];
                if self.emem_inc.1 { self.emem_off += 4 }
                v
            }
            _ => self.regs.get(&off).copied().unwrap_or(0),
        })
    }
    fn write32(&mut self, off: u32, v: u32) -> Result<(), NvStatus> {
        match off {
            EMEMC => { self.emem_off = (v & 0xfffc) as usize; self.emem_inc = (v & 1 << 24 != 0, v & 1 << 25 != 0) }
            EMEMD => { self.emem[self.emem_off / 4 % 256] = v; if self.emem_inc.0 { self.emem_off += 4 } }
            QUEUE_HEAD => { self.regs.insert(off, v); self.fsp_message() }
            DOORBELL => self.serve(),
            _ => { self.regs.insert(off, v); }
        }
        Ok(())
    }
}

/// Boots the mock GPU through `Gsp::boot`, makes one RPC round trip, and reports.
pub fn run() -> Option<Box<dyn super::dev::Gpu>> {
    let facts = PciFacts {
        name: "0000:01:00.0".into(), bus: 1, dev: 0,
        vendor: 0x10de, device: 0x2b85, sub_vendor: 0x10de, sub_device: 0x0000, rev: 0xa1,
        bars: [0xf000_0000, 0x40_0000_0000, 0x48_0000_0000], bar0_64b: false,
        link_cap: 0x0070_4d05, flr: true, primary: false,
    };
    super::GPUS.lock().push(super::GpuInfo {
        bus: 1, dev: 0, func: 0, device_id: 0x2b85, boot0: BOOT0, boot42: BOOT42,
        arch: 0x1b, impl_id: 2, vram_mib: FB_MIB as u64, fsp_boot_complete: 0xff,
    });
    crate::println!("nv_rs: mock GB202 (RTX 5090) at {}: no silicon, the FSP/GSP-FMC/GSP-RM sides are software", facts.name);
    let result = Gsp::boot(MockGb202::new(), &facts).and_then(|mut g| {
        let mut rx = [0u8; 64];
        let (status, n) = g.rpc(function::GET_GSP_STATIC_INFO, &[], &mut rx)?;
        crate::println!("nv_rs: mock: GET_GSP_STATIC_INFO -> status {:#x}, {} bytes: {:?}", status, n, core::str::from_utf8(&rx[..n.min(64)]).unwrap_or("?"));
        Ok(g)
    });
    let failed = LOG.lock().iter().inspect(|l| crate::println!("nv_rs: mock: {l}")).filter(|l| l.starts_with("FAIL")).count() > 0;
    match result {
        Ok(g) if !failed => {
            crate::println!("nv_rs: mock: PASS (FSP COT -> GSP-FMC -> WPR2 -> GSP-RM -> GSP_INIT_DONE -> RPC)");
            Some(Box::new(g))
        }
        Ok(_) => { crate::println!("nv_rs: mock: FAIL (see the checks above)"); None }
        Err(e) => { crate::println!("nv_rs: mock: FAIL {:?}", e); None }
    }
}
