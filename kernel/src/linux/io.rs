//! fd based I/O: read/write in all their shapes, plus poll, ioctl, fcntl, dup and pipes.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use super::errno::{Errno, SysResult};
use super::time::{Timespec, from_timespec};
use super::uaccess;
use crate::fs::file::{O_NONBLOCK, O_RDONLY, O_WRONLY, Ready};
use crate::fs::{self, OpenFile, pipe};
use crate::task::{Wakeup, current_process};

/// Biggest single read or write we bounce through a kernel buffer at once.
const CHUNK: usize = 1 << 20;

pub fn file(fd: u64) -> Result<Arc<OpenFile>, Errno> {
    let p = current_process().ok_or(Errno::EBADF)?;
    let f = p.files.lock().get(fd as usize);
    f
}

#[derive(Clone, Copy)]
#[repr(C)]
struct IoVec {
    base: u64,
    len: u64,
}

pub fn read(fd: u64, buf: u64, len: u64) -> SysResult {
    let f = file(fd)?;
    if !f.readable() {
        return Err(Errno::EBADF);
    }
    let mut tmp = vec![0u8; (len as usize).min(CHUNK)];
    let n = f.file.read(&mut tmp, f.nonblock())?;
    uaccess::write_bytes(buf, &tmp[..n])?;
    Ok(n as u64)
}

pub fn write(fd: u64, buf: u64, len: u64) -> SysResult {
    let f = file(fd)?;
    if !f.writable() {
        return Err(Errno::EBADF);
    }
    let data = uaccess::read_bytes(buf, (len as usize).min(CHUNK))?;
    Ok(f.file.write(&data, f.nonblock())? as u64)
}

/// Plain read/write loop through a kernel buffer. Offsets come from the pointers when given,
/// like pread/pwrite, otherwise from the files' own positions.
pub fn copy_file_range(fd_in: u64, off_in: u64, fd_out: u64, off_out: u64, len: u64) -> SysResult {
    let (src, dst) = (file(fd_in)?, file(fd_out)?);
    if !src.readable() || !dst.writable() {
        return Err(Errno::EBADF);
    }
    let mut pos_in: Option<u64> = if off_in != 0 { Some(uaccess::read(off_in)?) } else { None };
    let mut pos_out: Option<u64> = if off_out != 0 { Some(uaccess::read(off_out)?) } else { None };
    let mut buf = vec![0u8; (len as usize).min(CHUNK)];
    let mut done = 0u64;
    while done < len {
        let want = ((len - done) as usize).min(buf.len());
        let n = match pos_in {
            Some(p) => src.file.pread(&mut buf[..want], p)?,
            None => src.file.read(&mut buf[..want], false)?,
        };
        if n == 0 {
            break;
        }
        let w = match pos_out {
            Some(p) => dst.file.pwrite(&buf[..n], p)?,
            None => dst.file.write(&buf[..n], false)?,
        };
        if let Some(p) = &mut pos_in {
            *p += w as u64;
        }
        if let Some(p) = &mut pos_out {
            *p += w as u64;
        }
        done += w as u64;
        if w < n {
            break;
        }
    }
    if let Some(p) = pos_in {
        uaccess::write(off_in, p)?;
    }
    if let Some(p) = pos_out {
        uaccess::write(off_out, p)?;
    }
    Ok(done)
}

pub fn pread(fd: u64, buf: u64, len: u64, off: u64) -> SysResult {
    let f = file(fd)?;
    if !f.readable() {
        return Err(Errno::EBADF);
    }
    let mut tmp = vec![0u8; (len as usize).min(CHUNK)];
    let n = f.file.pread(&mut tmp, off)?;
    uaccess::write_bytes(buf, &tmp[..n])?;
    Ok(n as u64)
}

pub fn pwrite(fd: u64, buf: u64, len: u64, off: u64) -> SysResult {
    let f = file(fd)?;
    if !f.writable() {
        return Err(Errno::EBADF);
    }
    let data = uaccess::read_bytes(buf, (len as usize).min(CHUNK))?;
    Ok(f.file.pwrite(&data, off)? as u64)
}

fn iovecs(iov: u64, cnt: u64) -> Result<Vec<IoVec>, Errno> {
    if cnt > 1024 {
        return Err(Errno::EINVAL);
    }
    (0..cnt).map(|i| uaccess::read::<IoVec>(iov + i * 16)).collect()
}

pub fn readv(fd: u64, iov: u64, cnt: u64) -> SysResult {
    let mut total = 0;
    for v in iovecs(iov, cnt)? {
        if v.len == 0 {
            continue;
        }
        let n = read(fd, v.base, v.len)?;
        total += n;
        if n < v.len {
            break;
        }
    }
    Ok(total)
}

pub fn writev(fd: u64, iov: u64, cnt: u64) -> SysResult {
    // gather first so a pipe or socket sees one write, like linux does for small writes
    let mut all = Vec::new();
    for v in iovecs(iov, cnt)? {
        all.extend(uaccess::read_bytes(v.base, v.len as usize)?);
    }
    let f = file(fd)?;
    if !f.writable() {
        return Err(Errno::EBADF);
    }
    Ok(f.file.write(&all, f.nonblock())? as u64)
}

pub fn preadv(fd: u64, iov: u64, cnt: u64, mut off: u64) -> SysResult {
    let mut total = 0;
    for v in iovecs(iov, cnt)? {
        let n = pread(fd, v.base, v.len, off)?;
        total += n;
        off += n;
        if n < v.len {
            break;
        }
    }
    Ok(total)
}

pub fn pwritev(fd: u64, iov: u64, cnt: u64, mut off: u64) -> SysResult {
    let mut total = 0;
    for v in iovecs(iov, cnt)? {
        let n = pwrite(fd, v.base, v.len, off)?;
        total += n;
        off += n;
    }
    Ok(total)
}

pub fn lseek(fd: u64, off: u64, whence: u64) -> SysResult {
    file(fd)?.file.seek(off as i64, whence as u32)
}

pub fn close(fd: u64) -> SysResult {
    let p = current_process().ok_or(Errno::EBADF)?;
    let f = p.files.lock().remove(fd as usize)?;
    // drop outside the lock, closing a pipe end wakes people up
    drop(f);
    Ok(0)
}

pub fn dup(fd: u64) -> SysResult {
    let p = current_process().ok_or(Errno::EBADF)?;
    let mut files = p.files.lock();
    let f = files.get(fd as usize)?;
    Ok(files.insert(f, false)? as u64)
}

pub fn dup3(old: u64, new: u64, flags: u64) -> SysResult {
    const O_CLOEXEC: u64 = 0o2000000;
    if old == new {
        return Err(Errno::EINVAL);
    }
    if new as usize >= fs::file::MAX_FDS {
        return Err(Errno::EBADF);
    }
    let p = current_process().ok_or(Errno::EBADF)?;
    let mut files = p.files.lock();
    let f = files.get(old as usize)?;
    files.set(new as usize, f, flags & O_CLOEXEC != 0);
    Ok(new)
}

pub fn dup2(old: u64, new: u64) -> SysResult {
    if old == new {
        file(old)?;
        return Ok(new);
    }
    dup3(old, new, 0)
}

pub fn fcntl(fd: u64, cmd: u64, arg: u64) -> SysResult {
    const F_DUPFD: u64 = 0;
    const F_GETFD: u64 = 1;
    const F_SETFD: u64 = 2;
    const F_GETFL: u64 = 3;
    const F_SETFL: u64 = 4;
    const F_SETLK: u64 = 6;
    const F_SETLKW: u64 = 7;
    const F_GETLK: u64 = 5;
    const F_DUPFD_CLOEXEC: u64 = 1030;
    const FD_CLOEXEC: u64 = 1;

    let p = current_process().ok_or(Errno::EBADF)?;
    let mut files = p.files.lock();
    let f = files.get(fd as usize)?;
    match cmd {
        F_DUPFD | F_DUPFD_CLOEXEC => Ok(files.insert_from(arg as usize, f, cmd == F_DUPFD_CLOEXEC)? as u64),
        F_GETFD => Ok(if files.cloexec(fd as usize)? { FD_CLOEXEC } else { 0 }),
        F_SETFD => {
            files.set_cloexec(fd as usize, arg & FD_CLOEXEC != 0)?;
            Ok(0)
        }
        F_GETFL => Ok(f.status() as u64),
        F_SETFL => {
            f.set_status(arg as u32);
            Ok(0)
        }
        // one process touches the files, so record locks always succeed
        F_SETLK | F_SETLKW | F_GETLK => Ok(0),
        _ => Err(Errno::EINVAL),
    }
}

pub fn pipe2(fds: u64, flags: u64) -> SysResult {
    const O_CLOEXEC: u64 = 0o2000000;
    let p = current_process().ok_or(Errno::EBADF)?;
    let (r, w) = pipe::new();
    let nb = (flags as u32) & O_NONBLOCK;
    let cloexec = flags & O_CLOEXEC != 0;
    let mut files = p.files.lock();
    let rfd = files.insert(OpenFile::new(r, O_RDONLY | nb), cloexec)?;
    let wfd = match files.insert(OpenFile::new(w, O_WRONLY | nb), cloexec) {
        Ok(fd) => fd,
        Err(e) => {
            let _ = files.remove(rfd);
            return Err(e);
        }
    };
    drop(files);
    uaccess::write(fds, [rfd as i32, wfd as i32])?;
    Ok(0)
}

pub fn ioctl(fd: u64, req: u64, arg: u64) -> SysResult {
    const FIONBIO: u64 = 0x5421;
    const FIOCLEX: u64 = 0x5451;
    let f = file(fd)?;
    match req {
        FIONBIO => {
            let on: i32 = uaccess::read(arg)?;
            let st = f.status();
            f.set_status(if on != 0 { st | O_NONBLOCK } else { st & !O_NONBLOCK });
            Ok(0)
        }
        FIOCLEX => {
            current_process().ok_or(Errno::EBADF)?.files.lock().set_cloexec(fd as usize, true)?;
            Ok(0)
        }
        _ => f.file.ioctl(req, arg),
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

pub const POLLIN: i16 = 0x001;
pub const POLLOUT: i16 = 0x004;
pub const POLLERR: i16 = 0x008;
pub const POLLHUP: i16 = 0x010;
pub const POLLNVAL: i16 = 0x020;

pub fn poll_bits(r: Ready, events: i16) -> i16 {
    let mut out = 0;
    if r.read && events & POLLIN != 0 {
        out |= POLLIN;
    }
    if r.write && events & POLLOUT != 0 {
        out |= POLLOUT;
    }
    // errors and hangups are reported whether asked for or not
    if r.error {
        out |= POLLERR;
    }
    if r.hangup {
        out |= POLLHUP;
    }
    out
}

/// `timeout_ns`: None blocks forever, Some(0) just checks.
fn do_poll(fds: u64, n: u64, timeout_ns: Option<u64>) -> SysResult {
    if n > 4096 {
        return Err(Errno::EINVAL);
    }
    let mut list: Vec<PollFd> = (0..n).map(|i| uaccess::read(fds + i * 8)).collect::<Result<_, _>>()?;
    let deadline = timeout_ns.map(|t| crate::arch::apic::monotonic_ns().saturating_add(t));
    loop {
        let mut ready = 0;
        for p in list.iter_mut() {
            p.revents = if p.fd < 0 {
                0
            } else {
                match file(p.fd as u64) {
                    Ok(f) => poll_bits(f.file.ready(), p.events),
                    Err(_) => POLLNVAL,
                }
            };
            if p.revents != 0 {
                ready += 1;
            }
        }
        let expired = deadline.is_some_and(|d| crate::arch::apic::monotonic_ns() >= d);
        if ready > 0 || expired {
            for (i, p) in list.iter().enumerate() {
                uaccess::write(fds + i as u64 * 8, *p)?;
            }
            return Ok(ready);
        }
        if fs::io_wait(deadline) == Wakeup::TimedOut {
            continue;
        }
    }
}

pub fn poll(fds: u64, n: u64, timeout_ms: u64) -> SysResult {
    let t = timeout_ms as i32;
    do_poll(fds, n, if t < 0 { None } else { Some(t as u64 * 1_000_000) })
}

pub fn ppoll(fds: u64, n: u64, ts: u64, _sigmask: u64) -> SysResult {
    let timeout = if ts == 0 { None } else { Some(from_timespec(uaccess::read::<Timespec>(ts)?)?) };
    do_poll(fds, n, timeout)
}
