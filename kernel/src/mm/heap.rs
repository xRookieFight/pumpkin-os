//! Kernel heap: one contiguous run of frames seen through the HHDM.

use linked_list_allocator::LockedHeap;

use super::{PAGE_SIZE, frame, phys_to_virt};

const HEAP_SIZE: u64 = 32 * 1024 * 1024;

// careful: the lock is a plain spinlock, so nothing in an interrupt handler may allocate
#[global_allocator]
static HEAP: LockedHeap = LockedHeap::empty();

pub fn init() {
    let phys = frame::alloc((HEAP_SIZE / PAGE_SIZE) as usize).expect("no room for the kernel heap");
    unsafe { HEAP.lock().init(phys_to_virt(phys), HEAP_SIZE as usize) };
}
