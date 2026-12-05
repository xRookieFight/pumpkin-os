//! Realtek RTL8169/8168/8111/8101 gigabit (the r8169 family), descriptor ring mode, polled.
//! QEMU has no model of these chips, so this one is written from the datasheet with no
//! emulator to run it against.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};

use super::{FRAME_MAX, Nic};
use crate::drivers::block::DmaPages;
use crate::drivers::pci;
use crate::mm::map_mmio;

const IDR0: usize = 0x00;
const MAR0: usize = 0x08;
const TNPDS: usize = 0x20;
const CHIP_CMD: usize = 0x37;
const TX_POLL: usize = 0x38;
const INTR_MASK: usize = 0x3c;
const INTR_STATUS: usize = 0x3e;
const TX_CONFIG: usize = 0x40;
const RX_CONFIG: usize = 0x44;
const CFG9346: usize = 0x50;
const RX_MAX_SIZE: usize = 0xda;
const CPLUS_CMD: usize = 0xe0;
const RDSAR: usize = 0xe4;
const MAX_TX_SIZE: usize = 0xec;

const CMD_RESET: u8 = 1 << 4;
const CMD_RX_ENABLE: u8 = 1 << 3;
const CMD_TX_ENABLE: u8 = 1 << 2;
const CFG_UNLOCK: u8 = 0xc0;
const POLL_NORMAL: u8 = 1 << 6;

const OWN: u32 = 1 << 31;
const EOR: u32 = 1 << 30;
const FS: u32 = 1 << 29;
const LS: u32 = 1 << 28;

/// 256 descriptors of 16 bytes per page.
const RING: usize = 256;
const BUF: usize = 2048;

const IDS: &[u16] = &[0x8161, 0x8162, 0x8167, 0x8168, 0x8169, 0x8136, 0x4300, 0x4302];

struct Card {
    regs: *mut u8,
    mac: [u8; 6],
    rx_ring: DmaPages,
    rx_bufs: DmaPages,
    rx_next: usize,
    tx_ring: DmaPages,
    tx_bufs: DmaPages,
    tx_next: usize,
}

// hmm, raw MMIO pointer; the card only ever lives behind the NET lock
unsafe impl Send for Card {}

pub fn probe() -> Option<Box<dyn Nic>> {
    let (df, info) = pci::devices()
        .into_iter()
        .find(|(_, i)| (i.vendor_id == 0x10ec || i.vendor_id == 0x1186) && IDS.contains(&i.device_id))?;
    pci::enable(df);
    // the register window is BAR 2 on PCIe parts and BAR 1 on the old PCI 8169
    let (bar, size) = (0..6).find_map(|i| pci::memory_bar(df, i))?;
    let card = Card::new(map_mmio(bar, size.max(0x100)));
    if card.is_none() {
        kprintln!("r8169: {:04x} at {df} didn't come up", info.device_id);
    }
    card.map(|c| Box::new(c) as Box<dyn Nic>)
}

impl Card {
    fn r8(&self, off: usize) -> u8 {
        unsafe { read_volatile(self.regs.add(off)) }
    }
    fn w8(&self, off: usize, v: u8) {
        unsafe { write_volatile(self.regs.add(off), v) }
    }
    fn w16(&self, off: usize, v: u16) {
        unsafe { write_volatile(self.regs.add(off) as *mut u16, v) }
    }
    fn r16(&self, off: usize) -> u16 {
        unsafe { read_volatile(self.regs.add(off) as *const u16) }
    }
    fn w32(&self, off: usize, v: u32) {
        unsafe { write_volatile(self.regs.add(off) as *mut u32, v) }
    }

    fn new(regs: *mut u8) -> Option<Self> {
        let mut c = Card {
            regs,
            mac: [0; 6],
            rx_ring: DmaPages::new(1)?,
            rx_bufs: DmaPages::new(RING * BUF / 4096)?,
            rx_next: 0,
            tx_ring: DmaPages::new(1)?,
            tx_bufs: DmaPages::new(RING * BUF / 4096)?,
            tx_next: 0,
        };
        c.w8(CHIP_CMD, CMD_RESET);
        let mut reset = false;
        for _ in 0..1_000_000 {
            if c.r8(CHIP_CMD) & CMD_RESET == 0 {
                reset = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !reset {
            return None;
        }
        for i in 0..6 {
            c.mac[i] = c.r8(IDR0 + i);
        }

        for i in 0..RING {
            let eor = if i == RING - 1 { EOR } else { 0 };
            let d: *mut u32 = c.rx_ring.ptr(i * 16);
            unsafe {
                write_volatile(d, OWN | eor | BUF as u32);
                write_volatile(d.add(1), 0);
                write_volatile(d.add(2) as *mut u64, c.rx_bufs.phys + (i * BUF) as u64);
            }
            let t: *mut u32 = c.tx_ring.ptr(i * 16);
            unsafe { write_volatile(t, eor) };
        }

        c.w8(CFG9346, CFG_UNLOCK);
        // C+ mode with PCI multiple read/write, needed for descriptor DMA on the 8169
        c.w16(CPLUS_CMD, c.r16(CPLUS_CMD) | 1 << 3);
        c.w16(RX_MAX_SIZE, BUF as u16);
        c.w8(MAX_TX_SIZE, 0x3b);
        c.w32(TNPDS, c.tx_ring.phys as u32);
        c.w32(TNPDS + 4, (c.tx_ring.phys >> 32) as u32);
        c.w32(RDSAR, c.rx_ring.phys as u32);
        c.w32(RDSAR + 4, (c.rx_ring.phys >> 32) as u32);
        c.w8(CHIP_CMD, CMD_RX_ENABLE | CMD_TX_ENABLE);
        // standard interframe gap, unlimited DMA bursts
        c.w32(TX_CONFIG, 3 << 24 | 7 << 8);
        // no rx FIFO threshold, unlimited DMA, accept broadcast, multicast and our own address
        c.w32(RX_CONFIG, 7 << 13 | 7 << 8 | 1 << 3 | 1 << 2 | 1 << 1);
        c.w32(MAR0, u32::MAX);
        c.w32(MAR0 + 4, u32::MAX);
        c.w16(INTR_MASK, 0);
        c.w16(INTR_STATUS, 0xffff);
        c.w8(CFG9346, 0);
        Some(c)
    }
}

impl Nic for Card {
    fn kind(&self) -> &'static str {
        "r8169"
    }

    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn receive(&mut self) -> Option<Vec<u8>> {
        let d: *mut u32 = self.rx_ring.ptr(self.rx_next * 16);
        let opts = unsafe { read_volatile(d) };
        if opts & OWN != 0 {
            return None;
        }
        // whole frames only (first and last segment), length includes the 4 byte CRC
        let frame = (opts & (FS | LS) == FS | LS).then(|| {
            let len = ((opts & 0x3fff) as usize).saturating_sub(4).min(BUF);
            self.rx_bufs.bytes()[self.rx_next * BUF..][..len].to_vec()
        });
        let eor = if self.rx_next == RING - 1 { EOR } else { 0 };
        unsafe { write_volatile(d, OWN | eor | BUF as u32) };
        self.rx_next = (self.rx_next + 1) % RING;
        // a frame we dropped still frees the slot; the caller polls again for the next one
        Some(frame.unwrap_or_default())
    }

    fn can_send(&self) -> bool {
        let d: *mut u32 = self.tx_ring.ptr(self.tx_next * 16);
        unsafe { read_volatile(d) & OWN == 0 }
    }

    fn send(&mut self, frame: &[u8]) {
        if !self.can_send() {
            return;
        }
        let len = frame.len().min(FRAME_MAX);
        self.tx_bufs.bytes()[self.tx_next * BUF..][..len].copy_from_slice(&frame[..len]);
        let d: *mut u32 = self.tx_ring.ptr(self.tx_next * 16);
        let eor = if self.tx_next == RING - 1 { EOR } else { 0 };
        unsafe {
            write_volatile(d.add(2) as *mut u64, self.tx_bufs.phys + (self.tx_next * BUF) as u64);
            write_volatile(d.add(1), 0);
            write_volatile(d, OWN | eor | FS | LS | len as u32);
        }
        self.tx_next = (self.tx_next + 1) % RING;
        self.w8(TX_POLL, POLL_NORMAL);
    }
}
