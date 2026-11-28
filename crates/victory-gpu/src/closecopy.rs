//! Copies of title memory taken when a list is closed, ahead of the lane.
//!
//! The submitting thread (the lane) refreshes the host copies a submission's
//! lists read, and that serial work is the frame's CPU floor (29.2 ms in a busy
//! scene, 16.1 ms of it the copies). What a list refreshes is known when its
//! translator closes it, some 14 ms before the lane takes it, and most of those
//! bytes do not change in between.
//!
//! `VICTORY_CLOSE_COUNT=1` (through `crate::flip::Pair`; counting only): one line
//! a second with what the lane takes that nothing wrote since its list closed,
//! the time from close to the lane, what an early copy leaves out, and how busy
//! the threads beside the lane are.
//!
//! `VICTORY_COPY_AT_CLOSE` (`crate::flip::Pair`, read at each close and each
//! lane start; 0 by default): 1 = when a translator has closed a list (and
//! marked it translated), a small pool runs `Shadow::update_early` for the
//! list's refreshes; the lane's own walk then finds those pages clean by the
//! existing stamps (`copied[page]` holds the early asking's number, and every
//! write found after it has a higher one). 2 = check: the pool asks and hashes
//! what it would take and leaves the copies alone; the lane takes everything as
//! without the switch and counts the pages it would have skipped whose bytes
//! differ from the early ones (must be 0; pages with a newer note or a landing
//! bit are counted apart).
//!
//! Scope: copies in the card's memory (the GPU reads only their card side, which
//! changes from the CPU side only through sends the lane takes), not windows,
//! not in place, write-watched or guarded; only a list's refreshes ahead of its
//! first step that writes title memory or the copies (a title copy, raw copy or
//! placed copy; a shader write; host work); only the last part of a list cut at
//! waits; only lists closed by the translating threads. No early copy runs while
//! the lane prepares a submission (from its start to its hand-over): the lane
//! stops new ones and waits for those running.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use crate::shadow::Shadow;

static COUNT: crate::flip::Pair = crate::flip::Pair::new("VICTORY_CLOSE_COUNT");
static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_COPY_AT_CLOSE");

/// Whether the counters are on.
pub(crate) fn counting() -> bool {
    COUNT.get().is_some_and(|v| v.trim() == "1")
}

/// `VICTORY_COPY_AT_CLOSE` now: 0 off, 1 copy, 2 check.
pub(crate) fn mode() -> u8 {
    match MODE.get().map(str::trim) {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// Whether a close notes anything.
pub(crate) fn wanted() -> bool {
    counting() || mode() != 0
}

thread_local! {
    /// A thread of the pool.
    static HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this thread is one of the pool's: its copies take no other
/// threads (a thread waiting on `crate::shadow`'s helpers runs any caller's
/// jobs, and one of the lane's would wait for the copy's lock held here) and
/// are not the lane's in the counters.
pub(crate) fn early_here() -> bool {
    HERE.get()
}

/// Where a list's refresh stands among its steps ([`Prefix`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Place {
    /// Ahead of any step that writes: an early copy may take it.
    Early,
    /// After a step that writes title memory (title copy, raw copy, placed copy).
    AfterTitle,
    /// After a shader write or host work, and no title write before it.
    AfterOther,
}

/// The kinds of steps [`Prefix`] tells apart.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    Refresh,
    TitleWrite,
    OtherWrite,
    Other,
}

/// A walk over a list's steps in order: where each refresh stands.
#[derive(Default)]
pub(crate) struct Prefix {
    title: bool,
    other: bool,
}

impl Prefix {
    /// The next step; for a refresh, where it stands.
    pub(crate) fn step(&mut self, kind: Kind) -> Option<Place> {
        match kind {
            Kind::Refresh => Some(if self.title {
                Place::AfterTitle
            } else if self.other {
                Place::AfterOther
            } else {
                Place::Early
            }),
            Kind::TitleWrite => {
                self.title = true;
                None
            }
            Kind::OtherWrite => {
                self.other = true;
                None
            }
            Kind::Other => None,
        }
    }
}

/// A page the lane takes counts as movable to its list's close: no asking
/// numbered after the close (`close`, 0: none known) found it written, and no
/// landing bit is set on it (those carry no number).
pub(crate) fn movable(write: u64, close: u64, landed: bool) -> bool {
    close != 0 && write <= close && !landed
}

/// Of the check (mode 2): what a page the lane takes says, given the number
/// of the early asking that hashed it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Check {
    /// Written since the early asking: the lane takes it in any case.
    Newer,
    /// A landing bit is set: left out.
    Landed,
    /// The lane would have skipped it, and its bytes are the early ones.
    Same,
    /// The lane would have skipped it, and its bytes differ: a stale copy.
    Differ,
}

pub(crate) fn check(write: u64, early: u64, landed: bool, same: impl FnOnce() -> bool) -> Check {
    if write > early {
        Check::Newer
    } else if landed {
        Check::Landed
    } else if same() {
        Check::Same
    } else {
        Check::Differ
    }
}

const WAITING: u8 = 0;
const RUNNING: u8 = 1;
const DONE: u8 = 2;
const CANCELLED: u8 = 3;

/// The early copy of one list's refreshes.
pub(crate) struct Job {
    ranges: Vec<(Arc<Shadow>, usize, usize)>,
    state: AtomicU8,
    /// The lane took the list: no range is begun any more.
    cancel: AtomicBool,
    check: bool,
}

/// What a list's close noted, taken by the lane.
pub(crate) struct Closed {
    /// The asking number current at the close.
    stamp: u64,
    at: Instant,
    job: Option<Arc<Job>>,
}

/// Since the last line.
static STATS: [AtomicU64; 26] = [const { AtomicU64::new(0) }; 26];
const LANE_BYTES: usize = 0;
const LANE_NS: usize = 1;
const MOVABLE_BYTES: usize = 2;
const MOVABLE_NS: usize = 3;
const UNSTAMPED_BYTES: usize = 4;
const GAP_NS: usize = 5;
const GAPS: usize = 6;
const AFTER_TITLE: usize = 7;
const AFTER_OTHER: usize = 8;
const UNDER_PENDING: usize = 9;
const TRANSLATE_NS: usize = 10;
const WIDE_NS: usize = 11;
const EARLY_NS: usize = 12;
const STARTED: usize = 13;
const FINISHED: usize = 14;
const CANCELLED_N: usize = 15;
const STOPPED: usize = 16;
const EARLY_BYTES: usize = 17;
const LANE_WAIT_NS: usize = 18;
const SAME: usize = 19;
const DIFFER: usize = 20;
const NEWER: usize = 21;
const LANDED: usize = 22;
const LANDED_BYTES: usize = 23;
const SUBMISSIONS: usize = 24;
const JOBS: usize = 25;
static GAP_MIN: AtomicU64 = AtomicU64::new(u64::MAX);
static GAP_MAX: AtomicU64 = AtomicU64::new(0);

fn add(what: usize, n: u64) {
    STATS[what].fetch_add(n, Ordering::Relaxed);
}

/// A translator spent `ns` translating.
pub(crate) fn translated(ns: u64) {
    if counting() {
        add(TRANSLATE_NS, ns);
    }
}

/// A helper of `crate::shadow` spent `ns` on a job.
pub(crate) fn wide_busy(ns: u64) {
    add(WIDE_NS, ns);
}

/// A list's close: `ranges` the refreshes an early copy may take (empty
/// unless one is wanted), and the bytes of those left out by where they
/// stand and of those under shader writes at the close. What the lane takes
/// ([`lane`]), and the job to start once the list is marked translated.
pub(crate) fn closed(
    ranges: Vec<(Arc<Shadow>, usize, usize)>,
    after_title: u64,
    after_other: u64,
    under: u64,
) -> (Closed, Option<Arc<Job>>) {
    if counting() {
        add(AFTER_TITLE, after_title);
        add(AFTER_OTHER, after_other);
        add(UNDER_PENDING, under);
    }
    let mode = mode();
    let job = (mode != 0 && !ranges.is_empty()).then(|| {
        Arc::new(Job {
            ranges,
            state: AtomicU8::new(WAITING),
            cancel: AtomicBool::new(false),
            check: mode == 2,
        })
    });
    (
        Closed {
            stamp: crate::watch::asking_number(),
            at: Instant::now(),
            job: job.clone(),
        },
        job,
    )
}

static QUEUE: Mutex<VecDeque<Arc<Job>>> = Mutex::new(VecDeque::new());
static MORE: Condvar = Condvar::new();
/// The lane prepares a submission: no range is begun.
static LANE: AtomicBool = AtomicBool::new(false);
/// Ranges being copied now.
static IN_RANGE: AtomicUsize = AtomicUsize::new(0);
static GATE: Mutex<()> = Mutex::new(());
static OPENED: Condvar = Condvar::new();
/// While the lane prepares: the earliest close stamp of its lists (0: none).
static SUB_CLOSE: AtomicU64 = AtomicU64::new(0);
/// Threads of the pool.
const THREADS: usize = 2;

/// The list is marked translated: its job goes to the pool.
pub(crate) fn start(job: Option<Arc<Job>>) {
    let Some(job) = job else {
        return;
    };
    static STARTED_POOL: std::sync::Once = std::sync::Once::new();
    STARTED_POOL.call_once(|| {
        for i in 0..THREADS {
            let _ = std::thread::Builder::new()
                .name(format!("victory-close-{i}"))
                .spawn(worker);
        }
    });
    add(JOBS, 1);
    QUEUE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(job);
    MORE.notify_one();
}

fn worker() {
    HERE.set(true);
    crate::cores::keep_helper_on_fast_cores("victory-close");
    loop {
        let job = {
            let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = queue.pop_front() {
                    break job;
                }
                queue = MORE.wait(queue).unwrap_or_else(|e| e.into_inner());
            }
        };
        if job
            .state
            .compare_exchange(WAITING, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            continue;
        }
        add(STARTED, 1);
        let mut stopped = false;
        for (shadow, at, len) in &job.ranges {
            if !enter(&job) {
                stopped = true;
                break;
            }
            let began = Instant::now();
            let bytes = shadow.update_early(*at, *len, job.check);
            IN_RANGE.fetch_sub(1, Ordering::SeqCst);
            add(EARLY_NS, began.elapsed().as_nanos() as u64);
            add(EARLY_BYTES, bytes as u64);
        }
        job.state.store(DONE, Ordering::Release);
        add(if stopped { STOPPED } else { FINISHED }, 1);
    }
}

/// Lets the pool begin a range of `job`: not while the lane prepares (it
/// waits for that to end), and not once the lane took the list (false).
/// Counted in [`IN_RANGE`] when it may.
fn enter(job: &Job) -> bool {
    loop {
        if job.cancel.load(Ordering::SeqCst) {
            return false;
        }
        // (The lane marks itself, then waits for those counted: one of the
        // two sees the other.)
        IN_RANGE.fetch_add(1, Ordering::SeqCst);
        if !LANE.load(Ordering::SeqCst) {
            return true;
        }
        IN_RANGE.fetch_sub(1, Ordering::SeqCst);
        let gate = GATE.lock().unwrap_or_else(|e| e.into_inner());
        if LANE.load(Ordering::SeqCst) {
            let _ = OPENED.wait_timeout(gate, std::time::Duration::from_millis(2));
        }
    }
}

/// The lane prepares a submission until what this returns is dropped.
pub(crate) struct Window;

impl Drop for Window {
    fn drop(&mut self) {
        SUB_CLOSE.store(0, Ordering::Relaxed);
        LANE.store(false, Ordering::SeqCst);
        let _gate = GATE.lock().unwrap_or_else(|e| e.into_inner());
        OPENED.notify_all();
    }
}

/// The lane begins preparing a submission whose lists' closes noted
/// `closed`: their early copies not begun are cancelled, no range of any is
/// begun until the window ends, and those running are waited for.
pub(crate) fn lane(closed: impl Iterator<Item = Closed>) -> Window {
    let counting = counting();
    let now = Instant::now();
    let mut stamp = u64::MAX;
    for c in closed {
        if let Some(job) = &c.job {
            job.cancel.store(true, Ordering::SeqCst);
            if job
                .state
                .compare_exchange(WAITING, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                add(CANCELLED_N, 1);
            }
        }
        if counting {
            let gap = now.saturating_duration_since(c.at).as_nanos() as u64;
            add(GAP_NS, gap);
            add(GAPS, 1);
            GAP_MIN.fetch_min(gap, Ordering::Relaxed);
            GAP_MAX.fetch_max(gap, Ordering::Relaxed);
            stamp = stamp.min(c.stamp);
        }
    }
    if counting {
        add(SUBMISSIONS, 1);
    }
    SUB_CLOSE.store(if stamp == u64::MAX { 0 } else { stamp }, Ordering::Relaxed);
    LANE.store(true, Ordering::SeqCst);
    if IN_RANGE.load(Ordering::SeqCst) > 0 {
        let waiting = Instant::now();
        while IN_RANGE.load(Ordering::SeqCst) > 0 {
            std::thread::yield_now();
        }
        add(LANE_WAIT_NS, waiting.elapsed().as_nanos() as u64);
    }
    Window
}

/// Whether a refresh on the lane counts its takes ([`lane_took`]).
pub(crate) fn lane_counts() -> bool {
    !early_here() && counting()
}

/// The lane's refresh of a copy took `pages` (page, its latest write note,
/// bytes, whether a landing bit is set) in `ns`.
pub(crate) fn lane_took(pages: &[(usize, u64, usize, bool)], ns: u64) {
    let close = SUB_CLOSE.load(Ordering::Relaxed);
    let all: usize = pages.iter().map(|p| p.2).sum();
    if all == 0 {
        return;
    }
    let moved: usize = pages
        .iter()
        .filter(|p| movable(p.1, close, p.3))
        .map(|p| p.2)
        .sum();
    let landed: usize = pages.iter().filter(|p| p.3).map(|p| p.2).sum();
    add(LANE_BYTES, all as u64);
    add(LANE_NS, ns);
    add(MOVABLE_BYTES, moved as u64);
    add(
        MOVABLE_NS,
        (ns as u128 * moved as u128 / all as u128) as u64,
    );
    add(LANDED_BYTES, landed as u64);
    if close == 0 {
        add(UNSTAMPED_BYTES, all as u64);
    }
}

/// Of the check: per copy and page, the early asking's number and a hash of
/// the page's bytes then.
static HASHED: Mutex<Option<HashMap<(u64, usize), (u64, u64, Instant)>>> = Mutex::new(None);

fn hash(from: usize, to: usize) -> Option<u64> {
    thread_local! {
        static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    BUF.with_borrow_mut(|buf| {
        buf.resize(to - from, 0);
        crate::host::read_into(from as *const u8, buf).then(|| crate::upsame::hash(0, buf))
    })
}

/// The check's early part: copy `copy`'s page `page`, title memory
/// `[from, to)` of it, as an asking numbered `now` left it.
pub(crate) fn hashed_early(copy: u64, page: usize, from: usize, to: usize, now: u64) {
    let Some(h) = hash(from, to) else {
        return;
    };
    HASHED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert((copy, page), (now, h, Instant::now()));
}

/// Whether the check looks at the lane's takes.
pub(crate) fn lane_checks() -> bool {
    !early_here() && mode() == 2
}

/// The check's lane part: the lane takes copy `copy`'s page `page` (title
/// memory `[from, to)` of it), latest note `write`.
pub(crate) fn checked_on_lane(
    copy: u64,
    page: usize,
    from: usize,
    to: usize,
    write: u64,
    landed: bool,
) {
    let Some((early, h, _)) = HASHED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|m| m.remove(&(copy, page)))
    else {
        return;
    };
    let what = check(write, early, landed, || hash(from, to) == Some(h));
    add(
        match what {
            Check::Newer => NEWER,
            Check::Landed => LANDED,
            Check::Same => SAME,
            Check::Differ => DIFFER,
        },
        1,
    );
}

/// The line, once a second.
pub(crate) fn line(frames: f64) {
    let s: Vec<f64> = STATS
        .iter()
        .map(|a| a.swap(0, Ordering::Relaxed) as f64)
        .collect();
    let (min, max) = (
        GAP_MIN.swap(u64::MAX, Ordering::Relaxed),
        GAP_MAX.swap(0, Ordering::Relaxed),
    );
    let guards = crate::watch::guard_counts();
    if !counting() && !MODE.either(|v| v.trim() != "0") {
        return;
    }
    if let Some(map) = HASHED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        map.retain(|_, e| e.2.elapsed() < std::time::Duration::from_secs(1));
    }
    let f = |i: usize| s[i] / frames;
    let mb = |i: usize| s[i] / frames / (1 << 20) as f64;
    let ms = |i: usize| s[i] / frames / 1e6;
    let gaps = s[GAPS];
    tracing::info!(
        "copies at list close per frame (VICTORY_CLOSE_COUNT={}, VICTORY_COPY_AT_CLOSE={}): lane-side refreshes took pages of {:.1} MB \
         (a page taken in part counts whole) in {:.2} ms (thread sum), of it no asking after its list's close found written and no landing bit {:.1} MB, {:.2} ms (pro rata by bytes; \
         close = the submission's earliest list close), with a landing bit {:.1} MB, in submissions with no close noted {:.1} MB; close to \
         the lane's start per list {:.2} ms mean, {:.2} min, {:.2} max (wall, {:.1} lists in {:.1} submissions); refreshes at close after a \
         title-writing step {:.1} MB, after a shader-write or host step {:.1} MB, ahead of those and touching shader writes pending at \
         close {:.1} MB; busy (thread sum): translators {:.2} ms, wide helpers' kept threads {:.2} ms, early copies {:.2} ms; early \
         copies (lists): queued {:.1}, started {:.1}, \
         finished {:.1}, cancelled before start {:.1}, stopped part-way {:.1}, taken early {:.1} MB; the lane waited for running ones {:.3} \
         ms (wall); blocks guarded again {:.0}, title write faults {:.0} (all threads; compare the arms); check: pages the lane would have \
         skipped {:.1}, of them differing {:.0} (must be 0), left out for a newer note {:.1}, for a landing bit {:.1}",
        COUNT.get().unwrap_or("0"),
        MODE.get().unwrap_or("0"),
        mb(LANE_BYTES),
        ms(LANE_NS),
        mb(MOVABLE_BYTES),
        ms(MOVABLE_NS),
        mb(LANDED_BYTES),
        mb(UNSTAMPED_BYTES),
        if gaps > 0.0 {
            s[GAP_NS] / gaps / 1e6
        } else {
            0.0
        },
        if gaps > 0.0 { min as f64 / 1e6 } else { 0.0 },
        max as f64 / 1e6,
        gaps / frames,
        f(SUBMISSIONS),
        mb(AFTER_TITLE),
        mb(AFTER_OTHER),
        mb(UNDER_PENDING),
        ms(TRANSLATE_NS),
        ms(WIDE_NS),
        ms(EARLY_NS),
        f(JOBS),
        f(STARTED),
        f(FINISHED),
        f(CANCELLED_N),
        f(STOPPED),
        mb(EARLY_BYTES),
        ms(LANE_WAIT_NS),
        guards[1] as f64 / frames,
        guards[0] as f64 / frames,
        f(SAME) + f(DIFFER),
        s[DIFFER],
        f(NEWER),
        f(LANDED),
    );
}

#[cfg(test)]
mod tests {
    use super::{Check, Kind, Place, Prefix, check, movable};

    #[test]
    fn refreshes_ahead_of_writes_are_early() {
        let mut p = Prefix::default();
        let steps = [
            Kind::Refresh,
            Kind::Other,
            Kind::Refresh,
            Kind::OtherWrite,
            Kind::Refresh,
            Kind::TitleWrite,
            Kind::Refresh,
            Kind::OtherWrite,
            Kind::Refresh,
        ];
        let places: Vec<Place> = steps.iter().filter_map(|&k| p.step(k)).collect();
        assert_eq!(
            places,
            [
                Place::Early,
                Place::Early,
                Place::AfterOther,
                Place::AfterTitle,
                Place::AfterTitle
            ]
        );
    }

    #[test]
    fn movable_needs_a_close_an_older_note_and_no_landing() {
        assert!(movable(0, 7, false), "never written");
        assert!(
            movable(7, 7, false),
            "found written by the asking current at close"
        );
        assert!(!movable(8, 7, false), "written after the close");
        assert!(!movable(3, 7, true), "a landing bit carries no number");
        assert!(!movable(0, 0, false), "no close known");
    }

    #[test]
    fn the_check_compares_only_what_the_lane_would_skip() {
        let never = || -> bool { panic!("not compared") };
        assert_eq!(check(9, 8, false, never), Check::Newer);
        assert_eq!(check(8, 8, true, never), Check::Landed);
        assert_eq!(check(8, 8, false, || true), Check::Same);
        assert_eq!(check(2, 8, false, || false), Check::Differ);
    }
}
