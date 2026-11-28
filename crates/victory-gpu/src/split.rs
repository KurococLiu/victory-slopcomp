//! Where each thread's frame goes (`threads per frame` line, every build,
//! counting only): its processor time, the time it stood in waits of ours
//! by kind, the time in the title's list calls, and the rest, which is the
//! time it was blocked in waits that are not ours (the system's events,
//! locks, sleeps; the title's own).
//!
//! Every thread of the process is looked at once a second by a thread of
//! ours (`victory-split`), so the frame paths pay nothing for it: its
//! processor time is the system's count of its cycles. The waits of ours and
//! the list calls are counted on the thread itself, into counters only it
//! writes (a load and a store, no locked add; the list calls are 48,000 a
//! frame), in the processor's time-stamp ticks.
//!
//! (Ported from our local/cf-waits d3252879 to Vice-Tay; the line ends with
//! a sum by group, for gaps\judge.ps1: the submitting thread, the
//! translators, relay and landing, the wide pool, the memory-update pool,
//! other threads of ours, the title's threads, and the process.)

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// What a thread's time is counted as.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    /// The title's frame wait (`crate::frame::wait`).
    Frame,
    /// A present waiting for the line (`crate::queue::behind::present`).
    Present,
    /// A submission waiting for room in the line.
    Room,
    /// Waiting for the line to send what it has (`behind::drain`).
    Drain,
    /// Waiting for flights to be settled (`Host::settle`).
    Settle,
    /// A blocking fence wait (no event).
    Fence,
    /// Inside the title's list calls (written down, `list::thin`).
    Lists,
    /// Inside `queue::execute`.
    Execute,
    /// The thread that serves the line, doing an entry of it.
    Jobs,
    /// That thread with nothing in the line.
    Empty,
    /// That thread with the line standing at something (lists not
    /// translated yet, a fence, a value).
    Stands,
    /// A thread of ours translating list calls.
    Translate,
    /// A thread that translates list calls with none to translate
    /// (`list::thin`).
    Idle,
}
const KINDS: usize = 13;
const NAMES: [&str; KINDS] = [
    "frame wait",
    "present",
    "room",
    "drain",
    "settle",
    "fence",
    "lists",
    "execute",
    "jobs",
    "line empty",
    "line stands",
    "translate",
    "no lists",
];
/// Of them, the ones the thread waits in (no processor time).
const WAITS: [bool; KINDS] = [
    true, true, true, true, true, true, false, false, false, true, true, false, true,
];
/// Counts kept beside the times: list calls, `GetCompletedValue` calls.
const CALLS: usize = KINDS;
const POLLS: usize = KINDS + 1;

struct Counters {
    tid: u32,
    /// Ticks by kind, then the counts; only the thread writes them.
    c: [AtomicU64; KINDS + 2],
    /// The logical processors (of the first 64) it was seen on since the
    /// last look, when a time of a kind other than list calls ended.
    cpus: AtomicU64,
    /// The same, for `crate::native`'s look (and every 64th list call).
    cpus_native: AtomicU64,
}

static ALL: Mutex<Vec<&'static Counters>> = Mutex::new(Vec::new());

thread_local! {
    static MINE: Cell<Option<&'static Counters>> = const { Cell::new(None) };
}

fn mine() -> &'static Counters {
    MINE.get().unwrap_or_else(|| {
        // SAFETY: a plain query.
        let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        // (Kept for the process's life: a few hundred bytes a thread.)
        let c: &'static Counters = Box::leak(Box::new(Counters {
            tid,
            c: [const { AtomicU64::new(0) }; KINDS + 2],
            cpus: AtomicU64::new(0),
            cpus_native: AtomicU64::new(0),
        }));
        ALL.lock().unwrap_or_else(|e| e.into_inner()).push(c);
        MINE.set(Some(c));
        start();
        c
    })
}

#[inline]
fn bump(i: usize, n: u64) {
    let mine = mine();
    let c = &mine.c[i];
    c.store(c.load(Relaxed).wrapping_add(n), Relaxed);
    // (Not at the 48,000 list calls a frame.)
    if i != Kind::Lists as usize && i < KINDS {
        // SAFETY: a plain query.
        let cpu = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessorNumber() };
        if cpu < 64 {
            mine.cpus.fetch_or(1 << cpu, Relaxed);
            mine.cpus_native.fetch_or(1 << cpu, Relaxed);
        }
    } else if i == CALLS && mine.c[CALLS].load(Relaxed) % 64 == 0 && crate::native::on() {
        // Every 64th list call, for `crate::native` (the title's
        // recording threads).
        // SAFETY: a plain query.
        let cpu = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessorNumber() };
        if cpu < 64 {
            mine.cpus_native.fetch_or(1 << cpu, Relaxed);
        }
    }
}

/// The logical processors each thread that counts here was seen on since
/// the last call, by thread id (`crate::native`).
pub(crate) fn cpus_seen() -> HashMap<u32, u64> {
    ALL.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|c| (c.tid, c.cpus_native.swap(0, Relaxed)))
        .collect()
}

/// The time-stamp counter.
#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) fn ticks() -> u64 {
    // SAFETY: reads the time-stamp counter; every x86-64 has it.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Nanoseconds since the first call, where there is no time-stamp counter.
#[cfg(not(target_arch = "x86_64"))]
#[inline]
pub(crate) fn ticks() -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// Counts the time from now until it is dropped as `kind`.
pub(crate) struct Timed(Kind, u64);

impl Drop for Timed {
    #[inline]
    fn drop(&mut self) {
        bump(self.0 as usize, ticks().wrapping_sub(self.1));
    }
}

#[inline]
pub(crate) fn timed(kind: Kind) -> Timed {
    Timed(kind, ticks())
}

/// `ticks` ticks of `kind` (from [`ticks`]), and a list call if it is
/// [`Kind::Lists`].
#[inline]
pub(crate) fn add(kind: Kind, ticks: u64) {
    bump(kind as usize, ticks);
    if matches!(kind, Kind::Lists) {
        bump(CALLS, 1);
    }
}

/// The title asked a fence for its value.
#[inline]
pub(crate) fn polled() {
    bump(POLLS, 1);
}

/// At a present: submissions and presents in the line not given to the host
/// yet.
static AT_PRESENT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

pub(crate) fn at_present(queued: u64) {
    AT_PRESENT[0].fetch_add(queued, Relaxed);
    AT_PRESENT[1].fetch_add(1, Relaxed);
}

/// Starts the thread that writes the line, once.
fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("victory-split".into())
            .spawn(report);
    });
}

struct Seen {
    handle: windows_sys::Win32::Foundation::HANDLE,
    name: String,
    /// Where it began ([`start_of`]), asked once.
    start: Option<String>,
    cycles: u64,
    counts: [u64; KINDS + 2],
}

/// A set of logical processors as the line says it: how many on each half
/// (Windows numbers the 9950X3D's first CCD 0-15, the second 16-31; on
/// other parts the halves are only halves), and which, if few.
fn cpus_text(mask: u64) -> String {
    if mask == 0 {
        return String::new();
    }
    let all: Vec<u32> = (0..64).filter(|i| mask & (1 << i) != 0).collect();
    let low = all.iter().filter(|&&i| i < 16).count();
    let listed = if all.len() <= 6 {
        format!(
            " ({})",
            all.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
        )
    } else {
        String::new()
    };
    format!(
        ", on {} cpus: {low} of 0-15, {} of 16+{listed}",
        all.len(),
        all.len() - low
    )
}

/// The groups of the line's sum (`gaps\judge.ps1` reads them by these names).
const GROUPS: [&str; 8] = ["submit", "translate", "relay", "wide", "under", "ours", "title", "system"];

/// The group of a thread by its name (`<name>#<tid>`) and where it began
/// ([`start_of`]). A thread not named as one of ours is the title's when it
/// began in one of its images (our loader names them
/// `victory-image-<hash>.dll`), in `gta6.exe`, or outside every module the
/// system knows; ours when it began in `victory.exe`; else the system's (the
/// driver's, the runtime DLLs').
pub(crate) fn group(name: &str, start: &str) -> usize {
    let name = name.split('#').next().unwrap_or("");
    match name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '-' || c == ' ') {
        "victory-submit" => return 0,
        "victory-list" => return 1,
        "victory-relay" | "victory-land" | "victory-late-wait" => return 2,
        "victory-wide" => return 3,
        "victory-under" => return 4,
        "dstorage" | "mapping" => return 5,
        n if n.starts_with("victory") => return 5,
        _ => {}
    }
    let start = start.to_ascii_lowercase();
    if !start.contains('+') || start.starts_with("victory-image-") || start.starts_with("gta6") {
        6
    } else if start.starts_with("victory.exe") {
        5
    } else {
        7
    }
}

/// The process's thread ids.
pub(crate) fn threads() -> Vec<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    let mut ids = Vec::new();
    // SAFETY: plain calls; the entry is sized as asked.
    unsafe {
        let pid = GetCurrentProcessId();
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap == INVALID_HANDLE_VALUE {
            return ids;
        }
        let mut e: THREADENTRY32 = std::mem::zeroed();
        e.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut ok = Thread32First(snap, &mut e);
        while ok != 0 {
            if e.th32OwnerProcessID == pid {
                ids.push(e.th32ThreadID);
            }
            ok = Thread32Next(snap, &mut e);
        }
        CloseHandle(snap);
    }
    ids
}

pub(crate) fn name_of(handle: windows_sys::Win32::Foundation::HANDLE) -> String {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::System::Threading::GetThreadDescription;
    let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: an open thread; the system allocates the text, freed below.
    unsafe {
        if GetThreadDescription(handle, &mut text) < 0 || text.is_null() {
            return String::new();
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let name = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        name
    }
}

/// The calling thread's description (empty: none, as the title's threads).
pub(crate) fn name_of_current() -> String {
    // SAFETY: the pseudo handle of the calling thread.
    name_of(unsafe { windows_sys::Win32::System::Threading::GetCurrentThread() })
}

/// Where the thread began: `module+offset`, or the bare address outside a
/// module the system knows (the title's image is mapped by our loader).
pub(crate) fn start_of(handle: windows_sys::Win32::Foundation::HANDLE) -> String {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleA, GetModuleHandleExW, GetProcAddress,
    };
    type Query = unsafe extern "system" fn(
        windows_sys::Win32::Foundation::HANDLE,
        u32,
        *mut core::ffi::c_void,
        u32,
        *mut u32,
    ) -> i32;
    static QUERY: std::sync::OnceLock<Option<Query>> = std::sync::OnceLock::new();
    // SAFETY: ntdll is loaded in every process; the export has this
    // signature.
    let query = *QUERY.get_or_init(|| unsafe {
        let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
        GetProcAddress(ntdll, c"NtQueryInformationThread".as_ptr().cast())
            .map(|f| std::mem::transmute::<_, Query>(f))
    });
    let Some(query) = query else {
        return String::new();
    };
    let mut start = 0usize;
    // SAFETY: an open thread; class 9 (ThreadQuerySetWin32StartAddress)
    // writes a pointer.
    if unsafe {
        query(
            handle,
            9,
            (&raw mut start).cast(),
            size_of::<usize>() as u32,
            std::ptr::null_mut(),
        )
    } < 0
        || start == 0
    {
        return String::new();
    }
    let mut module = std::ptr::null_mut();
    // SAFETY: an address looked up, no reference taken; the name buffer is
    // ours.
    unsafe {
        if GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            start as *const u16,
            &mut module,
        ) != 0
        {
            let mut name = [0u16; 260];
            let n = GetModuleFileNameW(module, name.as_mut_ptr(), name.len() as u32) as usize;
            let path = String::from_utf16_lossy(&name[..n]);
            let file = path.rsplit('\\').next().unwrap_or(&path).to_owned();
            return format!("{file}+{:#x}", start - module as usize);
        }
    }
    format!("{start:#x}")
}

pub(crate) fn cycles_of(handle: windows_sys::Win32::Foundation::HANDLE) -> u64 {
    let mut cycles = 0u64;
    // SAFETY: an open thread and a place for the count.
    unsafe {
        windows_sys::Win32::System::WindowsProgramming::QueryThreadCycleTime(handle, &mut cycles)
    };
    cycles
}

/// The thread of the line: once a second, every thread's processor time and
/// counters since the last look, the busiest first.
fn report() {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenThread, THREAD_QUERY_INFORMATION, THREAD_QUERY_LIMITED_INFORMATION,
    };
    let mut seen: HashMap<u32, Seen> = HashMap::new();
    let (mut at, mut at_ticks, mut frames) = (Instant::now(), ticks(), crate::queue::presented());
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let (now, now_ticks, now_frames) = (Instant::now(), ticks(), crate::queue::presented());
        let wall = now - at;
        // Ticks a millisecond, from this second itself.
        let per_ms = now_ticks.wrapping_sub(at_ticks) as f64 / (wall.as_secs_f64() * 1000.0);
        let n = now_frames.saturating_sub(frames);
        (at, at_ticks, frames) = (now, now_ticks, now_frames);
        let counters: HashMap<u32, [u64; KINDS + 2]> = ALL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|c| (c.tid, std::array::from_fn(|i| c.c[i].load(Relaxed))))
            .collect();
        let cpus: HashMap<u32, u64> = ALL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|c| (c.tid, c.cpus.swap(0, Relaxed)))
            .collect();
        let ids = threads();
        seen.retain(|tid, s| {
            let alive = ids.contains(tid);
            if !alive {
                // SAFETY: our handle.
                unsafe { CloseHandle(s.handle) };
            }
            alive
        });
        // (ms per frame) cpu, waits of ours, the kinds, the counts; name;
        // the processors it was seen on; where it began.
        let mut rows: Vec<(f64, f64, [f64; KINDS + 2], String, u64, String)> = Vec::new();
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
                    start: None,
                    cycles: 0,
                    counts: [0; KINDS + 2],
                }
            });
            if s.handle.is_null() {
                continue;
            }
            if s.name.is_empty() {
                s.name = name_of(s.handle);
            }
            if s.start.is_none() {
                s.start = Some(start_of(s.handle));
            }
            let cycles = cycles_of(s.handle);
            let counts = counters.get(&tid).copied().unwrap_or([0; KINDS + 2]);
            let (d_cycles, d): (u64, [u64; KINDS + 2]) = (
                cycles.wrapping_sub(s.cycles),
                std::array::from_fn(|i| counts[i].wrapping_sub(s.counts[i])),
            );
            (s.cycles, s.counts) = (cycles, counts);
            if fresh || n == 0 {
                continue;
            }
            let frames = n as f64;
            let kinds: [f64; KINDS + 2] = std::array::from_fn(|i| {
                if i < KINDS {
                    d[i] as f64 / per_ms / frames
                } else {
                    d[i] as f64 / frames
                }
            });
            let cpu = d_cycles as f64 / per_ms / frames;
            let waits: f64 = (0..KINDS).filter(|&i| WAITS[i]).map(|i| kinds[i]).sum();
            let name = if s.name.is_empty() {
                format!("#{tid}")
            } else {
                format!("{}#{tid}", s.name)
            };
            let start = s.start.clone().unwrap_or_default();
            rows.push((
                cpu,
                waits,
                kinds,
                name,
                cpus.get(&tid).copied().unwrap_or(0),
                start,
            ));
        }
        if n == 0 {
            continue;
        }
        let frames = n as f64;
        let frame_ms = wall.as_secs_f64() * 1000.0 / frames;
        rows.sort_by(|a, b| (b.0 + b.1).total_cmp(&(a.0 + a.1)));
        let mut text = String::new();
        let mut shown = 0;
        let mut rest = (0usize, 0.0f64);
        // Of the rest, by where they began: threads and cpu.
        let mut starts: HashMap<&str, (usize, f64)> = HashMap::new();
        for (cpu, waits, kinds, name, on, start) in &rows {
            if shown >= 16 || cpu + waits < 1.0 {
                rest.0 += 1;
                rest.1 += cpu;
                let e = starts.entry(start.as_str()).or_default();
                (e.0, e.1) = (e.0 + 1, e.1 + cpu);
                continue;
            }
            shown += 1;
            use std::fmt::Write;
            let _ = write!(text, " | {name}: cpu {cpu:.1}");
            for i in (0..KINDS).filter(|&i| kinds[i] >= 0.05) {
                let _ = write!(text, ", {} {:.1}", NAMES[i], kinds[i]);
            }
            if kinds[CALLS] >= 1.0 {
                let _ = write!(text, ", {:.0} list calls", kinds[CALLS]);
            }
            if kinds[POLLS] >= 1.0 {
                let _ = write!(text, ", {:.0} fence polls", kinds[POLLS]);
            }
            let _ = write!(
                text,
                ", blocked elsewhere {:.1}{}",
                (frame_ms - cpu - waits).max(0.0),
                cpus_text(*on)
            );
            if name.starts_with('#') && !start.is_empty() {
                let _ = write!(text, ", began at {start}");
            }
        }
        let mut starts: Vec<(&str, (usize, f64))> = starts.into_iter().collect();
        starts.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
        let starts: Vec<String> = starts
            .iter()
            .take(6)
            .map(|(start, (n, cpu))| {
                format!(
                    "{n} began at {} cpu {cpu:.1}",
                    if start.is_empty() { "?" } else { start }
                )
            })
            .collect();
        // By group (every thread, listed or not): cpu ms per frame.
        let mut groups = [0.0f64; GROUPS.len()];
        for (cpu, _, _, name, _, start) in &rows {
            groups[group(name, start)] += cpu;
        }
        let total: f64 = groups.iter().sum();
        crate::overlay::put(crate::overlay::TRANSLATE, groups[1]);
        use std::fmt::Write;
        let mut by_group = String::new();
        for (g, cpu) in GROUPS.iter().zip(groups) {
            let _ = write!(by_group, "{g} {cpu:.1}, ");
        }
        let [queued, presents] = [0, 1].map(|i| AT_PRESENT[i].swap(0, Relaxed));
        tracing::info!(
            "threads per frame (ms of {:.1}, {} frames; cpu = processor time, the waits of ours by kind, lists/execute/jobs/translate = \
             time inside them; blocked elsewhere = waits not ours): line at a present {:.1} unsent{text} | {} more threads: cpu {:.1} \
             (by where they began, the busiest: {}) | cpu by group: {by_group}total {total:.1}",
            frame_ms,
            n,
            queued as f64 / presents.max(1) as f64,
            rest.0,
            rest.1,
            starts.join("; "),
        );
    }
}
