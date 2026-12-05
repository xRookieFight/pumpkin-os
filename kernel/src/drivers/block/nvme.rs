//! NVMe: one admin queue pair, one I/O queue pair, polled, namespace 1 only. Commands carry a
//! single PRP since every transfer fits in one page.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};

use super::{BlockDevice, DmaPages, IoError, label, phys_of};
use crate::drivers::pci;
use crate::mm::map_mmio;

const CAP: usize = 0x00;
const CC: usize = 0x14;
const CSTS: usize = 0x1c;
const AQA: usize = 0x24;
const ASQ: usize = 0x28;
const ACQ: usize = 0x30;

/// Entries per queue. One page of 64 byte submissions or 16 byte completions holds this many.
const DEPTH: u16 = 64;

struct Queue {
    sq: DmaPages,
    cq: DmaPages,
    id: u16,
    tail: u16,
    head: u16,
    phase: bool,
    cid: u16,
}

impl Queue {
    fn new(id: u16) -> Option<Self> {
        Some(Self { sq: DmaPages::new(1)?, cq: DmaPages::new(1)?, id, tail: 0, head: 0, phase: true, cid: 0 })
    }
}

struct Controller {
    regs: *mut u8,
    doorbell_stride: usize,
    admin: Queue,
    io: Queue,
}

struct Disk {
    name: String,
    ctl: Controller,
    nsid: u32,
    block_size: usize,
    blocks: u64,
}

// hmm, raw MMIO pointer; a disk is only ever used behind the FAT lock
unsafe impl Send for Disk {}

#[derive(Default, Clone, Copy)]
struct Command {
    opcode: u8,
    nsid: u32,
    prp1: u64,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
}

impl Controller {
    fn reg32(&self, off: usize) -> u32 {
        unsafe { read_volatile(self.regs.add(off) as *const u32) }
    }
    fn set32(&self, off: usize, v: u32) {
        unsafe { write_volatile(self.regs.add(off) as *mut u32, v) }
    }
    fn set64(&self, off: usize, v: u64) {
        // two halves, low first; some controllers don't take 64 bit stores
        self.set32(off, v as u32);
        self.set32(off + 4, (v >> 32) as u32);
    }

    fn doorbell(&self, qid: u16, completion: bool, value: u16) {
        let index = 2 * qid as usize + completion as usize;
        self.set32(0x1000 + index * self.doorbell_stride, u32::from(value));
    }

    /// Submits on `admin` or the I/O queue and polls for the completion. Returns the status.
    fn run(&mut self, admin: bool, cmd: Command) -> Result<u32, IoError> {
        let q = if admin { &mut self.admin } else { &mut self.io };
        q.cid = q.cid.wrapping_add(1);
        let mut entry = [0u32; 16];
        entry[0] = u32::from(cmd.opcode) | u32::from(q.cid) << 16;
        entry[1] = cmd.nsid;
        entry[6] = cmd.prp1 as u32;
        entry[7] = (cmd.prp1 >> 32) as u32;
        entry[10] = cmd.cdw10;
        entry[11] = cmd.cdw11;
        entry[12] = cmd.cdw12;
        let slot: *mut [u32; 16] = q.sq.ptr(q.tail as usize * 64);
        unsafe { write_volatile(slot, entry) };
        q.tail = (q.tail + 1) % DEPTH;
        let (id, tail) = (q.id, q.tail);
        self.doorbell(id, false, tail);

        let q = if admin { &mut self.admin } else { &mut self.io };
        let done: *mut [u32; 4] = q.cq.ptr(q.head as usize * 16);
        let mut spins: u64 = 0;
        let status = loop {
            let c = unsafe { read_volatile(done) };
            if (c[3] >> 16) & 1 == q.phase as u32 {
                break c[3] >> 17;
            }
            spins += 1;
            if spins > 2_000_000_000 {
                kprintln!("nvme: command {:#x} timed out", cmd.opcode);
                return Err(IoError);
            }
            core::hint::spin_loop();
        };
        q.head = (q.head + 1) % DEPTH;
        if q.head == 0 {
            q.phase = !q.phase;
        }
        let (id, head) = (q.id, q.head);
        self.doorbell(id, true, head);
        if status != 0 {
            return Err(IoError);
        }
        Ok(status)
    }
}

pub fn probe() -> Vec<Box<dyn BlockDevice>> {
    let mut out: Vec<Box<dyn BlockDevice>> = Vec::new();
    for df in pci::find_class(0x01, 0x08, Some(0x02)) {
        pci::enable(df);
        let Some((bar, size)) = pci::memory_bar(df, 0) else { continue };
        match init(map_mmio(bar, size.max(0x2000)), out.len()) {
            Some(d) => out.push(Box::new(d)),
            None => kprintln!("nvme: controller at {df} didn't come up"),
        }
    }
    out
}

fn init(regs: *mut u8, n: usize) -> Option<Disk> {
    let cap = unsafe { read_volatile(regs.add(CAP) as *const u64) };
    let doorbell_stride = 4 << ((cap >> 32) & 0xf);
    // CAP.TO is in 500 ms units; we just spin a generous number of times scaled by it
    let timeout = ((cap >> 24) & 0xff).max(1) * 50_000_000;
    let mut ctl = Controller { regs, doorbell_stride, admin: Queue::new(0)?, io: Queue::new(1)? };

    let wait_ready = |ctl: &Controller, ready: bool| {
        for _ in 0..timeout {
            if (ctl.reg32(CSTS) & 1 != 0) == ready {
                return true;
            }
            core::hint::spin_loop();
        }
        false
    };
    ctl.set32(CC, 0);
    if !wait_ready(&ctl, false) {
        return None;
    }
    let depth = u32::from(DEPTH - 1);
    ctl.set32(AQA, depth << 16 | depth);
    ctl.set64(ASQ, ctl.admin.sq.phys);
    ctl.set64(ACQ, ctl.admin.cq.phys);
    // enable, 64 byte submissions (2^6), 16 byte completions (2^4), 4 KiB pages, NVM command set
    ctl.set32(CC, 1 | 6 << 16 | 4 << 20);
    if !wait_ready(&ctl, true) {
        return None;
    }

    // I/O completion queue then submission queue, physically contiguous, no interrupts
    let qid = u32::from(ctl.io.id);
    let cq = ctl.io.cq.phys;
    let sq = ctl.io.sq.phys;
    ctl.run(true, Command { opcode: 0x05, prp1: cq, cdw10: depth << 16 | qid, cdw11: 1, ..Default::default() }).ok()?;
    ctl.run(true, Command { opcode: 0x01, prp1: sq, cdw10: depth << 16 | qid, cdw11: qid << 16 | 1, ..Default::default() }).ok()?;

    // identify namespace 1: size and the active LBA format
    let id = DmaPages::new(1)?;
    ctl.run(true, Command { opcode: 0x06, nsid: 1, prp1: id.phys, cdw10: 0, ..Default::default() }).ok()?;
    let b = id.bytes();
    let blocks = u64::from_le_bytes(b[..8].try_into().unwrap());
    let format = (b[26] & 0xf) as usize;
    let lbads = b[128 + format * 4 + 2];
    let block_size = 1usize << lbads;
    if blocks == 0 || block_size > 4096 || block_size < 512 {
        return None;
    }
    Some(Disk { name: label("nvme", n), ctl, nsid: 1, block_size, blocks })
}

impl Disk {
    fn rw(&mut self, opcode: u8, block: u64, phys: u64, len: usize) -> Result<(), IoError> {
        let count = (len / self.block_size) as u32;
        if count == 0 {
            return Ok(());
        }
        let cmd = Command {
            opcode,
            nsid: self.nsid,
            prp1: phys,
            cdw10: block as u32,
            cdw11: (block >> 32) as u32,
            cdw12: count - 1,
        };
        self.ctl.run(false, cmd).map(|_| ())
    }
}

impl BlockDevice for Disk {
    fn name(&self) -> &str {
        &self.name
    }

    fn block_size(&self) -> usize {
        self.block_size
    }

    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn read(&mut self, block: u64, buf: &mut [u8]) -> Result<(), IoError> {
        self.rw(0x02, block, phys_of(buf.as_ptr()), buf.len())
    }

    fn write(&mut self, block: u64, buf: &[u8]) -> Result<(), IoError> {
        self.rw(0x01, block, phys_of(buf.as_ptr()), buf.len())
    }

    fn flush(&mut self) -> Result<(), IoError> {
        let nsid = self.nsid;
        self.ctl.run(false, Command { opcode: 0x00, nsid, ..Default::default() }).map(|_| ())
    }
}
