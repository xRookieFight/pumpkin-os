//! newc cpio reader for the initramfs.

use alloc::string::String;
use alloc::sync::Arc;

use super::{Inode, Kind};

const MAGIC: &[u8] = b"070701";
const HEADER: usize = 110;

/// Unpacks every entry of `image` under `root`, returning how many there were.
pub fn unpack(image: &[u8], root: &Arc<dyn Inode>) -> Result<usize, &'static str> {
    let mut at = 0;
    let mut count = 0;
    loop {
        let h = image.get(at..at + HEADER).ok_or("truncated header")?;
        if &h[..6] != MAGIC {
            return Err("bad magic, only newc is supported");
        }
        let field = |i: usize| -> Result<usize, &'static str> {
            let s = core::str::from_utf8(&h[6 + i * 8..14 + i * 8]).map_err(|_| "bad header")?;
            usize::from_str_radix(s, 16).map_err(|_| "bad header")
        };
        let mode = field(1)? as u32;
        let size = field(6)?;
        let namesize = field(11)?;

        let name_start = at + HEADER;
        let name_bytes = image.get(name_start..name_start + namesize - 1).ok_or("truncated name")?;
        let name = core::str::from_utf8(name_bytes).map_err(|_| "name not utf8")?;
        let data_start = align4(name_start + namesize);
        let data = image.get(data_start..data_start + size).ok_or("truncated data")?;
        at = align4(data_start + size);

        if name == "TRAILER!!!" {
            return Ok(count);
        }
        if name == "." {
            continue;
        }
        create(root, name, mode, data)?;
        count += 1;
    }
}

fn create(root: &Arc<dyn Inode>, path: &str, mode: u32, data: &[u8]) -> Result<(), &'static str> {
    let path = path.trim_start_matches("./").trim_start_matches('/');
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    let mut parent = root.clone();
    for c in dir.split('/').filter(|c| !c.is_empty()) {
        parent = match parent.lookup(c) {
            Ok(n) => n,
            Err(_) => parent.create(c, Kind::Dir, 0o755).map_err(|_| "mkdir failed")?,
        };
    }
    let perm = mode & 0o7777;
    match mode & 0o170000 {
        0o040000 => {
            if parent.lookup(name).is_err() {
                parent.create(name, Kind::Dir, perm).map_err(|_| "mkdir failed")?;
            }
        }
        0o100000 => {
            let f = parent.create(name, Kind::File, perm).map_err(|_| "create failed")?;
            f.write_at(0, data).map_err(|_| "write failed")?;
        }
        0o120000 => {
            let target = String::from_utf8_lossy(data);
            let l = parent.create(name, Kind::Symlink, 0o777).map_err(|_| "symlink failed")?;
            l.set_link_target(&target).map_err(|_| "symlink failed")?;
        }
        _ => {} // device nodes and fifos in an initramfs don't mean anything here
    }
    Ok(())
}

fn align4(x: usize) -> usize {
    (x + 3) & !3
}
