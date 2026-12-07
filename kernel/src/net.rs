//! Sockets: AF_UNIX stream, datagram and seqpacket, with SCM_RIGHTS and
//! SCM_CREDENTIALS. Every socket waits on its own wait queue; whoever changes
//! a socket's state (data queued, space freed, peer closed) wakes that queue.
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::errno::*;
use crate::fs::{self, File, Inode, IoBuf, IoSrc, Stat, O_NONBLOCK, O_RDWR, POLLERR, POLLHUP, POLLIN, POLLOUT, POLLRDNORM, POLLWRNORM, S_IFSOCK};
use crate::mm::uaccess;
use crate::sync::SpinLock;
use crate::task::{self, current, signal, wait::{wait_until, WaitQueue}};

const AF_UNIX: u64 = 1;
const SOCK_STREAM: u32 = 1;
const SOCK_DGRAM: u32 = 2;
const SOCK_SEQPACKET: u32 = 5;
const SOCK_NONBLOCK: u32 = 0o4000;
const SOCK_CLOEXEC: u32 = 0o2000000;
const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;
const SCM_CREDENTIALS: i32 = 2;
const MSG_PEEK: u32 = 2;
const MSG_CTRUNC: u32 = 8;
const MSG_TRUNC: u32 = 0x20;
const MSG_DONTWAIT: u32 = 0x40;
const MSG_WAITALL: u32 = 0x100;
const MSG_NOSIGNAL: u32 = 0x4000;
const MSG_CMSG_CLOEXEC: u32 = 0x4000_0000;
const POLLRDHUP: u32 = 0x2000;
const DEFAULT_BUF: usize = 212_992;
const SCM_MAX_FD: usize = 253;
const UNNAMED: [u8; 2] = [1, 0];

#[derive(Clone, Copy, Default)]
struct Ucred { pid: i32, uid: u32, gid: u32 }
fn my_cred() -> Ucred {
    let c = current();
    let cr = c.proc.creds();
    // Store host PID + host kuid/kgid (zero atomics/locks on hot send path).
    Ucred { pid: c.pid(), uid: cr.euid, gid: cr.egid }
}
fn translate_cred(c: Ucred) -> Ucred {
    let cur = current();
    let pid = if cur.proc.pid_ns.is_init {
        c.pid
    } else {
        crate::task::process::find_proc(c.pid)
            .map(|p| p.pid_in_ns(&cur.proc.pid_ns))
            .unwrap_or(0)
    };
    let (uid, gid) = if cur.proc.in_init_userns() {
        (c.uid, c.gid)
    } else {
        let uns = cur.proc.user_ns();
        (uns.from_kuid(c.uid), uns.from_kgid(c.gid))
    };
    Ucred { pid, uid, gid }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key { Ino(usize), Abs(Vec<u8>) }
static BOUND: SpinLock<BTreeMap<Key, Weak<Socket>>> = SpinLock::new(BTreeMap::new());
static AUTOBIND: AtomicU64 = AtomicU64::new(1);

struct Msg { data: Vec<u8>, off: usize, fds: Vec<Arc<File>>, cred: Ucred, from: Vec<u8> }

#[derive(Clone, Copy, PartialEq)]
enum St { Unconnected, Listening, Connected, Disconnected }

struct Inner {
    st: St,
    peer: Weak<Socket>,
    rx: VecDeque<Msg>,
    rx_bytes: usize,
    backlog: VecDeque<Arc<Socket>>,
    max_backlog: usize,
    addr: Vec<u8>,                 // bound sockaddr_un bytes; empty = unnamed
    key: Option<Key>,
    node: Option<Arc<dyn Inode>>, // filesystem node, kept alive while bound
    shut_rd: bool,
    shut_wr: bool,
    peer_shut_wr: bool,
    passcred: bool,
    peercred: Ucred,
    err: i32,
    rcvbuf: usize,
    sndbuf: usize,
    rcvtimeo: u64,
    sndtimeo: u64,
}

pub struct Socket { ty: u32, inner: SpinLock<Inner>, wq: WaitQueue, ino: u64, me: Weak<Socket>, netns: Arc<crate::ns::NetNs> }

impl Socket {
    fn new(ty: u32) -> Arc<Socket> {
        let netns = current().ns().net_ns.clone();
        Arc::new_cyclic(|me| Socket {
            ty,
            inner: SpinLock::new(Inner {
                st: St::Unconnected, peer: Weak::new(), rx: VecDeque::new(), rx_bytes: 0, backlog: VecDeque::new(),
                max_backlog: 0, addr: Vec::new(), key: None, node: None, shut_rd: false, shut_wr: false,
                peer_shut_wr: false, passcred: false, peercred: Ucred::default(), err: 0,
                rcvbuf: DEFAULT_BUF, sndbuf: DEFAULT_BUF, rcvtimeo: 0, sndtimeo: 0,
            }),
            wq: WaitQueue::new(),
            ino: fs::alloc_ino(),
            me: me.clone(),
            netns,
        })
    }
    fn arc(&self) -> Arc<Socket> { self.me.upgrade().unwrap() }
    fn connection(&self) -> bool { self.ty != SOCK_DGRAM }

    fn mask(&self) -> u32 {
        let i = self.inner.lock();
        if i.st == St::Listening { return if i.backlog.is_empty() { 0 } else { POLLIN | POLLRDNORM } }
        let mut m = 0;
        if i.err != 0 { m |= POLLERR; }
        if !i.rx.is_empty() { m |= POLLIN | POLLRDNORM; }
        if i.shut_rd || i.peer_shut_wr { m |= POLLIN | POLLRDNORM | POLLRDHUP; }
        if self.connection() && matches!(i.st, St::Unconnected | St::Disconnected) { m |= POLLHUP; }
        if i.shut_rd && i.shut_wr { m |= POLLHUP; }
        let peer = i.peer.upgrade();
        let connected = i.st == St::Connected;
        drop(i);
        let writable = match peer {
            Some(p) if connected => { let pi = p.inner.lock(); pi.rx_bytes < pi.rcvbuf }
            _ => true,
        };
        if writable { m |= POLLOUT | POLLWRNORM; }
        m
    }

    // ---- sending ----
    fn send(&self, src: &dyn In, fds: Vec<Arc<File>>, to: Option<Key>, flags: u32, nonblock: bool) -> KResult<usize> {
        let total = src.len();
        let cred = my_cred();
        let timeo = self.inner.lock().sndtimeo;
        if !self.connection() || self.ty == SOCK_SEQPACKET {
            // whole messages
            let (target, from) = self.target(to)?;
            let need = total;
            if need > target.inner.lock().rcvbuf.max(self.inner.lock().sndbuf) { return Err(EMSGSIZE) }
            let mut data = alloc::vec![0u8; total];
            src.get(0, &mut data)?;
            let deadline = if timeo != 0 { Some(crate::time::now() + timeo) } else { None };
            wait_until(&[&self.wq, &target.wq], deadline, || {
                if self.connection() {
                    let i = self.inner.lock();
                    if i.shut_wr || i.st != St::Connected { return Some(Err(EPIPE)) }
                }
                let t = target.inner.lock();
                if self.connection() && t.shut_rd { return Some(Err(EPIPE)) }
                if t.rx_bytes == 0 || t.rx_bytes + need <= t.rcvbuf { return Some(Ok(())) }
                if nonblock { return Some(Err(EAGAIN)) }
                None
            }).map_err(|e| if e == ETIMEDOUT { EAGAIN } else { e })?
                .map_err(|e| self.pipe_err(e, flags))?;
            let mut t = target.inner.lock();
            t.rx_bytes += need;
            t.rx.push_back(Msg { data, off: 0, fds, cred, from });
            drop(t);
            target.wq.wake_all();
            return Ok(total);
        }
        // byte stream
        let mut done = 0;
        let mut fds = Some(fds);
        loop {
            let deadline = if timeo != 0 { Some(crate::time::now() + timeo) } else { None };
            let r = wait_until(&[&self.wq], deadline, || {
                let i = self.inner.lock();
                if i.shut_wr { return Some(Err(EPIPE)) }
                match i.st { St::Connected => {}, St::Disconnected => return Some(Err(EPIPE)), _ => return Some(Err(ENOTCONN)) }
                let Some(p) = i.peer.upgrade() else { return Some(Err(EPIPE)) };
                drop(i);
                let pi = p.inner.lock();
                if pi.shut_rd { return Some(Err(EPIPE)) }
                let space = pi.rcvbuf.saturating_sub(pi.rx_bytes);
                if space > 0 { drop(pi); return Some(Ok((p, space))) }
                if nonblock || done > 0 && done == total { return Some(Err(EAGAIN)) }
                None
            }).map_err(|e| if e == ETIMEDOUT { EAGAIN } else { e }).and_then(|x| x);
            let (peer, space) = match r {
                Ok(x) => x,
                Err(e) if done > 0 && e != EPIPE => return Ok(done),
                Err(e) if done > 0 => { let _ = e; return Ok(done) }
                Err(e) => return Err(self.pipe_err(e, flags)),
            };
            let n = (total - done).min(space).min(65536);
            let mut data = alloc::vec![0u8; n];
            if let Err(e) = src.get(done, &mut data) { return if done > 0 { Ok(done) } else { Err(e) } }
            let fdv = fds.take().unwrap_or_default();
            let mut pi = peer.inner.lock();
            pi.rx_bytes += n;
            match pi.rx.back_mut() {
                // coalesce small writes into the tail message
                Some(last) if fdv.is_empty() && last.fds.is_empty() && last.cred.pid == cred.pid && last.data.len() < 65536 => last.data.extend_from_slice(&data),
                _ => pi.rx.push_back(Msg { data, off: 0, fds: fdv, cred, from: Vec::new() }),
            }
            drop(pi);
            peer.wq.wake_all();
            done += n;
            if done == total { return Ok(done) }
        }
    }
    fn pipe_err(&self, e: Errno, flags: u32) -> Errno {
        if e == EPIPE && flags & MSG_NOSIGNAL == 0 { signal::send_task(&task::current_arc(), signal::SIGPIPE, None); }
        e
    }
    /// Destination for a message-oriented send and the sender's address.
    fn target(&self, to: Option<Key>) -> KResult<(Arc<Socket>, Vec<u8>)> {
        let i = self.inner.lock();
        let from = i.addr.clone();
        if let Some(k) = to {
            if self.connection() { return Err(if i.st == St::Connected { EISCONN } else { EOPNOTSUPP }) }
            drop(i);
            let t = match &k {
                Key::Abs(n) if !self.netns.is_init => self.netns.abstract_unix.lock().get(n).and_then(|w| w.upgrade()).ok_or(ECONNREFUSED)?,
                _ => BOUND.lock().get(&k).and_then(|w| w.upgrade()).ok_or(ECONNREFUSED)?,
            };
            if t.ty != self.ty { return Err(EPROTOTYPE) }
            return Ok((t, from));
        }
        if i.st == St::Disconnected { return Err(if self.connection() { EPIPE } else { ECONNREFUSED }) }
        match i.peer.upgrade() {
            Some(p) => Ok((p, from)),
            None if i.st == St::Connected => Err(if self.connection() { EPIPE } else { ECONNREFUSED }),
            None => Err(if self.connection() { ENOTCONN } else { EDESTADDRREQ }),
        }
    }

    // ---- receiving ----
    fn recv(&self, out: &mut dyn Out, len: usize, flags: u32, nonblock: bool) -> KResult<Received> {
        let peek = flags & MSG_PEEK != 0;
        let timeo = self.inner.lock().rcvtimeo;
        let mut got = Received::default();
        loop {
            let deadline = if timeo != 0 { Some(crate::time::now() + timeo) } else { None };
            let have = wait_until(&[&self.wq], deadline, || {
                let i = self.inner.lock();
                if !i.rx.is_empty() { return Some(Ok(true)) }
                if i.shut_rd || i.peer_shut_wr || i.st == St::Disconnected { return Some(Ok(false)) }
                if self.connection() && i.st != St::Connected { return Some(Err(if self.ty == SOCK_STREAM { EINVAL } else { ENOTCONN })) }
                if nonblock || got.n > 0 { return Some(Err(EAGAIN)) }
                None
            }).map_err(|e| if e == ETIMEDOUT { EAGAIN } else { e }).and_then(|x| x);
            let have = match have { Ok(h) => h, Err(e) => return if got.n > 0 { Ok(got) } else { Err(e) } };
            if !have { return Ok(got) } // EOF
            // take what this call consumes while holding the lock, copy after
            let mut chunks: Vec<Vec<u8>> = Vec::new();
            let peer;
            {
                let mut i = self.inner.lock();
                peer = i.peer.clone();
                let passcred = i.passcred;
                if self.ty == SOCK_STREAM {
                    while got.n + chunks.iter().map(|c| c.len()).sum::<usize>() < len {
                        let want = len - got.n - chunks.iter().map(|c| c.len()).sum::<usize>();
                        let Some(m) = i.rx.front_mut() else { break };
                        // never merge across a message carrying descriptors
                        if (got.n > 0 || !chunks.is_empty()) && !m.fds.is_empty() { break }
                        if got.fds.is_empty() && !m.fds.is_empty() && !peek { got.fds = core::mem::take(&mut m.fds); }
                        else if peek && !m.fds.is_empty() && got.fds.is_empty() { got.fds = m.fds.clone(); }
                        if passcred && got.cred.is_none() { got.cred = Some(m.cred); }
                        let avail = m.data.len() - m.off;
                        let n = avail.min(want);
                        if peek {
                            chunks.push(m.data[m.off..m.off + n].to_vec());
                            if n == avail && i.rx.len() > chunks.len() { /* peek spans messages */ }
                            break;
                        }
                        if n == avail && m.off == 0 {
                            let m = i.rx.pop_front().unwrap();
                            chunks.push(m.data);
                        } else {
                            chunks.push(m.data[m.off..m.off + n].to_vec());
                            m.off += n;
                            if m.off == m.data.len() { i.rx.pop_front(); }
                        }
                        i.rx_bytes -= n;
                    }
                } else {
                    let m = i.rx.front_mut().unwrap();
                    let mlen = m.data.len();
                    let n = mlen.min(len);
                    got.msg_len = mlen;
                    if n < mlen { got.flags |= MSG_TRUNC; }
                    got.from = m.from.clone();
                    if passcred { got.cred = Some(m.cred); }
                    if peek {
                        chunks.push(m.data[..n].to_vec());
                        got.fds = m.fds.clone();
                    } else {
                        let mut m = i.rx.pop_front().unwrap();
                        i.rx_bytes -= mlen;
                        m.data.truncate(n);
                        got.fds = core::mem::take(&mut m.fds);
                        chunks.push(m.data);
                    }
                }
            }
            if !peek {
                if let Some(p) = peer.upgrade() { p.wq.wake_all(); }
                self.wq.wake_all();
            }
            for c in &chunks {
                out.put(got.n, c)?;
                got.n += c.len();
            }
            if self.ty != SOCK_STREAM || peek || flags & MSG_WAITALL == 0 || got.n >= len { return Ok(got) }
        }
    }
}

#[derive(Default)]
struct Received { n: usize, msg_len: usize, flags: u32, fds: Vec<Arc<File>>, cred: Option<Ucred>, from: Vec<u8> }

impl Drop for Socket {
    fn drop(&mut self) {
        let (peer, backlog, key) = {
            let mut i = self.inner.lock();
            i.st = St::Disconnected;
            (core::mem::take(&mut i.peer), core::mem::take(&mut i.backlog), i.key.take())
        };
        if let Some(k) = key {
            match k {
                Key::Abs(ref n) if !self.netns.is_init => {
                    let mut b = self.netns.abstract_unix.lock();
                    if b.get(n).map(|w| w.strong_count() == 0).unwrap_or(false) { b.remove(n); }
                }
                _ => {
                    let mut b = BOUND.lock();
                    if b.get(&k).map(|w| w.strong_count() == 0).unwrap_or(false) { b.remove(&k); }
                }
            }
        }
        drop(backlog);
        if let Some(p) = peer.upgrade() {
            if self.ty != SOCK_DGRAM {
                let mut pi = p.inner.lock();
                pi.peer_shut_wr = true;
                if pi.st == St::Connected { pi.st = St::Disconnected; }
            }
            p.wq.wake_all();
        }
    }
}

impl Inode for Socket {
    fn stat(&self) -> Stat { Stat { dev: 8, ino: self.ino, mode: S_IFSOCK | 0o777, nlink: 1, blksize: 4096, ..Default::default() } }
    fn kind(&self) -> u32 { S_IFSOCK }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, f: Option<&File>) -> KResult<usize> {
        let nb = f.map(|f| f.nonblock()).unwrap_or(false);
        let len = buf.len();
        Ok(self.recv(&mut BufOut(buf), len, 0, nb)?.n)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, f: Option<&File>) -> KResult<usize> {
        let nb = f.map(|f| f.nonblock()).unwrap_or(false);
        self.send(&SrcIn(src), Vec::new(), None, 0, nb)
    }
    fn poll(&self, _f: &File) -> u32 { self.mask() }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        match cmd {
            0x541B => { // FIONREAD
                let i = self.inner.lock();
                let n = if self.ty == SOCK_STREAM { i.rx_bytes } else { i.rx.front().map(|m| m.data.len()).unwrap_or(0) };
                uaccess::write(arg, &(n as i32))?;
                Ok(0)
            }
            0x5411 => { uaccess::write(arg, &0i32)?; Ok(0) } // TIOCOUTQ / SIOCOUTQ
            _ => Err(ENOTTY),
        }
    }
    fn as_any(&self) -> &dyn Any { self }
}

// ---- data sources and sinks ----
pub(crate) trait In { fn len(&self) -> usize; fn get(&self, off: usize, dst: &mut [u8]) -> KResult<()>; }
pub(crate) trait Out { fn put(&mut self, off: usize, src: &[u8]) -> KResult<()>; }
pub(crate) struct SrcIn<'a, 'b>(pub(crate) &'a IoSrc<'b>);
impl In for SrcIn<'_, '_> {
    fn len(&self) -> usize { self.0.len() }
    fn get(&self, off: usize, dst: &mut [u8]) -> KResult<()> { self.0.get(off, dst) }
}
pub(crate) struct BufOut<'a, 'b>(pub(crate) &'a mut IoBuf<'b>);
impl Out for BufOut<'_, '_> { fn put(&mut self, off: usize, src: &[u8]) -> KResult<()> { self.0.put(off, src) } }
/// A user iovec array.
pub(crate) struct Iov(Vec<(u64, usize)>);
impl Iov {
    pub(crate) fn one(b: u64, l: usize) -> Iov { Iov(alloc::vec![(b, l)]) }
    pub(crate) fn read(addr: u64, n: usize) -> KResult<Iov> {
        if n > 1024 { return Err(EINVAL) }
        let mut v = Vec::with_capacity(n);
        for k in 0..n {
            let e: [u64; 2] = uaccess::read(addr + k as u64 * 16)?;
            if e[1] > isize::MAX as u64 { return Err(EINVAL) }
            if e[1] > 0 { v.push((e[0], e[1] as usize)); }
        }
        Ok(Iov(v))
    }
    pub(crate) fn total(&self) -> usize { self.0.iter().map(|x| x.1).sum() }
}
impl In for Iov {
    fn len(&self) -> usize { self.total() }
    fn get(&self, mut off: usize, dst: &mut [u8]) -> KResult<()> {
        let mut done = 0;
        for &(b, l) in &self.0 {
            if done == dst.len() { break }
            if off >= l { off -= l; continue }
            let n = (l - off).min(dst.len() - done);
            uaccess::copy_from_user(&mut dst[done..done + n], b + off as u64)?;
            done += n; off = 0;
        }
        Ok(())
    }
}
impl Out for Iov {
    fn put(&mut self, mut off: usize, src: &[u8]) -> KResult<()> {
        let mut done = 0;
        for &(b, l) in &self.0 {
            if done == src.len() { break }
            if off >= l { off -= l; continue }
            let n = (l - off).min(src.len() - done);
            uaccess::copy_to_user(b + off as u64, &src[done..done + n])?;
            done += n; off = 0;
        }
        Ok(())
    }
}

// ---- addresses ----
enum Addr { Path(Vec<u8>), Abstract(Vec<u8>), Unnamed }
fn read_addr(addr: u64, len: u32) -> KResult<Addr> {
    if (len as usize) < 2 || len as usize > 110 { return Err(EINVAL) }
    let mut b = alloc::vec![0u8; len as usize];
    uaccess::copy_from_user(&mut b, addr)?;
    if u16::from_ne_bytes([b[0], b[1]]) as u64 != AF_UNIX { return Err(EINVAL) }
    if len == 2 { return Ok(Addr::Unnamed) }
    if b[2] == 0 { return Ok(Addr::Abstract(b[3..].to_vec())) }
    let p = &b[2..];
    let end = p.iter().position(|&c| c == 0).unwrap_or(p.len());
    Ok(Addr::Path(p[..end].to_vec()))
}
fn sockaddr(a: &Addr) -> Vec<u8> {
    let mut v = (AF_UNIX as u16).to_ne_bytes().to_vec();
    match a {
        Addr::Path(p) => { v.extend_from_slice(p); v.push(0); }
        Addr::Abstract(n) => { v.push(0); v.extend_from_slice(n); }
        Addr::Unnamed => {}
    }
    v
}
fn lookup(s: &Socket, a: &Addr) -> KResult<Arc<Socket>> {
    match a {
        Addr::Abstract(n) => {
            if !s.netns.is_init {
                return s.netns.abstract_unix.lock().get(n).and_then(|w| w.upgrade()).ok_or(ECONNREFUSED);
            }
            BOUND.lock().get(&Key::Abs(n.clone())).and_then(|w| w.upgrade()).ok_or(ECONNREFUSED)
        }
        Addr::Path(p) => {
            let i = fs::resolve_inode(None, p, true)?;
            if i.kind() != S_IFSOCK { return Err(ECONNREFUSED) }
            let key = Key::Ino(Arc::as_ptr(&i) as *const u8 as usize);
            BOUND.lock().get(&key).and_then(|w| w.upgrade()).ok_or(ECONNREFUSED)
        }
        Addr::Unnamed => Err(EINVAL),
    }
}
pub(crate) fn put_addr(addr: u64, lenp: u64, a: &[u8]) -> KResult<()> {
    if addr == 0 || lenp == 0 { return Ok(()) }
    let cap: u32 = uaccess::read(lenp)?;
    if (cap as i32) < 0 { return Err(EINVAL) }
    let n = a.len().min(cap as usize);
    uaccess::copy_to_user(addr, &a[..n])?;
    uaccess::write(lenp, &(a.len() as u32))?;
    Ok(())
}

// ---- syscalls ----
fn sock(fd: i32) -> KResult<(Arc<File>, Arc<Socket>)> {
    let f = crate::syscall::fs::file(fd)?;
    let s = f.inode.as_any().downcast_ref::<Socket>().ok_or(ENOTSOCK)?.arc();
    Ok((f, s))
}
fn install(s: Arc<Socket>, flags: u32) -> KResult<i32> {
    let path = alloc::format!("socket:[{}]", s.ino).into_bytes();
    let f = File::new(s, O_RDWR | if flags & SOCK_NONBLOCK != 0 { O_NONBLOCK } else { 0 }, path)?;
    current().fdt().lock().alloc(f, flags & SOCK_CLOEXEC != 0)
}
fn check_type(domain: u64, ty: u32) -> KResult<u32> {
    if domain != AF_UNIX { return Err(EAFNOSUPPORT) }
    let t = ty & 0xf;
    if ty & !(0xf | SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 { return Err(EINVAL) }
    match t { SOCK_STREAM | SOCK_DGRAM | SOCK_SEQPACKET => Ok(t), _ => Err(ESOCKTNOSUPPORT) }
}
const ESOCKTNOSUPPORT: Errno = Errno(94);

fn bind(s: &Arc<Socket>, a: Addr) -> KResult<()> {
    if !s.inner.lock().addr.is_empty() { return Err(EINVAL) }
    let (key, node, a) = match a {
        Addr::Unnamed => {
            let n = alloc::format!("{:05x}", AUTOBIND.fetch_add(1, Ordering::Relaxed) & 0xfffff).into_bytes();
            (Key::Abs(n.clone()), None, Addr::Abstract(n))
        }
        Addr::Abstract(n) => (Key::Abs(n.clone()), None, Addr::Abstract(n)),
        Addr::Path(p) => {
            let (dir, _, name) = fs::resolve_parent(None, &p)?;
            let um = current().umask();
            let node = dir.create(&name, S_IFSOCK | (0o777 & !um), 0).map_err(|e| if e == EEXIST { EADDRINUSE } else { e })?;
            (Key::Ino(Arc::as_ptr(&node) as *const u8 as usize), Some(node), Addr::Path(p))
        }
    };
    match &key {
        Key::Abs(n) if !s.netns.is_init => {
            let mut b = s.netns.abstract_unix.lock();
            if b.get(n).map(|w| w.strong_count() > 0).unwrap_or(false) { return Err(EADDRINUSE) }
            b.insert(n.clone(), s.me.clone());
        }
        _ => {
            let mut b = BOUND.lock();
            if b.get(&key).map(|w| w.strong_count() > 0).unwrap_or(false) { return Err(EADDRINUSE) }
            b.insert(key.clone(), s.me.clone());
        }
    }
    let mut i = s.inner.lock();
    i.addr = sockaddr(&a);
    i.key = Some(key);
    i.node = node;
    Ok(())
}

fn connect(s: &Arc<Socket>, a: Addr, nonblock: bool) -> KResult<()> {
    let target = lookup(s, &a)?;
    if target.ty != s.ty { return Err(EPROTOTYPE) }
    if !s.connection() {
        let mut i = s.inner.lock();
        i.peer = target.me.clone();
        i.st = St::Connected;
        return Ok(());
    }
    match s.inner.lock().st { St::Connected => return Err(EISCONN), St::Listening => return Err(EINVAL), _ => {} }
    let srv = Socket::new(s.ty);
    let me = my_cred();
    wait_until(&[&target.wq], None, || {
        let t = target.inner.lock();
        if t.st != St::Listening { return Some(Err(ECONNREFUSED)) }
        if t.backlog.len() < t.max_backlog { return Some(Ok(())) }
        if nonblock { return Some(Err(EAGAIN)) }
        None
    })??;
    let listener_cred;
    {
        let mut t = target.inner.lock();
        if t.st != St::Listening { return Err(ECONNREFUSED) }
        listener_cred = t.peercred;
        {
            let mut si = srv.inner.lock();
            si.st = St::Connected;
            si.peer = s.me.clone();
            si.peercred = me;
            si.addr = t.addr.clone();
            si.passcred = t.passcred;
        }
        t.backlog.push_back(srv.clone());
    }
    {
        let mut i = s.inner.lock();
        i.st = St::Connected;
        i.peer = Arc::downgrade(&srv);
        i.peercred = listener_cred;
    }
    target.wq.wake_all();
    Ok(())
}

fn accept(fd: i32, addr: u64, lenp: u64, flags: u32) -> KResult<i64> {
    if flags & !(SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 { return Err(EINVAL) }
    let (f, s) = sock(fd)?;
    if !s.connection() { return Err(EOPNOTSUPP) }
    let nb = f.nonblock();
    let srv = wait_until(&[&s.wq], None, || {
        let mut i = s.inner.lock();
        if i.st != St::Listening { return Some(Err(EINVAL)) }
        if let Some(c) = i.backlog.pop_front() { return Some(Ok(c)) }
        if nb { return Some(Err(EAGAIN)) }
        None
    })??;
    let peer_addr = srv.inner.lock().peer.upgrade().map(|p| p.inner.lock().addr.clone()).unwrap_or_default();
    let fd = install(srv, flags)?;
    put_addr(addr, lenp, if peer_addr.is_empty() { &UNNAMED } else { &peer_addr })?;
    Ok(fd as i64)
}

/// sendmsg/recvmsg on one msghdr (56 bytes).
fn sendmsg(fd: i32, mh: u64, flags: u32) -> KResult<usize> {
    let (f, s) = sock(fd)?;
    let h: [u64; 7] = uaccess::read(mh)?;
    let (name, namelen, iov, iovlen, ctl, ctllen) = (h[0], h[1] as u32, h[2], h[3] as usize, h[4], h[5] as usize);
    let iov = Iov::read(iov, iovlen)?;
    let to = if name != 0 && namelen != 0 {
        Some(match read_addr(name, namelen)? {
            Addr::Abstract(n) => Key::Abs(n),
            a @ Addr::Path(_) => { let t = lookup(&s, &a)?; let k = t.inner.lock().key.clone().ok_or(ECONNREFUSED)?; k }
            Addr::Unnamed => return Err(EINVAL),
        })
    } else { None };
    // control messages
    let mut fds = Vec::new();
    if ctl != 0 && ctllen > 0 {
        if ctllen > 65536 { return Err(ENOBUFS) }
        let mut c = alloc::vec![0u8; ctllen];
        uaccess::copy_from_user(&mut c, ctl)?;
        let mut off = 0;
        while off + 16 <= ctllen {
            let clen = u64::from_ne_bytes(c[off..off + 8].try_into().unwrap()) as usize;
            let level = i32::from_ne_bytes(c[off + 8..off + 12].try_into().unwrap());
            let ty = i32::from_ne_bytes(c[off + 12..off + 16].try_into().unwrap());
            if clen < 16 || off + clen > ctllen { return Err(EINVAL) }
            if level == SOL_SOCKET && ty == SCM_RIGHTS {
                for k in (off + 16..off + clen).step_by(4) {
                    if k + 4 > off + clen { break }
                    let n = i32::from_ne_bytes(c[k..k + 4].try_into().unwrap());
                    fds.push(crate::syscall::fs::file(n)?);
                    if fds.len() > SCM_MAX_FD { return Err(EINVAL) }
                }
            } else if level == SOL_SOCKET && ty == SCM_CREDENTIALS {
                // only one's own credentials may be sent (root may claim any)
            } else { return Err(EINVAL) }
            off += (clen + 7) & !7;
        }
    }
    let nb = f.nonblock() || flags & MSG_DONTWAIT != 0;
    s.send(&iov, fds, to, flags, nb)
}

fn recvmsg(fd: i32, mh: u64, flags: u32) -> KResult<usize> {
    let (f, s) = sock(fd)?;
    let h: [u64; 7] = uaccess::read(mh)?;
    let (name, namelen, iov, iovlen, ctl, ctllen) = (h[0], h[1] as u32, h[2], h[3] as usize, h[4], h[5] as usize);
    let mut iov = Iov::read(iov, iovlen)?;
    let len = iov.total();
    let nb = f.nonblock() || flags & MSG_DONTWAIT != 0;
    let r = s.recv(&mut iov, len, flags, nb)?;
    let mut mflags = r.flags;
    // address
    if name != 0 {
        let n = r.from.len().min(namelen as usize);
        uaccess::copy_to_user(name, &r.from[..n])?;
        uaccess::write(mh + 8, &(r.from.len() as u32))?;
    } else {
        uaccess::write(mh + 8, &0u32)?;
    }
    // control messages (Linux order: SCM_CREDENTIALS first, then SCM_RIGHTS)
    let mut used = 0usize;
    let mut cbuf = Vec::new();
    if let Some(c) = r.cred {
        let c = translate_cred(c);
        if cbuf.len() + 28 <= ctllen {
            cbuf.extend_from_slice(&28u64.to_ne_bytes());
            cbuf.extend_from_slice(&SOL_SOCKET.to_ne_bytes());
            cbuf.extend_from_slice(&SCM_CREDENTIALS.to_ne_bytes());
            cbuf.extend_from_slice(&c.pid.to_ne_bytes());
            cbuf.extend_from_slice(&c.uid.to_ne_bytes());
            cbuf.extend_from_slice(&c.gid.to_ne_bytes());
            while cbuf.len() % 8 != 0 && cbuf.len() < ctllen { cbuf.push(0); }
        } else { mflags |= MSG_CTRUNC; }
    }
    if !r.fds.is_empty() {
        let avail = ctllen.saturating_sub(cbuf.len());
        let room = avail.saturating_sub(16) / 4;
        let take = r.fds.len().min(room);
        if take < r.fds.len() { mflags |= MSG_CTRUNC; }
        if take > 0 {
            let cloexec = flags & MSG_CMSG_CLOEXEC != 0;
            let mut nums = Vec::with_capacity(take);
            {
                let fdt = current().fdt();
                let mut t = fdt.lock();
                for file in r.fds.iter().take(take) { nums.push(t.alloc(file.clone(), cloexec)?); }
            }
            let clen = 16 + 4 * take;
            cbuf.extend_from_slice(&(clen as u64).to_ne_bytes());
            cbuf.extend_from_slice(&SOL_SOCKET.to_ne_bytes());
            cbuf.extend_from_slice(&SCM_RIGHTS.to_ne_bytes());
            for n in nums { cbuf.extend_from_slice(&n.to_ne_bytes()); }
            while cbuf.len() % 8 != 0 && cbuf.len() < ctllen { cbuf.push(0); }
        }
    }
    if !cbuf.is_empty() {
        let n = cbuf.len().min(ctllen);
        uaccess::copy_to_user(ctl, &cbuf[..n])?;
        used = n;
    }
    uaccess::write(mh + 40, &(used as u64))?;
    uaccess::write(mh + 48, &(mflags as i32))?;
    Ok(if flags & MSG_TRUNC != 0 && r.msg_len > 0 { r.msg_len } else { r.n })
}

/// NETLINK_KOBJECT_UEVENT socket that never delivers: devices are fixed at
/// boot, so there are no hotplug events, but libudev's monitor (wlroots,
/// libinput) needs one it can bind, filter and poll.
pub struct Uevent { ino: u64, wq: WaitQueue }
impl Inode for Uevent {
    fn stat(&self) -> Stat { Stat { dev: 8, ino: self.ino, mode: 0o140777, nlink: 1, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn poll(&self, _f: &File) -> u32 { POLLOUT }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn as_any(&self) -> &dyn Any { self }
}

/// Native `NETLINK_ROUTE` (`AF_NETLINK`, proto 0) socket implementing
/// `RTM_GETLINK`, `RTM_GETADDR`, and `RTM_GETROUTE` dumps for Chromium's
/// `AddressTrackerLinux`, glibc `getifaddrs()`, `ip addr`, and WebRTC.
pub struct NetlinkRoute {
    ino: u64,
    wq: WaitQueue,
    st: SpinLock<NlRouteState>,
}
struct NlRouteState {
    pid: u32,
    groups: u32,
    rx: VecDeque<Vec<u8>>,
}
impl NetlinkRoute {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ino: crate::fs::alloc_ino(),
            wq: WaitQueue::new(),
            st: SpinLock::new(NlRouteState { pid: 0, groups: 0, rx: VecDeque::new() }),
        })
    }
    fn enqueue_msg(out: &mut Vec<u8>, ty: u16, flags: u16, seq: u32, pid: u32, payload: &[u8]) {
        let len = (16 + payload.len()) as u32;
        let aligned = (len as usize + 3) & !3;
        out.extend_from_slice(&len.to_ne_bytes());
        out.extend_from_slice(&ty.to_ne_bytes());
        out.extend_from_slice(&flags.to_ne_bytes());
        out.extend_from_slice(&seq.to_ne_bytes());
        out.extend_from_slice(&pid.to_ne_bytes());
        out.extend_from_slice(payload);
        out.resize(out.len() + (aligned - len as usize), 0);
    }
    fn push_rta(p: &mut Vec<u8>, rta_type: u16, data: &[u8]) {
        let len = (4 + data.len()) as u16;
        let aligned = (len as usize + 3) & !3;
        p.extend_from_slice(&len.to_ne_bytes());
        p.extend_from_slice(&rta_type.to_ne_bytes());
        p.extend_from_slice(data);
        p.resize(p.len() + (aligned - len as usize), 0);
    }
    fn handle_request(&self, req: &[u8]) {
        if req.len() < 16 { return }
        let nl_type = u16::from_ne_bytes([req[4], req[5]]);
        let nl_flags = u16::from_ne_bytes([req[6], req[7]]);
        let nl_seq = u32::from_ne_bytes([req[8], req[9], req[10], req[11]]);
        let (mac, ipv4, gw) = crate::inet::interface_snapshot();
        let pid = {
            let mut st = self.st.lock();
            if st.pid == 0 { st.pid = crate::task::current().proc.pid as u32; }
            st.pid
        };
        let mut resp = Vec::new();
        const NLM_F_MULTI: u16 = 2;
        const NLM_F_ACK: u16 = 4;
        const NLMSG_ERROR: u16 = 2;
        const NLMSG_DONE: u16 = 3;
        match nl_type {
            18 => { // RTM_GETLINK -> RTM_NEWLINK (16) for lo (1) and eth0 (2)
                let mut lo = Vec::with_capacity(64);
                lo.extend_from_slice(&[0u8, 0]); // ifi_family, pad
                lo.extend_from_slice(&772u16.to_ne_bytes()); // ARPHRD_LOOPBACK
                lo.extend_from_slice(&1i32.to_ne_bytes()); // ifi_index = 1
                lo.extend_from_slice(&(1u32 | 8 | 0x40 | 0x10000).to_ne_bytes()); // UP|LOOPBACK|RUNNING|LOWER_UP
                lo.extend_from_slice(&0u32.to_ne_bytes());
                Self::push_rta(&mut lo, 3, b"lo\0"); // IFLA_IFNAME
                Self::push_rta(&mut lo, 4, &65536u32.to_ne_bytes()); // IFLA_MTU
                Self::push_rta(&mut lo, 16, &[6u8]); // IFLA_OPERSTATE = UP
                Self::push_rta(&mut lo, 1, &[0u8; 6]); // IFLA_ADDRESS
                Self::enqueue_msg(&mut resp, 16, NLM_F_MULTI, nl_seq, pid, &lo);

                if let Some(m) = mac {
                    let mut eth = Vec::with_capacity(80);
                    eth.extend_from_slice(&[0u8, 0]);
                    eth.extend_from_slice(&1u16.to_ne_bytes()); // ARPHRD_ETHER
                    eth.extend_from_slice(&2i32.to_ne_bytes()); // ifi_index = 2
                    eth.extend_from_slice(&(1u32 | 2 | 0x40 | 0x1000 | 0x10000).to_ne_bytes()); // UP|BROADCAST|RUNNING|MULTICAST|LOWER_UP
                    eth.extend_from_slice(&0u32.to_ne_bytes());
                    Self::push_rta(&mut eth, 3, b"eth0\0");
                    Self::push_rta(&mut eth, 4, &1500u32.to_ne_bytes());
                    Self::push_rta(&mut eth, 16, &[6u8]);
                    Self::push_rta(&mut eth, 1, &m);
                    Self::push_rta(&mut eth, 2, &[0xffu8; 6]); // IFLA_BROADCAST
                    Self::enqueue_msg(&mut resp, 16, NLM_F_MULTI, nl_seq, pid, &eth);
                }
                Self::enqueue_msg(&mut resp, NLMSG_DONE, NLM_F_MULTI, nl_seq, pid, &0i32.to_ne_bytes());
            }
            22 => { // RTM_GETADDR -> RTM_NEWADDR (20) for 127.0.0.1/8 and eth0 IPv4
                let req_fam = req.get(16).copied().unwrap_or(0);
                if req_fam == 0 || req_fam == 2 {
                    let mut lo = Vec::with_capacity(48);
                    lo.extend_from_slice(&[2u8, 8, 0x80, 254]); // AF_INET, /8, PERMANENT, RT_SCOPE_HOST
                    lo.extend_from_slice(&1u32.to_ne_bytes());
                    Self::push_rta(&mut lo, 1, &[127, 0, 0, 1]); // IFA_ADDRESS
                    Self::push_rta(&mut lo, 2, &[127, 0, 0, 1]); // IFA_LOCAL
                    Self::push_rta(&mut lo, 3, b"lo\0"); // IFA_LABEL
                    Self::enqueue_msg(&mut resp, 20, NLM_F_MULTI, nl_seq, pid, &lo);

                    if let Some((ip, pfx)) = ipv4 {
                        let mut eth = Vec::with_capacity(48);
                        eth.extend_from_slice(&[2u8, pfx, 0x80, 0]); // AF_INET, /pfx, PERMANENT, UNIVERSE
                        eth.extend_from_slice(&2u32.to_ne_bytes());
                        Self::push_rta(&mut eth, 1, &ip);
                        Self::push_rta(&mut eth, 2, &ip);
                        Self::push_rta(&mut eth, 3, b"eth0\0");
                        Self::enqueue_msg(&mut resp, 20, NLM_F_MULTI, nl_seq, pid, &eth);
                    }
                }
                Self::enqueue_msg(&mut resp, NLMSG_DONE, NLM_F_MULTI, nl_seq, pid, &0i32.to_ne_bytes());
            }
            26 => { // RTM_GETROUTE -> RTM_NEWROUTE (24) for default gateway
                if let Some(g) = gw {
                    let mut rt = Vec::with_capacity(48);
                    rt.extend_from_slice(&[2u8, 0, 0, 0, 254, 16, 0, 1]); // AF_INET, /0, MAIN, DHCP, UNIVERSE, UNICAST
                    rt.extend_from_slice(&0u32.to_ne_bytes());
                    Self::push_rta(&mut rt, 5, &g); // RTA_GATEWAY
                    Self::push_rta(&mut rt, 4, &2u32.to_ne_bytes()); // RTA_OIF = eth0
                    Self::enqueue_msg(&mut resp, 24, NLM_F_MULTI, nl_seq, pid, &rt);
                }
                Self::enqueue_msg(&mut resp, NLMSG_DONE, NLM_F_MULTI, nl_seq, pid, &0i32.to_ne_bytes());
            }
            _ => {
                if nl_flags & NLM_F_ACK != 0 {
                    let mut err = Vec::with_capacity(20);
                    err.extend_from_slice(&0i32.to_ne_bytes());
                    err.extend_from_slice(&req[..16]);
                    Self::enqueue_msg(&mut resp, NLMSG_ERROR, 0, nl_seq, pid, &err);
                } else {
                    Self::enqueue_msg(&mut resp, NLMSG_DONE, NLM_F_MULTI, nl_seq, pid, &0i32.to_ne_bytes());
                }
            }
        }
        if !resp.is_empty() {
            self.st.lock().rx.push_back(resp);
            self.wq.wake_all();
        }
    }
    fn pop_packet(&self, nonblock: bool) -> KResult<Vec<u8>> {
        wait_until(&[&self.wq], None, || {
            let mut st = self.st.lock();
            if let Some(pkt) = st.rx.pop_front() { return Some(Ok(pkt)) }
            if nonblock { Some(Err(EAGAIN)) } else { None }
        })?
    }
}
impl Inode for NetlinkRoute {
    fn stat(&self) -> Stat { Stat { dev: 8, ino: self.ino, mode: 0o140777, nlink: 1, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn poll(&self, _f: &File) -> u32 {
        let mut r = POLLOUT;
        if !self.st.lock().rx.is_empty() { r |= POLLIN | POLLRDNORM; }
        r
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, file: Option<&File>) -> KResult<usize> {
        let nb = file.map(|f| f.nonblock()).unwrap_or(false);
        let pkt = self.pop_packet(nb)?;
        let n = pkt.len().min(buf.len());
        buf.put(0, &pkt[..n])?;
        Ok(n)
    }
    fn write_at(&self, _off: u64, src: &IoSrc, _file: Option<&File>) -> KResult<usize> {
        let mut req = alloc::vec![0u8; src.len().min(65536)];
        SrcIn(src).get(0, &mut req)?;
        self.handle_request(&req);
        Ok(req.len())
    }
    fn as_any(&self) -> &dyn Any { self }
}

const AF_NETLINK: u64 = 16;

fn nl_route_dispatch(nr: u64, a: [u64; 6], f: &File, s: &NetlinkRoute) -> KResult<i64> {
    let nb = |flags: u32| f.nonblock() || (flags & MSG_DONTWAIT) != 0;
    match nr {
        49 => { // bind(sockaddr_nl)
            if a[2] >= 12 {
                let mut sa = [0u8; 12];
                uaccess::copy_from_user(&mut sa, a[1])?;
                let mut st = s.st.lock();
                let p = u32::from_ne_bytes([sa[4], sa[5], sa[6], sa[7]]);
                st.pid = if p != 0 { p } else { crate::task::current().proc.pid as u32 };
                st.groups = u32::from_ne_bytes([sa[8], sa[9], sa[10], sa[11]]);
            }
            Ok(0)
        }
        42 | 48 | 54 => Ok(0), // connect, shutdown, setsockopt
        51 | 52 => { // getsockname, getpeername
            let mut sa = [0u8; 12];
            sa[..2].copy_from_slice(&(AF_NETLINK as u16).to_ne_bytes());
            if nr == 51 {
                let st = s.st.lock();
                let pid = if st.pid != 0 { st.pid } else { crate::task::current().proc.pid as u32 };
                sa[4..8].copy_from_slice(&pid.to_ne_bytes());
                sa[8..12].copy_from_slice(&st.groups.to_ne_bytes());
            }
            let len: u32 = uaccess::read(a[2])?;
            uaccess::copy_to_user(a[1], &sa[..(len as usize).min(12)])?;
            uaccess::write(a[2], &12u32)?;
            Ok(0)
        }
        55 => { uaccess::write(a[3], &212_992i32)?; uaccess::write(a[4], &4u32)?; Ok(0) } // getsockopt
        44 => { // sendto
            let len = (a[2] as usize).min(65536);
            let mut req = alloc::vec![0u8; len];
            if len > 0 { uaccess::copy_from_user(&mut req, a[1])?; }
            s.handle_request(&req);
            Ok(len as i64)
        }
        46 => { // sendmsg
            let h: [u64; 7] = uaccess::read(a[1])?;
            let iov = Iov::read(h[2], h[3] as usize)?;
            let mut req = Vec::with_capacity(iov.len().min(65536));
            let mut total = 0usize;
            for (ptr, l) in iov.0 {
                let take = l.min(65536usize.saturating_sub(req.len()));
                let cur = req.len();
                req.resize(cur + take, 0);
                if take > 0 { uaccess::copy_from_user(&mut req[cur..], ptr)?; }
                total += l;
            }
            s.handle_request(&req);
            Ok(total as i64)
        }
        45 => { // recvfrom
            let flags = a[3] as u32;
            let pkt = s.pop_packet(nb(flags))?;
            let n = pkt.len().min(a[2] as usize);
            if n > 0 { uaccess::copy_to_user(a[1], &pkt[..n])?; }
            if a[4] != 0 && a[5] != 0 {
                let mut sa = [0u8; 12];
                sa[..2].copy_from_slice(&(AF_NETLINK as u16).to_ne_bytes());
                let cap: u32 = uaccess::read(a[5])?;
                uaccess::copy_to_user(a[4], &sa[..(cap as usize).min(12)])?;
                uaccess::write(a[5], &12u32)?;
            }
            Ok(if flags & MSG_TRUNC != 0 { pkt.len() } else { n } as i64)
        }
        47 => { // recvmsg
            let flags = a[2] as u32;
            let h: [u64; 7] = uaccess::read(a[1])?;
            let mut iov = Iov::read(h[2], h[3] as usize)?;
            let pkt = s.pop_packet(nb(flags))?;
            let n = pkt.len().min(iov.len());
            if n > 0 { iov.put(0, &pkt[..n])?; }
            if h[0] != 0 {
                let mut sa = [0u8; 12];
                sa[..2].copy_from_slice(&(AF_NETLINK as u16).to_ne_bytes());
                let cap = (h[1] as u32 as usize).min(12);
                uaccess::copy_to_user(h[0], &sa[..cap])?;
                uaccess::write(a[1] + 8, &12u32)?;
            } else {
                uaccess::write(a[1] + 8, &0u32)?;
            }
            uaccess::write(a[1] + 40, &0u64)?;
            let mflags = if pkt.len() > n { MSG_TRUNC as i32 } else { 0 };
            uaccess::write(a[1] + 48, &mflags)?;
            Ok(if flags & MSG_TRUNC != 0 { pkt.len() } else { n } as i64)
        }
        _ => Err(EOPNOTSUPP),
    }
}

fn uevent(nr: u64, a: [u64; 6], f: &File, s: &Uevent) -> KResult<i64> {
    match nr {
        49 | 42 | 48 | 54 => Ok(0), // bind, connect, shutdown, setsockopt (filters, buffer sizes)
        51 | 52 => { // getsockname, getpeername: sockaddr_nl { AF_NETLINK, pid, groups }
            let mut sa = [0u8; 12];
            sa[..2].copy_from_slice(&(AF_NETLINK as u16).to_ne_bytes());
            if nr == 51 { sa[4..8].copy_from_slice(&(crate::task::current().proc.pid as u32).to_ne_bytes()); }
            let len: u32 = uaccess::read(a[2])?;
            uaccess::copy_to_user(a[1], &sa[..(len as usize).min(12)])?;
            uaccess::write(a[2], &12u32)?;
            Ok(0)
        }
        55 => { uaccess::write(a[3], &212_992i32)?; uaccess::write(a[4], &4u32)?; Ok(0) } // getsockopt
        44 | 46 => Err(EPERM),
        45 | 47 | 299 => {
            if f.nonblock() || a[3] as u32 & MSG_DONTWAIT != 0 { return Err(EAGAIN) }
            wait_until(&[&s.wq], None, || None::<()>)?;
            Err(EAGAIN)
        }
        _ => Err(EOPNOTSUPP),
    }
}

pub fn dispatch(nr: u64, a: [u64; 6]) -> KResult<i64> {
    let fd = a[0] as i32;
    if nr == 41 && a[0] == AF_NETLINK {
        let ty = a[1] as u32;
        let nonblock = if ty & SOCK_NONBLOCK != 0 { O_NONBLOCK } else { 0 };
        let node: Arc<dyn Inode> = match a[2] {
            0 => NetlinkRoute::new(), // NETLINK_ROUTE
            15 => Arc::new(Uevent { ino: crate::fs::alloc_ino(), wq: WaitQueue::new() }), // NETLINK_KOBJECT_UEVENT
            _ => return Err(EPROTONOSUPPORT),
        };
        let f = File::new(node, O_RDWR | nonblock, b"socket:[netlink]".to_vec())?;
        return Ok(current().fdt().lock().alloc(f, ty & SOCK_CLOEXEC != 0)? as i64);
    }
    if nr != 41 && nr != 53 {
        if let Ok(f) = crate::syscall::fs::file(fd) {
            if let Some(s) = f.inode.as_any().downcast_ref::<NetlinkRoute>() { return nl_route_dispatch(nr, a, &f, s) }
            if let Some(s) = f.inode.as_any().downcast_ref::<Uevent>() { return uevent(nr, a, &f, s) }
        }
    }
    if nr == 41 && (a[0] == crate::inet::AF_INET as u64 || a[0] == crate::inet::AF_INET6 as u64) {
        let ty = a[1] as u32;
        if ty & !(0xf | SOCK_NONBLOCK | SOCK_CLOEXEC) != 0 { return Err(EINVAL) }
        let s = crate::inet::socket(a[0] as u16, ty, a[2])?;
        return Ok(crate::inet::install_new(s, ty)? as i64);
    }
    if nr != 41 && nr != 53 {
        if let Ok(f) = crate::syscall::fs::file(fd) {
            if let Some(s) = f.inode.as_any().downcast_ref::<crate::inet::Sock>() { return crate::inet::dispatch(nr, a, &f, s) }
        }
    }
    if nr == 53 && (a[0] == crate::inet::AF_INET as u64 || a[0] == crate::inet::AF_INET6 as u64) { return Err(EOPNOTSUPP) }
    match nr {
        41 => { // socket
            let t = check_type(a[0], a[1] as u32)?;
            if a[2] != 0 { return Err(EPROTONOSUPPORT) }
            Ok(install(Socket::new(t), a[1] as u32)? as i64)
        }
        53 => { // socketpair
            let t = check_type(a[0], a[1] as u32)?;
            if a[2] != 0 { return Err(EPROTONOSUPPORT) }
            let (x, y) = (Socket::new(t), Socket::new(t));
            let c = my_cred();
            for (p, q) in [(&x, &y), (&y, &x)] {
                let mut i = p.inner.lock();
                i.st = St::Connected; i.peer = q.me.clone(); i.peercred = c;
            }
            uaccess::check(a[3], 8)?;
            let fx = install(x, a[1] as u32)?;
            let fy = match install(y, a[1] as u32) { Ok(v) => v, Err(e) => { let _ = current().fdt().lock().close(fx); return Err(e) } };
            uaccess::write(a[3], &[fx, fy])?;
            Ok(0)
        }
        49 => { let (_, s) = sock(fd)?; bind(&s, read_addr(a[1], a[2] as u32)?)?; Ok(0) }
        50 => { // listen
            let (_, s) = sock(fd)?;
            if !s.connection() { return Err(EOPNOTSUPP) }
            if s.inner.lock().addr.is_empty() { bind(&s, Addr::Unnamed)?; }
            let mut i = s.inner.lock();
            match i.st { St::Unconnected | St::Listening => {}, _ => return Err(EINVAL) }
            i.st = St::Listening;
            i.max_backlog = (a[1] as i32).clamp(1, 4096) as usize;
            i.peercred = my_cred();
            drop(i);
            s.wq.wake_all();
            Ok(0)
        }
        42 => { let (f, s) = sock(fd)?; connect(&s, read_addr(a[1], a[2] as u32)?, f.nonblock())?; Ok(0) }
        43 => accept(fd, a[1], a[2], 0),
        288 => accept(fd, a[1], a[2], a[3] as u32),
        44 => { // sendto
            let (f, s) = sock(fd)?;
            let to = if a[4] != 0 && a[5] != 0 {
                match read_addr(a[4], a[5] as u32)? {
                    Addr::Abstract(n) => Some(Key::Abs(n)),
                    x @ Addr::Path(_) => { let t = lookup(&s, &x)?; let k = t.inner.lock().key.clone(); Some(k.ok_or(ECONNREFUSED)?) }
                    Addr::Unnamed => return Err(EINVAL),
                }
            } else { None };
            let flags = a[3] as u32;
            let iov = Iov(alloc::vec![(a[1], a[2] as usize)]);
            Ok(s.send(&iov, Vec::new(), to, flags, f.nonblock() || flags & MSG_DONTWAIT != 0)? as i64)
        }
        45 => { // recvfrom
            let (f, s) = sock(fd)?;
            let flags = a[3] as u32;
            let mut iov = Iov(alloc::vec![(a[1], a[2] as usize)]);
            let r = s.recv(&mut iov, a[2] as usize, flags, f.nonblock() || flags & MSG_DONTWAIT != 0)?;
            if a[4] != 0 && a[5] != 0 {
                if r.from.is_empty() { uaccess::write(a[5], &0u32)?; } else { put_addr(a[4], a[5], &r.from)?; }
            }
            Ok(if flags & MSG_TRUNC != 0 && r.msg_len > 0 { r.msg_len } else { r.n } as i64)
        }
        46 => Ok(sendmsg(fd, a[1], a[2] as u32)? as i64),
        47 => Ok(recvmsg(fd, a[1], a[2] as u32)? as i64),
        307 => { // sendmmsg
            let mut n = 0;
            for k in 0..(a[2] as usize).min(1024) {
                let mh = a[1] + k as u64 * 64;
                match sendmsg(fd, mh, a[3] as u32) {
                    Ok(v) => { uaccess::write(mh + 56, &(v as u32))?; n += 1; }
                    Err(e) => return if n > 0 { Ok(n) } else { Err(e) },
                }
            }
            Ok(n)
        }
        299 => { // recvmmsg
            let mut n = 0;
            for k in 0..(a[2] as usize).min(1024) {
                let mh = a[1] + k as u64 * 64;
                let fl = if n > 0 { a[3] as u32 | MSG_DONTWAIT } else { a[3] as u32 };
                match recvmsg(fd, mh, fl) {
                    Ok(v) => { uaccess::write(mh + 56, &(v as u32))?; n += 1; }
                    Err(e) => return if n > 0 { Ok(n) } else { Err(e) },
                }
            }
            Ok(n)
        }
        48 => { // shutdown
            let (_, s) = sock(fd)?;
            let how = a[1];
            if how > 2 { return Err(EINVAL) }
            let peer = {
                let mut i = s.inner.lock();
                if s.connection() && i.st != St::Connected && i.st != St::Disconnected { return Err(ENOTCONN) }
                if how != 1 { i.shut_rd = true; }
                if how != 0 { i.shut_wr = true; }
                i.peer.upgrade()
            };
            if let Some(p) = peer {
                if how != 0 { p.inner.lock().peer_shut_wr = true; }
                p.wq.wake_all();
            }
            s.wq.wake_all();
            Ok(0)
        }
        51 => { // getsockname
            let (_, s) = sock(fd)?;
            let a1 = s.inner.lock().addr.clone();
            put_addr(a[1], a[2], if a1.is_empty() { &UNNAMED } else { &a1 })?;
            Ok(0)
        }
        52 => { // getpeername
            let (_, s) = sock(fd)?;
            let i = s.inner.lock();
            if i.st != St::Connected { return Err(ENOTCONN) }
            let p = i.peer.upgrade().ok_or(ENOTCONN)?;
            drop(i);
            let pa = p.inner.lock().addr.clone();
            put_addr(a[1], a[2], if pa.is_empty() { &UNNAMED } else { &pa })?;
            Ok(0)
        }
        54 => setsockopt(fd, a[1] as i32, a[2] as i32, a[3], a[4] as u32),
        55 => getsockopt(fd, a[1] as i32, a[2] as i32, a[3], a[4]),
        _ => Err(ENOSYS),
    }
}

fn read_timeval(addr: u64, len: u32) -> KResult<u64> {
    if len < 16 { return Err(EINVAL) }
    let t: [i64; 2] = uaccess::read(addr)?;
    if t[1] < 0 || t[1] >= 1_000_000 { return Err(EDOM) }
    Ok((t[0].max(0) as u64).saturating_mul(1_000_000_000).saturating_add(t[1] as u64 * 1000))
}

fn setsockopt(fd: i32, level: i32, opt: i32, val: u64, len: u32) -> KResult<i64> {
    let (_, s) = sock(fd)?;
    if level != SOL_SOCKET { return Err(EOPNOTSUPP) }
    let int = || -> KResult<i32> { if len < 4 { return Err(EINVAL) } uaccess::read::<i32>(val) };
    let mut i = s.inner.lock();
    match opt {
        16 => i.passcred = int()? != 0,                                     // SO_PASSCRED
        7 => i.sndbuf = (int()?.max(1152) as usize * 2).min(1 << 26),        // SO_SNDBUF
        8 => i.rcvbuf = (int()?.max(1152) as usize * 2).min(1 << 26),        // SO_RCVBUF
        32 | 33 => { int()?; }                                              // SO_SNDBUFFORCE / RCVBUFFORCE
        20 => { drop(i); let t = read_timeval(val, len)?; s.inner.lock().rcvtimeo = t; } // SO_RCVTIMEO
        21 => { drop(i); let t = read_timeval(val, len)?; s.inner.lock().sndtimeo = t; } // SO_SNDTIMEO
        2 | 9 | 13 | 15 | 34 | 42 => {}                                     // REUSEADDR, KEEPALIVE, LINGER, REUSEPORT, PASSSEC, PEEK_OFF
        _ => return Err(ENOPROTOOPT),
    }
    Ok(0)
}

fn getsockopt(fd: i32, level: i32, opt: i32, val: u64, lenp: u64) -> KResult<i64> {
    let (_, s) = sock(fd)?;
    if level != SOL_SOCKET { return Err(EOPNOTSUPP) }
    let cap: i32 = uaccess::read(lenp)?;
    if cap < 0 { return Err(EINVAL) }
    let mut i = s.inner.lock();
    let tv = |ns: u64| { let mut b = [0u8; 16]; b[..8].copy_from_slice(&((ns / 1_000_000_000) as i64).to_ne_bytes()); b[8..].copy_from_slice(&(((ns % 1_000_000_000) / 1000) as i64).to_ne_bytes()); b.to_vec() };
    let v: Vec<u8> = match opt {
        3 => (s.ty as i32).to_ne_bytes().to_vec(),                                   // SO_TYPE
        4 => { let e = i.err; i.err = 0; e.to_ne_bytes().to_vec() }                 // SO_ERROR
        7 => (i.sndbuf as i32).to_ne_bytes().to_vec(),
        8 => (i.rcvbuf as i32).to_ne_bytes().to_vec(),
        16 => (i.passcred as i32).to_ne_bytes().to_vec(),
        17 => { let c = translate_cred(i.peercred); let mut b = c.pid.to_ne_bytes().to_vec(); b.extend_from_slice(&c.uid.to_ne_bytes()); b.extend_from_slice(&c.gid.to_ne_bytes()); b } // SO_PEERCRED
        30 => ((i.st == St::Listening) as i32).to_ne_bytes().to_vec(),             // SO_ACCEPTCONN
        39 => 1i32.to_ne_bytes().to_vec(),                                           // SO_DOMAIN
        38 => 0i32.to_ne_bytes().to_vec(),                                           // SO_PROTOCOL
        20 => tv(i.rcvtimeo),
        21 => tv(i.sndtimeo),
        13 => alloc::vec![0u8; 8],                                                   // SO_LINGER
        2 | 9 | 15 => 0i32.to_ne_bytes().to_vec(),
        42 => (-1i32).to_ne_bytes().to_vec(),                                        // SO_PEEK_OFF
        _ => return Err(ENOPROTOOPT),
    };
    drop(i);
    let n = v.len().min(cap as usize);
    uaccess::copy_to_user(val, &v[..n])?;
    uaccess::write(lenp, &(n as i32))?;
    Ok(0)
}
