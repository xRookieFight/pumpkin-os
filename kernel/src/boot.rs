//! Limine requests and a copy of the answers we care about.

use core::time::Duration;

use limine::BaseRevision;
use limine::file::File;
use limine::memory_map::Entry;
use limine::request::{
    BootloaderInfoRequest, DateAtBootRequest, ExecutableCmdlineRequest, FramebufferRequest,
    HhdmRequest, MemoryMapRequest, ModuleRequest, MpRequest, RequestsEndMarker, RequestsStartMarker,
    RsdpRequest, StackSizeRequest,
};

#[used]
#[unsafe(link_section = ".limine_requests")]
pub static BASE_REVISION: BaseRevision = BaseRevision::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static STACK_SIZE: StackSizeRequest = StackSizeRequest::new().with_size(256 * 1024);

#[used]
#[unsafe(link_section = ".limine_requests")]
static HHDM: HhdmRequest = HhdmRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static MEMORY_MAP: MemoryMapRequest = MemoryMapRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static FRAMEBUFFER: FramebufferRequest = FramebufferRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static BOOTLOADER: BootloaderInfoRequest = BootloaderInfoRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static MODULES: ModuleRequest = ModuleRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static DATE: DateAtBootRequest = DateAtBootRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static CMDLINE: ExecutableCmdlineRequest = ExecutableCmdlineRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static RSDP: RsdpRequest = RsdpRequest::new();

#[used]
#[unsafe(link_section = ".limine_requests")]
static MP: MpRequest = MpRequest::new();

/// The other cores, parked by Limine until we hand each one an entry point.
pub fn mp() -> Option<&'static limine::response::MpResponse> {
    MP.get_response()
}

#[used]
#[unsafe(link_section = ".limine_requests_start")]
static _START: RequestsStartMarker = RequestsStartMarker::new();

#[used]
#[unsafe(link_section = ".limine_requests_end")]
static _END: RequestsEndMarker = RequestsEndMarker::new();

#[derive(Clone, Copy)]
pub struct Framebuffer {
    pub addr: *mut u8,
    pub width: usize,
    pub height: usize,
    pub pitch: usize,
    pub bpp: u16,
}

pub struct BootInfo {
    pub hhdm_offset: u64,
    pub memory_map: &'static [&'static Entry],
    pub framebuffer: Option<Framebuffer>,
    pub bootloader: &'static str,
    pub modules: &'static [&'static File],
    /// Wall clock time at boot, since the unix epoch.
    pub boot_time: Duration,
    /// Kernel command line from limine.conf, `key=value` words.
    pub cmdline: &'static str,
    pub rsdp: Option<u64>,
}

impl BootInfo {
    /// Value of `key=value` on the command line.
    pub fn arg(&self, key: &str) -> Option<&'static str> {
        self.cmdline.split_whitespace().find_map(|w| w.strip_prefix(key)?.strip_prefix('='))
    }
}

/// Finds a boot module by the name given in limine.conf's module_string.
pub fn module(info: &BootInfo, name: &str) -> Option<&'static [u8]> {
    let f = info.modules.iter().find(|m| m.string().to_bytes() == name.as_bytes())?;
    Some(unsafe { core::slice::from_raw_parts(f.addr(), f.size() as usize) })
}

/// Collects the Limine responses. Panics if a response we can't live without is missing.
pub fn info() -> BootInfo {
    let framebuffer = FRAMEBUFFER
        .get_response()
        .and_then(|r| r.framebuffers().next())
        .map(|fb| Framebuffer {
            addr: fb.addr(),
            width: fb.width() as usize,
            height: fb.height() as usize,
            pitch: fb.pitch() as usize,
            bpp: fb.bpp(),
        });

    BootInfo {
        hhdm_offset: HHDM.get_response().expect("no HHDM response").offset(),
        memory_map: MEMORY_MAP.get_response().expect("no memory map response").entries(),
        framebuffer,
        bootloader: BOOTLOADER.get_response().map_or("unknown", |r| r.name()),
        modules: MODULES.get_response().map_or(&[], |r| r.modules()),
        boot_time: DATE.get_response().map_or(Duration::ZERO, |r| r.timestamp()),
        cmdline: CMDLINE.get_response().and_then(|r| r.cmdline().to_str().ok()).unwrap_or(""),
        rsdp: RSDP.get_response().map(|r| r.address() as u64),
    }
}
