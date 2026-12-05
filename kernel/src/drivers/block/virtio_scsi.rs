//! virtio-scsi, the default disk controller on Proxmox and several clouds. virtio-drivers has no
//! driver for it, so this speaks the protocol itself on top of the crate's transport and queues:
//! SCSI commands go on the first request queue, one at a time, polled.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use spin::Mutex;
use virtio_drivers::queue::VirtQueue;
use virtio_drivers::transport::pci::PciTransport;
use virtio_drivers::transport::{DeviceType, Transport};

use super::{BlockDevice, IoError, label};
use crate::drivers::virtio::{self, KernelHal};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Features: u64 {
        const VERSION_1 = 1 << 32;
    }
}

const CONTROL_QUEUE: u16 = 0;
const EVENT_QUEUE: u16 = 1;
const REQUEST_QUEUE: u16 = 2;
const QUEUE_SIZE: usize = 16;
const CDB_SIZE: usize = 32;
const SENSE_SIZE: usize = 96;

// config space offsets
const CFG_MAX_TARGET: usize = 30;

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Request {
    lun: [u8; 8],
    tag: u64,
    task_attr: u8,
    prio: u8,
    crn: u8,
    cdb: [u8; CDB_SIZE],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Response {
    sense_len: u32,
    residual: u32,
    status_qualifier: u16,
    status: u8,
    response: u8,
    sense: [u8; SENSE_SIZE],
}

const GOOD: u8 = 0;
const CHECK_CONDITION: u8 = 2;

struct Host {
    transport: PciTransport,
    requests: VirtQueue<KernelHal, QUEUE_SIZE>,
    // never used, but the device expects the control and event queues to exist
    _control: VirtQueue<KernelHal, QUEUE_SIZE>,
    _events: VirtQueue<KernelHal, QUEUE_SIZE>,
}

// hmm, the queues hold raw pointers; a host is only ever used behind its mutex
unsafe impl Send for Host {}

enum Data<'a> {
    None,
    In(&'a mut [u8]),
    Out(&'a [u8]),
}

impl Host {
    /// Runs one command. Retries a few times on CHECK CONDITION, which is how a device reports
    /// "unit attention" after reset before it does any real work.
    fn command(&mut self, target: u8, lun: u16, cdb: &[u8], mut data: Data) -> Result<(), IoError> {
        // on the heap, not the stack: the device DMAs these and only HHDM memory translates
        // to a physical address by subtraction
        let mut req = Box::new(Request {
            lun: [1, target, 0x40 | (lun >> 8) as u8, lun as u8, 0, 0, 0, 0],
            tag: 0,
            task_attr: 0,
            prio: 0,
            crn: 0,
            cdb: [0; CDB_SIZE],
        });
        req.cdb[..cdb.len()].copy_from_slice(cdb);
        let req_bytes = unsafe { core::slice::from_raw_parts(&*req as *const _ as *const u8, size_of::<Request>()) };
        for _ in 0..4 {
            let mut resp = Box::new(Response { sense_len: 0, residual: 0, status_qualifier: 0, status: 0xff, response: 0xff, sense: [0; SENSE_SIZE] });
            let resp_bytes = unsafe { core::slice::from_raw_parts_mut(&mut *resp as *mut _ as *mut u8, size_of::<Response>()) };
            let r = match &mut data {
                Data::None => self.requests.add_notify_wait_pop(&[req_bytes], &mut [resp_bytes], &mut self.transport),
                Data::In(buf) => self.requests.add_notify_wait_pop(&[req_bytes], &mut [resp_bytes, &mut **buf], &mut self.transport),
                Data::Out(buf) => self.requests.add_notify_wait_pop(&[req_bytes, &**buf], &mut [resp_bytes], &mut self.transport),
            };
            r.map_err(|_| IoError)?;
            // response is the transport level result, status the SCSI one
            match (resp.response, resp.status) {
                (0, GOOD) => return Ok(()),
                (0, CHECK_CONDITION) => continue,
                _ => return Err(IoError),
            }
        }
        Err(IoError)
    }
}

struct Disk {
    name: String,
    host: Arc<Mutex<Host>>,
    target: u8,
    block_size: usize,
    blocks: u64,
}

pub fn probe() -> Vec<Box<dyn BlockDevice>> {
    let mut out: Vec<Box<dyn BlockDevice>> = Vec::new();
    for mut t in virtio::find_all(DeviceType::ScsiHost) {
        let features = t.begin_init(Features::VERSION_1);
        let queues = (
            VirtQueue::new(&mut t, CONTROL_QUEUE, false, false),
            VirtQueue::new(&mut t, EVENT_QUEUE, false, false),
            VirtQueue::new(&mut t, REQUEST_QUEUE, false, false),
        );
        let (Ok(control), Ok(events), Ok(requests)) = queues else {
            kprintln!("virtio-scsi: queue setup failed");
            continue;
        };
        let max_target = t.read_config_space::<u16>(CFG_MAX_TARGET).unwrap_or(0).min(15) as u8;
        t.finish_init();
        let _ = features;
        let host = Arc::new(Mutex::new(Host { transport: t, requests, _control: control, _events: events }));
        for target in 0..=max_target {
            if let Some(d) = disk_at(&host, target, out.len()) {
                out.push(Box::new(d));
            }
        }
    }
    out
}

/// LUN 0 of `target`, if it's a disk that answers READ CAPACITY.
fn disk_at(host: &Arc<Mutex<Host>>, target: u8, n: usize) -> Option<Disk> {
    let mut h = host.lock();
    let mut inquiry = alloc::vec![0u8; 36];
    h.command(target, 0, &[0x12, 0, 0, 0, 36, 0], Data::In(&mut inquiry)).ok()?;
    // peripheral qualifier 0 (connected) and device type 0 (direct access block device)
    if inquiry[0] != 0 {
        return None;
    }
    let _ = h.command(target, 0, &[0, 0, 0, 0, 0, 0], Data::None); // TEST UNIT READY
    let mut cap = alloc::vec![0u8; 32];
    // READ CAPACITY(16)
    h.command(target, 0, &[0x9e, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 32, 0, 0], Data::In(&mut cap)).ok()?;
    let last = u64::from_be_bytes(cap[..8].try_into().unwrap());
    let block_size = u32::from_be_bytes(cap[8..12].try_into().unwrap()) as usize;
    if block_size == 0 || 4096 % block_size != 0 {
        return None;
    }
    drop(h);
    Some(Disk { name: label("sd", n), host: host.clone(), target, block_size, blocks: last + 1 })
}

fn rw16(op: u8, block: u64, count: u32) -> [u8; 16] {
    let mut cdb = [0u8; 16];
    cdb[0] = op;
    cdb[2..10].copy_from_slice(&block.to_be_bytes());
    cdb[10..14].copy_from_slice(&count.to_be_bytes());
    cdb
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
        let count = (buf.len() / self.block_size) as u32;
        self.host.lock().command(self.target, 0, &rw16(0x88, block, count), Data::In(buf))
    }

    fn write(&mut self, block: u64, buf: &[u8]) -> Result<(), IoError> {
        let count = (buf.len() / self.block_size) as u32;
        self.host.lock().command(self.target, 0, &rw16(0x8a, block, count), Data::Out(buf))
    }

    fn flush(&mut self) -> Result<(), IoError> {
        // SYNCHRONIZE CACHE(10), whole disk
        self.host.lock().command(self.target, 0, &[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], Data::None)
    }
}
