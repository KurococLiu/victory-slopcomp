//! Time the title's threads spend inside our code (`VICTORY_TITLE_CALLS=1`, a
//! `crate::flip::Pair`: safe to flip mid-run; counting only). Two lines a
//! second:
//! - `title calls per frame`: wall time from entry to exit of the outermost
//!   call of ours on a thread, by entry family ([`Family`]): calls and ms
//!   summed over the title's threads and on the busiest; for the busiest
//!   title thread and the frame pacer, wall inside our code and outside it;
//!   the same families on the threads that translate the title's list calls
//!   (`list::thin`), by the call translated.
//! - `title calls' locks and dynamic slot search per frame`: waits for some
//!   locks on those paths ([`Lock`]; a take that got the lock at once is not
//!   timed) and the dynamic descriptor slot search (`HostHeap::dynamic`).
//!
//! Each thread counts into counters only it writes (a load and a store); the
//! line's thread reads them once a second. Off: one atomic load per site.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::split::ticks;

static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_TITLE_CALLS");

#[inline]
fn on() -> bool {
    MODE.get() == Some("1")
}

/// Reads the switch once (before the fault handler can be the first to).
pub(crate) fn asked() {
    on();
}

/// What a call of ours was entered for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Family {
    /// Root bindings: descriptor tables, root constants and views, heaps.
    Tables,
    /// Draws, dispatches, indirect executes.
    Draws,
    /// The rest of a list's state: pipeline, targets, viewports, buffers, clears.
    State,
    /// Copies, resolves, barriers, value writes and waits, uploads.
    Copies,
    /// List reset and close.
    Open,
    /// The device's views and descriptor copies.
    Views,
    /// Resources, heaps, mapping of resources.
    Resources,
    /// ExecuteCommandLists.
    Submit,
    /// Fences, queue waits and signals, Present, the frame wait.
    Waits,
    /// DirectStorage.
    Storage,
    /// XMem*.
    Memory,
    /// Our fault handler.
    Faults,
}
const FAMILIES: usize = 12;
const FAMILY_NAMES: [&str; FAMILIES] = [
    "tables",
    "draws",
    "list state",
    "copies/barriers",
    "list open/close",
    "views",
    "resources",
    "execute",
    "fence/wait/present",
    "DirectStorage",
    "XMem",
    "faults",
];

/// Locks timed on those paths.
#[derive(Clone, Copy)]
pub(crate) enum Lock {
    /// The dynamic descriptor slots' bitmap (`HostHeap::next`).
    Slots,
    /// The title's unused slots lent out (`VICTORY_SLOT_HOLE`).
    Hole,
    /// The guards (`watch::GUARDS`).
    Guards,
    /// The view cache (`descriptor::VIEWS`).
    Views,
    /// The title buffers' map (`shadow::BUFFERS`).
    Buffers,
    /// The loose copies' map (`shadow::LOOSE`).
    Loose,
}
const LOCKS: usize = 6;
const LOCK_NAMES: [&str; LOCKS] = [
    "slot allocator",
    "slot hole",
    "guards",
    "view cache",
    "buffers' map",
    "loose copies' map",
];

// Counter layout: family ticks and calls, lock ticks / takes / contended, the slot search.
const FT: usize = 0;
const FC: usize = FAMILIES;
const LT: usize = 2 * FAMILIES;
const LN: usize = LT + LOCKS;
const LC: usize = LN + LOCKS;
const S: usize = LC + LOCKS;
const S_TICKS: usize = S;
const S_ASKS: usize = S + 1;
const S_SCANNED: usize = S + 2;
const S_REFUSED: usize = S + 3;
const S_REFUSED_SCANNED: usize = S + 4;
const S_LONGEST: usize = S + 5;
const S_LONGEST_TICKS: usize = S + 6;
const N: usize = S + 7;

/// Of a thread: the title's, a translator, or another.
const TITLE: u8 = 0;
const TRANSLATOR: u8 = 1;
const OTHER: u8 = 2;

struct Counters {
    tid: u32,
    class: u8,
    c: [AtomicU64; N],
}

static ALL: Mutex<Vec<&'static Counters>> = Mutex::new(Vec::new());

thread_local! {
    static MINE: Cell<Option<&'static Counters>> = const { Cell::new(None) };
    /// Calls of ours under way on this thread.
    static DEPTH: Cell<u32> = const { Cell::new(0) };
    /// Inside our fault handler.
    static IN_FAULT: Cell<bool> = const { Cell::new(false) };
}

fn mine() -> &'static Counters {
    MINE.get().unwrap_or_else(|| {
        // SAFETY: plain queries; the pseudo handle of the calling thread.
        let (tid, handle) = unsafe {
            use windows_sys::Win32::System::Threading::{GetCurrentThread, GetCurrentThreadId};
            (GetCurrentThreadId(), GetCurrentThread())
        };
        let name = format!("{}#{tid}", crate::split::name_of_current());
        let class = match crate::split::group(&name, &crate::split::start_of(handle)) {
            6 => TITLE,
            1 => TRANSLATOR,
            _ => OTHER,
        };
        let c: &'static Counters = Box::leak(Box::new(Counters {
            tid,
            class,
            c: [const { AtomicU64::new(0) }; N],
        }));
        ALL.lock().unwrap_or_else(|e| e.into_inner()).push(c);
        MINE.set(Some(c));
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("victory-calls".into())
                .spawn(report);
        });
        c
    })
}

#[inline]
fn bump(m: &Counters, i: usize, n: u64) {
    m.c[i].store(m.c[i].load(Relaxed).wrapping_add(n), Relaxed);
}

/// A call of ours, counted from [`enter`] until dropped (the outermost of a
/// thread; one inside another counts in the outer one).
pub struct Call(u64, Family);

/// Counts the call of `family` that begins here until the result is dropped.
#[inline]
pub fn enter(family: Family) -> Call {
    if !on() {
        return Call(0, family);
    }
    begin(family)
}

fn begin(family: Family) -> Call {
    if DEPTH.replace(DEPTH.get() + 1) != 0 {
        return Call(1, family);
    }
    mine();
    Call(ticks(), family)
}

impl Drop for Call {
    #[inline]
    fn drop(&mut self) {
        if self.0 == 0 {
            return;
        }
        DEPTH.set(DEPTH.get().saturating_sub(1));
        if self.0 != 1 {
            let m = mine();
            bump(m, FT + self.1 as usize, ticks().wrapping_sub(self.0));
            bump(m, FC + self.1 as usize, 1);
        }
    }
}

/// Our fault handler, from its entry until dropped: counted only on a thread
/// that has counted before, and nothing is made or locked for the counting
/// meanwhile (a thread is not registered inside it).
pub(crate) struct Fault(#[allow(dead_code)] Call, bool);

#[inline]
pub(crate) fn in_fault() -> Fault {
    let was = IN_FAULT.replace(true);
    if MINE.get().is_none() || !on() {
        return Fault(Call(0, Family::Faults), was);
    }
    Fault(begin(Family::Faults), was)
}

impl Drop for Fault {
    #[inline]
    fn drop(&mut self) {
        IN_FAULT.set(self.1);
    }
}

/// This thread's counters, made unless it is inside the fault handler.
#[inline]
fn counting() -> Option<&'static Counters> {
    match MINE.get() {
        Some(m) => Some(m),
        None if IN_FAULT.get() => None,
        None => Some(mine()),
    }
}

/// A title list call written down (`list::thin`) that took `began` to `ended`
/// ticks (already read there).
#[inline]
pub(crate) fn put(family: Family, began: u64, ended: u64) {
    if !on() || DEPTH.get() != 0 {
        return;
    }
    let m = mine();
    bump(m, FT + family as usize, ended.wrapping_sub(began));
    bump(m, FC + family as usize, 1);
}

/// Takes a lock: `try_take` first; when it fails, the wait in `take` is
/// timed. Off: `take` alone.
#[inline]
pub(crate) fn held<G>(
    what: Lock,
    try_take: impl FnOnce() -> Option<G>,
    take: impl FnOnce() -> G,
) -> G {
    let Some(m) = on().then(counting).flatten() else {
        return take();
    };
    bump(m, LN + what as usize, 1);
    if let Some(g) = try_take() {
        return g;
    }
    let began = ticks();
    let g = take();
    bump(m, LT + what as usize, ticks().wrapping_sub(began));
    bump(m, LC + what as usize, 1);
    g
}

/// Ticks at the start of a dynamic slot search (0: off).
#[inline]
pub(crate) fn search_began() -> u64 {
    if on() { ticks() } else { 0 }
}

/// A dynamic slot search begun at `began` looked at `scanned` slots, and
/// found a run or not.
#[inline]
pub(crate) fn searched(began: u64, scanned: usize, found: bool) {
    let Some(m) = (began != 0).then(counting).flatten() else {
        return;
    };
    bump(m, S_TICKS, ticks().wrapping_sub(began));
    bump(m, S_ASKS, 1);
    bump(m, S_SCANNED, scanned as u64);
    if !found {
        bump(m, S_REFUSED, 1);
        bump(m, S_REFUSED_SCANNED, scanned as u64);
    }
}

/// A whole scan for the longest free run begun at `began` (0: off).
#[inline]
pub(crate) fn longest_scanned(began: u64) {
    if let Some(m) = (began != 0).then(counting).flatten() {
        bump(m, S_LONGEST, 1);
        bump(m, S_LONGEST_TICKS, ticks().wrapping_sub(began));
    }
}

/// Slots `descriptor::host::first_fit` looks at in a bitmap of `len` from
/// `cursor` for `n` together, given what it found.
pub(crate) fn fit_scanned(len: usize, cursor: usize, n: usize, found: Option<usize>) -> usize {
    let second_end = cursor.saturating_add(n.saturating_sub(1)).min(len);
    match found {
        // (A run from the cursor on is found on the first pass; one
        // before it or across it on the second.)
        Some(first) if first >= cursor => first + n - cursor,
        Some(first) => len.saturating_sub(cursor) + first + n,
        None => len.saturating_sub(cursor) + second_end,
    }
}

/// The line's thread: once a second, every counting thread's counts since the last look.
fn report() {
    let mut last: HashMap<u32, [u64; N]> = HashMap::new();
    let (mut at, mut at_ticks, mut frames) = (Instant::now(), ticks(), crate::queue::presented());
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let (now, now_ticks, now_frames) = (Instant::now(), ticks(), crate::queue::presented());
        let wall = now - at;
        let per_ms = now_ticks.wrapping_sub(at_ticks) as f64 / (wall.as_secs_f64() * 1000.0);
        let n = now_frames.saturating_sub(frames);
        (at, at_ticks, frames) = (now, now_ticks, now_frames);
        let rows: Vec<(u32, u8, [u64; N])> = ALL
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|c| {
                let v: [u64; N] = std::array::from_fn(|i| c.c[i].load(Relaxed));
                let was = last.insert(c.tid, v).unwrap_or([0; N]);
                (
                    c.tid,
                    c.class,
                    std::array::from_fn(|i| v[i].wrapping_sub(was[i])),
                )
            })
            .collect();
        if n == 0 || !on() {
            continue;
        }
        let fr = n as f64;
        let frame = wall.as_secs_f64() * 1000.0 / fr;
        let ms = |t: u64| t as f64 / per_ms / fr;
        let inside = |d: &[u64; N]| d[FT..FT + FAMILIES].iter().sum::<u64>();
        let of = |class: u8| rows.iter().filter(move |r| r.1 == class);
        let families = |class: u8| {
            let mut text = String::new();
            for f in 0..FAMILIES {
                let calls: u64 = of(class).map(|r| r.2[FC + f]).sum();
                if calls == 0 {
                    continue;
                }
                let sum: u64 = of(class).map(|r| r.2[FT + f]).sum();
                let top = of(class)
                    .max_by_key(|r| r.2[FT + f])
                    .map_or((0, 0), |r| (r.0, r.2[FT + f]));
                let _ = write!(
                    text,
                    "{} {:.0} calls {:.2} ms thread sum, busiest thread #{} {:.2} ms; ",
                    FAMILY_NAMES[f],
                    calls as f64 / fr,
                    ms(sum),
                    top.0,
                    ms(top.1)
                );
            }
            let all: u64 = of(class).map(|r| inside(&r.2)).sum();
            let calls: u64 = of(class)
                .map(|r| r.2[FC..FC + FAMILIES].iter().sum::<u64>())
                .sum();
            let _ = write!(
                text,
                "all {:.0} calls {:.2} ms thread sum",
                calls as f64 / fr,
                ms(all)
            );
            text
        };
        let thread = |what: &str, tid: Option<u32>| match tid
            .and_then(|t| rows.iter().find(|r| r.0 == t))
        {
            Some(r) => {
                let top = (0..FAMILIES).max_by_key(|&f| r.2[FT + f]).unwrap_or(0);
                format!(
                    "{what} #{}: {:.2} ms wall inside our code ({:.0} calls, most in {} {:.2} ms), {:.2} ms outside (its own work and waits)",
                    r.0,
                    ms(inside(&r.2)),
                    r.2[FC..FC + FAMILIES].iter().sum::<u64>() as f64 / fr,
                    FAMILY_NAMES[top],
                    ms(r.2[FT + top]),
                    (frame - ms(inside(&r.2))).max(0.0)
                )
            }
            None => format!("{what}: not seen"),
        };
        let busiest = of(TITLE).max_by_key(|r| inside(&r.2)).map(|r| r.0);
        let pacer = crate::native::fence_waiters()
            .into_iter()
            .max_by_key(|w| w.1)
            .map(|w| w.0);
        tracing::info!(
            "title calls per frame (VICTORY_TITLE_CALLS=1; ms of {frame:.1}, {n} frames; wall time inside our code, the \
             outermost call of a thread only): title threads ({} seen): {} | {} | {} | translators (by the call \
             translated): {} | other threads of ours: {}",
            of(TITLE).filter(|r| inside(&r.2) > 0).count(),
            families(TITLE),
            thread("busiest title thread", busiest),
            thread("frame pacer (VICTORY_NATIVE_COUNTS)", pacer),
            families(TRANSLATOR),
            families(OTHER),
        );
        let by_class =
            |i: usize| [TITLE, TRANSLATOR, OTHER].map(|c| of(c).map(|r| r.2[i]).sum::<u64>());
        let mut locks = String::new();
        for l in 0..LOCKS {
            let [t, n_, c] = [LT, LN, LC].map(|k| by_class(k + l));
            let top = rows
                .iter()
                .max_by_key(|r| r.2[LT + l])
                .map_or((0, 0), |r| (r.0, r.2[LT + l]));
            let _ = write!(
                locks,
                "{} {:.2}/{:.2}/{:.2} ms (takes {:.0}/{:.0}/{:.0}, contended {:.0}/{:.0}/{:.0}; busiest waiter #{} {:.2} ms); ",
                LOCK_NAMES[l],
                ms(t[0]),
                ms(t[1]),
                ms(t[2]),
                n_[0] as f64 / fr,
                n_[1] as f64 / fr,
                n_[2] as f64 / fr,
                c[0] as f64 / fr,
                c[1] as f64 / fr,
                c[2] as f64 / fr,
                top.0,
                ms(top.1)
            );
        }
        let s = |i: usize| rows.iter().map(|r| r.2[i]).sum::<u64>();
        let asks = by_class(S_ASKS);
        let top = rows
            .iter()
            .max_by_key(|r| r.2[S_TICKS])
            .map_or((0, 0), |r| (r.0, r.2[S_TICKS]));
        let found = s(S_ASKS) - s(S_REFUSED);
        tracing::info!(
            "title calls' locks and dynamic slot search per frame (VICTORY_TITLE_CALLS=1; wall ms, thread sums as title \
             threads/translators/other threads of ours): lock waits (from asking to holding, contended takes only): {locks}| \
             dynamic slot search (HostHeap::dynamic under its lock): {:.0} asks ({:.0}/{:.0}/{:.0}), {:.2} ms thread sum, \
             busiest thread #{} {:.2} ms; slots looked at per found run {:.0}, {:.1} refused a frame looking at {:.0} each; \
             whole scans for the longest run at refusals {:.1}, {:.2} ms",
            s(S_ASKS) as f64 / fr,
            asks[0] as f64 / fr,
            asks[1] as f64 / fr,
            asks[2] as f64 / fr,
            ms(s(S_TICKS)),
            top.0,
            ms(top.1),
            (s(S_SCANNED) - s(S_REFUSED_SCANNED)) as f64 / found.max(1) as f64,
            s(S_REFUSED) as f64 / fr,
            s(S_REFUSED_SCANNED) as f64 / s(S_REFUSED).max(1) as f64,
            s(S_LONGEST) as f64 / fr,
            ms(s(S_LONGEST_TICKS)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `first_fit` with the slots it looks at counted, as it searches.
    fn counted(taken: &[bool], cursor: usize, n: usize) -> (Option<usize>, usize) {
        let end = taken.len();
        let second_end = cursor.saturating_add(n.saturating_sub(1)).min(end);
        let (mut run, mut last, mut looked) = (0, usize::MAX, 0);
        for at in (cursor..end).chain(0..second_end) {
            looked += 1;
            if at != last.wrapping_add(1) {
                run = 0;
            }
            last = at;
            run = if taken[at] { 0 } else { run + 1 };
            if run == n {
                return (Some(at + 1 - n), looked);
            }
        }
        (None, looked)
    }

    /// The slots counted from what the search found are the ones it looked at.
    #[test]
    fn scanned_slots_match_the_search() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..4000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let len = 1 + (seed % 97) as usize;
            let taken: Vec<bool> = (0..len).map(|i| (seed >> (i % 61)) & 3 != 0).collect();
            let cursor = (seed >> 20) as usize % len;
            let n = 1 + (seed >> 40) as usize % 6;
            let found = crate::descriptor::host::first_fit(&taken, cursor, n);
            let (mine, looked) = counted(&taken, cursor, n);
            assert_eq!(found, mine);
            assert_eq!(
                fit_scanned(len, cursor, n, found),
                looked,
                "len {len} cursor {cursor} n {n} {found:?}"
            );
        }
    }

    /// Off (the switch is not set in tests): nothing is counted and no
    /// thread is registered.
    #[test]
    fn off_counts_nothing() {
        drop(enter(Family::Draws));
        put(Family::Tables, 1, 2);
        assert_eq!(held(Lock::Slots, || Some(1), || 2), 2);
        assert_eq!(search_began(), 0);
        assert!(MINE.get().is_none());
        assert_eq!(DEPTH.get(), 0);
    }
}
