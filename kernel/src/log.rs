use core::fmt::{self, Write};

/// Kernel log output. Goes to COM1 always, and to the framebuffer console while it exists.
pub fn write_fmt(args: fmt::Arguments) {
    crate::arch::without_interrupts(|| {
        let mut sink = Sink;
        let _ = sink.write_fmt(args);
    });
}

struct Sink;

impl Write for Sink {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        crate::drivers::serial::write_str(s);
        crate::drivers::fb::write_str(s);
        Ok(())
    }
}

#[allow(unused_macros)]
macro_rules! kprint {
    ($($arg:tt)*) => { $crate::log::write_fmt(format_args!($($arg)*)) };
}

macro_rules! kprintln {
    () => { kprint!("\n") };
    ($($arg:tt)*) => { $crate::log::write_fmt(format_args!("{}\n", format_args!($($arg)*))) };
}
