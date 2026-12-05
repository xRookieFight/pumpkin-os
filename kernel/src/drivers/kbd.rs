//! PS/2 keyboard and mouse, polled. The PICs are masked and there's no IOAPIC routing yet, so
//! the timer tick just checks the controller's output buffer. Scancode set 1 (the controller
//! translates), US layout. Keys go to the console as bytes, or to /dev/input/event0 as evdev
//! events while the GUI has it open; the mouse only ever goes to evdev.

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

/// Mouse packet being assembled, and the buttons last reported.
struct Mouse {
    packet: [u8; 3],
    have: usize,
    buttons: u8,
}

static MOUSE: Mutex<Mouse> = Mutex::new(Mouse { packet: [0; 3], have: 0, buttons: 0 });

/// Turns on the aux port and puts the mouse in streaming mode. Machines without one just
/// time out on the acks, which costs a few milliseconds once.
pub fn init_mouse() {
    let ok = (|| {
        command(0xa8)?; // enable aux
        command(0x20)?; // read the controller config byte
        let config = read_data()?;
        command(0x60)?;
        // aux clock on, aux interrupt off: we poll
        write_data((config & !0x20) & !0x02)?;
        mouse_command(0xf6)?; // defaults
        mouse_command(0xf4) // start streaming
    })();
    if ok.is_some() {
        kprintln!("input: PS/2 mouse");
    }
}

fn wait_input_empty() -> Option<()> {
    for _ in 0..100_000 {
        if unsafe { Port::<u8>::new(STATUS).read() } & 2 == 0 {
            return Some(());
        }
        core::hint::spin_loop();
    }
    None
}

fn read_data() -> Option<u8> {
    for _ in 0..100_000 {
        if unsafe { Port::<u8>::new(STATUS).read() } & OUTPUT_FULL != 0 {
            return Some(unsafe { Port::new(DATA).read() });
        }
        core::hint::spin_loop();
    }
    None
}

fn command(c: u8) -> Option<()> {
    wait_input_empty()?;
    unsafe { Port::new(STATUS).write(c) };
    Some(())
}

fn write_data(b: u8) -> Option<()> {
    wait_input_empty()?;
    unsafe { Port::new(DATA).write(b) };
    Some(())
}

fn mouse_command(c: u8) -> Option<()> {
    command(0xd4)?;
    write_data(c)?;
    (read_data()? == 0xfa).then_some(())
}

fn mouse_byte(b: u8) {
    use super::input::{BTN_LEFT, EV_KEY, EV_REL, emit, sync};
    let mut m = MOUSE.lock();
    // the first byte always has bit 3 set, anything else means we lost sync
    if m.have == 0 && b & 0x08 == 0 {
        return;
    }
    let i = m.have;
    m.packet[i] = b;
    m.have += 1;
    if m.have < 3 {
        return;
    }
    m.have = 0;
    let [flags, dx, dy] = m.packet;
    if flags & 0xc0 != 0 {
        return; // overflow, the deltas are junk
    }
    let dx = i32::from(dx) - if flags & 0x10 != 0 { 256 } else { 0 };
    let dy = i32::from(dy) - if flags & 0x20 != 0 { 256 } else { 0 };
    if dx != 0 {
        emit(EV_REL, 0, dx);
    }
    if dy != 0 {
        emit(EV_REL, 1, -dy); // PS/2 y grows upwards
    }
    let buttons = flags & 7;
    // left, right, middle in packet order; evdev numbers them left, right, middle too
    for bit in 0..3 {
        if (buttons ^ m.buttons) & (1 << bit) != 0 {
            emit(EV_KEY, BTN_LEFT + bit, i32::from(buttons & (1 << bit) != 0));
        }
    }
    m.buttons = buttons;
    sync();
}

/// Linux key code for a set 1 scancode. Plain codes up to F12 are the same numbers, the E0
/// prefixed ones need a table.
fn evdev_code(code: u8, extended: bool) -> Option<u16> {
    if !extended {
        return (code <= 0x58).then_some(u16::from(code));
    }
    Some(match code {
        0x1c => 96,  // keypad enter
        0x1d => 97,  // right ctrl
        0x35 => 98,  // keypad slash
        0x38 => 100, // right alt
        0x47 => 102, // home
        0x48 => 103, // up
        0x49 => 104, // page up
        0x4b => 105, // left
        0x4d => 106, // right
        0x4f => 107, // end
        0x50 => 108, // down
        0x51 => 109, // page down
        0x52 => 110, // insert
        0x53 => 111, // delete
        0x5b => 125, // left meta
        _ => return None,
    })
}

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
            mouse_byte(code);
            continue;
        }
        if code == 0xe0 {
            st.extended = true;
            continue;
        }
        let extended = core::mem::take(&mut st.extended);
        let released = code & 0x80 != 0;
        let key = code & 0x7f;
        if super::input::grabbed() {
            if let Some(c) = evdev_code(key, extended) {
                super::input::emit(super::input::EV_KEY, c, i32::from(!released));
                super::input::sync();
            }
            continue;
        }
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
