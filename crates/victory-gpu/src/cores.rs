//! Which processors our own threads run on, where a processor has two kinds
//! of cores. `cpu_sets` and `keep_on_fast_cores` are fxceless/victory-fork's
//! (`framelog.rs`, commit 0b0074e0, GPL-3.0-or-later, as this).

/// The system's processor sets of group 0: each one's id, its efficiency
/// class (higher is faster) and its core (which two of them may share).
fn cpu_sets() -> Vec<(u32, u8, u8)> {
    use windows_sys::Win32::System::SystemInformation::{GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    let ok = unsafe { GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), bytes, &mut bytes, GetCurrentProcess(), 0) };
    let mut sets = Vec::new();
    let mut at = 0usize;
    while ok != 0 && at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe { &*(buffer.as_ptr().cast::<u8>().add(at).cast::<SYSTEM_CPU_SET_INFORMATION>()) };
        if info.Size == 0 {
            break;
        }
        // SAFETY: the record's type is CpuSet (the only one there is).
        let set = unsafe { &info.Anonymous.CpuSet };
        if set.Group == 0 {
            sets.push((set.Id, set.EfficiencyClass, set.CoreIndex));
        }
        at += info.Size as usize;
    }
    sets
}

/// The bytes of the last-level cache each processor set of group 0 shares,
/// by set id (none known: empty).
fn l3_of_sets() -> Vec<(u32, u32)> {
    use windows_sys::Win32::System::SystemInformation::{
        GetLogicalProcessorInformationEx, GetSystemCpuSetInformation, RelationCache, SYSTEM_CPU_SET_INFORMATION,
        SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // The largest cache of each logical processor of group 0, by its index.
    let mut by_processor = [0u32; 64];
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetLogicalProcessorInformationEx(RelationCache, std::ptr::null_mut(), &mut bytes) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    let ok = unsafe { GetLogicalProcessorInformationEx(RelationCache, buffer.as_mut_ptr().cast(), &mut bytes) };
    let mut at = 0usize;
    while ok != 0 && at + size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe { &*(buffer.as_ptr().cast::<u8>().add(at).cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>()) };
        if info.Size == 0 {
            break;
        }
        if info.Relationship == RelationCache {
            // SAFETY: a cache record (asked for), with at least its first group mask.
            let cache = unsafe { &info.Anonymous.Cache };
            let mask = unsafe { cache.Anonymous.GroupMask };
            if mask.Group == 0 {
                for (p, size) in by_processor.iter_mut().enumerate() {
                    if mask.Mask >> p & 1 != 0 {
                        *size = (*size).max(cache.CacheSize);
                    }
                }
            }
        }
        at += info.Size as usize;
    }
    // Processor indices to set ids.
    let mut bytes = 0u32;
    // SAFETY: as for `cpu_sets`.
    unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above.
    let ok = unsafe { GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), bytes, &mut bytes, GetCurrentProcess(), 0) };
    let mut sizes = Vec::new();
    let mut at = 0usize;
    while ok != 0 && at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe { &*(buffer.as_ptr().cast::<u8>().add(at).cast::<SYSTEM_CPU_SET_INFORMATION>()) };
        if info.Size == 0 {
            break;
        }
        // SAFETY: the record's type is CpuSet (the only one there is).
        let set = unsafe { &info.Anonymous.CpuSet };
        if set.Group == 0 && let Some(&size) = by_processor.get(set.LogicalProcessorIndex as usize) {
            sizes.push((set.Id, size));
        }
        at += info.Size as usize;
    }
    sizes
}

/// Whether the cores of the largest last-level cache count as the fast
/// ones where all cores are of one class (`VICTORY_CACHE_CORES=0`: not).
/// On a processor with two core complexes of which one has the stacked cache
/// (Ryzen 7900X3D, 7950X3D, 9900X3D, 9950X3D) every core reports the same
/// efficiency class, so nothing was asked for: our threads ran on either
/// complex. Their work (compares, hashes, copies of tens of megabytes a
/// frame) is the kind the larger cache serves. Nothing changes on a processor
/// whose caches are all alike, or with two kinds of cores.
fn cache_cores() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_CACHE_CORES") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CACHE_CORES").is_none_or(|v| v != "0"))
}

/// The sets of the fastest class, if there are slower ones too.
fn fast_by_class(sets: &[(u32, u8, u8)]) -> Vec<u32> {
    let best = sets.iter().map(|c| c.1).max().unwrap_or(0);
    let fast: Vec<u32> = sets.iter().filter(|c| c.1 == best).map(|c| c.0).collect();
    if fast.len() == sets.len() { Vec::new() } else { fast }
}

/// The sets on the largest last-level cache (`l3`: bytes by set id), if
/// another one is smaller and the largest serves at least eight sets.
fn fast_by_cache(sets: &[(u32, u8, u8)], l3: &[(u32, u32)]) -> Vec<u32> {
    let size = |id: u32| l3.iter().find(|s| s.0 == id).map_or(0, |s| s.1);
    let sizes: Vec<u32> = sets.iter().map(|s| size(s.0)).collect();
    let (Some(&most), Some(&least)) = (sizes.iter().max(), sizes.iter().min()) else {
        return Vec::new();
    };
    if least == 0 || least == most {
        return Vec::new();
    }
    let fast: Vec<u32> = sets.iter().filter(|s| size(s.0) == most).map(|s| s.0).collect();
    if fast.len() < 8 { Vec::new() } else { fast }
}

/// The fast sets: those of the fastest class if there are slower ones, else
/// those of the largest cache ([`cache_cores`]). `now`: as things are at this
/// moment (else whether there could be any, for threads to ask at all).
fn fast_sets(sets: &[(u32, u8, u8)], now: bool) -> Vec<u32> {
    let by_class = fast_by_class(sets);
    if !by_class.is_empty() || (now && !cache_cores()) {
        return by_class;
    }
    static L3: std::sync::OnceLock<Vec<(u32, u32)>> = std::sync::OnceLock::new();
    fast_by_cache(sets, L3.get_or_init(l3_of_sets))
}

fn fast_of(sets: &[(u32, u8, u8)]) -> Vec<u32> {
    fast_sets(sets, true)
}

/// The sets of one fast core of the last, and all the others, for
/// [`lane_core`]; `None` with fewer than six fast cores.
fn one_core(sets: &[(u32, u8, u8)]) -> Option<(Vec<u32>, Vec<u32>)> {
    let best = sets.iter().map(|c| c.1).max()?;
    let mut cores: Vec<u8> = sets.iter().filter(|c| c.1 == best).map(|c| c.2).collect();
    cores.sort_unstable();
    cores.dedup();
    let core = *cores.last().filter(|_| cores.len() >= 6)?;
    let of = |own: bool| sets.iter().filter(|c| (c.2 == core) == own).map(|c| c.0).collect();
    Some((of(true), of(false)))
}

/// Whether the submitting thread has a fast core to itself, as far as this
/// process goes (`VICTORY_LANE_CORE=1`): nothing else of it runs on the
/// core's two threads. It was the one a frame waited for (94 % of it in a
/// street), and shared its core's units with whatever ran beside it.
fn lane_core() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_LANE_CORE") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LANE_CORE").is_some_and(|v| v == "1"))
}

/// Threads that asked: a handle of each, and whether it is the submitting one.
static ASKED: std::sync::Mutex<Vec<(usize, bool)>> = std::sync::Mutex::new(Vec::new());

/// What the threads of the process, and those that asked, are told now
/// ([`lane_core`], which may have changed).
pub(crate) fn settle() {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessDefaultCpuSets, SetThreadSelectedCpuSets};
    if stage() == 0 {
        return;
    }
    let sets = cpu_sets();
    let fast = fast_of(&sets);
    let one = one_core(&sets).filter(|_| lane_core());
    let mut others: Vec<u32> = one.as_ref().map_or(Vec::new(), |o| o.1.clone());
    let mut helpers: Vec<u32> = match &one {
        Some((own, _)) => fast.iter().copied().filter(|id| !own.contains(id)).collect(),
        None => fast.clone(),
    };
    let lane = one.as_ref().map(|o| o.0.as_slice());
    title::apply(&sets, &fast, lane, &mut others, &mut helpers);
    let null = std::ptr::null::<u32>();
    // SAFETY: our own process and the system's own set ids (none: all).
    unsafe {
        let at = if others.is_empty() { null } else { others.as_ptr() };
        SetProcessDefaultCpuSets(GetCurrentProcess(), at, others.len() as u32);
    }
    for &(thread, lane) in ASKED.lock().unwrap_or_else(|e| e.into_inner()).iter() {
        let sets = match &one {
            Some((own, _)) if lane => own,
            _ => &helpers,
        };
        // SAFETY: a handle kept open, and the system's own set ids.
        unsafe { SetThreadSelectedCpuSets(thread as _, sets.as_ptr(), sets.len() as u32) };
    }
    tracing::info!(on = one.is_some(), core = ?one.as_ref().map(|o| &o.0), "the submitting thread has a core of its own (VICTORY_LANE_CORE)");
    tracing::info!(
        fast = fast.len(),
        of = sets.len(),
        by_cache = fast_by_class(&sets).is_empty() && !fast.is_empty(),
        threads = ASKED.lock().unwrap_or_else(|e| e.into_inner()).len(),
        "our threads' processors (VICTORY_CACHE_CORES)"
    );
}

/// `VICTORY_FAST_CORES`: 0: no thread asks; 1: the threads a frame waits for
/// one by one; 2 (the default): the threads they share their work with too;
/// 3: those that work beside the rest as well (lists translated, descriptors
/// made): more threads by then than the fast cores run at a time, while the
/// slow ones stood idle.
fn stage() -> u32 {
    static STAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *STAGE.get_or_init(|| std::env::var("VICTORY_FAST_CORES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(2))
}

/// Asks the system to run the calling thread, which a frame waits for, on
/// the fast cores only, where the processor has two kinds. That fork's submit
/// thread was found on a slow one in 1,529 looks of 24,021. (A selection of
/// processors is a preference the scheduler keeps unless nothing of it is
/// free.) The title's threads are not asked for.
pub(crate) fn keep_on_fast_cores(what: &str) {
    ask(what, 1);
}

/// [`keep_on_fast_cores`] for one of the threads a submission's preparing or
/// a landing shares its work with.
pub(crate) fn keep_helper_on_fast_cores(what: &str) {
    ask(what, 2);
}

/// [`keep_on_fast_cores`] for one of many threads whose work is ahead of what
/// a frame waits for.
pub(crate) fn keep_many_on_fast_cores(what: &str) {
    ask(what, 3);
}

fn ask(what: &str, from: u32) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThreadId, OpenThread, THREAD_SET_LIMITED_INFORMATION,
    };
    if stage() < from {
        return;
    }
    static FAST: std::sync::OnceLock<(Vec<u32>, usize)> = std::sync::OnceLock::new();
    let (fast, of) = FAST.get_or_init(|| {
        let sets = cpu_sets();
        // (whether there can be fast sets at all: `VICTORY_CACHE_CORES` may
        // change while the title runs, and `settle` follows it)
        (fast_sets(&sets, false), sets.len())
    });
    // All alike (or nothing known): nothing to ask for.
    if fast.is_empty() {
        return;
    }
    // SAFETY: our own thread; the handle stays open.
    let thread = unsafe { OpenThread(THREAD_SET_LIMITED_INFORMATION, 0, GetCurrentThreadId()) };
    if thread.is_null() {
        tracing::warn!(what, error = %std::io::Error::last_os_error(), "the thread could not be kept on the fast cores");
        return;
    }
    ASKED.lock().unwrap_or_else(|e| e.into_inner()).push((thread as usize, what == "victory-submit"));
    title::start();
    crate::workset::start();
    settle();
    tracing::info!(what, fast = fast.len(), of, "the thread is kept on the fast cores (VICTORY_FAST_CORES=0: not)");
}

/// `VICTORY_TITLE_CORES` (a `crate::flip::Pair`, safe to change while the
/// title runs): which cores the title's threads have to themselves.
///
/// The title pins its threads itself (`SetThreadGroupAffinity`, passed
/// through to the host): the console's 14 hardware threads are this host's
/// processors 0-13, cores 0-6 of the stacked-cache complex (in a cf-threads
/// run: its frame pacer 0x3fff, job workers 0xff, recording threads 0x1f00,
/// audio 0x2000). `VICTORY_CACHE_CORES` (on by default) asks for our busy
/// threads on that same complex's 16 processors: the title's threads share
/// their cores with our translators and the submitting thread.
/// - `0` (default): as before.
/// - `1`: the processors some thread is pinned to (the title's, found by
///   their affinity every 2 s) are left to it: our threads that ask go to
///   every other processor (the rest of that complex and the other one), and
///   so do the process's other threads (the default sets).
/// - `2`: the title's frame pacer (the thread that waits for fences in its
///   own loop most, `crate::native`) is pinned to the last core of the fast
///   processors alone, which no title thread is pinned to on this host; our
///   threads and the process's others leave that core. Its own affinity is
///   given back at `0`/`1`. Not with `VICTORY_LANE_CORE=1` (that core is the
///   submitting thread's): then as `0`.
mod title {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_TITLE_CORES");

    fn mode() -> u32 {
        MODE.get().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
    }

    /// The title's pinned processors and its frame pacer, as last found.
    static PINNED: AtomicU64 = AtomicU64::new(0);
    static PACER: AtomicU32 = AtomicU32::new(0);
    /// The pacer pinned by us: its thread id, handle and the affinity it had.
    static MOVED: Mutex<Option<(u32, usize, u64)>> = Mutex::new(None);

    /// Starts the thread that follows the switch and the title's threads,
    /// once, if the switch is set at all.
    pub(super) fn start() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        if std::env::var_os("VICTORY_TITLE_CORES").is_none() && !super::pools::set() {
            return;
        }
        ONCE.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("victory-title-cores".into())
                .spawn(follow);
        });
    }

    /// Every 100 ms the switch; every 2 s the title's pinned processors and
    /// its pacer. `settle` again when any changed.
    fn follow() {
        let mut was = (u32::MAX, 0u64, 0u32, 0u32);
        let mut waits: Vec<(u32, u64)> = Vec::new();
        let mut tick = 0u32;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if tick % 20 == 0 {
                PINNED.store(pinned(), Relaxed);
                let now = crate::native::fence_waiters();
                let busiest = now
                    .iter()
                    .map(|&(tid, n)| {
                        let before = waits.iter().find(|w| w.0 == tid).map_or(0, |w| w.1);
                        (n.saturating_sub(before), tid)
                    })
                    .max();
                if let Some((n, tid)) = busiest
                    && n > 0
                {
                    PACER.store(tid, Relaxed);
                }
                waits = now;
            }
            let pools = super::pools::mode();
            let is = (mode(), PINNED.load(Relaxed), PACER.load(Relaxed), pools);
            if is != was {
                was = is;
                super::settle();
                super::pools::apply(pools, &slow());
            } else if tick % 20 == 0 && pools != 0 {
                // Pool threads made since.
                super::pools::apply(pools, &slow());
            }
            tick = tick.wrapping_add(1);
        }
    }

    /// The sets outside the fast ones (none if all are alike).
    fn slow() -> Vec<u32> {
        let sets = super::cpu_sets();
        let fast = super::fast_of(&sets);
        if fast.is_empty() {
            return Vec::new();
        }
        sets.iter()
            .map(|s| s.0)
            .filter(|id| !fast.contains(id))
            .collect()
    }

    /// The processors of group 0 some thread of the process is pinned to (an
    /// affinity narrower than the process's), the pacer we pinned left out.
    fn pinned() -> u64 {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, GetProcessAffinityMask, OpenThread, THREAD_QUERY_LIMITED_INFORMATION,
        };
        let (mut process, mut system) = (0usize, 0usize);
        // SAFETY: our own process, places for the masks.
        unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process, &mut system) };
        let moved = MOVED.lock().unwrap_or_else(|e| e.into_inner()).map(|m| m.0);
        let mut mask = 0u64;
        for tid in crate::split::threads() {
            if Some(tid) == moved {
                continue;
            }
            // SAFETY: a thread of our own process, closed below.
            let handle = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, tid) };
            if handle.is_null() {
                continue;
            }
            let a = crate::native::affinity(handle);
            // SAFETY: ours.
            unsafe { CloseHandle(handle) };
            if a != 0 && a != process as u64 {
                mask |= a;
            }
        }
        mask
    }

    /// Set ids of group 0 and their logical processors.
    fn logical() -> Vec<(u32, u32)> {
        use windows_sys::Win32::System::SystemInformation::{
            GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut bytes = 0u32;
        // SAFETY: a size query, then the call into a buffer of that size.
        unsafe {
            GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0)
        };
        let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
        // SAFETY: as above.
        let ok = unsafe {
            GetSystemCpuSetInformation(
                buffer.as_mut_ptr().cast(),
                bytes,
                &mut bytes,
                GetCurrentProcess(),
                0,
            )
        };
        let mut out = Vec::new();
        let mut at = 0usize;
        while ok != 0 && at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
            // SAFETY: a record inside the buffer; each says its own size.
            let info = unsafe {
                &*(buffer
                    .as_ptr()
                    .cast::<u8>()
                    .add(at)
                    .cast::<SYSTEM_CPU_SET_INFORMATION>())
            };
            if info.Size == 0 {
                break;
            }
            // SAFETY: the record's type is CpuSet (the only one there is).
            let set = unsafe { &info.Anonymous.CpuSet };
            if set.Group == 0 {
                out.push((set.Id, u32::from(set.LogicalProcessorIndex)));
            }
            at += info.Size as usize;
        }
        out
    }

    /// Gives the pacer we pinned its own affinity back.
    fn give_back() {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY;
        use windows_sys::Win32::System::Threading::SetThreadGroupAffinity;
        let moved = MOVED.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((tid, handle, mask)) = moved {
            // SAFETY: plain data; a handle we opened, closed after.
            unsafe {
                let mut g: GROUP_AFFINITY = std::mem::zeroed();
                g.Mask = mask as usize;
                SetThreadGroupAffinity(handle as _, &g, std::ptr::null_mut());
                CloseHandle(handle as _);
            }
            tracing::info!(
                tid,
                "the title's frame pacer has its own affinity again (VICTORY_TITLE_CORES)"
            );
        }
    }

    /// Pins thread `tid` to the processors `mask` (its affinity kept to give
    /// back).
    fn pin(tid: u32, mask: u64) {
        use windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY;
        use windows_sys::Win32::System::Threading::{
            OpenThread, SetThreadGroupAffinity, THREAD_QUERY_INFORMATION, THREAD_SET_INFORMATION,
        };
        if MOVED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|m| m.0 == tid)
        {
            return;
        }
        give_back();
        // SAFETY: a thread of our own process; the handle is kept until given back.
        let handle =
            unsafe { OpenThread(THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION, 0, tid) };
        if handle.is_null() {
            return;
        }
        let had = crate::native::affinity(handle);
        // SAFETY: plain data; an open thread.
        let done = had != 0
            && unsafe {
                let mut g: GROUP_AFFINITY = std::mem::zeroed();
                g.Mask = mask as usize;
                SetThreadGroupAffinity(handle, &g, std::ptr::null_mut()) != 0
            };
        if !done {
            // SAFETY: ours.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
            return;
        }
        *MOVED.lock().unwrap_or_else(|e| e.into_inner()) = Some((tid, handle as usize, had));
        tracing::info!(
            tid,
            had = format_args!("{had:#x}"),
            now = format_args!("{mask:#x}"),
            "the title's frame pacer is pinned to a core of its own (VICTORY_TITLE_CORES=2)"
        );
    }

    /// What `settle` tells: `others` the process's default sets (empty:
    /// all), `helpers` those of our threads that ask; `lane` the submitting
    /// thread's core, if it has one.
    pub(super) fn apply(
        sets: &[(u32, u8, u8)],
        fast: &[u32],
        lane: Option<&[u32]>,
        others: &mut Vec<u32>,
        helpers: &mut Vec<u32>,
    ) {
        let mode = mode();
        if mode != 2 {
            give_back();
        }
        if mode == 0 {
            return;
        }
        let by_logical = logical();
        let logical_of = |id: u32| by_logical.iter().find(|s| s.0 == id).map(|s| s.1);
        let all: Vec<u32> = sets
            .iter()
            .map(|s| s.0)
            .filter(|id| lane.is_none_or(|l| !l.contains(id)))
            .collect();
        match mode {
            1 => {
                let pinned = PINNED.load(Relaxed);
                let free: Vec<u32> = all
                    .iter()
                    .copied()
                    .filter(|&id| logical_of(id).is_some_and(|p| p >= 64 || pinned >> p & 1 == 0))
                    .collect();
                if pinned == 0 || free.is_empty() {
                    return;
                }
                *others = free.clone();
                *helpers = free;
                tracing::info!(
                    pinned = format_args!("{pinned:#x}"),
                    ours = helpers.len(),
                    "the title's processors are its own (VICTORY_TITLE_CORES=1)"
                );
            }
            2 => {
                let pacer = PACER.load(Relaxed);
                if lane.is_some() || pacer == 0 {
                    return;
                }
                // The last core of the fast sets (else of all).
                let pool = if fast.is_empty() { &all } else { fast };
                let Some(core) = sets
                    .iter()
                    .filter(|s| pool.contains(&s.0))
                    .map(|s| s.2)
                    .max()
                else {
                    return;
                };
                let own: Vec<u32> = sets.iter().filter(|s| s.2 == core).map(|s| s.0).collect();
                let mask = own
                    .iter()
                    .filter_map(|&id| logical_of(id))
                    .filter(|&p| p < 64)
                    .fold(0u64, |m, p| m | 1 << p);
                if mask == 0 {
                    return;
                }
                pin(pacer, mask);
                *others = all.iter().copied().filter(|id| !own.contains(id)).collect();
                helpers.retain(|id| !own.contains(id));
            }
            _ => {}
        }
    }
}

/// `VICTORY_POOLS_BACK` (a `crate::flip::Pair`, safe to change while the
/// title runs; applied by `title`'s follower within 100 ms and again every
/// 2 s for threads made since): our pools off the frame's chain step back
/// for the threads on it (the title's, the submitting thread, the
/// translators). The timeline has 1.7-2.5 ms a frame of "woken, not running
/// yet" on the chain: a ready thread waiting for a processor.
/// - `0` (default): as before.
/// - `1`: `victory-wide-*`, `victory-land*`, `victory-pipelines-*`,
///   `victory-under-*`, `victory-heap-sync`, `victory-aside` run at
///   `THREAD_PRIORITY_BELOW_NORMAL` (no higher than they were).
/// - `2`: as `1`, and they run on the processors outside the fast ones (the
///   other complex) only.
///
/// Back at `0` each gets the priority it had, and its processors from
/// `settle` (or none: all).
mod pools {
    use std::collections::HashMap;
    use std::sync::Mutex;

    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_POOLS_BACK");

    pub(super) fn mode() -> u32 {
        MODE.get().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
    }

    pub(super) fn set() -> bool {
        std::env::var_os("VICTORY_POOLS_BACK").is_some()
    }

    fn pooled(name: &str) -> bool {
        [
            "victory-wide",
            "victory-land",
            "victory-pipelines",
            "victory-under",
        ]
        .iter()
        .any(|n| name.starts_with(n))
            || name == "victory-heap-sync"
            || name == "victory-aside"
    }

    /// Threads moved: handle and the priority they had.
    static MOVED: Mutex<Option<HashMap<u32, (usize, i32)>>> = Mutex::new(None);

    /// Puts every pool thread where `mode` says (`slow`: the sets outside
    /// the fast ones).
    pub(super) fn apply(mode: u32, slow: &[u32]) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            GetThreadPriority, OpenThread, SetThreadPriority, SetThreadSelectedCpuSets,
            THREAD_PRIORITY_BELOW_NORMAL, THREAD_QUERY_INFORMATION, THREAD_SET_INFORMATION,
        };
        static LAST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let last = LAST.swap(mode, std::sync::atomic::Ordering::Relaxed);
        let mut moved = MOVED.lock().unwrap_or_else(|e| e.into_inner());
        let moved = moved.get_or_insert_with(HashMap::new);
        if last == 2 && mode != 2 {
            // Their processors from `settle` again (none: all).
            for &(handle, _) in moved.values() {
                // SAFETY: an open thread.
                unsafe { SetThreadSelectedCpuSets(handle as _, std::ptr::null(), 0) };
            }
            super::settle();
        }
        if mode == 0 {
            for (_, (handle, priority)) in moved.drain() {
                // SAFETY: handles we opened, closed here.
                unsafe {
                    SetThreadPriority(handle as _, priority);
                    CloseHandle(handle as _);
                }
            }
            return;
        }
        let ids = crate::split::threads();
        moved.retain(|tid, (handle, _)| {
            let alive = ids.contains(tid);
            if !alive {
                // SAFETY: ours.
                unsafe { CloseHandle(*handle as _) };
            }
            alive
        });
        let mut n = 0;
        for tid in ids {
            let handle = match moved.get(&tid) {
                Some(&(handle, _)) => handle as _,
                None => {
                    // SAFETY: a thread of our own process; kept open while it is moved.
                    let handle = unsafe {
                        OpenThread(THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION, 0, tid)
                    };
                    if handle.is_null() {
                        continue;
                    }
                    if !pooled(&crate::split::name_of(handle)) {
                        // SAFETY: ours.
                        unsafe { CloseHandle(handle) };
                        continue;
                    }
                    // SAFETY: an open thread.
                    let had = unsafe { GetThreadPriority(handle) };
                    moved.insert(tid, (handle as usize, had));
                    handle
                }
            };
            let had = moved[&tid].1;
            // SAFETY: an open thread, the system's own set ids.
            unsafe {
                SetThreadPriority(handle, had.min(THREAD_PRIORITY_BELOW_NORMAL));
                if mode == 2 && !slow.is_empty() {
                    SetThreadSelectedCpuSets(handle, slow.as_ptr(), slow.len() as u32);
                }
            }
            n += 1;
        }
        tracing::debug!(
            mode,
            threads = n,
            "our pools step back (VICTORY_POOLS_BACK)"
        );
    }
}

/// Whether the threads the submitting thread waits for run above normal
/// priority (`VICTORY_HELPER_PRIORITY=1`, through `crate::flip::Pair`; off by
/// default). Ported from the nvfork (80c70b719, after foxhound 002cf4aa;
/// GPL-3.0): the threads that spread its work (`shadow::wide`, the pools of
/// `land`), the one that makes the heaps' records and the one that passes over
/// the heap's views beside the lists. Theirs on an i5-12400F (one run, off /
/// on): 8.6 / 9.6 fps, refreshes 23.1 / 17.6 ms a frame, waiting for the heaps'
/// records 6.2 / 2.5 ms. Each helper asks again before each piece of work
/// ([`Priority::keep`]), so a flip takes effect within a job.
fn helpers_raised() -> bool {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_HELPER_PRIORITY");
    ON.get() == Some("1")
}

/// Priority changes made by helpers since the last line.
static CHANGES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A helper thread's priority ([`helpers_raised`]): [`Priority::keep`] before
/// each piece of work asks the system only when the switch changed.
pub(crate) struct Priority {
    applied: Option<bool>,
}

impl Priority {
    pub(crate) fn new() -> Self {
        let mut priority = Self { applied: None };
        priority.keep();
        priority
    }

    pub(crate) fn keep(&mut self) {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_NORMAL};
        let on = helpers_raised();
        if self.applied == Some(on) {
            return;
        }
        // (A thread made at normal priority stays there while it is off.)
        if self.applied.is_some() || on {
            let priority = if on { THREAD_PRIORITY_ABOVE_NORMAL } else { THREAD_PRIORITY_NORMAL };
            // SAFETY: our own thread.
            unsafe { SetThreadPriority(GetCurrentThread(), priority) };
            CHANGES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.applied = Some(on);
    }
}

/// The line of [`helpers_raised`], once a second.
pub(crate) fn priority_line() {
    let n = CHANGES.swap(0, std::sync::atomic::Ordering::Relaxed);
    if n > 0 {
        tracing::info!("helper threads' priority changes this second: {n} (VICTORY_HELPER_PRIORITY={})", u8::from(helpers_raised()));
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fast_cores_are_those_of_the_best_class_if_there_is_a_worse_one() {
        assert_eq!(fast_by_class(&[(256, 1, 0), (257, 1, 0), (258, 0, 2)]), [256, 257]);
        assert!(fast_by_class(&[(256, 0, 0), (257, 0, 1)]).is_empty());
        assert!(one_core(&[(256, 1, 0), (257, 1, 0), (258, 0, 2)]).is_none());
        let eight: Vec<(u32, u8, u8)> = (0..16).map(|n| (n, 1, n as u8 / 2 * 2)).chain((16..24).map(|n| (n, 0, n as u8))).collect();
        let (own, others) = one_core(&eight).unwrap();
        assert_eq!((own, others.len()), (vec![14, 15], 22));
        assert!(fast_by_class(&[]).is_empty());
        assert!(!cpu_sets().is_empty());
        std::thread::spawn(|| keep_on_fast_cores("test")).join().unwrap();
    }

    const MB: u32 = 1 << 20;

    /// `n` sets of one class, two to a core, from id 256.
    fn alike(n: u32) -> Vec<(u32, u8, u8)> {
        (0..n).map(|i| (256 + i, 0, (i / 2) as u8)).collect()
    }

    #[test]
    fn the_largest_cache_is_fast_only_where_the_caches_differ() {
        // Two complexes, one with the stacked cache (9950X3D: 16 sets each).
        let sets = alike(32);
        let l3: Vec<(u32, u32)> = (0..32).map(|i| (256 + i, if i < 16 { 96 * MB } else { 32 * MB })).collect();
        assert_eq!(fast_by_cache(&sets, &l3), (256..272).collect::<Vec<_>>());
        // The stacked cache on the second complex: that one.
        let flipped: Vec<(u32, u32)> = (0..32).map(|i| (256 + i, if i < 16 { 32 * MB } else { 96 * MB })).collect();
        assert_eq!(fast_by_cache(&sets, &flipped), (272..288).collect::<Vec<_>>());
        // Two complexes alike (9950X): nothing.
        let even: Vec<(u32, u32)> = (0..32).map(|i| (256 + i, 32 * MB)).collect();
        assert!(fast_by_cache(&sets, &even).is_empty());
        // One complex (7800X3D, 9800X3D): nothing.
        let one: Vec<(u32, u32)> = (0..16).map(|i| (256 + i, 96 * MB)).collect();
        assert!(fast_by_cache(&alike(16), &one).is_empty());
        // Caches not known: nothing.
        assert!(fast_by_cache(&sets, &[]).is_empty());
        assert!(fast_by_cache(&sets, &l3[..16]).is_empty());
        // A larger cache of under eight sets: nothing.
        let few: Vec<(u32, u32)> = (0..32).map(|i| (256 + i, if i < 4 { 64 * MB } else { 32 * MB })).collect();
        assert!(fast_by_cache(&sets, &few).is_empty());
    }

    #[test]
    fn two_kinds_of_cores_still_go_by_their_class() {
        // Eight fast cores (two sets each) and eight slow ones, the caches
        // told to differ too: the class decides, whatever the caches say.
        let sets: Vec<(u32, u8, u8)> =
            (0..16).map(|n| (n, 1, n as u8 / 2 * 2)).chain((16..24).map(|n| (n, 0, n as u8))).collect();
        assert_eq!(fast_sets(&sets, true), (0..16).collect::<Vec<_>>());
        assert_eq!(fast_sets(&sets, false), (0..16).collect::<Vec<_>>());
    }
}
