//! Just enough ACPI: find tables (SMP wants the MADT), and power off or reset the machine
//! through the FADT. Power off needs the \_S5 sleep type, which lives in AML inside the DSDT;
//! the usual trick of scanning for the `_S5_` name and decoding the package after it is enough
//! for every firmware we care about.

use alloc::vec::Vec;

use spin::Once;
use x86_64::instructions::port::Port;

use crate::mm::map_mmio;

struct Fadt {
    pm1a_cnt: u16,
    pm1b_cnt: u16,
    smi_cmd: u16,
    acpi_enable: u8,
    slp_typ: Option<(u16, u16)>,
    /// (address space, address, value): 0 is memory, 1 is I/O ports
    reset: Option<(u8, u64, u8)>,
}

static TABLES: Once<Vec<(u64, [u8; 4])>> = Once::new();
static FADT: Once<Fadt> = Once::new();

/// Copies `len` bytes of physical memory. ACPI tables can sit in memory the HHDM doesn't cover,
/// so they're mapped on demand (uncached, but they're tiny and read once).
fn read_phys(phys: u64, len: usize) -> Vec<u8> {
    let p = map_mmio(phys, len as u64);
    let mut out = alloc::vec![0u8; len];
    for (i, b) in out.iter_mut().enumerate() {
        *b = unsafe { p.add(i).read_volatile() };
    }
    out
}

fn table_len(phys: u64) -> usize {
    let h = read_phys(phys, 8);
    u32::from_le_bytes(h[4..8].try_into().unwrap()) as usize
}

fn u32_at(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(d[o..o + 4].try_into().unwrap())
}
fn u64_at(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(d[o..o + 8].try_into().unwrap())
}

/// `rsdp` is whatever Limine handed us; with base revision 3 it's a physical address.
pub fn init(rsdp: Option<u64>) {
    let Some(rsdp) = rsdp else {
        kprintln!("acpi: no RSDP, power off and SMP are unavailable");
        return;
    };
    let rsdp = if rsdp >= crate::mm::hhdm() { rsdp - crate::mm::hhdm() } else { rsdp };
    let r = read_phys(rsdp, 36);
    if &r[..8] != b"RSD PTR " {
        kprintln!("acpi: bad RSDP signature");
        return;
    }
    let (root, wide) = if r[15] >= 2 && u64_at(&r, 24) != 0 { (u64_at(&r, 24), true) } else { (u64_at(&r, 16) & 0xffff_ffff, false) };
    let root_tbl = read_phys(root, table_len(root));
    let step = if wide { 8 } else { 4 };
    let mut tables = Vec::new();
    for off in (36..root_tbl.len()).step_by(step) {
        let addr = if wide { u64_at(&root_tbl, off) } else { u64::from(u32_at(&root_tbl, off)) };
        let sig: [u8; 4] = read_phys(addr, 4).try_into().unwrap();
        tables.push((addr, sig));
    }
    TABLES.call_once(|| tables);

    if let Some(facp) = table(b"FACP") {
        let f = read_phys(facp, table_len(facp));
        let dsdt = if f.len() >= 148 && u64_at(&f, 140) != 0 { u64_at(&f, 140) } else { u64::from(u32_at(&f, 40)) };
        let flags = if f.len() >= 116 { u32_at(&f, 112) } else { 0 };
        let reset = (f.len() >= 129 && flags & (1 << 10) != 0).then(|| (f[116], u64_at(&f, 120), f[128]));
        let slp_typ = s5(&read_phys(dsdt, table_len(dsdt)));
        if slp_typ.is_none() {
            kprintln!("acpi: no \\_S5 in the DSDT, can't power off");
        }
        FADT.call_once(|| Fadt {
            pm1a_cnt: u32_at(&f, 64) as u16,
            pm1b_cnt: u32_at(&f, 68) as u16,
            smi_cmd: u32_at(&f, 48) as u16,
            acpi_enable: f[52],
            slp_typ,
            reset,
        });
    }
    let names: Vec<&str> = TABLES.get().unwrap().iter().map(|(_, s)| core::str::from_utf8(s).unwrap_or("?")).collect();
    kprintln!("acpi: tables {}", names.join(" "));
}

/// Physical address of the first table with this signature.
pub fn table(sig: &[u8; 4]) -> Option<u64> {
    TABLES.get()?.iter().find(|(_, s)| s == sig).map(|(a, _)| *a)
}

/// SLP_TYPa and SLP_TYPb from `Name(_S5, Package() { a, b, ... })`.
fn s5(dsdt: &[u8]) -> Option<(u16, u16)> {
    let at = dsdt.windows(4).position(|w| w == b"_S5_")?;
    let mut i = at + 4;
    // the name has to be a real NameOp target, not part of some other identifier
    if *dsdt.get(i)? != 0x12 {
        return None;
    }
    i += 1;
    // PkgLength: top two bits of the lead byte say how many more length bytes follow
    i += 1 + ((dsdt[i] >> 6) as usize);
    i += 1; // NumElements
    let element = |i: &mut usize| -> Option<u16> {
        let b = *dsdt.get(*i)?;
        *i += 1;
        Some(match b {
            0x0a => {
                // BytePrefix
                let v = *dsdt.get(*i)?;
                *i += 1;
                u16::from(v)
            }
            0x00 => 0,
            0x01 => 1,
            0xff => 0xff,
            v => u16::from(v),
        })
    };
    let a = element(&mut i)?;
    let b = element(&mut i)?;
    Some((a, b))
}

pub fn power_off() -> ! {
    if let Some(f) = FADT.get()
        && let Some((a, b)) = f.slp_typ
    {
        unsafe {
            // firmware that boots in legacy mode wants ACPI switched on first
            if f.smi_cmd != 0 && f.acpi_enable != 0 && Port::<u16>::new(f.pm1a_cnt).read() & 1 == 0 {
                Port::<u8>::new(f.smi_cmd).write(f.acpi_enable);
                for _ in 0..1_000_000 {
                    if Port::<u16>::new(f.pm1a_cnt).read() & 1 != 0 {
                        break;
                    }
                    core::hint::spin_loop();
                }
            }
            const SLP_EN: u16 = 1 << 13;
            Port::<u16>::new(f.pm1a_cnt).write((a << 10) | SLP_EN);
            if f.pm1b_cnt != 0 {
                Port::<u16>::new(f.pm1b_cnt).write((b << 10) | SLP_EN);
            }
        }
    }
    kprintln!("acpi: power off didn't take, halting");
    halt_forever()
}

pub fn reboot() -> ! {
    if let Some((space, addr, value)) = FADT.get().and_then(|f| f.reset) {
        match space {
            1 => unsafe { Port::<u8>::new(addr as u16).write(value) },
            0 => unsafe { map_mmio(addr, 1).write_volatile(value) },
            _ => {}
        }
    }
    // the old way: pulse the CPU reset line through the keyboard controller
    unsafe { Port::<u8>::new(0x64).write(0xfe) };
    kprintln!("acpi: reset didn't take, halting");
    halt_forever()
}

fn halt_forever() -> ! {
    loop {
        x86_64::instructions::interrupts::disable();
        x86_64::instructions::hlt();
    }
}
