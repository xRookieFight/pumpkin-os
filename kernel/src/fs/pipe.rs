//! Anonymous pipes, and AF_UNIX socketpairs built from two of them.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use spin::Mutex;

use super::file::{File, Ready};
use super::{FsResult, Kind, Metadata, io_notify, io_wait};
use crate::linux::errno::Errno;

const CAPACITY: usize = 64 * 1024;

struct Pipe {
    buf: Mutex<VecDeque<u8>>,
    readers: AtomicUsize,
    writers: AtomicUsize,
    /// Bumped on every read and write, so edge triggered epoll can tell something happened.
    events: AtomicU64,
}

impl Pipe {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            buf: Mutex::new(VecDeque::new()),
            readers: AtomicUsize::new(1),
            writers: AtomicUsize::new(1),
            events: AtomicU64::new(0),
        })
    }
}

/// One end of a pipe (read or write side) or of a socketpair (both).
pub struct PipeEnd {
    rx: Option<Arc<Pipe>>,
    tx: Option<Arc<Pipe>>,
    kind: Kind,
}

/// Returns (read end, write end).
pub fn new() -> (Arc<PipeEnd>, Arc<PipeEnd>) {
    let pipe = Pipe::new();
    (
        Arc::new(PipeEnd { rx: Some(pipe.clone()), tx: None, kind: Kind::Fifo }),
        Arc::new(PipeEnd { rx: None, tx: Some(pipe), kind: Kind::Fifo }),
    )
}

/// Two connected stream sockets: what one writes the other reads.
pub fn socketpair() -> (Arc<PipeEnd>, Arc<PipeEnd>) {
    let (a, b) = (Pipe::new(), Pipe::new());
    (
        Arc::new(PipeEnd { rx: Some(a.clone()), tx: Some(b.clone()), kind: Kind::Socket }),
        Arc::new(PipeEnd { rx: Some(b), tx: Some(a), kind: Kind::Socket }),
    )
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        if let Some(p) = &self.rx {
            p.readers.fetch_sub(1, Ordering::Relaxed);
            p.events.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(p) = &self.tx {
            p.writers.fetch_sub(1, Ordering::Relaxed);
            p.events.fetch_add(1, Ordering::Relaxed);
        }
        // the other side may be blocked waiting for exactly this (EOF or EPIPE)
        io_notify();
    }
}

impl File for PipeEnd {
    fn read(&self, out: &mut [u8], nonblock: bool) -> FsResult<usize> {
        let pipe = self.rx.as_ref().ok_or(Errno::EBADF)?;
        loop {
            {
                let mut buf = pipe.buf.lock();
                if !buf.is_empty() || out.is_empty() {
                    let n = out.len().min(buf.len());
                    for (o, b) in out.iter_mut().zip(buf.drain(..n)) {
                        *o = b;
                    }
                    drop(buf);
                    pipe.events.fetch_add(1, Ordering::Relaxed);
                    io_notify();
                    return Ok(n);
                }
            }
            if pipe.writers.load(Ordering::Relaxed) == 0 {
                return Ok(0);
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            io_wait(None);
        }
    }

    fn write(&self, data: &[u8], nonblock: bool) -> FsResult<usize> {
        let pipe = self.tx.as_ref().ok_or(Errno::EBADF)?;
        let mut done = 0;
        loop {
            if pipe.readers.load(Ordering::Relaxed) == 0 {
                // linux would raise SIGPIPE too; Rust ignores it anyway
                return if done > 0 { Ok(done) } else { Err(Errno::EPIPE) };
            }
            {
                let mut buf = pipe.buf.lock();
                let room = CAPACITY - buf.len();
                let n = room.min(data.len() - done);
                buf.extend(&data[done..done + n]);
                done += n;
            }
            if done > 0 {
                pipe.events.fetch_add(1, Ordering::Relaxed);
                io_notify();
            }
            if done == data.len() {
                return Ok(done);
            }
            if nonblock {
                return if done > 0 { Ok(done) } else { Err(Errno::EAGAIN) };
            }
            io_wait(None);
        }
    }

    fn kind(&self) -> Kind {
        self.kind
    }

    fn metadata(&self) -> Metadata {
        Metadata { perm: 0o600, nlink: 1, size: 0, ..Metadata::default() }
    }

    fn ready(&self) -> Ready {
        let mut r = Ready::default();
        if let Some(p) = &self.rx {
            r.read = !p.buf.lock().is_empty();
            r.hangup = p.writers.load(Ordering::Relaxed) == 0;
        }
        if let Some(p) = &self.tx {
            let gone = p.readers.load(Ordering::Relaxed) == 0;
            r.write = p.buf.lock().len() < CAPACITY;
            r.error |= gone;
        }
        r
    }

    fn event_count(&self) -> u64 {
        let rx = self.rx.as_ref().map_or(0, |p| p.events.load(Ordering::Relaxed));
        let tx = self.tx.as_ref().map_or(0, |p| p.events.load(Ordering::Relaxed));
        rx.wrapping_add(tx << 32)
    }
}
