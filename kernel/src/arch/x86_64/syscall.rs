//! `syscall` instruction entry. Builds the same TrapFrame an interrupt would, so syscalls,
//! interrupts and fresh threads all leave the kernel through `trap_return` with iretq.
//! Slower than sysret, but one exit path is worth a lot while the kernel is young.

use core::arch::global_asm;

use x86_64::VirtAddr;
use x86_64::registers::model_specific::{Efer, EferFlags, LStar, SFMask, Star};
use x86_64::registers::rflags::RFlags;

use super::gdt;
use super::trap::TrapFrame;

pub const VEC_SYSCALL: u64 = 0x100;

unsafe extern "C" {
    fn syscall_entry();
}

global_asm!(
    r#"
    .section .text.trap, "ax"
    .global syscall_entry
syscall_entry:
    swapgs
    movq %rsp, %gs:8
    movq %gs:0, %rsp
    pushq ${user_ss}
    pushq %gs:8
    pushq %r11
    pushq ${user_cs}
    pushq %rcx
    pushq $0
    pushq ${vec}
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
    movq %rsp, %rdi
    cld
    // interrupts stay off: the kernel isn't preemptible, syscalls that wait call the scheduler
    call syscall_dispatch
    jmp trap_return
"#,
    user_ss = const 0x1b,
    user_cs = const 0x23,
    vec = const VEC_SYSCALL,
    options(att_syntax)
);

pub fn init() {
    let sel = gdt::selectors();
    // the asm hardcodes these, make sure the GDT agrees
    assert_eq!(sel.user_data.0, 0x1b);
    assert_eq!(sel.user_code.0, 0x23);

    Star::write(sel.user_code, sel.user_data, sel.kernel_code, sel.kernel_data)
        .expect("bad STAR selectors");
    LStar::write(VirtAddr::new(syscall_entry as *const () as u64));
    SFMask::write(
        RFlags::INTERRUPT_FLAG | RFlags::DIRECTION_FLAG | RFlags::TRAP_FLAG | RFlags::ALIGNMENT_CHECK,
    );
    unsafe { Efer::update(|f| f.insert(EferFlags::SYSTEM_CALL_EXTENSIONS)) };
}

#[unsafe(no_mangle)]
extern "C" fn syscall_dispatch(frame: &mut TrapFrame) {
    super::smp::lock();
    crate::task::on_kernel_entry();
    frame.rax = crate::linux::dispatch(frame) as u64;
    super::smp::unlock();
}
