//! Networking: one virtio-net card, smoltcp on top, DHCP for the address.
//!
//! `poll` drives everything. It runs from the timer tick whenever the CPU was in user mode or idle
//! (so no kernel lock can be held, like a softirq), and right after socket syscalls so sends go out
//! without waiting for the next tick.

pub mod socket;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use smoltcp::iface::{Config, Interface, PollResult, SocketHandle, SocketSet};
use smoltcp::phy::{self, DeviceCapabilities, Medium};
use smoltcp::socket::{dhcpv4, tcp};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpCidr, Ipv4Address, Ipv4Cidr};
use spin::Mutex;
use virtio_drivers::device::net::VirtIONet;
use virtio_drivers::transport::pci::PciTransport;
use virtio_drivers::transport::pci::bus::Command;
use virtio_drivers::transport::{DeviceType, Transport};

use crate::drivers::pci;
use crate::drivers::virtio::KernelHal;

const QUEUE_SIZE: usize = 64;
const RX_BUF_LEN: usize = 2048;

/// Used until DHCP answers, and if it never does. Matches QEMU's user mode network.
const FALLBACK_ADDR: Ipv4Cidr = Ipv4Cidr::new(Ipv4Address::new(10, 0, 2, 15), 24);
const FALLBACK_GW: Ipv4Address = Ipv4Address::new(10, 0, 2, 2);

type Nic = VirtIONet<KernelHal, PciTransport, QUEUE_SIZE>;

pub struct Net {
    nic: Nic,
    pub iface: Interface,
    pub sockets: SocketSet<'static>,
    dhcp: SocketHandle,
    leased: bool,
    /// TCP sockets whose fd is gone but which are still sending their FIN.
    closing: Vec<SocketHandle>,
}

pub static NET: Mutex<Option<Net>> = Mutex::new(None);

pub fn init() {
    let Some(mut nic) = find_nic() else {
        kprintln!("net: no virtio-net card found, networking is off");
        return;
    };
    let mac = nic.mac_address();
    let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
    let mut seed = [0u8; 8];
    crate::arch::random_bytes(&mut seed);
    config.random_seed = u64::from_le_bytes(seed);

    let mut iface = Interface::new(config, &mut Device(&mut nic), now());
    set_address(&mut iface, FALLBACK_ADDR, Some(FALLBACK_GW));
    let mut sockets = SocketSet::new(Vec::new());
    let dhcp = sockets.add(dhcpv4::Socket::new());

    kprintln!(
        "net: virtio-net {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, asking DHCP",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    );
    *NET.lock() = Some(Net { nic, iface, sockets, dhcp, leased: false, closing: Vec::new() });
}

fn find_nic() -> Option<Nic> {
    let mut root = pci::root();
    for bus in 0..=255u8 {
        for (df, info) in root.enumerate_bus(bus) {
            if virtio_drivers::transport::pci::virtio_device_type(&info) != Some(DeviceType::Network) {
                continue;
            }
            root.set_command(df, Command::IO_SPACE | Command::MEMORY_SPACE | Command::BUS_MASTER);
            let transport = match PciTransport::new::<KernelHal, _>(&mut root, df) {
                Ok(t) => t,
                Err(e) => {
                    kprintln!("net: {df} looks like virtio-net but won't talk: {e:?}");
                    continue;
                }
            };
            if transport.device_type() != DeviceType::Network {
                continue;
            }
            match Nic::new(transport, RX_BUF_LEN) {
                Ok(nic) => return Some(nic),
                Err(e) => kprintln!("net: virtio-net init failed: {e:?}"),
            }
        }
    }
    None
}

fn set_address(iface: &mut Interface, cidr: Ipv4Cidr, gw: Option<Ipv4Address>) {
    iface.update_ip_addrs(|addrs| {
        addrs.clear();
        addrs.push(IpCidr::Ipv4(cidr)).unwrap();
    });
    iface.routes_mut().remove_default_ipv4_route();
    if let Some(gw) = gw {
        iface.routes_mut().add_default_ipv4_route(gw).unwrap();
    }
}

pub fn now() -> Instant {
    Instant::from_micros((crate::arch::apic::monotonic_ns() / 1000) as i64)
}

/// Moves packets in both directions and lets sockets react. Wakes I/O waiters if anything
/// changed. Must not be called with any socket's state borrowed.
pub fn poll() {
    let changed = {
        let mut guard = NET.lock();
        let Some(net) = guard.as_mut() else { return };
        let res = net.iface.poll(now(), &mut Device(&mut net.nic), &mut net.sockets);
        net.handle_dhcp();
        net.reap_closed();
        res == PollResult::SocketStateChanged
    };
    if changed {
        GENERATION.fetch_add(1, Ordering::Relaxed);
        crate::fs::io_notify();
    }
}

/// Bumped every time a poll changed any socket. Sockets report it as their event count, so edge
/// triggered epoll re-reports ready sockets after any network activity. Spurious events are cheap
/// for tokio; a missed one is a hung connection.
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

impl Net {
    /// Frees TCP sockets that were closed by their owner once the connection has wound down.
    fn reap_closed(&mut self) {
        let sockets = &mut self.sockets;
        self.closing.retain(|&h| {
            let done = matches!(sockets.get::<tcp::Socket>(h).state(), tcp::State::Closed | tcp::State::TimeWait);
            if done {
                sockets.remove(h);
            }
            !done
        });
    }

    fn handle_dhcp(&mut self) {
        let event = self.sockets.get_mut::<dhcpv4::Socket>(self.dhcp).poll();
        match event {
            Some(dhcpv4::Event::Configured(cfg)) => {
                kprintln!("net: DHCP gave us {} via {:?}", cfg.address, cfg.router);
                set_address(&mut self.iface, cfg.address, cfg.router);
                write_resolv_conf(&cfg.dns_servers);
                self.leased = true;
            }
            // smoltcp also says this once at startup, before any lease existed
            Some(dhcpv4::Event::Deconfigured) if self.leased => {
                kprintln!("net: DHCP lease lost, back to {FALLBACK_ADDR}");
                set_address(&mut self.iface, FALLBACK_ADDR, Some(FALLBACK_GW));
                self.leased = false;
            }
            Some(dhcpv4::Event::Deconfigured) => {}
            None => {}
        }
    }
}

/// musl's resolver reads this, so DNS just works once DHCP told us the servers.
fn write_resolv_conf(servers: &[Ipv4Address]) {
    use alloc::string::String;
    use core::fmt::Write;

    let mut conf = String::new();
    for s in servers {
        let _ = writeln!(conf, "nameserver {s}");
    }
    let Ok(etc) = crate::fs::lookup("/etc") else { return };
    let file = etc.lookup("resolv.conf").or_else(|_| etc.create("resolv.conf", crate::fs::Kind::File, 0o644));
    if let Ok(f) = file {
        let _ = f.truncate(0);
        let _ = f.write_at(0, conf.as_bytes());
    }
}

/// smoltcp's view of the card.
struct Device<'n>(&'n mut Nic);

impl phy::Device for Device<'_> {
    type RxToken<'a> = RxToken where Self: 'a;
    type TxToken<'a> = TxToken<'a> where Self: 'a;

    fn receive(&mut self, _t: Instant) -> Option<(RxToken, TxToken<'_>)> {
        if !self.0.can_recv() {
            return None;
        }
        let buf = self.0.receive().ok()?;
        let packet = buf.packet().to_vec();
        // hand the buffer straight back to the card, we keep our own copy
        let _ = self.0.recycle_rx_buffer(buf);
        Some((RxToken(packet), TxToken(&mut *self.0)))
    }

    fn transmit(&mut self, _t: Instant) -> Option<TxToken<'_>> {
        self.0.can_send().then_some(TxToken(&mut *self.0))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps.max_burst_size = Some(QUEUE_SIZE / 2);
        caps
    }
}

struct RxToken(Vec<u8>);

impl phy::RxToken for RxToken {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct TxToken<'a>(&'a mut Nic);

impl phy::TxToken for TxToken<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buf = self.0.new_tx_buffer(len);
        let r = f(buf.packet_mut());
        if let Err(e) = self.0.send(buf) {
            kprintln!("net: send failed: {e:?}");
        }
        r
    }
}
