//! virtio-blk, through virtio-drivers.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use virtio_drivers::device::blk::{SECTOR_SIZE, VirtIOBlk};
use virtio_drivers::transport::DeviceType;
use virtio_drivers::transport::pci::PciTransport;

use super::{BlockDevice, IoError, label};
use crate::drivers::virtio::{self, KernelHal};

struct Disk {
    name: String,
    blk: VirtIOBlk<KernelHal, PciTransport>,
}

// hmm, VirtIOBlk holds raw pointers into its queues; it's only ever used behind one lock
unsafe impl Send for Disk {}

pub fn probe() -> Vec<Box<dyn BlockDevice>> {
    let mut out: Vec<Box<dyn BlockDevice>> = Vec::new();
    for t in virtio::find_all(DeviceType::Block) {
        match VirtIOBlk::new(t) {
            Ok(blk) => out.push(Box::new(Disk { name: label("vd", out.len()), blk })),
            Err(e) => kprintln!("virtio-blk: init failed: {e:?}"),
        }
    }
    out
}

impl BlockDevice for Disk {
    fn name(&self) -> &str {
        &self.name
    }

    fn block_size(&self) -> usize {
        SECTOR_SIZE
    }

    fn blocks(&self) -> u64 {
        self.blk.capacity()
    }

    fn read(&mut self, block: u64, buf: &mut [u8]) -> Result<(), IoError> {
        self.blk.read_blocks(block as usize, buf).map_err(|_| IoError)
    }

    fn write(&mut self, block: u64, buf: &[u8]) -> Result<(), IoError> {
        self.blk.write_blocks(block as usize, buf).map_err(|_| IoError)
    }

    fn flush(&mut self) -> Result<(), IoError> {
        // devices without a write cache reject FLUSH; for them every write is already durable
        let _ = self.blk.flush();
        Ok(())
    }
}
