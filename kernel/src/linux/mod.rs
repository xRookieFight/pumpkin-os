//! The Linux x86_64 syscall ABI, or the part of it Pumpkin and the shell actually use.
//! Numbers and struct layouts follow arch/x86/entry/syscalls/syscall_64.tbl.

pub mod epoll;
pub mod errno;
mod fs;
mod futex;
mod io;
mod mem;
mod net;
mod process;
pub mod signal;
mod thread;
pub mod time;
pub mod uaccess;

use alloc::sync::Arc;
use alloc::collections::BTreeSet;

use spin::Mutex;

use self::errno::{Errno, SysResult};
use crate::arch::trap::TrapFrame;
use crate::task::{self, Thread};

const AT_FDCWD: u64 = -100i64 as u64;

pub fn dispatch(frame: &mut TrapFrame) -> i64 {
    let a = [frame.rdi, frame.rsi, frame.rdx, frame.r10, frame.r8, frame.r9];
    let nr = frame.rax;
    let r: SysResult = match nr {
        0 => io::read(a[0], a[1], a[2]),
        1 => io::write(a[0], a[1], a[2]),
        2 => fs::open(a[0], a[1], a[2]),
        3 => io::close(a[0]),
        4 => fs::stat(a[0], a[1]),
        5 => fs::fstat(a[0], a[1]),
        6 => fs::lstat(a[0], a[1]),
        7 => io::poll(a[0], a[1], a[2]),
        8 => io::lseek(a[0], a[1], a[2]),
        9 => mem::mmap(a[0], a[1], a[2], a[3], a[4], a[5]),
        10 => mem::mprotect(a[0], a[1], a[2]),
        11 => mem::munmap(a[0], a[1]),
        12 => mem::brk(a[0]),
        13 => signal::rt_sigaction(a[0], a[1], a[2], a[3]),
        14 => signal::rt_sigprocmask(a[0], a[1], a[2], a[3]),
        16 => io::ioctl(a[0], a[1], a[2]),
        17 => io::pread(a[0], a[1], a[2], a[3]),
        18 => io::pwrite(a[0], a[1], a[2], a[3]),
        19 => io::readv(a[0], a[1], a[2]),
        20 => io::writev(a[0], a[1], a[2]),
        21 => fs::access(a[0], a[1]),
        22 => io::pipe2(a[0], 0),
        24 => {
            task::yield_now();
            Ok(0)
        }
        25 => mem::mremap(a[0], a[1], a[2], a[3], a[4]),
        28 => mem::madvise(a[0], a[1], a[2]),
        32 => io::dup(a[0]),
        33 => io::dup2(a[0], a[1]),
        35 => time::nanosleep(a[0], a[1]),
        39 => pid(),
        41 => net::socket(a[0], a[1], a[2]),
        42 => net::connect(a[0], a[1], a[2]),
        43 => net::accept4(a[0], a[1], a[2], 0),
        44 => net::sendto(a[0], a[1], a[2], a[3], a[4], a[5]),
        45 => net::recvfrom(a[0], a[1], a[2], a[3], a[4], a[5]),
        46 => net::sendmsg(a[0], a[1], a[2]),
        47 => net::recvmsg(a[0], a[1], a[2]),
        48 => net::shutdown(a[0], a[1]),
        49 => net::bind(a[0], a[1], a[2]),
        50 => net::listen(a[0], a[1]),
        51 => net::getsockname(a[0], a[1], a[2]),
        52 => net::getpeername(a[0], a[1], a[2]),
        53 => net::socketpair(a[0], a[1], a[2], a[3]),
        54 => net::setsockopt(a[0], a[1], a[2], a[3], a[4]),
        55 => net::getsockopt(a[0], a[1], a[2], a[3], a[4]),
        56 => thread::clone(frame, a[0], a[1], a[2], a[3], a[4]),
        60 => task::exit_current((a[0] & 0xff) as i32),
        57 => Err(Errno::ENOSYS), // fork: no copy on write, posix_spawn uses vfork instead
        58 => process::vfork(frame, 0x100 | 0x4000, 0),
        59 => process::execve(a[0], a[1], a[2]),
        61 => process::wait4(a[0], a[1], a[2], a[3]),
        62 => process::kill(a[0], a[1]),
        63 => uname(a[0]),
        72 => io::fcntl(a[0], a[1], a[2]),
        73 | 74 | 75 => Ok(0), // flock, fsync, fdatasync: nothing is cached behind the fs
        76 => fs::truncate(a[0], a[1]),
        77 => fs::ftruncate(a[0], a[1]),
        79 => fs::getcwd(a[0], a[1]),
        80 => fs::chdir(a[0]),
        81 => fs::fchdir(a[0]),
        82 => fs::rename(a[0], a[1]),
        83 => fs::mkdir(a[0], a[1]),
        84 => fs::rmdir(a[0]),
        85 => fs::creat(a[0], a[1]),
        87 => fs::unlink(a[0]),
        88 => fs::symlinkat(a[0], AT_FDCWD, a[1]),
        89 => fs::readlink(a[0], a[1], a[2]),
        90..=94 => Ok(0), // chmod, fchmod, chown, fchown, lchown: permissions aren't enforced
        95 => fs::umask(a[0]),
        96 => gettimeofday(a[0]),
        102 | 104 | 107 | 108 => Ok(0), // getuid, getgid, geteuid, getegid: everyone is root
        110 => process::getppid(),
        131 => signal::sigaltstack(a[0], a[1]),
        137 => fs::statfs(a[0], a[1]),
        138 => fs::fstatfs(a[0], a[1]),
        157 => prctl(a[0], a[1]),
        158 => arch_prctl(a[0], a[1]),
        169 => reboot(a[0], a[1], a[2]),
        186 => Ok(task::current().tid as u64),
        200 => thread::kill_self(a[1]), // tkill(tid, sig)
        201 => time_(a[0]),
        202 => futex::futex(a[0], a[1], a[2], a[3], a[4], a[5]),
        204 => sched_getaffinity(a[0], a[1], a[2]),
        213 => epoll::epoll_create1(0),
        217 => fs::getdents64(a[0], a[1], a[2]),
        218 => set_tid_address(a[0]),
        228 => time::clock_gettime(a[0], a[1]),
        229 => time::clock_getres(a[0], a[1]),
        230 => time::clock_nanosleep(a[0], a[1], a[2], a[3]),
        231 => task::exit_group((a[0] & 0xff) as i32),
        232 => epoll::epoll_wait(a[0], a[1], a[2], a[3]),
        233 => epoll::epoll_ctl(a[0], a[1], a[2], a[3]),
        234 => thread::kill_self(a[2]), // tgkill(tgid, tid, sig)
        257 => fs::openat(a[0], a[1], a[2], a[3]),
        258 => fs::mkdirat(a[0], a[1], a[2]),
        260 | 268 => Ok(0), // fchownat, fchmodat
        262 => fs::newfstatat(a[0], a[1], a[2], a[3]),
        263 => fs::unlinkat(a[0], a[1], a[2]),
        264 => fs::renameat2(a[0], a[1], a[2], a[3], 0),
        266 => fs::symlinkat(a[0], a[1], a[2]),
        267 => fs::readlinkat(a[0], a[1], a[2], a[3]),
        269 | 439 => fs::faccessat(a[0], a[1], a[2], a[3]),
        271 => io::ppoll(a[0], a[1], a[2], a[3]),
        273 => Ok(0), // set_robust_list: we never need to walk it
        280 => fs::utimensat(a[0], a[1], a[2], a[3]),
        281 => epoll::epoll_wait(a[0], a[1], a[2], a[3]), // epoll_pwait, mask ignored
        253 => fs::inotify_init1(0),
        254 => fs::inotify_add_watch(a[0], a[1], a[2]),
        255 => fs::inotify_rm_watch(a[0], a[1]),
        284 => epoll::eventfd2(a[0], 0),
        285 => fs::fallocate(a[0], a[1], a[2], a[3]),
        288 => net::accept4(a[0], a[1], a[2], a[3]),
        290 => epoll::eventfd2(a[0], a[1]),
        291 => epoll::epoll_create1(a[0]),
        292 => io::dup3(a[0], a[1], a[2]),
        293 => io::pipe2(a[0], a[1]),
        294 => fs::inotify_init1(a[0]),
        295 => io::preadv(a[0], a[1], a[2], a[3]),
        296 => io::pwritev(a[0], a[1], a[2], a[3]),
        302 => prlimit64(a[0], a[1], a[2], a[3]),
        316 => fs::renameat2(a[0], a[1], a[2], a[3], a[4]),
        318 => getrandom(a[0], a[1], a[2]),
        // statx: unimplemented on purpose, std and musl fall back to newfstatat quietly
        326 => io::copy_file_range(a[0], a[1], a[2], a[3], a[4]),
        332 => Err(Errno::ENOSYS),
        441 => epoll::epoll_pwait2(a[0], a[1], a[2], a[3]),
        _ => unimplemented(nr),
    };
    match r {
        Ok(v) => v as i64,
        Err(e) => -(e.0 as i64),
    }
}

/// Logs each unknown syscall number once, so the console doesn't drown in repeats.
fn unimplemented(nr: u64) -> SysResult {
    static SEEN: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());
    if SEEN.lock().insert(nr) {
        kprintln!("unimplemented syscall {nr}");
    }
    Err(Errno::ENOSYS)
}

/// Runs in the context of a thread that's exiting: clears its tid word like Linux does, which is
/// how pthread_join notices the thread is gone.
pub fn thread_exit_hook(t: &Arc<Thread>) {
    let addr = t.clear_child_tid.load(core::sync::atomic::Ordering::Relaxed);
    if addr != 0 {
        let _ = uaccess::write(addr, 0u32);
        futex::wake(addr, 1, u32::MAX);
    }
}

fn pid() -> SysResult {
    task::current_process().map(|p| p.pid as u64).ok_or(Errno::ESRCH)
}

fn set_tid_address(addr: u64) -> SysResult {
    let me = task::current();
    me.clear_child_tid.store(addr, core::sync::atomic::Ordering::Relaxed);
    Ok(me.tid as u64)
}

fn arch_prctl(code: u64, addr: u64) -> SysResult {
    const ARCH_SET_FS: u64 = 0x1002;
    const ARCH_GET_FS: u64 = 0x1003;
    match code {
        ARCH_SET_FS => {
            if addr >= crate::mm::vm::USER_END {
                return Err(Errno::EPERM);
            }
            task::current().set_fs_base(addr);
            Ok(0)
        }
        ARCH_GET_FS => {
            let fs = x86_64::registers::model_specific::FsBase::read().as_u64();
            uaccess::write(addr, fs)?;
            Ok(0)
        }
        _ => Err(Errno::EINVAL),
    }
}

fn reboot(magic1: u64, magic2: u64, cmd: u64) -> SysResult {
    const MAGIC1: u64 = 0xfee1_dead;
    const RESTART: u64 = 0x0123_4567;
    const HALT: u64 = 0xcdef_0123;
    const POWER_OFF: u64 = 0x4321_fedc;
    if magic1 != MAGIC1 || ![672274793, 85072278, 369367448, 537993216].contains(&magic2) {
        return Err(Errno::EINVAL);
    }
    match cmd {
        RESTART => {
            crate::fs::shutdown();
            crate::drivers::acpi::reboot()
        }
        HALT | POWER_OFF => {
            crate::fs::shutdown();
            crate::drivers::acpi::power_off()
        }
        // CAD on/off and friends
        _ => Ok(0),
    }
}

fn prctl(op: u64, arg: u64) -> SysResult {
    const PR_SET_NAME: u64 = 15;
    const PR_GET_NAME: u64 = 16;
    match op {
        // thread names are only cosmetic here, tokio and rayon set them on every worker
        PR_SET_NAME => Ok(0),
        PR_GET_NAME => {
            uaccess::write_bytes(arg, b"pumpkin\0")?;
            Ok(0)
        }
        _ => Err(Errno::EINVAL),
    }
}

fn uname(buf: u64) -> SysResult {
    // sysname says Linux on purpose: we implement its ABI, and some code checks for it
    let fields: [&str; 6] = ["Linux", "pumpkin-os", "6.1.0-pumpkin", "pumpkin-os", "x86_64", "(none)"];
    let mut out = [0u8; 65 * 6];
    for (i, f) in fields.iter().enumerate() {
        out[i * 65..i * 65 + f.len()].copy_from_slice(f.as_bytes());
    }
    uaccess::write_bytes(buf, &out)?;
    Ok(0)
}

fn gettimeofday(tv: u64) -> SysResult {
    if tv != 0 {
        let ns = time::now_ns(0);
        uaccess::write(tv, [(ns / 1_000_000_000) as i64, ((ns % 1_000_000_000) / 1000) as i64])?;
    }
    Ok(0)
}

fn time_(t: u64) -> SysResult {
    let secs = time::now_ns(0) / 1_000_000_000;
    if t != 0 {
        uaccess::write(t, secs as i64)?;
    }
    Ok(secs)
}

fn sched_getaffinity(_pid: u64, size: u64, mask: u64) -> SysResult {
    if size < 8 {
        return Err(Errno::EINVAL);
    }
    let n = crate::arch::smp::cpu_count();
    let bits = if n >= 64 { u64::MAX } else { (1u64 << n) - 1 };
    uaccess::write(mask, bits)?;
    Ok(8)
}

fn prlimit64(_pid: u64, res: u64, new: u64, old: u64) -> SysResult {
    const RLIMIT_STACK: u64 = 3;
    const RLIMIT_NOFILE: u64 = 7;
    const INFINITY: u64 = u64::MAX;
    if old != 0 {
        let lim = match res {
            RLIMIT_STACK => [crate::mm::vm::STACK_SIZE, INFINITY],
            // one program owns the box, so it may as well have the whole table; Pumpkin warns
            // below a few thousand since every player costs a socket or two
            RLIMIT_NOFILE => [crate::fs::file::MAX_FDS as u64; 2],
            _ => [INFINITY, INFINITY],
        };
        uaccess::write(old, lim)?;
    }
    // setting limits is accepted and ignored
    let _ = new;
    Ok(0)
}

fn getrandom(buf: u64, len: u64, _flags: u64) -> SysResult {
    let len = len.min(1 << 20) as usize;
    let mut data = alloc::vec![0u8; len];
    crate::arch::random_bytes(&mut data);
    uaccess::write_bytes(buf, &data)?;
    Ok(len as u64)
}
