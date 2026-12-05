//! Input side of the console. Keyboard and serial bytes go through a small canonical line
//! discipline (echo, backspace, ^U, ^D) and read() hands out whole lines, which is all a
//! server console needs.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use spin::Mutex;

use crate::fs::{FsResult, io_notify, io_wait};
use crate::linux::errno::Errno;

struct Tty {
    line: Vec<u8>,
    ready: VecDeque<u8>,
    /// ^D on an empty line: the next read returns 0 once.
    eof: bool,
}

static TTY: Mutex<Tty> = Mutex::new(Tty { line: Vec::new(), ready: VecDeque::new(), eof: false });

const MAX_LINE: usize = 4096;

/// Pulls in whatever was typed. Called from the timer tick when no kernel code is mid flight.
pub fn poll() {
    let mut got = false;
    while let Some(b) = super::kbd::poll().or_else(super::serial::try_read) {
        input(b);
        got = true;
    }
    if got {
        io_notify();
    }
}

fn input(b: u8) {
    let mut t = TTY.lock();
    match b {
        b'\r' | b'\n' => {
            t.line.push(b'\n');
            let line = core::mem::take(&mut t.line);
            t.ready.extend(line);
            drop(t);
            kprint!("\n");
        }
        0x08 | 0x7f => {
            if t.line.pop().is_some() {
                drop(t);
                kprint!("\x08 \x08");
            }
        }
        // ^U, kill the line
        0x15 => {
            let n = t.line.len();
            t.line.clear();
            drop(t);
            for _ in 0..n {
                kprint!("\x08 \x08");
            }
        }
        // ^C: no signals to send, so just throw the line away like a shell would
        0x03 => {
            t.line.clear();
            drop(t);
            kprint!("^C\n");
        }
        0x04 => {
            if t.line.is_empty() {
                t.eof = true;
            } else {
                let line = core::mem::take(&mut t.line);
                t.ready.extend(line);
            }
        }
        b if (b >= 0x20 || b == b'\t') && t.line.len() < MAX_LINE => {
            t.line.push(b);
            drop(t);
            kprint!("{}", b as char);
        }
        _ => {}
    }
}

pub fn read(buf: &mut [u8], nonblock: bool) -> FsResult<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    loop {
        {
            let mut t = TTY.lock();
            if !t.ready.is_empty() {
                let mut n = 0;
                while n < buf.len() {
                    let Some(b) = t.ready.pop_front() else { break };
                    buf[n] = b;
                    n += 1;
                    if b == b'\n' {
                        break;
                    }
                }
                return Ok(n);
            }
            if core::mem::take(&mut t.eof) {
                return Ok(0);
            }
        }
        if nonblock {
            return Err(Errno::EAGAIN);
        }
        io_wait(None);
    }
}

pub fn readable() -> bool {
    let t = TTY.lock();
    !t.ready.is_empty() || t.eof
}
