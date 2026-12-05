//! Per CPU block reached through GS while in the kernel. Only the BSP has one so far.
//! The asm in syscall.rs uses fixed offsets into it, keep the field order in sync.

use x86_64::VirtAddr;
use x86_64::registers::model_specific::{GsBase, KernelGsBase};

#[repr(C)]
pub struct PerCpu {
    /// gs:0, top of the current thread's kernel stack, loaded on syscall entry
    pub kernel_rsp: u64,
    /// gs:8, user rsp parked here during the syscall entry stack switch
    pub user_rsp: u64,
}

static mut BSP: PerCpu = PerCpu { kernel_rsp: 0, user_rsp: 0 };

pub fn init() {
    GsBase::write(VirtAddr::from_ptr(&raw const BSP));
    // user gs starts at 0, swapgs on the first trip to ring 3 swaps it in
    KernelGsBase::write(VirtAddr::zero());
}

pub fn set_kernel_stack(top: u64) {
    unsafe { (*(&raw mut BSP)).kernel_rsp = top };
    super::gdt::set_kernel_stack(top);
}
