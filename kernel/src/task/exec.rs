//! Building a fresh process from an ELF image: segments, stack, auxv.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use spin::Mutex;

use super::elf::{Elf, PF_R, PF_W, PF_X};
use super::{Process, make_ready, new_user_thread};
use crate::arch::trap::TrapFrame;
use crate::fs::{Inode, OpenFile};
use crate::fs::file::{FdTable, O_RDWR};
use crate::mm::vm::{AddressSpace, Fault, PROT_EXEC, PROT_READ, PROT_WRITE, STACK_SIZE, STACK_TOP, page_up};

/// Where static-pie binaries get loaded. Same neighbourhood Linux uses.
const PIE_BASE: u64 = 0x0000_5555_5555_0000;

const AT_NULL: u64 = 0;
const AT_PHDR: u64 = 3;
const AT_PHENT: u64 = 4;
const AT_PHNUM: u64 = 5;
const AT_PAGESZ: u64 = 6;
const AT_BASE: u64 = 7;
const AT_FLAGS: u64 = 8;
const AT_ENTRY: u64 = 9;
const AT_UID: u64 = 11;
const AT_EUID: u64 = 12;
const AT_GID: u64 = 13;
const AT_EGID: u64 = 14;
const AT_HWCAP: u64 = 16;
const AT_CLKTCK: u64 = 17;
const AT_SECURE: u64 = 23;
const AT_RANDOM: u64 = 25;
const AT_EXECFN: u64 = 31;

/// Starts the executable at `path` as a new process with the console on fds 0-2.
/// Returns the pid.
pub fn spawn_path(path: &str, cwd: &str, argv: &[&str], envp: &[&str]) -> Result<u32, &'static str> {
    let inode = crate::fs::lookup(path).map_err(|_| "no such file")?;
    let mut files = FdTable::default();
    for _ in 0..3 {
        files.insert(OpenFile::new(crate::fs::console(), O_RDWR), false).map_err(|_| "fd table")?;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    let (vm, frame) = load(&*inode, argv, envp)?;
    let process = Process::new(
        String::from(name),
        String::from(path),
        Arc::new(Mutex::new(vm)),
        files,
        String::from(cwd),
        None,
        None,
    );
    let pid = process.pid;
    make_ready(new_user_thread(process, &frame, 0));
    Ok(pid)
}

/// Reads exactly `buf.len()` bytes at `off`.
fn read_exact(inode: &dyn Inode, mut off: u64, mut buf: &mut [u8]) -> Result<(), &'static str> {
    while !buf.is_empty() {
        let n = inode.read_at(off, buf).map_err(|_| "read failed")?;
        if n == 0 {
            return Err("file is truncated");
        }
        off += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

/// Builds an address space holding the executable in `image`, plus the register state its
/// main thread starts with. Segments are streamed from the file, the kernel heap is far too
/// small to hold a whole Pumpkin binary.
pub fn load(image: &dyn Inode, argv: &[&str], envp: &[&str]) -> Result<(AddressSpace, TrapFrame), &'static str> {
    let mut head = alloc::vec![0u8; 64];
    read_exact(image, 0, &mut head).map_err(|_| "not an ELF file")?;
    let need = Elf::header_len(&head).filter(|&n| n <= 64 * 1024).ok_or("program headers out of bounds")?;
    if need > head.len() {
        head.resize(need, 0);
        read_exact(image, 0, &mut head)?;
    }
    let elf = Elf::parse(&head)?;
    let base = if elf.is_pie { PIE_BASE } else { 0 };
    let mut vm = AddressSpace::new();

    let mut image_end = 0;
    for seg in elf.segments() {
        let start = (base + seg.vaddr) & !0xfff;
        let end = page_up(base + seg.vaddr + seg.memsz);
        let mut prot = 0;
        if seg.flags & PF_R != 0 {
            prot |= PROT_READ;
        }
        if seg.flags & PF_W != 0 {
            prot |= PROT_WRITE;
        }
        if seg.flags & PF_X != 0 {
            prot |= PROT_EXEC;
        }
        // hmm, segments can share a boundary page in theory; rust/musl output keeps them page
        // aligned, so a plain map (which replaces) is fine here
        vm.map(start, end - start, prot);
        let mut chunk = alloc::vec![0u8; 64 * 1024];
        let mut done = 0;
        while done < seg.filesz {
            let n = (seg.filesz - done).min(chunk.len() as u64) as usize;
            read_exact(image, seg.offset + done, &mut chunk[..n])?;
            vm.write_bytes(base + seg.vaddr + done, &chunk[..n]).map_err(|_| "segment write failed")?;
            done += n as u64;
        }
        image_end = image_end.max(end);
    }
    vm.brk_start = image_end;
    vm.brk = image_end;

    vm.map(STACK_TOP - STACK_SIZE, STACK_SIZE, PROT_READ | PROT_WRITE);
    let auxv = [
        (AT_PHDR, base + elf.phoff),
        (AT_PHENT, 56),
        (AT_PHNUM, elf.phnum as u64),
        (AT_PAGESZ, 4096),
        (AT_BASE, 0),
        (AT_FLAGS, 0),
        (AT_ENTRY, base + elf.entry),
        (AT_UID, 0),
        (AT_EUID, 0),
        (AT_GID, 0),
        (AT_EGID, 0),
        (AT_HWCAP, 0),
        (AT_CLKTCK, 100),
        (AT_SECURE, 0),
    ];
    let rsp = build_stack(&mut vm, argv, envp, &auxv).map_err(|_| "stack setup failed")?;

    let frame = TrapFrame {
        r15: 0,
        r14: 0,
        r13: 0,
        r12: 0,
        r11: 0,
        r10: 0,
        r9: 0,
        r8: 0,
        rbp: 0,
        rdi: 0,
        rsi: 0,
        rdx: 0,
        rcx: 0,
        rbx: 0,
        rax: 0,
        vector: 0,
        error: 0,
        rip: base + elf.entry,
        cs: 0x23,
        rflags: 0x202,
        rsp,
        ss: 0x1b,
    };
    Ok((vm, frame))
}

/// Lays out the initial stack the way the SysV ABI wants it:
/// argc, argv[], 0, envp[], 0, auxv pairs, AT_NULL, then the strings and random bytes above.
fn build_stack(vm: &mut AddressSpace, argv: &[&str], envp: &[&str], auxv: &[(u64, u64)]) -> Result<u64, Fault> {
    let mut w = StackWriter { vm, sp: STACK_TOP };

    let mut random = [0u8; 16];
    crate::arch::random_bytes(&mut random);
    let random_at = w.push(&random)?;

    let argv_at: Vec<u64> = argv.iter().map(|s| w.push_str(s)).collect::<Result<_, _>>()?;
    let envp_at: Vec<u64> = envp.iter().map(|s| w.push_str(s)).collect::<Result<_, _>>()?;
    let execfn = argv_at.first().copied().unwrap_or(0);

    let mut words: Vec<u64> = Vec::new();
    words.push(argv.len() as u64);
    words.extend(&argv_at);
    words.push(0);
    words.extend(&envp_at);
    words.push(0);
    for &(k, v) in auxv {
        words.extend([k, v]);
    }
    words.extend([AT_RANDOM, random_at, AT_EXECFN, execfn, AT_NULL, 0]);

    // rsp must be 16 aligned at the entry point, with argc at [rsp]
    let top = ((w.sp & !0xf) - (words.len() as u64) * 8) & !0xf;
    let bytes: Vec<u8> = words.iter().flat_map(|x| x.to_le_bytes()).collect();
    w.vm.write_bytes(top, &bytes)?;
    Ok(top)
}

struct StackWriter<'a> {
    vm: &'a mut AddressSpace,
    sp: u64,
}

impl StackWriter<'_> {
    fn push(&mut self, bytes: &[u8]) -> Result<u64, Fault> {
        self.sp -= bytes.len() as u64;
        self.vm.write_bytes(self.sp, bytes)?;
        Ok(self.sp)
    }

    fn push_str(&mut self, s: &str) -> Result<u64, Fault> {
        let mut b = Vec::with_capacity(s.len() + 1);
        b.extend_from_slice(s.as_bytes());
        b.push(0);
        self.push(&b)
    }
}
