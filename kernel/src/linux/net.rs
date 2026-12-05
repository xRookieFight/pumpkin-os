//! Socket syscalls. IPv4 TCP/UDP over smoltcp, plus AF_UNIX socketpair for tokio's signal pipe.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::net::{Ipv4Addr, SocketAddrV4};

use super::errno::{Errno, SysResult};
use super::io::file;
use super::uaccess;
use crate::fs::file::{O_NONBLOCK, O_RDWR};
use crate::fs::{File, Kind, OpenFile, pipe};
use crate::net::socket::{Socket, TcpSocket, UdpSocket};
use crate::task::current_process;

const AF_UNIX: u64 = 1;
const AF_INET: u64 = 2;
const SOCK_STREAM: u64 = 1;
const SOCK_DGRAM: u64 = 2;
const SOCK_NONBLOCK: u64 = 0o4000;
const SOCK_CLOEXEC: u64 = 0o2000000;

const MSG_PEEK: u64 = 0x2;
const MSG_DONTWAIT: u64 = 0x40;

fn install(f: Arc<dyn File>, flags: u64) -> SysResult {
    let status = O_RDWR | if flags & SOCK_NONBLOCK != 0 { O_NONBLOCK } else { 0 };
    let p = current_process().ok_or(Errno::ESRCH)?;
    let fd = p.files.lock().insert(OpenFile::new(f, status), flags & SOCK_CLOEXEC != 0)?;
    Ok(fd as u64)
}

pub fn socket(domain: u64, ty: u64, _proto: u64) -> SysResult {
    let flags = ty & (SOCK_NONBLOCK | SOCK_CLOEXEC);
    let f: Arc<dyn File> = match (domain, ty & 0xf) {
        (AF_INET, SOCK_STREAM) => TcpSocket::new(),
        (AF_INET, SOCK_DGRAM) => UdpSocket::new(),
        (AF_INET, _) => return Err(Errno::EPROTONOSUPPORT),
        // no IPv6 yet: EAFNOSUPPORT makes std and tokio fall back to IPv4 where they can
        _ => return Err(Errno::EAFNOSUPPORT),
    };
    install(f, flags)
}

pub fn socketpair(domain: u64, ty: u64, _proto: u64, fds: u64) -> SysResult {
    if domain != AF_UNIX {
        return Err(Errno::EAFNOSUPPORT);
    }
    if ty & 0xf != SOCK_STREAM {
        return Err(Errno::EOPNOTSUPP);
    }
    let flags = ty & (SOCK_NONBLOCK | SOCK_CLOEXEC);
    let (a, b) = pipe::socketpair();
    let fa = install(a, flags)?;
    let fb = match install(b, flags) {
        Ok(fd) => fd,
        Err(e) => {
            let _ = super::io::close(fa);
            return Err(e);
        }
    };
    uaccess::write(fds, [fa as i32, fb as i32])?;
    Ok(0)
}

/// Runs `f` with the socket behind `fd`, which keeps the file alive for the call.
fn with_socket<R>(fd: u64, f: impl FnOnce(&dyn Socket, &OpenFile) -> Result<R, Errno>) -> Result<R, Errno> {
    let of = file(fd)?;
    let sock = of.file.as_socket().ok_or(Errno::ENOTSOCK)?;
    f(sock, &of)
}

fn read_addr(ptr: u64, len: u64) -> Result<SocketAddrV4, Errno> {
    if len < 16 {
        return Err(Errno::EINVAL);
    }
    let raw: [u8; 16] = uaccess::read(ptr)?;
    let family = u16::from_le_bytes([raw[0], raw[1]]) as u64;
    if family != AF_INET {
        return Err(Errno::EAFNOSUPPORT);
    }
    let port = u16::from_be_bytes([raw[2], raw[3]]);
    Ok(SocketAddrV4::new(Ipv4Addr::new(raw[4], raw[5], raw[6], raw[7]), port))
}

/// Writes a sockaddr_in to `ptr`, honouring the caller's buffer size in `*len_ptr`.
fn write_addr(ptr: u64, len_ptr: u64, addr: SocketAddrV4) -> Result<(), Errno> {
    if ptr == 0 || len_ptr == 0 {
        return Ok(());
    }
    let mut raw = [0u8; 16];
    raw[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    raw[2..4].copy_from_slice(&addr.port().to_be_bytes());
    raw[4..8].copy_from_slice(&addr.ip().octets());
    let cap: u32 = uaccess::read(len_ptr)?;
    let n = (cap as usize).min(16);
    uaccess::write_bytes(ptr, &raw[..n])?;
    uaccess::write(len_ptr, 16u32)?;
    Ok(())
}

pub fn bind(fd: u64, addr: u64, len: u64) -> SysResult {
    let a = read_addr(addr, len)?;
    with_socket(fd, |s, _| s.bind(a)).map(|_| 0)
}

pub fn listen(fd: u64, backlog: u64) -> SysResult {
    with_socket(fd, |s, _| s.listen(backlog as usize)).map(|_| 0)
}

pub fn accept4(fd: u64, addr: u64, len: u64, flags: u64) -> SysResult {
    let (f, peer) = with_socket(fd, |s, of| s.accept(of.nonblock()))?;
    let newfd = install(f, flags)?;
    write_addr(addr, len, peer)?;
    Ok(newfd)
}

pub fn connect(fd: u64, addr: u64, len: u64) -> SysResult {
    let a = read_addr(addr, len)?;
    with_socket(fd, |s, of| s.connect(a, of.nonblock())).map(|_| 0)
}

pub fn getsockname(fd: u64, addr: u64, len: u64) -> SysResult {
    let a = with_socket(fd, |s, _| s.local_addr())?;
    write_addr(addr, len, a)?;
    Ok(0)
}

pub fn getpeername(fd: u64, addr: u64, len: u64) -> SysResult {
    let a = with_socket(fd, |s, _| s.peer_addr())?;
    write_addr(addr, len, a)?;
    Ok(0)
}

pub fn shutdown(fd: u64, how: u64) -> SysResult {
    let of = file(fd)?;
    match of.file.as_socket() {
        Some(s) => s.shutdown(how as u32).map(|_| 0),
        // socketpair ends: closing one direction isn't modelled, report success
        None if of.file.kind() == Kind::Socket => Ok(0),
        None => Err(Errno::ENOTSOCK),
    }
}

pub fn sendto(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, alen: u64) -> SysResult {
    let data = uaccess::read_bytes(buf, len as usize)?;
    let to = if addr != 0 { Some(read_addr(addr, alen)?) } else { None };
    send_common(fd, &data, to, flags)
}

fn send_common(fd: u64, data: &[u8], to: Option<SocketAddrV4>, flags: u64) -> SysResult {
    let of = file(fd)?;
    let nonblock = of.nonblock() || flags & MSG_DONTWAIT != 0;
    match of.file.as_socket() {
        Some(s) => s.send_to(data, to, nonblock).map(|n| n as u64),
        None if of.file.kind() == Kind::Socket => of.file.write(data, nonblock).map(|n| n as u64),
        None => Err(Errno::ENOTSOCK),
    }
}

pub fn recvfrom(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, alen: u64) -> SysResult {
    let mut tmp = vec![0u8; (len as usize).min(1 << 20)];
    let (n, from) = recv_common(fd, &mut tmp, flags)?;
    uaccess::write_bytes(buf, &tmp[..n])?;
    if let Some(from) = from {
        write_addr(addr, alen, from)?;
    }
    Ok(n as u64)
}

fn recv_common(fd: u64, buf: &mut [u8], flags: u64) -> Result<(usize, Option<SocketAddrV4>), Errno> {
    let of = file(fd)?;
    let nonblock = of.nonblock() || flags & MSG_DONTWAIT != 0;
    match of.file.as_socket() {
        Some(s) => s.recv_from(buf, nonblock, flags & MSG_PEEK != 0),
        None if of.file.kind() == Kind::Socket => of.file.read(buf, nonblock).map(|n| (n, None)),
        None => Err(Errno::ENOTSOCK),
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct MsgHdr {
    name: u64,
    namelen: u32,
    _pad: u32,
    iov: u64,
    iovlen: u64,
    control: u64,
    controllen: u64,
    flags: i32,
    _pad2: u32,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct IoVec {
    base: u64,
    len: u64,
}

fn iovecs(m: &MsgHdr) -> Result<Vec<IoVec>, Errno> {
    if m.iovlen > 1024 {
        return Err(Errno::EINVAL);
    }
    (0..m.iovlen).map(|i| uaccess::read::<IoVec>(m.iov + i * 16)).collect()
}

pub fn sendmsg(fd: u64, msg: u64, flags: u64) -> SysResult {
    let m: MsgHdr = uaccess::read(msg)?;
    let mut data = Vec::new();
    for v in iovecs(&m)? {
        data.extend(uaccess::read_bytes(v.base, v.len as usize)?);
    }
    let to = if m.name != 0 { Some(read_addr(m.name, m.namelen as u64)?) } else { None };
    send_common(fd, &data, to, flags)
}

pub fn recvmsg(fd: u64, msg: u64, flags: u64) -> SysResult {
    let mut m: MsgHdr = uaccess::read(msg)?;
    let vecs = iovecs(&m)?;
    let total: u64 = vecs.iter().map(|v| v.len).sum();
    let mut tmp = vec![0u8; (total as usize).min(1 << 20)];
    let (n, from) = recv_common(fd, &mut tmp, flags)?;
    let mut off = 0;
    for v in vecs {
        if off >= n {
            break;
        }
        let take = (v.len as usize).min(n - off);
        uaccess::write_bytes(v.base, &tmp[off..off + take])?;
        off += take;
    }
    if m.name != 0 {
        if let Some(from) = from {
            // namelen lives inside the msghdr, so write the address then fix namelen up
            let mut raw = [0u8; 16];
            raw[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
            raw[2..4].copy_from_slice(&from.port().to_be_bytes());
            raw[4..8].copy_from_slice(&from.ip().octets());
            let cap = (m.namelen as usize).min(16);
            uaccess::write_bytes(m.name, &raw[..cap])?;
            m.namelen = 16;
        } else {
            m.namelen = 0;
        }
    }
    m.controllen = 0;
    m.flags = 0;
    uaccess::write(msg, m)?;
    Ok(n as u64)
}

const SOL_SOCKET: u64 = 1;
const IPPROTO_TCP: u64 = 6;
const SO_TYPE: u64 = 3;
const SO_ERROR: u64 = 4;
const SO_SNDBUF: u64 = 7;
const SO_RCVBUF: u64 = 8;
const TCP_NODELAY: u64 = 1;

pub fn setsockopt(fd: u64, level: u64, name: u64, val: u64, len: u64) -> SysResult {
    with_socket(fd, |s, _| {
        if level == IPPROTO_TCP && name == TCP_NODELAY && len >= 4 {
            let on: i32 = uaccess::read(val)?;
            s.set_nodelay(on != 0);
        }
        // SO_REUSEADDR, SO_KEEPALIVE, buffer sizes, multicast joins and the rest: accepted and
        // ignored, smoltcp either does the sensible thing already or has no knob for it
        Ok(0)
    })
}

pub fn getsockopt(fd: u64, level: u64, name: u64, val: u64, len_ptr: u64) -> SysResult {
    let v: i32 = with_socket(fd, |s, _| {
        Ok(match (level, name) {
            (SOL_SOCKET, SO_ERROR) => s.take_error().map_or(0, |e| e.0),
            (SOL_SOCKET, SO_TYPE) => s.sock_type() as i32,
            (SOL_SOCKET, SO_SNDBUF | SO_RCVBUF) => 64 * 1024,
            (IPPROTO_TCP, TCP_NODELAY) => 0,
            _ => return Err(Errno::ENOPROTOOPT),
        })
    })?;
    let cap: u32 = uaccess::read(len_ptr)?;
    if cap < 4 {
        return Err(Errno::EINVAL);
    }
    uaccess::write(val, v)?;
    uaccess::write(len_ptr, 4u32)?;
    Ok(0)
}
