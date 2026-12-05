//! Legacy 8259 PICs. We only use the APIC, but the PICs still need remapping away from the
//! exception vectors and masking, otherwise a stray IRQ lands on vector 8 and looks like a
//! double fault.

use x86_64::instructions::port::Port;

pub fn disable() {
    unsafe {
        let mut cmd1 = Port::<u8>::new(0x20);
        let mut data1 = Port::<u8>::new(0x21);
        let mut cmd2 = Port::<u8>::new(0xa0);
        let mut data2 = Port::<u8>::new(0xa1);

        cmd1.write(0x11);
        cmd2.write(0x11);
        data1.write(0xe0); // park them on 0xe0..0xef, out of everyone's way
        data2.write(0xe8);
        data1.write(4);
        data2.write(2);
        data1.write(0x01);
        data2.write(0x01);
        data1.write(0xff);
        data2.write(0xff);
    }
}
