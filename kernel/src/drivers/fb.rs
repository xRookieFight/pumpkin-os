//! Boot framebuffer: a header band plus a scrolling text console for the kernel log.
//! The GUI takes the screen over later through /dev/fb0, this is only for boot.

use noto_sans_mono_bitmap::{FontWeight, RasterHeight, get_raster, get_raster_width};
use spin::Mutex;

use crate::boot::Framebuffer;

const HEIGHT: RasterHeight = RasterHeight::Size16;
const LINE: usize = 18;
const HEADER: usize = 40;
const MARGIN: usize = 12;

const BG: u32 = 0x1a1410;
const FG: u32 = 0xe8dccf;
const ACCENT: u32 = 0xf07a1a;

struct Console {
    fb: Framebuffer,
    col: usize,
    row: usize,
    cols: usize,
    rows: usize,
    cell_w: usize,
}

// hmm, the raw pointer makes it !Send, but there's exactly one framebuffer and it's behind the lock
unsafe impl Send for Console {}

static CONSOLE: Mutex<Option<Console>> = Mutex::new(None);

pub fn init(fb: Option<Framebuffer>) {
    let Some(fb) = fb else { return };
    if fb.bpp != 32 {
        // not worth handling 16/24 bpp for a boot log, serial still works
        return;
    }

    let cell_w = get_raster_width(FontWeight::Regular, HEIGHT);
    let mut con = Console {
        fb,
        col: 0,
        row: 0,
        cols: (fb.width - 2 * MARGIN) / cell_w,
        rows: (fb.height - HEADER - 2 * MARGIN) / LINE,
        cell_w,
    };
    con.fill(0, 0, fb.width, fb.height, BG);
    con.fill(0, 0, fb.width, HEADER, ACCENT);
    con.text(MARGIN, (HEADER - LINE) / 2, "pumpkin-os", BG);
    *CONSOLE.lock() = Some(con);
}

pub fn write_str(s: &str) {
    if let Some(con) = CONSOLE.lock().as_mut() {
        for c in s.chars() {
            con.put(c);
        }
    }
}

impl Console {
    fn put(&mut self, c: char) {
        if c == '\n' {
            self.newline();
            return;
        }
        if self.col >= self.cols {
            self.newline();
        }
        let x = MARGIN + self.col * self.cell_w;
        let y = HEADER + MARGIN + self.row * LINE;
        self.glyph(x, y, c, FG);
        self.col += 1;
    }

    fn newline(&mut self) {
        self.col = 0;
        if self.row + 1 < self.rows {
            self.row += 1;
            return;
        }
        // scroll the console area up one line, header stays put
        let top = HEADER + MARGIN;
        let bytes = (self.rows - 1) * LINE * self.fb.pitch;
        unsafe {
            let base = self.fb.addr.add(top * self.fb.pitch);
            core::ptr::copy(base.add(LINE * self.fb.pitch), base, bytes);
        }
        let last = top + (self.rows - 1) * LINE;
        self.fill(0, last, self.fb.width, LINE, BG);
    }

    fn text(&mut self, mut x: usize, y: usize, s: &str, color: u32) {
        for c in s.chars() {
            self.glyph(x, y, c, color);
            x += self.cell_w;
        }
    }

    fn glyph(&mut self, x: usize, y: usize, c: char, color: u32) {
        let raster = get_raster(c, FontWeight::Regular, HEIGHT)
            .or_else(|| get_raster('?', FontWeight::Regular, HEIGHT))
            .unwrap();
        let bg = self.pixel_at(x, y);
        for (dy, row) in raster.rows().enumerate() {
            for (dx, &a) in row.iter().enumerate() {
                self.pixel(x + dx, y + dy, blend(bg, color, a));
            }
        }
    }

    fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, color: u32) {
        for yy in y..(y + h).min(self.fb.height) {
            for xx in x..(x + w).min(self.fb.width) {
                self.pixel(xx, yy, color);
            }
        }
    }

    fn pixel(&mut self, x: usize, y: usize, color: u32) {
        if x < self.fb.width && y < self.fb.height {
            unsafe {
                let p = self.fb.addr.add(y * self.fb.pitch + x * 4) as *mut u32;
                p.write_volatile(color);
            }
        }
    }

    fn pixel_at(&self, x: usize, y: usize) -> u32 {
        unsafe { (self.fb.addr.add(y * self.fb.pitch + x * 4) as *const u32).read_volatile() }
    }
}

fn blend(bg: u32, fg: u32, a: u8) -> u32 {
    let a = a as u32;
    let ch = |shift: u32| {
        let b = (bg >> shift) & 0xff;
        let f = (fg >> shift) & 0xff;
        ((f * a + b * (255 - a)) / 255) << shift
    };
    ch(16) | ch(8) | ch(0)
}
