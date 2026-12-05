//! GDT and TSS, one of each per CPU since the TSS holds that CPU's ring 0 stack.

use spin::Once;
use x86_64::VirtAddr;
use x86_64::instructions::segmentation::{CS, DS, ES, SS, Segment};
use x86_64::instructions::tables::load_tss;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;

use super::percpu::MAX_CPUS;

pub const DOUBLE_FAULT_IST: u16 = 0;

const IST_STACK_SIZE: usize = 16 * 1024;

#[allow(dead_code)]
#[repr(align(16))]
struct Stack([u8; IST_STACK_SIZE]);

static mut DOUBLE_FAULT_STACKS: [Stack; MAX_CPUS] = [const { Stack([0; IST_STACK_SIZE]) }; MAX_CPUS];

// static mut because rsp0 changes on every switch to a user thread; each CPU only touches its own
static mut TSS: [TaskStateSegment; MAX_CPUS] = [const { TaskStateSegment::new() }; MAX_CPUS];
static GDT: [Once<(GlobalDescriptorTable, Selectors)>; MAX_CPUS] = [const { Once::new() }; MAX_CPUS];

pub struct Selectors {
    pub kernel_code: SegmentSelector,
    pub kernel_data: SegmentSelector,
    pub user_data: SegmentSelector,
    pub user_code: SegmentSelector,
    tss: SegmentSelector,
}

pub fn init(cpu: usize) {
    let top = VirtAddr::from_ptr(unsafe { &raw const DOUBLE_FAULT_STACKS[cpu] }) + IST_STACK_SIZE as u64;
    let tss = unsafe { &raw mut TSS[cpu] };
    unsafe { (*tss).interrupt_stack_table[DOUBLE_FAULT_IST as usize] = top };

    let (gdt, sel) = GDT[cpu].call_once(|| {
        let mut gdt = GlobalDescriptorTable::new();
        // order matters: sysret derives user ss/cs as STAR base + 8 / + 16, so user data comes
        // right before user code
        let kernel_code = gdt.append(Descriptor::kernel_code_segment());
        let kernel_data = gdt.append(Descriptor::kernel_data_segment());
        let user_data = gdt.append(Descriptor::user_data_segment());
        let user_code = gdt.append(Descriptor::user_code_segment());
        let tss = gdt.append(unsafe { Descriptor::tss_segment_unchecked(tss) });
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
pub fn set_kernel_stack(cpu: usize, top: u64) {
    unsafe { TSS[cpu].privilege_stack_table[0] = VirtAddr::new(top) };
}

pub fn selectors() -> &'static Selectors {
    // every CPU's GDT has the same layout, so the BSP's selectors are everyone's
    &GDT[0].get().expect("gdt not initialised").1
}
