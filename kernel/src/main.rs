#![no_std]
#![no_main]

extern crate alloc;

#[macro_use]
mod log;

mod arch;
mod boot;
mod drivers;
mod fs;
mod linux;
mod mm;
mod net;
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
    drivers::acpi::init(info.rsdp);

    fs::init(boot::module(&info, "initramfs"));
    net::init(net::Settings::load(&info));
    // hmm, QEMU hands pointer input to whichever mouse the guest enabled last, so turning on the
    // PS/2 one would starve the tablet
    let tablet = drivers::input::init();
    if !(drivers::xhci::init() || tablet) {
        drivers::kbd::init_mouse();
    }
    // init=/bin/pumpkin cwd=/data runs the server directly, handy before the shell exists
    let init = info.arg("init").unwrap_or("/sbin/init");
    let cwd = info.arg("cwd").unwrap_or("/");
    match task::spawn_path(init, cwd, &[init], &["HOME=/", "TERM=linux", "PATH=/bin:/sbin"]) {
        Ok(pid) => {
            #[cfg(feature = "selftest")]
            selftest::set_init_pid(pid);
            kprintln!("started init as pid {pid}");
        }
        Err(e) => kprintln!("can't start {init}: {e}"),
    }

    arch::smp::start_aps();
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
