//! 16550 UART on COM1. First thing up, last thing to die, so it stays dead simple.

use spin::Mutex;
use x86_64::instructions::port::Port;

const COM1: u16 = 0x3f8;

static LOCK: Mutex<()> = Mutex::new(());

pub fn init() {
    unsafe {
        out(1, 0x00); // no interrupts, we poll
        out(3, 0x80); // DLAB on
        out(0, 0x01); // divisor 1 = 115200 baud
        out(1, 0x00);
        out(3, 0x03); // 8n1, DLAB off
        out(2, 0xc7); // fifo on, cleared, 14 byte threshold
        out(4, 0x0b);
    }
}

pub fn write_str(s: &str) {
    let _guard = LOCK.lock();
    for b in s.bytes() {
        if b == b'\n' {
            put(b'\r');
        }
        put(b);
    }
}

/// A received byte, if one is waiting. Terminals send CR for enter, so that becomes LF.
pub fn try_read() -> Option<u8> {
    let _guard = LOCK.lock();
    unsafe {
        if inb(5) & 1 == 0 {
            return None;
        }
        Some(match inb(0) {
            b'\r' => b'\n',
            b => b,
        })
    }
}

/// Only for the panic path, where whoever held the lock is never coming back.
pub unsafe fn force_unlock() {
    unsafe { LOCK.force_unlock() };
}

fn put(b: u8) {
    unsafe {
        while inb(5) & 0x20 == 0 {
            core::hint::spin_loop();
        }
        out(0, b);
    }
}

unsafe fn out(reg: u16, v: u8) {
    unsafe { Port::new(COM1 + reg).write(v) }
}

unsafe fn inb(reg: u16) -> u8 {
    unsafe { Port::new(COM1 + reg).read() }
}
