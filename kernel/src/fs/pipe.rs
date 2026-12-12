//! Pipes and FIFOs.
#![deny(unsafe_code)]
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use crate::errno::*;
use crate::sync::{RawSpinLock, SpinLock};
use crate::task::{self, signal, wait::{wait_until, WaitQueue}};
use super::*;
use super::tmpfs::Meta;

pub const PIPE_BUF: usize = 4096;

struct PipeState {
    /// Flat ring buffer (lazily allocated to `cap` bytes on first write) so
    /// user copies transfer directly in 1–2 contiguous slices without a 4 KiB
    /// stack bounce buffer.
    buf: Vec<u8>,
    head: usize,
    len: usize,
    cap: usize,
    head_pos: u64,
    tail_pos: u64,
    readers: u32,
    writers: u32,
    ever_writer: bool,
    reader_opens: u64,
    writer_opens: u64,
}

impl PipeState {
    fn new() -> Self {
        Self {
            buf: Vec::new(), head: 0, len: 0, cap: 65536,
            head_pos: 0, tail_pos: 0, readers: 0, writers: 0,
            ever_writer: false, reader_opens: 0, writer_opens: 0,
        }
    }
    #[inline]
    fn ensure_buf(&mut self) {
        if self.buf.len() < self.cap {
            let mut nb = alloc::vec![0u8; self.cap];
            if self.len > 0 {
                let (a, b) = self.read_slices(self.len);
                nb[..a.len()].copy_from_slice(a);
                nb[a.len()..a.len() + b.len()].copy_from_slice(b);
            }
            self.buf = nb;
            self.head = 0;
        }
    }
    #[inline]
    fn read_slices(&self, n: usize) -> (&[u8], &[u8]) {
        let cap = self.buf.len();
        if n == 0 || cap == 0 { return (&[], &[]) }
        let first = n.min(cap - self.head);
        let a = &self.buf[self.head..self.head + first];
        let b = if n > first { &self.buf[..n - first] } else { &[] };
        (a, b)
    }
    #[inline]
    fn advance_read(&mut self, n: usize) {
        self.len -= n;
        if self.len == 0 {
            self.head = 0;
            self.head_pos = 0;
            self.tail_pos = 0;
        } else {
            let cap = self.buf.len();
            self.head = (self.head + n) % cap;
            self.head_pos += n as u64;
        }
    }
    #[inline]
    fn write_from_slice(&mut self, data: &[u8]) {
        if data.is_empty() { return }
        self.ensure_buf();
        let cap = self.buf.len();
        let tail = (self.head + self.len) % cap;
        let first = data.len().min(cap - tail);
        self.buf[tail..tail + first].copy_from_slice(&data[..first]);
        if data.len() > first {
            self.buf[..data.len() - first].copy_from_slice(&data[first..]);
        }
        self.len += data.len();
        self.tail_pos += data.len() as u64;
    }
    /// Available writable bytes in Linux's 4 KiB page-slot ring model:
    /// a slot is only freed when its entire 4 KiB page has been read, or when
    /// the pipe becomes completely empty.
    #[inline]
    fn write_space(&self) -> usize {
        if self.len == 0 { return self.cap }
        let slots = (self.cap / 4096).max(1) as u64;
        let limit = (self.head_pos / 4096 + slots) * 4096;
        limit.saturating_sub(self.tail_pos).min((self.cap - self.len) as u64) as usize
    }
}

pub struct Pipe { st: RawSpinLock<PipeState>, wq: WaitQueue, ino: u64, is_fifo: bool }

impl Pipe {
    pub fn new() -> Arc<Pipe> {
        Arc::new(Pipe { st: RawSpinLock::new(PipeState::new()), wq: WaitQueue::new(), ino: alloc_ino(), is_fifo: false })
    }
    pub fn new_fifo() -> Arc<Pipe> {
        Arc::new(Pipe { st: RawSpinLock::new(PipeState::new()), wq: WaitQueue::new(), ino: alloc_ino(), is_fifo: true })
    }
    fn do_read(&self, buf: &mut IoBuf, nonblock: bool) -> KResult<usize> {
        let want = buf.len();
        if want == 0 { return Ok(0) }
        // Fast single-copy path for resident user buffers (no 4 KiB bounce copy).
        if let IoBuf::U(uaddr, _) = *buf {
            uaccess::check(uaddr, want)?;
            loop {
                let res = {
                    let mut s = self.st.lock();
                    if s.len > 0 {
                        let n = want.min(s.len);
                        let (a, b) = s.read_slices(n);
                        let ok = uaccess::copy_to_user_nofault(uaddr, a)
                            && (b.is_empty() || uaccess::copy_to_user_nofault(uaddr + a.len() as u64, b));
                        if ok {
                            s.advance_read(n);
                            Some(Ok(n))
                        } else {
                            None // user buffer not resident -> fall back to demand-paging path
                        }
                    } else if s.writers == 0 {
                        Some(Ok(0))
                    } else if nonblock {
                        Some(Err(EAGAIN))
                    } else {
                        Some(Err(Errno(0))) // need to wait
                    }
                };
                match res {
                    Some(Ok(n)) => { if n > 0 { self.wq.wake_all(); } return Ok(n); }
                    Some(Err(Errno(0))) => {
                        let avail = wait_until(&[&self.wq], None, || {
                            let s = self.st.lock();
                            if s.len > 0 { return Some(Ok(s.len)) }
                            if s.writers == 0 { return Some(Ok(0)) }
                            if nonblock { return Some(Err(EAGAIN)) }
                            None
                        })??;
                        if avail == 0 { return Ok(0) }
                    }
                    Some(Err(e)) => return Err(e),
                    None => break, // faulted on nofault copy -> use bounce buffer below
                }
            }
        }
        // General / demand-paging fallback (kernel buffers or unmapped user buffers)
        let avail = wait_until(&[&self.wq], None, || {
            let s = self.st.lock();
            if s.len > 0 { return Some(Ok(s.len)) }
            if s.writers == 0 { return Some(Ok(0)) }
            if nonblock { return Some(Err(EAGAIN)) }
            None
        })??;
        if avail == 0 { return Ok(0) }
        let mut tmp_storage = [0u8; 4096];
        let tmp = &mut tmp_storage;
        let mut done = 0;
        while done < want {
            let n = {
                let mut s = self.st.lock();
                let n = (want - done).min(s.len).min(tmp.len());
                if n == 0 { break }
                let (a, b) = s.read_slices(n);
                tmp[..a.len()].copy_from_slice(a);
                if !b.is_empty() { tmp[a.len()..n].copy_from_slice(b); }
                s.advance_read(n);
                n
            };
            if let Err(e) = buf.put(done, &tmp[..n]) { self.wq.wake_all(); return if done > 0 { Ok(done) } else { Err(e) } }
            done += n;
        }
        self.wq.wake_all();
        Ok(done)
    }
    fn do_write(&self, src: &IoSrc, nonblock: bool) -> KResult<usize> {
        let total = src.len();
        let mut done = 0;
        // Fast single-copy path for resident user buffers (no 4 KiB bounce copy).
        if let IoSrc::U(uaddr, _) = *src {
            uaccess::check(uaddr, total)?;
            while done < total {
                let rem = total - done;
                let atomic = rem <= PIPE_BUF;
                let need = if atomic { rem } else if nonblock { PIPE_BUF } else { 1 };
                let step = {
                    let mut s = self.st.lock();
                    if s.readers == 0 {
                        Some(Err(EPIPE))
                    } else {
                        let space = s.write_space();
                        let need = need.min(s.cap);
                        if space >= need {
                            let n = rem.min(space);
                            s.ensure_buf();
                            let cap = s.buf.len();
                            let tail = (s.head + s.len) % cap;
                            let first = n.min(cap - tail);
                            let ok = uaccess::copy_from_user_nofault(&mut s.buf[tail..tail + first], uaddr + done as u64)
                                && (n == first || uaccess::copy_from_user_nofault(&mut s.buf[..n - first], uaddr + (done + first) as u64));
                            if ok {
                                s.len += n;
                                s.tail_pos += n as u64;
                                Some(Ok(n))
                            } else {
                                None // unmapped user page -> fall back below
                            }
                        } else if nonblock {
                            Some(Err(EAGAIN))
                        } else {
                            Some(Err(Errno(0))) // wait for space
                        }
                    }
                };
                match step {
                    Some(Ok(n)) => {
                        done += n;
                        self.wq.wake_all();
                    }
                    Some(Err(EPIPE)) => {
                        signal::send_task(&task::current_arc(), signal::SIGPIPE, None);
                        return if done > 0 { Ok(done) } else { Err(EPIPE) };
                    }
                    Some(Err(Errno(0))) => {
                        let r: KResult<KResult<usize>> = wait_until(&[&self.wq], None, || {
                            let s = self.st.lock();
                            if s.readers == 0 { return Some(Err(EPIPE)) }
                            let space = s.write_space();
                            if space >= need.min(s.cap) { return Some(Ok(space)) }
                            None
                        });
                        match r {
                            Ok(Ok(_)) => {}
                            Ok(Err(EPIPE)) | Err(EPIPE) => {
                                signal::send_task(&task::current_arc(), signal::SIGPIPE, None);
                                return if done > 0 { Ok(done) } else { Err(EPIPE) };
                            }
                            Ok(Err(e)) | Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
                        }
                    }
                    Some(Err(e)) => return if done > 0 { Ok(done) } else { Err(e) },
                    None => break, // faulted -> fall back to bounce buffer below
                }
            }
            if done == total { return Ok(done) }
        }
        let mut tmp_storage = [0u8; 4096];
        let tmp = &mut tmp_storage;
        while done < total {
            let atomic = total - done <= PIPE_BUF;
            let r: KResult<KResult<usize>> = wait_until(&[&self.wq], None, || {
                let s = self.st.lock();
                if s.readers == 0 { return Some(Err(EPIPE)) }
                let space = s.write_space();
                let need = if atomic { total - done } else if nonblock { PIPE_BUF.min(s.cap) } else { 1 };
                if space >= need { return Some(Ok(space)) }
                if nonblock { return Some(Err(EAGAIN)) }
                None
            });
            let space = match r {
                Ok(Ok(s)) => s,
                Ok(Err(EPIPE)) | Err(EPIPE) => {
                    signal::send_task(&task::current_arc(), signal::SIGPIPE, None);
                    return if done > 0 { Ok(done) } else { Err(EPIPE) };
                }
                Ok(Err(e)) | Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
            };
            let n = (total - done).min(space).min(tmp.len());
            src.get(done, &mut tmp[..n])?;
            {
                let mut s = self.st.lock();
                if s.readers == 0 { continue }
                let n2 = n.min(s.write_space());
                s.write_from_slice(&tmp[..n2]);
                done += n2;
            }
            self.wq.wake_all();
        }
        Ok(done)
    }
    fn mask(&self) -> u32 {
        let s = self.st.lock();
        let mut m = 0;
        if s.len > 0 { m |= POLLIN | POLLRDNORM; }
        if s.writers == 0 && s.ever_writer { m |= POLLHUP; }
        if s.write_space() > 0 && s.readers > 0 { m |= POLLOUT | POLLWRNORM; }
        if s.readers == 0 { m |= POLLERR | POLLOUT | POLLWRNORM; }
        m
    }
    pub fn set_cap(&self, cap: usize) -> usize {
        let mut s = self.st.lock();
        let nc = cap.max(4096).max(s.len);
        if nc != s.cap {
            s.cap = nc;
            if !s.buf.is_empty() && s.buf.len() != nc {
                let mut nb = alloc::vec![0u8; nc];
                if s.len > 0 {
                    let (a, b) = s.read_slices(s.len);
                    nb[..a.len()].copy_from_slice(a);
                    nb[a.len()..a.len() + b.len()].copy_from_slice(b);
                }
                s.buf = nb;
                s.head = 0;
            }
        }
        s.cap
    }
    pub fn cap(&self) -> usize { self.st.lock().cap }
    fn open(&self, flags: u32) -> KResult<()> {
        let acc = flags & O_ACCMODE;
        let nb = flags & O_NONBLOCK != 0;
        let mut s = self.st.lock();
        match acc {
            O_RDONLY => {
                s.readers += 1;
                s.reader_opens += 1;
                let w0 = s.writer_opens;
                let wait = self.is_fifo && !nb && s.writers == 0;
                drop(s);
                self.wq.wake_all();
                if wait {
                    if let Err(e) = wait_until(&[&self.wq], None, || {
                        let st = self.st.lock();
                        if st.writers > 0 || st.writer_opens != w0 { Some(()) } else { None }
                    }) {
                        self.st.lock().readers -= 1;
                        self.wq.wake_all();
                        return Err(e);
                    }
                }
                Ok(())
            }
            O_WRONLY => {
                if nb && s.readers == 0 && self.is_fifo { return Err(ENXIO) }
                s.writers += 1;
                s.writer_opens += 1;
                s.ever_writer = true;
                let r0 = s.reader_opens;
                let wait = self.is_fifo && !nb && s.readers == 0;
                drop(s);
                self.wq.wake_all();
                if wait {
                    if let Err(e) = wait_until(&[&self.wq], None, || {
                        let st = self.st.lock();
                        if st.readers > 0 || st.reader_opens != r0 { Some(()) } else { None }
                    }) {
                        self.st.lock().writers -= 1;
                        self.wq.wake_all();
                        return Err(e);
                    }
                }
                Ok(())
            }
            _ => {
                s.readers += 1;
                s.writers += 1;
                s.reader_opens += 1;
                s.writer_opens += 1;
                s.ever_writer = true;
                drop(s);
                self.wq.wake_all();
                Ok(())
            }
        }
    }
    fn close(&self, flags: u32) {
        {
            let mut s = self.st.lock();
            match flags & O_ACCMODE { O_RDONLY => s.readers -= 1, O_WRONLY => s.writers -= 1, _ => { s.readers -= 1; s.writers -= 1; } }
        }
        self.wq.wake_all();
    }
}

impl Inode for Pipe {
    fn stat(&self) -> Stat { Stat { dev: 9, ino: self.ino, mode: S_IFIFO | 0o600, nlink: 1, blksize: 4096, ..Default::default() } }
    fn seekable(&self) -> bool { false }
    fn read_at(&self, _o: u64, buf: &mut IoBuf, f: Option<&File>) -> KResult<usize> { self.do_read(buf, f.map(|f| f.nonblock()).unwrap_or(false)) }
    fn write_at(&self, _o: u64, src: &IoSrc, f: Option<&File>) -> KResult<usize> { self.do_write(src, f.map(|f| f.nonblock()).unwrap_or(false)) }
    fn poll(&self, _f: &File) -> u32 { self.mask() }
    fn wait_queue(&self) -> Option<&WaitQueue> { Some(&self.wq) }
    fn on_open(&self, flags: u32) -> KResult<()> { self.open(flags) }
    fn on_close(&self, flags: u32) { self.close(flags) }
    fn ioctl(&self, _f: &File, cmd: u32, arg: u64) -> KResult<i64> {
        if cmd == 0x541B { let n = self.st.lock().len as i32; crate::mm::uaccess::write(arg, &n)?; return Ok(0) }
        Err(ENOTTY)
    }
    fn as_any(&self) -> &dyn Any { self }
    fn fs_magic(&self) -> u64 { 0x50495045 }
}

/// Named pipe in tmpfs.
pub struct Fifo { meta: SpinLock<Meta>, pipe: Arc<Pipe> }
impl Fifo { pub fn new(mode: u32) -> Arc<dyn Inode> { Arc::new(Fifo { meta: SpinLock::new(Meta::new(S_IFIFO | (mode & 0o7777))), pipe: Pipe::new_fifo() }) } }
impl Inode for Fifo {
    fn stat(&self) -> Stat { let m = self.meta.lock(); Stat { dev: 1, ino: m.ino, mode: m.mode, nlink: m.nlink, uid: m.uid, gid: m.gid, blksize: 4096, atime: m.atime, mtime: m.mtime, ctime: m.ctime, ..Default::default() } }
    fn open_target(self: Arc<Self>) -> Option<KResult<Arc<dyn Inode>>> { Some(Ok(self.pipe.clone())) }
    fn set_mode(&self, mode: u32) -> KResult<()> { let mut m = self.meta.lock(); m.mode = (m.mode & S_IFMT) | (mode & 0o7777); Ok(()) }
    fn as_any(&self) -> &dyn Any { self }
}
