//! Clocks and sleeping.

use super::errno::{Errno, SysResult};
use super::uaccess;
use crate::arch::apic;

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub struct Timespec {
    pub sec: i64,
    pub nsec: i64,
}

const CLOCK_REALTIME: u64 = 0;
const CLOCK_REALTIME_COARSE: u64 = 5;
const TIMER_ABSTIME: u64 = 1;

static BOOT_UNIX_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

pub fn init(boot_time: core::time::Duration) {
    BOOT_UNIX_NS.store(boot_time.as_nanos() as u64, core::sync::atomic::Ordering::Relaxed);
}

/// Nanoseconds on the given clock. Every non realtime clock is the monotonic one, including
/// the cpu time clocks, which is wrong but harmless for what runs here.
pub fn now_ns(clock: u64) -> u64 {
    let mono = apic::monotonic_ns();
    match clock {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE => {
            BOOT_UNIX_NS.load(core::sync::atomic::Ordering::Relaxed) + mono
        }
        _ => mono,
    }
}

pub fn clock_gettime(clock: u64, ts: u64) -> SysResult {
    if clock > 11 {
        return Err(Errno::EINVAL);
    }
    uaccess::write(ts, to_timespec(now_ns(clock)))?;
    Ok(0)
}

pub fn clock_getres(clock: u64, ts: u64) -> SysResult {
    if clock > 11 {
        return Err(Errno::EINVAL);
    }
    if ts != 0 {
        uaccess::write(ts, Timespec { sec: 0, nsec: 1 })?;
    }
    Ok(0)
}

pub fn nanosleep(req: u64, _rem: u64) -> SysResult {
    let t: Timespec = uaccess::read(req)?;
    crate::task::sleep_ns(from_timespec(t)?);
    Ok(0)
}

pub fn clock_nanosleep(clock: u64, flags: u64, req: u64, _rem: u64) -> SysResult {
    let t = from_timespec(uaccess::read(req)?)?;
    let ns = if flags & TIMER_ABSTIME != 0 { t.saturating_sub(now_ns(clock)) } else { t };
    if ns > 0 {
        crate::task::sleep_ns(ns);
    }
    Ok(0)
}

pub fn to_timespec(ns: u64) -> Timespec {
    Timespec { sec: (ns / 1_000_000_000) as i64, nsec: (ns % 1_000_000_000) as i64 }
}

pub fn from_timespec(t: Timespec) -> Result<u64, Errno> {
    if t.sec < 0 || !(0..1_000_000_000).contains(&t.nsec) {
        return Err(Errno::EINVAL);
    }
    Ok((t.sec as u64).saturating_mul(1_000_000_000).saturating_add(t.nsec as u64))
}
