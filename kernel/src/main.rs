#![no_std]
#![no_main]

extern crate alloc;

#[macro_use]
mod log;

mod arch;
mod boot;
mod drivers;
mod mm;
#[cfg(feature = "selftest")]
mod selftest;

use core::panic::PanicInfo;

/// Limine jumps here on the BSP with interrupts off and its own page tables loaded.
#[unsafe(no_mangle)]
extern "C" fn kmain() -> ! {
    drivers::serial::init();
    assert!(boot::BASE_REVISION.is_supported(), "bootloader too old for base revision 3");

    let info = boot::info();
    drivers::fb::init(info.framebuffer);
    kprintln!("pumpkin-os {} booting", env!("CARGO_PKG_VERSION"));
    kprintln!("bootloader: {}", info.bootloader);

    arch::init_early();
    mm::init(&info);
    arch::init_late();

    #[cfg(feature = "selftest")]
    selftest::run();

    kprintln!("boot done, idling");
    loop {
        arch::halt();
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    arch::disable_interrupts();
    // yeah, if the serial lock is held by whoever panicked we'd deadlock, so steal it
    unsafe { drivers::serial::force_unlock() };
    kprintln!("KERNEL PANIC: {info}");
    #[cfg(feature = "selftest")]
    drivers::qemu::exit(drivers::qemu::ExitCode::Failure);
    #[cfg(not(feature = "selftest"))]
    loop {
        arch::halt();
    }
}
