//! /dev: a fixed set of character devices.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::file::{File, Ready};
use super::{DirEntry, FsResult, Inode, Kind, Metadata, next_ino};
use crate::linux::errno::Errno;

pub fn new() -> Arc<dyn Inode> {
    let mut devices: BTreeMap<String, Arc<dyn Inode>> = BTreeMap::new();
    for (name, dev, rdev) in [
        ("null", Device::Null, (1, 3)),
        ("zero", Device::Zero, (1, 5)),
        ("random", Device::Random, (1, 8)),
        ("urandom", Device::Random, (1, 9)),
        ("console", Device::Console, (5, 1)),
        ("tty", Device::Console, (5, 0)),
    ] {
        let node = Arc::new(DevNode { dev, ino: next_ino(), rdev: makedev(rdev.0, rdev.1) });
        devices.insert(String::from(name), node);
    }
    Arc::new(DevDir { ino: next_ino(), devices })
}

fn makedev(major: u64, minor: u64) -> u64 {
    (major << 8) | minor
}

struct DevDir {
    ino: u64,
    devices: BTreeMap<String, Arc<dyn Inode>>,
}

impl Inode for DevDir {
    fn kind(&self) -> Kind {
        Kind::Dir
    }

    fn metadata(&self) -> Metadata {
        Metadata { ino: self.ino, size: 0, perm: 0o755, nlink: 2, ..Metadata::default() }
    }

    fn lookup(&self, name: &str) -> FsResult<Arc<dyn Inode>> {
        self.devices.get(name).cloned().ok_or(Errno::ENOENT)
    }

    fn create(&self, _name: &str, _kind: Kind, _perm: u32) -> FsResult<Arc<dyn Inode>> {
        Err(Errno::EPERM)
    }

    fn readdir(&self) -> FsResult<Vec<DirEntry>> {
        Ok(self
            .devices
            .iter()
            .map(|(n, d)| DirEntry { name: n.clone(), ino: d.metadata().ino, kind: Kind::CharDev })
            .collect())
    }

}

#[derive(Clone, Copy)]
enum Device {
    Null,
    Zero,
    Random,
    Console,
}

struct DevNode {
    dev: Device,
    ino: u64,
    rdev: u64,
}

impl Inode for DevNode {
    fn kind(&self) -> Kind {
        Kind::CharDev
    }

    fn metadata(&self) -> Metadata {
        Metadata { ino: self.ino, size: 0, perm: 0o666, nlink: 1, rdev: self.rdev, mtime: 0 }
    }

    fn open_device(&self) -> Option<Arc<dyn File>> {
        Some(Arc::new(DevFile { dev: self.dev, meta: self.metadata() }))
    }

}

/// The open side of a device. Also what init's stdin/stdout/stderr point at.
pub struct DevFile {
    dev: Device,
    meta: Metadata,
}

pub fn console() -> Arc<dyn File> {
    Arc::new(DevFile { dev: Device::Console, meta: Metadata { perm: 0o620, rdev: makedev(5, 1), ..Metadata::default() } })
}

impl File for DevFile {
    fn read(&self, buf: &mut [u8], nonblock: bool) -> FsResult<usize> {
        match self.dev {
            Device::Null => Ok(0),
            Device::Console => crate::drivers::tty::read(buf, nonblock),
            Device::Zero => {
                buf.fill(0);
                Ok(buf.len())
            }
            Device::Random => {
                crate::arch::random_bytes(buf);
                Ok(buf.len())
            }
        }
    }

    fn write(&self, data: &[u8], _nonblock: bool) -> FsResult<usize> {
        if let Device::Console = self.dev {
            kprint!("{}", String::from_utf8_lossy(data));
        }
        Ok(data.len())
    }

    fn pread(&self, buf: &mut [u8], _off: u64) -> FsResult<usize> {
        self.read(buf, false)
    }

    fn seek(&self, _off: i64, _whence: u32) -> FsResult<u64> {
        // lseek on /dev/null and friends "works" on linux and always lands on 0
        match self.dev {
            Device::Console => Err(Errno::ESPIPE),
            _ => Ok(0),
        }
    }

    fn kind(&self) -> Kind {
        Kind::CharDev
    }

    fn metadata(&self) -> Metadata {
        self.meta
    }

    fn ready(&self) -> Ready {
        match self.dev {
            Device::Console => Ready { read: crate::drivers::tty::readable(), write: true, ..Ready::default() },
            _ => Ready { read: true, write: true, ..Ready::default() },
        }
    }

}
