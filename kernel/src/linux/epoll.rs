//! epoll and eventfd, the two things tokio's reactor is built from.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use spin::Mutex;

use super::errno::{Errno, SysResult};
use super::io::file;
use super::time::{Timespec, from_timespec};
use super::uaccess;
use crate::fs::file::{File, O_NONBLOCK, O_RDWR, Ready};
use crate::fs::{self, FsResult, Kind, OpenFile};
use crate::task::{Wakeup, current_process};

const EPOLLIN: u32 = 0x001;
const EPOLLPRI: u32 = 0x002;
const EPOLLOUT: u32 = 0x004;
const EPOLLERR: u32 = 0x008;
const EPOLLHUP: u32 = 0x010;
const EPOLLRDNORM: u32 = 0x040;
const EPOLLWRNORM: u32 = 0x100;
const EPOLLRDHUP: u32 = 0x2000;
const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;

const EPOLL_CTL_ADD: u64 = 1;
const EPOLL_CTL_DEL: u64 = 2;
const EPOLL_CTL_MOD: u64 = 3;
const O_CLOEXEC: u64 = 0o2000000;

struct Interest {
    // weak: closing the last fd of a file must actually close it, like linux drops the
    // registration when the file description goes away
    file: Weak<OpenFile>,
    events: u32,
    data: u64,
    /// Bits seen on the previous scan and the file's event count then, for EPOLLET.
    last_bits: u32,
    last_count: u64,
    disarmed: bool,
}

pub struct Epoll {
    interests: Mutex<BTreeMap<i32, Interest>>,
}

impl File for Epoll {
    fn kind(&self) -> Kind {
        Kind::File
    }

    fn ready(&self) -> Ready {
        // an epoll fd inside another epoll or poll: readable if anything inside is
        let any = self.interests.lock().values().any(|i| {
            i.file.upgrade().is_some_and(|f| bits(f.file.ready(), i.events) != 0)
        });
        Ready { read: any, ..Ready::default() }
    }

    fn as_epoll(&self) -> Option<&Epoll> {
        Some(self)
    }
}

fn bits(r: Ready, events: u32) -> u32 {
    let mut out = 0;
    if r.read {
        out |= events & (EPOLLIN | EPOLLRDNORM | EPOLLPRI);
    }
    if r.write {
        out |= events & (EPOLLOUT | EPOLLWRNORM);
    }
    if r.hangup {
        out |= EPOLLHUP | (events & EPOLLRDHUP);
        // a hung up socket is readable too (read returns 0), and that's how most code notices
        out |= events & EPOLLIN;
    }
    if r.error {
        out |= EPOLLERR;
    }
    out
}

pub fn epoll_create1(flags: u64) -> SysResult {
    let ep: Arc<dyn File> = Arc::new(Epoll { interests: Mutex::new(BTreeMap::new()) });
    let p = current_process().ok_or(Errno::ESRCH)?;
    let fd = p.files.lock().insert(OpenFile::new(ep, O_RDWR), flags & O_CLOEXEC != 0)?;
    Ok(fd as u64)
}

fn epoll_of(of: &OpenFile) -> Result<&Epoll, Errno> {
    of.file.as_epoll().ok_or(Errno::EINVAL)
}

pub fn epoll_ctl(epfd: u64, op: u64, fd: u64, event: u64) -> SysResult {
    let epf = file(epfd)?;
    let ep = epoll_of(&epf)?;
    if epfd == fd {
        return Err(Errno::EINVAL);
    }
    let target = file(fd)?;
    let fd = fd as i32;
    let mut map = ep.interests.lock();
    match op {
        EPOLL_CTL_ADD | EPOLL_CTL_MOD => {
            let raw: [u8; 12] = uaccess::read(event)?;
            let events = u32::from_le_bytes(raw[..4].try_into().unwrap());
            let data = u64::from_le_bytes(raw[4..].try_into().unwrap());
            let exists = map.contains_key(&fd);
            if op == EPOLL_CTL_ADD && exists {
                return Err(Errno::EEXIST);
            }
            if op == EPOLL_CTL_MOD && !exists {
                return Err(Errno::ENOENT);
            }
            map.insert(
                fd,
                Interest {
                    file: Arc::downgrade(&target),
                    events,
                    data,
                    last_bits: 0,
                    last_count: target.file.event_count().wrapping_sub(1),
                    disarmed: false,
                },
            );
            Ok(0)
        }
        EPOLL_CTL_DEL => map.remove(&fd).map(|_| 0).ok_or(Errno::ENOENT),
        _ => Err(Errno::EINVAL),
    }
}

/// One pass over the interest list. Returns (events, data) pairs ready to report.
fn scan(ep: &Epoll, max: usize) -> Vec<(u32, u64)> {
    let mut out = Vec::new();
    let mut map = ep.interests.lock();
    map.retain(|_, i| i.file.strong_count() > 0);
    for i in map.values_mut() {
        if out.len() >= max {
            break;
        }
        if i.disarmed {
            continue;
        }
        let Some(f) = i.file.upgrade() else { continue };
        let now = bits(f.file.ready(), i.events);
        let count = f.file.event_count();
        let report = if i.events & EPOLLET != 0 {
            // edge: newly set bits, or something happened since we last looked while still set
            now != 0 && (now & !i.last_bits != 0 || count != i.last_count)
        } else {
            now != 0
        };
        i.last_bits = now;
        i.last_count = count;
        if report {
            out.push((now, i.data));
            if i.events & EPOLLONESHOT != 0 {
                i.disarmed = true;
            }
        }
    }
    out
}

fn wait(epfd: u64, events: u64, max: u64, timeout_ns: Option<u64>) -> SysResult {
    if max == 0 || max > 65536 {
        return Err(Errno::EINVAL);
    }
    let epf = file(epfd)?;
    let ep = epoll_of(&epf)?;
    let deadline = timeout_ns.map(|t| crate::arch::apic::monotonic_ns().saturating_add(t));
    loop {
        // give the network a nudge first, a reply may already be sitting in the card
        crate::net::poll();
        let ready = scan(ep, max as usize);
        if !ready.is_empty() {
            let mut raw = Vec::with_capacity(ready.len() * 12);
            for (ev, data) in &ready {
                raw.extend_from_slice(&ev.to_le_bytes());
                raw.extend_from_slice(&data.to_le_bytes());
            }
            uaccess::write_bytes(events, &raw)?;
            return Ok(ready.len() as u64);
        }
        if deadline.is_some_and(|d| crate::arch::apic::monotonic_ns() >= d) {
            return Ok(0);
        }
        if fs::io_wait(deadline) == Wakeup::TimedOut {
            continue;
        }
    }
}

fn ms_timeout(timeout: u64) -> Option<u64> {
    let t = timeout as i32;
    if t < 0 { None } else { Some(t as u64 * 1_000_000) }
}

pub fn epoll_wait(epfd: u64, events: u64, max: u64, timeout: u64) -> SysResult {
    wait(epfd, events, max, ms_timeout(timeout))
}

/// epoll_pwait2 takes a timespec instead of milliseconds. The signal mask is ignored (no signals).
pub fn epoll_pwait2(epfd: u64, events: u64, max: u64, ts: u64) -> SysResult {
    let timeout = if ts == 0 { None } else { Some(from_timespec(uaccess::read::<Timespec>(ts)?)?) };
    wait(epfd, events, max, timeout)
}

const EFD_SEMAPHORE: u64 = 1;

pub struct EventFd {
    count: Mutex<u64>,
    semaphore: bool,
    events: AtomicU64,
}

impl File for EventFd {
    fn read(&self, buf: &mut [u8], nonblock: bool) -> FsResult<usize> {
        if buf.len() < 8 {
            return Err(Errno::EINVAL);
        }
        loop {
            {
                let mut c = self.count.lock();
                if *c > 0 {
                    let v = if self.semaphore { 1 } else { *c };
                    *c -= v;
                    buf[..8].copy_from_slice(&v.to_le_bytes());
                    self.events.fetch_add(1, Ordering::Relaxed);
                    drop(c);
                    fs::io_notify();
                    return Ok(8);
                }
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            fs::io_wait(None);
        }
    }

    fn write(&self, data: &[u8], nonblock: bool) -> FsResult<usize> {
        let v = u64::from_le_bytes(data.get(..8).ok_or(Errno::EINVAL)?.try_into().unwrap());
        if v == u64::MAX {
            return Err(Errno::EINVAL);
        }
        loop {
            {
                let mut c = self.count.lock();
                if let Some(n) = c.checked_add(v).filter(|&n| n < u64::MAX) {
                    *c = n;
                    self.events.fetch_add(1, Ordering::Relaxed);
                    drop(c);
                    fs::io_notify();
                    return Ok(8);
                }
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            fs::io_wait(None);
        }
    }

    fn kind(&self) -> Kind {
        Kind::File
    }

    fn ready(&self) -> Ready {
        let c = *self.count.lock();
        Ready { read: c > 0, write: c < u64::MAX - 1, ..Ready::default() }
    }

    fn event_count(&self) -> u64 {
        self.events.load(Ordering::Relaxed)
    }
}

pub fn eventfd2(init: u64, flags: u64) -> SysResult {
    let f: Arc<dyn File> = Arc::new(EventFd {
        count: Mutex::new(init as u32 as u64),
        semaphore: flags & EFD_SEMAPHORE != 0,
        events: AtomicU64::new(0),
    });
    let status = O_RDWR | (flags as u32 & O_NONBLOCK);
    let p = current_process().ok_or(Errno::ESRCH)?;
    let fd = p.files.lock().insert(OpenFile::new(f, status), flags & O_CLOEXEC != 0)?;
    Ok(fd as u64)
}
