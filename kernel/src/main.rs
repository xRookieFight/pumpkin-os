#![no_std]
#![no_main]

extern crate alloc;

#[macro_use]
mod log;

mod arch;
mod boot;
mod drivers;
mod linux;
mod mm;
#[cfg(feature = "selftest")]
mod selftest;
mod task;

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
    linux::time::init(info.boot_time);
    task::init();

    #[cfg(feature = "selftest")]
    selftest::kernel_checks();

    match boot::module(&info, "init") {
        Some(image) => match task::spawn("init", image, &["/sbin/init"], &["HOME=/", "TERM=linux"]) {
            Ok(pid) => {
                #[cfg(feature = "selftest")]
                selftest::set_init_pid(pid);
                kprintln!("started init as pid {pid}");
            }
            Err(e) => panic!("can't start init: {e}"),
        },
        None => kprintln!("no init module, nothing to run"),
    }

    task::idle_loop();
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
