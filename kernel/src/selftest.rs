//! Boot self checks for `cargo xtask test`. Each check either passes or panics, and the panic
//! handler turns a panic into a failing QEMU exit code.

use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use crate::arch::{apic, trap};
use crate::drivers::qemu::{ExitCode, exit};
use crate::mm::frame;

pub fn run() {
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
            crate::arch::halt();
        }
    });

    kprintln!("selftest: all passed");
    exit(ExitCode::Success);
}

fn check(name: &str, f: impl FnOnce()) {
    kprint!("selftest: {name} ... ");
    f();
    kprintln!("ok");
}
