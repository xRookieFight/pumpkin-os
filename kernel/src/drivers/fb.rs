//! Boot framebuffer: a header band plus a scrolling text console for the kernel log.
//! The GUI takes the screen over later through /dev/fb0, this is only for boot.

use noto_sans_mono_bitmap::{FontWeight, RasterHeight, get_raster, get_raster_width};
use core::sync::atomic::{AtomicBool, Ordering};

use spin::Mutex;

use crate::boot::Framebuffer;

const HEIGHT: RasterHeight = RasterHeight::Size16;
const LINE: usize = 18;
const HEADER: usize = 40;
const MARGIN: usize = 12;

const BG: u32 = 0x1a1410;
const FG: u32 = 0xe8dccf;
const ACCENT: u32 = 0xf07a1a;

/// Colours for SGR 30-37, tuned to read on the dark background. 90-97 use the same.
const PALETTE: [u32; 8] = [0x6b625a, 0xe0705a, 0x9ccc6e, 0xe8c07a, 0x6aaff0, 0xc88ae0, 0x5cc4c8, FG];

#[derive(Clone, Copy, PartialEq)]
enum Escape {
    None,
    Esc,
    Csi,
}

struct Console {
    fb: Framebuffer,
    col: usize,
    row: usize,
    cols: usize,
    rows: usize,
    cell_w: usize,
    color: u32,
    dim: bool,
    escape: Escape,
    params: [u16; 8],
    nparams: usize,
}

// hmm, the raw pointer makes it !Send, but there's exactly one framebuffer and it's behind the lock
unsafe impl Send for Console {}

static CONSOLE: Mutex<Option<Console>> = Mutex::new(None);
/// Set once user space maps /dev/fb0; from then on the screen is theirs and the log only goes
/// to serial.
static HANDED_OVER: AtomicBool = AtomicBool::new(false);

/// What /dev/fb0 describes.
#[derive(Clone, Copy)]
pub struct Info {
    pub phys: u64,
    pub width: usize,
    pub height: usize,
    pub pitch: usize,
    pub bpp: u16,
}

pub fn info() -> Option<Info> {
    let con = CONSOLE.lock();
    let fb = &con.as_ref()?.fb;
    Some(Info {
        phys: fb.addr as u64 - crate::mm::hhdm(),
        width: fb.width,
        height: fb.height,
        pitch: fb.pitch,
        bpp: fb.bpp,
    })
}

pub fn size() -> Option<(usize, usize)> {
    CONSOLE.lock().as_ref().map(|c| (c.fb.width, c.fb.height))
}

pub fn hand_over() {
    HANDED_OVER.store(true, Ordering::Relaxed);
}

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
        color: FG,
        dim: false,
        escape: Escape::None,
        params: [0; 8],
        nparams: 0,
    };
    con.fill(0, 0, fb.width, fb.height, BG);
    con.fill(0, 0, fb.width, HEADER, ACCENT);
    con.text(MARGIN, (HEADER - LINE) / 2, "pumpkin-os", BG);
    *CONSOLE.lock() = Some(con);
}

pub fn write_str(s: &str) {
    if HANDED_OVER.load(Ordering::Relaxed) {
        return;
    }
    if let Some(con) = CONSOLE.lock().as_mut() {
        for c in s.chars() {
            con.put(c);
        }
    }
}

impl Console {
    fn put(&mut self, c: char) {
        match self.escape {
            Escape::Esc => {
                self.escape = if c == '[' { Escape::Csi } else { Escape::None };
                self.params = [0; 8];
                self.nparams = 0;
                return;
            }
            Escape::Csi => {
                self.csi(c);
                return;
            }
            Escape::None => {}
        }
        match c {
            '\x1b' => self.escape = Escape::Esc,
            '\n' => self.newline(),
            '\r' => self.col = 0,
            '\t' => {
                let next = (self.col / 8 + 1) * 8;
                while self.col < next.min(self.cols) {
                    self.put(' ');
                }
            }
            '\x08' => {
                // backspace only moves left, the tty sends "\x08 \x08" to erase
                self.col = self.col.saturating_sub(1);
            }
            c if c.is_control() => {}
            c => {
                if self.col >= self.cols {
                    self.newline();
                }
                let (x, y) = self.cell(self.col);
                self.fill(x, y, self.cell_w, LINE, BG);
                let color = if self.dim { blend(BG, self.color, 150) } else { self.color };
                self.glyph(x, y, c, color);
                self.col += 1;
            }
        }
    }

    fn cell(&self, col: usize) -> (usize, usize) {
        (MARGIN + col * self.cell_w, HEADER + MARGIN + self.row * LINE)
    }

    /// One byte of a `ESC [ params final` sequence. Colours and erase line are handled, the
    /// rest (cursor movement and friends) is swallowed so it doesn't show up as garbage.
    fn csi(&mut self, c: char) {
        match c {
            '0'..='9' => {
                let i = self.nparams.min(self.params.len() - 1);
                let d = c as u16 - '0' as u16;
                self.params[i] = self.params[i].saturating_mul(10).saturating_add(d);
                if self.nparams == 0 {
                    self.nparams = 1;
                }
            }
            ';' => self.nparams = (self.nparams.max(1) + 1).min(self.params.len()),
            '\x40'..='\x7e' => {
                self.escape = Escape::None;
                let n = self.nparams.max(1);
                match c {
                    'm' => {
                        for i in 0..n {
                            self.sgr(self.params[i]);
                        }
                    }
                    'K' => {
                        let (x, y) = self.cell(self.col);
                        self.fill(x, y, self.fb.width.saturating_sub(x + MARGIN), LINE, BG);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn sgr(&mut self, p: u16) {
        match p {
            0 => {
                self.color = FG;
                self.dim = false;
            }
            2 => self.dim = true,
            22 => self.dim = false,
            30..=37 => self.color = PALETTE[(p - 30) as usize],
            90..=97 => self.color = PALETTE[(p - 90) as usize],
            39 => self.color = FG,
            _ => {}
        }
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
