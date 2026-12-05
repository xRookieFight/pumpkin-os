//! Signal bookkeeping. Handlers are stored and reported back but nothing is delivered yet:
//! faults kill the process directly. Enough for musl and Rust std startup.

use super::errno::{Errno, SysResult};
use super::uaccess;
use crate::task::current_process;

pub const NSIG: usize = 64;

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct SigAction {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct StackT {
    sp: u64,
    flags: i32,
    _pad: i32,
    size: u64,
}

const SS_DISABLE: i32 = 2;

pub struct SignalState {
    actions: [SigAction; NSIG + 1],
    mask: u64,
    altstack: StackT,
}

impl Default for SignalState {
    fn default() -> Self {
        Self {
            actions: [SigAction::default(); NSIG + 1],
            mask: 0,
            altstack: StackT { flags: SS_DISABLE, ..Default::default() },
        }
    }
}

pub fn rt_sigaction(sig: u64, act: u64, old: u64, setsize: u64) -> SysResult {
    let sig = sig as usize;
    if sig == 0 || sig > NSIG || setsize != 8 {
        return Err(Errno::EINVAL);
    }
    let p = current_process().ok_or(Errno::ESRCH)?;
    let prev = p.signals.lock().actions[sig];
    if old != 0 {
        uaccess::write(old, prev)?;
    }
    if act != 0 {
        // SIGKILL and SIGSTOP can't be caught
        if sig == 9 || sig == 19 {
            return Err(Errno::EINVAL);
        }
        let new: SigAction = uaccess::read(act)?;
        p.signals.lock().actions[sig] = new;
    }
    Ok(0)
}

pub fn rt_sigprocmask(how: u64, set: u64, old: u64, setsize: u64) -> SysResult {
    if setsize != 8 {
        return Err(Errno::EINVAL);
    }
    let p = current_process().ok_or(Errno::ESRCH)?;
    let cur = p.signals.lock().mask;
    if old != 0 {
        uaccess::write(old, cur)?;
    }
    if set != 0 {
        let s: u64 = uaccess::read(set)?;
        let new = match how {
            0 => cur | s,  // SIG_BLOCK
            1 => cur & !s, // SIG_UNBLOCK
            2 => s,        // SIG_SETMASK
            _ => return Err(Errno::EINVAL),
        };
        p.signals.lock().mask = new;
    }
    Ok(0)
}

pub fn sigaltstack(ss: u64, old: u64) -> SysResult {
    let p = current_process().ok_or(Errno::ESRCH)?;
    let cur = p.signals.lock().altstack;
    if old != 0 {
        uaccess::write(old, cur)?;
    }
    if ss != 0 {
        let new: StackT = uaccess::read(ss)?;
        p.signals.lock().altstack = new;
    }
    Ok(0)
}
