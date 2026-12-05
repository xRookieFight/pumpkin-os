//! A small /proc: the system wide files sysinfo and friends read, generated on every read.
//! /proc/self/exe is answered by readlink directly.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::{DirEntry, FsResult, Inode, Kind, Metadata, next_ino};
use crate::linux::errno::Errno;

type Generator = fn() -> String;

pub fn new() -> Arc<dyn Inode> {
    let files: [(&str, Generator); 8] = [
        ("meminfo", meminfo),
        ("cpuinfo", cpuinfo),
        ("stat", stat),
        ("uptime", uptime),
        ("loadavg", || String::from("0.00 0.00 0.00 1/1 1\n")),
        ("version", || String::from("Linux version 6.1.0-pumpkin (pumpkin-os)\n")),
        ("filesystems", || String::from("nodev\ttmpfs\nnodev\tproc\n")),
        // not a linux file: there's no netlink for getifaddrs, and the shell wants our address
        ("ipaddr", || crate::net::address().map(|a| a + "\n").unwrap_or_default()),
    ];
    let mut entries: BTreeMap<String, Arc<dyn Inode>> = BTreeMap::new();
    for (name, generate) in files {
        entries.insert(String::from(name), Arc::new(GenFile { ino: next_ino(), generate }));
    }
    Arc::new(ProcDir { ino: next_ino(), entries })
}

struct ProcDir {
    ino: u64,
    entries: BTreeMap<String, Arc<dyn Inode>>,
}

impl Inode for ProcDir {
    fn kind(&self) -> Kind {
        Kind::Dir
    }

    fn metadata(&self) -> Metadata {
        Metadata { ino: self.ino, perm: 0o555, nlink: 2, ..Metadata::default() }
    }

    fn lookup(&self, name: &str) -> FsResult<Arc<dyn Inode>> {
        self.entries.get(name).cloned().ok_or(Errno::ENOENT)
    }

    fn create(&self, _name: &str, _kind: Kind, _perm: u32) -> FsResult<Arc<dyn Inode>> {
        Err(Errno::EACCES)
    }

    fn readdir(&self) -> FsResult<Vec<DirEntry>> {
        Ok(self.entries.iter().map(|(n, i)| DirEntry { name: n.clone(), ino: i.metadata().ino, kind: Kind::File }).collect())
    }
}

struct GenFile {
    ino: u64,
    generate: Generator,
}

impl Inode for GenFile {
    fn kind(&self) -> Kind {
        Kind::File
    }

    fn metadata(&self) -> Metadata {
        // like linux: proc files report size 0, readers just read until EOF
        Metadata { ino: self.ino, perm: 0o444, nlink: 1, ..Metadata::default() }
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> FsResult<usize> {
        let text = (self.generate)();
        let bytes = text.as_bytes();
        let off = off as usize;
        if off >= bytes.len() {
            return Ok(0);
        }
        let n = buf.len().min(bytes.len() - off);
        buf[..n].copy_from_slice(&bytes[off..off + n]);
        Ok(n)
    }

    fn write_at(&self, _off: u64, _data: &[u8]) -> FsResult<usize> {
        Err(Errno::EACCES)
    }
}

fn meminfo() -> String {
    let (free, total) = crate::mm::frame::stats();
    let (free_kb, total_kb) = (free * 4, total * 4);
    format!(
        "MemTotal:       {total_kb} kB\nMemFree:        {free_kb} kB\nMemAvailable:   {free_kb} kB\n\
         Buffers:               0 kB\nCached:                0 kB\nSwapTotal:             0 kB\nSwapFree:              0 kB\n"
    )
}

fn cpuinfo() -> String {
    let brand = cpu_brand();
    let mhz = crate::arch::apic::tsc_mhz();
    let vendor = cpu_vendor();
    let n = crate::arch::smp::cpu_count();
    (0..n)
        .map(|i| {
            format!(
                "processor\t: {i}\nvendor_id\t: {vendor}\nmodel name\t: {brand}\ncpu MHz\t\t: {mhz}.000\ncpu cores\t: {n}\n\n"
            )
        })
        .collect()
}

fn stat() -> String {
    // jiffies at USER_HZ = 100, the timer runs at 1000
    let scale = crate::arch::apic::HZ / 100;
    let n = crate::arch::smp::cpu_count();
    let per_cpu: Vec<(u64, u64, u64)> = (0..n).map(crate::task::cpu_ticks).collect();
    let (u, s, i) = per_cpu.iter().fold((0, 0, 0), |a, c| (a.0 + c.0, a.1 + c.1, a.2 + c.2));
    let mut out = format!("cpu  {} 0 {} {} 0 0 0 0 0 0\n", u / scale, s / scale, i / scale);
    for (cpu, (u, s, i)) in per_cpu.iter().enumerate() {
        out += &format!("cpu{cpu} {} 0 {} {} 0 0 0 0 0 0\n", u / scale, s / scale, i / scale);
    }
    out + &format!("btime {}\n", boot_unix())
}

fn uptime() -> String {
    let ns = crate::arch::apic::monotonic_ns();
    let secs = ns / 1_000_000_000;
    let cs = (ns / 10_000_000) % 100;
    format!("{secs}.{cs:02} {secs}.{cs:02}\n")
}

fn boot_unix() -> u64 {
    (crate::linux::time::now_ns(0) - crate::arch::apic::monotonic_ns()) / 1_000_000_000
}

fn cpu_vendor() -> String {
    let r = core::arch::x86_64::__cpuid(0);
    let mut v = Vec::with_capacity(12);
    for reg in [r.ebx, r.edx, r.ecx] {
        v.extend_from_slice(&reg.to_le_bytes());
    }
    String::from_utf8_lossy(&v).into_owned()
}

fn cpu_brand() -> String {
    let max = core::arch::x86_64::__cpuid(0x8000_0000).eax;
    if max < 0x8000_0004 {
        return String::from("unknown");
    }
    let mut v = Vec::with_capacity(48);
    for leaf in 0x8000_0002..=0x8000_0004u32 {
        let r = core::arch::x86_64::__cpuid(leaf);
        for reg in [r.eax, r.ebx, r.ecx, r.edx] {
            v.extend_from_slice(&reg.to_le_bytes());
        }
    }
    String::from_utf8_lossy(&v).trim_matches(char::from(0)).trim().into()
}
