//! AF_NETLINK sockets: `NETLINK_KOBJECT_UEVENT` (kernel hotplug + udev multicast
//! with `SO_PASSCRED`/`SCM_CREDENTIALS`) and `NETLINK_ROUTE` (`RTM_GETLINK`,
//! `RTM_GETADDR`, `RTM_GETROUTE`).
use alloc::collections::VecDeque;
use alloc::format;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use crate::errno::*;
use crate::fs::{File, Inode, IoBuf, IoSrc, Stat, POLLIN, POLLOUT, POLLRDNORM};
use crate::mm::uaccess;
use crate::sync::SpinLock;
use crate::task::wait::{wait_until, WaitQueue};
use super::{In, Iov, Out, SrcIn, MSG_CTRUNC, MSG_DONTWAIT, MSG_PEEK, MSG_TRUNC};

const SOL_SOCKET: i32 = 1;
const SOL_NETLINK: i32 = 270;
const SCM_CREDENTIALS: i32 = 2;
const SO_TYPE: i32 = 3;
const SO_ERROR: i32 = 4;
const SO_PASSCRED: i32 = 16;
const SO_PROTOCOL: i32 = 38;
const SO_DOMAIN: i32 = 39;
const NETLINK_ADD_MEMBERSHIP: i32 = 1;
const NETLINK_DROP_MEMBERSHIP: i32 = 2;

const UEVENT_RX_CAP: usize = 512;

static UEVENT_SOCKS: SpinLock<Vec<Weak<Uevent>>> = SpinLock::new(Vec::new());
static UEVENT_SEQNUM: AtomicU64 = AtomicU64::new(0);
static NEXT_NL_PORT: AtomicU32 = AtomicU32::new(0x4000_0000);

#[derive(Clone)]
struct UeventMsg {
    src_pid: u32,
    src_groups: u32,
    cred: (i32, u32, u32), // (pid, uid, gid)
    data: Vec<u8>,
}

struct UeventState {
    pid: u32,
    groups: u32,
    passcred: bool,
    rx: VecDeque<UeventMsg>,
}

/// Real `NETLINK_KOBJECT_UEVENT` (`AF_NETLINK`, proto 15) multicast socket.
/// - Group 1 (`1 << 0`): kernel uevents emitted via `emit_kobject_uevent`.
/// - Group 2 (`1 << 1`): userspace udev rebroadcast (`sendmsg` from `udevd` to `libudev` monitors).
pub struct Uevent {
    pub ino: u64,
    pub wq: WaitQueue,
    st: SpinLock<UeventState>,
}

impl Uevent {
    pub fn new() -> Arc<Self> {
        let s = Arc::new(Self {
            ino: crate::fs::alloc_ino(),
            wq: WaitQueue::new(),
            st: SpinLock::new(UeventState {
                pid: 0,
                groups: 0,
                passcred: false,
                rx: VecDeque::new(),
            }),
        });
        let mut reg = UEVENT_SOCKS.lock();
        reg.retain(|w| w.strong_count() > 0);
        reg.push(Arc::downgrade(&s));
        s
    }

    fn alloc_port_id(&self, requested: u32) -> u32 {
        let candidate = if requested != 0 {
            requested
        } else {
            crate::task::current().proc.pid as u32
        };
        let socks: Vec<Arc<Uevent>> = UEVENT_SOCKS.lock().iter().filter_map(|w| w.upgrade()).collect();
        let taken = socks.iter().any(|other| other.ino != self.ino && other.st.lock().pid == candidate);
        if !taken && candidate != 0 {
            candidate
        } else {
            NEXT_NL_PORT.fetch_add(1, Ordering::Relaxed)
        }
    }

    fn push_msg(&self, msg: UeventMsg) {
        let mut st = self.st.lock();
        if st.rx.len() >= UEVENT_RX_CAP {
            st.rx.pop_front();
        }
        st.rx.push_back(msg);
        drop(st);
        self.wq.wake_all();
    }

    fn pop_msg(&self, nonblock: bool, peek: bool) -> KResult<UeventMsg> {
        wait_until(&[&self.wq], None, || {
            let mut st = self.st.lock();
            let msg = if peek { st.rx.front().cloned() } else { st.rx.pop_front() };
            if let Some(m) = msg {
                return Some(Ok(m));
            }
            if nonblock {
                return Some(Err(EAGAIN));
            }
            None
        })?
    }
}

impl Inode for Uevent {
    fn stat(&self) -> Stat { Stat { dev: 8, ino: self.ino, mode: 0o140777, nlink: 1, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _off: u64, buf: &mut IoBuf, f: Option<&File>) -> KResult<usize> {
        let nb = f.map(|x| x.nonblock()).unwrap_or(false);
        let msg = self.pop_msg(nb, false)?;
        let n = msg.data.len().min(buf.len());
        buf.put(0, &msg.data[..n])?;
        Ok(n)
    }
    fn poll(&self, _f: &File) -> u32 {
        let mut m = POLLOUT;
        if !self.st.lock().rx.is_empty() {
            m |= POLLIN | POLLRDNORM;
        }
        m
    }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn as_any(&self) -> &dyn Any { self }
}

/// Broadcast a Linux kernel `kobject_uevent` packet to all `NETLINK_KOBJECT_UEVENT`
/// listeners subscribed to group 1 (kernel events).
pub fn emit_kobject_uevent(action: &str, devpath: &str, subsystem: &str, kvs: &[(&str, &str)]) {
    let seq = UEVENT_SEQNUM.fetch_add(1, Ordering::Relaxed) + 1;
    let mut pkt = Vec::with_capacity(256);
    pkt.extend_from_slice(action.as_bytes());
    pkt.push(b'@');
    pkt.extend_from_slice(devpath.as_bytes());
    pkt.push(0);
    pkt.extend_from_slice(b"ACTION=");
    pkt.extend_from_slice(action.as_bytes());
    pkt.push(0);
    pkt.extend_from_slice(b"DEVPATH=");
    pkt.extend_from_slice(devpath.as_bytes());
    pkt.push(0);
    pkt.extend_from_slice(b"SUBSYSTEM=");
    pkt.extend_from_slice(subsystem.as_bytes());
    pkt.push(0);
    for &(k, v) in kvs {
        pkt.extend_from_slice(k.as_bytes());
        pkt.push(b'=');
        pkt.extend_from_slice(v.as_bytes());
        pkt.push(0);
    }
    let seq_s = format!("SEQNUM={seq}");
    pkt.extend_from_slice(seq_s.as_bytes());
    pkt.push(0);

    let targets: Vec<Arc<Uevent>> = {
        let mut reg = UEVENT_SOCKS.lock();
        reg.retain(|w| w.strong_count() > 0);
        reg.iter().filter_map(|w| w.upgrade()).collect()
    };
    let msg = UeventMsg {
        src_pid: 0,
        src_groups: 1,
        cred: (0, 0, 0),
        data: pkt,
    };
    for sock in targets {
        if (sock.st.lock().groups & 1) != 0 {
            sock.push_msg(msg.clone());
        }
    }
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
    pub fn new() -> Arc<Self> {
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

pub const AF_NETLINK: u64 = 16;

pub fn dispatch_route(nr: u64, a: [u64; 6], f: &File, s: &NetlinkRoute) -> KResult<i64> {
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

fn uevent_send(s: &Uevent, payload: Vec<u8>, dst_pid: u32, dst_groups: u32) -> KResult<i64> {
    let cur = crate::task::current();
    // Multicast udev rebroadcast requires root (CAP_NET_ADMIN).
    if dst_groups != 0 && cur.proc.keuid() != 0 {
        return Err(EPERM);
    }
    let src_pid = {
        let st = s.st.lock();
        if st.pid == 0 {
            drop(st);
            let p = s.alloc_port_id(0);
            s.st.lock().pid = p;
            p
        } else {
            st.pid
        }
    };
    let cred = (cur.proc.pid, cur.proc.keuid(), cur.proc.creds().egid);
    let len = payload.len() as i64;
    let targets: Vec<Arc<Uevent>> = {
        let mut reg = UEVENT_SOCKS.lock();
        reg.retain(|w| w.strong_count() > 0);
        reg.iter().filter_map(|w| w.upgrade()).collect()
    };
    let msg = UeventMsg {
        src_pid,
        src_groups: dst_groups,
        cred,
        data: payload,
    };
    for sock in targets {
        if sock.ino == s.ino {
            continue;
        }
        let deliver = {
            let st = sock.st.lock();
            if dst_groups != 0 {
                (st.groups & dst_groups) != 0
            } else if dst_pid != 0 {
                st.pid == dst_pid
            } else {
                false
            }
        };
        if deliver {
            sock.push_msg(msg.clone());
        }
    }
    Ok(len)
}

pub fn dispatch_uevent(nr: u64, a: [u64; 6], f: &File, s: &Uevent) -> KResult<i64> {
    let nb = |flags: u32| f.nonblock() || (flags & MSG_DONTWAIT) != 0;
    match nr {
        49 => { // bind(sockaddr_nl)
            if a[2] >= 12 {
                let mut sa = [0u8; 12];
                uaccess::copy_from_user(&mut sa, a[1])?;
                let req_pid = u32::from_ne_bytes([sa[4], sa[5], sa[6], sa[7]]);
                let groups = u32::from_ne_bytes([sa[8], sa[9], sa[10], sa[11]]);
                let assigned = s.alloc_port_id(req_pid);
                let mut st = s.st.lock();
                st.pid = assigned;
                st.groups = groups;
            }
            Ok(0)
        }
        42 | 48 => Ok(0), // connect, shutdown
        54 => { // setsockopt(fd, level, opt, val, len)
            let level = a[1] as i32;
            let opt = a[2] as i32;
            let val = a[3];
            let len = a[4] as u32;
            if level == SOL_SOCKET && opt == SO_PASSCRED && len >= 4 {
                let v: i32 = uaccess::read(val)?;
                s.st.lock().passcred = v != 0;
            } else if level == SOL_NETLINK && len >= 4 {
                let g: u32 = uaccess::read(val)?;
                if opt == NETLINK_ADD_MEMBERSHIP && (1..=32).contains(&g) {
                    s.st.lock().groups |= 1u32 << (g - 1);
                } else if opt == NETLINK_DROP_MEMBERSHIP && (1..=32).contains(&g) {
                    s.st.lock().groups &= !(1u32 << (g - 1));
                }
            }
            Ok(0)
        }
        51 | 52 => { // getsockname, getpeername: sockaddr_nl { AF_NETLINK, pid, groups }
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
        55 => { // getsockopt
            let level = a[1] as i32;
            let opt = a[2] as i32;
            let v: i32 = if level == SOL_SOCKET {
                match opt {
                    SO_PASSCRED => s.st.lock().passcred as i32,
                    SO_TYPE => 2,
                    SO_ERROR => 0,
                    SO_DOMAIN => AF_NETLINK as i32,
                    SO_PROTOCOL => 15,
                    _ => 212_992,
                }
            } else {
                0
            };
            uaccess::write(a[3], &v)?;
            uaccess::write(a[4], &4u32)?;
            Ok(0)
        }
        44 => { // sendto(fd, buf, len, flags, addr, addrlen)
            let len = (a[2] as usize).min(65536);
            let mut data = alloc::vec![0u8; len];
            if len > 0 { uaccess::copy_from_user(&mut data, a[1])?; }
            let (dst_pid, dst_groups) = if a[4] != 0 && a[5] >= 12 {
                let mut sa = [0u8; 12];
                uaccess::copy_from_user(&mut sa, a[4])?;
                (u32::from_ne_bytes([sa[4], sa[5], sa[6], sa[7]]), u32::from_ne_bytes([sa[8], sa[9], sa[10], sa[11]]))
            } else {
                (0, 0)
            };
            uevent_send(s, data, dst_pid, dst_groups)
        }
        46 => { // sendmsg(fd, msghdr, flags)
            let h: [u64; 7] = uaccess::read(a[1])?;
            let (dst_pid, dst_groups) = if h[0] != 0 && (h[1] as u32) >= 12 {
                let mut sa = [0u8; 12];
                uaccess::copy_from_user(&mut sa, h[0])?;
                (u32::from_ne_bytes([sa[4], sa[5], sa[6], sa[7]]), u32::from_ne_bytes([sa[8], sa[9], sa[10], sa[11]]))
            } else {
                (0, 0)
            };
            let iov = Iov::read(h[2], h[3] as usize)?;
            let mut data = Vec::with_capacity(iov.len().min(65536));
            for (ptr, l) in iov.0 {
                let take = l.min(65536usize.saturating_sub(data.len()));
                let cur = data.len();
                data.resize(cur + take, 0);
                if take > 0 { uaccess::copy_from_user(&mut data[cur..], ptr)?; }
            }
            uevent_send(s, data, dst_pid, dst_groups)
        }
        45 => { // recvfrom
            let flags = a[3] as u32;
            let msg = s.pop_msg(nb(flags), flags & MSG_PEEK != 0)?;
            let n = msg.data.len().min(a[2] as usize);
            if n > 0 { uaccess::copy_to_user(a[1], &msg.data[..n])?; }
            if a[4] != 0 && a[5] != 0 {
                let mut sa = [0u8; 12];
                sa[..2].copy_from_slice(&(AF_NETLINK as u16).to_ne_bytes());
                sa[4..8].copy_from_slice(&msg.src_pid.to_ne_bytes());
                sa[8..12].copy_from_slice(&msg.src_groups.to_ne_bytes());
                let cap: u32 = uaccess::read(a[5])?;
                uaccess::copy_to_user(a[4], &sa[..(cap as usize).min(12)])?;
                uaccess::write(a[5], &12u32)?;
            }
            Ok(if flags & MSG_TRUNC != 0 { msg.data.len() } else { n } as i64)
        }
        47 => { // recvmsg
            let flags = a[2] as u32;
            let h: [u64; 7] = uaccess::read(a[1])?;
            let mut iov = Iov::read(h[2], h[3] as usize)?;
            let msg = s.pop_msg(nb(flags), flags & MSG_PEEK != 0)?;
            let n = msg.data.len().min(iov.len());
            if n > 0 { iov.put(0, &msg.data[..n])?; }
            if h[0] != 0 {
                let mut sa = [0u8; 12];
                sa[..2].copy_from_slice(&(AF_NETLINK as u16).to_ne_bytes());
                sa[4..8].copy_from_slice(&msg.src_pid.to_ne_bytes());
                sa[8..12].copy_from_slice(&msg.src_groups.to_ne_bytes());
                let cap = (h[1] as u32 as usize).min(12);
                uaccess::copy_to_user(h[0], &sa[..cap])?;
                uaccess::write(a[1] + 8, &12u32)?;
            } else {
                uaccess::write(a[1] + 8, &0u32)?;
            }
            let mut mflags = if msg.data.len() > n { MSG_TRUNC } else { 0 };
            let ctl = h[4];
            let ctllen = h[5] as usize;
            let mut used = 0usize;
            if s.st.lock().passcred && ctl != 0 && ctllen > 0 {
                if ctllen >= 28 {
                    let mut cbuf = Vec::with_capacity(32);
                    cbuf.extend_from_slice(&28u64.to_ne_bytes());
                    cbuf.extend_from_slice(&SOL_SOCKET.to_ne_bytes());
                    cbuf.extend_from_slice(&SCM_CREDENTIALS.to_ne_bytes());
                    cbuf.extend_from_slice(&msg.cred.0.to_ne_bytes());
                    cbuf.extend_from_slice(&msg.cred.1.to_ne_bytes());
                    cbuf.extend_from_slice(&msg.cred.2.to_ne_bytes());
                    while cbuf.len() % 8 != 0 && cbuf.len() < ctllen {
                        cbuf.push(0);
                    }
                    uaccess::copy_to_user(ctl, &cbuf)?;
                    used = cbuf.len();
                } else {
                    mflags |= MSG_CTRUNC;
                }
            }
            uaccess::write(a[1] + 40, &(used as u64))?;
            uaccess::write(a[1] + 48, &(mflags as i32))?;
            Ok(if flags & MSG_TRUNC != 0 { msg.data.len() } else { n } as i64)
        }
        _ => Err(EOPNOTSUPP),
    }
}

