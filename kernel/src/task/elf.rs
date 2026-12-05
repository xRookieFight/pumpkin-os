//! Just enough ELF to load a static (optionally PIE) x86_64 executable.

pub struct Elf<'a> {
    data: &'a [u8],
    pub entry: u64,
    pub phoff: u64,
    pub phnum: u16,
    pub is_pie: bool,
}

pub struct Segment {
    pub vaddr: u64,
    pub offset: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub flags: u32,
}

pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;
pub const PF_R: u32 = 4;

const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PHENT: usize = 56;

impl<'a> Elf<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self, &'static str> {
        if data.len() < 64 || &data[..4] != b"\x7fELF" {
            return Err("not an ELF file");
        }
        if data[4] != 2 || data[5] != 1 {
            return Err("not a 64 bit little endian ELF");
        }
        let e_type = u16_at(data, 16);
        if u16_at(data, 18) != 62 {
            return Err("not an x86_64 ELF");
        }
        let is_pie = match e_type {
            2 => false,
            3 => true,
            _ => return Err("not an executable"),
        };
        if u16_at(data, 54) as usize != PHENT {
            return Err("unexpected program header size");
        }
        let elf = Self {
            data,
            entry: u64_at(data, 24),
            phoff: u64_at(data, 32),
            phnum: u16_at(data, 56),
            is_pie,
        };
        let end = elf.phoff as usize + elf.phnum as usize * PHENT;
        if end > data.len() {
            return Err("program headers out of bounds");
        }
        if elf.headers().any(|(t, _)| t == PT_INTERP) {
            return Err("dynamically linked, only static binaries are supported");
        }
        Ok(elf)
    }

    pub fn segments(&self) -> impl Iterator<Item = Segment> + '_ {
        self.headers().filter(|(t, _)| *t == PT_LOAD).map(|(_, s)| s)
    }

    /// How many bytes from the start of the file `parse` needs to see: the ELF header plus the
    /// program headers. Only valid on a buffer that already holds the 64 byte ELF header.
    pub fn header_len(head: &[u8]) -> Option<usize> {
        if head.len() < 64 {
            return None;
        }
        let phoff = u64_at(head, 32) as usize;
        let phnum = u16_at(head, 56) as usize;
        phoff.checked_add(phnum * PHENT)
    }

    fn headers(&self) -> impl Iterator<Item = (u32, Segment)> + '_ {
        (0..self.phnum as usize).map(move |i| {
            let h = self.phoff as usize + i * PHENT;
            let d = self.data;
            (
                u32_at(d, h),
                Segment {
                    flags: u32_at(d, h + 4),
                    offset: u64_at(d, h + 8),
                    vaddr: u64_at(d, h + 16),
                    filesz: u64_at(d, h + 32),
                    memsz: u64_at(d, h + 40),
                },
            )
        })
    }
}

fn u16_at(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(d[o..o + 2].try_into().unwrap())
}

fn u32_at(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(d[o..o + 4].try_into().unwrap())
}

fn u64_at(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(d[o..o + 8].try_into().unwrap())
}
