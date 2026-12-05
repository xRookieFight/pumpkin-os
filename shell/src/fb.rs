//! /dev/fb0 mapped into memory, and a line sink that lets Slint draw straight into it.

use std::fs::OpenOptions;
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;

use slint::Rgb8Pixel;
use slint::platform::software_renderer::LineBufferProvider;

const FBIOGET_VSCREENINFO: libc::Ioctl = 0x4600;
const FBIOGET_FSCREENINFO: libc::Ioctl = 0x4602;

pub struct Framebuffer {
    mem: *mut u8,
    len: usize,
    pub width: usize,
    pub height: usize,
    pitch: usize,
    line: Vec<Rgb8Pixel>,
}

impl Framebuffer {
    /// Maps the screen. Only 32 bpp xrgb is handled, which is what Limine gives us.
    pub fn open(path: &str) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let fd = file.as_raw_fd();
        let mut var = [0u32; 40];
        let mut fix = [0u8; 80];
        unsafe {
            if libc::ioctl(fd, FBIOGET_VSCREENINFO, var.as_mut_ptr()) < 0
                || libc::ioctl(fd, FBIOGET_FSCREENINFO, fix.as_mut_ptr()) < 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        let (width, height, bpp) = (var[0] as usize, var[1] as usize, var[6]);
        if bpp != 32 {
            return Err(io::Error::other(format!("{bpp} bpp framebuffer, only 32 is supported")));
        }
        let len = u32::from_le_bytes(fix[24..28].try_into().unwrap()) as usize;
        let pitch = u32::from_le_bytes(fix[48..52].try_into().unwrap()) as usize;
        let mem = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0)
        };
        if mem == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { mem: mem.cast(), len, width, height, pitch, line: vec![Rgb8Pixel::default(); width] })
    }
}

impl LineBufferProvider for &mut Framebuffer {
    type TargetPixel = Rgb8Pixel;

    fn process_line(&mut self, line: usize, range: Range<usize>, render_fn: impl FnOnce(&mut [Rgb8Pixel])) {
        let buf = &mut self.line[range.clone()];
        render_fn(buf);
        let start = line * self.pitch + range.start * 4;
        if start + buf.len() * 4 > self.len {
            return;
        }
        // xrgb in memory order is b, g, r, x
        let row = unsafe { std::slice::from_raw_parts_mut(self.mem.add(start), buf.len() * 4) };
        for (px, out) in buf.iter().zip(row.chunks_exact_mut(4)) {
            out.copy_from_slice(&[px.b, px.g, px.r, 0]);
        }
    }
}
