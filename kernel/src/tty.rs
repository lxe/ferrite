//! Serial console TTY with a Linux-compatible line discipline (termios,
//! canonical mode, echo, ISIG, job-control foreground process group).
#![deny(unsafe_code)]
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::any::Any;
use core::sync::atomic::{AtomicI32, Ordering};
use crate::errno::*;
use crate::fs::*;
use crate::mm::uaccess;
use crate::sync::SpinLock;
use crate::task::{self, signal, wait::{wait_until, WaitQueue}};

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Termios { pub iflag: u32, pub oflag: u32, pub cflag: u32, pub lflag: u32, pub line: u8, pub cc: [u8; 19] }

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Termios2 { pub t: Termios, pub ispeed: u32, pub ospeed: u32 }

const ICRNL: u32 = 0o400; const INLCR: u32 = 0o100; const IGNCR: u32 = 0o200;
const OPOST: u32 = 1; const ONLCR: u32 = 4;
const ISIG: u32 = 1; const ICANON: u32 = 2; const ECHO: u32 = 0o10; const ECHOE: u32 = 0o20;
const ECHOK: u32 = 0o40; const ECHONL: u32 = 0o100; const NOFLSH: u32 = 0o200; const TOSTOP: u32 = 0o400;
const ECHOCTL: u32 = 0o1000; const ECHOKE: u32 = 0o4000; const IEXTEN: u32 = 0o100000;
const VINTR: usize = 0; const VQUIT: usize = 1; const VERASE: usize = 2; const VKILL: usize = 3; const VEOF: usize = 4;
const VMIN: usize = 6; const VSUSP: usize = 10; const VEOL: usize = 11; const VWERASE: usize = 14; const VEOL2: usize = 16;

impl Termios {
    const fn default() -> Self {
        Termios {
            iflag: 0o2400 | ICRNL, // ICRNL | IXON | IUTF8? keep ICRNL|IXON
            oflag: OPOST | ONLCR,
            cflag: 0o277 | 0o4000 | 0o200, // B38400|CS8|CREAD|HUPCL
            lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | ECHOKE | IEXTEN,
            line: 0,
            cc: [3, 0x1c, 0x7f, 0x15, 4, 0, 1, 0, 0x11, 0x13, 0x1a, 0, 0x12, 0x0f, 0x17, 0x16, 0, 0, 0],
        }
    }
}

struct Ldisc { t: Termios, line: alloc::vec::Vec<u8>, ready: VecDeque<u8>, eof_pending: usize, winsize: [u16; 4] }

pub struct Tty {
    ld: SpinLock<Ldisc>,
    wq: WaitQueue,
    pub fg_pgrp: AtomicI32,
    pub sid: AtomicI32,
    ino: u64,
}

static CONSOLE: crate::sync::Once<Arc<Tty>> = crate::sync::Once::new();

pub fn init() {
    CONSOLE.set(Arc::new(Tty {
        ld: SpinLock::new(Ldisc { t: Termios::default(), line: alloc::vec::Vec::new(), ready: VecDeque::new(), eof_pending: 0, winsize: [24, 80, 0, 0] }),
        wq: WaitQueue::new(), fg_pgrp: AtomicI32::new(0), sid: AtomicI32::new(0), ino: alloc_ino(),
    }));
    crate::console::enable_rx_irq();
    crate::irq::route(4);
}
pub fn console() -> Arc<dyn Inode> { CONSOLE.get().clone() }
pub fn console_wq() -> &'static WaitQueue { &CONSOLE.get().wq }
pub fn set_console_winsize(rows: u16, cols: u16) {
    if let Some(tty) = CONSOLE.try_get() {
        let mut ld = tty.ld.lock();
        ld.winsize[0] = rows;
        ld.winsize[1] = cols;
    }
}
/// A process's controlling terminal: the console or one pty. Holding it does
/// not count as an open of the pty slave (that would keep the master from
/// seeing the shell hang up); opening /dev/tty makes a real one.
#[derive(Clone)]
pub struct Ctty(CttyKind);
#[derive(Clone)]
enum CttyKind { Console, Pty(Arc<Pty>) }

pub fn open_ctty() -> KResult<Arc<dyn Inode>> {
    let ctty = task::current().proc.inner.lock().ctty.clone();
    match ctty.map(|c| c.0) {
        Some(CttyKind::Console) => Ok(console()),
        Some(CttyKind::Pty(p)) => {
            p.slave_opens.fetch_add(1, Ordering::AcqRel);
            Ok(Arc::new(PtySlave(p)))
        }
        None => Err(ENXIO),
    }
}

fn out_bytes(t: &Termios, buf: &[u8]) {
    if t.oflag & OPOST != 0 && t.oflag & ONLCR != 0 {
        let mut start = 0;
        for (i, &b) in buf.iter().enumerate() {
            if b == b'\n' {
                crate::console::write_raw(&buf[start..i]);
                crate::console::write_raw(b"\r\n");
                start = i + 1;
            }
        }
        crate::console::write_raw(&buf[start..]);
    } else {
        crate::console::write_raw(buf);
    }
}

fn echo(t: &Termios, c: u8) {
    if t.lflag & ECHO == 0 { if c == b'\n' && t.lflag & ECHONL != 0 { out_bytes(t, b"\n") } return }
    if t.lflag & ECHOCTL != 0 && c < 32 && c != b'\n' && c != b'\t' {
        out_bytes(t, &[b'^', c + 64]);
    } else {
        out_bytes(t, &[c]);
    }
}

/// Feed input bytes (from COM1 serial IRQ or USB HID keyboard) through the console line discipline.
pub fn console_feed_bytes(bytes: &[u8]) {
    let Some(tty) = CONSOLE.try_get() else { return };
    let mut sigs = 0u32;
    for &raw in bytes {
        let mut c = raw;
        let mut ld = tty.ld.lock();
        let t = ld.t;
        if c == b'\r' { if t.iflag & IGNCR != 0 { continue } if t.iflag & ICRNL != 0 { c = b'\n'; } }
        else if c == b'\n' && t.iflag & INLCR != 0 { c = b'\r'; }
        if t.lflag & ISIG != 0 {
            let sig = if c == t.cc[VINTR] { signal::SIGINT } else if c == t.cc[VQUIT] { signal::SIGQUIT } else if c == t.cc[VSUSP] { signal::SIGTSTP } else { 0 };
            if sig != 0 {
                if t.lflag & NOFLSH == 0 { ld.line.clear(); ld.ready.clear(); }
                echo(&t, c);
                sigs = sig;
                continue;
            }
        }
        if t.lflag & ICANON != 0 {
            if c == t.cc[VERASE] || c == 8 {
                if ld.line.pop().is_some() && t.lflag & ECHO != 0 && t.lflag & ECHOE != 0 { out_bytes(&t, b"\x08 \x08"); }
                continue;
            }
            if c == t.cc[VKILL] {
                let n = ld.line.len();
                ld.line.clear();
                if t.lflag & ECHO != 0 { for _ in 0..n { out_bytes(&t, b"\x08 \x08"); } }
                continue;
            }
            if c == t.cc[VWERASE] && t.lflag & IEXTEN != 0 {
                while ld.line.last() == Some(&b' ') { ld.line.pop(); if t.lflag & ECHO != 0 { out_bytes(&t, b"\x08 \x08"); } }
                while matches!(ld.line.last(), Some(c) if *c != b' ') { ld.line.pop(); if t.lflag & ECHO != 0 { out_bytes(&t, b"\x08 \x08"); } }
                continue;
            }
            if c == t.cc[VEOF] {
                let l = core::mem::take(&mut ld.line);
                if l.is_empty() { ld.eof_pending += 1; }
                ld.ready.extend(l);
                tty.wq.wake_all();
                continue;
            }
            echo(&t, c);
            ld.line.push(c);
            if c == b'\n' || (c == t.cc[VEOL] && c != 0) || (c == t.cc[VEOL2] && c != 0) {
                let l = core::mem::take(&mut ld.line);
                ld.ready.extend(l);
                tty.wq.wake_all();
            }
        } else {
            echo(&t, c);
            ld.ready.push_back(c);
            tty.wq.wake_all();
        }
    }
    if sigs != 0 {
        let pg = tty.fg_pgrp.load(Ordering::Relaxed);
        if pg > 0 { let _ = signal::kill(-pg, sigs); }
    }
}

pub fn serial_irq() {
    let mut buf = [0u8; 64];
    let mut n = 0;
    while crate::console::rx_ready() && n < buf.len() {
        buf[n] = crate::console::rx_byte();
        n += 1;
    }
    if n > 0 { console_feed_bytes(&buf[..n]); }
}

const TCGETS: u32 = 0x5401; const TCSETS: u32 = 0x5402; const TCSETSW: u32 = 0x5403; const TCSETSF: u32 = 0x5404;
const TCGETS2: u32 = 0x802C542A; const TCSETS2: u32 = 0x402C542B; const TCSETSW2: u32 = 0x402C542C; const TCSETSF2: u32 = 0x402C542D;
const TIOCSCTTY: u32 = 0x540E; const TIOCGPGRP: u32 = 0x540F; const TIOCSPGRP: u32 = 0x5410;
const TIOCGWINSZ: u32 = 0x5413; const TIOCSWINSZ: u32 = 0x5414; const FIONREAD: u32 = 0x541B;
const TIOCPKT: u32 = 0x5420; const TIOCNOTTY: u32 = 0x5422; const TIOCGSID: u32 = 0x5429; const TCFLSH: u32 = 0x540B; const TCXONC: u32 = 0x540A;
const TCSBRK: u32 = 0x5409; const TIOCGPTN: u32 = 0x80045430; const TIOCOUTQ: u32 = 0x5411;
const TIOCSPTLCK: u32 = 0x40045431; const TIOCGPTPEER: u32 = 0x5441;
const SIGWINCH: u32 = 28;

impl Inode for Tty {
    fn stat(&self) -> Stat { Stat { dev: 5, ino: self.ino, mode: S_IFCHR | 0o620, nlink: 1, rdev: (4 << 8) | 64, blksize: 1024, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, file: Option<&File>) -> KResult<usize> {
        let nonblock = file.map(|f| f.nonblock()).unwrap_or(false);
        let want = buf.len();
        if want == 0 { return Ok(0) }
        let r: KResult<alloc::vec::Vec<u8>> = wait_until(&[&self.wq], None, || {
            let mut ld = self.ld.lock();
            let canon = ld.t.lflag & ICANON != 0;
            if !ld.ready.is_empty() {
                let mut out = alloc::vec::Vec::new();
                while out.len() < want {
                    let Some(c) = ld.ready.pop_front() else { break };
                    out.push(c);
                    if canon && c == b'\n' { break }
                }
                return Some(Ok(out));
            }
            if canon && ld.eof_pending > 0 { ld.eof_pending -= 1; return Some(Ok(alloc::vec::Vec::new())) }
            if !canon && ld.t.cc[VMIN] == 0 { return Some(Ok(alloc::vec::Vec::new())) }
            if nonblock { return Some(Err(EAGAIN)) }
            None
        })?;
        let out = r?;
        buf.put(0, &out)?;
        Ok(out.len())
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        let t = self.ld.lock().t;
        let mut tmp = [0u8; 512];
        let mut done = 0;
        while done < src.len() {
            let n = (src.len() - done).min(512);
            src.get(done, &mut tmp[..n])?;
            out_bytes(&t, &tmp[..n]);
            done += n;
        }
        Ok(done)
    }
    fn poll(&self, _f: &File) -> u32 {
        let ld = self.ld.lock();
        let mut m = POLLOUT | POLLWRNORM;
        if !ld.ready.is_empty() || ld.eof_pending > 0 { m |= POLLIN | POLLRDNORM; }
        m
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn ioctl(&self, _file: &File, cmd: u32, arg: u64) -> KResult<i64> {
        match cmd {
            // KDSETMODE / KDGETMODE: KD_TEXT 0, KD_GRAPHICS 1 (a client drawing on /dev/fb0)
            0x4B3A => match arg { 0 | 1 => { crate::fb::fbcon_set_text(arg == 0); Ok(0) } _ => Err(EINVAL) },
            0x4B3B => { uaccess::write(arg, &(crate::fb::fbcon_graphics() as i32))?; Ok(0) }
            TCGETS => { let t = self.ld.lock().t; uaccess::write(arg, &t)?; Ok(0) }
            TCGETS2 => { let t = Termios2 { t: self.ld.lock().t, ispeed: 38400, ospeed: 38400 }; uaccess::write(arg, &t)?; Ok(0) }
            TCSETS | TCSETSW | TCSETSF | TCSETS2 | TCSETSW2 | TCSETSF2 => {
                let t: Termios = if matches!(cmd, TCSETS2 | TCSETSW2 | TCSETSF2) {
                    uaccess::read::<Termios2>(arg)?.t
                } else {
                    uaccess::read(arg)?
                };
                let mut ld = self.ld.lock();
                if cmd == TCSETSF || cmd == TCSETSF2 { ld.ready.clear(); ld.line.clear(); }
                // leaving canonical mode: pending line becomes readable
                if ld.t.lflag & ICANON != 0 && t.lflag & ICANON == 0 { let l = core::mem::take(&mut ld.line); ld.ready.extend(l); }
                ld.t = t;
                Ok(0)
            }
            TIOCGWINSZ => { let w = self.ld.lock().winsize; uaccess::write(arg, &w)?; Ok(0) }
            TIOCSWINSZ => { let w: [u16; 4] = uaccess::read(arg)?; self.ld.lock().winsize = w; Ok(0) }
            TIOCGPGRP => { uaccess::write(arg, &self.fg_pgrp.load(Ordering::Relaxed))?; Ok(0) }
            TIOCSPGRP => {
                let pg: i32 = uaccess::read(arg)?;
                if pg <= 0 { return Err(EINVAL) }
                let cur = task::current();
                let cur_pg = cur.proc.pgid();
                let cur_sid = cur.proc.sid();
                let fg = self.fg_pgrp.load(Ordering::Relaxed);
                if cur.proc.inner.lock().ctty.is_some() && self.sid.load(Ordering::Relaxed) == cur_sid && fg > 0 && cur_pg != fg {
                    let ignored = cur.proc.sigactions.lock()[(signal::SIGTTOU - 1) as usize].handler == signal::SIG_IGN;
                    let blocked = cur.sig.lock().mask & signal::bit(signal::SIGTTOU) != 0;
                    if !ignored && !blocked {
                        let _ = signal::kill(-cur_pg, signal::SIGTTOU);
                        return Err(ERESTARTSYS);
                    }
                }
                let exists = task::process::all_procs().iter().any(|p| p.pgid() == pg && p.sid() == cur_sid);
                if !exists { return Err(ESRCH) }
                self.fg_pgrp.store(pg, Ordering::Relaxed);
                Ok(0)
            }
            TIOCGSID => { uaccess::write(arg, &self.sid.load(Ordering::Relaxed))?; Ok(0) }
            TIOCSCTTY => {
                let cur = task::current();
                let (sid, pgid) = { let p = cur.proc.inner.lock(); (p.sid, p.pgid) };
                self.sid.store(sid, Ordering::Relaxed);
                self.fg_pgrp.store(pgid, Ordering::Relaxed);
                cur.proc.inner.lock().ctty = Some(Ctty(CttyKind::Console));
                Ok(0)
            }
            TIOCNOTTY => { task::current().proc.inner.lock().ctty = None; Ok(0) }
            FIONREAD => { let n = self.ld.lock().ready.len() as i32; uaccess::write(arg, &n)?; Ok(0) }
            TIOCOUTQ => { uaccess::write(arg, &0i32)?; Ok(0) }
            TCFLSH => { let mut ld = self.ld.lock(); if arg == 0 || arg == 2 { ld.ready.clear(); ld.line.clear(); } Ok(0) }
            TCXONC | TCSBRK | TIOCPKT => Ok(0),
            TIOCGPTN => Err(ENOTTY),
            _ => Err(ENOTTY),
        }
    }
    fn as_any(&self) -> &dyn Any { self }
}

#[allow(dead_code)]
const _UNUSED: (u32, u32) = (TOSTOP, ECHOK);

// ---- UNIX98 pseudo-terminals (/dev/ptmx + /dev/pts/N) ----
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};

/// Linux UNIX98 PTY slave majors 136..=143 (8 * 256 = 2048 simultaneous PTYs).
const MAX_PTYS: u32 = 2048;

#[inline]
fn pts_rdev(num: u32) -> u64 {
    let maj = 136u64 + ((num >> 8) as u64);
    let min = (num & 0xff) as u64;
    (maj << 8) | min
}

struct PtyInner {
    ld: Ldisc,
    to_master: VecDeque<u8>,
    locked: bool,
}

struct Pty {
    num: u32,
    inner: SpinLock<PtyInner>,
    master_wq: WaitQueue,
    slave_wq: WaitQueue,
    fg_pgrp: AtomicI32,
    sid: AtomicI32,
    master_closed: AtomicBool,
    slave_opens: AtomicU32,
    slave_seen: AtomicBool,
    master_ino: u64,
    slave_dev: AtomicU64,
    slave_ino: AtomicU64,
}

static PTS_DIR: crate::sync::Once<Arc<dyn Inode>> = crate::sync::Once::new();
static PTYS: SpinLock<BTreeMap<u32, Arc<Pty>>> = SpinLock::new(BTreeMap::new());

pub fn set_pts_dir(d: Arc<dyn Inode>) { PTS_DIR.set(d); }

fn pty_out(t: &Termios, q: &mut VecDeque<u8>, buf: &[u8]) {
    if t.oflag & OPOST != 0 && t.oflag & ONLCR != 0 {
        for &b in buf {
            if b == b'\n' { q.push_back(b'\r'); }
            q.push_back(b);
        }
    } else {
        q.extend(buf.iter().copied());
    }
}

fn pty_echo(t: &Termios, q: &mut VecDeque<u8>, c: u8) {
    if t.lflag & ECHO == 0 {
        if c == b'\n' && t.lflag & ECHONL != 0 { pty_out(t, q, b"\n"); }
        return;
    }
    if t.lflag & ECHOCTL != 0 && c < 32 && c != b'\n' && c != b'\t' {
        pty_out(t, q, &[b'^', c + 64]);
    } else {
        pty_out(t, q, &[c]);
    }
}

fn pty_ioctl_common(pty: &Arc<Pty>, is_master: bool, cmd: u32, arg: u64) -> KResult<i64> {
    match cmd {
        TCGETS => { let t = pty.inner.lock().ld.t; uaccess::write(arg, &t)?; Ok(0) }
        TCGETS2 => { let t = Termios2 { t: pty.inner.lock().ld.t, ispeed: 38400, ospeed: 38400 }; uaccess::write(arg, &t)?; Ok(0) }
        TCSETS | TCSETSW | TCSETSF | TCSETS2 | TCSETSW2 | TCSETSF2 => {
            let t: Termios = if matches!(cmd, TCSETS2 | TCSETSW2 | TCSETSF2) {
                uaccess::read::<Termios2>(arg)?.t
            } else {
                uaccess::read(arg)?
            };
            let mut st = pty.inner.lock();
            if cmd == TCSETSF || cmd == TCSETSF2 { st.ld.ready.clear(); st.ld.line.clear(); }
            if st.ld.t.lflag & ICANON != 0 && t.lflag & ICANON == 0 {
                let l = core::mem::take(&mut st.ld.line);
                st.ld.ready.extend(l);
                pty.slave_wq.wake_all();
            }
            st.ld.t = t;
            Ok(0)
        }
        TIOCGWINSZ => { let w = pty.inner.lock().ld.winsize; uaccess::write(arg, &w)?; Ok(0) }
        TIOCSWINSZ => {
            let w: [u16; 4] = uaccess::read(arg)?;
            let changed = {
                let mut st = pty.inner.lock();
                let ch = st.ld.winsize != w;
                st.ld.winsize = w;
                ch
            };
            if changed {
                let fg = pty.fg_pgrp.load(Ordering::Relaxed);
                if fg > 0 { let _ = signal::kill(-fg, SIGWINCH); }
            }
            Ok(0)
        }
        TIOCGPGRP => { uaccess::write(arg, &pty.fg_pgrp.load(Ordering::Relaxed))?; Ok(0) }
        TIOCSPGRP => {
            let pg: i32 = uaccess::read(arg)?;
            if pg <= 0 { return Err(EINVAL) }
            pty.fg_pgrp.store(pg, Ordering::Relaxed);
            Ok(0)
        }
        TIOCGSID => { uaccess::write(arg, &pty.sid.load(Ordering::Relaxed))?; Ok(0) }
        TIOCSCTTY => {
            let cur = task::current();
            let (sid, pgid) = { let p = cur.proc.inner.lock(); (p.sid, p.pgid) };
            pty.sid.store(sid, Ordering::Relaxed);
            pty.fg_pgrp.store(pgid, Ordering::Relaxed);
            cur.proc.inner.lock().ctty = Some(Ctty(CttyKind::Pty(pty.clone())));
            Ok(0)
        }
        TIOCNOTTY => { task::current().proc.inner.lock().ctty = None; Ok(0) }
        FIONREAD => {
            let n = {
                let st = pty.inner.lock();
                (if is_master { st.to_master.len() } else { st.ld.ready.len() }) as i32
            };
            uaccess::write(arg, &n)?;
            Ok(0)
        }
        TIOCOUTQ => { uaccess::write(arg, &0i32)?; Ok(0) }
        TCFLSH => {
            let mut st = pty.inner.lock();
            if arg == 0 || arg == 2 { st.ld.ready.clear(); st.ld.line.clear(); }
            if arg == 1 || arg == 2 { st.to_master.clear(); }
            Ok(0)
        }
        TCXONC | TCSBRK | TIOCPKT => Ok(0),
        TIOCGPTN if is_master => { uaccess::write(arg, &pty.num)?; Ok(0) }
        TIOCSPTLCK if is_master => {
            let v: i32 = uaccess::read(arg)?;
            pty.inner.lock().locked = v != 0;
            Ok(0)
        }
        TIOCGPTPEER if is_master => {
            let slave = open_pts(pty.num)?;
            let fl = (arg as u32) & !0o2000000;
            let f = File::new(slave, fl | O_RDWR, alloc::format!("/dev/pts/{}", pty.num).into_bytes())?;
            let cur = task::current();
            let fd = cur.files().lock().alloc(f, (arg as u32) & O_CLOEXEC != 0)?;
            Ok(fd as i64)
        }
        _ => Err(ENOTTY),
    }
}

struct PtyMaster(Arc<Pty>);
impl Drop for PtyMaster {
    fn drop(&mut self) {
        self.0.master_closed.store(true, Ordering::Release);
        self.0.slave_wq.wake_all();
        let fg = self.0.fg_pgrp.load(Ordering::Relaxed);
        if fg > 0 { let _ = signal::kill(-fg, signal::SIGHUP); }
        let name = alloc::format!("{}", self.0.num);
        let _ = PTS_DIR.get().unlink(name.as_bytes(), false);
        PTYS.lock().remove(&self.0.num);
    }
}
impl Inode for PtyMaster {
    fn stat(&self) -> Stat {
        Stat { dev: 5, ino: self.0.master_ino, mode: S_IFCHR | 0o666, nlink: 1, rdev: (5 << 8) | 2, blksize: 4096, ..Default::default() }
    }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, file: Option<&File>) -> KResult<usize> {
        let nonblock = file.map(|f| f.nonblock()).unwrap_or(false);
        let want = buf.len();
        if want == 0 { return Ok(0) }
        let r: KResult<alloc::vec::Vec<u8>> = wait_until(&[&self.0.master_wq], None, || {
            let mut st = self.0.inner.lock();
            if !st.to_master.is_empty() {
                let n = want.min(st.to_master.len());
                let out: alloc::vec::Vec<u8> = st.to_master.drain(..n).collect();
                return Some(Ok(out));
            }
            if self.0.slave_seen.load(Ordering::Acquire) && self.0.slave_opens.load(Ordering::Acquire) == 0 {
                return Some(Err(EIO));
            }
            if nonblock { return Some(Err(EAGAIN)) }
            None
        })?;
        let out = r?;
        buf.put(0, &out)?;
        Ok(out.len())
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        let mut tmp = [0u8; 512];
        let mut done = 0;
        while done < src.len() {
            let n = (src.len() - done).min(512);
            src.get(done, &mut tmp[..n])?;
            let mut sig = 0u32;
            {
                let mut st = self.0.inner.lock();
                let t = st.ld.t;
                for &raw_c in &tmp[..n] {
                    let mut c = raw_c;
                    if c == b'\r' { if t.iflag & IGNCR != 0 { continue } if t.iflag & ICRNL != 0 { c = b'\n'; } }
                    else if c == b'\n' && t.iflag & INLCR != 0 { c = b'\r'; }
                    if t.lflag & ISIG != 0 {
                        let s = if c == t.cc[VINTR] { signal::SIGINT } else if c == t.cc[VQUIT] { signal::SIGQUIT } else if c == t.cc[VSUSP] { signal::SIGTSTP } else { 0 };
                        if s != 0 {
                            if t.lflag & NOFLSH == 0 { st.ld.line.clear(); st.ld.ready.clear(); }
                            pty_echo(&t, &mut st.to_master, c);
                            sig = s;
                            continue;
                        }
                    }
                    if t.lflag & ICANON != 0 {
                        if c == t.cc[VERASE] || c == 8 {
                            if st.ld.line.pop().is_some() && t.lflag & ECHO != 0 && t.lflag & ECHOE != 0 {
                                pty_out(&t, &mut st.to_master, b"\x08 \x08");
                            }
                            continue;
                        }
                        if c == t.cc[VKILL] {
                            let len = st.ld.line.len();
                            st.ld.line.clear();
                            if t.lflag & ECHO != 0 { for _ in 0..len { pty_out(&t, &mut st.to_master, b"\x08 \x08"); } }
                            continue;
                        }
                        if c == t.cc[VEOF] {
                            let l = core::mem::take(&mut st.ld.line);
                            if l.is_empty() { st.ld.eof_pending += 1; } else { st.ld.ready.extend(l); }
                            continue;
                        }
                        st.ld.line.push(c);
                        pty_echo(&t, &mut st.to_master, c);
                        if c == b'\n' || (t.cc[VEOL] != 0 && c == t.cc[VEOL]) || (t.cc[VEOL2] != 0 && c == t.cc[VEOL2]) {
                            let l = core::mem::take(&mut st.ld.line);
                            st.ld.ready.extend(l);
                        }
                    } else {
                        st.ld.ready.push_back(c);
                        pty_echo(&t, &mut st.to_master, c);
                    }
                }
            }
            self.0.slave_wq.wake_all();
            self.0.master_wq.wake_all();
            if sig != 0 {
                let fg = self.0.fg_pgrp.load(Ordering::Relaxed);
                if fg > 0 { let _ = signal::kill(-fg, sig); }
            }
            done += n;
        }
        Ok(done)
    }
    fn poll(&self, _f: &File) -> u32 {
        let st = self.0.inner.lock();
        let mut m = POLLOUT | POLLWRNORM;
        if !st.to_master.is_empty() { m |= POLLIN | POLLRDNORM; }
        if self.0.slave_seen.load(Ordering::Acquire) && self.0.slave_opens.load(Ordering::Acquire) == 0 {
            m |= POLLHUP | POLLIN;
        }
        m
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.0.master_wq) }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> { pty_ioctl_common(&self.0, true, cmd, arg) }
    fn as_any(&self) -> &dyn Any { self }
}

struct PtySlave(Arc<Pty>);
impl Drop for PtySlave {
    fn drop(&mut self) {
        if self.0.slave_opens.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.master_wq.wake_all();
        }
    }
}
impl Inode for PtySlave {
    fn stat(&self) -> Stat {
        Stat {
            dev: self.0.slave_dev.load(Ordering::Acquire),
            ino: self.0.slave_ino.load(Ordering::Acquire),
            mode: S_IFCHR | 0o620,
            nlink: 1,
            rdev: pts_rdev(self.0.num),
            blksize: 4096,
            ..Default::default()
        }
    }
    fn kind(&self) -> u32 { S_IFCHR }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, file: Option<&File>) -> KResult<usize> {
        let nonblock = file.map(|f| f.nonblock()).unwrap_or(false);
        let want = buf.len();
        if want == 0 { return Ok(0) }
        let r: KResult<alloc::vec::Vec<u8>> = wait_until(&[&self.0.slave_wq], None, || {
            let mut st = self.0.inner.lock();
            let canon = st.ld.t.lflag & ICANON != 0;
            if !st.ld.ready.is_empty() {
                let mut out = alloc::vec::Vec::new();
                while out.len() < want {
                    let Some(c) = st.ld.ready.pop_front() else { break };
                    out.push(c);
                    if canon && c == b'\n' { break }
                }
                return Some(Ok(out));
            }
            if canon && st.ld.eof_pending > 0 { st.ld.eof_pending -= 1; return Some(Ok(alloc::vec::Vec::new())) }
            if self.0.master_closed.load(Ordering::Acquire) { return Some(Ok(alloc::vec::Vec::new())) }
            if !canon && st.ld.t.cc[VMIN] == 0 { return Some(Ok(alloc::vec::Vec::new())) }
            if nonblock { return Some(Err(EAGAIN)) }
            None
        })?;
        let out = r?;
        buf.put(0, &out)?;
        Ok(out.len())
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _f: Option<&File>) -> KResult<usize> {
        if self.0.master_closed.load(Ordering::Acquire) { return Err(EIO) }
        let mut tmp = [0u8; 512];
        let mut done = 0;
        while done < src.len() {
            let n = (src.len() - done).min(512);
            src.get(done, &mut tmp[..n])?;
            {
                let mut st = self.0.inner.lock();
                let t = st.ld.t;
                pty_out(&t, &mut st.to_master, &tmp[..n]);
            }
            self.0.master_wq.wake_all();
            done += n;
        }
        Ok(done)
    }
    fn poll(&self, _f: &File) -> u32 {
        let st = self.0.inner.lock();
        let mut m = POLLOUT | POLLWRNORM;
        if !st.ld.ready.is_empty() || st.ld.eof_pending > 0 { m |= POLLIN | POLLRDNORM; }
        if self.0.master_closed.load(Ordering::Acquire) { m |= POLLHUP | POLLIN; }
        m
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.0.slave_wq) }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> { pty_ioctl_common(&self.0, false, cmd, arg) }
    fn as_any(&self) -> &dyn Any { self }
}

pub fn open_ptmx() -> KResult<Arc<dyn Inode>> {
    let pty = {
        let mut map = PTYS.lock();
        let num = (0..MAX_PTYS).find(|n| !map.contains_key(n)).ok_or(ENOSPC)?;
        let pty = Arc::new(Pty {
            num,
            inner: SpinLock::new(PtyInner {
                ld: Ldisc { t: Termios::default(), line: alloc::vec::Vec::new(), ready: VecDeque::new(), eof_pending: 0, winsize: [24, 80, 0, 0] },
                to_master: VecDeque::new(),
                locked: true,
            }),
            master_wq: WaitQueue::new(),
            slave_wq: WaitQueue::new(),
            fg_pgrp: AtomicI32::new(0),
            sid: AtomicI32::new(0),
            master_closed: AtomicBool::new(false),
            slave_opens: AtomicU32::new(0),
            slave_seen: AtomicBool::new(false),
            master_ino: alloc_ino(),
            slave_dev: AtomicU64::new(5),
            slave_ino: AtomicU64::new(alloc_ino()),
        });
        map.insert(num, pty.clone());
        pty
    };
    let name = alloc::format!("{}", pty.num);
    if let Ok(node) = PTS_DIR.get().create(name.as_bytes(), S_IFCHR | 0o620, pts_rdev(pty.num)) {
        let st = node.stat();
        pty.slave_dev.store(st.dev, Ordering::Release);
        pty.slave_ino.store(st.ino, Ordering::Release);
    }
    Ok(Arc::new(PtyMaster(pty)))
}

pub fn open_pts(num: u32) -> KResult<Arc<dyn Inode>> {
    let pty = PTYS.lock().get(&num).cloned().ok_or(ENOENT)?;
    if pty.inner.lock().locked { return Err(EIO) }
    pty.slave_seen.store(true, Ordering::Release);
    pty.slave_opens.fetch_add(1, Ordering::AcqRel);
    Ok(Arc::new(PtySlave(pty)))
}
