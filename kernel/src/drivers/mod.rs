pub mod acpi;
pub mod block;
pub mod fb;
pub mod input;
pub mod kbd;
pub mod nic;
pub mod pci;
#[cfg(feature = "selftest")]
pub mod qemu;
pub mod serial;
pub mod tty;
pub mod virtio;
pub mod xhci;

/// Spins until `done` says yes or `ms` milliseconds pass. Returns whether it got there. Device
/// waits are bounded by time rather than a loop count since every register read is a VM exit
/// under KVM, and how long a million of those takes depends on the host.
pub fn wait_until(ms: u64, mut done: impl FnMut() -> bool) -> bool {
    let deadline = crate::arch::apic::monotonic_ns() + ms * 1_000_000;
    loop {
        if done() {
            return true;
        }
        if crate::arch::apic::monotonic_ns() > deadline {
            return done();
        }
        core::hint::spin_loop();
    }
}
