//! Network cards. Each driver hands out frames as plain byte vectors; smoltcp sits on top in
//! crate::net and never sees which card it is.

mod e1000;
mod r8169;
mod virtio_net;

use alloc::boxed::Box;
use alloc::vec::Vec;

pub trait Nic: Send {
    fn kind(&self) -> &'static str;
    fn mac(&self) -> [u8; 6];
    /// The next received Ethernet frame, if any.
    fn receive(&mut self) -> Option<Vec<u8>>;
    /// Whether `send` would take a frame right now.
    fn can_send(&self) -> bool;
    fn send(&mut self, frame: &[u8]);
}

/// The first card that comes up: virtio first (VMs), then Intel, then Realtek.
pub fn probe() -> Option<Box<dyn Nic>> {
    virtio_net::probe().or_else(e1000::probe).or_else(r8169::probe)
}

/// Max Ethernet frame without FCS, plus room for a VLAN tag.
pub const FRAME_MAX: usize = 1518;
