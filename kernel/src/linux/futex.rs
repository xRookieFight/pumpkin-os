//! futex(2): the one primitive under every Mutex, Condvar, thread join and tokio park.

use alloc::sync::Arc;
use alloc::vec::Vec;

use spin::Mutex;

use super::errno::{Errno, SysResult};
use super::time::{Timespec, from_timespec, now_ns};
use super::uaccess;
use crate::task::{self, Thread, WaitToken, Wakeup};

const FUTEX_WAIT: u64 = 0;
const FUTEX_WAKE: u64 = 1;
const FUTEX_REQUEUE: u64 = 3;
const FUTEX_CMP_REQUEUE: u64 = 4;
const FUTEX_WAIT_BITSET: u64 = 9;
const FUTEX_WAKE_BITSET: u64 = 10;
const FUTEX_PRIVATE_FLAG: u64 = 128;
const FUTEX_CLOCK_REALTIME: u64 = 256;

const CLOCK_MONOTONIC: u64 = 1;
const CLOCK_REALTIME: u64 = 0;

struct Waiter {
    pid: u32,
    addr: u64,
    bitset: u32,
    thread: Arc<Thread>,
    token: WaitToken,
}

// a flat list is fine while the waiter count stays in the dozens; hash it if that changes
static WAITERS: Mutex<Vec<Waiter>> = Mutex::new(Vec::new());

pub fn futex(addr: u64, op: u64, val: u64, timeout: u64, addr2: u64, val3: u64) -> SysResult {
    if addr % 4 != 0 {
        return Err(Errno::EINVAL);
    }
    let realtime = op & FUTEX_CLOCK_REALTIME != 0;
    match op & !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME) {
        FUTEX_WAIT => {
            let deadline = relative_deadline(timeout)?;
            wait(addr, val as u32, u32::MAX, deadline)
        }
        FUTEX_WAIT_BITSET => {
            if val3 as u32 == 0 {
                return Err(Errno::EINVAL);
            }
            let clock = if realtime { CLOCK_REALTIME } else { CLOCK_MONOTONIC };
            let deadline = absolute_deadline(timeout, clock)?;
            wait(addr, val as u32, val3 as u32, deadline)
        }
        FUTEX_WAKE => Ok(wake(addr, val as usize, u32::MAX)),
        FUTEX_WAKE_BITSET => {
            if val3 as u32 == 0 {
                return Err(Errno::EINVAL);
            }
            Ok(wake(addr, val as usize, val3 as u32))
        }
        FUTEX_REQUEUE => Ok(requeue(addr, val as usize, addr2, timeout as usize)),
        FUTEX_CMP_REQUEUE => {
            let cur: u32 = uaccess::read(addr)?;
            if cur != val3 as u32 {
                return Err(Errno::EAGAIN);
            }
            // for the requeue ops the "timeout" slot carries the requeue limit
            Ok(requeue(addr, val as usize, addr2, timeout as usize))
        }
        _ => Err(Errno::ENOSYS),
    }
}

fn wait(addr: u64, expected: u32, bitset: u32, deadline: Option<u64>) -> SysResult {
    let pid = current_pid()?;
    // no lost wakeups: the kernel can't be preempted between this read and blocking, and with
    // one CPU nobody else can store + wake in between
    let cur: u32 = uaccess::read(addr)?;
    if cur != expected {
        return Err(Errno::EAGAIN);
    }
    let (thread, token) = task::begin_wait();
    WAITERS.lock().push(Waiter { pid, addr, bitset, thread, token });
    match task::block(token, deadline) {
        Wakeup::Woken => Ok(0),
        Wakeup::TimedOut => {
            WAITERS.lock().retain(|w| w.token != token || w.pid != pid || w.addr != addr);
            Err(Errno::ETIMEDOUT)
        }
    }
}

/// Wakes up to `n` waiters on `addr` whose bitset overlaps `bitset`. Also used on thread exit.
pub fn wake(addr: u64, n: usize, bitset: u32) -> u64 {
    let Ok(pid) = current_pid() else { return 0 };
    let mut woken = 0;
    let mut list = WAITERS.lock();
    let mut i = 0;
    while i < list.len() && woken < n {
        let w = &list[i];
        if w.pid == pid && w.addr == addr && w.bitset & bitset != 0 {
            let w = list.remove(i);
            if task::wake(&w.thread, w.token) {
                woken += 1;
            }
        } else {
            i += 1;
        }
    }
    woken as u64
}

fn requeue(addr: u64, wake_n: usize, addr2: u64, move_n: usize) -> u64 {
    let woken = wake(addr, wake_n, u32::MAX);
    let Ok(pid) = current_pid() else { return woken };
    let mut moved = 0;
    for w in WAITERS.lock().iter_mut() {
        if moved >= move_n {
            break;
        }
        if w.pid == pid && w.addr == addr {
            w.addr = addr2;
            moved += 1;
        }
    }
    woken + moved as u64
}

fn relative_deadline(timeout: u64) -> Result<Option<u64>, Errno> {
    if timeout == 0 {
        return Ok(None);
    }
    let t: Timespec = uaccess::read(timeout)?;
    Ok(Some(now_ns(CLOCK_MONOTONIC).saturating_add(from_timespec(t)?)))
}

fn absolute_deadline(timeout: u64, clock: u64) -> Result<Option<u64>, Errno> {
    if timeout == 0 {
        return Ok(None);
    }
    let t = from_timespec(uaccess::read(timeout)?)?;
    // the scheduler sleeps on the monotonic clock, so shift realtime deadlines over
    let mono_now = now_ns(CLOCK_MONOTONIC);
    let left = t.saturating_sub(now_ns(clock));
    Ok(Some(mono_now.saturating_add(left)))
}

fn current_pid() -> Result<u32, Errno> {
    task::current_process().map(|p| p.pid).ok_or(Errno::ESRCH)
}
