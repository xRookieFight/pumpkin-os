//! Disks. Every driver turns its controller into `BlockDevice`s, and the FAT layer picks one.

mod ahci;
mod nvme;
mod virtio_blk;
mod virtio_scsi;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::mm::{frame, hhdm, phys_to_virt};

#[derive(Debug)]
pub struct IoError;

/// A disk addressed in its own blocks.
///
/// `buf` for read and write must sit inside one page aligned 4 KiB frame (the FAT cache only
/// ever hands over whole cache pages), so drivers can DMA straight into it with a single
/// physical address and no bounce buffer.
pub trait BlockDevice: Send {
    fn name(&self) -> &str;
    fn block_size(&self) -> usize;
    fn blocks(&self) -> u64;
    fn read(&mut self, block: u64, buf: &mut [u8]) -> Result<(), IoError>;
    fn write(&mut self, block: u64, buf: &[u8]) -> Result<(), IoError>;
    fn flush(&mut self) -> Result<(), IoError>;
}

/// Every disk on every supported controller, in a stable order: virtio-blk, virtio-scsi,
/// NVMe, then AHCI.
pub fn probe() -> Vec<Box<dyn BlockDevice>> {
    let mut disks: Vec<Box<dyn BlockDevice>> = Vec::new();
    disks.extend(virtio_blk::probe());
    disks.extend(virtio_scsi::probe());
    disks.extend(nvme::probe());
    disks.extend(ahci::probe());
    for d in &disks {
        kprintln!("block: {} {} MiB ({} byte blocks)", d.name(), d.blocks() * d.block_size() as u64 >> 20, d.block_size());
    }
    disks
}

/// Physical address of a buffer in HHDM memory (kernel heap, frames).
pub fn phys_of(p: *const u8) -> u64 {
    p as u64 - hhdm()
}

/// A zeroed, page aligned chunk of physically contiguous memory for queues and descriptors.
pub struct DmaPages {
    pub phys: u64,
    pages: usize,
}

impl DmaPages {
    pub fn new(pages: usize) -> Option<Self> {
        Some(Self { phys: frame::alloc_zeroed(pages)?, pages })
    }

    pub fn ptr<T>(&self, offset: usize) -> *mut T {
        unsafe { phys_to_virt(self.phys).add(offset) as *mut T }
    }

    pub fn bytes(&self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(phys_to_virt(self.phys), self.pages * 4096) }
    }
}

impl Drop for DmaPages {
    fn drop(&mut self) {
        frame::free(self.phys, self.pages);
    }
}

fn label(kind: &str, n: usize) -> String {
    alloc::format!("{kind}{n}")
}
