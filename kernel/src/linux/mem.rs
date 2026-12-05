//! mmap, munmap, mprotect, brk. Anonymous memory only for now.

use super::errno::{Errno, SysResult};
use crate::mm::vm::{PROT_EXEC, PROT_READ, PROT_WRITE, USER_END, page_up};
use crate::task::current_process;

const MAP_SHARED: u64 = 0x01;
const MAP_PRIVATE: u64 = 0x02;
const MAP_FIXED: u64 = 0x10;
const MAP_ANONYMOUS: u64 = 0x20;
const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;

pub fn mmap(addr: u64, len: u64, prot: u64, flags: u64, fd: u64, off: u64) -> SysResult {
    if len == 0 || addr & 0xfff != 0 || flags & (MAP_SHARED | MAP_PRIVATE) == 0 {
        return Err(Errno::EINVAL);
    }
    // only device memory can be mapped from a file, the framebuffer in practice
    let device = if flags & MAP_ANONYMOUS == 0 {
        let f = super::io::file(fd)?;
        let (phys, size) = f.file.mmap_phys().ok_or(Errno::ENODEV)?;
        if off & 0xfff != 0 || off.saturating_add(page_up(len)) > page_up(size) {
            return Err(Errno::EINVAL);
        }
        Some(phys + off)
    } else {
        None
    };
    let len = page_up(len);
    if len >= USER_END {
        return Err(Errno::ENOMEM);
    }
    let prot = prot_bits(prot);
    let p = current_process().ok_or(Errno::ESRCH)?;
    let mut vm = p.vm.lock();

    let at = if flags & MAP_FIXED_NOREPLACE != 0 {
        if !vm.is_free(addr, len) {
            return Err(Errno::EEXIST);
        }
        addr
    } else if flags & MAP_FIXED != 0 {
        if addr + len > USER_END {
            return Err(Errno::ENOMEM);
        }
        addr
    } else if addr != 0 && vm.is_free(addr, len) {
        addr
    } else {
        vm.find_free(len).ok_or(Errno::ENOMEM)?
    };
    match device {
        Some(phys) => vm.map_device(at, len, prot, phys),
        // MAP_SHARED anon only matters across fork, which we don't have, so it's the same as private
        None => vm.map(at, len, prot),
    }
    Ok(at)
}

pub fn munmap(addr: u64, len: u64) -> SysResult {
    if addr & 0xfff != 0 || len == 0 || addr.saturating_add(len) > USER_END {
        return Err(Errno::EINVAL);
    }
    current_process().ok_or(Errno::ESRCH)?.vm.lock().unmap(addr, len);
    Ok(0)
}

pub fn mprotect(addr: u64, len: u64, prot: u64) -> SysResult {
    if addr & 0xfff != 0 {
        return Err(Errno::EINVAL);
    }
    if len == 0 {
        return Ok(0);
    }
    let p = current_process().ok_or(Errno::ESRCH)?;
    p.vm.lock().protect(addr, len, prot_bits(prot)).map_err(|_| Errno::ENOMEM)?;
    Ok(0)
}

pub fn mremap(old: u64, old_len: u64, new_len: u64, flags: u64, new_addr: u64) -> SysResult {
    const MREMAP_MAYMOVE: u64 = 1;
    const MREMAP_FIXED: u64 = 2;
    if old & 0xfff != 0 || new_len == 0 || flags & !(MREMAP_MAYMOVE | MREMAP_FIXED) != 0 {
        return Err(Errno::EINVAL);
    }
    let (old_len, new_len) = (page_up(old_len), page_up(new_len));
    if new_len >= USER_END {
        return Err(Errno::ENOMEM);
    }
    let p = current_process().ok_or(Errno::ESRCH)?;
    let mut vm = p.vm.lock();
    if flags & MREMAP_FIXED != 0 {
        if flags & MREMAP_MAYMOVE == 0 || new_addr & 0xfff != 0 {
            return Err(Errno::EINVAL);
        }
        vm.unmap(new_addr, new_len);
        vm.relocate(old, new_addr, old_len.min(new_len)).map_err(|_| Errno::EFAULT)?;
        vm.unmap(old, old_len);
        return Ok(new_addr);
    }
    if new_len <= old_len {
        vm.unmap(old + new_len, old_len - new_len);
        return Ok(old);
    }
    // grow in place if the space after it is free, otherwise move
    if vm.is_free(old + old_len, new_len - old_len) {
        let prot = vm.prot_at(old).ok_or(Errno::EFAULT)?;
        vm.map(old + old_len, new_len - old_len, prot);
        return Ok(old);
    }
    if flags & MREMAP_MAYMOVE == 0 {
        return Err(Errno::ENOMEM);
    }
    let to = vm.find_free(new_len).ok_or(Errno::ENOMEM)?;
    vm.relocate(old, to, old_len).map_err(|_| Errno::EFAULT)?;
    let prot = vm.prot_at(to).ok_or(Errno::EFAULT)?;
    vm.map(to + old_len, new_len - old_len, prot);
    Ok(to)
}

pub fn madvise(addr: u64, len: u64, advice: u64) -> SysResult {
    const MADV_DONTNEED: u64 = 4;
    const MADV_FREE: u64 = 8;
    if addr & 0xfff != 0 {
        return Err(Errno::EINVAL);
    }
    if advice == MADV_DONTNEED || advice == MADV_FREE {
        current_process().ok_or(Errno::ESRCH)?.vm.lock().discard(addr, len);
    }
    // everything else is a hint we're free to ignore
    Ok(0)
}

pub fn brk(want: u64) -> SysResult {
    let p = current_process().ok_or(Errno::ESRCH)?;
    let mut vm = p.vm.lock();
    let cur = vm.brk;
    if want < vm.brk_start {
        return Ok(cur);
    }
    let (old_end, new_end) = (page_up(cur), page_up(want));
    if new_end > old_end {
        if !vm.is_free(old_end, new_end - old_end) {
            return Ok(cur);
        }
        vm.map(old_end, new_end - old_end, PROT_READ | PROT_WRITE);
    } else if new_end < old_end {
        vm.unmap(new_end, old_end - new_end);
    }
    vm.brk = want;
    Ok(want)
}

fn prot_bits(prot: u64) -> u32 {
    let mut p = 0;
    if prot & 1 != 0 {
        p |= PROT_READ;
    }
    if prot & 2 != 0 {
        p |= PROT_WRITE;
    }
    if prot & 4 != 0 {
        p |= PROT_EXEC;
    }
    p
}
