//! xHCI (USB 3) host controllers, polled, for keyboards, mice and tablets. Devices on root hub
//! ports only, no external hubs. Keyboards run in boot protocol, pointers in report protocol
//! with the report descriptor parsed for buttons, X, Y and the wheel. Everything lands in the
//! same places PS/2 input does: `kbd::key` and /dev/input/event0.
//!
//! Interrupts stay off, the timer tick drains the event ring. Enumeration happens at boot and
//! again when a port changes, so plugging a keyboard in later works too.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{Ordering, fence};

use spin::Mutex;

use super::block::DmaPages;
use super::input::{BTN_LEFT, EV_ABS, EV_KEY, EV_REL, emit, sync};
use super::{pci, wait_until};
use crate::mm::map_mmio;

// operational registers
const USBCMD: usize = 0x00;
const USBSTS: usize = 0x04;
const CRCR: usize = 0x18;
const DCBAAP: usize = 0x30;
const CONFIG: usize = 0x38;
const CMD_RUN: u32 = 1;
const CMD_RESET: u32 = 2;
const STS_HALTED: u32 = 1;
const STS_NOT_READY: u32 = 1 << 11;

// PORTSC
const PORT_CONNECTED: u32 = 1;
const PORT_ENABLED: u32 = 1 << 1;
const PORT_RESET: u32 = 1 << 4;
const PORT_POWER: u32 = 1 << 9;
const PORT_CHANGES: u32 = 0x7f << 17;
const PORT_RESET_DONE: u32 = 1 << 21;
/// Bits that keep their value when written back; everything else either is read only or does
/// something when written as 1.
const PORT_KEEP: u32 = PORT_POWER | 3 << 14 | 7 << 25;

// TRB types
const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDRESS: u32 = 11;
const TRB_CONFIGURE: u32 = 12;
const TRB_EVALUATE: u32 = 13;
const TRB_RESET_EP: u32 = 14;
const TRB_SET_DEQUEUE: u32 = 16;
const EV_TRANSFER: u32 = 32;
const EV_COMMAND: u32 = 33;
const EV_PORT: u32 = 34;

const CC_SUCCESS: u32 = 1;
const CC_STALL: u32 = 6;
const CC_SHORT: u32 = 13;

const IOC: u32 = 1 << 5;
const IDT: u32 = 1 << 6;

/// TRBs per ring page, the last one is the link back to the start.
const RING_TRBS: usize = 256;

#[derive(Clone, Copy)]
struct Trb([u32; 4]);

impl Trb {
    fn kind(&self) -> u32 {
        (self.0[3] >> 10) & 0x3f
    }
    fn code(&self) -> u32 {
        self.0[2] >> 24
    }
    fn slot(&self) -> u8 {
        (self.0[3] >> 24) as u8
    }
    fn pointer(&self) -> u64 {
        u64::from(self.0[0]) | u64::from(self.0[1]) << 32
    }
}

/// A producer ring: command ring or a transfer ring.
struct Ring {
    mem: DmaPages,
    next: usize,
    cycle: bool,
}

impl Ring {
    fn new() -> Option<Self> {
        let r = Self { mem: DmaPages::new(1)?, next: 0, cycle: true };
        // link TRB at the end, toggle cycle set
        let link: *mut [u32; 4] = r.mem.ptr((RING_TRBS - 1) * 16);
        unsafe { write_volatile(link, [r.mem.phys as u32, (r.mem.phys >> 32) as u32, 0, TRB_LINK << 10 | 1 << 1]) };
        Some(r)
    }

    /// Where the consumer starts, with the cycle bit it expects. Goes into contexts and CRCR.
    fn dequeue(&self) -> u64 {
        self.mem.phys + self.next as u64 * 16 | self.cycle as u64
    }

    /// Puts a TRB on the ring and returns its physical address.
    fn push(&mut self, w: [u32; 4]) -> u64 {
        let at = self.mem.phys + self.next as u64 * 16;
        let slot: *mut [u32; 4] = self.mem.ptr(self.next * 16);
        // the cycle bit goes in last, that's what hands the TRB to the controller
        unsafe {
            write_volatile(slot, [w[0], w[1], w[2], (w[3] & !1) | !self.cycle as u32]);
            fence(Ordering::SeqCst);
            write_volatile(&raw mut (*slot)[3], (w[3] & !1) | self.cycle as u32);
        }
        self.next += 1;
        if self.next == RING_TRBS - 1 {
            let link: *mut [u32; 4] = self.mem.ptr((RING_TRBS - 1) * 16);
            unsafe {
                let ctl = read_volatile(&raw const (*link)[3]);
                write_volatile(&raw mut (*link)[3], (ctl & !1) | self.cycle as u32);
            }
            self.next = 0;
            self.cycle = !self.cycle;
        }
        at
    }
}

/// What a HID interface turned out to be.
enum Kind {
    Keyboard { last: [u8; 8], repeat: Option<(u16, u64)> },
    Pointer(Pointer),
}

/// Where the pointer fields sit in a report, in bits after the report ID byte.
#[derive(Default, Clone, Copy)]
struct Field {
    offset: u32,
    size: u32,
    min: i32,
    max: i32,
    relative: bool,
}

#[derive(Default)]
struct Pointer {
    report_id: Option<u8>,
    buttons: Option<(u32, u32)>, // offset, count
    x: Option<Field>,
    y: Option<Field>,
    wheel: Option<Field>,
    last_buttons: u32,
}

struct Endpoint {
    dci: u8,
    ring: Ring,
    buf: DmaPages,
    len: u32,
    kind: Kind,
}

struct Device {
    slot: u8,
    port: u8,
    ep0: Ring,
    eps: Vec<Endpoint>,
}

struct Controller {
    op: *mut u8,
    runtime: *mut u8,
    doorbells: *mut u32,
    ports: u8,
    ctx_size: usize,
    dcbaa: DmaPages,
    _scratch: Vec<DmaPages>,
    cmd: Ring,
    events: DmaPages,
    _erst: DmaPages,
    ev_next: usize,
    ev_cycle: bool,
    devices: Vec<Device>,
    /// Device contexts, owned here since the controller writes into them.
    contexts: Vec<(u8, DmaPages)>,
    /// Ports that changed since they were last looked at.
    pending_ports: u64,
}

// hmm, raw MMIO pointers; controllers only ever live behind CONTROLLERS
unsafe impl Send for Controller {}

static CONTROLLERS: Mutex<Vec<Box<Controller>>> = Mutex::new(Vec::new());

/// Finds and starts every xHCI controller and the devices on it. Returns whether an absolute
/// pointer (a tablet or touchscreen) showed up.
pub fn init() -> bool {
    let mut all = CONTROLLERS.lock();
    for df in pci::find_class(0x0c, 0x03, Some(0x30)) {
        pci::enable(df);
        let Some((bar, size)) = pci::memory_bar(df, 0) else { continue };
        let regs = map_mmio(bar, size);
        match Controller::start(regs) {
            Some(mut c) => {
                kprintln!("usb: xhci with {} ports", c.ports);
                c.scan_ports(u64::MAX);
                all.push(c);
            }
            None => kprintln!("usb: xhci at {bar:#x} didn't come up"),
        }
    }
    all.iter().flat_map(|c| &c.devices).flat_map(|d| &d.eps).any(|e| {
        matches!(&e.kind, Kind::Pointer(p) if p.x.is_some_and(|x| !x.relative))
    })
}

/// Drains the event rings. Runs on the timer tick.
pub fn poll() {
    let mut all = CONTROLLERS.lock();
    for c in all.iter_mut() {
        while let Some(ev) = c.next_event() {
            c.handle(ev);
        }
        if c.pending_ports != 0 {
            let ports = core::mem::take(&mut c.pending_ports);
            c.scan_ports(ports);
        }
        c.autorepeat();
    }
}

impl Controller {
    fn start(regs: *mut u8) -> Option<Box<Self>> {
        let cap = |off: usize| unsafe { read_volatile(regs.add(off) as *const u32) };
        let cap_len = (cap(0) & 0xff) as usize;
        let hcs1 = cap(4);
        let hcs2 = cap(8);
        let hcc1 = cap(0x10);
        let slots = (hcs1 & 0xff) as u8;
        let ports = (hcs1 >> 24) as u8;
        let scratch_count = ((hcs2 >> 27) & 0x1f | ((hcs2 >> 21) & 0x1f) << 5) as usize;
        let ctx_size = if hcc1 & 1 << 2 != 0 { 64 } else { 32 };
        take_from_bios(regs, ((hcc1 >> 16) as usize) * 4);

        let mut c = Box::new(Self {
            op: unsafe { regs.add(cap_len) },
            runtime: unsafe { regs.add((cap(0x18) & !0x1f) as usize) },
            doorbells: unsafe { regs.add((cap(0x14) & !3) as usize) as *mut u32 },
            ports,
            ctx_size,
            dcbaa: DmaPages::new(1)?,
            _scratch: Vec::new(),
            cmd: Ring::new()?,
            events: DmaPages::new(1)?,
            _erst: DmaPages::new(1)?,
            ev_next: 0,
            ev_cycle: true,
            devices: Vec::new(),
            contexts: Vec::new(),
            pending_ports: 0,
        });

        c.set32(USBCMD, c.op32(USBCMD) & !CMD_RUN);
        if !wait_until(100, || c.op32(USBSTS) & STS_HALTED != 0) {
            return None;
        }
        c.set32(USBCMD, CMD_RESET);
        if !wait_until(1000, || c.op32(USBCMD) & CMD_RESET == 0 && c.op32(USBSTS) & STS_NOT_READY == 0) {
            return None;
        }

        // scratchpad buffers the controller asked for, listed in DCBAA entry 0
        if scratch_count > 0 {
            let list = DmaPages::new(1)?;
            for i in 0..scratch_count {
                let page = DmaPages::new(1)?;
                unsafe { write_volatile(list.ptr::<u64>(i * 8), page.phys) };
                c._scratch.push(page);
            }
            unsafe { write_volatile(c.dcbaa.ptr::<u64>(0), list.phys) };
            c._scratch.push(list);
        }
        c.set32(CONFIG, u32::from(slots));
        c.set64(DCBAAP, c.dcbaa.phys);
        c.set64(CRCR, c.cmd.dequeue());

        // one event ring segment, interrupter 0, no interrupts
        let erst: *mut [u64; 2] = c._erst.ptr(0);
        unsafe { write_volatile(erst, [c.events.phys, RING_TRBS as u64]) };
        let ir = |off: usize| unsafe { c.runtime.add(0x20 + off) };
        unsafe {
            write_volatile(ir(0x08) as *mut u32, 1);
            write_volatile(ir(0x18) as *mut u32, c.events.phys as u32);
            write_volatile(ir(0x1c) as *mut u32, (c.events.phys >> 32) as u32);
            write_volatile(ir(0x10) as *mut u32, c._erst.phys as u32);
            write_volatile(ir(0x14) as *mut u32, (c._erst.phys >> 32) as u32);
        }

        c.set32(USBCMD, CMD_RUN);
        if !wait_until(100, || c.op32(USBSTS) & STS_HALTED == 0) {
            return None;
        }
        // ports power up after the run bit on some controllers; give the PHYs a moment to see
        // what's plugged in before the first scan
        for p in 0..ports {
            let v = c.port(p);
            if v & PORT_POWER == 0 {
                c.set_port(p, PORT_POWER);
            }
        }
        wait_until(100, || false);
        Some(c)
    }

    fn op32(&self, off: usize) -> u32 {
        unsafe { read_volatile(self.op.add(off) as *const u32) }
    }
    fn set32(&self, off: usize, v: u32) {
        unsafe { write_volatile(self.op.add(off) as *mut u32, v) }
    }
    fn set64(&self, off: usize, v: u64) {
        self.set32(off, v as u32);
        self.set32(off + 4, (v >> 32) as u32);
    }
    fn port(&self, p: u8) -> u32 {
        self.op32(0x400 + 0x10 * p as usize)
    }
    /// Writes PORTSC without accidentally disabling the port or clearing change bits.
    fn set_port(&self, p: u8, bits: u32) {
        let v = self.port(p) & PORT_KEEP;
        self.set32(0x400 + 0x10 * p as usize, v | bits);
    }
    fn ring_doorbell(&self, slot: u8, target: u8) {
        unsafe { write_volatile(self.doorbells.add(slot as usize), u32::from(target)) };
    }

    fn next_event(&mut self) -> Option<Trb> {
        let at: *mut [u32; 4] = self.events.ptr(self.ev_next * 16);
        let w = unsafe { read_volatile(at) };
        if (w[3] & 1 != 0) != self.ev_cycle {
            return None;
        }
        self.ev_next += 1;
        if self.ev_next == RING_TRBS {
            self.ev_next = 0;
            self.ev_cycle = !self.ev_cycle;
        }
        // tell the controller how far we got; bit 3 clears the busy flag
        let erdp = self.events.phys + self.ev_next as u64 * 16 | 1 << 3;
        unsafe {
            write_volatile(self.runtime.add(0x38) as *mut u32, erdp as u32);
            write_volatile(self.runtime.add(0x3c) as *mut u32, (erdp >> 32) as u32);
        }
        Some(Trb(w))
    }

    /// Waits for the event `want` picks out, handling everything else that comes by.
    fn wait_event(&mut self, ms: u64, mut want: impl FnMut(&Trb) -> bool) -> Option<Trb> {
        let deadline = crate::arch::apic::monotonic_ns() + ms * 1_000_000;
        loop {
            while let Some(ev) = self.next_event() {
                if want(&ev) {
                    return Some(ev);
                }
                self.handle(ev);
            }
            if crate::arch::apic::monotonic_ns() > deadline {
                return None;
            }
            core::hint::spin_loop();
        }
    }

    /// Runs one command and returns its completion event if it succeeded.
    fn command(&mut self, w: [u32; 4]) -> Option<Trb> {
        let at = self.cmd.push(w);
        self.ring_doorbell(0, 0);
        let ev = self.wait_event(1000, |e| e.kind() == EV_COMMAND && e.pointer() == at)?;
        (ev.code() == CC_SUCCESS).then_some(ev)
    }

    /// Something that isn't an answer we're waiting for: input reports and port changes.
    fn handle(&mut self, ev: Trb) {
        match ev.kind() {
            EV_TRANSFER => self.report(ev),
            EV_PORT => {
                let p = (ev.0[0] >> 24) as u8;
                if (1..=self.ports.min(64)).contains(&p) {
                    self.pending_ports |= 1 << (p - 1);
                }
            }
            _ => {}
        }
    }

    /// Looks at the ports in `mask`: new connections get enumerated, gone ones forgotten.
    fn scan_ports(&mut self, mask: u64) {
        // a u64 of change bits covers every port real controllers have
        for p in 0..self.ports.min(64) {
            if mask & 1 << p == 0 {
                continue;
            }
            let v = self.port(p);
            self.set_port(p, v & PORT_CHANGES);
            let known = self.devices.iter().position(|d| d.port == p);
            match (v & PORT_CONNECTED != 0, known) {
                (true, None) => {
                    if let Some(d) = self.attach(p) {
                        self.devices.push(d);
                    }
                }
                (false, Some(i)) => {
                    let d = self.devices.remove(i);
                    kprintln!("usb: port {} unplugged", p + 1);
                    self.command([0, 0, 0, TRB_DISABLE_SLOT << 10 | u32::from(d.slot) << 24]);
                    self.contexts.retain(|(s, _)| *s != d.slot);
                    unsafe { write_volatile(self.dcbaa.ptr::<u64>(d.slot as usize * 8), 0) };
                }
                _ => {}
            }
        }
    }

    /// Resets the port, gives the device an address and sets up its HID interfaces.
    fn attach(&mut self, p: u8) -> Option<Device> {
        // USB 2 ports need a reset to enable; USB 3 ones enable themselves but don't mind
        self.set_port(p, PORT_RESET);
        if !wait_until(500, || self.port(p) & PORT_RESET_DONE != 0) {
            return None;
        }
        self.set_port(p, PORT_CHANGES);
        // usb 2.0 7.1.7.3: 10 ms of recovery after reset before talking to it
        wait_until(10, || false);
        let v = self.port(p);
        if v & PORT_ENABLED == 0 {
            return None;
        }
        let speed = (v >> 10) & 0xf;

        let slot = self.command([0, 0, 0, TRB_ENABLE_SLOT << 10])?.slot();
        let out = DmaPages::new(1)?;
        unsafe { write_volatile(self.dcbaa.ptr::<u64>(slot as usize * 8), out.phys) };
        self.contexts.push((slot, out));

        let mut dev = Device { slot, port: p, ep0: Ring::new()?, eps: Vec::new() };
        let mps0 = match speed {
            2 | 1 => 8, // low and full speed start with 8 and get told the real size
            3 => 64,
            _ => 512,
        };
        let input = DmaPages::new(1)?;
        let cs = self.ctx_size;
        let dw = |ctx: usize, i: usize| input.ptr::<u32>(cs * ctx + i * 4);
        unsafe {
            write_volatile(dw(0, 1), 0b11); // add slot and ep0
            write_volatile(dw(1, 0), speed << 20 | 1 << 27);
            write_volatile(dw(1, 1), u32::from(p + 1) << 16);
            write_volatile(dw(2, 1), 3 << 1 | 4 << 3 | mps0 << 16); // 3 retries, control
            let deq = dev.ep0.dequeue();
            write_volatile(dw(2, 2), deq as u32);
            write_volatile(dw(2, 3), (deq >> 32) as u32);
            write_volatile(dw(2, 4), 8);
        }
        self.command([input.phys as u32, (input.phys >> 32) as u32, 0, TRB_ADDRESS << 10 | u32::from(slot) << 24])?;

        let desc = DmaPages::new(1)?;
        self.control(&mut dev, 0x80, 6, 0x0100, 0, 8, Some(desc.phys))?;
        let real_mps = match desc.bytes()[7] {
            n if speed >= 4 => 1u32 << n,
            n => u32::from(n),
        };
        if real_mps != mps0 && real_mps != 0 {
            unsafe {
                write_volatile(dw(0, 1), 0b10);
                write_volatile(dw(2, 1), 3 << 1 | 4 << 3 | real_mps << 16);
            }
            self.command([input.phys as u32, (input.phys >> 32) as u32, 0, TRB_EVALUATE << 10 | u32::from(slot) << 24])?;
        }

        // configuration descriptor, header first for the total length
        self.control(&mut dev, 0x80, 6, 0x0200, 0, 9, Some(desc.phys))?;
        let total = u16::from_le_bytes([desc.bytes()[2], desc.bytes()[3]]).min(4096);
        self.control(&mut dev, 0x80, 6, 0x0200, 0, total, Some(desc.phys))?;
        let config: Vec<u8> = desc.bytes()[..total as usize].to_vec();
        let config_value = config[5];
        self.control(&mut dev, 0x00, 9, u16::from(config_value), 0, 0, None)?;

        let mut max_dci = 1u32;
        for hid in hid_interfaces(&config) {
            let dci = (hid.endpoint & 0xf) * 2 + 1;
            let kind = if hid.subclass == 1 && hid.protocol == 1 {
                // boot keyboard: fixed 8 byte reports, no descriptor needed
                self.control(&mut dev, 0x21, 0x0b, 0, u16::from(hid.interface), 0, None);
                self.control(&mut dev, 0x21, 0x0a, 0, u16::from(hid.interface), 0, None); // idle 0
                Kind::Keyboard { last: [0; 8], repeat: None }
            } else {
                let len = hid.report_len.clamp(1, 4096);
                if self.control(&mut dev, 0x81, 6, 0x2200, u16::from(hid.interface), len, Some(desc.phys)).is_none() {
                    continue;
                }
                match parse_pointer(&desc.bytes()[..len as usize]) {
                    Some(ptr) => Kind::Pointer(ptr),
                    None => continue,
                }
            };
            // FS/LS intervals are in frames, HS/SS ones already an exponent of 125 us
            let interval = if speed <= 2 {
                (u32::from(hid.interval.max(1)) * 8).ilog2().clamp(3, 10)
            } else {
                u32::from(hid.interval.clamp(1, 16)) - 1
            };
            let ring = Ring::new()?;
            let mps = u32::from(hid.max_packet & 0x7ff);
            unsafe {
                input.bytes()[..cs * 34].fill(0);
                write_volatile(dw(0, 1), 1 | 1 << dci);
                max_dci = max_dci.max(u32::from(dci));
                write_volatile(dw(1, 0), speed << 20 | max_dci << 27);
                write_volatile(dw(1, 1), u32::from(p + 1) << 16);
                let e = dci as usize + 1;
                write_volatile(dw(e, 0), interval << 16);
                write_volatile(dw(e, 1), 3 << 1 | 7 << 3 | mps << 16); // interrupt in
                let deq = ring.dequeue();
                write_volatile(dw(e, 2), deq as u32);
                write_volatile(dw(e, 3), (deq >> 32) as u32);
                write_volatile(dw(e, 4), mps | mps << 16);
            }
            if self.command([input.phys as u32, (input.phys >> 32) as u32, 0, TRB_CONFIGURE << 10 | u32::from(slot) << 24]).is_none() {
                continue;
            }
            let what = if matches!(kind, Kind::Keyboard { .. }) { "keyboard" } else { "pointer" };
            kprintln!("usb: {what} on port {}", p + 1);
            let mut ep = Endpoint { dci, ring, buf: DmaPages::new(1)?, len: mps.clamp(1, 4096), kind };
            self.queue_in(slot, &mut ep);
            dev.eps.push(ep);
        }
        Some(dev)
    }

    /// One control transfer on endpoint 0. `data` is a DMA buffer for the data stage, its
    /// direction comes from `request_type`.
    fn control(&mut self, dev: &mut Device, request_type: u8, request: u8, value: u16, index: u16, len: u16, data: Option<u64>) -> Option<()> {
        let into_host = request_type & 0x80 != 0;
        let setup = u32::from(request_type) | u32::from(request) << 8 | u32::from(value) << 16;
        let trt = match (data.is_some() && len > 0, into_host) {
            (false, _) => 0,
            (true, false) => 2,
            (true, true) => 3,
        };
        dev.ep0.push([setup, u32::from(index) | u32::from(len) << 16, 8, TRB_SETUP << 10 | IDT | trt << 16]);
        if let Some(buf) = data.filter(|_| len > 0) {
            dev.ep0.push([buf as u32, (buf >> 32) as u32, u32::from(len), TRB_DATA << 10 | u32::from(into_host) << 16]);
        }
        let status_in = !(into_host && len > 0);
        let at = dev.ep0.push([0, 0, 0, TRB_STATUS << 10 | IOC | u32::from(status_in) << 16]);
        let slot = dev.slot;
        self.ring_doorbell(slot, 1);
        let ev = self.wait_event(1000, |e| {
            let ep0 = e.kind() == EV_TRANSFER && e.slot() == slot && (e.0[3] >> 16) & 0x1f == 1;
            ep0 && (e.pointer() == at || e.code() != CC_SUCCESS && e.code() != CC_SHORT)
        })?;
        if ev.code() == CC_SUCCESS || ev.code() == CC_SHORT {
            return Some(());
        }
        if ev.code() == CC_STALL {
            // a stalled control endpoint halts; reset it and skip past what we queued
            self.command([0, 0, 0, TRB_RESET_EP << 10 | 1 << 16 | u32::from(slot) << 24]);
            let deq = dev.ep0.dequeue();
            self.command([deq as u32, (deq >> 32) as u32, 0, TRB_SET_DEQUEUE << 10 | 1 << 16 | u32::from(slot) << 24]);
        }
        None
    }

    fn queue_in(&self, slot: u8, ep: &mut Endpoint) {
        let buf = ep.buf.phys;
        ep.ring.push([buf as u32, (buf >> 32) as u32, ep.len, TRB_NORMAL << 10 | IOC | 1 << 2]);
        self.ring_doorbell(slot, ep.dci);
    }

    /// An interrupt transfer finished: turn the report into input events and ask for the next.
    fn report(&mut self, ev: Trb) {
        let slot = ev.slot();
        let dci = ((ev.0[3] >> 16) & 0x1f) as u8;
        let Some(dev) = self.devices.iter_mut().find(|d| d.slot == slot) else { return };
        let Some(ep) = dev.eps.iter_mut().find(|e| e.dci == dci) else { return };
        if ev.code() == CC_SUCCESS || ev.code() == CC_SHORT {
            let got = ep.len.saturating_sub(ev.0[2] & 0xff_ffff) as usize;
            let data = &ep.buf.bytes()[..got];
            match &mut ep.kind {
                Kind::Keyboard { last, repeat } => keyboard_report(data, last, repeat),
                Kind::Pointer(p) => pointer_report(data, p),
            }
        }
        let buf = ep.buf.phys;
        let len = ep.len;
        ep.ring.push([buf as u32, (buf >> 32) as u32, len, TRB_NORMAL << 10 | IOC | 1 << 2]);
        unsafe { write_volatile(self.doorbells.add(slot as usize), u32::from(dci)) };
    }

    /// USB keyboards don't repeat on their own, so held keys repeat here: after 500 ms, then 30
    /// times a second, like a PC keyboard's defaults.
    fn autorepeat(&mut self) {
        let now = crate::arch::apic::monotonic_ns();
        for ep in self.devices.iter_mut().flat_map(|d| d.eps.iter_mut()) {
            if let Kind::Keyboard { repeat: Some((code, at)), .. } = &mut ep.kind
                && now >= *at
            {
                super::kbd::key(*code, 2);
                *at = now + 33_000_000;
            }
        }
    }
}

/// Asks the firmware to let go of the controller (it may be using it for its own USB keyboard
/// support) and turns off its SMIs.
fn take_from_bios(regs: *mut u8, mut ecp: usize) {
    while ecp != 0 {
        let at = unsafe { regs.add(ecp) as *mut u32 };
        let v = unsafe { read_volatile(at) };
        if v & 0xff == 1 {
            unsafe { write_volatile(at, v | 1 << 24) };
            if !wait_until(1000, || unsafe { read_volatile(at) } & 1 << 16 == 0) {
                kprintln!("usb: firmware won't let go of the controller, taking it anyway");
                unsafe { write_volatile(at, (read_volatile(at) & !(1 << 16)) | 1 << 24) };
            }
            let ctl = unsafe { at.add(1) };
            unsafe { write_volatile(ctl, (read_volatile(ctl) & 0xffff_1fee) | 0xe000_0000) };
            return;
        }
        let next = ((v >> 8) & 0xff) as usize * 4;
        ecp = if next == 0 { 0 } else { ecp + next };
    }
}

struct HidInterface {
    interface: u8,
    subclass: u8,
    protocol: u8,
    report_len: u16,
    endpoint: u8,
    max_packet: u16,
    interval: u8,
}

/// HID interfaces (alternate setting 0) that have an interrupt IN endpoint.
fn hid_interfaces(config: &[u8]) -> Vec<HidInterface> {
    let mut out = Vec::new();
    let mut cur: Option<HidInterface> = None;
    let mut i = 0;
    while i + 2 <= config.len() {
        let len = config[i] as usize;
        if len < 2 || i + len > config.len() {
            break;
        }
        let d = &config[i..i + len];
        match d[1] {
            4 if len >= 9 => {
                cur = (d[5] == 3 && d[3] == 0).then(|| HidInterface {
                    interface: d[2],
                    subclass: d[6],
                    protocol: d[7],
                    report_len: 0,
                    endpoint: 0,
                    max_packet: 0,
                    interval: 0,
                });
            }
            0x21 if len >= 9 => {
                if let Some(h) = &mut cur {
                    h.report_len = u16::from_le_bytes([d[7], d[8]]);
                }
            }
            5 if len >= 7 => {
                // interrupt, device to host
                if d[2] & 0x80 != 0 && d[3] & 3 == 3
                    && let Some(mut h) = cur.take()
                {
                    h.endpoint = d[2];
                    h.max_packet = u16::from_le_bytes([d[4], d[5]]);
                    h.interval = d[6];
                    out.push(h);
                }
            }
            _ => {}
        }
        i += len;
    }
    out
}

/// HID usage to Linux key code, for the keyboard page (same table as Linux's hid-input).
const USAGE_TO_KEY: [u8; 104] = [
    0, 0, 0, 0, 30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, //
    50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44, 2, 3, //
    4, 5, 6, 7, 8, 9, 10, 11, 28, 1, 14, 15, 57, 12, 13, 26, //
    27, 43, 43, 39, 40, 41, 51, 52, 53, 58, 59, 60, 61, 62, 63, 64, //
    65, 66, 67, 68, 87, 88, 99, 70, 119, 110, 102, 104, 111, 107, 109, 106, //
    105, 108, 103, 69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76, 77, 71, //
    72, 73, 82, 83, 86, 127, 116, 117,
];
/// Modifier bits of a boot report: left ctrl, shift, alt, meta, then the right ones.
const MODIFIER_KEYS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];

fn keyboard_report(data: &[u8], last: &mut [u8; 8], repeat: &mut Option<(u16, u64)>) {
    if data.len() < 8 {
        return;
    }
    let now: [u8; 8] = data[..8].try_into().unwrap();
    // all keys 1 means too many held at once, nothing in the report is trustworthy
    if now[2..].iter().all(|&k| k == 1) {
        return;
    }
    let code = |usage: u8| USAGE_TO_KEY.get(usage as usize).copied().filter(|&c| c != 0).map(u16::from);
    for bit in 0..8 {
        if (now[0] ^ last[0]) & 1 << bit != 0 {
            super::kbd::key(MODIFIER_KEYS[bit], i32::from(now[0] & 1 << bit != 0));
        }
    }
    for &u in last[2..].iter().filter(|u| **u > 3 && !now[2..].contains(u)) {
        if let Some(c) = code(u) {
            super::kbd::key(c, 0);
            if repeat.is_some_and(|(r, _)| r == c) {
                *repeat = None;
            }
        }
    }
    for &u in now[2..].iter().filter(|u| **u > 3 && !last[2..].contains(u)) {
        if let Some(c) = code(u) {
            super::kbd::key(c, 1);
            *repeat = Some((c, crate::arch::apic::monotonic_ns() + 500_000_000));
        }
    }
    *last = now;
}

fn pointer_report(data: &[u8], p: &mut Pointer) {
    let data = match p.report_id {
        Some(id) => match data.split_first() {
            Some((&got, rest)) if got == id => rest,
            _ => return,
        },
        None => data,
    };
    let field = |f: &Field| {
        let raw = bits(data, f.offset, f.size)?;
        // sign extend when the descriptor says values can go negative
        Some(if f.min < 0 && f.size < 32 && raw & 1 << (f.size - 1) != 0 { raw as i32 - (1 << f.size) } else { raw as i32 })
    };
    let screen = super::fb::size();
    for (axis, f) in [(0u16, p.x), (1, p.y)] {
        let Some(f) = f else { continue };
        let Some(v) = field(&f) else { continue };
        if f.relative {
            if v != 0 {
                emit(EV_REL, axis, v);
            }
        } else if let Some((w, h)) = screen {
            let span = if axis == 0 { w } else { h } as i64;
            let range = i64::from(f.max - f.min).max(1);
            let px = (i64::from(v - f.min).clamp(0, range) * (span - 1) / range) as i32;
            emit(EV_ABS, axis, px);
        }
    }
    if let Some(v) = p.wheel.as_ref().and_then(field)
        && v != 0
    {
        emit(EV_REL, 8, v);
    }
    if let Some((off, n)) = p.buttons {
        let b = bits(data, off, n.min(3)).unwrap_or(0);
        for i in 0..n.min(3) {
            if (b ^ p.last_buttons) & 1 << i != 0 {
                emit(EV_KEY, BTN_LEFT + i as u16, i32::from(b & 1 << i != 0));
            }
        }
        p.last_buttons = b;
    }
    sync();
}

/// `size` bits starting at bit `offset`, little endian like everything in HID.
fn bits(data: &[u8], offset: u32, size: u32) -> Option<u32> {
    if size == 0 || size > 32 || (offset + size).div_ceil(8) as usize > data.len() {
        return None;
    }
    let mut v = 0u64;
    for i in 0..(offset % 8 + size).div_ceil(8) {
        v |= u64::from(data[(offset / 8 + i) as usize]) << (8 * i);
    }
    Some(((v >> (offset % 8)) & ((1u64 << size) - 1)) as u32)
}

/// Walks a report descriptor looking for a mouse or tablet: buttons, X, Y and a wheel in the
/// input report of one report ID. Gives up if there's no X and Y.
fn parse_pointer(desc: &[u8]) -> Option<Pointer> {
    #[derive(Clone, Copy, Default)]
    struct Globals {
        page: u32,
        min: i32,
        max: i32,
        size: u32,
        count: u32,
        id: u8,
    }
    let mut g = Globals::default();
    let mut stack: Vec<Globals> = Vec::new();
    let mut usages: Vec<u32> = Vec::new();
    let mut range: Option<(u32, u32)> = None;
    // bit offset per report ID seen so far
    let mut offsets: Vec<(u8, u32)> = Vec::new();
    let mut found: Option<Pointer> = None;
    let mut i = 0;
    while i < desc.len() {
        let prefix = desc[i];
        if prefix == 0xfe {
            // long item, never used for anything we care about
            let len = *desc.get(i + 1)? as usize;
            i += 3 + len;
            continue;
        }
        let size = [0, 1, 2, 4][(prefix & 3) as usize];
        let raw = desc.get(i + 1..i + 1 + size)?;
        let mut u = 0u32;
        for (k, b) in raw.iter().enumerate() {
            u |= u32::from(*b) << (8 * k);
        }
        let s = match size {
            1 => i32::from(raw[0] as i8),
            2 => i32::from(u as u16 as i16),
            4 => u as i32,
            _ => 0,
        };
        i += 1 + size;
        let tag = prefix >> 4;
        match (prefix >> 2) & 3 {
            1 => match tag {
                0 => g.page = u,
                1 => g.min = s,
                // logical max is unsigned when min isn't negative
                2 => g.max = if g.min >= 0 { u as i32 } else { s },
                7 => g.size = u,
                8 => g.id = u as u8,
                9 => g.count = u,
                10 => stack.push(g),
                11 => g = stack.pop().unwrap_or_default(),
                _ => {}
            },
            2 => match tag {
                0 => usages.push(if size == 4 { u } else { g.page << 16 | u }),
                1 => range = Some((g.page << 16 | u, range.map_or(0, |r| r.1))),
                2 => range = Some((range.map_or(0, |r| r.0), g.page << 16 | u)),
                _ => {}
            },
            0 => {
                if tag == 8 {
                    let entry = match offsets.iter_mut().find(|(id, _)| *id == g.id) {
                        Some(e) => e,
                        None => {
                            offsets.push((g.id, 0));
                            offsets.last_mut().unwrap()
                        }
                    };
                    let start = entry.1;
                    entry.1 += g.size * g.count;
                    let constant = u & 1 != 0;
                    let variable = u & 2 != 0;
                    if !constant && variable {
                        let p = found.get_or_insert_with(|| Pointer { report_id: (g.id != 0).then_some(g.id), ..Default::default() });
                        if p.report_id.unwrap_or(0) == g.id {
                            for k in 0..g.count {
                                let usage = match range {
                                    Some((lo, hi)) if lo + k <= hi => lo + k,
                                    _ => usages.get(k as usize).or(usages.last()).copied().unwrap_or(0),
                                };
                                let f = Field { offset: start + k * g.size, size: g.size, min: g.min, max: g.max, relative: u & 4 != 0 };
                                match usage {
                                    0x0009_0001 if p.buttons.is_none() => p.buttons = Some((f.offset, g.count.min(3))),
                                    0x0001_0030 => p.x = Some(f),
                                    0x0001_0031 => p.y = Some(f),
                                    0x0001_0038 => p.wheel = Some(f),
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                usages.clear();
                range = None;
            }
            _ => {}
        }
        // the found pointer locks onto the first report ID that had anything; a later one
        // without X and Y but with them in another ID starts over
        if let Some(p) = &found
            && p.x.is_none()
            && p.y.is_none()
            && p.buttons.is_none()
        {
            found = None;
        }
    }
    found.filter(|p| p.x.is_some() && p.y.is_some())
}
