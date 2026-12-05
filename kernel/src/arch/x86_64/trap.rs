//! Interrupt and exception entry. Every vector has a 16 byte stub at `trap_stubs + vec * 16`
//! that normalises the stack (fake error code where the CPU pushes none, then the vector) and
//! jumps to one common path, which saves all GPRs and calls `trap_dispatch` with a TrapFrame.
//! Plain naked asm instead of `extern "x86-interrupt"` so we stay on stable, and so the scheduler
//! can later switch tasks by handing back a different frame.

use core::arch::global_asm;

pub const STUB_SIZE: usize = 16;

pub const VEC_BREAKPOINT: usize = 3;
pub const VEC_DOUBLE_FAULT: usize = 8;
pub const VEC_PAGE_FAULT: usize = 14;
pub const VEC_TIMER: usize = 32;
pub const VEC_TLB: usize = 0xfd;
pub const VEC_SPURIOUS: usize = 0xff;

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct TrapFrame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,
    pub vector: u64,
    pub error: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

impl TrapFrame {
    pub fn from_user(&self) -> bool {
        self.cs & 3 == 3
    }
}

unsafe extern "C" {
    pub fn trap_stubs();
}

global_asm!(
    r#"
    .section .text.trap, "ax"
    .balign 16
    .global trap_stubs
trap_stubs:
    .set vec, 0
    .rept 256
    .balign 16
    // vectors where the CPU pushes an error code itself: 8 10-14 17 21 29 30
    .if (vec == 8) || ((vec >= 10) && (vec <= 14)) || (vec == 17) || (vec == 21) || (vec == 29) || (vec == 30)
    .else
    pushq $0
    .endif
    pushq $vec
    jmp trap_common
    .set vec, vec + 1
    .endr

trap_common:
    // came from ring 3? then gs still holds the user value, swap in the kernel one
    testb $3, 24(%rsp)
    jz 1f
    swapgs
1:
    pushq %rax
    pushq %rbx
    pushq %rcx
    pushq %rdx
    pushq %rsi
    pushq %rdi
    pushq %rbp
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    // 5 cpu words + 2 ours + 15 gprs = 176 bytes, the cpu aligned rsp to 16 before pushing,
    // so we're still 16 aligned here and the call is ABI happy
    movq %rsp, %rdi
    cld
    call trap_dispatch
    .global trap_return
trap_return:
    popq %r15
    popq %r14
    popq %r13
    popq %r12
    popq %r11
    popq %r10
    popq %r9
    popq %r8
    popq %rbp
    popq %rdi
    popq %rsi
    popq %rdx
    popq %rcx
    popq %rbx
    popq %rax
    testb $3, 24(%rsp)
    jz 2f
    swapgs
2:
    addq $16, %rsp
    iretq
"#,
    options(att_syntax)
);

#[unsafe(no_mangle)]
extern "C" fn trap_dispatch(frame: &mut TrapFrame) {
    // shootdowns get answered without the kernel lock: the CPU asking for one holds it
    if frame.vector as usize == VEC_TLB {
        super::smp::tlb_ack();
        super::apic::eoi();
        return;
    }
    super::smp::lock();
    if frame.from_user() {
        crate::task::on_kernel_entry();
    }
    handle(frame);
    super::smp::unlock();
}

fn handle(frame: &mut TrapFrame) {
    match frame.vector as usize {
        VEC_TIMER => {
            super::apic::on_timer();
            super::apic::eoi();
            crate::task::on_tick(frame.from_user());
        }
        VEC_SPURIOUS => {}
        VEC_BREAKPOINT => {
            BREAKPOINTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        VEC_PAGE_FAULT => {
            let addr = x86_64::registers::control::Cr2::read_raw();
            if crate::mm::vm::handle_page_fault(addr, frame.error) {
                return;
            }
            if frame.from_user() {
                kprintln!("segfault at {addr:#x}, rip {:#x}, error {:#x}", frame.rip, frame.error);
                crate::task::exit_group(128 + 11);
            }
            panic!("page fault at {addr:#x}, error {:#x}\n{frame:#x?}", frame.error);
        }
        v if v < 32 && frame.from_user() => {
            kprintln!("{} in user code at rip {:#x}", exception_name(v), frame.rip);
            // close enough to the signal linux would send, nobody catches these yet
            let sig = match v {
                0 | 16 | 19 => 8, // SIGFPE
                6 => 4,           // SIGILL
                _ => 11,          // SIGSEGV
            };
            crate::task::exit_group(128 + sig);
        }
        v if v < 32 => panic!("cpu exception {v} ({})\n{frame:#x?}", exception_name(v)),
        v => {
            kprintln!("unexpected interrupt vector {v}");
            super::apic::eoi();
        }
    }
}

/// Count of int3 hits. The selftest uses it to prove traps return to where they came from.
pub static BREAKPOINTS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn exception_name(v: usize) -> &'static str {
    const NAMES: [&str; 22] = [
        "divide error",
        "debug",
        "nmi",
        "breakpoint",
        "overflow",
        "bound range",
        "invalid opcode",
        "device not available",
        "double fault",
        "coprocessor segment overrun",
        "invalid tss",
        "segment not present",
        "stack segment fault",
        "general protection fault",
        "page fault",
        "reserved",
        "x87 floating point",
        "alignment check",
        "machine check",
        "simd floating point",
        "virtualization",
        "control protection",
    ];
    NAMES.get(v).copied().unwrap_or("reserved")
}
