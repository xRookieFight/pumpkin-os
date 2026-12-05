//! Read/write and friends. Until the vfs lands, fds 0-2 are the console and nothing else exists.

use alloc::vec::Vec;

use super::errno::{Errno, SysResult};
use super::uaccess;

#[derive(Clone, Copy)]
#[repr(C)]
struct IoVec {
    base: u64,
    len: u64,
}

pub fn write(fd: u64, buf: u64, len: u64) -> SysResult {
    let data = uaccess::read_bytes(buf, len as usize)?;
    console_write(fd, &data)
}

pub fn writev(fd: u64, iov: u64, cnt: u64) -> SysResult {
    if cnt > 1024 {
        return Err(Errno::EINVAL);
    }
    let mut all = Vec::new();
    for i in 0..cnt {
        let v: IoVec = uaccess::read(iov + i * 16)?;
        all.extend(uaccess::read_bytes(v.base, v.len as usize)?);
    }
    console_write(fd, &all)
}

pub fn read(fd: u64, _buf: u64, _len: u64) -> SysResult {
    match fd {
        0 => Ok(0), // no keyboard input on the console yet, so stdin is just EOF
        _ => Err(Errno::EBADF),
    }
}

fn console_write(fd: u64, data: &[u8]) -> SysResult {
    if fd != 1 && fd != 2 {
        return Err(Errno::EBADF);
    }
    kprint!("{}", alloc::string::String::from_utf8_lossy(data));
    Ok(data.len() as u64)
}

#[derive(Clone, Copy)]
#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const POLLNVAL: i16 = 0x20;

/// Only answers "is this fd open", which is all Rust std's startup check asks.
pub fn poll(fds: u64, n: u64, _timeout: u64) -> SysResult {
    let mut ready = 0;
    for i in 0..n {
        let at = fds + i * 8;
        let mut p: PollFd = uaccess::read(at)?;
        p.revents = if (0..=2).contains(&p.fd) { 0 } else { POLLNVAL };
        if p.revents != 0 {
            ready += 1;
        }
        uaccess::write(at, p)?;
    }
    Ok(ready)
}

pub fn ioctl(_fd: u64, _req: u64, _arg: u64) -> SysResult {
    Err(Errno::ENOTTY)
}
