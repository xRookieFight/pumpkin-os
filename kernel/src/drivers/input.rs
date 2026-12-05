//! /dev/input/event0: every keyboard and pointer merged into one evdev stream. The PS/2
//! keyboard and mouse feed it from kbd.rs, virtio keyboards and tablets from here. Absolute
//! pointers are scaled to screen pixels, so a reader never needs EVIOCGABS.
//!
//! While someone has the device open the PS/2 keyboard belongs to it, the console stops
//! seeing keystrokes. That's how the GUI takes the keyboard over.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use spin::Mutex;
use virtio_drivers::device::input::VirtIOInput;
use virtio_drivers::transport::DeviceType;
use virtio_drivers::transport::pci::PciTransport;

use super::virtio::{self, KernelHal};
use crate::fs::{FsResult, io_notify, io_wait};
use crate::linux::errno::Errno;

pub const EV_SYN: u16 = 0;
pub const EV_KEY: u16 = 1;
pub const EV_REL: u16 = 2;
pub const EV_ABS: u16 = 3;
pub const BTN_LEFT: u16 = 0x110;

const EVENT_SIZE: usize = 24;
/// About ten seconds of furious typing and mousing; past that the oldest go.
const QUEUE_MAX: usize = 4096;

static QUEUE: Mutex<VecDeque<[u8; EVENT_SIZE]>> = Mutex::new(VecDeque::new());
static READERS: AtomicUsize = AtomicUsize::new(0);
static GENERATION: AtomicU64 = AtomicU64::new(0);

struct Tablet {
    dev: VirtIOInput<KernelHal, PciTransport>,
    /// Axis maximum for x and y, 0 when the device has no absolute axes.
    max: [u32; 2],
}

// hmm, the virtqueues hold raw pointers; the devices only ever live behind DEVICES
unsafe impl Send for Tablet {}

static DEVICES: Mutex<Vec<Tablet>> = Mutex::new(Vec::new());

/// Sets up virtio input devices. Returns whether one of them is an absolute pointer.
pub fn init() -> bool {
    let mut devs = DEVICES.lock();
    for t in virtio::find_all(DeviceType::Input) {
        let Ok(mut dev) = VirtIOInput::<KernelHal, _>::new(t) else { continue };
        let name = dev.name().unwrap_or_default();
        let max = [0u8, 1].map(|axis| dev.abs_info(axis).map_or(0, |a| a.max));
        kprintln!("input: virtio {name}");
        devs.push(Tablet { dev, max });
    }
    devs.iter().any(|t| t.max[0] > 0)
}

pub fn grabbed() -> bool {
    READERS.load(Ordering::Relaxed) > 0
}

pub fn open() {
    READERS.fetch_add(1, Ordering::Relaxed);
}

pub fn close() {
    if READERS.fetch_sub(1, Ordering::Relaxed) == 1 {
        QUEUE.lock().clear();
    }
}

/// Queues one event. Nothing is lost for readers until `sync`, which also wakes them.
pub fn emit(kind: u16, code: u16, value: i32) {
    if !grabbed() {
        return;
    }
    let ns = crate::linux::time::now_ns(0);
    let mut e = [0u8; EVENT_SIZE];
    e[..8].copy_from_slice(&(ns / 1_000_000_000).to_le_bytes());
    e[8..16].copy_from_slice(&(ns % 1_000_000_000 / 1000).to_le_bytes());
    e[16..18].copy_from_slice(&kind.to_le_bytes());
    e[18..20].copy_from_slice(&code.to_le_bytes());
    e[20..24].copy_from_slice(&value.to_le_bytes());
    let mut q = QUEUE.lock();
    if q.len() >= QUEUE_MAX {
        q.pop_front();
    }
    q.push_back(e);
}

pub fn sync() {
    if !grabbed() {
        return;
    }
    emit(EV_SYN, 0, 0);
    GENERATION.fetch_add(1, Ordering::Relaxed);
    io_notify();
}

/// Drains the virtio input devices. Runs on the timer tick.
pub fn poll() {
    let Some((w, h)) = super::fb::size() else { return };
    let mut devs = DEVICES.lock();
    let mut any = false;
    for t in devs.iter_mut() {
        while let Some(ev) = t.dev.pop_pending_event() {
            let mut value = ev.value as i32;
            if ev.event_type == EV_ABS && ev.code < 2 && t.max[ev.code as usize] > 0 {
                let span = if ev.code == 0 { w } else { h } as u64;
                value = (u64::from(ev.value) * (span - 1) / u64::from(t.max[ev.code as usize])) as i32;
            }
            if ev.event_type == EV_SYN {
                any = true;
            }
            emit(ev.event_type, ev.code, value);
        }
    }
    drop(devs);
    if any {
        GENERATION.fetch_add(1, Ordering::Relaxed);
        io_notify();
    }
}

pub fn readable() -> bool {
    !QUEUE.lock().is_empty()
}

pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

/// Whole events only, as many as fit.
pub fn read(buf: &mut [u8], nonblock: bool) -> FsResult<usize> {
    if buf.len() < EVENT_SIZE {
        return Err(Errno::EINVAL);
    }
    loop {
        {
            let mut q = QUEUE.lock();
            if !q.is_empty() {
                let mut n = 0;
                while n + EVENT_SIZE <= buf.len() {
                    let Some(e) = q.pop_front() else { break };
                    buf[n..n + EVENT_SIZE].copy_from_slice(&e);
                    n += EVENT_SIZE;
                }
                return Ok(n);
            }
        }
        if nonblock {
            return Err(Errno::EAGAIN);
        }
        io_wait(None);
    }
}
