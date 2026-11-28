//! Where the title's own threads' time goes on this host, beside its own
//! code (`VICTORY_NATIVE_COUNTS=1`, read once; counting only, four lines a
//! second):
//! - `title fence waits`: the title waits for a fence by reading its value
//!   at the fence's address (`fence::gpu_address`, slot 0x60) in a
//!   `monitorx`/`mwaitx` + `Sleep(0)` loop of its own (gta6.exe
//!   sub_4fb0ad0; the frame pacer sub_2474740 waits there for the frame
//!   before last). No wait of ours or the system's sees that: a timeline
//!   counts it as the thread's own time. Counted here from the address
//!   asked (with the value wanted, which the caller leaves in `rdx`) to the
//!   signal that reaches it.
//! - `faults`: our vectored handler (`watch::install`) from entry to exit,
//!   by kind and by thread; the process's page faults, and the system's by
//!   kind; the calls of ours that make Windows flush every processor's TLB
//!   entries of the process (write-watch resets, guards set); once, what a
//!   fault costs outside the handler (the system's dispatch).
//! - `title threads`: the busiest threads not ours: user and kernel time,
//!   the processors the title pinned each to and the cores of those our busy
//!   threads were seen on.
//! - `title regions`: the title's big allocations and how much of each our
//!   side asked the write watch about (memory it never asks about needs no
//!   tracking: it could have 2 MiB pages, `VICTORY_TITLE_LARGE_PAGES`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

use crate::split::ticks;

/// Whether the lines are written (and the counting for them done). First
/// asked outside the fault handler (`watch::install`), which reads
/// [`COUNTING`] only.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = counts() || critical();
        if on {
            COUNTING.store(true, Relaxed);
            let _ = std::thread::Builder::new()
                .name("victory-native".into())
                .spawn(report);
        }
        on
    })
}

static COUNTING: AtomicBool = AtomicBool::new(false);

/// `VICTORY_NATIVE_COUNTS=1`: this module's lines.
fn counts() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NATIVE_COUNTS").is_some_and(|v| v == "1"))
}

/// `VICTORY_TITLE_CRITICAL=1` (read once; counting only): a `title critical
/// path per frame` line a second. Per frame (present to present): the five
/// busiest title threads' processor time; for the title thread that calls
/// Present and for its frame pacer (the thread that waits in its own fence
/// loop), processor time, of it the fence wait (the loop spins: the wait is
/// processor time), the rest (its own work) and the time blocked elsewhere
/// (its events, sleeps, our calls that wait); and the pacer's fence waits
/// split by what they overlapped (`crate::fencepath`'s stages of that fence's
/// signal): before the title signalled it (the title's own work, elsewhere),
/// our lane (until it joined the line of flights), the card (what was ahead
/// of it and its own flight), the landing (pickup, copy-back, telling). The
/// frame is on the title where the pacer did not wait, or waited for the
/// title's own signal. Our calls' time by module is not split (not cheap).
pub(crate) fn critical() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TITLE_CRITICAL").is_some_and(|v| v == "1"))
}

/// The thread that last called the title's Present.
static PRESENTER: AtomicU32 = AtomicU32::new(0);

/// The title calls Present on this thread.
pub(crate) fn presented_by() {
    if COUNTING.load(Relaxed) {
        PRESENTER.store(current_tid(), Relaxed);
    }
}

/// The last wait of the title's own loop that a signal ended: fence, ticks
/// at the ask, ticks at the end.
static LAST_WAIT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// When the last wait for `fence` that a signal ended began and ended.
pub(crate) fn last_wait(fence: usize) -> Option<(u64, u64)> {
    (LAST_WAIT[0].load(Relaxed) == fence as u64)
        .then(|| (LAST_WAIT[1].load(Relaxed), LAST_WAIT[2].load(Relaxed)))
}

// Per thread: a fixed table, a slot taken by the thread id on first use.
const SLOTS: usize = 256;
/// Fault kinds: write faults taken, read faults taken, guard pages, passed on.
const KINDS: usize = 4;
const KIND_NAMES: [&str; KINDS] = ["writes taken", "reads taken", "guard pages", "passed on"];

struct Slot {
    tid: AtomicU32,
    faults: [AtomicU64; KINDS],
    /// Ticks inside the handler, all kinds.
    fault_ticks: AtomicU64,
    /// Blocking fence waits begun, and their ticks once reached.
    waits: AtomicU64,
    wait_ticks: AtomicU64,
    /// The wait under way: fence (0: none), value wanted, ticks at the ask.
    pending: [AtomicU64; 3],
    /// Logical processors (of the first 64) seen at a fault or a wait.
    cpus: AtomicU64,
}

static TABLE: [Slot; SLOTS] = [const {
    Slot {
        tid: AtomicU32::new(0),
        faults: [const { AtomicU64::new(0) }; KINDS],
        fault_ticks: AtomicU64::new(0),
        waits: AtomicU64::new(0),
        wait_ticks: AtomicU64::new(0),
        pending: [const { AtomicU64::new(0) }; 3],
        cpus: AtomicU64::new(0),
    }
}; SLOTS];

fn current_tid() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

fn cpu_bit() -> u64 {
    // SAFETY: a plain query.
    let cpu = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessorNumber() };
    if cpu < 64 { 1 << cpu } else { 0 }
}

/// The slot of `tid`, taken if it has none; `None` if the table is full.
fn slot(tid: u32) -> Option<&'static Slot> {
    let start = (tid as usize).wrapping_mul(0x9e37_79b9) % SLOTS;
    for k in 0..SLOTS {
        let s = &TABLE[(start + k) % SLOTS];
        match s.tid.load(Relaxed) {
            t if t == tid => return Some(s),
            0 => match s.tid.compare_exchange(0, tid, Relaxed, Relaxed) {
                Ok(_) => return Some(s),
                Err(t) if t == tid => return Some(s),
                Err(_) => {}
            },
            _ => {}
        }
    }
    None
}

// Faults.

/// Ticks at the handler's entry (0 when not counting).
#[inline]
pub(crate) fn fault_began() -> u64 {
    if COUNTING.load(Relaxed) { ticks() } else { 0 }
}

/// Exception codes passed on, by code (a few).
static PASSED: [(AtomicU32, AtomicU64); 6] = [const { (AtomicU32::new(0), AtomicU64::new(0)) }; 6];

/// The handler's exit: what it was given and what it said.
pub(crate) fn fault_ended(began: u64, code: u32, access: Option<usize>, continued: bool) {
    if began == 0 {
        return;
    }
    const GUARD_PAGE: u32 = 0x8000_0001;
    const ACCESS_VIOLATION: u32 = 0xc000_0005;
    let kind = match (code, access, continued) {
        (_, _, false) => 3,
        (GUARD_PAGE, _, _) => 2,
        (ACCESS_VIOLATION, Some(1), _) => 0,
        (ACCESS_VIOLATION, Some(0), _) => 1,
        _ => 3,
    };
    if kind == 3 {
        for (c, n) in &PASSED {
            if c.load(Relaxed) == code || c.compare_exchange(0, code, Relaxed, Relaxed).is_ok() {
                n.fetch_add(1, Relaxed);
                break;
            }
        }
    }
    if let Some(s) = slot(current_tid()) {
        s.faults[kind].fetch_add(1, Relaxed);
        s.fault_ticks
            .fetch_add(ticks().wrapping_sub(began), Relaxed);
        s.cpus.fetch_or(cpu_bit(), Relaxed);
    }
}

/// Of the handler's time: waits for the guards' lock (`watch::open_faulted`),
/// count and nanoseconds (foxhound 3f55056 `VICTORY_FAULT_UNLOCKED` takes
/// that lock out of the handler: worth porting if this is most of it).
static LOCK_WAITS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A fault waited `waited` for the guards' lock.
#[inline]
pub(crate) fn fault_waited(waited: Duration) {
    if COUNTING.load(Relaxed) && !waited.is_zero() {
        LOCK_WAITS[0].fetch_add(1, Relaxed);
        LOCK_WAITS[1].fetch_add(waited.as_nanos() as u64, Relaxed);
    }
}

/// The title's page-mapping calls (`XMemMapPhysicalPages[Scatter]`, the
/// copies of page mappings): calls and ticks, all threads and the title's
/// (foxhound 9cb55c7 `VICTORY_MAP_RUNS` maps a run of pages in one view).
static MAPPING: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

thread_local! {
    /// Mapping calls under way on this thread (one inside another counts
    /// once).
    static MAPPING_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Counts a page-mapping call from now until dropped (the outermost one of
/// a thread).
pub struct Mapping(u64);

impl Mapping {
    #[inline]
    pub fn timed() -> Mapping {
        if !on() {
            return Mapping(0);
        }
        let depth = MAPPING_DEPTH.with(|d| d.replace(d.get() + 1));
        Mapping(if depth == 0 { ticks() } else { 1 })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        if self.0 == 0 {
            return;
        }
        MAPPING_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        if self.0 == 1 {
            return;
        }
        let t = ticks().wrapping_sub(self.0);
        MAPPING[0].fetch_add(1, Relaxed);
        MAPPING[1].fetch_add(t, Relaxed);
        if untitled() {
            MAPPING[2].fetch_add(1, Relaxed);
            MAPPING[3].fetch_add(t, Relaxed);
        }
    }
}

/// Whether the calling thread has no description (the title's have none).
fn untitled() -> bool {
    thread_local! {
        static NONE: bool = crate::split::name_of_current().is_empty();
    }
    NONE.with(|n| *n)
}

/// Calls of ours after which Windows flushes the process's TLB entries on
/// every processor running one of its threads (an interrupt for each).
#[derive(Clone, Copy)]
pub(crate) enum Flush {
    /// A write-watch asking that resets what it found (pages found).
    Reset,
    /// Guards set: blocks made read-only.
    Guard,
}
static FLUSHES: [[AtomicU64; 2]; 2] = [const { [const { AtomicU64::new(0) }; 2] }; 2];

/// One call of `what` over `n` pages (or blocks).
#[inline]
pub(crate) fn flushed(what: Flush, n: u64) {
    if on() {
        FLUSHES[what as usize][0].fetch_add(1, Relaxed);
        FLUSHES[what as usize][1].fetch_add(n, Relaxed);
    }
}

/// What one write fault costs outside the handler (µs: the system's
/// dispatch and return), and a guard set and taken off again without one;
/// measured once on a page of our own.
fn fault_round_trip() -> (f64, f64) {
    use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, NTSTATUS};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
        EXCEPTION_POINTERS, RemoveVectoredExceptionHandler,
    };
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc,
        VirtualFree, VirtualProtect,
    };
    static PAGE: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "system" fn opens(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes the exception being dispatched.
        let r = unsafe { &*(*info).ExceptionRecord };
        let page = PAGE.load(Relaxed);
        if r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION as NTSTATUS
            && r.NumberParameters >= 2
            && page != 0
            && r.ExceptionInformation[1] & !0xfff == page
        {
            let mut old = 0;
            // SAFETY: our own page.
            unsafe { VirtualProtect(page as *const _, 4096, PAGE_READWRITE, &mut old) };
            return EXCEPTION_CONTINUE_EXECUTION;
        }
        EXCEPTION_CONTINUE_SEARCH
    }
    const N: u32 = 2000;
    // SAFETY: a page of our own, protected and written only here; the
    // handler opens only it, and is removed before the page is freed.
    unsafe {
        let page = VirtualAlloc(
            std::ptr::null(),
            4096,
            MEM_RESERVE | MEM_COMMIT,
            PAGE_READWRITE,
        );
        if page.is_null() {
            return (0.0, 0.0);
        }
        PAGE.store(page as usize, Relaxed);
        let handler = AddVectoredExceptionHandler(1, Some(opens));
        let mut old = 0;
        let began = Instant::now();
        for i in 0..N {
            VirtualProtect(page, 4096, PAGE_READONLY, &mut old);
            std::ptr::write_volatile(page.cast::<u32>(), i);
        }
        let faulting = began.elapsed();
        let began = Instant::now();
        for i in 0..N {
            VirtualProtect(page, 4096, PAGE_READONLY, &mut old);
            VirtualProtect(page, 4096, PAGE_READWRITE, &mut old);
            std::ptr::write_volatile(page.cast::<u32>(), i);
        }
        let plain = began.elapsed();
        RemoveVectoredExceptionHandler(handler);
        PAGE.store(0, Relaxed);
        VirtualFree(page, 0, MEM_RELEASE);
        let us = |d: Duration| d.as_secs_f64() * 1e6 / f64::from(N);
        ((us(faulting) - us(plain)).max(0.0), us(plain))
    }
}

// Fence waits.

/// The title asked where `fence`'s value lives, `wanted` (what the caller
/// left in `rdx`) and `blocking` (`r9`) as its wait loop passes them; `now`
/// the value. Only plausible asks count: blocking, a value not reached yet
/// and at most 64 ahead (other callers' registers say nothing).
pub(crate) fn fence_asked(fence: usize, now: u64, wanted: u64, blocking: u32) {
    if blocking & 0xff != 1 || wanted <= now || wanted - now > 64 {
        return;
    }
    crate::fencepath::asked(fence);
    let Some(s) = slot(current_tid()) else {
        return;
    };
    s.waits.fetch_add(1, Relaxed);
    s.cpus.fetch_or(cpu_bit(), Relaxed);
    s.pending[1].store(wanted, Relaxed);
    s.pending[2].store(ticks(), Relaxed);
    s.pending[0].store(fence as u64, Relaxed);
}

/// `fence` was moved to `value`: the waits it reached end.
pub(crate) fn fence_set(fence: usize, value: u64) {
    let now = ticks();
    for s in &TABLE {
        if s.tid.load(Relaxed) == 0 {
            continue;
        }
        if s.pending[0].load(Relaxed) == fence as u64
            && s.pending[1].load(Relaxed) <= value
            && s.pending[0]
                .compare_exchange(fence as u64, 0, Relaxed, Relaxed)
                .is_ok()
        {
            let began = s.pending[2].load(Relaxed);
            s.wait_ticks.fetch_add(now.wrapping_sub(began), Relaxed);
            LAST_WAIT[1].store(began, Relaxed);
            LAST_WAIT[2].store(now, Relaxed);
            LAST_WAIT[0].store(fence as u64, Relaxed);
        }
    }
}

/// Threads that waited for fences in the title's own loop: id and waits
/// begun so far (for `cores`: the frame pacer is the one with most).
pub(crate) fn fence_waiters() -> Vec<(u32, u64)> {
    TABLE
        .iter()
        .filter_map(|s| {
            let (tid, n) = (s.tid.load(Relaxed), s.waits.load(Relaxed));
            (tid != 0 && n != 0).then_some((tid, n))
        })
        .collect()
}

/// One `title critical path per frame` line ([`critical`]) from the threads'
/// rows: (tid, cpu ms a frame, (kernel, user) 100 ns, counts, affinity, cpus,
/// name, start).
#[allow(clippy::type_complexity)]
fn critical_line(
    rows: &[(
        u32,
        f64,
        (u64, u64),
        [u64; KINDS + 3],
        u64,
        u64,
        String,
        String,
    )],
    frame: f64,
    fr: f64,
    per_ms: f64,
) {
    use std::fmt::Write;
    let ms = |t: u64| t as f64 / per_ms / fr;
    let mut title: Vec<_> = rows.iter().filter(|r| title_thread(&r.6, &r.7)).collect();
    title.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut top = String::new();
    for r in title.iter().take(5) {
        let wait = ms(r.3[KINDS + 2]);
        let _ = write!(
            top,
            " #{} {:.1} (own {:.1});",
            r.0,
            r.1,
            (r.1 - wait).max(0.0)
        );
    }
    let pacer = rows
        .iter()
        .max_by_key(|r| r.3[KINDS + 2])
        .filter(|r| r.3[KINDS + 2] > 0);
    let presenter = rows.iter().find(|r| r.0 == PRESENTER.load(Relaxed));
    let thread = |what: &str,
                  r: Option<&&(
        u32,
        f64,
        (u64, u64),
        [u64; KINDS + 3],
        u64,
        u64,
        String,
        String,
    )>| match r {
        Some(r) => {
            let wait = ms(r.3[KINDS + 2]);
            format!(
                " | {what} #{}: cpu {:.1}, of it the fence wait {wait:.1}, own {:.1}; blocked elsewhere {:.1}",
                r.0,
                r.1,
                (r.1 - wait).max(0.0),
                (frame - r.1).max(0.0)
            )
        }
        None => format!(" | {what}: not seen"),
    };
    let [before, lane, card, landing, waits] = crate::fencepath::critical_taken();
    let waited = ms(before + lane + card + landing);
    tracing::info!(
        "title critical path per frame (VICTORY_TITLE_CRITICAL; ms of {frame:.1}): the pacer's fence waits {waited:.1} ({:.1} \
         waits): before the title signalled {:.1}, our lane {:.1}, the card {:.1}, the landing {:.1}; so on the title {:.1}, \
         on our lane+landing {:.1}, on the card {:.1}{}{} | busiest title threads (cpu ms):{top}",
        waits as f64 / fr,
        ms(before),
        ms(lane),
        ms(card),
        ms(landing),
        (frame - waited).max(0.0) + ms(before),
        ms(lane + landing),
        ms(card),
        thread("presenting thread", presenter.as_ref()),
        thread("frame pacer", pacer.as_ref()),
    );
}

// Title regions.

struct Region {
    at: usize,
    len: usize,
    /// What the title asked (protection, kind, flags) and whether it has
    /// 2 MiB pages here.
    asked: (u32, u32, u64),
    large: bool,
    /// Askings, bytes asked, 4 KiB pages found written.
    seen: [AtomicU64; 3],
}

static REGIONS: RwLock<Vec<Region>> = RwLock::new(Vec::new());

/// The title made an allocation of `len` bytes at `at` (noted from 16 MiB).
pub fn title_region(at: usize, len: usize, protection: u32, kind: u32, flags: u64, large: bool) {
    if !on() || len < 16 << 20 {
        return;
    }
    let mut r = REGIONS.write().unwrap_or_else(|e| e.into_inner());
    r.retain(|o| o.at + o.len <= at || at + len <= o.at);
    r.push(Region {
        at,
        len,
        asked: (protection, kind, flags),
        large,
        seen: [const { AtomicU64::new(0) }; 3],
    });
    r.sort_by_key(|o| o.at);
}

/// The write watch was asked about `len` bytes at `at` and found `pages`.
pub(crate) fn asked(at: usize, len: usize, pages: usize) {
    if !on() {
        return;
    }
    let r = REGIONS.read().unwrap_or_else(|e| e.into_inner());
    let i = r.partition_point(|o| o.at <= at);
    if let Some(o) = i.checked_sub(1).map(|i| &r[i])
        && at < o.at + o.len
    {
        o.seen[0].fetch_add(1, Relaxed);
        o.seen[1].fetch_add(len as u64, Relaxed);
        o.seen[2].fetch_add(pages as u64, Relaxed);
    }
}

// The lines.

/// `NtQuerySystemInformation(SystemPerformanceInformation)`: available
/// pages, and the system's page faults by kind (all, copy-on-write,
/// transition, cache transition, demand zero, page reads). Offsets of the
/// structure as phnt gives them (not documented).
fn system_faults() -> Option<[u64; 7]> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
    type Query = unsafe extern "system" fn(u32, *mut core::ffi::c_void, u32, *mut u32) -> i32;
    static QUERY: OnceLock<Option<Query>> = OnceLock::new();
    // SAFETY: ntdll is loaded in every process; the export has this signature.
    let query = (*QUERY.get_or_init(|| unsafe {
        let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
        GetProcAddress(ntdll, c"NtQuerySystemInformation".as_ptr().cast())
            .map(|f| std::mem::transmute::<_, Query>(f))
    }))?;
    let mut buffer = [0u32; 512];
    let mut len = 0;
    // SAFETY: class 2 into a buffer larger than the structure.
    if unsafe {
        query(
            2,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut len,
        )
    } < 0
    {
        return None;
    }
    // u32 index = byte offset / 4: AvailablePages 44, PageFaultCount 60,
    // CopyOnWriteCount 64, TransitionCount 68, CacheTransitionCount 72,
    // DemandZeroCount 76, PageReadCount 80.
    Some([11, 15, 16, 17, 18, 19, 20].map(|i| u64::from(buffer[i])))
}

fn process_faults() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain data, sized as asked.
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: our own process.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (u64::from(c.PageFaultCount), c.WorkingSetSize as u64)
}

/// A thread's kernel and user time, 100 ns units.
fn times(handle: windows_sys::Win32::Foundation::HANDLE) -> (u64, u64) {
    use windows_sys::Win32::Foundation::FILETIME;
    let mut t = [FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    }; 4];
    let [a, b, c, d] = &mut t;
    // SAFETY: an open thread, places for the four times.
    unsafe { windows_sys::Win32::System::Threading::GetThreadTimes(handle, a, b, c, d) };
    let of = |f: &FILETIME| u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime);
    (of(&t[2]), of(&t[3]))
}

/// The processors a thread is pinned to, of group 0 (0: not known).
pub(crate) fn affinity(handle: windows_sys::Win32::Foundation::HANDLE) -> u64 {
    use windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY;
    // SAFETY: plain data.
    let mut g: GROUP_AFFINITY = unsafe { std::mem::zeroed() };
    // SAFETY: an open thread.
    if unsafe { windows_sys::Win32::System::Threading::GetThreadGroupAffinity(handle, &mut g) } == 0
        || g.Group != 0
    {
        return 0;
    }
    g.Mask as u64
}

/// The physical cores of a set of logical processors (Windows numbers a
/// core's two threads next to each other: core = processor / 2).
fn cores(mask: u64) -> u32 {
    let mut cores = 0u32;
    for p in 0..64 {
        if mask >> p & 1 != 0 {
            cores |= 1 << (p / 2);
        }
    }
    cores
}

fn mask_text(mask: u64) -> String {
    if mask == 0 {
        return "-".into();
    }
    let all: Vec<String> = (0..64)
        .filter(|p| mask >> p & 1 != 0)
        .map(|p: u32| p.to_string())
        .collect();
    if all.len() <= 8 {
        all.join(",")
    } else {
        format!("0x{mask:x} ({})", all.len())
    }
}

struct Seen {
    handle: windows_sys::Win32::Foundation::HANDLE,
    name: String,
    start: String,
    cycles: u64,
    times: (u64, u64),
    slot: [u64; KINDS + 3],
}

fn slot_counts(s: &Slot) -> [u64; KINDS + 3] {
    let mut c = [0u64; KINDS + 3];
    for (i, f) in s.faults.iter().enumerate() {
        c[i] = f.load(Relaxed);
    }
    c[KINDS] = s.fault_ticks.load(Relaxed);
    c[KINDS + 1] = s.waits.load(Relaxed);
    c[KINDS + 2] = s.wait_ticks.load(Relaxed);
    c
}

/// Whether a thread is the title's: no description, and it began in the
/// title's image (mapped by our loader: `victory-image-`) or outside any
/// module the system knows.
fn title_thread(name: &str, start: &str) -> bool {
    name.is_empty() && (start.contains("victory-image-") || !start.contains('+'))
}

/// Our threads a frame waits for or that run beside the title the most.
fn busy_ours(name: &str) -> bool {
    [
        "victory-submit",
        "victory-list",
        "victory-wide",
        "victory-relay",
        "victory-land",
        "victory-heap-sync",
    ]
    .iter()
    .any(|n| name.starts_with(n))
}

fn report() {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenThread, THREAD_QUERY_INFORMATION, THREAD_QUERY_LIMITED_INFORMATION,
    };
    std::thread::sleep(Duration::from_secs(2));
    let (dispatch, protect) = if counts() {
        fault_round_trip()
    } else {
        (0.0, 0.0)
    };
    if counts() {
        tracing::info!(
            "faults (VICTORY_NATIVE_COUNTS): a write fault costs {dispatch:.1} us outside our handler (the system's dispatch and \
         return, measured on a page of ours), a page made read-only and writable again {protect:.1} us"
        );
    }
    let mut seen: HashMap<u32, Seen> = HashMap::new();
    let (mut at, mut at_ticks, mut frames) = (Instant::now(), ticks(), crate::queue::presented());
    let (mut process, mut system) = (process_faults(), system_faults());
    let mut passed = [0u64; 6];
    let mut flushes = [[0u64; 2]; 2];
    let mut regions: HashMap<usize, [u64; 3]> = HashMap::new();
    let mut lock_waits = [0u64; 2];
    let mut mapping = [0u64; 4];
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let (now, now_ticks, now_frames) = (Instant::now(), ticks(), crate::queue::presented());
        let wall = now - at;
        let per_ms = now_ticks.wrapping_sub(at_ticks) as f64 / (wall.as_secs_f64() * 1000.0);
        let n = now_frames.saturating_sub(frames);
        (at, at_ticks, frames) = (now, now_ticks, now_frames);
        let fr = n.max(1) as f64;
        let ms = |t: u64| t as f64 / per_ms / fr;
        use std::fmt::Write;

        // Threads.
        let ids = crate::split::threads();
        seen.retain(|tid, s| {
            let alive = ids.contains(tid);
            if !alive {
                // SAFETY: our handle.
                unsafe { CloseHandle(s.handle) };
            }
            alive
        });
        let slots: HashMap<u32, (&Slot, [u64; KINDS + 3])> = TABLE
            .iter()
            .filter(|s| s.tid.load(Relaxed) != 0)
            .map(|s| (s.tid.load(Relaxed), (s, slot_counts(s))))
            .collect();
        let ours_cpus = crate::split::cpus_seen();
        // (tid, cycles ms, user ms, kernel ms, deltas, affinity, cpus seen, name)
        let mut rows = Vec::new();
        let mut ours_mask = 0u64;
        for &tid in &ids {
            let fresh = !seen.contains_key(&tid);
            let s = seen.entry(tid).or_insert_with(|| {
                // SAFETY: a thread of our own process; kept open while it lives.
                let handle = unsafe {
                    OpenThread(
                        THREAD_QUERY_INFORMATION | THREAD_QUERY_LIMITED_INFORMATION,
                        0,
                        tid,
                    )
                };
                Seen {
                    handle,
                    name: String::new(),
                    start: String::new(),
                    cycles: 0,
                    times: (0, 0),
                    slot: [0; KINDS + 3],
                }
            });
            if s.handle.is_null() {
                continue;
            }
            if s.name.is_empty() {
                s.name = crate::split::name_of(s.handle);
            }
            if s.start.is_empty() {
                s.start = crate::split::start_of(s.handle);
            }
            let cycles = crate::split::cycles_of(s.handle);
            let t = times(s.handle);
            let c = slots.get(&tid).map_or([0; KINDS + 3], |e| e.1);
            let d_cycles = cycles.wrapping_sub(s.cycles);
            let d_times = (t.0.wrapping_sub(s.times.0), t.1.wrapping_sub(s.times.1));
            let d: [u64; KINDS + 3] = std::array::from_fn(|i| c[i].wrapping_sub(s.slot[i]));
            (s.cycles, s.times, s.slot) = (cycles, t, c);
            if busy_ours(&s.name) {
                ours_mask |= ours_cpus.get(&tid).copied().unwrap_or(0);
            }
            if fresh || n == 0 {
                continue;
            }
            let cpus = slots.get(&tid).map_or(0, |e| e.0.cpus.swap(0, Relaxed))
                | ours_cpus.get(&tid).copied().unwrap_or(0);
            rows.push((
                tid,
                ms(d_cycles),
                d_times,
                d,
                affinity(s.handle),
                cpus,
                s.name.clone(),
                s.start.clone(),
            ));
        }
        if n == 0 {
            continue;
        }
        if critical() {
            critical_line(&rows, wall.as_secs_f64() * 1000.0 / fr, fr, per_ms);
        }
        if !counts() {
            continue;
        }
        // 100 ns units to ms per frame.
        let hns = |t: u64| t as f64 / 1e4 / fr;

        // Fence waits, all threads.
        let mut fence = String::new();
        let mut waiters: Vec<_> = rows.iter().filter(|r| r.3[KINDS + 1] > 0).collect();
        waiters.sort_by(|a, b| b.3[KINDS + 2].cmp(&a.3[KINDS + 2]));
        let (waits, waited): (u64, u64) = rows
            .iter()
            .fold((0, 0), |a, r| (a.0 + r.3[KINDS + 1], a.1 + r.3[KINDS + 2]));
        for r in waiters.iter().take(4) {
            let _ = write!(
                fence,
                " | #{}: {:.1} waits, {:.2} ms",
                r.0,
                r.3[KINDS + 1] as f64 / fr,
                ms(r.3[KINDS + 2])
            );
        }
        tracing::info!(
            "card memory waits per frame (VICTORY_NATIVE_COUNTS; new memory made resident and waited for until mapped, by              where it is made and the kind of thread): {}",
            crate::host::memory_waits(fr)
        );
        tracing::info!(
            "title fence waits per frame (VICTORY_NATIVE_COUNTS; the title's own monitorx/mwaitx loop on a fence's value, from \
             the ask to the signal that reached it; counted by a timeline as the thread's own time): {:.1} waits, {:.2} ms{fence}",
            waits as f64 / fr,
            ms(waited)
        );
        crate::overlay::put(crate::overlay::FENCE, ms(waited));

        // Faults.
        let p = process_faults();
        let s = system_faults();
        let mut text = String::new();
        let mut kinds = [0u64; KINDS];
        let mut handler = 0u64;
        for r in &rows {
            for (k, n) in kinds.iter_mut().enumerate() {
                *n += r.3[k];
            }
            handler += r.3[KINDS];
        }
        for (k, name) in KIND_NAMES.iter().enumerate() {
            let _ = write!(text, "{name} {:.1}, ", kinds[k] as f64 / fr);
        }
        let mut codes = String::new();
        for (i, (c, n)) in PASSED.iter().enumerate() {
            let now = n.load(Relaxed);
            let d = now.wrapping_sub(passed[i]);
            passed[i] = now;
            if d > 0 {
                let _ = write!(codes, " {:#x} {:.1}", c.load(Relaxed), d as f64 / fr);
            }
        }
        let mut by_thread: Vec<_> = rows.iter().filter(|r| r.3[KINDS] > 0).collect();
        by_thread.sort_by(|a, b| b.3[KINDS].cmp(&a.3[KINDS]));
        let mut threads = String::new();
        for r in by_thread.iter().take(4) {
            let n: u64 = r.3[..KINDS].iter().sum();
            let _ = write!(
                threads,
                " #{}{}: {:.1} in {:.3} ms;",
                r.0,
                if title_thread(&r.6, &r.7) {
                    " (title)"
                } else {
                    ""
                },
                n as f64 / fr,
                ms(r.3[KINDS])
            );
        }
        let mut flush = String::new();
        for (i, name) in ["write-watch resets", "guards set"].iter().enumerate() {
            let [calls, units] = [0, 1].map(|j| {
                let now = FLUSHES[i][j].load(Relaxed);
                let d = now.wrapping_sub(flushes[i][j]);
                flushes[i][j] = now;
                d
            });
            let _ = write!(
                flush,
                "{name} {:.1} ({:.0} {}), ",
                calls as f64 / fr,
                units as f64 / fr,
                ["pages", "blocks"][i]
            );
        }
        let [lw_n, lw_ns] = [0, 1].map(|i| {
            let now = LOCK_WAITS[i].load(Relaxed);
            let d = now.wrapping_sub(lock_waits[i]);
            lock_waits[i] = now;
            d
        });
        let [m_n, m_t, mt_n, mt_t] = [0, 1, 2, 3].map(|i| {
            let now = MAPPING[i].load(Relaxed);
            let d = now.wrapping_sub(mapping[i]);
            mapping[i] = now;
            d
        });
        let system_text = match (system, s) {
            (Some(a), Some(b)) => {
                let d: [f64; 7] =
                    std::array::from_fn(|i| b[i].wrapping_sub(a[i]) as u32 as f64 / fr);
                format!(
                    "the system's: all {:.0}, demand zero {:.0}, transition {:.0}, copy-on-write {:.0}, cache transition {:.0}, \
                     page reads {:.1}; available {} MB",
                    d[1],
                    d[5],
                    d[3],
                    d[2],
                    d[4],
                    d[6],
                    b[0] * 4 / 1024
                )
            }
            _ => "the system's: not known".into(),
        };
        tracing::info!(
            "faults per frame (VICTORY_NATIVE_COUNTS): our handler {text}{:.3} ms inside it | busiest in it:{threads} | passed on \
             by code:{codes} | waits for the guards' lock in it {:.1}, {:.3} ms | page-mapping calls {:.1}, {:.3} ms \
             (on threads without a name, the title's: {:.1}, {:.3} ms) | the process's page faults {:.0} (all kinds), working set {} MB (minimum {} MB, \
             VICTORY_WORKING_SET) | {system_text} | TLB flushes of ours: \
             {flush}",
            ms(handler),
            lw_n as f64 / fr,
            lw_ns as f64 / 1e6 / fr,
            m_n as f64 / fr,
            ms(m_t),
            mt_n as f64 / fr,
            ms(mt_t),
            p.0.wrapping_sub(process.0) as f64 / fr,
            p.1 >> 20,
            crate::workset::minimum_mb(),
        );
        (process, system) = (p, s);

        // Title threads.
        let mut title: Vec<_> = rows.iter().filter(|r| title_thread(&r.6, &r.7)).collect();
        title.sort_by(|a, b| b.1.total_cmp(&a.1));
        let ours_cores = cores(ours_mask);
        let mut text = String::new();
        for r in title.iter().take(8) {
            let pinned = cores(r.4);
            let _ = write!(
                text,
                " | #{}: cpu {:.1} (user {:.1}, kernel {:.1}), pinned to {} ({} cores, {} of them where our busy threads were \
                 seen), seen on {}",
                r.0,
                r.1,
                hns(r.2.1),
                hns(r.2.0),
                mask_text(r.4),
                pinned.count_ones(),
                (pinned & ours_cores).count_ones(),
                mask_text(r.5)
            );
            if r.3[KINDS + 1] > 0 {
                let _ = write!(text, ", fence waits {:.2} ms", ms(r.3[KINDS + 2]));
            }
        }
        tracing::info!(
            "title threads per frame (VICTORY_NATIVE_COUNTS; ms of {:.1}; cpu = processor time, user/kernel = the system's times; \
             core = processor / 2): our busy threads seen on {}{text}",
            wall.as_secs_f64() * 1000.0 / fr,
            mask_text(ours_mask)
        );

        // Regions.
        let r = REGIONS.read().unwrap_or_else(|e| e.into_inner());
        let mut text = String::new();
        for o in r.iter() {
            let now: [u64; 3] = std::array::from_fn(|i| o.seen[i].load(Relaxed));
            let was = regions.insert(o.at, now).unwrap_or([0; 3]);
            let d: [f64; 3] = std::array::from_fn(|i| now[i].wrapping_sub(was[i]) as f64 / fr);
            let _ = write!(
                text,
                " | {:#x}+{} MB (protection {:#x}, kind {:#x}, flags {:#x}{}): {:.1} askings, {:.0} MB asked, {:.0} pages found",
                o.at,
                o.len >> 20,
                o.asked.0,
                o.asked.1,
                o.asked.2,
                if o.large { ", 2 MiB pages" } else { "" },
                d[0],
                d[1] / f64::from(1 << 20),
                d[2]
            );
        }
        drop(r);
        tracing::info!(
            "title regions per frame (VICTORY_NATIVE_COUNTS; the title's allocations of 16 MB and more, kind as the title asked \
             it, and the write watch's askings of each){text}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fence_wait_lasts_from_the_ask_to_the_signal() {
        let fence = 0x1234_5000usize;
        fence_asked(fence, 5, 6, 1);
        // Not counted: not blocking, reached, too far ahead.
        fence_asked(fence, 5, 6, 0);
        fence_asked(fence, 5, 5, 1);
        fence_asked(fence, 5, 500, 1);
        let s = slot(current_tid()).unwrap();
        assert_eq!(s.waits.load(Relaxed), 1);
        fence_set(fence, 5);
        assert_eq!(s.pending[0].load(Relaxed), fence as u64, "not reached yet");
        fence_set(fence, 6);
        assert_eq!(s.pending[0].load(Relaxed), 0);
    }

    #[test]
    fn a_write_fault_costs_something_outside_the_handler() {
        let (dispatch, protect) = fault_round_trip();
        assert!(dispatch > 0.0 && protect > 0.0);
    }

    #[test]
    fn cores_are_pairs_of_processors() {
        assert_eq!(cores(0x3fff), 0x7f);
        assert_eq!(cores(0x1f00), 0x70);
        assert_eq!(mask_text(0x2000), "13");
    }
}
