//! Glue between virtio-drivers and our memory management.

use core::ptr::NonNull;

use virtio_drivers::{BufferDirection, Hal, PhysAddr};

use crate::mm::{self, frame};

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
