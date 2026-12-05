//! IDT pointing every vector at the matching stub in trap.rs.

use x86_64::VirtAddr;
use x86_64::instructions::segmentation::{CS, Segment};
use x86_64::instructions::tables::lidt;
use x86_64::structures::DescriptorTablePointer;

use super::gdt::DOUBLE_FAULT_IST;
use super::trap::{STUB_SIZE, VEC_BREAKPOINT, VEC_DOUBLE_FAULT, trap_stubs};

#[derive(Clone, Copy)]
#[repr(C)]
struct Entry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    attr: u8,
    offset_mid: u16,
    offset_high: u32,
    _zero: u32,
}

#[repr(C, align(16))]
struct Idt([Entry; 256]);

static mut IDT: Idt = Idt(
    [Entry { offset_low: 0, selector: 0, ist: 0, attr: 0, offset_mid: 0, offset_high: 0, _zero: 0 };
        256],
);

const INTERRUPT_GATE: u8 = 0x8e;
const USER_INTERRUPT_GATE: u8 = 0xee;

pub fn init() {
    let base = trap_stubs as *const () as u64;
    let cs = CS::get_reg().0;

    // safe enough: only the BSP runs this, once, before interrupts are on
    let idt = unsafe { &mut *(&raw mut IDT) };
    for (vec, e) in idt.0.iter_mut().enumerate() {
        let addr = base + (vec * STUB_SIZE) as u64;
        e.offset_low = addr as u16;
        e.offset_mid = (addr >> 16) as u16;
        e.offset_high = (addr >> 32) as u32;
        e.selector = cs;
        e.attr = if vec == VEC_BREAKPOINT { USER_INTERRUPT_GATE } else { INTERRUPT_GATE };
        // IST indexes are 1 based in the descriptor, 0 means "don't switch"
        e.ist = if vec == VEC_DOUBLE_FAULT { DOUBLE_FAULT_IST as u8 + 1 } else { 0 };
    }

    load();
}

/// Points this CPU at the shared table. APs call it on the way up.
pub fn load() {
    let ptr = DescriptorTablePointer {
        limit: (core::mem::size_of::<Idt>() - 1) as u16,
        base: VirtAddr::from_ptr(&raw const IDT),
    };
    unsafe { lidt(&ptr) };
}
