//! Intel PRO/1000 (e1000) and its PCIe successors (e1000e: 82574, 8257x, I217/I218/I219), which
//! share the legacy descriptor format and the registers we need. Polled, no interrupts.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};

use super::{FRAME_MAX, Nic};
use crate::drivers::block::DmaPages;
use crate::drivers::pci;
use crate::mm::map_mmio;

const CTRL: usize = 0x0000;
const EERD: usize = 0x0014;
const IMC: usize = 0x00d8;
const RCTL: usize = 0x0100;
const TCTL: usize = 0x0400;
const TIPG: usize = 0x0410;
const RDBAL: usize = 0x2800;
const RDBAH: usize = 0x2804;
const RDLEN: usize = 0x2808;
const RDH: usize = 0x2810;
const RDT: usize = 0x2818;
const TDBAL: usize = 0x3800;
const TDBAH: usize = 0x3804;
const TDLEN: usize = 0x3808;
const TDH: usize = 0x3810;
const TDT: usize = 0x3818;
const MTA: usize = 0x5200;
const RAL0: usize = 0x5400;
const RAH0: usize = 0x5404;

const CTRL_ASDE: u32 = 1 << 5;
const CTRL_SLU: u32 = 1 << 6;
const CTRL_RST: u32 = 1 << 26;

const RCTL_EN: u32 = 1 << 1;
const RCTL_BAM: u32 = 1 << 15;
const RCTL_SECRC: u32 = 1 << 26;

const TCTL_EN: u32 = 1 << 1;
const TCTL_PSP: u32 = 1 << 3;

const DESC_DD: u8 = 1;
const TX_EOP: u8 = 1;
const TX_IFCS: u8 = 1 << 1;
const TX_RS: u8 = 1 << 3;

/// 256 descriptors of 16 bytes fill one page; buffers are 2 KiB, two per page.
const RING: usize = 256;
const BUF: usize = 2048;

/// Device ids that take the e1000 legacy programming model.
const IDS: &[u16] = &[
    0x100e, 0x100f, 0x1004, 0x1008, 0x100c, 0x1010, 0x1011, 0x1015, 0x1016, 0x1017, 0x101e, 0x1026, 0x1076,
    0x1079, 0x107c, 0x105e, 0x105f, 0x10a4, 0x10bc, 0x10b9, 0x10d3, 0x10f6, 0x10ea, 0x10eb, 0x10ef, 0x10f0,
    0x1502, 0x1503, 0x153a, 0x153b, 0x155a, 0x1559, 0x15a0, 0x15a1, 0x15a2, 0x15a3, 0x156f, 0x1570, 0x15b7,
    0x15b8, 0x15b9, 0x15bb, 0x15bc, 0x15bd, 0x15be, 0x15d6, 0x15d7, 0x15d8, 0x15e3, 0x0d4c, 0x0d4d, 0x0d4e,
    0x0d4f, 0x0d53, 0x0d55, 0x15f9, 0x15fa, 0x15fb, 0x15fc, 0x1a1c, 0x1a1d, 0x1a1e, 0x1a1f,
];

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
    let (df, info) = pci::devices().into_iter().find(|(_, i)| i.vendor_id == 0x8086 && IDS.contains(&i.device_id))?;
    pci::enable(df);
    let (bar, size) = pci::memory_bar(df, 0)?;
    let card = Card::new(map_mmio(bar, size.max(0x20000)));
    if card.is_none() {
        kprintln!("e1000: {:04x} at {df} didn't come up", info.device_id);
    }
    card.map(|c| Box::new(c) as Box<dyn Nic>)
}

impl Card {
    fn r(&self, off: usize) -> u32 {
        unsafe { read_volatile(self.regs.add(off) as *const u32) }
    }
    fn w(&self, off: usize, v: u32) {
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
        c.w(IMC, u32::MAX);
        c.w(CTRL, c.r(CTRL) | CTRL_RST);
        for _ in 0..1_000_000 {
            if c.r(CTRL) & CTRL_RST == 0 {
                break;
            }
            core::hint::spin_loop();
        }
        c.w(IMC, u32::MAX);
        c.w(CTRL, c.r(CTRL) | CTRL_SLU | CTRL_ASDE);

        c.mac = c.read_mac()?;
        for i in 0..128 {
            c.w(MTA + i * 4, 0);
        }

        for i in 0..RING {
            let d: *mut u64 = c.rx_ring.ptr(i * 16);
            unsafe {
                write_volatile(d, c.rx_bufs.phys + (i * BUF) as u64);
                write_volatile(d.add(1), 0);
            }
            // transmit descriptors start out done, so every slot reads as free
            let t: *mut u8 = c.tx_ring.ptr(i * 16);
            unsafe { write_volatile(t.add(12), DESC_DD) };
        }
        c.w(RDBAL, c.rx_ring.phys as u32);
        c.w(RDBAH, (c.rx_ring.phys >> 32) as u32);
        c.w(RDLEN, (RING * 16) as u32);
        c.w(RDH, 0);
        c.w(RDT, (RING - 1) as u32);
        // 2048 byte buffers are BSIZE 00 without BSEX, the default
        c.w(RCTL, RCTL_EN | RCTL_BAM | RCTL_SECRC);

        c.w(TDBAL, c.tx_ring.phys as u32);
        c.w(TDBAH, (c.tx_ring.phys >> 32) as u32);
        c.w(TDLEN, (RING * 16) as u32);
        c.w(TDH, 0);
        c.w(TDT, 0);
        // collision threshold 0x0f, collision distance 0x40, recommended IPG for copper
        c.w(TCTL, TCTL_EN | TCTL_PSP | 0x0f << 4 | 0x40 << 12);
        c.w(TIPG, 0x0060_200a);
        Some(c)
    }

    /// The EEPROM loads the address into receive address 0 at reset on every part we match;
    /// older 8254x without that get it read from the EEPROM directly.
    fn read_mac(&self) -> Option<[u8; 6]> {
        let (lo, hi) = (self.r(RAL0), self.r(RAH0));
        if lo != 0 || hi & 0xffff != 0 {
            let mut m = [0u8; 6];
            m[..4].copy_from_slice(&lo.to_le_bytes());
            m[4..].copy_from_slice(&(hi as u16).to_le_bytes());
            self.w(RAH0, hi | 1 << 31); // address valid
            return Some(m);
        }
        let mut m = [0u8; 6];
        for word in 0..3u32 {
            self.w(EERD, 1 | word << 8);
            let mut v = None;
            for _ in 0..1_000_000 {
                let r = self.r(EERD);
                if r & 1 << 4 != 0 {
                    v = Some((r >> 16) as u16);
                    break;
                }
            }
            let v = v?;
            m[word as usize * 2..][..2].copy_from_slice(&v.to_le_bytes());
        }
        self.w(RAL0, u32::from_le_bytes(m[..4].try_into().unwrap()));
        self.w(RAH0, u32::from(u16::from_le_bytes([m[4], m[5]])) | 1 << 31);
        Some(m)
    }
}

impl Nic for Card {
    fn kind(&self) -> &'static str {
        "e1000"
    }

    fn mac(&self) -> [u8; 6] {
        self.mac
    }

    fn receive(&mut self) -> Option<Vec<u8>> {
        let d: *mut u8 = self.rx_ring.ptr(self.rx_next * 16);
        let status = unsafe { read_volatile(d.add(12)) };
        if status & DESC_DD == 0 {
            return None;
        }
        let len = unsafe { read_volatile(d.add(8) as *const u16) } as usize;
        let buf = &self.rx_bufs.bytes()[self.rx_next * BUF..][..len.min(BUF)];
        let frame = buf.to_vec();
        unsafe { write_volatile(d.add(12), 0) };
        // give the slot back: the tail points at the last descriptor the card may fill
        self.w(RDT, self.rx_next as u32);
        self.rx_next = (self.rx_next + 1) % RING;
        Some(frame)
    }

    fn can_send(&self) -> bool {
        let d: *mut u8 = self.tx_ring.ptr(self.tx_next * 16);
        unsafe { read_volatile(d.add(12)) & DESC_DD != 0 }
    }

    fn send(&mut self, frame: &[u8]) {
        if !self.can_send() {
            return;
        }
        let len = frame.len().min(FRAME_MAX);
        self.tx_bufs.bytes()[self.tx_next * BUF..][..len].copy_from_slice(&frame[..len]);
        let d: *mut u8 = self.tx_ring.ptr(self.tx_next * 16);
        unsafe {
            write_volatile(d as *mut u64, self.tx_bufs.phys + (self.tx_next * BUF) as u64);
            write_volatile(d.add(8) as *mut u16, len as u16);
            write_volatile(d.add(11), TX_EOP | TX_IFCS | TX_RS);
            write_volatile(d.add(12), 0);
        }
        self.tx_next = (self.tx_next + 1) % RING;
        self.w(TDT, self.tx_next as u32);
    }
}
