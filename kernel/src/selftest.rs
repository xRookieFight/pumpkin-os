//! Boot self checks for `cargo xtask test`. Kernel checks run first, then the `init` module
//! (the user test program) runs and its exit code decides the result. A panic anywhere turns
//! into a failing QEMU exit code through the panic handler.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::arch::{apic, trap};
use crate::drivers::qemu::{ExitCode, exit};
use crate::mm::frame;

static INIT_PID: AtomicU32 = AtomicU32::new(u32::MAX);

pub fn kernel_checks() {
    check("heap", || {
        let v: Vec<u64> = (0..100_000).collect();
        assert_eq!(v.iter().sum::<u64>(), 100_000 * 99_999 / 2);
    });

    check("frames", || {
        let (before, _) = frame::stats();
        let a = frame::alloc(16).expect("alloc 16");
        let b = frame::alloc(1).expect("alloc 1");
        assert_ne!(a, b);
        assert_eq!(a % 4096, 0);
        frame::free(a, 16);
        frame::free(b, 1);
        assert_eq!(frame::stats().0, before);
    });

    check("breakpoint returns", || {
        let before = trap::BREAKPOINTS.load(Ordering::Relaxed);
        x86_64::instructions::interrupts::int3();
        assert_eq!(trap::BREAKPOINTS.load(Ordering::Relaxed), before + 1);
    });

    check("timer ticks", || {
        let start = apic::ticks();
        while apic::ticks() < start + 10 {
            crate::arch::idle_wait();
        }
    });

    check("monotonic clock", || {
        let a = apic::monotonic_ns();
        let start = apic::ticks();
        while apic::ticks() < start + 50 {
            crate::arch::idle_wait();
        }
        let b = apic::monotonic_ns();
        // 50 ticks at 1000 Hz is ~50 ms, allow slop for the tick edges
        assert!((30_000_000..200_000_000).contains(&(b - a)), "drifted: {} ns", b - a);
    });

    kprintln!("selftest: kernel checks passed, running user tests");
}

pub fn set_init_pid(pid: u32) {
    INIT_PID.store(pid, Ordering::Relaxed);
}

pub fn init_pid() -> u32 {
    INIT_PID.load(Ordering::Relaxed)
}

pub fn user_done(code: i32) {
    if code == 0 {
        kprintln!("selftest: all passed");
        exit(ExitCode::Success);
    }
    kprintln!("selftest: user tests failed with {code}");
    exit(ExitCode::Failure);
}

fn check(name: &str, f: impl FnOnce()) {
    kprint!("selftest: {name} ... ");
    f();
    kprintln!("ok");
}
