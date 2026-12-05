//! Glue between virtio-drivers and our memory management.

use alloc::vec::Vec;
use core::ptr::NonNull;

use virtio_drivers::transport::pci::PciTransport;
use virtio_drivers::transport::pci::bus::Command;
use virtio_drivers::transport::{DeviceType, Transport};
use virtio_drivers::{BufferDirection, Hal, PhysAddr};

use super::pci;
use crate::mm::{self, frame};

/// The first PCI virtio device of type `ty`, bus mastering on and ready for its driver.
pub fn find(ty: DeviceType) -> Option<PciTransport> {
    find_all(ty).into_iter().next()
}

/// Every PCI virtio device of type `ty`.
pub fn find_all(ty: DeviceType) -> Vec<PciTransport> {
    let mut root = pci::root();
    let mut out = Vec::new();
    for (df, info) in pci::devices() {
        if virtio_drivers::transport::pci::virtio_device_type(&info) != Some(ty) {
            continue;
        }
        root.set_command(df, Command::IO_SPACE | Command::MEMORY_SPACE | Command::BUS_MASTER);
        match PciTransport::new::<KernelHal, _>(&mut root, df) {
            Ok(t) if t.device_type() == ty => out.push(t),
            Ok(_) => {}
            Err(e) => kprintln!("virtio: {df} looks like a {ty:?} but won't talk: {e:?}"),
        }
    }
    out
}

pub struct KernelHal;

unsafe impl Hal for KernelHal {
    fn dma_alloc(pages: usize, _dir: BufferDirection) -> (PhysAddr, NonNull<u8>) {
        let phys = frame::alloc_zeroed(pages).expect("out of memory for virtio dma");
        (phys as PhysAddr, NonNull::new(mm::phys_to_virt(phys)).unwrap())
    }

    unsafe fn dma_dealloc(paddr: PhysAddr, _vaddr: NonNull<u8>, pages: usize) -> i32 {
        frame::free(paddr as u64, pages);
        0
    }

    unsafe fn mmio_phys_to_virt(paddr: PhysAddr, size: usize) -> NonNull<u8> {
        NonNull::new(mm::map_mmio(paddr as u64, size as u64)).unwrap()
    }

    unsafe fn share(buffer: NonNull<[u8]>, _dir: BufferDirection) -> PhysAddr {
        // buffers come from the kernel heap or a dma_alloc, both are plain HHDM memory and the
        // heap is one physically contiguous run, so the translation is just an offset
        let virt = buffer.as_ptr() as *mut u8 as u64;
        debug_assert!(virt >= mm::hhdm());
        (virt - mm::hhdm()) as PhysAddr
    }

    unsafe fn unshare(_paddr: PhysAddr, _buffer: NonNull<[u8]>, _dir: BufferDirection) {}
}
