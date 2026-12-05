//! GDT and TSS. One copy for the BSP for now, per CPU copies come with SMP.

use spin::Once;
use x86_64::VirtAddr;
use x86_64::instructions::segmentation::{CS, DS, ES, SS, Segment};
use x86_64::instructions::tables::load_tss;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;

pub const DOUBLE_FAULT_IST: u16 = 0;

const IST_STACK_SIZE: usize = 16 * 1024;

#[allow(dead_code)]
#[repr(align(16))]
struct Stack([u8; IST_STACK_SIZE]);

static mut DOUBLE_FAULT_STACK: Stack = Stack([0; IST_STACK_SIZE]);

// static mut because rsp0 changes on every switch to a user thread; only this CPU touches it
static mut TSS: TaskStateSegment = TaskStateSegment::new();
static GDT: Once<(GlobalDescriptorTable, Selectors)> = Once::new();

pub struct Selectors {
    pub kernel_code: SegmentSelector,
    pub kernel_data: SegmentSelector,
    pub user_data: SegmentSelector,
    pub user_code: SegmentSelector,
    tss: SegmentSelector,
}

pub fn init() {
    let top = VirtAddr::from_ptr(&raw const DOUBLE_FAULT_STACK) + IST_STACK_SIZE as u64;
    unsafe { (*(&raw mut TSS)).interrupt_stack_table[DOUBLE_FAULT_IST as usize] = top };

    let (gdt, sel) = GDT.call_once(|| {
        let mut gdt = GlobalDescriptorTable::new();
        // order matters: sysret derives user ss/cs as STAR base + 8 / + 16, so user data comes
        // right before user code
        let kernel_code = gdt.append(Descriptor::kernel_code_segment());
        let kernel_data = gdt.append(Descriptor::kernel_data_segment());
        let user_data = gdt.append(Descriptor::user_data_segment());
        let user_code = gdt.append(Descriptor::user_code_segment());
        let tss = gdt.append(unsafe { Descriptor::tss_segment_unchecked(&raw const TSS) });
        (gdt, Selectors { kernel_code, kernel_data, user_data, user_code, tss })
    });

    gdt.load();
    unsafe {
        CS::set_reg(sel.kernel_code);
        SS::set_reg(sel.kernel_data);
        DS::set_reg(sel.kernel_data);
        ES::set_reg(sel.kernel_data);
        load_tss(sel.tss);
    }
}

/// Stack the CPU switches to when an interrupt arrives from ring 3.
pub fn set_kernel_stack(top: u64) {
    unsafe { (*(&raw mut TSS)).privilege_stack_table[0] = VirtAddr::new(top) };
}

pub fn selectors() -> &'static Selectors {
    &GDT.get().expect("gdt not initialised").1
}
