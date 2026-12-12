#![no_std]
#![no_main]
#![allow(dead_code)]
#![deny(clippy::unwrap_used, clippy::expect_used)]

extern crate alloc;

#[macro_use]
mod console;
mod arch;
mod drm;
mod drm_sync;
mod blk;
mod bootinfo;
mod errno;
mod fb;
mod fb_font;
mod fs;
mod hwmon;
mod input;
mod irq;
mod kexec;
mod klog;
mod mm;
mod net;
pub use net::{igc, inet, nic, virtio_net};
mod pci;
mod virtio;
mod nv_rs;
mod nvme;
mod pgo;
mod prof;
#[cfg(feature = "nvidia")]
mod nvidia;
// nvdriver's nv-rs-abi + nv-rs-core, compiled into OUT_DIR by build.rs (see nv_rs/mod.rs)
#[cfg(feature = "nvdriver")]
extern crate nv_rs_abi;
#[cfg(feature = "nvdriver")]
extern crate nv_rs_core;
#[cfg(all(feature = "nvidia", feature = "nvdriver"))]
compile_error!("features `nvidia` (NVIDIA's RM blob) and `nvdriver` (nv-rs-core) both own /dev/nvidia*: pick one");
mod power;
mod random;
mod ns;
mod seccomp;
mod sound;
mod sync;
mod syscall;
mod sysfs;
mod task;
mod time;
mod tty;
mod uapi;
mod usb;
mod vdso;

use alloc::sync::Arc;
use arch::cpu;
use fs::Inode;

static CMDLINE: sync::Once<&'static str> = sync::Once::new();
pub fn cmdline() -> &'static str { CMDLINE.try_get().copied().unwrap_or("") }

static ROOT_MOUNTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static DEFERRED_INIT_READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static DEFERRED_INIT_PATH: sync::SpinLock<Option<alloc::vec::Vec<u8>>> = sync::SpinLock::new(None);
static PANIC_DEPTH: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Best-effort write of the kernel log ring (+ optional trailing message) to
/// `/var/log/<basename>` on the mounted root filesystem and flush ext4/NVMe.
pub fn persist_log(path: &[u8], extra: &str) {
    if !ROOT_MOUNTED.load(core::sync::atomic::Ordering::Acquire) { return }
    let mut data = console::kmsg_snapshot();
    if !extra.is_empty() {
        data.extend_from_slice(extra.as_bytes());
    }
    if data.is_empty() { return }
    let root = fs::root();
    let Ok(var) = root.lookup(b"var").or_else(|_| root.create(b"var", fs::S_IFDIR | 0o755, 0)) else { return };
    let Ok(log) = var.lookup(b"log").or_else(|_| var.create(b"log", fs::S_IFDIR | 0o755, 0)) else { return };
    let name = path.rsplit(|&b| b == b'/').next().unwrap_or(b"ferrite-panic.log");
    let file = match log.lookup(name) {
        Ok(f) => { let _ = f.truncate(0); f }
        Err(_) => match log.create(name, fs::S_IFREG | 0o644, 0) {
            Ok(f) => f,
            Err(_) => return,
        }
    };
    let mut off = 0usize;
    while off < data.len() {
        let Ok(n) = file.write_at(off as u64, &fs::IoSrc::K(&data[off..]), None) else { break };
        if n == 0 { break }
        off += n;
    }
    let _ = fs::ext4::sync_all(true);
}

#[cfg(feature = "nvidia")]
pub fn trigger_deferred_init() {
    DEFERRED_INIT_READY.store(true, core::sync::atomic::Ordering::Release);
    unsafe { (*arch::smp::percpu_of(0)).need_resched.store(true, core::sync::atomic::Ordering::SeqCst); }
    if arch::gdt::cpu_id() != 0 {
        irq::send_ipi(arch::smp::apic_id_of(0), irq::RESCHED_VEC);
    }
}

/// Called from CPU 0's `idle_loop`: launches PID 1 once deferred kthread init (NVIDIA RM/NVKMS) completes.
pub fn poll_deferred_init() {
    if !DEFERRED_INIT_READY.swap(false, core::sync::atomic::Ordering::AcqRel) { return }
    let Some(path) = DEFERRED_INIT_PATH.lock().take() else { return };
    cpu::irq_disable();
    start_init(&path);
    cpu::irq_enable();
}

#[unsafe(no_mangle)]
pub extern "C" fn kmain(start_info: u64) -> ! {
    console::init();
    console::port80(0x10);
    let bi = bootinfo::parse_pvh(start_info);
    CMDLINE.set(bi.cmdline);
    klog::init_from_cmdline(bi.cmdline);
    let ram = &bi.ram[..bi.nram];
    let acpi = &bi.acpi[..bi.nacpi];
    for r in ram { println!("ram: {:#x}-{:#x}", r.0, r.1); }
    let max_phys = ram.iter().chain(acpi.iter()).map(|r| r.1).max().unwrap_or(0)
        .max(bi.initrd.0.saturating_add(bi.initrd.1));
    mm::frame::init(ram);
    mm::paging::init(max_phys, ram, acpi, bi.initrd, bi.rsdp);
    mm::frame::init_high(ram);
    console::port80(0x20);
    arch::gdt::init_bsp();
    arch::trap::init();
    arch::smp::init_cpu_local(0);
    task::fpu_init();
    time::init();
    random::init();
    mm::vm::init();
    vdso::init();
    let (ioapic, cpus) = bootinfo::madt(bi.rsdp);
    power::init(bi.rsdp);
    bootinfo::disable_vtd_pmr(bi.rsdp);
    irq::init(ioapic);
    arch::smp::init(&cpus);
    console::port80(0x30);
    pci::init(bi.rsdp, &bi.low[..bi.nlow]);
    let (np, nf) = mm::frame::stats();
    println!("ferrite: {} MiB RAM ({} MiB free), TSC {} MHz, {} CPU(s)",
        np * 4 / 1024, nf * 4 / 1024, time::tsc_khz() / 1000, cpus.len().max(1));
    println!("cmdline: {}", bi.cmdline);

    // root filesystem: tmpfs + initramfs
    let root = fs::tmpfs::TmpDir::new_root();
    fs::set_root(root.clone());
    let devdir = fs::tmpfs::TmpDir::new_root();
    fs::dev::init(&devdir);
    console::port80(0x40);
    fb::init(bi.cmdline);
    syscall::fs::set_devtmpfs(devdir.clone());
    sysfs::init();
    pci::sysfs(&sysfs::root());
    fb::sysfs();
    klog::stage(1, 5, "DISPLAY & HARDWARE PROBE");
    drm::init(bi.cmdline);
    console::port80(0x50);
    nv_rs::probe();
    klog::stage(2, 5, "STORAGE, USB, NETWORK & AUDIO");
    nvme::init();
    usb::init();
    inet::init(bi.cmdline);
    sound::init();
    if bi.cmdline.split(' ').any(|a| a == "strace") { syscall::STRACE.store(true, core::sync::atomic::Ordering::Relaxed); }
    klog::stage(3, 5, "ROOT FILESYSTEM");
    let root_arg = bi.cmdline.split(' ').find_map(|a| a.strip_prefix("root="));
    let root_fstype = bi.cmdline.split(' ').find_map(|a| a.strip_prefix("rootfstype=")).unwrap_or("ext4");
    if root_arg.is_none() && bi.initrd.1 > 0 {
        let data = unsafe { core::slice::from_raw_parts(mm::p2v(bi.initrd.0) as *const u8, bi.initrd.1 as usize) };
        match fs::cpio::unpack(data) {
            Ok(n) => println!("ferrite: initramfs: {} entries", n),
            Err(e) => println!("ferrite: initramfs unpack failed: {:?}", e),
        }
    }
    for d in [&b"dev"[..], b"proc", b"sys", b"tmp", b"run"] { let _ = root.create(d, fs::S_IFDIR | 0o755, 0); }
    let _ = fs::mount(b"/dev", devdir.clone(), "devtmpfs", b"devtmpfs");
    if let Some(root_dev_path) = root_arg {
        let dev = blk::lookup_by_path(root_dev_path.as_bytes())
            .unwrap_or_else(|e| panic!("root={} lookup failed: {:?}", root_dev_path, e));
        let (disk_root, fstype_name) = match root_fstype {
            "ext4" => (fs::ext4::mount(dev), "ext4"),
            "vfat" | "fat32" => (fs::fat32::mount(dev), "vfat"),
            other => panic!("unsupported rootfstype={}", other),
        };
        let disk_root = disk_root
            .unwrap_or_else(|e| panic!("mount root={} ({}) failed: {:?}", root_dev_path, fstype_name, e));
        let _ = fs::umount(b"/dev");
        fs::set_root(disk_root.clone());
        fs::set_root_mount_info(root_dev_path.as_bytes(), fstype_name);
        if disk_root.lookup(b"dev").is_err() {
            let _ = disk_root.create(b"dev", fs::S_IFDIR | 0o755, 0);
        }
        let _ = fs::mount(b"/dev", devdir, "devtmpfs", b"devtmpfs");
        ROOT_MOUNTED.store(true, core::sync::atomic::Ordering::Release);
        println!("ferrite: mounted root {} ({})", root_dev_path, fstype_name);
    }
    tty::init();
    if let Some((rows, cols)) = fb::fbcon_winsize() {
        tty::set_console_winsize(rows, cols);
    }
    console::port80(0x60);

    // tasks: the boot context becomes the idle task (and APs get their own idle tasks)
    ns::init();
    let Ok(kmm) = mm::vm::Mm::new() else { panic!("kernel mm") };
    task::process::KERNEL_MM.set(kmm.clone());
    let idle_proc = task::process::Process::new(0, alloc::sync::Weak::new(), 0, 0);
    let idle_fs = Arc::new(sync::SpinLock::new(task::FsCtx::new_root(fs::root())));
    let idle = task::Task::new(0, idle_proc.clone(), kmm.clone(), Arc::new(sync::LazyBrRwLock::new(fs::FdTable::new())), idle_fs.clone());
    idle.set_state(task::State::Running);
    task::sched::init_idle(idle);
    task::sched::start_aps(idle_proc, idle_fs, kmm);
    time::enable_watchdog();
    hwmon::init();
    task::kthread::init();
    console::start_tx_kthread();
    usb::start_async_probe();

    let init_path: &[u8] = if let Some(p) = bi.cmdline.split(' ').find_map(|a| a.strip_prefix("init=")) {
        p.as_bytes()
    } else if fs::resolve_inode(None, b"/init", true).is_ok() {
        b"/init"
    } else {
        b"/sbin/init"
    };
    #[cfg(feature = "nvidia")]
    let defer_nvidia = bi.cmdline.split(' ').any(|a| a == "nvidia");
    #[cfg(not(feature = "nvidia"))]
    let defer_nvidia = false;
    #[cfg(feature = "nvdriver")]
    nv_rs::init();
    if defer_nvidia {
        #[cfg(feature = "nvidia")]
        {
            // Run NVIDIA RM/NVKMS bring-up in a real kernel thread (IRQs enabled,
            // tid != 0, may_sleep() == true, 64 KiB kstack, MSI-X IRQs active) and
            // start PID 1 on CPU 0 immediately upon completion.
            *DEFERRED_INIT_PATH.lock() = Some(init_path.to_vec());
            task::kthread::spawn("nvidia_init", || {
                nvidia::init();
                klog::stage(5, 5, "USERSPACE");
                trigger_deferred_init();
            });
        }
    } else {
        klog::stage(5, 5, "USERSPACE");
        start_init(init_path);
    }
    task::sched::idle_loop();
}

fn start_init(path: &[u8]) {
    sync::set_early_init(true);
    let t = task::exec::spawn_init(path);
    // run execve on behalf of init, from the boot context
    let saved = arch::gdt::percpu().current;
    arch::gdt::percpu().current = Arc::as_ptr(&t) as u64;
    {
        let con_ino = fs::resolve_inode(None, b"/dev/console", true).unwrap_or_else(|_| tty::console());
        let files = t.files();
        let mut ft = files.lock();
        for _ in 0..3 {
            let con = match fs::File::new(con_ino.clone(), fs::O_RDWR, b"/dev/console".to_vec()) {
                Ok(f) => f,
                Err(e) => panic!("cannot open /dev/console for init: {:?}", e),
            };
            if let Err(e) = ft.alloc(con, false) {
                panic!("cannot allocate init stdio fd: {:?}", e);
            }
        }
    }
    let mut frame = arch::trap::TrapFrame::default();
    let argv = alloc::vec![path.to_vec()];
    let envp = alloc::vec![b"HOME=/".to_vec(), b"TERM=linux".to_vec()];
    if let Err(e) = task::exec::execve(&mut frame, path, argv, envp) {
        panic!("cannot exec init {:?}: {:?}", core::str::from_utf8(path), e);
    }
    t.prime(&frame);
    arch::gdt::percpu().current = saved;
    sync::set_early_init(false);
    task::sched::release_cpu_state(&t);
    mm::vm::switch_to_kernel_mm();
    task::sched::wake(&t);
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    cpu::irq_disable();
    let depth = PANIC_DEPTH.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
    console::port80(0xEE);
    if depth == 0 {
        arch::smp::stop_other_cpus();
    }
    unsafe {
        console::force_unlock();
        fb::force_unlock_panic();
    }
    let cpu = arch::gdt::cpu_id_safe();
    println!("\n================ KERNEL PANIC (CPU {}) ================", cpu);
    println!("{}", info);
    // Print NMI watchdog capture (if triggered by hard lockup) and local stack backtrace
    time::print_watchdog_snapshot();
    let mut bp: u64;
    unsafe { core::arch::asm!("mov {}, rbp", out(reg) bp, options(nomem, nostack)) };
    for i in 0..16 {
        if bp < mm::PHYS_OFFSET || (bp & 7) != 0 { break }
        let ret = unsafe { *((bp + 8) as *const u64) };
        let next = unsafe { *(bp as *const u64) };
        println!("  bt #{}: {:#x}", i, ret);
        if next <= bp || next - bp > 0x10000 { break }
        bp = next;
    }
    println!("=======================================================");
    if depth == 0 { inet::panic_netconsole(); }
    // Persist panic log to ext4 only if ext4 locks are unheld (never deadlock inside panic!)
    if depth == 0 && ROOT_MOUNTED.load(core::sync::atomic::Ordering::Acquire) && fs::ext4::is_panic_safe() {
        let extra = alloc::format!("\n[KERNEL PANIC CPU {}] {}\n", cpu, info);
        persist_log(b"/var/log/ferrite-panic.log", &extra);
    }
    console::mark_ram_ring_panic();
    power::mark_panic();
    // Instant exit under QEMU (`isa-debug-exit` is a no-op on bare metal).
    unsafe { cpu::outl(0xf4, 0x7f) };
    nvme::shutdown(true);
    let cl = cmdline();
    if cl.split(' ').any(|a| a == "ferrite.poweroff") {
        let deadline = time::now().saturating_add(5_000_000_000);
        while time::now() < deadline { cpu::pause(); }
        power::poweroff(0x7f);
    }
    if cl.split(' ').any(|a| a == "ferrite.panic_halt") {
        println!("ferrite: HALTED after panic (ferrite.panic_halt set)");
        loop { cpu::halt() }
    }
    println!("ferrite: rebooting in 5s after panic (log saved to /var/log/ferrite-panic.log)...");
    let deadline = time::now().saturating_add(5_000_000_000);
    while time::now() < deadline { cpu::pause(); }
    power::reboot();
}
