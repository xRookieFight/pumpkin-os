//! Processes, threads and a round robin scheduler.
//!
//! The kernel is not preemptible: kernel code always runs with interrupts off, and only user code
//! (or the idle loop) gets interrupted by the timer. On top of that kernel code runs under the
//! big lock in arch::smp, so only one CPU is ever in here. That keeps locking trivial.
//! Threads that need to wait inside a syscall call `block_current`, which switches away.

mod elf;
mod exec;

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use spin::Mutex;
use x86_64::registers::model_specific::FsBase;
use x86_64::VirtAddr;

use crate::arch::context::{FpuState, context_switch};
use crate::arch::percpu::{self, MAX_CPUS};
use crate::arch::{apic, smp};
use crate::fs::file::FdTable;
use crate::linux::signal::SignalState;
use crate::mm::frame;
use crate::mm::vm::AddressSpace;

pub use exec::{load as load_image, spawn_path};

const KSTACK_PAGES: usize = 16;

pub struct Process {
    pub pid: u32,
    pub name: String,
    /// Path of the executable, what /proc/self/exe points at.
    pub exe: String,
    /// Shared with the parent between a vfork style clone and the child's execve.
    pub vm: Arc<Mutex<AddressSpace>>,
    pub files: Mutex<FdTable>,
    pub cwd: Mutex<String>,
    umask: AtomicU32,
    pub signals: Mutex<SignalState>,
    exiting: AtomicBool,
    exit_code: AtomicI32,
    live_threads: AtomicUsize,
    /// Every thread ever started in this process, so exit_group can find the blocked ones.
    threads: Mutex<Vec<Weak<Thread>>>,
    parent: Option<Weak<Process>>,
    /// Children we haven't waited for yet, zombies included.
    children: Mutex<Vec<Arc<Process>>>,
    /// Done running, the exit status is waiting for wait4.
    zombie: AtomicBool,
    /// The signal that killed it, 0 for a normal exit.
    signal: AtomicI32,
    /// Lets a vfork parent go: set once the child has called execve or exited.
    vfork_done: AtomicBool,
    /// This process object was replaced by execve, so its end isn't the pid's end.
    execed: AtomicBool,
}

/// Every live process by pid, for kill and friends.
static PROCESSES: Mutex<BTreeMap<u32, Weak<Process>>> = Mutex::new(BTreeMap::new());
/// Woken whenever a process exits or execs: wait4 callers and vfork parents sleep here.
static CHILD_EVENTS: WaitQueue = WaitQueue::new();

pub fn find_process(pid: u32) -> Option<Arc<Process>> {
    let found = PROCESSES.lock().get(&pid).and_then(Weak::upgrade);
    found.filter(|p| !p.zombie.load(Ordering::Relaxed))
}

impl Drop for Process {
    fn drop(&mut self) {
        let mut table = PROCESSES.lock();
        // execve reuses the pid, so only clear the slot if it's still ours
        if table.get(&self.pid).is_some_and(|w| core::ptr::eq(w.as_ptr(), self)) {
            table.remove(&self.pid);
        }
    }
}

impl Process {
    /// A new process, registered in the pid table and in its parent's children. `pid` is only
    /// given by execve, which keeps the old one.
    fn new(
        name: String,
        exe: String,
        vm: Arc<Mutex<AddressSpace>>,
        files: FdTable,
        cwd: String,
        parent: Option<&Arc<Process>>,
        pid: Option<u32>,
    ) -> Arc<Self> {
        let p = Arc::new(Self {
            pid: pid.unwrap_or_else(alloc_id),
            name,
            exe,
            vm,
            files: Mutex::new(files),
            cwd: Mutex::new(cwd),
            umask: AtomicU32::new(parent.map_or(0o022, |p| p.umask())),
            signals: Mutex::new(SignalState::default()),
            exiting: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
            live_threads: AtomicUsize::new(0),
            threads: Mutex::new(Vec::new()),
            parent: parent.map(Arc::downgrade),
            children: Mutex::new(Vec::new()),
            zombie: AtomicBool::new(false),
            signal: AtomicI32::new(0),
            vfork_done: AtomicBool::new(false),
            execed: AtomicBool::new(false),
        });
        {
            let mut table = PROCESSES.lock();
            table.retain(|_, w| w.strong_count() > 0);
            table.insert(p.pid, Arc::downgrade(&p));
        }
        if let Some(parent) = parent {
            parent.children.lock().push(p.clone());
        }
        p
    }

    pub fn parent_pid(&self) -> u32 {
        self.parent.as_ref().and_then(Weak::upgrade).map_or(0, |p| p.pid)
    }

    /// The child half of vfork: same address space, a copy of the fd table.
    pub fn vfork_child(self: &Arc<Self>) -> Arc<Self> {
        let files = self.files.lock().clone();
        let cwd = self.cwd.lock().clone();
        Process::new(self.name.clone(), self.exe.clone(), self.vm.clone(), files, cwd, Some(self), None)
    }

    pub fn thread_count(&self) -> usize {
        self.live_threads.load(Ordering::Relaxed)
    }

    pub fn vfork_done(&self) -> bool {
        self.vfork_done.load(Ordering::Relaxed)
    }

    /// Linux wait status: the exit code in bits 8-15, or the killing signal in the low bits.
    pub fn wait_status(&self) -> i32 {
        match self.signal.load(Ordering::Relaxed) {
            0 => (self.exit_code.load(Ordering::Relaxed) & 0xff) << 8,
            sig => sig & 0x7f,
        }
    }

    /// Takes a finished child matching `pid` (-1 for any) off our list. Err(()) when no child
    /// matches at all, Ok(None) when the matching ones are all still running.
    pub fn reap_child(&self, pid: i32) -> Result<Option<Arc<Process>>, ()> {
        let mut kids = self.children.lock();
        let matches = |c: &Arc<Process>| pid == -1 || c.pid as i32 == pid;
        if let Some(i) = kids.iter().position(|c| matches(c) && c.zombie.load(Ordering::Relaxed)) {
            return Ok(Some(kids.remove(i)));
        }
        if kids.iter().any(matches) { Ok(None) } else { Err(()) }
    }

    pub fn umask(&self) -> u32 {
        self.umask.load(Ordering::Relaxed)
    }

    /// Returns the previous mask.
    pub fn set_umask(&self, mask: u32) -> u32 {
        self.umask.swap(mask, Ordering::Relaxed)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum State {
    Ready = 0,
    Running = 1,
    Blocked = 2,
    Dead = 3,
}

pub struct Thread {
    pub tid: u32,
    pub process: Option<Arc<Process>>,
    kstack: Option<KernelStack>,
    state: AtomicU8,
    /// Where to write 0 and futex wake when this thread exits (set_tid_address / CLONE_CHILD_CLEARTID).
    pub clear_child_tid: AtomicU64,
    wait_seq: AtomicU64,
    woke_by_timeout: AtomicBool,
    ctx: UnsafeCell<Context>,
}

// hmm, ctx is only touched by the scheduler, under the kernel lock with interrupts off
unsafe impl Sync for Thread {}
unsafe impl Send for Thread {}

struct Context {
    rsp: u64,
    fs_base: u64,
    fpu: FpuState,
}

struct KernelStack {
    phys: u64,
    top: u64,
}

impl KernelStack {
    fn new() -> Self {
        let phys = frame::alloc(KSTACK_PAGES).expect("out of memory for a kernel stack");
        let top = crate::mm::phys_to_virt(phys) as u64 + (KSTACK_PAGES as u64) * 4096;
        Self { phys, top }
    }
}

impl Drop for KernelStack {
    fn drop(&mut self) {
        frame::free(self.phys, KSTACK_PAGES);
    }
}

impl Thread {
    fn state(&self) -> State {
        match self.state.load(Ordering::Relaxed) {
            0 => State::Ready,
            1 => State::Running,
            2 => State::Blocked,
            _ => State::Dead,
        }
    }

    fn set_state(&self, s: State) {
        self.state.store(s as u8, Ordering::Relaxed);
    }

    fn ctx(&self) -> *mut Context {
        self.ctx.get()
    }

    pub fn set_fs_base(&self, v: u64) {
        unsafe { (*self.ctx()).fs_base = v };
        FsBase::write(VirtAddr::new(v));
    }
}

struct Scheduler {
    ready: VecDeque<Arc<Thread>>,
    /// Per CPU, indexed by percpu::id().
    current: [Option<Arc<Thread>>; MAX_CPUS],
    idle: [Option<Arc<Thread>>; MAX_CPUS],
    /// Threads that finished but whose stack may still be in use until we've switched off it.
    dead: Vec<Arc<Thread>>,
    /// (deadline in monotonic ns, thread, which wait of it)
    sleepers: Vec<(u64, Arc<Thread>, WaitToken)>,
}

static SCHED: Mutex<Scheduler> = Mutex::new(Scheduler {
    ready: VecDeque::new(),
    current: [const { None }; MAX_CPUS],
    idle: [const { None }; MAX_CPUS],
    dead: Vec::new(),
    sleepers: Vec::new(),
});

static NEXT_ID: AtomicU32 = AtomicU32::new(1);

fn alloc_id() -> u32 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// Turns the boot context into the BSP's idle thread. From here on there's always a current
/// thread, and the BSP holds the kernel lock whenever it isn't idling or in ring 3.
pub fn init() {
    smp::lock();
    adopt_as_idle();
}

/// Same for an AP that just came up, already holding the kernel lock.
pub fn init_ap() {
    adopt_as_idle();
}

fn adopt_as_idle() {
    let idle = Arc::new(Thread {
        tid: 0,
        process: None,
        kstack: None,
        state: AtomicU8::new(State::Running as u8),
        clear_child_tid: AtomicU64::new(0),
        wait_seq: AtomicU64::new(0),
        woke_by_timeout: AtomicBool::new(false),
        ctx: UnsafeCell::new(Context { rsp: 0, fs_base: 0, fpu: FpuState::new() }),
    });
    let cpu = percpu::id();
    let mut s = SCHED.lock();
    s.idle[cpu] = Some(idle.clone());
    s.current[cpu] = Some(idle);
}

/// The boot thread ends up here and only runs when nothing else can.
pub fn idle_loop() -> ! {
    loop {
        crate::arch::idle_wait();
        schedule();
    }
}

pub fn current() -> Arc<Thread> {
    SCHED.lock().current[percpu::id()].clone().expect("no current thread")
}

pub fn current_process() -> Option<Arc<Process>> {
    SCHED.lock().current[percpu::id()].as_ref()?.process.clone()
}

/// Every way in from ring 3 comes through here once it holds the kernel lock. A thread whose
/// process called exit_group while it was out running on another core dies here.
pub fn on_kernel_entry() {
    let exiting = current_process().is_some_and(|p| p.exiting.load(Ordering::Relaxed));
    if exiting {
        exit_current(0);
    }
}

/// Creates a user thread that will enter ring 3 with exactly `frame` in its registers.
pub fn new_user_thread(process: Arc<Process>, frame: &crate::arch::trap::TrapFrame, fs_base: u64) -> Arc<Thread> {
    use crate::arch::context::{SWITCH_SLOTS, fresh_thread_start};
    use crate::arch::trap::TrapFrame;

    let kstack = KernelStack::new();
    let frame_size = core::mem::size_of::<TrapFrame>() as u64;
    let frame_at = kstack.top - frame_size;
    let ret_at = frame_at - 8;
    let rsp = ret_at - (SWITCH_SLOTS as u64) * 8;
    unsafe {
        core::ptr::copy_nonoverlapping(frame, frame_at as *mut TrapFrame, 1);
        (ret_at as *mut u64).write(fresh_thread_start as *const () as u64);
        core::ptr::write_bytes(rsp as *mut u64, 0, SWITCH_SLOTS);
    }

    process.live_threads.fetch_add(1, Ordering::Relaxed);
    let tid = if process.live_threads.load(Ordering::Relaxed) == 1 { process.pid } else { alloc_id() };
    let threads = &process.threads;
    let t = Arc::new(Thread {
        tid,
        process: Some(process.clone()),
        kstack: Some(kstack),
        state: AtomicU8::new(State::Ready as u8),
        clear_child_tid: AtomicU64::new(0),
        wait_seq: AtomicU64::new(0),
        woke_by_timeout: AtomicBool::new(false),
        ctx: UnsafeCell::new(Context { rsp, fs_base, fpu: FpuState::new() }),
    });
    let mut list = threads.lock();
    list.retain(|w| w.strong_count() > 0);
    list.push(Arc::downgrade(&t));
    t
}

pub fn make_ready(t: Arc<Thread>) {
    t.set_state(State::Ready);
    SCHED.lock().ready.push_back(t);
}

/// One particular wait of one thread. A thread can be registered in several places at once
/// (a futex queue and the sleeper list, say); whoever wakes it first bumps the thread's wait
/// counter, which turns every other registration for the same wait into a no-op.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WaitToken(u64);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wakeup {
    Woken,
    TimedOut,
}

/// Starts a wait for the current thread. Register the returned thread and token wherever the
/// wakeup will come from, then call `block`.
pub fn begin_wait() -> (Arc<Thread>, WaitToken) {
    let me = current();
    let token = WaitToken(me.wait_seq.load(Ordering::Relaxed));
    (me, token)
}

/// Sleeps until `wake` is called with this token or the deadline (monotonic ns) passes.
pub fn block(token: WaitToken, deadline: Option<u64>) -> Wakeup {
    let me = current();
    if let Some(d) = deadline {
        SCHED.lock().sleepers.push((d, me.clone(), token));
    }
    me.set_state(State::Blocked);
    drop(me);
    schedule();
    if current().woke_by_timeout.load(Ordering::Relaxed) { Wakeup::TimedOut } else { Wakeup::Woken }
}

/// Wakes `t` if it's still in the wait that `token` names. Returns whether it did.
pub fn wake(t: &Arc<Thread>, token: WaitToken) -> bool {
    let mut s = SCHED.lock();
    wake_locked(&mut s, t, token, false)
}

fn wake_locked(s: &mut Scheduler, t: &Arc<Thread>, token: WaitToken, timeout: bool) -> bool {
    if t.state() != State::Blocked || t.wait_seq.load(Ordering::Relaxed) != token.0 {
        return false;
    }
    t.wait_seq.fetch_add(1, Ordering::Relaxed);
    t.woke_by_timeout.store(timeout, Ordering::Relaxed);
    t.set_state(State::Ready);
    s.ready.push_back(t.clone());
    true
}

/// A list of threads waiting for some condition. Waiters re-check their condition after waking,
/// so spurious wakeups are fine.
pub struct WaitQueue {
    waiters: Mutex<Vec<(Arc<Thread>, WaitToken)>>,
}

impl WaitQueue {
    pub const fn new() -> Self {
        Self { waiters: Mutex::new(Vec::new()) }
    }

    pub fn wait(&self, deadline: Option<u64>) -> Wakeup {
        let (t, token) = begin_wait();
        self.waiters.lock().push((t, token));
        block(token, deadline)
    }

    pub fn wake_all(&self) {
        let waiters = core::mem::take(&mut *self.waiters.lock());
        for (t, token) in waiters {
            wake(&t, token);
        }
    }
}

/// Blocks for at least `ns` nanoseconds.
pub fn sleep_ns(ns: u64) {
    sleep_until(apic::monotonic_ns().saturating_add(ns));
}

/// Blocks until the monotonic clock reaches `deadline` (ns). Wakeups happen on timer ticks, so
/// this can run up to a tick late, never early.
pub fn sleep_until(deadline: u64) {
    while apic::monotonic_ns() < deadline {
        let (_, token) = begin_wait();
        block(token, Some(deadline));
    }
}

pub fn yield_now() {
    schedule();
}

/// Timer ticks each CPU spent in ring 3 and in the idle loop, for /proc/stat.
static USER_TICKS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static IDLE_TICKS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// (user, system, idle) timer ticks for one CPU.
pub fn cpu_ticks(cpu: usize) -> (u64, u64, u64) {
    let user = USER_TICKS[cpu].load(Ordering::Relaxed);
    let idle = IDLE_TICKS[cpu].load(Ordering::Relaxed);
    let total = apic::monotonic_ns() / (1_000_000_000 / apic::HZ);
    (user, total.saturating_sub(user + idle), idle)
}

/// Timer hook. Wakes sleepers and, if we interrupted user code or idle, rotates the run queue.
pub fn on_tick(from_user: bool) {
    let cpu = percpu::id();
    let on_idle = SCHED.lock().current[cpu].as_ref().is_some_and(|c| c.tid == 0);
    if from_user {
        USER_TICKS[cpu].fetch_add(1, Ordering::Relaxed);
    } else if on_idle {
        IDLE_TICKS[cpu].fetch_add(1, Ordering::Relaxed);
    }
    // devices are polled from the BSP's tick only, every core doing it would just queue up on
    // the kernel lock
    if cpu == 0 && (from_user || on_idle) {
        // nothing in the kernel is mid flight here, so this is the spot for deferred work
        crate::net::poll();
        crate::drivers::tty::poll();
        crate::drivers::input::poll();
        crate::drivers::xhci::poll();
    }
    let now = apic::monotonic_ns();
    let preempt = {
        let mut s = SCHED.lock();
        let mut i = 0;
        while i < s.sleepers.len() {
            if s.sleepers[i].0 <= now {
                let (_, t, token) = s.sleepers.swap_remove(i);
                wake_locked(&mut s, &t, token, true);
            } else {
                i += 1;
            }
        }
        let on_idle = s.current[cpu].as_ref().is_some_and(|c| c.tid == 0);
        (from_user || on_idle) && !s.ready.is_empty()
    };
    if preempt {
        schedule();
    }
}

/// Picks the next thread and switches to it. Interrupts must be off.
pub fn schedule() {
    let (prev, next) = {
        let cpu = percpu::id();
        let mut s = SCHED.lock();
        let prev = s.current[cpu].take().expect("schedule without a current thread");
        // anything dead that isn't us can go now, its stack is no longer in use
        s.dead.retain(|t| Arc::ptr_eq(t, &prev));

        match prev.state() {
            State::Running => {
                prev.set_state(State::Ready);
                if prev.tid != 0 {
                    s.ready.push_back(prev.clone());
                }
            }
            State::Dead => s.dead.push(prev.clone()),
            State::Ready | State::Blocked => {}
        }

        let next = s.ready.pop_front().unwrap_or_else(|| s.idle[cpu].clone().unwrap());
        next.set_state(State::Running);
        s.current[cpu] = Some(next.clone());
        (prev, next)
    };

    if Arc::ptr_eq(&prev, &next) {
        return;
    }
    let old = prev.ctx();
    let new = next.ctx();
    let new_cr3 = next.process.as_ref().map(|p| p.vm.lock().pml4());
    let prev_cr3 = prev.process.as_ref().map(|p| p.vm.lock().pml4());
    if let Some(ks) = &next.kstack {
        percpu::set_kernel_stack(ks.top);
    }
    // the Arcs in the scheduler keep both threads alive across the switch
    drop(prev);
    drop(next);

    unsafe {
        (*old).fpu.save();
        (*new).fpu.restore();
        FsBase::write(VirtAddr::new((*new).fs_base));
        // kernel threads run on the boot page table, so a dying process's tables can be freed
        let cr3 = new_cr3.unwrap_or(crate::mm::kernel_pml4());
        if new_cr3 != prev_cr3 {
            load_cr3(cr3);
        }
        context_switch(&raw mut (*old).rsp, (*new).rsp);
    }
}

unsafe fn load_cr3(phys: u64) {
    unsafe { core::arch::asm!("mov cr3, {}", in(reg) phys, options(nostack, preserves_flags)) };
}

/// Ends the calling thread. Never returns.
pub fn exit_current(code: i32) -> ! {
    let me = current();
    if let Some(p) = &me.process {
        if !p.exiting.load(Ordering::Relaxed) {
            p.exit_code.store(code, Ordering::Relaxed);
        }
    }
    crate::linux::thread_exit_hook(&me);
    reap_thread(&me);
    me.set_state(State::Dead);
    drop(me);
    schedule();
    unreachable!("dead thread got scheduled");
}

/// Ends every thread in the calling process.
pub fn exit_group(code: i32) -> ! {
    if let Some(p) = current_process() {
        p.exit_code.store(code, Ordering::Relaxed);
        p.exiting.store(true, Ordering::Relaxed);
        let me = current();
        cull_threads(&p, Some(&me));
    }
    exit_current(code);
}

/// Takes every thread of `p` but `spare` off the scheduler and reaps it. We hold the kernel
/// lock, so each one is queued, asleep somewhere, or out in ring 3 on another core. The ones
/// off core come back in through on_kernel_entry within a tick and die there. Whatever the
/// culled ones' kernel stacks still reference leaks, the process is going away regardless.
/// Reaping happens after SCHED is released since the last reap closes files, and closing a
/// socket wakes waiters.
fn cull_threads(p: &Arc<Process>, spare: Option<&Arc<Thread>>) {
    let victims: Vec<Arc<Thread>> = p
        .threads
        .lock()
        .iter()
        .filter_map(Weak::upgrade)
        .filter(|t| spare.is_none_or(|s| !Arc::ptr_eq(t, s)) && matches!(t.state(), State::Ready | State::Blocked))
        .collect();
    {
        let mut s = SCHED.lock();
        s.ready.retain(|t| t.process.as_ref().is_none_or(|tp| !Arc::ptr_eq(tp, p)));
        s.sleepers.retain(|(_, t, _)| t.process.as_ref().is_none_or(|tp| !Arc::ptr_eq(tp, p)));
        for t in &victims {
            t.set_state(State::Dead);
            s.dead.push(t.clone());
        }
    }
    for t in &victims {
        reap_thread(t);
    }
}

/// Bookkeeping for a thread that's done, whether it exited itself or was culled.
fn reap_thread(t: &Arc<Thread>) {
    let Some(p) = &t.process else { return };
    if p.live_threads.fetch_sub(1, Ordering::Relaxed) == 1 {
        let code = p.exit_code.load(Ordering::Relaxed);
        if !p.execed.load(Ordering::Relaxed) {
            kprintln!("process {} ({}) exited with {}", p.pid, p.name, code);
        }
        // close everything now: whoever holds the other end of a pipe should see EOF right away,
        // not whenever the last Arc to this process happens to drop
        let files = core::mem::take(&mut *p.files.lock());
        drop(files);
        on_process_exit(p, code);
    }
}

fn on_process_exit(p: &Process, code: i32) {
    p.vfork_done.store(true, Ordering::Relaxed);
    if p.execed.load(Ordering::Relaxed) {
        // the pid lives on in the new image, which already told the vfork parent
        return;
    }
    if p.pid == 1 {
        // init is the server; when it stops there's nothing left to do but leave the disk clean
        crate::fs::shutdown();
        #[cfg(feature = "selftest")]
        crate::selftest::user_done(code);
        kprintln!("init is gone, powering off");
        crate::drivers::acpi::power_off();
    }
    #[cfg(not(feature = "selftest"))]
    let _ = code;
    p.zombie.store(true, Ordering::Relaxed);
    CHILD_EVENTS.wake_all();
}

/// Sleeps until some process exits or execs. Callers re-check whatever they wait for.
pub fn wait_child_event() {
    CHILD_EVENTS.wait(None);
}

/// Swaps the calling process for a new image: same pid, parent, cwd and fds minus close on
/// exec ones, fresh address space. The calling thread ends here.
pub fn exec_replace(vm: AddressSpace, frame: &crate::arch::trap::TrapFrame, exe: &str) -> ! {
    let me = current();
    let old = me.process.clone().expect("execve from a kernel thread");
    let mut files = core::mem::take(&mut *old.files.lock());
    files.close_on_exec();
    let parent = old.parent.as_ref().and_then(Weak::upgrade);
    let name = exe.rsplit('/').next().unwrap_or(exe);
    let cwd = old.cwd.lock().clone();
    let new = Process::new(
        String::from(name),
        String::from(exe),
        Arc::new(Mutex::new(vm)),
        files,
        cwd,
        parent.as_ref(),
        Some(old.pid),
    );
    new.umask.store(old.umask(), Ordering::Relaxed);
    if let Some(parent) = &parent {
        parent.children.lock().retain(|c| !Arc::ptr_eq(c, &old));
    }
    old.execed.store(true, Ordering::Relaxed);
    old.vfork_done.store(true, Ordering::Relaxed);
    CHILD_EVENTS.wake_all();
    me.clear_child_tid.store(0, Ordering::Relaxed);
    make_ready(new_user_thread(new, frame, 0));
    drop((me, old, parent));
    exit_current(0);
}

/// kill() from another process: the target dies as if by the default action of `sig`.
pub fn kill_process(p: &Arc<Process>, sig: i32) {
    if p.exiting.swap(true, Ordering::Relaxed) {
        return;
    }
    p.signal.store(sig, Ordering::Relaxed);
    p.exit_code.store(128 + sig, Ordering::Relaxed);
    cull_threads(p, None);
}
