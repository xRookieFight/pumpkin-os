pub mod apic;
mod gdt;
mod idt;
mod pic;
pub mod trap;

use ::x86_64::instructions::{hlt, interrupts};

/// CPU tables. Needs nothing but the kernel image, so it runs before memory is set up.
pub fn init_early() {
    gdt::init();
    idt::init();
}

/// Interrupt controllers and the timer. Needs MMIO mapping, so it runs after mm::init.
pub fn init_late() {
    pic::disable();
    apic::init();
    interrupts::enable();
}

pub fn halt() {
    hlt();
}

pub fn disable_interrupts() {
    interrupts::disable();
}

pub fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
    interrupts::without_interrupts(f)
}
