//! More than one core. User code runs on every CPU at once; kernel code runs under one big
//! lock, so the rest of the kernel keeps its single CPU assumptions. Pumpkin spends its time in
//! ring 3 (chunk generation, ticking, compression), so that's where the parallelism pays.
//!
//! The lock belongs to whichever thread is in the kernel on a CPU. A context switch hands it to
//! the next thread on the same CPU, which drops it on its way back to ring 3; the idle loop
//! drops it around `hlt`.

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use limine::mp::Cpu;
use x86_64::instructions::tlb;

use super::percpu::{self, MAX_CPUS};
use super::{apic, context, gdt, idt, syscall};

const FREE: usize = usize::MAX;

static OWNER: AtomicUsize = AtomicUsize::new(FREE);
/// Nesting per CPU: a trap taken inside the kernel (int3, a fault in a selftest) locks again.
static DEPTH: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];

/// Bit per CPU that's up and taking part in TLB shootdowns.
static ONLINE: AtomicU64 = AtomicU64::new(1);
static LAPIC_IDS: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];

static TLB_GEN: AtomicU64 = AtomicU64::new(0);
static TLB_ACKED: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

pub fn lock() {
    let me = percpu::id();
    if OWNER.load(Ordering::Acquire) == me {
        DEPTH[me].fetch_add(1, Ordering::Relaxed);
        return;
    }
    while OWNER.compare_exchange_weak(FREE, me, Ordering::Acquire, Ordering::Relaxed).is_err() {
        // whoever holds it may be waiting on us to drop stale TLB entries, and our interrupts
        // are off, so answer from here
        tlb_ack();
        core::hint::spin_loop();
    }
    DEPTH[me].store(1, Ordering::Relaxed);
}

pub fn unlock() {
    let me = percpu::id();
    debug_assert_eq!(OWNER.load(Ordering::Relaxed), me, "kernel lock dropped by a CPU that doesn't hold it");
    if DEPTH[me].fetch_sub(1, Ordering::Relaxed) == 1 {
        OWNER.store(FREE, Ordering::Release);
    }
}

#[unsafe(no_mangle)]
extern "C" fn kernel_unlock() {
    unlock();
}

/// How many CPUs are running.
pub fn cpu_count() -> usize {
    ONLINE.load(Ordering::Relaxed).count_ones() as usize
}

/// Makes every other CPU drop its cached translations, and waits until they have. Called after
/// unmapping or downgrading user pages, since a thread of the same process may be running on
/// another core with the old entry still in its TLB. Caller holds the kernel lock.
pub fn tlb_shootdown() {
    let me = percpu::id();
    let others = ONLINE.load(Ordering::Acquire) & !(1 << me);
    if others == 0 {
        return;
    }
    let generation = TLB_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    for cpu in bits(others) {
        apic::send_ipi(LAPIC_IDS[cpu].load(Ordering::Relaxed), super::trap::VEC_TLB as u8);
    }
    for cpu in bits(others) {
        while TLB_ACKED[cpu].load(Ordering::Acquire) < generation {
            core::hint::spin_loop();
        }
    }
}

/// The shootdown IPI, and the spin in `lock`. Cheap when there's nothing new.
pub fn tlb_ack() {
    let me = percpu::id();
    let generation = TLB_GEN.load(Ordering::Acquire);
    if TLB_ACKED[me].load(Ordering::Relaxed) < generation {
        tlb::flush_all();
        TLB_ACKED[me].store(generation, Ordering::Release);
    }
}

fn bits(mask: u64) -> impl Iterator<Item = usize> {
    (0..MAX_CPUS).filter(move |i| mask & (1 << i) != 0)
}

/// Wakes the other cores. They spin on the kernel lock until the BSP reaches its idle loop, then
/// each turns into an idle thread of its own and starts taking work from the run queue.
pub fn start_aps() {
    let Some(mp) = crate::boot::mp() else {
        kprintln!("smp: no MP info from the bootloader, staying on one CPU");
        return;
    };
    let bsp = mp.bsp_lapic_id();
    LAPIC_IDS[0].store(bsp, Ordering::Relaxed);
    let mut next = 1;
    for cpu in mp.cpus() {
        if cpu.lapic_id == bsp {
            continue;
        }
        if next == MAX_CPUS {
            kprintln!("smp: only using the first {MAX_CPUS} CPUs");
            break;
        }
        LAPIC_IDS[next].store(cpu.lapic_id, Ordering::Relaxed);
        cpu.extra.store(next as u64, Ordering::Relaxed);
        cpu.goto_address.write(ap_entry);
        next += 1;
    }
    kprintln!("smp: {next} CPUs");
}

unsafe extern "C" fn ap_entry(cpu: &Cpu) -> ! {
    let id = cpu.extra.load(Ordering::Relaxed) as usize;
    percpu::init(id);
    gdt::init(id);
    idt::load();
    syscall::init();
    context::setup_fpu();
    // hmm, Limine hands APs the same tables the BSP started on, but load ours to be sure
    unsafe {
        x86_64::registers::model_specific::Efer::update(|f| {
            f.insert(x86_64::registers::model_specific::EferFlags::NO_EXECUTE_ENABLE)
        });
        core::arch::asm!("mov cr3, {}", in(reg) crate::mm::kernel_pml4(), options(nostack, preserves_flags));
    }
    apic::init_ap();
    lock();
    // flushed just now by the cr3 load, so skip shootdowns from before we joined
    TLB_ACKED[id].store(TLB_GEN.load(Ordering::Relaxed), Ordering::Relaxed);
    ONLINE.fetch_or(1 << id, Ordering::AcqRel);
    crate::task::init_ap();
    crate::task::idle_loop();
}
