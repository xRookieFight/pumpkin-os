//! Kernel side thread switching and per thread FPU/SSE state.

use core::arch::{asm, global_asm};

use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags};

unsafe extern "C" {
    /// Saves callee saved registers on the current stack, stores rsp into `*old`, loads `new`
    /// and pops the other thread's registers. Returns when someone switches back to us.
    pub fn context_switch(old: *mut u64, new: u64);
    /// Where a fresh thread's first switch "returns" to: drops the kernel lock the switch
    /// handed it, then takes the trap exit path into ring 3.
    pub fn fresh_thread_start();
}

global_asm!(
    r#"
    .section .text
    .global context_switch
context_switch:
    pushq %rbp
    pushq %rbx
    pushq %r12
    pushq %r13
    pushq %r14
    pushq %r15
    movq %rsp, (%rdi)
    movq %rsi, %rsp
    popq %r15
    popq %r14
    popq %r13
    popq %r12
    popq %rbx
    popq %rbp
    ret

    .global fresh_thread_start
fresh_thread_start:
    // rsp sits on the TrapFrame here, which is 16 aligned, so the call is ABI happy
    call kernel_unlock
    jmp trap_return
"#,
    options(att_syntax)
);

/// Number of u64 slots context_switch pops before its `ret`.
pub const SWITCH_SLOTS: usize = 6;

/// fxsave area. The kernel is soft float so only user code ever has live SSE state.
#[derive(Clone)]
#[repr(C, align(16))]
pub struct FpuState([u8; 512]);

static mut DEFAULT_FPU: FpuState = FpuState([0; 512]);

/// Turns on SSE for this CPU and snapshots the clean FPU state new threads start from.
pub fn init_fpu() {
    setup_fpu();
    unsafe { asm!("fxsave64 [{}]", in(reg) &raw mut DEFAULT_FPU) };
}

/// The per CPU half of init_fpu, for APs; the default state was captured by the BSP.
pub fn setup_fpu() {
    unsafe {
        Cr0::update(|f| {
            f.remove(Cr0Flags::EMULATE_COPROCESSOR | Cr0Flags::TASK_SWITCHED);
            f.insert(Cr0Flags::MONITOR_COPROCESSOR | Cr0Flags::NUMERIC_ERROR);
        });
        // no OSXSAVE on purpose: without it cpuid says no AVX, so user code sticks to SSE and
        // fxsave covers everything. xsave can come later if it turns out to matter
        Cr4::update(|f| f.insert(Cr4Flags::OSFXSR | Cr4Flags::OSXMMEXCPT_ENABLE));
        asm!("fninit");
        // mxcsr default: all exceptions masked
        let mxcsr: u32 = 0x1f80;
        asm!("ldmxcsr [{}]", in(reg) &mxcsr);
    }
}

impl FpuState {
    pub fn new() -> Self {
        unsafe { (*(&raw const DEFAULT_FPU)).clone() }
    }

    pub fn save(&mut self) {
        unsafe { asm!("fxsave64 [{}]", in(reg) self as *mut Self) };
    }

    pub fn restore(&self) {
        unsafe { asm!("fxrstor64 [{}]", in(reg) self as *const Self) };
    }
}
