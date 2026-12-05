//! User address spaces: a page table plus a list of regions (VMAs). Pages are only backed by
//! frames when first touched, so big reservations like thread stacks cost nothing up front.

use alloc::collections::BTreeMap;

use x86_64::structures::paging::mapper::Translate;
use x86_64::structures::paging::{
    Mapper, OffsetPageTable, Page, PageTable, PageTableFlags as F, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

use super::{FrameSource, PAGE_SIZE, frame, hhdm, kernel_pml4, phys_to_virt};

/// First address past the lower (user) half.
pub const USER_END: u64 = 0x0000_8000_0000_0000;
/// Top of the main thread's stack, with an unmapped page above it.
pub const STACK_TOP: u64 = 0x0000_7fff_ffff_f000;
pub const STACK_SIZE: u64 = 8 * 1024 * 1024;
/// mmap hands out addresses top down from here.
const MMAP_TOP: u64 = STACK_TOP - STACK_SIZE - 0x1000_0000;
/// Lowest address mmap will pick on its own, keeps clear of the ELF and the heap.
const MMAP_BOTTOM: u64 = 0x0000_1000_0000_0000;

pub const PROT_READ: u32 = 1;
pub const PROT_WRITE: u32 = 2;
pub const PROT_EXEC: u32 = 4;

#[derive(Clone, Copy, Debug)]
struct Vma {
    end: u64,
    prot: u32,
    /// Device memory (the framebuffer) behind the region's first page. Those pages belong to
    /// the device, so unmapping them never frees anything.
    phys: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Fault;

pub struct AddressSpace {
    pml4: u64,
    vmas: BTreeMap<u64, Vma>,
    pub brk_start: u64,
    pub brk: u64,
}

impl AddressSpace {
    pub fn new() -> Self {
        let pml4 = frame::alloc_zeroed(1).expect("out of memory for a page table");
        // share the kernel half: every address space sees the same kernel mappings
        unsafe {
            let src = &*(phys_to_virt(kernel_pml4()) as *const PageTable);
            let dst = &mut *(phys_to_virt(pml4) as *mut PageTable);
            for i in 256..512 {
                dst[i] = src[i].clone();
            }
        }
        Self { pml4, vmas: BTreeMap::new(), brk_start: 0, brk: 0 }
    }

    pub fn pml4(&self) -> u64 {
        self.pml4
    }

    /// Adds a region. Any old mapping in the range is dropped first, like MAP_FIXED.
    pub fn map(&mut self, start: u64, len: u64, prot: u32) {
        let end = start + page_up(len);
        self.unmap(start, end - start);
        self.vmas.insert(start, Vma { end, prot, phys: None });
    }

    /// Maps device memory at `phys`. Pages come in on first touch like everything else.
    pub fn map_device(&mut self, start: u64, len: u64, prot: u32, phys: u64) {
        let end = start + page_up(len);
        self.unmap(start, end - start);
        self.vmas.insert(start, Vma { end, prot, phys: Some(phys) });
    }

    pub fn unmap(&mut self, start: u64, len: u64) {
        let end = start + page_up(len);
        self.split_at(start);
        self.split_at(end);
        let doomed: alloc::vec::Vec<u64> = self.vmas.range(start..end).map(|(s, _)| *s).collect();
        let mut dropped = false;
        for s in doomed {
            let vma = self.vmas.remove(&s).unwrap();
            let mut pt = self.table();
            let mut addr = s;
            while addr < vma.end {
                if let Ok((f, flush)) = pt.unmap(page(addr)) {
                    flush.flush();
                    if vma.phys.is_none() {
                        frame::free(f.start_address().as_u64(), 1);
                    }
                    dropped = true;
                }
                addr += PAGE_SIZE;
            }
        }
        // mmap over fresh space comes through here too, only pay for the IPIs when it matters
        if dropped {
            crate::arch::smp::tlb_shootdown();
        }
    }

    /// Gives the frames behind a range back but keeps the regions, so the next touch gets fresh
    /// zero pages. That's MADV_DONTNEED on private anonymous memory.
    pub fn discard(&mut self, start: u64, len: u64) {
        let end = start + page_up(len);
        let mut pt = self.table();
        let mut addr = start;
        let mut dropped = false;
        while addr < end {
            if self.vma(addr).is_some_and(|v| v.phys.is_none())
                && let Ok((f, flush)) = pt.unmap(page(addr))
            {
                flush.flush();
                frame::free(f.start_address().as_u64(), 1);
                dropped = true;
            }
            addr += PAGE_SIZE;
        }
        if dropped {
            crate::arch::smp::tlb_shootdown();
        }
    }

    /// Moves `len` bytes of mapped memory from `old` to `new` by moving the frames themselves, no
    /// copying. The old range ends up unmapped. Caller makes sure `new` doesn't overlap `old`.
    pub fn relocate(&mut self, old: u64, new: u64, len: u64) -> Result<(), Fault> {
        let len = page_up(len);
        let vma = self.vma(old).ok_or(Fault)?;
        if vma.phys.is_some() {
            return Err(Fault);
        }
        let prot = vma.prot;
        if !self.covered(old, old + len) {
            return Err(Fault);
        }
        self.map(new, len, prot);
        let flags = pte_flags(prot);
        let mut pt = self.table();
        for off in (0..len).step_by(PAGE_SIZE as usize) {
            if let Ok((f, flush)) = pt.unmap(page(old + off)) {
                flush.flush();
                unsafe {
                    pt.map_to_with_table_flags(page(new + off), f, flags, table_flags(), &mut FrameSource)
                        .map_err(|_| Fault)?
                        .flush();
                }
            }
        }
        self.unmap(old, len);
        Ok(())
    }

    pub fn protect(&mut self, start: u64, len: u64, prot: u32) -> Result<(), Fault> {
        let end = start + page_up(len);
        if !self.covered(start, end) {
            return Err(Fault);
        }
        self.split_at(start);
        self.split_at(end);
        let flags = pte_flags(prot);
        let mut pt = self.table();
        for (s, vma) in self.vmas.range_mut(start..end) {
            vma.prot = prot;
            let mut addr = *s;
            while addr < vma.end {
                if prot == 0 {
                    // PROT_NONE drops the frame. Pages made inaccessible are guard pages in practice,
                    // nobody wants their old contents back
                    if let Ok((f, flush)) = pt.unmap(page(addr)) {
                        flush.flush();
                        if vma.phys.is_none() {
                            frame::free(f.start_address().as_u64(), 1);
                        }
                    }
                } else if let Ok(flush) = unsafe { pt.update_flags(page(addr), flags) } {
                    flush.flush();
                }
                addr += PAGE_SIZE;
            }
        }
        crate::arch::smp::tlb_shootdown();
        Ok(())
    }

    /// Finds `len` bytes of unused space, highest first, the way Linux lays out mmaps.
    pub fn find_free(&self, len: u64) -> Option<u64> {
        let len = page_up(len);
        let mut top = MMAP_TOP;
        for (&s, vma) in self.vmas.range(..MMAP_TOP).rev() {
            if vma.end <= top && top - vma.end >= len {
                return Some(top - len);
            }
            top = top.min(s);
        }
        top.checked_sub(len).filter(|&a| a >= MMAP_BOTTOM)
    }

    pub fn is_free(&self, start: u64, len: u64) -> bool {
        let end = start + page_up(len);
        end <= USER_END && self.vmas.range(..end).next_back().is_none_or(|(_, v)| v.end <= start)
    }

    /// Backs the page holding `addr` if the region allows the access. Called from the page fault
    /// handler and from uaccess before the kernel touches user memory.
    pub fn fault_in(&mut self, addr: u64, write: bool) -> Result<(), Fault> {
        let vma = self.vma(addr).ok_or(Fault)?;
        if vma.prot == 0 || (write && vma.prot & PROT_WRITE == 0) {
            return Err(Fault);
        }
        let flags = pte_flags(vma.prot);
        let mut pt = self.table();
        if pt.translate_addr(VirtAddr::new(addr)).is_some() {
            return Ok(());
        }
        let phys = self.backing(addr)?;
        unsafe {
            pt.map_to_with_table_flags(page(addr), pframe(phys), flags, table_flags(), &mut FrameSource)
                .map_err(|_| Fault)?
                .flush();
        }
        Ok(())
    }

    /// Makes sure every page in the range is backed, so the kernel can access it directly.
    pub fn ensure(&mut self, addr: u64, len: u64, write: bool) -> Result<(), Fault> {
        let end = addr.checked_add(len).ok_or(Fault)?;
        if end > USER_END {
            return Err(Fault);
        }
        let mut p = addr & !(PAGE_SIZE - 1);
        while p < end {
            self.fault_in(p, write)?;
            p += PAGE_SIZE;
        }
        Ok(())
    }

    /// Copies into user memory through the physical frames, so this works on an address space
    /// that isn't loaded (used while building a new process). Ignores write protection on purpose,
    /// the loader has to fill read only segments.
    pub fn write_bytes(&mut self, addr: u64, data: &[u8]) -> Result<(), Fault> {
        let mut done = 0;
        while done < data.len() {
            let a = addr + done as u64;
            self.force_back(a)?;
            let phys = self.table().translate_addr(VirtAddr::new(a)).ok_or(Fault)?.as_u64();
            let room = (PAGE_SIZE - (a % PAGE_SIZE)) as usize;
            let n = room.min(data.len() - done);
            unsafe { core::ptr::copy_nonoverlapping(data[done..].as_ptr(), phys_to_virt(phys), n) };
            done += n;
        }
        Ok(())
    }

    fn force_back(&mut self, addr: u64) -> Result<(), Fault> {
        let vma = self.vma(addr).ok_or(Fault)?;
        let mut pt = self.table();
        if pt.translate_addr(VirtAddr::new(addr)).is_some() {
            return Ok(());
        }
        let phys = self.backing(addr)?;
        unsafe {
            pt.map_to_with_table_flags(page(addr), pframe(phys), pte_flags(vma.prot), table_flags(), &mut FrameSource)
                .map_err(|_| Fault)?
                .ignore();
        }
        Ok(())
    }

    pub fn prot_at(&self, addr: u64) -> Option<u32> {
        self.vma(addr).map(|v| v.prot)
    }

    /// The frame a fault at `addr` gets: the device page for device regions, else a fresh one.
    fn backing(&self, addr: u64) -> Result<u64, Fault> {
        let (start, vma) = self.vmas.range(..=addr).next_back().filter(|(_, v)| addr < v.end).ok_or(Fault)?;
        match vma.phys {
            Some(phys) => Ok(phys + (addr & !(PAGE_SIZE - 1)) - start),
            None => frame::alloc_zeroed(1).ok_or(Fault),
        }
    }

    fn vma(&self, addr: u64) -> Option<Vma> {
        self.vmas.range(..=addr).next_back().map(|(_, v)| *v).filter(|v| addr < v.end)
    }

    fn covered(&self, start: u64, end: u64) -> bool {
        let mut at = start;
        while at < end {
            match self.vmas.range(..=at).next_back() {
                Some((_, v)) if v.end > at => at = v.end,
                _ => return false,
            }
        }
        true
    }

    /// Splits whichever region straddles `addr` into two at `addr`.
    fn split_at(&mut self, addr: u64) {
        if let Some((&s, &v)) = self.vmas.range(..addr).next_back()
            && v.end > addr
        {
            self.vmas.insert(s, Vma { end: addr, ..v });
            self.vmas.insert(addr, Vma { phys: v.phys.map(|p| p + (addr - s)), ..v });
        }
    }

    fn table(&self) -> OffsetPageTable<'static> {
        unsafe {
            OffsetPageTable::new(&mut *(phys_to_virt(self.pml4) as *mut PageTable), VirtAddr::new(hhdm()))
        }
    }
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        // device pages aren't ours to free, take them out before the walk below
        let devices: alloc::vec::Vec<(u64, u64)> =
            self.vmas.iter().filter(|(_, v)| v.phys.is_some()).map(|(s, v)| (*s, v.end)).collect();
        let mut pt = self.table();
        for (start, end) in devices {
            for addr in (start..end).step_by(PAGE_SIZE as usize) {
                if let Ok((_, flush)) = pt.unmap(page(addr)) {
                    flush.ignore();
                }
            }
        }
        // walk the user half and give back every frame, tables included
        unsafe fn free_level(phys: u64, level: u8) {
            let table = unsafe { &*(phys_to_virt(phys) as *const PageTable) };
            for e in table.iter() {
                if !e.flags().contains(F::PRESENT) {
                    continue;
                }
                let child = e.addr().as_u64();
                if level > 1 && !e.flags().contains(F::HUGE_PAGE) {
                    unsafe { free_level(child, level - 1) };
                }
                if level == 1 || !e.flags().contains(F::HUGE_PAGE) {
                    frame::free(child, 1);
                }
            }
        }
        let l4 = unsafe { &*(phys_to_virt(self.pml4) as *const PageTable) };
        for i in 0..256 {
            if l4[i].flags().contains(F::PRESENT) {
                let l3 = l4[i].addr().as_u64();
                unsafe { free_level(l3, 3) };
                frame::free(l3, 1);
            }
        }
        frame::free(self.pml4, 1);
    }
}

/// Entry point from the page fault handler.
pub fn handle_page_fault(addr: u64, error: u64) -> bool {
    const PRESENT: u64 = 1;
    const WRITE: u64 = 2;
    if addr >= USER_END || error & PRESENT != 0 {
        return false;
    }
    let Some(proc) = crate::task::current_process() else { return false };
    proc.vm.lock().fault_in(addr, error & WRITE != 0).is_ok()
}

fn pte_flags(prot: u32) -> F {
    let mut f = F::PRESENT | F::USER_ACCESSIBLE;
    if prot & PROT_WRITE != 0 {
        f |= F::WRITABLE;
    }
    if prot & PROT_EXEC == 0 {
        f |= F::NO_EXECUTE;
    }
    f
}

fn table_flags() -> F {
    F::PRESENT | F::WRITABLE | F::USER_ACCESSIBLE
}

pub fn page_up(x: u64) -> u64 {
    (x + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)
}

fn page(addr: u64) -> Page<Size4KiB> {
    Page::containing_address(VirtAddr::new(addr))
}

fn pframe(phys: u64) -> PhysFrame<Size4KiB> {
    PhysFrame::containing_address(PhysAddr::new(phys))
}
