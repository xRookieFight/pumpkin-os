//! Physical frames, the kernel heap and kernel side mappings.

pub mod frame;
mod heap;
pub mod vm;

use core::sync::atomic::{AtomicU64, Ordering};

use x86_64::registers::control::{Cr3, Efer, EferFlags};
use x86_64::structures::paging::{
    FrameAllocator, Mapper, OffsetPageTable, Page, PageTable, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

use crate::boot::BootInfo;

pub const PAGE_SIZE: u64 = 4096;

static HHDM: AtomicU64 = AtomicU64::new(0);
static KERNEL_PML4: AtomicU64 = AtomicU64::new(0);

// MMIO gets its own window instead of hhdm + phys: Limine only maps RAM into the HHDM, and the
// spot where a device would land there may already sit inside a huge page
const MMIO_BASE: u64 = 0xffff_f000_0000_0000;
static MMIO_NEXT: AtomicU64 = AtomicU64::new(MMIO_BASE);

pub fn init(info: &BootInfo) {
    HHDM.store(info.hhdm_offset, Ordering::Relaxed);
    KERNEL_PML4.store(Cr3::read().0.start_address().as_u64(), Ordering::Relaxed);
    // hmm, Limine turns NX on already as far as I can tell, but our MMIO mappings rely on it
    unsafe { Efer::update(|f| f.insert(EferFlags::NO_EXECUTE_ENABLE)) };

    frame::init(info.memory_map);
    heap::init();
    let (free, total) = frame::stats();
    kprintln!("memory: {} MiB free of {} MiB usable", free * 4 / 1024, total * 4 / 1024);
}

pub fn hhdm() -> u64 {
    HHDM.load(Ordering::Relaxed)
}

/// The page table Limine left us. Kernel threads run on it, and new address spaces copy its
/// upper half.
pub fn kernel_pml4() -> u64 {
    KERNEL_PML4.load(Ordering::Relaxed)
}

pub fn phys_to_virt(phys: u64) -> *mut u8 {
    (HHDM.load(Ordering::Relaxed) + phys) as *mut u8
}

/// Maps `size` bytes of device memory uncached and returns where it landed.
pub fn map_mmio(phys: u64, size: u64) -> *mut u8 {
    let start = phys & !(PAGE_SIZE - 1);
    let pages = (phys - start + size).div_ceil(PAGE_SIZE);
    let virt = MMIO_NEXT.fetch_add(pages * PAGE_SIZE, Ordering::Relaxed);

    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::NO_CACHE
        | PageTableFlags::WRITE_THROUGH
        | PageTableFlags::NO_EXECUTE;
    let mut mapper = kernel_mapper();
    for i in 0..pages {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(virt + i * PAGE_SIZE));
        let frame = PhysFrame::containing_address(PhysAddr::new(start + i * PAGE_SIZE));
        unsafe {
            mapper
                .map_to(page, frame, flags, &mut FrameSource)
                .expect("mmio mapping failed")
                .flush();
        }
    }
    (virt + (phys - start)) as *mut u8
}

fn kernel_mapper() -> OffsetPageTable<'static> {
    let (l4, _) = Cr3::read();
    let l4 = phys_to_virt(l4.start_address().as_u64()) as *mut PageTable;
    unsafe { OffsetPageTable::new(&mut *l4, VirtAddr::new(HHDM.load(Ordering::Relaxed))) }
}

/// Hands zeroed frames to the x86_64 crate's mapper for new page tables.
pub(crate) struct FrameSource;

unsafe impl FrameAllocator<Size4KiB> for FrameSource {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        let phys = frame::alloc_zeroed(1)?;
        Some(PhysFrame::containing_address(PhysAddr::new(phys)))
    }
}
