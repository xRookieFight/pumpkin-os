//! /dev/input/event0 to Slint window events. The kernel merges every keyboard and pointer into
//! that one device and already scales absolute pointers to screen pixels.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;

use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{LogicalPosition, SharedString};

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const REL_WHEEL: u16 = 8;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;

const KEY_LEFTSHIFT: u16 = 42;
const KEY_RIGHTSHIFT: u16 = 54;
const KEY_LEFTCTRL: u16 = 29;
const KEY_RIGHTCTRL: u16 = 97;
const KEY_CAPSLOCK: u16 = 58;

// US layout by key code, same table the kernel console uses
const PLAIN: &[u8; 58] = b"\0\x1b1234567890-=\x08\tqwertyuiop[]\n\0asdfghjkl;'`\0\\zxcvbnm,./\0*\0 ";
const SHIFTED: &[u8; 58] = b"\0\x1b!@#$%^&*()_+\x08\tQWERTYUIOP{}\n\0ASDFGHJKL:\"~\0|ZXCVBNM<>?\0*\0 ";

pub struct Input {
    file: File,
    shift: bool,
    ctrl: bool,
    caps: bool,
    pub x: f32,
    pub y: f32,
    moved: bool,
    width: f32,
    height: f32,
    /// Whether anything has ever pointed, so the cursor stays hidden on keyboard only boxes.
    pub has_pointer: bool,
}

impl Input {
    pub fn open(path: &str, width: usize, height: usize) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
        Ok(Self {
            file,
            shift: false,
            ctrl: false,
            caps: false,
            x: width as f32 / 2.0,
            y: height as f32 / 2.0,
            moved: false,
            width: width as f32,
            height: height as f32,
            has_pointer: false,
        })
    }

    pub fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    /// Everything queued right now, turned into window events.
    pub fn drain(&mut self) -> Vec<WindowEvent> {
        let mut out = Vec::new();
        let mut buf = [0u8; 24 * 64];
        loop {
            let n = match self.file.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            for e in buf[..n].chunks_exact(24) {
                let kind = u16::from_le_bytes([e[16], e[17]]);
                let code = u16::from_le_bytes([e[18], e[19]]);
                let value = i32::from_le_bytes([e[20], e[21], e[22], e[23]]);
                self.event(kind, code, value, &mut out);
            }
        }
        out
    }

    fn position(&self) -> LogicalPosition {
        LogicalPosition::new(self.x, self.y)
    }

    fn event(&mut self, kind: u16, code: u16, value: i32, out: &mut Vec<WindowEvent>) {
        match (kind, code) {
            (EV_ABS, 0) => self.set_pointer(value as f32, self.y),
            (EV_ABS, 1) => self.set_pointer(self.x, value as f32),
            (EV_REL, 0) => self.set_pointer(self.x + value as f32, self.y),
            (EV_REL, 1) => self.set_pointer(self.x, self.y + value as f32),
            (EV_REL, REL_WHEEL) => {
                out.push(WindowEvent::PointerScrolled { position: self.position(), delta_x: 0.0, delta_y: value as f32 * 40.0 })
            }
            (EV_SYN, _) if self.moved => {
                self.moved = false;
                out.push(WindowEvent::PointerMoved { position: self.position() });
            }
            (EV_KEY, BTN_LEFT | BTN_RIGHT | BTN_MIDDLE) => {
                let button = match code {
                    BTN_LEFT => PointerEventButton::Left,
                    BTN_RIGHT => PointerEventButton::Right,
                    _ => PointerEventButton::Middle,
                };
                let position = self.position();
                out.push(if value != 0 {
                    WindowEvent::PointerPressed { position, button }
                } else {
                    WindowEvent::PointerReleased { position, button }
                });
            }
            (EV_KEY, _) => self.key(code, value, out),
            _ => {}
        }
    }

    fn set_pointer(&mut self, x: f32, y: f32) {
        self.x = x.clamp(0.0, self.width - 1.0);
        self.y = y.clamp(0.0, self.height - 1.0);
        self.moved = true;
        self.has_pointer = true;
    }

    fn key(&mut self, code: u16, value: i32, out: &mut Vec<WindowEvent>) {
        let down = value != 0; // 2 is autorepeat, still a press
        match code {
            KEY_LEFTSHIFT | KEY_RIGHTSHIFT => self.shift = down,
            KEY_LEFTCTRL | KEY_RIGHTCTRL => self.ctrl = down,
            KEY_CAPSLOCK if value == 1 => self.caps = !self.caps,
            _ => {}
        }
        let Some(text) = self.text_for(code) else { return };
        out.push(if down { WindowEvent::KeyPressed { text } } else { WindowEvent::KeyReleased { text } });
    }

    fn text_for(&self, code: u16) -> Option<SharedString> {
        let special = match code {
            1 => Some(Key::Escape),
            14 => Some(Key::Backspace),
            15 => Some(Key::Tab),
            28 | 96 => Some(Key::Return),
            KEY_LEFTSHIFT => Some(Key::Shift),
            KEY_RIGHTSHIFT => Some(Key::ShiftR),
            KEY_LEFTCTRL => Some(Key::Control),
            KEY_RIGHTCTRL => Some(Key::ControlR),
            102 => Some(Key::Home),
            103 => Some(Key::UpArrow),
            104 => Some(Key::PageUp),
            105 => Some(Key::LeftArrow),
            106 => Some(Key::RightArrow),
            107 => Some(Key::End),
            108 => Some(Key::DownArrow),
            109 => Some(Key::PageDown),
            111 => Some(Key::Delete),
            _ => None,
        };
        if let Some(k) = special {
            return Some(k.into());
        }
        let plain = *PLAIN.get(code as usize)?;
        if plain == 0 {
            return None;
        }
        let mut c = if self.shift { SHIFTED[code as usize] } else { plain };
        if self.caps && c.is_ascii_alphabetic() {
            c ^= 0x20;
        }
        // ctrl+a and friends: Slint wants the letter, it checks the modifier itself
        if self.ctrl {
            c = c.to_ascii_lowercase();
        }
        Some(SharedString::from((c as char).to_string()))
    }
}
