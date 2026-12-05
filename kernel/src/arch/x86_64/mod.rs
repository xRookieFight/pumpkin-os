pub mod apic;
pub mod context;
mod gdt;
mod idt;
pub mod percpu;
mod pic;
pub mod smp;
mod syscall;
pub mod trap;

use ::x86_64::instructions::{hlt, interrupts};

/// CPU tables. Needs nothing but the kernel image, so it runs before memory is set up.
pub fn init_early() {
    percpu::init(0);
    gdt::init(0);
    idt::init();
    syscall::init();
    context::init_fpu();
}

/// Interrupt controllers and the timer. Needs MMIO mapping, so it runs after mm::init.
pub fn init_late() {
    pic::disable();
    apic::init();
}

pub fn halt() {
    hlt();
}

/// Waits for the next interrupt with interrupts on, then turns them back off. The idle loop
/// uses this since the rest of the kernel runs with interrupts disabled. The kernel lock is let
/// go for the wait so the other cores can get in.
pub fn idle_wait() {
    smp::unlock();
    interrupts::enable_and_hlt();
    interrupts::disable();
    smp::lock();
}

pub fn disable_interrupts() {
    interrupts::disable();
}

pub fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
    interrupts::without_interrupts(f)
}

/// Fills `buf` from RDRAND, falling back to a TSC seeded xorshift on CPUs without it.
/// Good enough for AT_RANDOM and getrandom on a game server, not for key material.
pub fn random_bytes(buf: &mut [u8]) {
    use core::sync::atomic::{AtomicU64, Ordering};
    use ::x86_64::instructions::random::RdRand;

    static FALLBACK: AtomicU64 = AtomicU64::new(0);
    let rd = RdRand::new();
    for chunk in buf.chunks_mut(8) {
        let v = rd.and_then(|r| r.get_u64()).unwrap_or_else(|| {
            let mut x = FALLBACK.load(Ordering::Relaxed);
            if x == 0 {
                x = unsafe { core::arch::x86_64::_rdtsc() } | 1;
            }
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            FALLBACK.store(x, Ordering::Relaxed);
            x
        });
        chunk.copy_from_slice(&v.to_le_bytes()[..chunk.len()]);
    }
}
