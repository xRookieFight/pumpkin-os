//! The persistent data disk: the first virtio-blk device, FAT32, mounted at /data. A blank disk
//! gets formatted on first boot, so a fresh sparse image is all the host has to provide, and the
//! image can be loop mounted on any OS to get at the world and configs.
//!
//! fatfs hands out files and directories that borrow the filesystem, which doesn't fit inodes
//! that live on their own. So inodes here are just paths, and every operation reopens its target
//! from the root while holding the filesystem lock. A registry keeps one inode per live path so
//! renames can follow open files around.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;

use fatfs::{Read as _, Seek as _, SeekFrom, Write as _};
use spin::Mutex;
use virtio_drivers::device::blk::{SECTOR_SIZE, VirtIOBlk};
use virtio_drivers::transport::DeviceType;
use virtio_drivers::transport::pci::PciTransport;

use super::{DirEntry, FsResult, Inode, Kind, Metadata};
use crate::drivers::virtio::{self, KernelHal};
use crate::linux::errno::Errno;
use crate::mm::{frame, phys_to_virt};

type Fs = fatfs::FileSystem<Disk, Clock, fatfs::LossyOemCpConverter>;
type FatDir<'a> = fatfs::Dir<'a, Disk, Clock, fatfs::LossyOemCpConverter>;
type FatError = fatfs::Error<DiskError>;

static FS: Mutex<Option<Fs>> = Mutex::new(None);
static NODES: Mutex<BTreeMap<String, Weak<Node>>> = Mutex::new(BTreeMap::new());

/// Finds the data disk, formats it if it's blank and returns the root directory to mount.
/// None if there's no disk or it holds something that isn't FAT (never formatted over).
pub fn mount() -> Option<Arc<dyn Inode>> {
    let transport = virtio::find(DeviceType::Block)?;
    let blk = VirtIOBlk::<KernelHal, PciTransport>::new(transport)
        .inspect_err(|e| kprintln!("fat: virtio-blk init failed: {e:?}"))
        .ok()?;
    let mut disk = Disk::new(blk);
    kprintln!("fat: data disk, {} MiB", disk.len >> 20);
    if disk.len < 1 << 20 {
        kprintln!("fat: too small to bother");
        return None;
    }
    if disk.is_blank() {
        kprintln!("fat: blank disk, formatting");
        let label = *b"PUMPKINDATA";
        if let Err(e) = fatfs::format_volume(&mut disk, fatfs::FormatVolumeOptions::new().volume_label(label)) {
            kprintln!("fat: format failed: {e:?}");
            return None;
        }
        let _ = disk.seek(SeekFrom::Start(0));
    }
    let options = fatfs::FsOptions::new().time_provider(Clock).update_accessed_date(false);
    let fs = match Fs::new(disk, options) {
        Ok(fs) => fs,
        Err(e) => {
            kprintln!("fat: not a FAT filesystem, leaving it alone ({e:?})");
            return None;
        }
    };
    if let Ok(stats) = fs.stats() {
        let mib = |c: u32| u64::from(c) * u64::from(stats.cluster_size()) >> 20;
        kprintln!("fat: {:?}, {} MiB free of {} MiB", fs.fat_type(), mib(stats.free_clusters()), mib(stats.total_clusters()));
    }
    *FS.lock() = Some(fs);
    Some(node(String::new(), true))
}

pub fn unmount() {
    let Some(fs) = FS.lock().take() else { return };
    match fs.unmount() {
        Ok(()) => kprintln!("fat: data disk unmounted cleanly"),
        Err(e) => kprintln!("fat: unmount failed: {e:?}"),
    }
}

/// Free and total bytes, for statfs.
pub fn space() -> Option<(u64, u64)> {
    let guard = FS.lock();
    let stats = guard.as_ref()?.stats().ok()?;
    let c = u64::from(stats.cluster_size());
    Some((u64::from(stats.free_clusters()) * c, u64::from(stats.total_clusters()) * c))
}

fn with_fs<R>(f: impl FnOnce(&Fs) -> Result<R, FatError>) -> FsResult<R> {
    let guard = FS.lock();
    let fs = guard.as_ref().ok_or(Errno::EIO)?;
    f(fs).map_err(errno)
}

fn errno(e: FatError) -> Errno {
    match e {
        fatfs::Error::NotFound => Errno::ENOENT,
        fatfs::Error::AlreadyExists => Errno::EEXIST,
        fatfs::Error::DirectoryIsNotEmpty => Errno::ENOTEMPTY,
        fatfs::Error::NotEnoughSpace => Errno::ENOSPC,
        fatfs::Error::InvalidFileNameLength => Errno::ENAMETOOLONG,
        fatfs::Error::UnsupportedFileNameCharacter | fatfs::Error::InvalidInput => Errno::EINVAL,
        _ => Errno::EIO,
    }
}

fn dir_at<'a>(fs: &'a Fs, path: &str) -> Result<FatDir<'a>, FatError> {
    if path.is_empty() { Ok(fs.root_dir()) } else { fs.root_dir().open_dir(path) }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { String::from(name) } else { alloc::format!("{dir}/{name}") }
}

/// The one live inode for `path`, made if needed. Paths are relative to the FAT root.
fn node(path: String, dir: bool) -> Arc<dyn Inode> {
    let mut nodes = NODES.lock();
    if let Some(n) = nodes.get(&path).and_then(Weak::upgrade) {
        return n;
    }
    nodes.retain(|_, w| w.strong_count() > 0);
    let ino = ino_of(&path);
    let n = Arc::new(Node { path: Mutex::new(path.clone()), dir, ino });
    nodes.insert(path, Arc::downgrade(&n));
    n
}

/// FNV-1a over the path, stable across lookups and reboots. Mixed into the high half so it
/// can't collide with the small counter tmpfs and devfs use.
fn ino_of(path: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in path.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    h | 1 << 63
}

struct Node {
    path: Mutex<String>,
    dir: bool,
    ino: u64,
}

impl Node {
    fn path(&self) -> String {
        self.path.lock().clone()
    }

    /// Size and mtime from the directory entry in the parent.
    fn entry_info(&self) -> FsResult<(u64, u64)> {
        let path = self.path();
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", &path));
        with_fs(|fs| {
            for e in dir_at(fs, parent)?.iter() {
                let e = e?;
                if e.file_name().eq_ignore_ascii_case(name) {
                    return Ok((e.len(), unix_ns(e.modified())));
                }
            }
            Err(fatfs::Error::NotFound)
        })
    }

    fn child_exists(&self, name: &str) -> FsResult<Option<bool>> {
        let path = self.path();
        with_fs(|fs| {
            for e in dir_at(fs, &path)?.iter() {
                let e = e?;
                if e.file_name().eq_ignore_ascii_case(name) {
                    return Ok(Some(e.is_dir()));
                }
            }
            Ok(None)
        })
    }
}

/// Zeros written in chunks, for growing a file past its end.
fn write_zeros(f: &mut impl fatfs::Write<Error = FatError>, mut n: u64) -> Result<(), FatError> {
    let zeros = [0u8; 512];
    while n > 0 {
        let take = n.min(zeros.len() as u64) as usize;
        f.write_all(&zeros[..take])?;
        n -= take as u64;
    }
    Ok(())
}

impl Inode for Node {
    fn kind(&self) -> Kind {
        if self.dir { Kind::Dir } else { Kind::File }
    }

    fn metadata(&self) -> Metadata {
        let (size, mtime) = if self.dir || self.path.lock().is_empty() {
            (4096, self.entry_info().map_or(0, |(_, t)| t))
        } else {
            self.entry_info().unwrap_or((0, 0))
        };
        // FAT has no permissions; everything belongs to root and is writable
        let perm = if self.dir { 0o755 } else { 0o644 };
        Metadata { ino: self.ino, size, perm, nlink: if self.dir { 2 } else { 1 }, rdev: 0, mtime }
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> FsResult<usize> {
        if self.dir {
            return Err(Errno::EISDIR);
        }
        let path = self.path();
        with_fs(|fs| {
            let mut f = fs.root_dir().open_file(&path)?;
            // fatfs clamps seeks to the end of the file, which is exactly EOF
            if f.seek(SeekFrom::Start(off))? != off {
                return Ok(0);
            }
            let mut done = 0;
            while done < buf.len() {
                let n = f.read(&mut buf[done..])?;
                if n == 0 {
                    break;
                }
                done += n;
            }
            Ok(done)
        })
    }

    fn write_at(&self, off: u64, data: &[u8]) -> FsResult<usize> {
        if self.dir {
            return Err(Errno::EISDIR);
        }
        // FAT stores sizes in 32 bits
        if off.saturating_add(data.len() as u64) > u64::from(u32::MAX) {
            return Err(Errno::EFBIG);
        }
        let path = self.path();
        with_fs(|fs| {
            let mut f = fs.root_dir().open_file(&path)?;
            let size = f.seek(SeekFrom::End(0))?;
            if off > size {
                write_zeros(&mut f, off - size)?;
            } else {
                f.seek(SeekFrom::Start(off))?;
            }
            f.write_all(data)?;
            Ok(data.len())
        })
    }

    fn truncate(&self, len: u64) -> FsResult<()> {
        if self.dir {
            return Err(Errno::EISDIR);
        }
        if len > u64::from(u32::MAX) {
            return Err(Errno::EFBIG);
        }
        let path = self.path();
        with_fs(|fs| {
            let mut f = fs.root_dir().open_file(&path)?;
            let size = f.seek(SeekFrom::End(0))?;
            if len > size {
                write_zeros(&mut f, len - size)
            } else {
                f.seek(SeekFrom::Start(len))?;
                f.truncate()
            }
        })
    }

    fn lookup(&self, name: &str) -> FsResult<Arc<dyn Inode>> {
        if !self.dir {
            return Err(Errno::ENOTDIR);
        }
        let is_dir = self.child_exists(name)?.ok_or(Errno::ENOENT)?;
        Ok(node(join(&self.path(), name), is_dir))
    }

    fn create(&self, name: &str, kind: Kind, _perm: u32) -> FsResult<Arc<dyn Inode>> {
        if !self.dir {
            return Err(Errno::ENOTDIR);
        }
        if self.child_exists(name)?.is_some() {
            return Err(Errno::EEXIST);
        }
        let path = join(&self.path(), name);
        match kind {
            Kind::Dir => with_fs(|fs| fs.root_dir().create_dir(&path).map(|_| ()))?,
            Kind::File => with_fs(|fs| fs.root_dir().create_file(&path).map(|_| ()))?,
            // no symlinks, fifos or device nodes on FAT
            _ => return Err(Errno::EPERM),
        }
        Ok(node(path, kind == Kind::Dir))
    }

    fn link(&self, _name: &str, _inode: Arc<dyn Inode>) -> FsResult<()> {
        // hard links don't exist on FAT; for renames from another filesystem EXDEV makes the
        // caller fall back to copying
        Err(Errno::EXDEV)
    }

    fn rename(&self, name: &str, dst: &Arc<dyn Inode>, dst_name: &str) -> FsResult<()> {
        let any: &dyn Any = &**dst;
        let dst = any.downcast_ref::<Node>().ok_or(Errno::EXDEV)?;
        let (src_dir, dst_dir) = (self.path(), dst.path());
        let from = join(&src_dir, name);
        let to = join(&dst_dir, dst_name);
        with_fs(|fs| {
            let root = fs.root_dir();
            // fatfs refuses to rename over an existing entry, POSIX replaces it
            match root.remove(&to) {
                Ok(()) | Err(fatfs::Error::NotFound) => {}
                Err(e) => return Err(e),
            }
            dir_at(fs, &src_dir)?.rename(name, &dir_at(fs, &dst_dir)?, dst_name)
        })?;
        // move the registry entries (the node itself and anything under it) to the new path
        let mut nodes = NODES.lock();
        let prefix = alloc::format!("{from}/");
        let moved: Vec<String> = nodes.keys().filter(|k| **k == from || k.starts_with(&prefix)).cloned().collect();
        nodes.remove(&to);
        for old in moved {
            let w = nodes.remove(&old).unwrap();
            let new = alloc::format!("{to}{}", &old[from.len()..]);
            if let Some(n) = w.upgrade() {
                *n.path.lock() = new.clone();
                nodes.insert(new, w);
            }
        }
        Ok(())
    }

    fn unlink(&self, name: &str) -> FsResult<()> {
        let path = join(&self.path(), name);
        with_fs(|fs| fs.root_dir().remove(&path))?;
        NODES.lock().remove(&path);
        Ok(())
    }

    fn readdir(&self) -> FsResult<Vec<DirEntry>> {
        let path = self.path();
        with_fs(|fs| {
            let mut out = Vec::new();
            for e in dir_at(fs, &path)?.iter() {
                let e = e?;
                let name = e.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                let kind = if e.is_dir() { Kind::Dir } else { Kind::File };
                out.push(DirEntry { ino: ino_of(&join(&path, &name)), name, kind });
            }
            Ok(out)
        })
    }
}

const BLOCK: u64 = 4096;
const SECTORS_PER_BLOCK: usize = (BLOCK as usize) / SECTOR_SIZE;
/// 16 MiB of cached disk blocks, kept in page frames rather than the kernel heap.
const CACHE_BLOCKS: usize = 4096;

#[derive(Debug)]
pub struct DiskError;

impl fatfs::IoError for DiskError {
    fn is_interrupted(&self) -> bool {
        false
    }
    fn new_unexpected_eof_error() -> Self {
        DiskError
    }
    fn new_write_zero_error() -> Self {
        DiskError
    }
}

/// The block device as one seekable byte stream, which is what fatfs wants. 4 KiB blocks are
/// cached, writes go straight through so a power cut loses nothing that was acknowledged.
struct Disk {
    blk: VirtIOBlk<KernelHal, PciTransport>,
    pos: u64,
    /// Rounded down to whole blocks, the odd tail sectors are never used.
    len: u64,
    cache: BTreeMap<u64, u64>,
    order: VecDeque<u64>,
}

// hmm, VirtIOBlk holds raw pointers into its queues; it only ever lives behind the FS lock
unsafe impl Send for Disk {}

impl Disk {
    fn new(blk: VirtIOBlk<KernelHal, PciTransport>) -> Self {
        let len = blk.capacity() * SECTOR_SIZE as u64 / BLOCK * BLOCK;
        Self { blk, pos: 0, len, cache: BTreeMap::new(), order: VecDeque::new() }
    }

    fn is_blank(&mut self) -> bool {
        // boot sector and the rest of the first block: a formatted disk always has something there
        self.block(0).is_ok_and(|b| b.iter().all(|&x| x == 0))
    }

    /// The cached copy of block `n`, read from disk first if needed.
    fn block(&mut self, n: u64) -> Result<&mut [u8], DiskError> {
        let phys = match self.cache.get(&n) {
            Some(&p) => p,
            None => {
                let phys = if self.cache.len() >= CACHE_BLOCKS {
                    let old = self.order.pop_front().unwrap();
                    self.cache.remove(&old).unwrap()
                } else {
                    frame::alloc(1).ok_or(DiskError)?
                };
                let buf = unsafe { core::slice::from_raw_parts_mut(phys_to_virt(phys), BLOCK as usize) };
                if let Err(e) = self.blk.read_blocks(n as usize * SECTORS_PER_BLOCK, buf) {
                    kprintln!("fat: read of block {n} failed: {e:?}");
                    frame::free(phys, 1);
                    return Err(DiskError);
                }
                self.cache.insert(n, phys);
                self.order.push_back(n);
                phys
            }
        };
        Ok(unsafe { core::slice::from_raw_parts_mut(phys_to_virt(phys), BLOCK as usize) })
    }
}

impl fatfs::IoBase for Disk {
    type Error = DiskError;
}

impl fatfs::Read for Disk {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, DiskError> {
        if self.pos >= self.len {
            return Ok(0);
        }
        let (n, inner) = (self.pos / BLOCK, (self.pos % BLOCK) as usize);
        let take = buf.len().min(BLOCK as usize - inner).min((self.len - self.pos) as usize);
        buf[..take].copy_from_slice(&self.block(n)?[inner..inner + take]);
        self.pos += take as u64;
        Ok(take)
    }
}

impl fatfs::Write for Disk {
    fn write(&mut self, data: &[u8]) -> Result<usize, DiskError> {
        if self.pos >= self.len {
            return Ok(0);
        }
        let (n, inner) = (self.pos / BLOCK, (self.pos % BLOCK) as usize);
        let take = data.len().min(BLOCK as usize - inner).min((self.len - self.pos) as usize);
        let block = self.block(n)?;
        block[inner..inner + take].copy_from_slice(&data[..take]);
        let block = unsafe { core::slice::from_raw_parts(block.as_ptr(), BLOCK as usize) };
        if let Err(e) = self.blk.write_blocks(n as usize * SECTORS_PER_BLOCK, block) {
            kprintln!("fat: write of block {n} failed: {e:?}");
            // the cached copy no longer matches the disk, drop it
            if let Some(phys) = self.cache.remove(&n) {
                self.order.retain(|&b| b != n);
                frame::free(phys, 1);
            }
            return Err(DiskError);
        }
        self.pos += take as u64;
        Ok(take)
    }

    fn flush(&mut self) -> Result<(), DiskError> {
        self.blk.flush().map_err(|_| DiskError)
    }
}

impl fatfs::Seek for Disk {
    fn seek(&mut self, pos: SeekFrom) -> Result<u64, DiskError> {
        let new = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = new.filter(|&p| p <= self.len).ok_or(DiskError)?;
        Ok(self.pos)
    }
}

/// Timestamps for new and modified entries. FAT has no time zone, UTC it is.
#[derive(Debug, Clone, Copy)]
struct Clock;

impl fatfs::TimeProvider for Clock {
    fn get_current_date(&self) -> fatfs::Date {
        self.get_current_date_time().date
    }

    fn get_current_date_time(&self) -> fatfs::DateTime {
        let secs = crate::linux::time::now_ns(0) / 1_000_000_000;
        let (y, m, d) = civil_from_days((secs / 86400) as i64);
        let t = secs % 86400;
        // FAT dates start at 1980; a clock before that is wrong anyway
        let y = y.clamp(1980, 2107) as u16;
        fatfs::DateTime::new(
            fatfs::Date::new(y, m as u16, d as u16),
            fatfs::Time::new((t / 3600) as u16, (t / 60 % 60) as u16, (t % 60) as u16, 0),
        )
    }
}

fn unix_ns(dt: fatfs::DateTime) -> u64 {
    let days = days_from_civil(i64::from(dt.date.year), i64::from(dt.date.month), i64::from(dt.date.day));
    let secs = days * 86400 + i64::from(dt.time.hour) * 3600 + i64::from(dt.time.min) * 60 + i64::from(dt.time.sec);
    secs.max(0) as u64 * 1_000_000_000 + u64::from(dt.time.millis) * 1_000_000
}

// Howard Hinnant's days <-> civil date algorithms, proleptic Gregorian, day 0 = 1970-01-01.

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}
