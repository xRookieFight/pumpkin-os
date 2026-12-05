//! Path based syscalls: open, stat, directories, rename and friends.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::errno::{Errno, SysResult};
use super::io::file;
use super::time::Timespec;
use super::uaccess;
use crate::fs::file::{InodeFile, O_ACCMODE, O_APPEND, O_NONBLOCK, O_RDONLY};
use crate::fs::{self, Inode, Kind, Metadata, OpenFile};
use crate::task::current_process;

pub(super) const AT_FDCWD: i64 = -100;
const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_REMOVEDIR: u64 = 0x200;
const AT_EMPTY_PATH: u64 = 0x1000;

const O_CREAT: u64 = 0o100;
const O_EXCL: u64 = 0o200;
const O_TRUNC: u64 = 0o1000;
const O_DIRECTORY: u64 = 0o200000;
const O_NOFOLLOW: u64 = 0o400000;
const O_CLOEXEC: u64 = 0o2000000;
const O_PATH: u64 = 0o10000000;
const O_TMPFILE: u64 = 0o20000000;

const PATH_MAX: usize = 4096;

/// Resolves `path` relative to `dirfd` into a canonical absolute path.
pub(super) fn resolve(dirfd: u64, path: &str, follow: bool) -> Result<String, Errno> {
    let base = if path.starts_with('/') {
        String::from("/")
    } else if dirfd as i64 as i32 as i64 == AT_FDCWD {
        current_process().ok_or(Errno::ESRCH)?.cwd.lock().clone()
    } else {
        let f = file(dirfd)?;
        if f.file.kind() != Kind::Dir {
            return Err(Errno::ENOTDIR);
        }
        String::from(f.file.path().ok_or(Errno::ENOTDIR)?)
    };
    fs::canonicalize(&base, path, follow)
}

fn user_path(ptr: u64) -> Result<String, Errno> {
    uaccess::read_cstr(ptr, PATH_MAX)
}

pub fn openat(dirfd: u64, path: u64, flags: u64, mode: u64) -> SysResult {
    let path = user_path(path)?;
    if flags & O_TMPFILE == O_TMPFILE {
        return Err(Errno::EINVAL);
    }
    let abs = resolve(dirfd, &path, flags & O_NOFOLLOW == 0)?;
    let umask = current_process().ok_or(Errno::ESRCH)?.umask();

    let inode = match fs::lookup(&abs) {
        Ok(_) if flags & O_CREAT != 0 && flags & O_EXCL != 0 => return Err(Errno::EEXIST),
        Ok(n) => n,
        Err(Errno::ENOENT) if flags & O_CREAT != 0 => {
            let (parent, name) = fs::parent_of(&abs)?;
            let node = parent.create(&name, Kind::File, (mode as u32 & 0o7777) & !umask)?;
            fs::notify::event(&abs, fs::notify::IN_CREATE, false);
            node
        }
        Err(e) => return Err(e),
    };

    if inode.kind() == Kind::Symlink && flags & O_NOFOLLOW != 0 && flags & O_PATH == 0 {
        return Err(Errno::ELOOP);
    }
    if flags & O_DIRECTORY != 0 && inode.kind() != Kind::Dir {
        return Err(Errno::ENOTDIR);
    }
    let acc = flags as u32 & O_ACCMODE;
    if inode.kind() == Kind::Dir && acc != O_RDONLY {
        return Err(Errno::EISDIR);
    }
    if flags & O_TRUNC != 0 && acc != O_RDONLY && inode.kind() == Kind::File {
        inode.truncate(0)?;
    }

    let f: Arc<dyn fs::File> = match inode.open_device() {
        Some(dev) => dev,
        None => InodeFile::new(inode, abs, flags as u32 & O_APPEND != 0),
    };
    install(OpenFile::new(f, flags as u32), flags & O_CLOEXEC != 0)
}

pub fn open(path: u64, flags: u64, mode: u64) -> SysResult {
    openat(AT_FDCWD as u64, path, flags, mode)
}

pub fn creat(path: u64, mode: u64) -> SysResult {
    openat(AT_FDCWD as u64, path, O_CREAT | 1 | O_TRUNC, mode)
}

fn install(f: Arc<OpenFile>, cloexec: bool) -> SysResult {
    let p = current_process().ok_or(Errno::ESRCH)?;
    let fd = p.files.lock().insert(f, cloexec)?;
    Ok(fd as u64)
}

/// struct stat as x86_64 linux lays it out.
#[derive(Clone, Copy, Default)]
#[repr(C)]
struct Stat {
    dev: u64,
    ino: u64,
    nlink: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    _pad0: u32,
    rdev: u64,
    size: i64,
    blksize: i64,
    blocks: i64,
    atime: Timespec,
    mtime: Timespec,
    ctime: Timespec,
    _unused: [i64; 3],
}

fn to_stat(kind: Kind, m: Metadata) -> Stat {
    let t = super::time::to_timespec(m.mtime);
    Stat {
        dev: 1,
        ino: m.ino,
        nlink: m.nlink.max(1),
        mode: kind.mode_bits() | m.perm,
        rdev: m.rdev,
        size: m.size as i64,
        blksize: 4096,
        blocks: m.size.div_ceil(512) as i64,
        atime: t,
        mtime: t,
        ctime: t,
        ..Stat::default()
    }
}

pub fn fstat(fd: u64, buf: u64) -> SysResult {
    let f = file(fd)?;
    uaccess::write(buf, to_stat(f.file.kind(), f.file.metadata()))?;
    Ok(0)
}

pub fn newfstatat(dirfd: u64, path: u64, buf: u64, flags: u64) -> SysResult {
    let p = user_path(path)?;
    if p.is_empty() && flags & AT_EMPTY_PATH != 0 {
        return fstat(dirfd, buf);
    }
    let abs = resolve(dirfd, &p, flags & AT_SYMLINK_NOFOLLOW == 0)?;
    let node = fs::lookup(&abs)?;
    uaccess::write(buf, to_stat(node.kind(), node.metadata()))?;
    Ok(0)
}

pub fn stat(path: u64, buf: u64) -> SysResult {
    newfstatat(AT_FDCWD as u64, path, buf, 0)
}

pub fn lstat(path: u64, buf: u64) -> SysResult {
    newfstatat(AT_FDCWD as u64, path, buf, AT_SYMLINK_NOFOLLOW)
}

/// statfs/fstatfs: one made up tmpfs, big enough that nobody worries about space.
pub fn statfs(path: u64, buf: u64) -> SysResult {
    let path = resolve(AT_FDCWD as u64, &user_path(path)?, true)?;
    statfs_for(&path, buf)
}

pub fn fstatfs(fd: u64, buf: u64) -> SysResult {
    let f = file(fd)?;
    let path = String::from(f.file.path().unwrap_or("/"));
    statfs_for(&path, buf)
}

/// /data reports the disk, everything else is RAM backed and reports free memory.
fn statfs_for(path: &str, buf: u64) -> SysResult {
    const TMPFS_MAGIC: i64 = 0x0102_1994;
    const MSDOS_SUPER_MAGIC: i64 = 0x4d44;
    let on_disk = path == "/data" || path.starts_with("/data/");
    let (magic, free, total) = match crate::fs::fat_space().filter(|_| on_disk) {
        Some((free, total)) => (MSDOS_SUPER_MAGIC, free / 4096, total / 4096),
        None => {
            let (free, total) = crate::mm::frame::stats();
            (TMPFS_MAGIC, free as u64, total as u64)
        }
    };
    let mut s = [0i64; 15];
    s[0] = magic;
    s[1] = 4096;
    s[2] = total as i64;
    s[3] = free as i64;
    s[4] = free as i64;
    s[5] = 1 << 20;
    s[6] = 1 << 20;
    s[8] = 255;
    s[9] = 4096;
    uaccess::write(buf, s)?;
    Ok(0)
}

pub fn getdents64(fd: u64, buf: u64, len: u64) -> SysResult {
    let f = file(fd)?;
    let entries = f.file.getdents()?;
    // the "offset" of a directory fd is how many entries were already handed out
    let start = f.file.seek(0, 1)? as usize;
    let mut out: Vec<u8> = Vec::new();
    let mut handed = 0;
    let dots = [(".", Kind::Dir), ("..", Kind::Dir)];
    let all = dots
        .iter()
        .map(|(n, k)| (String::from(*n), 1u64, *k))
        .chain(entries.into_iter().map(|e| (e.name, e.ino, e.kind)));
    for (i, (name, ino, kind)) in all.enumerate().skip(start) {
        let reclen = (19 + name.len() + 1).next_multiple_of(8);
        if out.len() + reclen > len as usize {
            if handed == 0 {
                return Err(Errno::EINVAL);
            }
            break;
        }
        out.extend_from_slice(&ino.to_le_bytes());
        out.extend_from_slice(&((i + 1) as i64).to_le_bytes());
        out.extend_from_slice(&(reclen as u16).to_le_bytes());
        out.push(kind.dirent_type());
        out.extend_from_slice(name.as_bytes());
        out.resize(out.len() + reclen - 19 - name.len(), 0);
        handed += 1;
    }
    uaccess::write_bytes(buf, &out)?;
    f.file.seek((start + handed) as i64, 0)?;
    Ok(out.len() as u64)
}

pub fn mkdirat(dirfd: u64, path: u64, mode: u64) -> SysResult {
    let p = user_path(path)?;
    let abs = resolve(dirfd, &p, false)?;
    let (parent, name) = fs::parent_of(&abs)?;
    let umask = current_process().ok_or(Errno::ESRCH)?.umask();
    parent.create(&name, Kind::Dir, (mode as u32 & 0o7777) & !umask)?;
    fs::notify::event(&abs, fs::notify::IN_CREATE, true);
    Ok(0)
}

pub fn mkdir(path: u64, mode: u64) -> SysResult {
    mkdirat(AT_FDCWD as u64, path, mode)
}

pub fn unlinkat(dirfd: u64, path: u64, flags: u64) -> SysResult {
    let p = user_path(path)?;
    let abs = resolve(dirfd, &p, false)?;
    let node = fs::lookup(&abs)?;
    let want_dir = flags & AT_REMOVEDIR != 0;
    match (node.kind() == Kind::Dir, want_dir) {
        (true, false) => return Err(Errno::EISDIR),
        (false, true) => return Err(Errno::ENOTDIR),
        _ => {}
    }
    let (parent, name) = fs::parent_of(&abs)?;
    parent.unlink(&name)?;
    fs::notify::event(&abs, fs::notify::IN_DELETE, want_dir);
    Ok(0)
}

pub fn unlink(path: u64) -> SysResult {
    unlinkat(AT_FDCWD as u64, path, 0)
}

pub fn rmdir(path: u64) -> SysResult {
    unlinkat(AT_FDCWD as u64, path, AT_REMOVEDIR)
}

pub fn renameat2(olddir: u64, old: u64, newdir: u64, new: u64, flags: u64) -> SysResult {
    const RENAME_NOREPLACE: u64 = 1;
    let from = resolve(olddir, &user_path(old)?, false)?;
    let to = resolve(newdir, &user_path(new)?, false)?;
    if from == to {
        return Ok(0);
    }
    if to.starts_with(&from) && to.as_bytes().get(from.len()) == Some(&b'/') {
        // moving a directory into itself
        return Err(Errno::EINVAL);
    }
    let node = fs::lookup(&from)?;
    let (src_parent, src_name) = fs::parent_of(&from)?;
    let (dst_parent, dst_name) = fs::parent_of(&to)?;
    if let Ok(existing) = dst_parent.lookup(&dst_name) {
        if flags & RENAME_NOREPLACE != 0 {
            return Err(Errno::EEXIST);
        }
        match (node.kind() == Kind::Dir, existing.kind() == Kind::Dir) {
            (true, false) => return Err(Errno::ENOTDIR),
            (false, true) => return Err(Errno::EISDIR),
            _ => {}
        }
    }
    let is_dir = node.kind() == Kind::Dir;
    drop(node);
    src_parent.rename(&src_name, &dst_parent, &dst_name)?;
    fs::notify::moved(&from, &to, is_dir);
    Ok(0)
}

pub fn rename(old: u64, new: u64) -> SysResult {
    renameat2(AT_FDCWD as u64, old, AT_FDCWD as u64, new, 0)
}

pub fn ftruncate(fd: u64, len: u64) -> SysResult {
    let f = file(fd)?;
    if !f.writable() {
        return Err(Errno::EINVAL);
    }
    f.file.inode().ok_or(Errno::EINVAL)?.truncate(len)?;
    Ok(0)
}

pub fn truncate(path: u64, len: u64) -> SysResult {
    let abs = resolve(AT_FDCWD as u64, &user_path(path)?, true)?;
    fs::lookup(&abs)?.truncate(len)?;
    Ok(0)
}

/// fallocate mode 0: make sure the file is at least off+len long.
pub fn fallocate(fd: u64, mode: u64, off: u64, len: u64) -> SysResult {
    if mode != 0 {
        return Err(Errno::EINVAL);
    }
    let inode = file(fd)?.file.inode().ok_or(Errno::ENODEV)?;
    let want = off.checked_add(len).ok_or(Errno::EINVAL)?;
    if inode.metadata().size < want {
        inode.truncate(want)?;
    }
    Ok(0)
}

pub fn getcwd(buf: u64, size: u64) -> SysResult {
    let cwd = current_process().ok_or(Errno::ESRCH)?.cwd.lock().clone();
    if cwd.len() + 1 > size as usize {
        return Err(Errno::ERANGE);
    }
    let mut bytes = cwd.into_bytes();
    bytes.push(0);
    uaccess::write_bytes(buf, &bytes)?;
    Ok(bytes.len() as u64)
}

pub fn chdir(path: u64) -> SysResult {
    let abs = resolve(AT_FDCWD as u64, &user_path(path)?, true)?;
    set_cwd(abs)
}

pub fn fchdir(fd: u64) -> SysResult {
    let f = file(fd)?;
    let path = String::from(f.file.path().ok_or(Errno::ENOTDIR)?);
    set_cwd(path)
}

fn set_cwd(abs: String) -> SysResult {
    if fs::lookup(&abs)?.kind() != Kind::Dir {
        return Err(Errno::ENOTDIR);
    }
    *current_process().ok_or(Errno::ESRCH)?.cwd.lock() = abs;
    Ok(0)
}

/// Everyone is root and permission bits aren't enforced, so existence is all that's checked.
pub fn faccessat(dirfd: u64, path: u64, _mode: u64, flags: u64) -> SysResult {
    let abs = resolve(dirfd, &user_path(path)?, flags & AT_SYMLINK_NOFOLLOW == 0)?;
    fs::lookup(&abs)?;
    Ok(0)
}

pub fn access(path: u64, mode: u64) -> SysResult {
    faccessat(AT_FDCWD as u64, path, mode, 0)
}

pub fn readlinkat(dirfd: u64, path: u64, buf: u64, size: u64) -> SysResult {
    let p = user_path(path)?;
    let target = if p == "/proc/self/exe" {
        current_process().ok_or(Errno::ESRCH)?.exe.clone()
    } else {
        fs::lookup(&resolve(dirfd, &p, false)?)?.readlink()?
    };
    let n = target.len().min(size as usize);
    uaccess::write_bytes(buf, &target.as_bytes()[..n])?;
    Ok(n as u64)
}

pub fn readlink(path: u64, buf: u64, size: u64) -> SysResult {
    readlinkat(AT_FDCWD as u64, path, buf, size)
}

pub fn symlinkat(target: u64, dirfd: u64, path: u64) -> SysResult {
    let target = user_path(target)?;
    let abs = resolve(dirfd, &user_path(path)?, false)?;
    let (parent, name) = fs::parent_of(&abs)?;
    parent.create(&name, Kind::Symlink, 0o777)?.set_link_target(&target)?;
    Ok(0)
}

pub fn umask(mask: u64) -> SysResult {
    let p = current_process().ok_or(Errno::ESRCH)?;
    Ok(p.set_umask(mask as u32 & 0o777) as u64)
}

pub fn utimensat(dirfd: u64, path: u64, times: u64, flags: u64) -> SysResult {
    const UTIME_NOW: i64 = (1 << 30) - 1;
    const UTIME_OMIT: i64 = (1 << 30) - 2;
    let node: Arc<dyn Inode> = if path == 0 {
        file(dirfd)?.file.inode().ok_or(Errno::EBADF)?
    } else {
        fs::lookup(&resolve(dirfd, &user_path(path)?, flags & AT_SYMLINK_NOFOLLOW == 0)?)?
    };
    let mtime = if times == 0 {
        Some(fs::now())
    } else {
        let [_, m]: [Timespec; 2] = uaccess::read(times)?;
        match m.nsec {
            UTIME_OMIT => None,
            UTIME_NOW => Some(fs::now()),
            _ => Some(super::time::from_timespec(m)?),
        }
    };
    if let Some(t) = mtime {
        node.set_mtime(t);
    }
    Ok(0)
}

const IN_NONBLOCK: u64 = 0o4000;
const IN_CLOEXEC: u64 = 0o2000000;
const IN_ONLYDIR: u32 = 0x0100_0000;
const IN_DONT_FOLLOW: u32 = 0x0200_0000;
const IN_MASK_ADD: u32 = 0x2000_0000;

pub fn inotify_init1(flags: u64) -> SysResult {
    if flags & !(IN_NONBLOCK | IN_CLOEXEC) != 0 {
        return Err(Errno::EINVAL);
    }
    let f: Arc<dyn fs::File> = Arc::new(fs::notify::Inotify::new());
    install(OpenFile::new(f, O_RDONLY | (flags as u32 & O_NONBLOCK)), flags & IN_CLOEXEC != 0)
}

pub fn inotify_add_watch(fd: u64, path: u64, mask: u64) -> SysResult {
    let mask = mask as u32;
    let f = super::io::file(fd)?;
    let ino = f.file.as_inotify().ok_or(Errno::EINVAL)?;
    let abs = resolve(AT_FDCWD as u64, &user_path(path)?, mask & IN_DONT_FOLLOW == 0)?;
    let node = fs::lookup(&abs)?;
    if mask & IN_ONLYDIR != 0 && node.kind() != Kind::Dir {
        return Err(Errno::ENOTDIR);
    }
    let events = mask & 0x0000_0fff;
    if events == 0 {
        return Err(Errno::EINVAL);
    }
    Ok(ino.add_watch(abs, events, mask & IN_MASK_ADD != 0) as u64)
}

pub fn inotify_rm_watch(fd: u64, wd: u64) -> SysResult {
    let f = super::io::file(fd)?;
    f.file.as_inotify().ok_or(Errno::EINVAL)?.rm_watch(wd as i32)?;
    Ok(0)
}
