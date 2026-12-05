//! Local APIC in xAPIC (MMIO) mode, plus its timer as the system tick.

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use x86_64::instructions::port::Port;
use x86_64::registers::model_specific::Msr;

use super::trap::{VEC_SPURIOUS, VEC_TIMER};

pub const HZ: u64 = 1000;

const IA32_APIC_BASE: u32 = 0x1b;

const REG_ID: usize = 0x20;
const REG_EOI: usize = 0xb0;
const REG_SVR: usize = 0xf0;
const REG_ICR_LOW: usize = 0x300;
const REG_ICR_HIGH: usize = 0x310;
const REG_LVT_TIMER: usize = 0x320;
const REG_TIMER_INIT: usize = 0x380;
const REG_TIMER_CURRENT: usize = 0x390;
const REG_TIMER_DIV: usize = 0x3e0;

const LVT_PERIODIC: u32 = 1 << 17;
const LVT_MASKED: u32 = 1 << 16;

static BASE: AtomicUsize = AtomicUsize::new(0);
static TICKS: AtomicU64 = AtomicU64::new(0);
static TSC_PER_MS: AtomicU64 = AtomicU64::new(0);
static TSC_BOOT: AtomicU64 = AtomicU64::new(0);
/// LAPIC timer counts per ms, measured once on the BSP; every core's timer runs off the same bus.
static TIMER_PER_MS: AtomicU32 = AtomicU32::new(0);

pub fn init() {
    let phys = unsafe { Msr::new(IA32_APIC_BASE).read() } & !0xfff;
    let virt = crate::mm::map_mmio(phys, 0x1000);
    BASE.store(virt as usize, Ordering::Relaxed);

    // software enable + spurious vector
    write(REG_SVR, 0x100 | VEC_SPURIOUS as u32);

    write(REG_TIMER_DIV, 0x3); // divide by 16
    let per_ms = calibrate();
    TIMER_PER_MS.store(per_ms, Ordering::Relaxed);
    start_timer();

    kprintln!(
        "lapic id {} at {phys:#x}, timer {} ticks/ms, {HZ} Hz, tsc {} MHz",
        read(REG_ID) >> 24,
        per_ms,
        TSC_PER_MS.load(Ordering::Relaxed) / 1000
    );
}

/// LAPIC bring up on an AP. Same physical address on every core, each sees its own.
pub fn init_ap() {
    write(REG_SVR, 0x100 | VEC_SPURIOUS as u32);
    start_timer();
}

fn start_timer() {
    write(REG_TIMER_DIV, 0x3); // divide by 16
    write(REG_LVT_TIMER, VEC_TIMER as u32 | LVT_PERIODIC);
    write(REG_TIMER_INIT, TIMER_PER_MS.load(Ordering::Relaxed) * (1000 / HZ) as u32);
}

/// Fixed interrupt to one core by APIC id.
pub fn send_ipi(apic_id: u32, vector: u8) {
    while read(REG_ICR_LOW) & 1 << 12 != 0 {
        core::hint::spin_loop();
    }
    write(REG_ICR_HIGH, apic_id << 24);
    write(REG_ICR_LOW, u32::from(vector));
}

pub fn eoi() {
    write(REG_EOI, 0);
}

pub fn on_timer() {
    TICKS.fetch_add(1, Ordering::Relaxed);
}

#[allow(dead_code)]
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// Counts LAPIC timer ticks across 10 ms of PIT channel 2. Channel 2 because its output can be
/// polled through port 0x61, so no PIT interrupt is needed.
fn calibrate() -> u32 {
    const PIT_HZ: u32 = 1_193_182;
    const MS: u32 = 10;
    let count = (PIT_HZ * MS / 1000) as u16;

    unsafe {
        let mut gate = Port::<u8>::new(0x61);
        let mut cmd = Port::<u8>::new(0x43);
        let mut ch2 = Port::<u8>::new(0x42);

        let g = gate.read();
        gate.write((g & !0x02) | 0x01); // speaker off, gate on
        cmd.write(0b1011_0000); // channel 2, lo/hi byte, mode 0
        ch2.write(count as u8);
        ch2.write((count >> 8) as u8);

        // pulse the gate to (re)start the countdown from the value we just wrote
        let g = gate.read() & !0x01;
        gate.write(g);
        gate.write(g | 0x01);

        write(REG_LVT_TIMER, LVT_MASKED);
        write(REG_TIMER_INIT, u32::MAX);
        let tsc_start = rdtsc();
        while gate.read() & 0x20 == 0 {
            core::hint::spin_loop();
        }
        let elapsed = u32::MAX - read(REG_TIMER_CURRENT);
        let tsc_end = rdtsc();
        write(REG_TIMER_INIT, 0);

        TSC_PER_MS.store(((tsc_end - tsc_start) / MS as u64).max(1), Ordering::Relaxed);
        TSC_BOOT.store(tsc_start, Ordering::Relaxed);
        (elapsed / MS).max(1)
    }
}

/// Nanoseconds since the timer was calibrated. TSC based, so it's fine grained; assumes an
/// invariant TSC, which KVM and anything from the last decade give us.
pub fn monotonic_ns() -> u64 {
    let delta = rdtsc().wrapping_sub(TSC_BOOT.load(Ordering::Relaxed)) as u128;
    (delta * 1_000_000 / TSC_PER_MS.load(Ordering::Relaxed) as u128) as u64
}

pub fn tsc_mhz() -> u64 {
    TSC_PER_MS.load(Ordering::Relaxed) / 1000
}

fn rdtsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

fn write(reg: usize, v: u32) {
    let base = BASE.load(Ordering::Relaxed);
    unsafe { ((base + reg) as *mut u32).write_volatile(v) }
}

fn read(reg: usize) -> u32 {
    let base = BASE.load(Ordering::Relaxed);
    unsafe { ((base + reg) as *const u32).read_volatile() }
}
