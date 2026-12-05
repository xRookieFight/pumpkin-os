//! Anonymous pipes.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use spin::Mutex;

use super::file::{File, Ready};
use super::{FsResult, Kind, Metadata, io_notify, io_wait};
use crate::linux::errno::Errno;

const CAPACITY: usize = 64 * 1024;

struct Pipe {
    buf: Mutex<VecDeque<u8>>,
    readers: AtomicUsize,
    writers: AtomicUsize,
}

pub struct PipeEnd {
    pipe: Arc<Pipe>,
    write_end: bool,
}

/// Returns (read end, write end).
pub fn new() -> (Arc<PipeEnd>, Arc<PipeEnd>) {
    let pipe = Arc::new(Pipe {
        buf: Mutex::new(VecDeque::new()),
        readers: AtomicUsize::new(1),
        writers: AtomicUsize::new(1),
    });
    (Arc::new(PipeEnd { pipe: pipe.clone(), write_end: false }), Arc::new(PipeEnd { pipe, write_end: true }))
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        let count = if self.write_end { &self.pipe.writers } else { &self.pipe.readers };
        count.fetch_sub(1, Ordering::Relaxed);
        // the other side may be blocked waiting for exactly this (EOF or EPIPE)
        io_notify();
    }
}

impl File for PipeEnd {
    fn read(&self, out: &mut [u8], nonblock: bool) -> FsResult<usize> {
        if self.write_end {
            return Err(Errno::EBADF);
        }
        loop {
            {
                let mut buf = self.pipe.buf.lock();
                if !buf.is_empty() || out.is_empty() {
                    let n = out.len().min(buf.len());
                    for (o, b) in out.iter_mut().zip(buf.drain(..n)) {
                        *o = b;
                    }
                    drop(buf);
                    io_notify();
                    return Ok(n);
                }
            }
            if self.pipe.writers.load(Ordering::Relaxed) == 0 {
                return Ok(0);
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            io_wait(None);
        }
    }

    fn write(&self, data: &[u8], nonblock: bool) -> FsResult<usize> {
        if !self.write_end {
            return Err(Errno::EBADF);
        }
        let mut done = 0;
        loop {
            if self.pipe.readers.load(Ordering::Relaxed) == 0 {
                // linux would raise SIGPIPE too; Rust ignores it anyway
                return if done > 0 { Ok(done) } else { Err(Errno::EPIPE) };
            }
            {
                let mut buf = self.pipe.buf.lock();
                let room = CAPACITY - buf.len();
                let n = room.min(data.len() - done);
                buf.extend(&data[done..done + n]);
                done += n;
            }
            if done > 0 {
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
        Kind::Fifo
    }

    fn metadata(&self) -> Metadata {
        Metadata { perm: 0o600, nlink: 1, size: 0, ..Metadata::default() }
    }

    fn ready(&self) -> Ready {
        let len = self.pipe.buf.lock().len();
        if self.write_end {
            let gone = self.pipe.readers.load(Ordering::Relaxed) == 0;
            Ready { write: len < CAPACITY, error: gone, ..Ready::default() }
        } else {
            let hangup = self.pipe.writers.load(Ordering::Relaxed) == 0;
            Ready { read: len > 0, hangup, ..Ready::default() }
        }
    }

}
