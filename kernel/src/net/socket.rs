//! TCP and UDP sockets as files, on top of smoltcp.
//!
//! Lock order: a socket's own state lock first, then NET. Nothing blocks while holding NET.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::net::SocketAddrV4;
use core::sync::atomic::{AtomicU16, Ordering};

use smoltcp::iface::SocketHandle;
use smoltcp::socket::{tcp, udp};
use smoltcp::wire::{IpAddress, IpEndpoint, IpListenEndpoint, Ipv4Address};
use spin::Mutex;

use super::{NET, Net, poll};
use crate::fs::file::{File, Ready};
use crate::fs::{FsResult, Kind, Metadata, io_wait};
use crate::linux::errno::Errno;

const TCP_RX: usize = 64 * 1024;
const TCP_TX: usize = 256 * 1024;
const UDP_PACKETS: usize = 64;
const UDP_BYTES: usize = 64 * 1024;
const MAX_BACKLOG: usize = 8;

/// What the socket syscalls need beyond plain read/write.
pub trait Socket {
    fn bind(&self, addr: SocketAddrV4) -> Result<(), Errno>;
    fn listen(&self, backlog: usize) -> Result<(), Errno> {
        let _ = backlog;
        Err(Errno::EOPNOTSUPP)
    }
    fn accept(&self, _nonblock: bool) -> Result<(Arc<dyn File>, SocketAddrV4), Errno> {
        Err(Errno::EOPNOTSUPP)
    }
    fn connect(&self, addr: SocketAddrV4, nonblock: bool) -> Result<(), Errno>;
    fn local_addr(&self) -> Result<SocketAddrV4, Errno>;
    fn peer_addr(&self) -> Result<SocketAddrV4, Errno>;
    fn shutdown(&self, _how: u32) -> Result<(), Errno> {
        Ok(())
    }
    fn send_to(&self, data: &[u8], to: Option<SocketAddrV4>, nonblock: bool) -> Result<usize, Errno>;
    fn recv_from(&self, buf: &mut [u8], nonblock: bool, peek: bool) -> Result<(usize, Option<SocketAddrV4>), Errno>;
    fn set_nodelay(&self, _on: bool) {}
    /// Pending error for SO_ERROR, cleared by reading it.
    fn take_error(&self) -> Option<Errno> {
        None
    }
    fn sock_type(&self) -> u32;
}

static NEXT_PORT: AtomicU16 = AtomicU16::new(49152);

fn ephemeral_port() -> u16 {
    let p = NEXT_PORT.fetch_add(1, Ordering::Relaxed);
    if p == u16::MAX {
        NEXT_PORT.store(49152, Ordering::Relaxed);
    }
    p
}

fn with_net<R>(f: impl FnOnce(&mut Net) -> R) -> Result<R, Errno> {
    let mut guard = NET.lock();
    let net = guard.as_mut().ok_or(Errno::ENETUNREACH)?;
    Ok(f(net))
}

fn to_v4(ep: IpEndpoint) -> SocketAddrV4 {
    let IpAddress::Ipv4(a) = ep.addr;
    SocketAddrV4::new(a, ep.port)
}

fn listen_ep(addr: SocketAddrV4) -> IpListenEndpoint {
    let ip = *addr.ip();
    IpListenEndpoint { addr: (!ip.is_unspecified()).then_some(IpAddress::Ipv4(ip)), port: addr.port() }
}

fn new_tcp(net: &mut Net) -> SocketHandle {
    let s = tcp::Socket::new(tcp::SocketBuffer::new(vec![0; TCP_RX]), tcp::SocketBuffer::new(vec![0; TCP_TX]));
    net.sockets.add(s)
}

enum Tcp {
    Unbound { local: Option<SocketAddrV4> },
    Listening { local: SocketAddrV4, pool: Vec<SocketHandle> },
    Stream { handle: SocketHandle, established: bool },
    Closed,
}

pub struct TcpSocket {
    state: Mutex<Tcp>,
    nodelay: Mutex<bool>,
    error: Mutex<Option<Errno>>,
}

impl TcpSocket {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(Tcp::Unbound { local: None }), nodelay: Mutex::new(false), error: Mutex::new(None) })
    }

    fn stream(handle: SocketHandle) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(Tcp::Stream { handle, established: true }),
            nodelay: Mutex::new(false),
            error: Mutex::new(None),
        })
    }

    fn handle(&self) -> Result<SocketHandle, Errno> {
        match *self.state.lock() {
            Tcp::Stream { handle, .. } => Ok(handle),
            _ => Err(Errno::ENOTCONN),
        }
    }
}

impl Drop for TcpSocket {
    fn drop(&mut self) {
        let state = core::mem::replace(&mut *self.state.lock(), Tcp::Closed);
        let _ = with_net(|net| match state {
            Tcp::Stream { handle, .. } => {
                // graceful FIN; poll frees the handle once the connection has wound down
                net.sockets.get_mut::<tcp::Socket>(handle).close();
                net.closing.push(handle);
            }
            Tcp::Listening { pool, .. } => {
                for h in pool {
                    net.sockets.remove(h);
                }
            }
            _ => {}
        });
        poll();
    }
}

impl Socket for TcpSocket {
    fn bind(&self, addr: SocketAddrV4) -> Result<(), Errno> {
        let mut st = self.state.lock();
        match &mut *st {
            Tcp::Unbound { local: local @ None } => {
                let port = if addr.port() == 0 { ephemeral_port() } else { addr.port() };
                *local = Some(SocketAddrV4::new(*addr.ip(), port));
                Ok(())
            }
            _ => Err(Errno::EINVAL),
        }
    }

    fn listen(&self, backlog: usize) -> Result<(), Errno> {
        let mut st = self.state.lock();
        let local = match &*st {
            Tcp::Unbound { local } => local.unwrap_or_else(|| SocketAddrV4::new(Ipv4Address::UNSPECIFIED, ephemeral_port())),
            Tcp::Listening { .. } => return Ok(()),
            _ => return Err(Errno::EINVAL),
        };
        let n = backlog.clamp(1, MAX_BACKLOG);
        let pool = with_net(|net| {
            let mut pool = Vec::with_capacity(n);
            for _ in 0..n {
                let h = new_tcp(net);
                if net.sockets.get_mut::<tcp::Socket>(h).listen(listen_ep(local)).is_err() {
                    net.sockets.remove(h);
                    for h in pool {
                        net.sockets.remove(h);
                    }
                    return Err(Errno::EADDRINUSE);
                }
                pool.push(h);
            }
            Ok(pool)
        })??;
        *st = Tcp::Listening { local, pool };
        Ok(())
    }

    fn accept(&self, nonblock: bool) -> Result<(Arc<dyn File>, SocketAddrV4), Errno> {
        loop {
            {
                let mut st = self.state.lock();
                let Tcp::Listening { local, pool } = &mut *st else { return Err(Errno::EINVAL) };
                let local = *local;
                let got = with_net(|net| {
                    let i = pool.iter().position(|&h| {
                        matches!(net.sockets.get::<tcp::Socket>(h).state(), tcp::State::Established | tcp::State::CloseWait)
                    })?;
                    // swap in a fresh listener so the backlog stays the same size
                    let fresh = new_tcp(net);
                    let _ = net.sockets.get_mut::<tcp::Socket>(fresh).listen(listen_ep(local));
                    let h = core::mem::replace(&mut pool[i], fresh);
                    let peer = net.sockets.get::<tcp::Socket>(h).remote_endpoint().map(to_v4);
                    Some((h, peer))
                })?;
                if let Some((h, peer)) = got {
                    let s = TcpSocket::stream(h);
                    return Ok((s as Arc<dyn File>, peer.unwrap_or(SocketAddrV4::new(Ipv4Address::UNSPECIFIED, 0))));
                }
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            io_wait(None);
        }
    }

    fn connect(&self, addr: SocketAddrV4, nonblock: bool) -> Result<(), Errno> {
        {
            let mut st = self.state.lock();
            match &*st {
                Tcp::Unbound { local } => {
                    let local = local.map_or_else(ephemeral_port, |l| l.port());
                    let handle = with_net(|net| {
                        let h = new_tcp(net);
                        let (sockets, iface) = (&mut net.sockets, &mut net.iface);
                        let r = sockets.get_mut::<tcp::Socket>(h).connect(iface.context(), IpEndpoint::from(addr), local);
                        match r {
                            Ok(()) => Ok(h),
                            Err(_) => {
                                sockets.remove(h);
                                Err(Errno::EADDRNOTAVAIL)
                            }
                        }
                    })??;
                    *st = Tcp::Stream { handle, established: false };
                }
                Tcp::Stream { established: true, .. } => return Err(Errno::EISCONN),
                Tcp::Stream { .. } => {
                    if nonblock {
                        return Err(Errno::EALREADY);
                    }
                }
                _ => return Err(Errno::EINVAL),
            }
        }
        poll();
        if nonblock {
            return Err(Errno::EINPROGRESS);
        }
        let handle = self.handle()?;
        loop {
            let state = with_net(|net| net.sockets.get::<tcp::Socket>(handle).state())?;
            match state {
                tcp::State::Established => {
                    if let Tcp::Stream { established, .. } = &mut *self.state.lock() {
                        *established = true;
                    }
                    return Ok(());
                }
                tcp::State::Closed => return Err(Errno::ECONNREFUSED),
                _ => {
                    io_wait(None);
                }
            }
        }
    }

    fn local_addr(&self) -> Result<SocketAddrV4, Errno> {
        match &*self.state.lock() {
            Tcp::Unbound { local } => Ok(local.unwrap_or(SocketAddrV4::new(Ipv4Address::UNSPECIFIED, 0))),
            Tcp::Listening { local, .. } => Ok(*local),
            Tcp::Stream { handle, .. } => {
                with_net(|net| net.sockets.get::<tcp::Socket>(*handle).local_endpoint().map(to_v4))?.ok_or(Errno::ENOTCONN)
            }
            Tcp::Closed => Err(Errno::EBADF),
        }
    }

    fn peer_addr(&self) -> Result<SocketAddrV4, Errno> {
        let h = self.handle()?;
        with_net(|net| net.sockets.get::<tcp::Socket>(h).remote_endpoint().map(to_v4))?.ok_or(Errno::ENOTCONN)
    }

    fn shutdown(&self, how: u32) -> Result<(), Errno> {
        const SHUT_WR: u32 = 1;
        const SHUT_RDWR: u32 = 2;
        let h = self.handle()?;
        if how == SHUT_WR || how == SHUT_RDWR {
            with_net(|net| net.sockets.get_mut::<tcp::Socket>(h).close())?;
            poll();
        }
        Ok(())
    }

    fn send_to(&self, data: &[u8], _to: Option<SocketAddrV4>, nonblock: bool) -> Result<usize, Errno> {
        let h = self.handle()?;
        let mut done = 0;
        loop {
            let r = with_net(|net| {
                let s = net.sockets.get_mut::<tcp::Socket>(h);
                if !s.may_send() {
                    return Err(if s.state() == tcp::State::Closed { Errno::ECONNRESET } else { Errno::EPIPE });
                }
                s.send_slice(&data[done..]).map_err(|_| Errno::EPIPE)
            })?;
            match r {
                Ok(n) => done += n,
                Err(e) if done == 0 => return Err(e),
                Err(_) => return Ok(done),
            }
            if done > 0 {
                poll();
            }
            if done == data.len() || (done > 0 && nonblock) {
                return Ok(done);
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            io_wait(None);
        }
    }

    fn recv_from(&self, buf: &mut [u8], nonblock: bool, peek: bool) -> Result<(usize, Option<SocketAddrV4>), Errno> {
        let h = self.handle()?;
        loop {
            let r = with_net(|net| {
                let s = net.sockets.get_mut::<tcp::Socket>(h);
                let r = if peek { s.peek_slice(buf) } else { s.recv_slice(buf) };
                match r {
                    Ok(0) if s.may_recv() || s.state() == tcp::State::SynSent => None,
                    Ok(n) => Some(Ok(n)),
                    Err(tcp::RecvError::Finished) => Some(Ok(0)),
                    Err(tcp::RecvError::InvalidState) => Some(if s.state() == tcp::State::Closed {
                        Ok(0)
                    } else {
                        Err(Errno::ENOTCONN)
                    }),
                }
            })?;
            match r {
                Some(Ok(n)) => {
                    if n > 0 && !peek {
                        // let the window update go out now rather than on the next tick
                        poll();
                    }
                    return Ok((n, None));
                }
                Some(Err(e)) => return Err(e),
                None if nonblock || buf.is_empty() => {
                    return if buf.is_empty() { Ok((0, None)) } else { Err(Errno::EAGAIN) };
                }
                None => {
                    io_wait(None);
                }
            }
        }
    }

    fn set_nodelay(&self, on: bool) {
        *self.nodelay.lock() = on;
        if let Ok(h) = self.handle() {
            let _ = with_net(|net| net.sockets.get_mut::<tcp::Socket>(h).set_nagle_enabled(!on));
        }
    }

    fn take_error(&self) -> Option<Errno> {
        if let Some(e) = self.error.lock().take() {
            return Some(e);
        }
        let h = self.handle().ok()?;
        let refused = with_net(|net| net.sockets.get::<tcp::Socket>(h).state() == tcp::State::Closed).ok()?;
        let established = matches!(*self.state.lock(), Tcp::Stream { established: true, .. });
        (refused && !established).then_some(Errno::ECONNREFUSED)
    }

    fn sock_type(&self) -> u32 {
        1
    }
}

impl File for TcpSocket {
    fn read(&self, buf: &mut [u8], nonblock: bool) -> FsResult<usize> {
        self.recv_from(buf, nonblock, false).map(|(n, _)| n)
    }

    fn write(&self, data: &[u8], nonblock: bool) -> FsResult<usize> {
        self.send_to(data, None, nonblock)
    }

    fn kind(&self) -> Kind {
        Kind::Socket
    }

    fn metadata(&self) -> Metadata {
        Metadata { perm: 0o777, nlink: 1, ..Metadata::default() }
    }

    fn ready(&self) -> Ready {
        let st = self.state.lock();
        match &*st {
            Tcp::Listening { pool, .. } => {
                let read = with_net(|net| {
                    pool.iter().any(|&h| {
                        matches!(net.sockets.get::<tcp::Socket>(h).state(), tcp::State::Established | tcp::State::CloseWait)
                    })
                })
                .unwrap_or(false);
                Ready { read, ..Ready::default() }
            }
            Tcp::Stream { handle, established } => {
                let (handle, established) = (*handle, *established);
                with_net(|net| {
                    let s = net.sockets.get::<tcp::Socket>(handle);
                    let state = s.state();
                    let connecting = matches!(state, tcp::State::SynSent | tcp::State::SynReceived);
                    let dead = state == tcp::State::Closed;
                    Ready {
                        read: s.can_recv() || (!s.may_recv() && !connecting),
                        write: s.can_send() || dead,
                        hangup: dead || (!s.may_recv() && !s.may_send() && !connecting),
                        error: dead && !established,
                    }
                })
                .unwrap_or(Ready { hangup: true, ..Ready::default() })
            }
            Tcp::Unbound { .. } => Ready { write: true, hangup: true, ..Ready::default() },
            Tcp::Closed => Ready { hangup: true, ..Ready::default() },
        }
    }

    fn event_count(&self) -> u64 {
        super::generation()
    }

    fn as_socket(&self) -> Option<&dyn Socket> {
        Some(self)
    }
}

pub struct UdpSocket {
    handle: Mutex<Option<SocketHandle>>,
}

impl UdpSocket {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { handle: Mutex::new(None) })
    }

    /// The smoltcp socket, bound to `addr` (or an ephemeral port) the first time it's needed.
    fn ensure_bound(&self, addr: Option<SocketAddrV4>) -> Result<SocketHandle, Errno> {
        let mut h = self.handle.lock();
        if let Some(h) = *h {
            return if addr.is_some() { Err(Errno::EINVAL) } else { Ok(h) };
        }
        let addr = addr.unwrap_or(SocketAddrV4::new(Ipv4Address::UNSPECIFIED, 0));
        let port = if addr.port() == 0 { ephemeral_port() } else { addr.port() };
        let handle = with_net(|net| {
            let mk = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; UDP_PACKETS], vec![0; UDP_BYTES]);
            let handle = net.sockets.add(udp::Socket::new(mk(), mk()));
            let ep = listen_ep(SocketAddrV4::new(*addr.ip(), port));
            if net.sockets.get_mut::<udp::Socket>(handle).bind(ep).is_err() {
                net.sockets.remove(handle);
                return Err(Errno::EADDRINUSE);
            }
            Ok(handle)
        })??;
        *h = Some(handle);
        Ok(handle)
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        if let Some(h) = self.handle.lock().take() {
            let _ = with_net(|net| net.sockets.remove(h));
        }
    }
}

impl Socket for UdpSocket {
    fn bind(&self, addr: SocketAddrV4) -> Result<(), Errno> {
        self.ensure_bound(Some(addr)).map(|_| ())
    }

    fn connect(&self, _addr: SocketAddrV4, _nonblock: bool) -> Result<(), Errno> {
        // connected UDP would need a default peer; nothing we run uses it
        Err(Errno::EOPNOTSUPP)
    }

    fn local_addr(&self) -> Result<SocketAddrV4, Errno> {
        let Some(h) = *self.handle.lock() else {
            return Ok(SocketAddrV4::new(Ipv4Address::UNSPECIFIED, 0));
        };
        with_net(|net| {
            let ep = net.sockets.get::<udp::Socket>(h).endpoint();
            let ip = match ep.addr {
                Some(IpAddress::Ipv4(a)) => a,
                None => Ipv4Address::UNSPECIFIED,
            };
            SocketAddrV4::new(ip, ep.port)
        })
    }

    fn peer_addr(&self) -> Result<SocketAddrV4, Errno> {
        Err(Errno::ENOTCONN)
    }

    fn send_to(&self, data: &[u8], to: Option<SocketAddrV4>, nonblock: bool) -> Result<usize, Errno> {
        let to = to.ok_or(Errno::EDESTADDRREQ)?;
        let h = self.ensure_bound(None)?;
        loop {
            let r = with_net(|net| {
                let s = net.sockets.get_mut::<udp::Socket>(h);
                match s.send_slice(data, IpEndpoint::from(to)) {
                    Ok(()) => Ok(true),
                    Err(udp::SendError::BufferFull) => Ok(false),
                    Err(udp::SendError::Unaddressable) => Err(Errno::EADDRNOTAVAIL),
                }
            })??;
            if r {
                poll();
                return Ok(data.len());
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            io_wait(None);
        }
    }

    fn recv_from(&self, buf: &mut [u8], nonblock: bool, peek: bool) -> Result<(usize, Option<SocketAddrV4>), Errno> {
        let h = self.ensure_bound(None)?;
        loop {
            let r = with_net(|net| {
                let s = net.sockets.get_mut::<udp::Socket>(h);
                if peek {
                    s.peek_slice(buf).ok().map(|(n, m)| (n, m.endpoint))
                } else {
                    s.recv_slice(buf).ok().map(|(n, m)| (n, m.endpoint))
                }
            })?;
            if let Some((n, ep)) = r {
                return Ok((n, Some(to_v4(ep))));
            }
            if nonblock {
                return Err(Errno::EAGAIN);
            }
            io_wait(None);
        }
    }

    fn sock_type(&self) -> u32 {
        2
    }
}

impl File for UdpSocket {
    fn read(&self, buf: &mut [u8], nonblock: bool) -> FsResult<usize> {
        self.recv_from(buf, nonblock, false).map(|(n, _)| n)
    }

    fn write(&self, _data: &[u8], _nonblock: bool) -> FsResult<usize> {
        Err(Errno::EDESTADDRREQ)
    }

    fn kind(&self) -> Kind {
        Kind::Socket
    }

    fn metadata(&self) -> Metadata {
        Metadata { perm: 0o777, nlink: 1, ..Metadata::default() }
    }

    fn ready(&self) -> Ready {
        let Some(h) = *self.handle.lock() else {
            return Ready { write: true, ..Ready::default() };
        };
        with_net(|net| {
            let s = net.sockets.get::<udp::Socket>(h);
            Ready { read: s.can_recv(), write: s.can_send(), ..Ready::default() }
        })
        .unwrap_or_default()
    }

    fn event_count(&self) -> u64 {
        super::generation()
    }

    fn as_socket(&self) -> Option<&dyn Socket> {
        Some(self)
    }
}
