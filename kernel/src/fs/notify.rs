//! inotify: watches on paths, fed by the syscalls that change the tree and by writes through
//! open files. Paths are the canonical absolute ones, so a watch on /data/plugins sees changes
//! made through any route to it. Moves come out as a MOVED_FROM/MOVED_TO pair sharing a cookie.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use spin::Mutex;

use super::file::{File, Ready};
use super::{FsResult, Kind, io_notify, io_wait};
use crate::linux::errno::Errno;

pub const IN_MODIFY: u32 = 0x2;
pub const IN_CLOSE_WRITE: u32 = 0x8;
pub const IN_MOVED_FROM: u32 = 0x40;
pub const IN_MOVED_TO: u32 = 0x80;
pub const IN_CREATE: u32 = 0x100;
pub const IN_DELETE: u32 = 0x200;
pub const IN_DELETE_SELF: u32 = 0x400;
pub const IN_IGNORED: u32 = 0x8000;
pub const IN_ISDIR: u32 = 0x4000_0000;
const IN_Q_OVERFLOW: u32 = 0x4000;

/// Queue limit per instance, same default as Linux's max_queued_events.
const QUEUE_MAX: usize = 16384;

struct Watch {
    wd: i32,
    path: String,
    mask: u32,
    owner: Weak<Queue>,
}

static WATCHES: Mutex<Vec<Watch>> = Mutex::new(Vec::new());
/// How many watches exist at all; writes skip the lock entirely while it's 0.
static WATCH_COUNT: AtomicUsize = AtomicUsize::new(0);
static NEXT_WD: AtomicI32 = AtomicI32::new(1);
static NEXT_COOKIE: AtomicU32 = AtomicU32::new(1);

/// One inotify instance, what the fd points at. Watches only hold a weak ref to its queue, so
/// closing the fd is enough to make them go away.
pub struct Inotify {
    q: Arc<Queue>,
}

struct Queue {
    queue: Mutex<VecDeque<Vec<u8>>>,
    events: AtomicU64,
}

impl Inotify {
    pub fn new() -> Self {
        Self { q: Arc::new(Queue { queue: Mutex::new(VecDeque::new()), events: AtomicU64::new(0) }) }
    }

    /// Watches `path`, or updates the mask of an existing watch on it (or ORs into it, for
    /// IN_MASK_ADD). Returns the descriptor.
    pub fn add_watch(&self, path: String, mask: u32, add: bool) -> i32 {
        let me = Arc::as_ptr(&self.q);
        let mut all = WATCHES.lock();
        if let Some(w) = all.iter_mut().find(|w| w.path == path && w.owner.as_ptr() == me) {
            w.mask = if add { w.mask | mask } else { mask };
            return w.wd;
        }
        let wd = NEXT_WD.fetch_add(1, Ordering::Relaxed);
        all.push(Watch { wd, path, mask, owner: Arc::downgrade(&self.q) });
        WATCH_COUNT.store(all.len(), Ordering::Relaxed);
        wd
    }

    pub fn rm_watch(&self, wd: i32) -> Result<(), Errno> {
        let me = Arc::as_ptr(&self.q);
        let mut all = WATCHES.lock();
        let i = all.iter().position(|w| w.wd == wd && w.owner.as_ptr() == me).ok_or(Errno::EINVAL)?;
        all.remove(i);
        WATCH_COUNT.store(all.len(), Ordering::Relaxed);
        drop(all);
        self.q.push(wd, IN_IGNORED, 0, "");
        io_notify();
        Ok(())
    }
}

impl Queue {
    fn push(&self, wd: i32, mask: u32, cookie: u32, name: &str) {
        // struct inotify_event, the name NUL padded to a multiple of 4
        let len = if name.is_empty() { 0 } else { (name.len() + 1).next_multiple_of(4) };
        let mut e = Vec::with_capacity(16 + len);
        e.extend_from_slice(&wd.to_le_bytes());
        e.extend_from_slice(&mask.to_le_bytes());
        e.extend_from_slice(&cookie.to_le_bytes());
        e.extend_from_slice(&(len as u32).to_le_bytes());
        e.extend_from_slice(name.as_bytes());
        e.resize(16 + len, 0);
        let mut q = self.queue.lock();
        if q.len() >= QUEUE_MAX {
            if q.back().is_some_and(|b| b[4..8] != IN_Q_OVERFLOW.to_le_bytes()) {
                let mut o = alloc::vec![0u8; 16];
                o[..4].copy_from_slice(&(-1i32).to_le_bytes());
                o[4..8].copy_from_slice(&IN_Q_OVERFLOW.to_le_bytes());
                q.push_back(o);
            }
            return;
        }
        q.push_back(e);
        drop(q);
        self.events.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for Inotify {
    fn drop(&mut self) {
        let me = Arc::as_ptr(&self.q);
        let mut all = WATCHES.lock();
        all.retain(|w| w.owner.as_ptr() != me);
        WATCH_COUNT.store(all.len(), Ordering::Relaxed);
    }
}

impl File for Inotify {
    fn read(&self, buf: &mut [u8], nonblock: bool) -> FsResult<usize> {
        loop {
            {
                let mut q = self.q.queue.lock();
                if let Some(first) = q.front() {
                    if first.len() > buf.len() {
                        return Err(Errno::EINVAL);
                    }
                    let mut n = 0;
                    while let Some(e) = q.front() {
                        if n + e.len() > buf.len() {
                            break;
                        }
                        buf[n..n + e.len()].copy_from_slice(e);
                        n += e.len();
                        q.pop_front();
                    }
                    return Ok(n);
                }
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            io_wait(None);
        }
    }

    fn kind(&self) -> Kind {
        Kind::File
    }

    fn ready(&self) -> Ready {
        Ready { read: !self.q.queue.lock().is_empty(), ..Ready::default() }
    }

    fn event_count(&self) -> u64 {
        self.q.events.load(Ordering::Relaxed)
    }

    fn as_inotify(&self) -> Option<&Inotify> {
        Some(self)
    }

    fn ioctl(&self, req: u64, arg: u64) -> Result<u64, Errno> {
        const FIONREAD: u64 = 0x541b;
        if req != FIONREAD {
            return Err(Errno::ENOTTY);
        }
        let n: usize = self.q.queue.lock().iter().map(Vec::len).sum();
        crate::linux::uaccess::write(arg, n as i32)?;
        Ok(0)
    }
}

/// Reports `mask` happening to `path`: to watches on its directory (with the name) and to
/// watches on the path itself (without one).
pub fn event(path: &str, mask: u32, is_dir: bool) {
    event_with_cookie(path, mask, is_dir, 0);
}

/// A rename, as the pair of events Linux sends.
pub fn moved(from: &str, to: &str, is_dir: bool) {
    if WATCH_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    let cookie = NEXT_COOKIE.fetch_add(1, Ordering::Relaxed);
    event_with_cookie(from, IN_MOVED_FROM, is_dir, cookie);
    event_with_cookie(to, IN_MOVED_TO, is_dir, cookie);
}

fn event_with_cookie(path: &str, mask: u32, is_dir: bool, cookie: u32) {
    if WATCH_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    let (parent, name) = match path.rfind('/') {
        Some(0) => ("/", &path[1..]),
        Some(i) => (&path[..i], &path[i + 1..]),
        None => return,
    };
    let flag = if is_dir { IN_ISDIR } else { 0 };
    let mut hits: Vec<(Arc<Queue>, i32, u32, bool)> = Vec::new();
    {
        let all = WATCHES.lock();
        for w in all.iter() {
            let on_dir = w.path == parent;
            // the watched thing itself: modify and close_write show up there too, without a name;
            // deleting it is DELETE_SELF
            let on_self = w.path == path;
            let self_mask = if mask == IN_DELETE { IN_DELETE_SELF } else { mask };
            if on_dir && w.mask & mask != 0 {
                if let Some(o) = w.owner.upgrade() {
                    hits.push((o, w.wd, mask | flag, true));
                }
            } else if on_self && w.mask & self_mask != 0 && mask & (IN_CREATE | IN_MOVED_TO) == 0 {
                if let Some(o) = w.owner.upgrade() {
                    hits.push((o, w.wd, self_mask | flag, false));
                }
            }
        }
    }
    if hits.is_empty() {
        return;
    }
    for (o, wd, m, named) in hits {
        o.push(wd, m, cookie, if named { name } else { "" });
    }
    io_notify();
}
