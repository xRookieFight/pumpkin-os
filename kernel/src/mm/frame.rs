//! Bitmap physical frame allocator. A bitmap rather than a free list because virtio wants
//! physically contiguous runs for its queues and buffers.

use limine::memory_map::{Entry, EntryType};
use spin::Mutex;

use super::{PAGE_SIZE, phys_to_virt};

struct Bitmap {
    bits: &'static mut [u64],
    frames: usize,
    free: usize,
    total: usize,
    // next fit cursor, so we don't rescan the low (mostly used) frames every time
    next: usize,
}

static FRAMES: Mutex<Option<Bitmap>> = Mutex::new(None);

pub fn init(map: &[&Entry]) {
    let usable = || map.iter().filter(|e| e.entry_type == EntryType::USABLE);
    let top = usable().map(|e| e.base + e.length).max().expect("no usable memory");
    let frames = (top / PAGE_SIZE) as usize;
    let words = frames.div_ceil(64);
    let bytes = (words * 8) as u64;

    // the bitmap lives at the start of the first usable region big enough to hold it
    let home = usable().find(|e| e.length >= bytes).expect("no room for the frame bitmap");
    let bits = unsafe {
        core::slice::from_raw_parts_mut(phys_to_virt(home.base) as *mut u64, words)
    };
    bits.fill(u64::MAX);

    let mut bm = Bitmap { bits, frames, free: 0, total: 0, next: 0 };
    for e in usable() {
        let first = e.base.div_ceil(PAGE_SIZE) as usize;
        let last = ((e.base + e.length) / PAGE_SIZE) as usize;
        for f in first..last {
            bm.clear(f);
        }
        bm.total += last.saturating_sub(first);
    }
    let own = bytes.div_ceil(PAGE_SIZE) as usize;
    let own_first = (home.base / PAGE_SIZE) as usize;
    for f in own_first..own_first + own {
        bm.set(f);
    }
    // frame 0 stays reserved, a null physical address should never look valid
    bm.set(0);
    *FRAMES.lock() = Some(bm);
}

/// Allocates `count` physically contiguous frames and returns the first physical address.
pub fn alloc(count: usize) -> Option<u64> {
    crate::arch::without_interrupts(|| FRAMES.lock().as_mut()?.alloc(count))
}

pub fn alloc_zeroed(count: usize) -> Option<u64> {
    let phys = alloc(count)?;
    unsafe { core::ptr::write_bytes(phys_to_virt(phys), 0, count * PAGE_SIZE as usize) };
    Some(phys)
}

#[allow(dead_code)]
pub fn free(phys: u64, count: usize) {
    crate::arch::without_interrupts(|| {
        let mut guard = FRAMES.lock();
        let bm = guard.as_mut().expect("frame allocator not initialised");
        let first = (phys / PAGE_SIZE) as usize;
        for f in first..first + count {
            assert!(bm.is_set(f), "double free of frame {f:#x}");
            bm.clear(f);
        }
    })
}

/// (free, total usable) in frames.
pub fn stats() -> (usize, usize) {
    let guard = FRAMES.lock();
    let bm = guard.as_ref().expect("frame allocator not initialised");
    (bm.free, bm.total)
}

impl Bitmap {
    fn alloc(&mut self, count: usize) -> Option<u64> {
        if count == 0 || count > self.free {
            return None;
        }
        // two passes: from the cursor to the end, then from the start
        for (from, to) in [(self.next, self.frames), (0, self.next)] {
            let mut run = 0;
            let mut f = from;
            while f < to {
                if self.is_set(f) {
                    run = 0;
                    // skip whole full words fast, the common case on a busy system
                    if f % 64 == 0 && self.bits[f / 64] == u64::MAX {
                        f += 64;
                        continue;
                    }
                } else {
                    run += 1;
                    if run == count {
                        let start = f + 1 - count;
                        for g in start..=f {
                            self.set(g);
                        }
                        self.next = f + 1;
                        return Some(start as u64 * PAGE_SIZE);
                    }
                }
                f += 1;
            }
        }
        None
    }

    fn is_set(&self, f: usize) -> bool {
        self.bits[f / 64] & (1 << (f % 64)) != 0
    }

    fn set(&mut self, f: usize) {
        if !self.is_set(f) {
            self.bits[f / 64] |= 1 << (f % 64);
            self.free -= 1;
        }
    }

    fn clear(&mut self, f: usize) {
        if self.is_set(f) {
            self.bits[f / 64] &= !(1 << (f % 64));
            self.free += 1;
        }
    }
}
