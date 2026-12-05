//! PCI configuration space through the legacy 0xcf8/0xcfc ports. Works on every PC and QEMU
//! machine without reading ACPI for the ECAM base, and we only touch config space at boot.

use virtio_drivers::transport::pci::bus::{BarInfo, Command, ConfigurationAccess, DeviceFunction, DeviceFunctionInfo, PciRoot};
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

/// Every device function on every bus.
pub fn devices() -> alloc::vec::Vec<(DeviceFunction, DeviceFunctionInfo)> {
    let root = root();
    (0..=255u8).flat_map(|bus| root.enumerate_bus(bus).collect::<alloc::vec::Vec<_>>()).collect()
}

/// Devices with this class and subclass (and programming interface, when given).
pub fn find_class(class: u8, subclass: u8, prog_if: Option<u8>) -> alloc::vec::Vec<DeviceFunction> {
    devices()
        .into_iter()
        .filter(|(_, i)| i.class == class && i.subclass == subclass && prog_if.is_none_or(|p| p == i.prog_if))
        .map(|(df, _)| df)
        .collect()
}

/// Turns on memory and I/O decoding plus DMA, which every driver that talks to the device wants.
pub fn enable(df: DeviceFunction) {
    root().set_command(df, Command::IO_SPACE | Command::MEMORY_SPACE | Command::BUS_MASTER);
}

/// Physical address and size of a memory BAR.
pub fn memory_bar(df: DeviceFunction, index: u8) -> Option<(u64, u64)> {
    match root().bar_info(df, index).ok()?? {
        BarInfo::Memory { address, size, .. } if address != 0 => Some((address, size)),
        _ => None,
    }
}
