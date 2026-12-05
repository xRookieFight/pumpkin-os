//! Making and managing other processes: the vfork flavour of clone, execve, wait4, kill.
//! There's no fork with copy on write. Everything that starts programs here (musl's
//! posix_spawn, so Rust's Command) gets by with a vfork child that execs right away.

use alloc::string::String;
use alloc::vec::Vec;

use super::errno::Errno;
use super::{SysResult, uaccess};
use crate::arch::trap::TrapFrame;
use crate::fs::Kind;
use crate::task;

const CLONE_VM: u64 = 0x100;
const CLONE_VFORK: u64 = 0x4000;

const WNOHANG: u64 = 1;

/// clone without CLONE_THREAD, and vfork. Only the vfork shape works: the child borrows our
/// address space and we sleep until it has called execve or exited.
pub fn vfork(frame: &TrapFrame, flags: u64, stack: u64) -> SysResult {
    if flags & !0xff != CLONE_VM | CLONE_VFORK {
        // a real fork needs copy on write, nothing we run asks for one
        return Err(Errno::ENOSYS);
    }
    let me = task::current();
    let parent = me.process.clone().ok_or(Errno::EINVAL)?;
    let child = parent.vfork_child();

    let mut regs = *frame;
    regs.rax = 0;
    if stack != 0 {
        regs.rsp = stack;
    }
    let fs = x86_64::registers::model_specific::FsBase::read().as_u64();
    task::make_ready(task::new_user_thread(child.clone(), &regs, fs));
    drop(me);
    while !child.vfork_done() {
        task::wait_child_event();
    }
    Ok(child.pid as u64)
}

pub fn execve(path: u64, argv: u64, envp: u64) -> SysResult {
    let path = uaccess::read_cstr(path, 4096)?;
    let argv = read_strings(argv)?;
    let envp = read_strings(envp)?;
    let abs = super::fs::resolve(super::fs::AT_FDCWD as u64, &path, true)?;
    let inode = crate::fs::lookup(&abs)?;
    if inode.kind() != Kind::File {
        return Err(Errno::EACCES);
    }
    if task::current_process().is_some_and(|p| p.thread_count() > 1) {
        // would have to kill the other threads first; nothing we run execs from a threaded process
        return Err(Errno::EAGAIN);
    }
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let envp: Vec<&str> = envp.iter().map(String::as_str).collect();
    let (vm, regs) = task::load_image(&*inode, &argv, &envp).map_err(|e| {
        kprintln!("execve {abs}: {e}");
        Errno::ENOEXEC
    })?;
    task::exec_replace(vm, &regs, &abs);
}

/// A NULL terminated array of string pointers, argv style.
fn read_strings(at: u64) -> Result<Vec<String>, Errno> {
    let mut out = Vec::new();
    if at == 0 {
        return Ok(out);
    }
    loop {
        let ptr: u64 = uaccess::read(at + out.len() as u64 * 8)?;
        if ptr == 0 {
            return Ok(out);
        }
        if out.len() >= 4096 {
            return Err(Errno::E2BIG);
        }
        out.push(uaccess::read_cstr(ptr, 128 * 1024)?);
    }
}

pub fn wait4(pid: u64, status: u64, options: u64, rusage: u64) -> SysResult {
    let me = task::current_process().ok_or(Errno::ECHILD)?;
    let pid = pid as i64 as i32;
    // process groups don't exist, so "any child in my group" is any child
    let pid = if pid == 0 || pid < -1 { -1 } else { pid };
    loop {
        match me.reap_child(pid) {
            Err(()) => return Err(Errno::ECHILD),
            Ok(Some(child)) => {
                if status != 0 {
                    uaccess::write(status, child.wait_status())?;
                }
                if rusage != 0 {
                    uaccess::write_bytes(rusage, &[0u8; 144])?;
                }
                return Ok(child.pid as u64);
            }
            Ok(None) if options & WNOHANG != 0 => return Ok(0),
            Ok(None) => task::wait_child_event(),
        }
    }
}

pub fn kill(pid: u64, sig: u64) -> SysResult {
    let pid = pid as i64 as i32;
    let me = task::current_process().ok_or(Errno::ESRCH)?;
    if pid == 0 || pid == me.pid as i32 {
        return super::thread::kill_self(sig);
    }
    if pid < 0 {
        // groups again: nobody sends to -1 on a box with one program
        return Err(Errno::EPERM);
    }
    let target = task::find_process(pid as u32).ok_or(Errno::ESRCH)?;
    match sig {
        0 => Ok(0),
        // SIGCHLD, SIGCONT, SIGURG, SIGWINCH are ignored by default
        17 | 18 | 23 | 28 => Ok(0),
        1..=64 => {
            task::kill_process(&target, sig as i32);
            Ok(0)
        }
        _ => Err(Errno::EINVAL),
    }
}

pub fn getppid() -> SysResult {
    Ok(task::current_process().map_or(0, |p| p.parent_pid()) as u64)
}
