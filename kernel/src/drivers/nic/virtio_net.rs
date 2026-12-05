//! virtio-net, through virtio-drivers.

use alloc::boxed::Box;
use alloc::vec::Vec;

use virtio_drivers::device::net::VirtIONet;
use virtio_drivers::transport::DeviceType;
use virtio_drivers::transport::pci::PciTransport;

use super::Nic;
use crate::drivers::virtio::{self, KernelHal};

const QUEUE_SIZE: usize = 64;
const RX_BUF_LEN: usize = 2048;

struct Card(VirtIONet<KernelHal, PciTransport, QUEUE_SIZE>);

// hmm, the queues hold raw pointers; the card only ever lives behind the NET lock
unsafe impl Send for Card {}

pub fn probe() -> Option<Box<dyn Nic>> {
    let t = virtio::find(DeviceType::Network)?;
    match VirtIONet::new(t, RX_BUF_LEN) {
        Ok(n) => Some(Box::new(Card(n))),
        Err(e) => {
            kprintln!("virtio-net: init failed: {e:?}");
            None
        }
    }
}

impl Nic for Card {
    fn kind(&self) -> &'static str {
        "virtio-net"
    }

    fn mac(&self) -> [u8; 6] {
        self.0.mac_address()
    }

    fn receive(&mut self) -> Option<Vec<u8>> {
        if !self.0.can_recv() {
            return None;
        }
        let buf = self.0.receive().ok()?;
        let packet = buf.packet().to_vec();
        // hand the buffer straight back to the card, we keep our own copy
        let _ = self.0.recycle_rx_buffer(buf);
        Some(packet)
    }

    fn can_send(&self) -> bool {
        self.0.can_send()
    }

    fn send(&mut self, frame: &[u8]) {
        let mut buf = self.0.new_tx_buffer(frame.len());
        buf.packet_mut().copy_from_slice(frame);
        if let Err(e) = self.0.send(buf) {
            kprintln!("virtio-net: send failed: {e:?}");
        }
    }
}
