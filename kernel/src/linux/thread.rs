//! clone(2) for threads, and the bits of kill that abort() needs.

use core::sync::atomic::Ordering;

use super::errno::{Errno, SysResult};
use super::uaccess;
use crate::arch::trap::TrapFrame;
use crate::task;

const CLONE_VM: u64 = 0x100;
const CLONE_FS: u64 = 0x200;
const CLONE_FILES: u64 = 0x400;
const CLONE_SIGHAND: u64 = 0x800;
const CLONE_THREAD: u64 = 0x1_0000;
const CLONE_SYSVSEM: u64 = 0x4_0000;
const CLONE_SETTLS: u64 = 0x8_0000;
const CLONE_PARENT_SETTID: u64 = 0x10_0000;
const CLONE_CHILD_CLEARTID: u64 = 0x20_0000;
const CLONE_DETACHED: u64 = 0x40_0000;
const CLONE_CHILD_SETTID: u64 = 0x100_0000;

const THREAD_FLAGS: u64 = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;
const KNOWN: u64 = THREAD_FLAGS
    | CLONE_SYSVSEM
    | CLONE_SETTLS
    | CLONE_PARENT_SETTID
    | CLONE_CHILD_CLEARTID
    | CLONE_DETACHED
    | CLONE_CHILD_SETTID;

/// x86_64 argument order: flags, stack, parent_tid, child_tid, tls.
pub fn clone(frame: &TrapFrame, flags: u64, stack: u64, ptid: u64, ctid: u64, tls: u64) -> SysResult {
    let flags = flags & !0xff; // low byte is the exit signal, meaningless for threads
    if flags & CLONE_THREAD == 0 {
        return super::process::vfork(frame, flags, stack);
    }
    if flags & THREAD_FLAGS != THREAD_FLAGS || flags & !KNOWN != 0 {
        return Err(Errno::ENOSYS);
    }
    let me = task::current();
    let process = me.process.clone().ok_or(Errno::EINVAL)?;

    let mut child = *frame;
    child.rax = 0;
    if stack != 0 {
        child.rsp = stack;
    }
    let fs = if flags & CLONE_SETTLS != 0 {
        tls
    } else {
        x86_64::registers::model_specific::FsBase::read().as_u64()
    };
    let t = task::new_user_thread(process, &child, fs);
    let tid = t.tid as u64;

    if flags & CLONE_PARENT_SETTID != 0 {
        uaccess::write(ptid, tid as u32)?;
    }
    if flags & CLONE_CHILD_SETTID != 0 {
        uaccess::write(ctid, tid as u32)?;
    }
    if flags & CLONE_CHILD_CLEARTID != 0 {
        t.clear_child_tid.store(ctid, Ordering::Relaxed);
    }
    task::make_ready(t);
    Ok(tid)
}

/// kill, tkill and tgkill. Signals aren't delivered yet, so anything sent to ourselves that
/// would kill by default does exactly that. That's what abort() and panics rely on.
pub fn kill_self(sig: u64) -> SysResult {
    match sig {
        0 => Ok(0),
        // SIGCHLD, SIGCONT, SIGURG, SIGWINCH are ignored by default
        17 | 18 | 23 | 28 => Ok(0),
        1..=64 => task::exit_group(128 + sig as i32),
        _ => Err(Errno::EINVAL),
    }
}
