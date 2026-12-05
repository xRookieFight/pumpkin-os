//! PS/2 keyboard, polled. The PICs are masked and there's no IOAPIC routing yet, so the timer
//! tick just checks the controller's output buffer. Scancode set 1 (the controller translates),
//! US layout.

use spin::Mutex;
use x86_64::instructions::port::Port;

const DATA: u16 = 0x60;
const STATUS: u16 = 0x64;
const OUTPUT_FULL: u8 = 1;
const FROM_MOUSE: u8 = 0x20;

#[derive(Default)]
struct State {
    shift: bool,
    ctrl: bool,
    caps: bool,
    extended: bool,
}

static STATE: Mutex<State> = Mutex::new(State { shift: false, ctrl: false, caps: false, extended: false });

const PLAIN: &[u8; 58] = b"\0\x1b1234567890-=\x08\tqwertyuiop[]\n\0asdfghjkl;'`\0\\zxcvbnm,./\0*\0 ";
const SHIFTED: &[u8; 58] = b"\0\x1b!@#$%^&*()_+\x08\tQWERTYUIOP{}\n\0ASDFGHJKL:\"~\0|ZXCVBNM<>?\0*\0 ";

/// Next byte of typed input, if a key went down since the last call. Ctrl+letter gives the
/// matching control byte, like a terminal would.
pub fn poll() -> Option<u8> {
    let mut st = STATE.lock();
    loop {
        let status: u8 = unsafe { Port::new(STATUS).read() };
        if status & OUTPUT_FULL == 0 {
            return None;
        }
        let code: u8 = unsafe { Port::new(DATA).read() };
        if status & FROM_MOUSE != 0 {
            continue;
        }
        if code == 0xe0 {
            st.extended = true;
            continue;
        }
        let extended = core::mem::take(&mut st.extended);
        let released = code & 0x80 != 0;
        let key = code & 0x7f;
        match key {
            0x2a | 0x36 => st.shift = !released,
            0x1d => st.ctrl = !released,
            0x3a if !released => st.caps = !st.caps,
            // keypad enter is the only extended key worth typing with
            0x1c if extended && !released => return Some(b'\n'),
            _ if released || extended => {}
            _ => {
                let Some(&plain) = PLAIN.get(key as usize) else { continue };
                if plain == 0 {
                    continue;
                }
                let mut b = if st.shift { SHIFTED[key as usize] } else { plain };
                if st.caps && b.is_ascii_alphabetic() {
                    b ^= 0x20;
                }
                if st.ctrl && b.is_ascii_alphabetic() {
                    b = b.to_ascii_lowercase() - b'a' + 1;
                }
                return Some(b);
            }
        }
    }
}
