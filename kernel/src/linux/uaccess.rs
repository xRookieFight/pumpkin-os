//! Reading and writing user memory from syscalls. Every access first makes sure the pages are
//! backed and allowed, so a bad pointer turns into EFAULT instead of a kernel page fault.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use super::errno::Errno;
use crate::task::current_process;

fn ensure(ptr: u64, len: usize, write: bool) -> Result<(), Errno> {
    if len == 0 {
        return Ok(());
    }
    let p = current_process().ok_or(Errno::EFAULT)?;
    p.vm.lock().ensure(ptr, len as u64, write).map_err(|_| Errno::EFAULT)
}

pub fn read_bytes(ptr: u64, len: usize) -> Result<Vec<u8>, Errno> {
    ensure(ptr, len, false)?;
    let mut buf = vec![0u8; len];
    unsafe { core::ptr::copy_nonoverlapping(ptr as *const u8, buf.as_mut_ptr(), len) };
    Ok(buf)
}

pub fn write_bytes(ptr: u64, data: &[u8]) -> Result<(), Errno> {
    ensure(ptr, data.len(), true)?;
    unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len()) };
    Ok(())
}

pub fn read<T: Copy>(ptr: u64) -> Result<T, Errno> {
    ensure(ptr, size_of::<T>(), false)?;
    Ok(unsafe { (ptr as *const T).read_unaligned() })
}

pub fn write<T: Copy>(ptr: u64, val: T) -> Result<(), Errno> {
    ensure(ptr, size_of::<T>(), true)?;
    unsafe { (ptr as *mut T).write_unaligned(val) };
    Ok(())
}

/// Reads a NUL terminated string, at most `max` bytes long.
pub fn read_cstr(ptr: u64, max: usize) -> Result<String, Errno> {
    let mut out = Vec::new();
    let mut at = ptr;
    while out.len() < max {
        // page at a time, strings can sit right before an unmapped page
        let in_page = (4096 - (at % 4096)) as usize;
        let chunk = read_bytes(at, in_page.min(max - out.len()))?;
        if let Some(nul) = chunk.iter().position(|&b| b == 0) {
            out.extend_from_slice(&chunk[..nul]);
            return String::from_utf8(out).map_err(|_| Errno::EINVAL);
        }
        out.extend_from_slice(&chunk);
        at += chunk.len() as u64;
    }
    Err(Errno::ENAMETOOLONG)
}
