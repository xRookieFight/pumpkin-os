//! AHCI (SATA): every port with a disk behind it, one command slot each, polled. ATAPI drives
//! (like the CD the ISO boots from) are skipped.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};

use super::{BlockDevice, DmaPages, IoError, label, phys_of};
use crate::drivers::pci;
use crate::mm::map_mmio;

const GHC: usize = 0x04;
const PI: usize = 0x0c;
const GHC_AE: u32 = 1 << 31;

// per port registers, relative to 0x100 + port * 0x80
const P_CLB: usize = 0x00;
const P_FB: usize = 0x08;
const P_IS: usize = 0x10;
const P_CMD: usize = 0x18;
const P_TFD: usize = 0x20;
const P_SIG: usize = 0x24;
const P_SSTS: usize = 0x28;
const P_SERR: usize = 0x30;
const P_CI: usize = 0x38;

const CMD_ST: u32 = 1;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;

const SIG_ATA: u32 = 0x0000_0101;
const TFD_ERR: u32 = 1;
const TFD_BUSY: u32 = 0x88;
const IS_TFES: u32 = 1 << 30;

const ATA_IDENTIFY: u8 = 0xec;
const ATA_READ_DMA_EXT: u8 = 0x25;
const ATA_WRITE_DMA_EXT: u8 = 0x35;
const ATA_FLUSH_CACHE_EXT: u8 = 0xea;

struct Port {
    regs: *mut u8,
    /// Command list (slot 0 only), received FIS area and the command table, one page each.
    list: DmaPages,
    fis: DmaPages,
    table: DmaPages,
}

struct Disk {
    name: String,
    port: Port,
    blocks: u64,
}

// hmm, raw MMIO pointer; a disk is only ever used behind the FAT lock
unsafe impl Send for Disk {}

impl Port {
    fn r(&self, off: usize) -> u32 {
        unsafe { read_volatile(self.regs.add(off) as *const u32) }
    }
    fn w(&self, off: usize, v: u32) {
        unsafe { write_volatile(self.regs.add(off) as *mut u32, v) }
    }

    fn wait(&self, off: usize, mask: u32, set: bool) -> bool {
        for _ in 0..50_000_000u32 {
            if (self.r(off) & mask != 0) == set {
                return true;
            }
            core::hint::spin_loop();
        }
        false
    }

    fn start(&self) -> bool {
        // stop the engines before pointing them at our memory
        self.w(P_CMD, self.r(P_CMD) & !(CMD_ST | CMD_FRE));
        if !self.wait(P_CMD, CMD_CR | CMD_FR, false) {
            return false;
        }
        self.w(P_CLB, self.list.phys as u32);
        self.w(P_CLB + 4, (self.list.phys >> 32) as u32);
        self.w(P_FB, self.fis.phys as u32);
        self.w(P_FB + 4, (self.fis.phys >> 32) as u32);
        self.w(P_SERR, u32::MAX);
        self.w(P_IS, u32::MAX);
        self.w(P_CMD, self.r(P_CMD) | CMD_FRE);
        self.w(P_CMD, self.r(P_CMD) | CMD_ST);
        true
    }

    /// One ATA command with an optional data buffer. `lba` and `count` are in 512 byte sectors.
    fn ata(&self, command: u8, lba: u64, count: u16, data: Option<(u64, usize)>, write: bool) -> Result<(), IoError> {
        if !self.wait(P_TFD, TFD_BUSY, false) {
            return Err(IoError);
        }
        let table = self.table.bytes();
        table[..128].fill(0);
        // register host to device FIS
        let fis = &mut table[..20];
        fis[0] = 0x27;
        fis[1] = 0x80; // this is a command
        fis[2] = command;
        fis[4] = lba as u8;
        fis[5] = (lba >> 8) as u8;
        fis[6] = (lba >> 16) as u8;
        fis[7] = 0x40; // LBA mode
        fis[8] = (lba >> 24) as u8;
        fis[9] = (lba >> 32) as u8;
        fis[10] = (lba >> 40) as u8;
        fis[12] = count as u8;
        fis[13] = (count >> 8) as u8;
        let prdts = if let Some((phys, len)) = data {
            let e = &mut table[128..144];
            e[..8].copy_from_slice(&phys.to_le_bytes());
            e[8..12].fill(0);
            e[12..16].copy_from_slice(&((len as u32 - 1) & 0x3f_ffff).to_le_bytes());
            1u32
        } else {
            0
        };
        // command header for slot 0: 5 dword FIS, write flag, PRDT count, table address
        let header = self.list.bytes();
        let dw0 = 5 | if write { 1 << 6 } else { 0 } | prdts << 16;
        header[..4].copy_from_slice(&dw0.to_le_bytes());
        header[4..8].fill(0);
        header[8..16].copy_from_slice(&self.table.phys.to_le_bytes());

        self.w(P_IS, u32::MAX);
        self.w(P_CI, 1);
        for _ in 0..200_000_000u32 {
            if self.r(P_CI) & 1 == 0 {
                break;
            }
            if self.r(P_IS) & IS_TFES != 0 {
                return Err(IoError);
            }
            core::hint::spin_loop();
        }
        if self.r(P_CI) & 1 != 0 || self.r(P_TFD) & TFD_ERR != 0 {
            return Err(IoError);
        }
        Ok(())
    }
}

pub fn probe() -> Vec<Box<dyn BlockDevice>> {
    let mut out: Vec<Box<dyn BlockDevice>> = Vec::new();
    for df in pci::find_class(0x01, 0x06, Some(0x01)) {
        pci::enable(df);
        let Some((bar, size)) = pci::memory_bar(df, 5) else { continue };
        let abar = map_mmio(bar, size.max(0x1100));
        let hba = |off: usize| unsafe { abar.add(off) as *mut u32 };
        unsafe { write_volatile(hba(GHC), read_volatile(hba(GHC)) | GHC_AE) };
        let implemented = unsafe { read_volatile(hba(PI)) };
        for p in 0..32 {
            if implemented & (1 << p) == 0 {
                continue;
            }
            let regs = unsafe { abar.add(0x100 + p * 0x80) };
            if let Some(d) = disk_at(regs, out.len()) {
                out.push(Box::new(d));
            }
        }
    }
    out
}

fn disk_at(regs: *mut u8, n: usize) -> Option<Disk> {
    let port = Port { regs, list: DmaPages::new(1)?, fis: DmaPages::new(1)?, table: DmaPages::new(1)? };
    // device present and the PHY talking, and an ATA disk rather than ATAPI
    if port.r(P_SSTS) & 0xf != 3 || port.r(P_SIG) != SIG_ATA {
        return None;
    }
    if !port.start() {
        return None;
    }
    let id = DmaPages::new(1)?;
    port.ata(ATA_IDENTIFY, 0, 0, Some((id.phys, 512)), false).ok()?;
    let w = |i: usize| u64::from(u16::from_le_bytes([id.bytes()[i * 2], id.bytes()[i * 2 + 1]]));
    // LBA48 sector count, words 100-103
    let blocks = w(100) | w(101) << 16 | w(102) << 32 | w(103) << 48;
    if blocks == 0 {
        return None;
    }
    Some(Disk { name: label("sata", n), port, blocks })
}

impl BlockDevice for Disk {
    fn name(&self) -> &str {
        &self.name
    }

    fn block_size(&self) -> usize {
        512
    }

    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn read(&mut self, block: u64, buf: &mut [u8]) -> Result<(), IoError> {
        let count = (buf.len() / 512) as u16;
        self.port.ata(ATA_READ_DMA_EXT, block, count, Some((phys_of(buf.as_ptr()), buf.len())), false)
    }

    fn write(&mut self, block: u64, buf: &[u8]) -> Result<(), IoError> {
        let count = (buf.len() / 512) as u16;
        self.port.ata(ATA_WRITE_DMA_EXT, block, count, Some((phys_of(buf.as_ptr()), buf.len())), true)
    }

    fn flush(&mut self) -> Result<(), IoError> {
        self.port.ata(ATA_FLUSH_CACHE_EXT, 0, 0, None, false)
    }
}
