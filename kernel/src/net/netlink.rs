//! AF_NETLINK sockets: `NETLINK_KOBJECT_UEVENT` (libudev/wlroots) and
//! `NETLINK_ROUTE` (`RTM_GETLINK`, `RTM_GETADDR`, `RTM_GETROUTE`).
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use crate::errno::*;
use crate::fs::{File, Inode, IoBuf, IoSrc, Stat, POLLIN, POLLOUT, POLLRDNORM};
use crate::mm::uaccess;
use crate::sync::SpinLock;
use crate::task::wait::{wait_until, WaitQueue};
use super::{In, Iov, Out, SrcIn, MSG_DONTWAIT, MSG_TRUNC};

/// NETLINK_KOBJECT_UEVENT socket that never delivers: devices are fixed at
/// boot, so there are no hotplug events, but libudev's monitor (wlroots,
/// libinput) needs one it can bind, filter and poll.
pub struct Uevent { pub ino: u64, pub wq: WaitQueue }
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

pub fn dispatch_uevent(nr: u64, a: [u64; 6], f: &File, s: &Uevent) -> KResult<i64> {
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

