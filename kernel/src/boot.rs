//! Limine requests and a copy of the answers we care about.

use limine::BaseRevision;
use limine::memory_map::Entry;
use limine::request::{
    BootloaderInfoRequest, FramebufferRequest, HhdmRequest, MemoryMapRequest, RequestsEndMarker,
    RequestsStartMarker, StackSizeRequest,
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
    }
}
