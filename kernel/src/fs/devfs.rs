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
        ("fb0", Device::Fb, (29, 0)),
    ] {
        if matches!(dev, Device::Fb) && crate::drivers::fb::info().is_none() {
            continue;
        }
        let node = Arc::new(DevNode { dev, ino: next_ino(), rdev: makedev(rdev.0, rdev.1) });
        devices.insert(String::from(name), node);
    }
    let mut input: BTreeMap<String, Arc<dyn Inode>> = BTreeMap::new();
    input.insert(
        String::from("event0"),
        Arc::new(DevNode { dev: Device::Input, ino: next_ino(), rdev: makedev(13, 64) }),
    );
    devices.insert(String::from("input"), Arc::new(DevDir { ino: next_ino(), devices: input }));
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
            .map(|(n, d)| DirEntry { name: n.clone(), ino: d.metadata().ino, kind: d.kind() })
            .collect())
    }

}

#[derive(Clone, Copy)]
enum Device {
    Null,
    Zero,
    Random,
    Console,
    Fb,
    Input,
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
        if let Device::Input = self.dev {
            crate::drivers::input::open();
        }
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
            Device::Null | Device::Fb => Ok(0),
            Device::Console => crate::drivers::tty::read(buf, nonblock),
            Device::Input => crate::drivers::input::read(buf, nonblock),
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
            Device::Input => Ready { read: crate::drivers::input::readable(), ..Ready::default() },
            _ => Ready { read: true, write: true, ..Ready::default() },
        }
    }

    fn event_count(&self) -> u64 {
        match self.dev {
            Device::Input => crate::drivers::input::generation(),
            _ => 0,
        }
    }

    fn ioctl(&self, req: u64, arg: u64) -> Result<u64, Errno> {
        match self.dev {
            Device::Fb => fb_ioctl(req, arg),
            _ => Err(Errno::ENOTTY),
        }
    }

    fn mmap_phys(&self) -> Option<(u64, u64)> {
        if !matches!(self.dev, Device::Fb) {
            return None;
        }
        let fb = crate::drivers::fb::info()?;
        // whoever maps the screen owns it now, keep the kernel log off it
        crate::drivers::fb::hand_over();
        Some((fb.phys, (fb.pitch * fb.height) as u64))
    }

}

impl Drop for DevFile {
    fn drop(&mut self) {
        if let Device::Input = self.dev {
            crate::drivers::input::close();
        }
    }
}

/// FBIOGET_VSCREENINFO and FBIOGET_FSCREENINFO, laid out like linux/fb.h on x86_64.
fn fb_ioctl(req: u64, arg: u64) -> Result<u64, Errno> {
    const FBIOGET_VSCREENINFO: u64 = 0x4600;
    const FBIOPUT_VSCREENINFO: u64 = 0x4601;
    const FBIOGET_FSCREENINFO: u64 = 0x4602;
    const FBIOPAN_DISPLAY: u64 = 0x4606;
    let fb = crate::drivers::fb::info().ok_or(Errno::ENODEV)?;
    let u32s = |v: &mut [u8], at: usize, x: u32| v[at..at + 4].copy_from_slice(&x.to_le_bytes());
    match req {
        FBIOGET_VSCREENINFO => {
            let mut v = [0u8; 160];
            let (w, h) = (fb.width as u32, fb.height as u32);
            for (i, x) in [w, h, w, h, 0, 0, u32::from(fb.bpp), 0].into_iter().enumerate() {
                u32s(&mut v, i * 4, x);
            }
            // Limine framebuffers are x8r8g8b8 in practice: red 16, green 8, blue 0
            for (i, off) in [16u32, 8, 0].into_iter().enumerate() {
                u32s(&mut v, 32 + i * 12, off);
                u32s(&mut v, 36 + i * 12, 8);
            }
            u32s(&mut v, 88, u32::MAX); // height in mm: unknown
            u32s(&mut v, 92, u32::MAX);
            crate::linux::uaccess::write_bytes(arg, &v)?;
            Ok(0)
        }
        FBIOGET_FSCREENINFO => {
            let mut v = [0u8; 80];
            v[..9].copy_from_slice(b"limine-fb");
            v[16..24].copy_from_slice(&fb.phys.to_le_bytes());
            u32s(&mut v, 24, (fb.pitch * fb.height) as u32);
            u32s(&mut v, 36, 2); // FB_VISUAL_TRUECOLOR
            u32s(&mut v, 48, fb.pitch as u32);
            crate::linux::uaccess::write_bytes(arg, &v)?;
            Ok(0)
        }
        // one fixed mode, no panning; say yes so nobody gives up over it
        FBIOPUT_VSCREENINFO | FBIOPAN_DISPLAY => Ok(0),
        _ => Err(Errno::ENOTTY),
    }
}
