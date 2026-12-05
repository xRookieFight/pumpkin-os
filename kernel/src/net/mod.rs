//! Networking: one card, smoltcp on top, DHCP for the address.
//!
//! `poll` drives everything. It runs from the timer tick whenever the CPU was in user mode or idle
//! (so no kernel lock can be held, like a softirq), and right after socket syscalls so sends go out
//! without waiting for the next tick.

pub mod socket;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use smoltcp::iface::{Config, Interface, PollResult, SocketHandle, SocketSet};
use smoltcp::phy::{self, DeviceCapabilities, Medium};
use smoltcp::socket::{dhcpv4, tcp};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpCidr, Ipv4Address, Ipv4Cidr};
use spin::Mutex;
use crate::drivers::nic::Nic;

/// Used until DHCP answers, and if it never does. Matches QEMU's user mode network.
const FALLBACK_ADDR: Ipv4Cidr = Ipv4Cidr::new(Ipv4Address::new(10, 0, 2, 15), 24);
const FALLBACK_GW: Ipv4Address = Ipv4Address::new(10, 0, 2, 2);

pub struct Net {
    nic: Box<dyn Nic>,
    pub iface: Interface,
    pub sockets: SocketSet<'static>,
    /// None with a static address.
    dhcp: Option<SocketHandle>,
    leased: bool,
    /// TCP sockets whose fd is gone but which are still sending their FIN.
    closing: Vec<SocketHandle>,
}

pub static NET: Mutex<Option<Net>> = Mutex::new(None);

/// Static addressing for networks without DHCP (plenty of VPS hosts). Comes from the kernel
/// command line, or from /data/network.conf so it can be edited on the FAT disk from any OS.
/// Both use the same keys: `ip=203.0.113.7/24 gw=203.0.113.1 dns=1.1.1.1,8.8.8.8`.
#[derive(Default)]
pub struct Settings {
    address: Option<Ipv4Cidr>,
    gateway: Option<Ipv4Address>,
    dns: Vec<Ipv4Address>,
}

impl Settings {
    pub fn load(boot: &crate::boot::BootInfo) -> Self {
        let mut file = alloc::vec![0u8; 4096];
        let text = crate::fs::lookup("/data/network.conf")
            .and_then(|f| f.read_at(0, &mut file))
            .map(|n| String::from_utf8_lossy(&file[..n]).into_owned())
            .unwrap_or_default();
        let get = |key: &str| {
            boot.arg(key).map(String::from).or_else(|| {
                text.lines()
                    .map(|l| l.split('#').next().unwrap_or("").trim())
                    .find_map(|l| Some(String::from(l.strip_prefix(key)?.trim_start().strip_prefix('=')?.trim())))
            })
        };
        let mut s = Settings::default();
        if let Some(ip) = get("ip") {
            match ip.parse::<Ipv4Cidr>() {
                Ok(c) => s.address = Some(c),
                Err(_) => kprintln!("net: can't read ip={ip}, want something like 203.0.113.7/24"),
            }
        }
        if let Some(gw) = get("gw") {
            s.gateway = gw.parse().inspect_err(|_| kprintln!("net: can't read gw={gw}")).ok();
        }
        if let Some(dns) = get("dns") {
            s.dns = dns.split(',').filter_map(|d| d.trim().parse().ok()).collect();
        }
        s
    }
}

pub fn init(settings: Settings) {
    let Some(mut nic) = crate::drivers::nic::probe() else {
        kprintln!("net: no supported network card, networking is off");
        return;
    };
    let mac = nic.mac();
    let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
    let mut seed = [0u8; 8];
    crate::arch::random_bytes(&mut seed);
    config.random_seed = u64::from_le_bytes(seed);

    let mut iface = Interface::new(config, &mut Device(&mut *nic), now());
    let mut sockets = SocketSet::new(Vec::new());
    kprint!("net: {} {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, ", nic.kind(), mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
    let dhcp = match settings.address {
        Some(addr) => {
            kprintln!("static {addr} via {:?}", settings.gateway);
            set_address(&mut iface, addr, settings.gateway);
            if !settings.dns.is_empty() {
                write_resolv_conf(&settings.dns);
            }
            None
        }
        None => {
            kprintln!("asking DHCP");
            set_address(&mut iface, FALLBACK_ADDR, Some(FALLBACK_GW));
            Some(sockets.add(dhcpv4::Socket::new()))
        }
    };
    *NET.lock() = Some(Net { nic, iface, sockets, dhcp, leased: false, closing: Vec::new() });
}

/// Our IPv4 address with prefix, once we have one.
pub fn address() -> Option<String> {
    let net = NET.lock();
    let addr = net.as_ref()?.iface.ip_addrs().first()?;
    Some(alloc::format!("{addr}"))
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
        let res = net.iface.poll(now(), &mut Device(&mut *net.nic), &mut net.sockets);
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
        let Some(dhcp) = self.dhcp else { return };
        let event = self.sockets.get_mut::<dhcpv4::Socket>(dhcp).poll();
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
struct Device<'n>(&'n mut dyn Nic);

impl phy::Device for Device<'_> {
    type RxToken<'a> = RxToken where Self: 'a;
    type TxToken<'a> = TxToken<'a> where Self: 'a;

    fn receive(&mut self, _t: Instant) -> Option<(RxToken, TxToken<'_>)> {
        let packet = self.0.receive()?;
        Some((RxToken(packet), TxToken(&mut *self.0)))
    }

    fn transmit(&mut self, _t: Instant) -> Option<TxToken<'_>> {
        self.0.can_send().then_some(TxToken(&mut *self.0))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps.max_burst_size = Some(32);
        caps
    }
}

struct RxToken(Vec<u8>);

impl phy::RxToken for RxToken {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

struct TxToken<'a>(&'a mut dyn Nic);

impl phy::TxToken for TxToken<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut frame = alloc::vec![0u8; len];
        let r = f(&mut frame);
        self.0.send(&frame);
        r
    }
}
