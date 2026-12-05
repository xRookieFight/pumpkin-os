//! PCI configuration space through the legacy 0xcf8/0xcfc ports. Works on every PC and QEMU
//! machine without reading ACPI for the ECAM base, and we only touch config space at boot.

use virtio_drivers::transport::pci::bus::{ConfigurationAccess, DeviceFunction, PciRoot};
use x86_64::instructions::port::Port;

pub struct PortCam;

impl ConfigurationAccess for PortCam {
    fn read_word(&self, df: DeviceFunction, reg: u8) -> u32 {
        unsafe {
            Port::<u32>::new(0xcf8).write(address(df, reg));
            Port::<u32>::new(0xcfc).read()
        }
    }

    fn write_word(&mut self, df: DeviceFunction, reg: u8, data: u32) {
        unsafe {
            Port::<u32>::new(0xcf8).write(address(df, reg));
            Port::<u32>::new(0xcfc).write(data);
        }
    }

    unsafe fn unsafe_clone(&self) -> Self {
        PortCam
    }
}

fn address(df: DeviceFunction, reg: u8) -> u32 {
    0x8000_0000
        | (df.bus as u32) << 16
        | (df.device as u32) << 11
        | (df.function as u32) << 8
        | (reg as u32 & 0xfc)
}

pub fn root() -> PciRoot<PortCam> {
    PciRoot::new(PortCam)
}
