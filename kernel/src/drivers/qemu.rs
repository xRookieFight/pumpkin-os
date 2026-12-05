//! isa-debug-exit, only wired up for selftest builds.

use x86_64::instructions::port::Port;

#[derive(Clone, Copy)]
#[repr(u32)]
pub enum ExitCode {
    // qemu exits with (code << 1) | 1, so these come out as 33 and 35
    Success = 0x10,
    Failure = 0x11,
}

pub fn exit(code: ExitCode) -> ! {
    unsafe { Port::new(0xf4).write(code as u32) };
    // hmm, only reachable if the device isn't there, i.e. not running under xtask test
    loop {
        crate::arch::halt();
    }
}
