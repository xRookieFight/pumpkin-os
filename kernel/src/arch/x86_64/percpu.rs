//! Per CPU block reached through GS while in the kernel, one per core.
//! The asm in syscall.rs uses fixed offsets into it, keep the field order in sync.

use x86_64::VirtAddr;
use x86_64::registers::model_specific::{GsBase, KernelGsBase};

pub const MAX_CPUS: usize = 64;

#[repr(C)]
pub struct PerCpu {
    /// gs:0, top of the current thread's kernel stack, loaded on syscall entry
    pub kernel_rsp: u64,
    /// gs:8, user rsp parked here during the syscall entry stack switch
    pub user_rsp: u64,
    /// gs:16, our index into every per CPU table, 0 is the BSP
    pub id: u64,
}

static mut CPUS: [PerCpu; MAX_CPUS] = [const { PerCpu { kernel_rsp: 0, user_rsp: 0, id: 0 } }; MAX_CPUS];

pub fn init(id: usize) {
    unsafe {
        let me = &raw mut CPUS[id];
        (*me).id = id as u64;
        GsBase::write(VirtAddr::from_ptr(me));
    }
    // user gs starts at 0, swapgs on the first trip to ring 3 swaps it in
    KernelGsBase::write(VirtAddr::zero());
}

/// Which CPU we're on. Only meaningful in the kernel, where GS points at our block.
pub fn id() -> usize {
    let v: u64;
    unsafe { core::arch::asm!("mov {}, gs:[16]", out(reg) v, options(nostack, readonly, preserves_flags)) };
    v as usize
}

pub fn set_kernel_stack(top: u64) {
    let id = id();
    unsafe { CPUS[id].kernel_rsp = top };
    super::gdt::set_kernel_stack(id, top);
}
