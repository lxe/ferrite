//! xHCI 1.1 USB Host Controller driver (PCI class 0x0c0330).
//! Supports QEMU `qemu-xhci` (1b36:000d) and bare-metal Intel Z690 xHCI (8086:7ae0).
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use crate::arch::cpu;
use crate::mm::{frame, p2v};
use crate::pci::Dev;
use crate::sync::{Once, SpinLock};
use crate::task::wait::WaitQueue;
use crate::time;

const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_ISOCH: u32 = 5;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDRESS_DEV: u32 = 11;
const TRB_CONFIG_EP: u32 = 12;
const TRB_EVAL_CTX: u32 = 13;
const TRB_RESET_EP: u32 = 14;
const TRB_STOP_EP: u32 = 15;
const TRB_SET_TR_DEQ: u32 = 16;

const EV_TRANSFER: u32 = 32;
const EV_CMD_COMP: u32 = 33;
const EV_PORT_STATUS: u32 = 34;

pub const CC_SUCCESS: u8 = 1;
pub const CC_USB_TX_ERR: u8 = 4;
pub const CC_STALL: u8 = 6;
pub const CC_SHORT_PKT: u8 = 13;
pub const CC_MISSED_SERVICE: u8 = 23;
pub const CC_RING_UNDERRUN: u8 = 25;
pub const CC_RING_OVERRUN: u8 = 26;

pub const EP_ISOCH_OUT: u8 = 1;
pub const EP_BULK_OUT: u8 = 2;
pub const EP_INTR_OUT: u8 = 3;
pub const EP_CTRL: u8 = 4;
pub const EP_ISOCH_IN: u8 = 5;
pub const EP_BULK_IN: u8 = 6;
pub const EP_INTR_IN: u8 = 7;

#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
struct Trb {
    param: u64,
    status: u32,
    control: u32,
}

#[repr(C, align(64))]
#[derive(Clone, Copy, Default)]
struct ErstEntry {
    base: u64,
    size: u32,
    rsvd: u32,
}

struct Ring {
    pa: u64,
    va: *mut Trb,
    enq: usize,
    cycle: u32,
}
unsafe impl Send for Ring {}

impl Ring {
    fn new() -> Option<Self> {
        let pfn = frame::alloc_zeroed()?;
        let pa = (pfn as u64) << 12;
        let va = p2v(pa) as *mut Trb;
        // 255 usable TRBs + Link TRB at index 255
        unsafe {
            va.add(255).write_volatile(Trb {
                param: pa,
                status: 0,
                control: (TRB_LINK << 10) | (1 << 1), // Toggle Cycle
            });
        }
        Some(Self { pa, va, enq: 0, cycle: 1 })
    }
    fn push(&mut self, param: u64, status: u32, control_no_cycle: u32) -> u64 {
        let idx = self.enq;
        let trb_pa = self.pa + (idx as u64) * 16;
        let c = self.cycle;
        unsafe {
            let p = self.va.add(idx);
            (*p).param = param;
            (*p).status = status;
            fence(Ordering::Release);
            core::ptr::write_volatile(&mut (*p).control, control_no_cycle | c);
        }
        self.enq += 1;
        if self.enq == 255 {
            // Activate Link TRB with current cycle bit, then toggle cycle
            unsafe {
                let link = self.va.add(255);
                (*link).param = self.pa;
                (*link).status = 0;
                fence(Ordering::Release);
                core::ptr::write_volatile(&mut (*link).control, (TRB_LINK << 10) | (1 << 1) | c);
            }
            self.enq = 0;
            self.cycle ^= 1;
        }
        trb_pa
    }
}

pub type IntrCallback = fn(slot: u8, ep_dci: u8, data: &[u8]);
/// Generic completion callback for async (e.g. Isochronous audio/video) endpoints:
/// `(slot, dci, trb_pa, cc, residual)`. `trb_pa == 0` for ring underrun/overrun advisory events.
pub type XferCallback = fn(slot: u8, ep_dci: u8, trb_pa: u64, cc: u8, residual: u32);

struct IntrEndpoint {
    slot: u8,
    dci: u8,
    max_pkt: u16,
    dma_pa: u64,
    dma_va: *mut u8,
    cb: IntrCallback,
}
unsafe impl Send for IntrEndpoint {}

struct AsyncEndpoint {
    slot: u8,
    dci: u8,
    cb: XferCallback,
}

struct SlotState {
    out_ctx_pa: u64,
    out_ctx_va: *mut u8,
    in_ctx_pa: u64,
    in_ctx_va: *mut u8,
    rings: [Option<Ring>; 32], // indexed by DCI 1..=31
}
unsafe impl Send for SlotState {}

struct CmdResult {
    done: bool,
    cc: u8,
    slot: u8,
}

struct XferResult {
    done: bool,
    cc: u8,
    residual: u32,
}

struct XhciInner {
    cap: u64,
    op: u64,
    rt: u64,
    db: u64,
    max_slots: u8,
    max_ports: u8,
    ctx_size: usize,
    cmd_ring: Ring,
    ev_pa: u64,
    ev_va: *const Trb,
    ev_deq: usize,
    ev_cycle: u32,
    dcbaa_va: *mut u64,
    slots: Vec<Option<Box<SlotState>>>,
    cmd_res: CmdResult,
    // Pending synchronous transfer completion indexed by (slot, dci)
    sync_wait: Option<(u8, u8)>,
    sync_res: XferResult,
    intr_eps: Vec<IntrEndpoint>,
    async_eps: Vec<AsyncEndpoint>,
}
unsafe impl Send for XhciInner {}

/// Sleeping mutex for serializing USB commands/control transfers WITHOUT
/// disabling CPU interrupts during 50-500 ms USB hardware waits.
struct UsbMutex {
    held: SpinLock<bool>,
    wq: WaitQueue,
}
struct UsbMutexGuard<'a>(&'a UsbMutex);
impl UsbMutex {
    const fn new() -> Self { Self { held: SpinLock::new(false), wq: WaitQueue::new() } }
    fn lock(&self) -> UsbMutexGuard<'_> {
        loop {
            {
                let mut h = self.held.lock();
                if !*h { *h = true; return UsbMutexGuard(self); }
            }
            if cpu::irqs_enabled() && crate::task::kthread::ready() && crate::task::current().tid != 0 {
                crate::task::wait::wait_uninterruptible(&[&self.wq], || {
                    let mut h = self.held.lock();
                    if !*h { *h = true; Some(()) } else { None }
                });
                return UsbMutexGuard(self);
            }
            core::hint::spin_loop();
        }
    }
}
impl Drop for UsbMutexGuard<'_> {
    fn drop(&mut self) {
        *self.0.held.lock() = false;
        self.0.wq.wake_one();
    }
}

pub struct Xhci {
    pub pci: Arc<Dev>,
    pub max_ports: u8,
    pub started_ns: AtomicU64,
    inner: SpinLock<XhciInner>,
    cmd_lock: UsbMutex,
    pending_ports: SpinLock<Vec<u8>>,
    wq: WaitQueue,
    irq_count: AtomicU64,
    use_irqs: AtomicBool,
}

static XHCI: Once<Arc<Xhci>> = Once::new();
pub fn controller() -> Option<&'static Arc<Xhci>> { XHCI.try_get() }

#[inline] fn r32(a: u64) -> u32 { unsafe { core::ptr::read_volatile(a as *const u32) } }
#[inline] fn w32(a: u64, v: u32) { unsafe { core::ptr::write_volatile(a as *mut u32, v) } }
#[inline] fn w64(a: u64, v: u64) {
    unsafe {
        core::ptr::write_volatile(a as *mut u32, v as u32);
        core::ptr::write_volatile((a + 4) as *mut u32, (v >> 32) as u32);
    }
}

fn delay_us(us: u64) {
    let end = time::now() + us * 1000;
    while time::now() < end { core::hint::spin_loop(); }
}

fn xhci_irq() {
    if let Some(ctrl) = XHCI.try_get() {
        ctrl.irq_count.fetch_add(1, Ordering::Relaxed);
        ctrl.use_irqs.store(true, Ordering::Release);
        ctrl.drain_events();
    }
}

impl XhciInner {
    #[inline]
    fn ring_db(&self, slot: u8, target: u32) {
        fence(Ordering::Release);
        w32(self.db + (slot as u64) * 4, target);
    }

    fn arm_intr_trb(&mut self, slot: u8, dci: u8, dma_pa: u64, max_pkt: u16) {
        if let Some(Some(st)) = self.slots.get_mut(slot as usize) {
            if let Some(ring) = st.rings[dci as usize].as_mut() {
                // Normal TRB: IOC (bit 5) | ISP (bit 2)
                ring.push(dma_pa, max_pkt as u32, (TRB_NORMAL << 10) | (1 << 5) | (1 << 2));
                self.ring_db(slot, dci as u32);
            }
        }
    }

    fn poll_events_locked(&mut self) -> (Vec<(IntrCallback, u8, u8, Vec<u8>)>, Vec<(XferCallback, u8, u8, u64, u8, u32)>, Vec<u8>) {
        let mut callbacks = Vec::new();
        let mut async_cbs = Vec::new();
        let mut port_events = Vec::new();
        let mut processed = false;
        loop {
            // xHCI §4.9.4: hardware writes param & status before toggling the
            // cycle bit in `control`. Read `control` first, acquire-fence, then
            // read `param` & `status` so we never observe a torn 16-byte TRB.
            let p = unsafe { self.ev_va.add(self.ev_deq) };
            let control = unsafe { core::ptr::read_volatile(&(*p).control) };
            if (control & 1) != self.ev_cycle {
                break;
            }
            fence(Ordering::Acquire);
            let param = unsafe { core::ptr::read_volatile(&(*p).param) };
            let status = unsafe { core::ptr::read_volatile(&(*p).status) };
            let trb = Trb { param, status, control };
            processed = true;
            let trb_type = (trb.control >> 10) & 0x3f;
            let cc = ((trb.status >> 24) & 0xff) as u8;
            match trb_type {
                EV_CMD_COMP => {
                    let slot = ((trb.control >> 24) & 0xff) as u8;
                    self.cmd_res = CmdResult { done: true, cc, slot };
                }
                EV_TRANSFER => {
                    let slot = ((trb.control >> 24) & 0xff) as u8;
                    let dci = ((trb.control >> 16) & 0x1f) as u8;
                    let residual = trb.status & 0x00ff_ffff;
                    if self.sync_wait == Some((slot, dci)) {
                        self.sync_res = XferResult { done: true, cc, residual };
                    } else if let Some(idx) = self.intr_eps.iter().position(|e| e.slot == slot && e.dci == dci) {
                        let (max_pkt, dma_pa, dma_va, cb) = {
                            let e = &self.intr_eps[idx];
                            (e.max_pkt, e.dma_pa, e.dma_va, e.cb)
                        };
                        if cc == CC_SUCCESS || cc == CC_SHORT_PKT {
                            let got = (max_pkt as usize).saturating_sub(residual as usize);
                            if got > 0 {
                                let slice = unsafe { core::slice::from_raw_parts(dma_va, got) };
                                callbacks.push((cb, slot, dci, slice.to_vec()));
                            }
                            // Re-arm immediately for continuous HID reports only when the
                            // transfer succeeded (avoid IRQ storms on halted/errored endpoints).
                            self.arm_intr_trb(slot, dci, dma_pa, max_pkt);
                        }
                    } else if let Some(ae) = self.async_eps.iter().find(|e| e.slot == slot && e.dci == dci) {
                        async_cbs.push((ae.cb, slot, dci, trb.param, cc, residual));
                    }
                }
                EV_PORT_STATUS => {
                    let port = ((trb.param >> 24) & 0xff) as u8;
                    if port > 0 && !port_events.contains(&port) {
                        port_events.push(port);
                    }
                }
                _ => {}
            }
            self.ev_deq += 1;
            if self.ev_deq == 256 {
                self.ev_deq = 0;
                self.ev_cycle ^= 1;
            }
        }
        if processed {
            let erdp = self.ev_pa + (self.ev_deq as u64) * 16;
            w64(self.rt + 0x20 + 0x18, erdp | (1 << 3)); // clear EHB
            let sts = r32(self.op + 0x04);
            if sts & (1 << 3) != 0 {
                w32(self.op + 0x04, 1 << 3); // W1C EINT
            }
            let iman = r32(self.rt + 0x20);
            if iman & 1 != 0 {
                w32(self.rt + 0x20, iman | 1); // W1C IP, preserve IE
            }
        }
        (callbacks, async_cbs, port_events)
    }
}

impl Xhci {
    fn dispatch_cbs(&self, cbs: (Vec<(IntrCallback, u8, u8, Vec<u8>)>, Vec<(XferCallback, u8, u8, u64, u8, u32)>, Vec<u8>)) {
        for (cb, slot, dci, data) in cbs.0 { cb(slot, dci, &data); }
        for (cb, slot, dci, trb_pa, cc, res) in cbs.1 { cb(slot, dci, trb_pa, cc, res); }
        if !cbs.2.is_empty() {
            // Route to USB's own dedicated usb_worker (never shared kworker!).
            if crate::usb::worker_ready() {
                for port in cbs.2 {
                    crate::usb::enqueue_port_change(port);
                }
            } else {
                let mut pp = self.pending_ports.lock();
                for port in cbs.2 {
                    if !pp.contains(&port) { pp.push(port); }
                }
            }
        }
    }

    pub fn take_pending_ports(&self) -> Vec<u8> {
        core::mem::take(&mut *self.pending_ports.lock())
    }

    fn drain_events(&self) {
        let cbs = {
            let mut g = self.inner.lock();
            g.poll_events_locked()
        };
        self.dispatch_cbs(cbs);
        self.wq.wake_all();
    }

    pub fn irq_count(&self) -> u64 { self.irq_count.load(Ordering::Relaxed) }

    fn wait_cmd(&self, timeout_ms: u64) -> Option<(u8, u8)> {
        let deadline = time::now() + timeout_ms * 1_000_000;
        let can_sleep = cpu::irqs_enabled() && self.use_irqs.load(Ordering::Acquire);
        loop {
            let cbs = {
                let mut g = self.inner.lock();
                let cbs = g.poll_events_locked();
                if g.cmd_res.done {
                    let r = (g.cmd_res.cc, g.cmd_res.slot);
                    g.cmd_res.done = false;
                    drop(g);
                    self.dispatch_cbs(cbs);
                    return Some(r);
                }
                cbs
            };
            self.dispatch_cbs(cbs);
            if time::now() >= deadline { return None }
            if can_sleep {
                let _ = crate::task::wait::wait_uninterruptible_until(&[&self.wq], deadline, || {
                    let g = self.inner.lock();
                    if g.cmd_res.done { Some(()) } else { None }
                });
            } else {
                core::hint::spin_loop();
            }
        }
    }

    fn wait_sync_xfer(&self, timeout_ms: u64) -> Option<(u8, u32)> {
        let deadline = time::now() + timeout_ms * 1_000_000;
        let can_sleep = cpu::irqs_enabled() && self.use_irqs.load(Ordering::Acquire);
        loop {
            let cbs = {
                let mut g = self.inner.lock();
                let cbs = g.poll_events_locked();
                if g.sync_res.done {
                    let r = (g.sync_res.cc, g.sync_res.residual);
                    g.sync_res.done = false;
                    g.sync_wait = None;
                    drop(g);
                    self.dispatch_cbs(cbs);
                    return Some(r);
                }
                cbs
            };
            self.dispatch_cbs(cbs);
            let now = time::now();
            if now >= deadline {
                let mut g = self.inner.lock();
                g.sync_wait = None;
                return None;
            }
            if can_sleep {
                let _ = crate::task::wait::wait_uninterruptible_until(&[&self.wq], deadline, || {
                    let g = self.inner.lock();
                    if g.sync_res.done { Some(()) } else { None }
                });
            } else {
                core::hint::spin_loop();
            }
        }
    }

    /// Check if root port `port` (1-based) has a connected device; power on if needed, reset, and return xHCI speed ID.
    pub fn probe_and_reset_port(&self, port: u8) -> Option<u8> {
        let portsc_addr = {
            let g = self.inner.lock();
            if port == 0 || port > g.max_ports { return None }
            g.op + 0x400 + ((port as u64 - 1) * 0x10)
        };
        let mut v = r32(portsc_addr);
        // Ensure Port Power (PP, bit 9) is enabled on real hardware xHCI controllers
        if v & (1 << 9) == 0 {
            w32(portsc_addr, 1 << 9);
            delay_us(20_000);
            v = r32(portsc_addr);
        }
        if v & 1 == 0 { return None } // CCS == 0: nothing attached
        // USB3 ports may already be enabled (PED=1) on connect
        if v & 2 == 0 {
            // Preserve PP (bit 9), write PR (bit 4) without touching RW1CS bits!
            w32(portsc_addr, (v & (1 << 9)) | (1 << 4));
            let deadline = time::now() + 200_000_000; // 200 ms
            loop {
                let cur = r32(portsc_addr);
                if cur & (1 << 4) == 0 && cur & 2 != 0 {
                    // Clear PRC (bit 21) and CSC (bit 17)
                    w32(portsc_addr, (cur & (1 << 9)) | (1 << 21) | (1 << 17));
                    break;
                }
                if time::now() >= deadline { return None }
                delay_us(500);
            }
        }
        delay_us(15_000); // 15 ms USB recovery
        let cur = r32(portsc_addr);
        if cur & 2 == 0 { return None }
        let speed = ((cur >> 10) & 0xf) as u8;
        Some(speed)
    }

    pub fn enable_slot(&self) -> Option<u8> {
        let _cl = self.cmd_lock.lock();
        {
            let mut g = self.inner.lock();
            g.cmd_res.done = false;
            g.cmd_ring.push(0, 0, TRB_ENABLE_SLOT << 10);
            g.ring_db(0, 0);
        }
        let (cc, slot) = self.wait_cmd(500)?;
        if cc == CC_SUCCESS && slot > 0 { Some(slot) } else { None }
    }

    pub fn port_status(&self, port: u8) -> u32 {
        let g = self.inner.lock();
        if port == 0 || port > g.max_ports { return 0; }
        r32(g.op + 0x400 + ((port as u64 - 1) * 0x10))
    }

    pub fn clear_port_change_bits(&self, port: u8) {
        let addr = {
            let g = self.inner.lock();
            if port == 0 || port > g.max_ports { return; }
            g.op + 0x400 + ((port as u64 - 1) * 0x10)
        };
        let cur = r32(addr);
        // Preserve PP (bit 9), write 1 to RW1CS status change bits 17..23
        let w1c = (1 << 17) | (1 << 18) | (1 << 19) | (1 << 20) | (1 << 21) | (1 << 22) | (1 << 23);
        w32(addr, (cur & (1 << 9)) | (cur & w1c));
    }

    /// Tear down active endpoints and issue `DISABLE_SLOT` for a hot-unplugged USB device.
    pub fn disable_slot(&self, slot: u8) {
        if slot == 0 { return; }
        let _cl = self.cmd_lock.lock();
        {
            let mut g = self.inner.lock();
            g.intr_eps.retain(|e| e.slot != slot);
            g.async_eps.retain(|e| e.slot != slot);
            if (slot as usize) < g.slots.len() {
                g.slots[slot as usize] = None;
            }
            g.cmd_res.done = false;
            g.cmd_ring.push(0, 0, ((slot as u32) << 24) | (TRB_DISABLE_SLOT << 10));
            g.ring_db(0, 0);
        }
        let _ = self.wait_cmd(500);
    }

    /// Address a root or hub-downstream USB device (with xHCI Route String + TT Hub Slot/Port).
    pub fn address_device_ex(
        &self,
        slot: u8,
        root_port: u8,
        route_string: u32,
        speed: u8,
        parent_hub_slot: u8,
        parent_port: u8,
    ) -> bool {
        let _cl = self.cmd_lock.lock();
        let Some(out_pfn) = frame::alloc_zeroed() else { return false };
        let Some(in_pfn) = frame::alloc_zeroed() else { return false };
        let Some(ep0_ring) = Ring::new() else { return false };
        let out_pa = (out_pfn as u64) << 12;
        let in_pa = (in_pfn as u64) << 12;
        let out_va = p2v(out_pa) as *mut u8;
        let in_va = p2v(in_pa) as *mut u8;
        let ep0_pa = ep0_ring.pa;
        // xHCI 1.2 §4.3.2 Table 4-1: initial EP0 Max Packet Size is 8 (LS), 64 (FS/HS), 512 (SS).
        // Using 64 for Full-Speed avoids Babble errors on devices with bMaxPacketSize0=64 (e.g. Keychron K3);
        // enumerate_device shrinks via EVAL_CTX if bMaxPacketSize0 < 64.
        let mps: u32 = match speed {
            2 => 8,    // Low-Speed
            1 => 64,   // Full-Speed (shrunk via EVAL_CTX if bMaxPacketSize0 < 64)
            3 => 64,   // High-Speed
            _ => 512,  // SuperSpeed / SuperSpeed+
        };
        {
            let mut g = self.inner.lock();
            let csz = g.ctx_size;
            unsafe {
                // Register Output Device Context in DCBAA[slot]
                core::ptr::write_volatile(g.dcbaa_va.add(slot as usize), out_pa);
                // Input Control Context (offset 0): A0=1 (Slot) | A1=1 (EP0)
                let icc = in_va as *mut u32;
                icc.add(0).write_volatile(0);
                icc.add(1).write_volatile(0x3);
                // Slot Context (offset csz)
                let sc = in_va.add(csz) as *mut u32;
                sc.add(0).write_volatile((route_string & 0x000f_ffff) | ((speed as u32) << 20) | (1 << 27));
                sc.add(1).write_volatile((root_port as u32) << 16);
                // TT Hub Slot ID & TT Port Number when LS/FS device sits behind a HS hub
                let tt = if parent_hub_slot != 0 && (speed == 1 || speed == 2) {
                    (parent_hub_slot as u32) | ((parent_port as u32) << 8)
                } else {
                    0
                };
                sc.add(2).write_volatile(tt);
                // EP0 Context (offset 2 * csz)
                let ep0 = in_va.add(2 * csz) as *mut u32;
                ep0.add(0).write_volatile(0);
                ep0.add(1).write_volatile((3 << 1) | ((EP_CTRL as u32) << 3) | (mps << 16));
                ep0.add(2).write_volatile((ep0_pa as u32) | 1);
                ep0.add(3).write_volatile((ep0_pa >> 32) as u32);
                ep0.add(4).write_volatile(8);
            }
            let mut st = Box::new(SlotState {
                out_ctx_pa: out_pa,
                out_ctx_va: out_va,
                in_ctx_pa: in_pa,
                in_ctx_va: in_va,
                rings: core::array::from_fn(|_| None),
            });
            st.rings[1] = Some(ep0_ring);
            if (slot as usize) >= g.slots.len() {
                g.slots.resize_with(slot as usize + 1, || None);
            }
            g.slots[slot as usize] = Some(st);
            g.cmd_res.done = false;
            g.cmd_ring.push(in_pa, 0, (TRB_ADDRESS_DEV << 10) | ((slot as u32) << 24));
            g.ring_db(0, 0);
        }
        matches!(self.wait_cmd(500), Some((CC_SUCCESS, _)))
    }

    /// Mark an addressed slot as an external USB Hub in its xHCI Slot Context (xHCI 4.6.6).
    pub fn configure_hub(&self, slot: u8, num_ports: u8, speed: u8) -> bool {
        let _cl = self.cmd_lock.lock();
        {
            let mut g = self.inner.lock();
            let csz = g.ctx_size;
            let Some(Some(st)) = g.slots.get(slot as usize) else { return false };
            let in_pa = st.in_ctx_pa;
            unsafe {
                core::ptr::write_bytes(st.in_ctx_va, 0, 4096);
                let icc = st.in_ctx_va as *mut u32;
                icc.add(1).write_volatile(1); // A0 (Slot Context)
                core::ptr::copy_nonoverlapping(st.out_ctx_va, st.in_ctx_va.add(csz), csz);
                let sc = st.in_ctx_va.add(csz) as *mut u32;
                let dw0 = sc.add(0).read_volatile() | (1 << 26); // Hub = 1
                let dw1 = (sc.add(1).read_volatile() & 0x00ff_ffff) | ((num_ports as u32) << 24);
                let mut dw2 = sc.add(2).read_volatile();
                if speed == 3 { dw2 |= 3 << 16; } // TTT = 32 FS bit-times for HS hub
                sc.add(0).write_volatile(dw0);
                sc.add(1).write_volatile(dw1);
                sc.add(2).write_volatile(dw2);
            }
            g.cmd_res.done = false;
            g.cmd_ring.push(in_pa, 0, (TRB_CONFIG_EP << 10) | ((slot as u32) << 24));
            g.ring_db(0, 0);
        }
        matches!(self.wait_cmd(500), Some((CC_SUCCESS, _)))
    }

    pub fn sleep_ms(&self, ms: u64) { delay_us(ms * 1000); }

    pub fn update_ep0_mps(&self, slot: u8, mps: u16) -> bool {
        let _cl = self.cmd_lock.lock();
        {
            let mut g = self.inner.lock();
            let csz = g.ctx_size;
            let Some(Some(st)) = g.slots.get(slot as usize) else { return false };
            let in_pa = st.in_ctx_pa;
            unsafe {
                core::ptr::write_bytes(st.in_ctx_va, 0, 4096);
                let icc = st.in_ctx_va as *mut u32;
                icc.add(1).write_volatile(1 << 1); // A1 (EP0)
                // Copy current EP0 context from output context
                core::ptr::copy_nonoverlapping(st.out_ctx_va.add(csz), st.in_ctx_va.add(2 * csz), csz);
                let ep0 = st.in_ctx_va.add(2 * csz) as *mut u32;
                let dw1 = ep0.add(1).read_volatile();
                ep0.add(1).write_volatile((dw1 & 0x0000_ffff) | ((mps as u32) << 16));
            }
            g.cmd_res.done = false;
            g.cmd_ring.push(in_pa, 0, (TRB_EVAL_CTX << 10) | ((slot as u32) << 24));
            g.ring_db(0, 0);
        }
        matches!(self.wait_cmd(500), Some((CC_SUCCESS, _)))
    }

    pub fn control_xfer(&self, slot: u8, setup: [u8; 8], data_in: bool, data: &mut [u8]) -> Result<usize, u8> {
        let _cl = self.cmd_lock.lock();
        let len = data.len();
        if len > 4096 { return Err(0xff) }
        let dma_pfn = if len > 0 { Some(frame::alloc_zeroed().ok_or(0xffu8)?) } else { None };
        let dma_pa = dma_pfn.map(|p| (p as u64) << 12).unwrap_or(0);
        if let Some(pfn) = dma_pfn {
            if !data_in {
                unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), p2v((pfn as u64) << 12) as *mut u8, len); }
            }
        }
        {
            let mut g = self.inner.lock();
            let Some(Some(st)) = g.slots.get_mut(slot as usize) else {
                if let Some(pfn) = dma_pfn { frame::put(pfn); }
                return Err(0xff);
            };
            let Some(ring) = st.rings[1].as_mut() else {
                if let Some(pfn) = dma_pfn { frame::put(pfn); }
                return Err(0xff);
            };
            let trt: u32 = if len == 0 { 0 } else if data_in { 3 } else { 2 };
            ring.push(u64::from_le_bytes(setup), 8, (TRB_SETUP << 10) | (1 << 6) | (trt << 16));
            if len > 0 {
                let dir = if data_in { 1u32 << 16 } else { 0 };
                ring.push(dma_pa, len as u32, (TRB_DATA << 10) | dir);
            }
            let stat_dir = if len == 0 || !data_in { 1u32 << 16 } else { 0 };
            ring.push(0, 0, (TRB_STATUS << 10) | (1 << 5) | stat_dir);
            g.sync_res.done = false;
            g.sync_wait = Some((slot, 1));
            g.ring_db(slot, 1);
        }
        let res = self.wait_sync_xfer(1000);
        let out = match res {
            Some((cc, residual)) if cc == CC_SUCCESS || cc == CC_SHORT_PKT => {
                let got = len.saturating_sub(residual as usize);
                if let Some(pfn) = dma_pfn {
                    if data_in && got > 0 {
                        unsafe { core::ptr::copy_nonoverlapping(p2v((pfn as u64) << 12) as *const u8, data.as_mut_ptr(), got); }
                    }
                }
                Ok(got)
            }
            Some((cc, _)) => {
                // xHCI 1.2 §4.10.2.1: a STALL (6) or Transaction Error (4) transitions
                // even EP0 (DCI 1) into Halted state. Reset EP0 + advance TR Dequeue so
                // subsequent control transfers on this device never wedge.
                if cc == CC_STALL || cc == CC_USB_TX_ERR {
                    self.reset_ep_locked_cmd(slot, 1);
                }
                Err(cc)
            }
            None => Err(0xfe),
        };
        if let Some(pfn) = dma_pfn { frame::put(pfn); }
        out
    }

    /// Internal Reset Endpoint + Set TR Dequeue helper when caller already holds `self.cmd_lock`.
    fn reset_ep_locked_cmd(&self, slot: u8, dci: u8) -> bool {
        {
            let mut g = self.inner.lock();
            g.cmd_res.done = false;
            g.cmd_ring.push(0, 0, (TRB_RESET_EP << 10) | ((dci as u32) << 16) | ((slot as u32) << 24));
            g.ring_db(0, 0);
        }
        if !matches!(self.wait_cmd(250), Some((CC_SUCCESS, _))) { return false }
        {
            let mut g = self.inner.lock();
            let Some(Some(st)) = g.slots.get(slot as usize) else { return false };
            let Some(ring) = st.rings[dci as usize].as_ref() else { return false };
            let deq = (ring.pa + (ring.enq as u64) * 16) | (ring.cycle as u64);
            g.cmd_res.done = false;
            g.cmd_ring.push(deq, 0, (TRB_SET_TR_DEQ << 10) | ((dci as u32) << 16) | ((slot as u32) << 24));
            g.ring_db(0, 0);
        }
        matches!(self.wait_cmd(250), Some((CC_SUCCESS, _)))
    }

    /// Configure (or reconfigure) a non-EP0 endpoint (`dci` = ep_num*2 + dir_in) and allocate its transfer ring.
    /// `raw_max_pkt` may be the raw USB `wMaxPacketSize` descriptor field (including HS bits 12:11 additional transactions).
    pub fn configure_endpoint(&self, slot: u8, dci: u8, ep_type: u8, raw_max_pkt: u16, interval: u8, speed: u8) -> bool {
        if dci < 2 || dci >= 32 { return false }
        let _cl = self.cmd_lock.lock();
        let Some(ring) = Ring::new() else { return false };
        let ring_pa = ring.pa;
        let xhci_interval: u32 = match ep_type {
            EP_INTR_IN | EP_INTR_OUT | EP_ISOCH_IN | EP_ISOCH_OUT => {
                if speed == 1 || speed == 2 {
                    // LS/FS: bInterval in ms -> floor(log2(ms * 8)) clamped to 3..=10
                    let frames = (interval.max(1) as u32) * 8;
                    (31 - frames.leading_zeros()).clamp(3, 10)
                } else {
                    (interval.saturating_sub(1) as u32).min(15)
                }
            }
            _ => 0,
        };
        let is_isoch = ep_type == EP_ISOCH_IN || ep_type == EP_ISOCH_OUT;
        let is_periodic = is_isoch || ep_type == EP_INTR_IN || ep_type == EP_INTR_OUT;
        let pkt_size = (raw_max_pkt & 0x7ff) as u32;
        let max_burst: u32 = if speed == 3 && is_periodic { ((raw_max_pkt >> 11) & 0x3) as u32 } else { 0 };
        let cerr: u32 = if is_isoch { 0 } else { 3 }; // xHCI 4.8.2: Isoch endpoints MUST use CErr=0
        let max_esit = if is_periodic { pkt_size * (max_burst + 1) } else { 0 };
        let avg_trb = if is_periodic { max_esit } else { 1024 };
        let old_ring_pa: Option<u64>;
        {
            let mut g = self.inner.lock();
            let csz = g.ctx_size;
            let Some(Some(st)) = g.slots.get_mut(slot as usize) else {
                frame::put((ring_pa >> 12) as usize);
                return false;
            };
            let drop_flag: u32 = if st.rings[dci as usize].is_some() { 1u32 << dci } else { 0 };
            let in_pa = st.in_ctx_pa;
            unsafe {
                core::ptr::write_bytes(st.in_ctx_va, 0, 4096);
                let icc = st.in_ctx_va as *mut u32;
                icc.add(0).write_volatile(drop_flag);
                icc.add(1).write_volatile(1 | (1u32 << dci)); // A0 | A<dci>
                // Copy Slot Context from output context and bump Context Entries
                core::ptr::copy_nonoverlapping(st.out_ctx_va, st.in_ctx_va.add(csz), csz);
                let sc = st.in_ctx_va.add(csz) as *mut u32;
                let dw0 = sc.add(0).read_volatile();
                let cur_entries = (dw0 >> 27) & 0x1f;
                let new_entries = cur_entries.max(dci as u32);
                sc.add(0).write_volatile((dw0 & !(0x1f << 27)) | (new_entries << 27));
                // Populate Endpoint Context at offset (1 + dci) * csz
                let ep = st.in_ctx_va.add((1 + dci as usize) * csz) as *mut u32;
                ep.add(0).write_volatile(xhci_interval << 16);
                ep.add(1).write_volatile(
                    (cerr << 1)
                        | ((ep_type as u32) << 3)
                        | (max_burst << 8)
                        | (pkt_size << 16),
                );
                ep.add(2).write_volatile((ring_pa as u32) | 1);
                ep.add(3).write_volatile((ring_pa >> 32) as u32);
                ep.add(4).write_volatile(avg_trb | (max_esit << 16));
            }
            old_ring_pa = st.rings[dci as usize].replace(ring).map(|r| r.pa);
            g.cmd_res.done = false;
            g.cmd_ring.push(in_pa, 0, (TRB_CONFIG_EP << 10) | ((slot as u32) << 24));
            g.ring_db(0, 0);
        }
        let ok = matches!(self.wait_cmd(500), Some((CC_SUCCESS, _)));
        if let Some(pa) = old_ring_pa {
            frame::put((pa >> 12) as usize);
        }
        ok
    }

    /// Stop an active endpoint (`TRB_STOP_EP`) so its DMA halts cleanly before teardown/reconfigure.
    pub fn stop_endpoint(&self, slot: u8, dci: u8) -> bool {
        if dci < 2 || dci >= 32 { return false }
        let _cl = self.cmd_lock.lock();
        {
            let mut g = self.inner.lock();
            g.cmd_res.done = false;
            g.cmd_ring.push(0, 0, (TRB_STOP_EP << 10) | ((dci as u32) << 16) | ((slot as u32) << 24));
            g.ring_db(0, 0);
        }
        matches!(self.wait_cmd(250), Some((CC_SUCCESS | 19, _))) // 19 = Context State Error (already stopped)
    }

    /// Register an interrupt-driven completion callback for an async endpoint (USB Audio / UVC Isoch).
    pub fn register_async_cb(&self, slot: u8, dci: u8, cb: XferCallback) {
        let mut g = self.inner.lock();
        if let Some(e) = g.async_eps.iter_mut().find(|x| x.slot == slot && x.dci == dci) {
            e.cb = cb;
        } else {
            g.async_eps.push(AsyncEndpoint { slot, dci, cb });
        }
    }

    /// Unregister an async endpoint callback.
    pub fn unregister_async_cb(&self, slot: u8, dci: u8) {
        let mut g = self.inner.lock();
        g.async_eps.retain(|e| !(e.slot == slot && e.dci == dci));
    }

    /// Submit a single Isochronous TRB (`SIA = 1`) for a DMA buffer at `phys_addr`.
    /// Returns the TRB's physical address (`trb_pa`) so completions can be matched 1:1.
    pub fn submit_isoch(
        &self,
        slot: u8,
        dci: u8,
        phys_addr: u64,
        len: u32,
        pkt_size: u16,
        ioc: bool,
        isp: bool,
        ring_db: bool,
    ) -> Option<u64> {
        let mut g = self.inner.lock();
        let Some(Some(st)) = g.slots.get_mut(slot as usize) else { return None };
        let Some(ring) = st.rings[dci as usize].as_mut() else { return None };
        let tlbpc: u32 = if pkt_size > 0 && len > 0 {
            (len.div_ceil(pkt_size as u32).saturating_sub(1)).min(15)
        } else {
            0
        };
        let flags = (TRB_ISOCH << 10)
            | (1u32 << 31) // SIA=1 (Start Isoch ASAP)
            | (tlbpc << 16)
            | if ioc { 1 << 5 } else { 0 }
            | if isp { 1 << 2 } else { 0 };
        let trb_pa = ring.push(phys_addr, len & 0x1ffff, flags);
        if ring_db {
            g.ring_db(slot, dci as u32);
        }
        Some(trb_pa)
    }

    /// Ring the xHCI doorbell for `(slot, dci)` after enqueuing a batch of TRBs.
    pub fn ring_doorbell(&self, slot: u8, dci: u8) {
        let g = self.inner.lock();
        g.ring_db(slot, dci as u32);
    }

    /// Arm a continuous auto-rearming Interrupt IN endpoint (used by USB HID kbd/mouse).
    pub fn start_intr_in(&self, slot: u8, dci: u8, max_pkt: u16, cb: IntrCallback) -> bool {
        let Some(pfn) = frame::alloc_zeroed() else { return false };
        let dma_pa = (pfn as u64) << 12;
        let dma_va = p2v(dma_pa) as *mut u8;
        let mut g = self.inner.lock();
        g.intr_eps.push(IntrEndpoint { slot, dci, max_pkt, dma_pa, dma_va, cb });
        g.arm_intr_trb(slot, dci, dma_pa, max_pkt);
        true
    }

    /// Reset a stalled endpoint and advance its dequeue pointer so recovery works cleanly.
    pub fn reset_endpoint(&self, slot: u8, dci: u8) -> bool {
        let _cl = self.cmd_lock.lock();
        {
            let mut g = self.inner.lock();
            g.cmd_res.done = false;
            g.cmd_ring.push(0, 0, (TRB_RESET_EP << 10) | ((dci as u32) << 16) | ((slot as u32) << 24));
            g.ring_db(0, 0);
        }
        if !matches!(self.wait_cmd(500), Some((CC_SUCCESS, _))) { return false }
        {
            let mut g = self.inner.lock();
            let Some(Some(st)) = g.slots.get(slot as usize) else { return false };
            let Some(ring) = st.rings[dci as usize].as_ref() else { return false };
            let deq = (ring.pa + (ring.enq as u64) * 16) | (ring.cycle as u64);
            g.cmd_res.done = false;
            g.cmd_ring.push(deq, 0, (TRB_SET_TR_DEQ << 10) | ((dci as u32) << 16) | ((slot as u32) << 24));
            g.ring_db(0, 0);
        }
        matches!(self.wait_cmd(500), Some((CC_SUCCESS, _)))
    }

    /// Synchronous Bulk IN or OUT transfer using scatter-gather multi-page TRB chains
    /// (up to 64 KiB per doorbell + single MSI-X completion, matching SCSI READ(10)/WRITE(10)).
    pub fn bulk_xfer(&self, slot: u8, dci: u8, is_in: bool, buf: &mut [u8]) -> Result<usize, u8> {
        let _cl = self.cmd_lock.lock();
        let total = buf.len();
        if total == 0 { return Ok(0) }
        const MAX_PAGES: usize = 16; // 64 KiB per chained TD
        let mut pfns = [0usize; MAX_PAGES];
        let npages = total.div_ceil(4096).min(MAX_PAGES);
        for i in 0..npages {
            let Some(p) = frame::alloc_zeroed() else {
                for j in 0..i { frame::put(pfns[j]); }
                return Err(0xff);
            };
            pfns[i] = p;
        }

        let mut done = 0usize;
        let mut err_cc = None;
        while done < total {
            let td_len = (total - done).min(npages * 4096);
            let td_pages = td_len.div_ceil(4096);
            if !is_in {
                let mut copied = 0usize;
                for i in 0..td_pages {
                    let c = (td_len - copied).min(4096);
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            buf.as_ptr().add(done + copied),
                            p2v((pfns[i] as u64) << 12) as *mut u8,
                            c,
                        );
                    }
                    copied += c;
                }
            }
            {
                let mut g = self.inner.lock();
                let Some(Some(st)) = g.slots.get_mut(slot as usize) else { err_cc = Some(0xff); break };
                let Some(ring) = st.rings[dci as usize].as_mut() else { err_cc = Some(0xff); break };
                let mut queued = 0usize;
                for i in 0..td_pages {
                    let c = (td_len - queued).min(4096);
                    let last = i + 1 == td_pages;
                    let td_rem = ((td_pages - 1 - i) as u32).min(31) << 17;
                    let flags = (TRB_NORMAL << 10)
                        | if last { (1 << 5) | (1 << 2) } else { (1 << 4) | (1 << 2) }; // CH on non-last, IOC on last, ISP on all
                    ring.push((pfns[i] as u64) << 12, (c as u32) | td_rem, flags);
                    queued += c;
                }
                g.sync_res.done = false;
                g.sync_wait = Some((slot, dci));
                g.ring_db(slot, dci as u32);
            }
            match self.wait_sync_xfer(2000) {
                Some((cc, residual)) if cc == CC_SUCCESS || cc == CC_SHORT_PKT => {
                    let got = td_len.saturating_sub(residual as usize);
                    if is_in && got > 0 {
                        let mut copied = 0usize;
                        for i in 0..td_pages {
                            let c = (got - copied).min(4096);
                            if c == 0 { break }
                            unsafe {
                                core::ptr::copy_nonoverlapping(
                                    p2v((pfns[i] as u64) << 12) as *const u8,
                                    buf.as_mut_ptr().add(done + copied),
                                    c,
                                );
                            }
                            copied += c;
                        }
                    }
                    done += got;
                    if cc == CC_SHORT_PKT || got < td_len { break }
                }
                Some((cc, _)) => { err_cc = Some(cc); break }
                None => { err_cc = Some(0xfe); break }
            }
        }
        for i in 0..npages { frame::put(pfns[i]); }
        if let Some(cc) = err_cc { Err(cc) } else { Ok(done) }
    }
}

pub fn init() -> Option<Arc<Xhci>> {
    // PCI class 0x0c0330 = USB xHCI Host Controller
    let pci = crate::pci::devices().iter().find(|d| d.class == 0x0c0330)?.clone();
    if !pci.bars[0].mmio || pci.bars[0].addr == 0 { return None }
    pci.enable();
    let map_len = pci.bars[0].size.clamp(0x1000, 0x20000);
    let cap = pci.map_bar(0, 0, map_len);
    let cap_len = (r32(cap) & 0xff) as u64;
    let hci_ver = (r32(cap) >> 16) as u16;
    let hcs1 = r32(cap + 0x04);
    let hcs2 = r32(cap + 0x08);
    let hcc1 = r32(cap + 0x10);
    let dboff = (r32(cap + 0x14) & !0x3) as u64;
    let rtsoff = (r32(cap + 0x18) & !0x1f) as u64;

    let max_slots = ((hcs1 & 0xff) as u8).min(64);
    let max_ports = ((hcs1 >> 24) & 0xff) as u8;
    let max_scratch = (((hcs2 >> 21) & 0x1f) << 5) | ((hcs2 >> 27) & 0x1f);
    let ctx_size = if hcc1 & (1 << 2) != 0 { 64 } else { 32 };
    let op = cap + cap_len;
    let rt = cap + rtsoff;
    let db = cap + dboff;

    // BIOS-to-OS handoff via xECP USBLEGSUP (ID=1), required on bare-metal Z690
    let mut xecp = ((hcc1 >> 16) as u64) * 4;
    let mut guard = 0;
    while xecp != 0 && xecp < map_len && guard < 32 {
        let v = r32(cap + xecp);
        if (v & 0xff) == 1 {
            if v & (1 << 16) != 0 {
                w32(cap + xecp, v | (1 << 24));
                let dl = time::now() + 50_000_000;
                while (r32(cap + xecp) & (1 << 16)) != 0 && time::now() < dl { delay_us(500); }
            }
            break;
        }
        let next = ((v >> 8) & 0xff) as u64 * 4;
        if next == 0 { break }
        xecp += next;
        guard += 1;
    }

    // Stop and reset controller (HCRST)
    let cmd = r32(op);
    if cmd & 1 != 0 {
        w32(op, cmd & !1);
        let dl = time::now() + 100_000_000;
        while r32(op + 0x04) & 1 == 0 && time::now() < dl { delay_us(100); }
    }
    w32(op, r32(op) | (1 << 1)); // HCRST
    let dl = time::now() + 250_000_000;
    while (r32(op) & (1 << 1) != 0 || r32(op + 0x04) & (1 << 11) != 0) && time::now() < dl {
        delay_us(100);
    }
    if r32(op) & (1 << 1) != 0 || r32(op + 0x04) & (1 << 11) != 0 {
        crate::println!("xhci: reset timeout on {}", pci.name());
        return None;
    }

    // Configure MaxSlotsEn, DCBAA (+ scratchpads), Command Ring, Event Ring
    w32(op + 0x38, max_slots as u32);
    let dcbaa_pfn = frame::alloc_zeroed()?;
    let dcbaa_pa = (dcbaa_pfn as u64) << 12;
    let dcbaa_va = p2v(dcbaa_pa) as *mut u64;
    if max_scratch > 0 {
        let sp_arr_pfn = frame::alloc_zeroed()?;
        let sp_arr_pa = (sp_arr_pfn as u64) << 12;
        let sp_arr_va = p2v(sp_arr_pa) as *mut u64;
        for i in 0..(max_scratch as usize).min(512) {
            let p = frame::alloc_zeroed()?;
            unsafe { sp_arr_va.add(i).write_volatile((p as u64) << 12); }
        }
        unsafe { dcbaa_va.write_volatile(sp_arr_pa); }
    }
    w64(op + 0x30, dcbaa_pa);

    let cmd_ring = Ring::new()?;
    w64(op + 0x18, cmd_ring.pa | 1); // CRCR with RCS=1

    let ev_pfn = frame::alloc_zeroed()?;
    let ev_pa = (ev_pfn as u64) << 12;
    let ev_va = p2v(ev_pa) as *const Trb;
    let erst_pfn = frame::alloc_zeroed()?;
    let erst_pa = (erst_pfn as u64) << 12;
    let erst_va = p2v(erst_pa) as *mut ErstEntry;
    unsafe { erst_va.write_volatile(ErstEntry { base: ev_pa, size: 256, rsvd: 0 }); }

    // Program Interrupter 0 (rt + 0x20)
    w32(rt + 0x20 + 0x08, 1);              // ERSTSZ = 1
    w64(rt + 0x20 + 0x18, ev_pa | (1 << 3)); // ERDP
    w64(rt + 0x20 + 0x10, erst_pa);        // ERSTBA
    w32(rt + 0x20 + 0x04, 0x0000_0040);    // IMOD (~16 us)
    w32(rt + 0x20, 0x3);                   // IMAN: clear IP | set IE

    // Claim MSI-X (preferred on qemu-xhci) or MSI (Intel Z690)
    let mut irq_kind = "poll";
    let mut irq_vec = 0u8;
    if let Some(vec) = crate::irq::alloc_msi(xhci_irq) {
        if pci.enable_msix(&[vec]) {
            irq_kind = "msi-x";
            irq_vec = vec;
        } else if pci.enable_msi(vec) {
            irq_kind = "msi";
            irq_vec = vec;
        } else {
            crate::irq::free_msi(vec);
        }
    }

    // Register global XHCI handle BEFORE starting RUN|INTE so the very first MSI
    // interrupt is always serviced and clears IMAN.IP / USBSTS.EINT!
    let ctrl = Arc::new(Xhci {
        pci: pci.clone(),
        max_ports,
        started_ns: AtomicU64::new(0),
        inner: SpinLock::new(XhciInner {
            cap, op, rt, db, max_slots, max_ports, ctx_size,
            cmd_ring, ev_pa, ev_va, ev_deq: 0, ev_cycle: 1,
            dcbaa_va,
            slots: Vec::new(),
            cmd_res: CmdResult { done: false, cc: 0, slot: 0 },
            sync_wait: None,
            sync_res: XferResult { done: false, cc: 0, residual: 0 },
            intr_eps: Vec::new(),
            async_eps: Vec::new(),
        }),
        cmd_lock: UsbMutex::new(),
        pending_ports: SpinLock::new(Vec::new()),
        wq: WaitQueue::new(),
        irq_count: AtomicU64::new(0),
        use_irqs: AtomicBool::new(false),
    });
    XHCI.set(ctrl.clone());

    // Start controller: RUN (bit 0) | INTE (bit 2)
    w32(op, (1 << 0) | (1 << 2));
    let dl = time::now() + 100_000_000;
    while r32(op + 0x04) & 1 != 0 && time::now() < dl { delay_us(100); }
    ctrl.started_ns.store(time::now(), Ordering::Release);

    crate::println!(
        "xhci: {} {:04x}:{:04x} v{}.{:02x} ({} ports, {} slots, csz={}, {} vec {})",
        pci.name(), pci.vendor, pci.device, hci_ver >> 8, hci_ver & 0xff,
        max_ports, max_slots, ctx_size, irq_kind, irq_vec
    );
    Some(ctrl)
}
