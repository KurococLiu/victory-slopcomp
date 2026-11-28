//! Where the time goes between the title's Signal of the fence its frame
//! pacer waits for (gta6.exe sub_4fb0ad0, `crate::native`) and our write of
//! that value (`VICTORY_FENCE_PATH=1`, read once; counting only, one
//! `fence path` line a second). Per signal of that fence, from the title's
//! call (`queue::signal`) to `fence::set`:
//! - lane: until it joins the line of flights (`host::late_signal`): the
//!   translator queue and our record and submit of what it was given
//!   before; of it, our record and submit of the flight just before it.
//! - card behind: until the card finished what it had before that flight
//!   (the host fence's value one below the flight's), stamped by a thread
//!   of ours that waits on the host fence value by value.
//! - card own: until the card finished that flight.
//! - pickup: until the thread that lands flights took it (`relay_worker`
//!   busy with earlier landings, or its wake).
//! - copies: that landing's copy-back (card fetch, merges) of all flights
//!   taken with it.
//! - telling: read-backs and everything ahead of it in that landing, to the
//!   write.
//!
//! The lane stage is split by what the thread that serves the line
//! (`queue::behind`) was doing meanwhile (`L_NAMES`): sending submissions
//! (and inside that: the heap-sync round, waits for landings, the submission
//! lock), presents, signals and waits, or standing at lists not translated,
//! at a fence Wait not reached, at a fence reached but not noticed yet (until
//! the 1 ms poll or a wake), at a memory value; with how fence-Wait stands
//! ended (the poll or a wake).
//!
//! A second line, `lane spans per frame`, splits the line's thread's time by
//! our spans (`crate::timeline::span`, which a build without `diagnostics`
//! keeps for this alone): each span's time less the spans opened inside it,
//! on that thread only, ms a frame, the biggest first. The submission's
//! stages (`submit: ...`), the lists' steps, card steps, refreshes and so on
//! are spans of their own.
//!
//! `VICTORY_LANE_GAPS=1` (read once, with `VICTORY_FENCE_PATH=1`; a timing
//! tool, not a speed change): a third line, `lane outside spans per frame`,
//! gives the line's thread's time with no span open (the frame budget's
//! "unaccounted": frame less the spans), split by the lane category in force
//! (`L_NAMES`: what `lane_now` / `inner` last said it does), ms a frame, with
//! the thread's wall time to check that spans and outside add up to it.
//!
//! `VICTORY_SET_WAKES` (`crate::flip::Pair`, `host::set_wakes`): 1 = a
//! landing that told fence values or bottom-of-pipe writes wakes the line at
//! once (else it is noticed at the 1 ms poll or when the helper thread has
//! reset the landed lists); default 0.
//!
//! `VICTORY_SIGNAL_FIRST` (`crate::flip::Pair`, read at every landing): 1 =
//! a landing takes the flights up to the first title signal behind a flight
//! and no more (the rest land right after it), so the signal does not wait
//! for the copy-back of flights sent after it; 2 = only at signals of the
//! fence the title waits for in its own loop; 0 = off (default).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use crate::split::ticks;

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_FENCE_PATH").is_some_and(|v| v == "1");
        if on {
            SPANS_ON.store(true, Relaxed);
            GAPS_ON.store(std::env::var_os("VICTORY_LANE_GAPS").is_some_and(|v| v == "1"), Relaxed);
            let _ = std::thread::Builder::new().name("victory-fence-path".into()).spawn(report);
        }
        on
    })
}

/// Whether the signals of the waited fence are followed: these lines, or
/// `crate::native`'s critical path (`VICTORY_TITLE_CRITICAL=1`).
fn recording() -> bool {
    on() || crate::native::critical()
}

/// The pacer's waits ended by a signal, by what they overlapped: before the
/// title's Signal call, the lane, the card, the landing; and how many (ticks;
/// `crate::native::critical`).
static CRITICAL: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// [`CRITICAL`], taken.
pub(crate) fn critical_taken() -> [u64; 5] {
    std::array::from_fn(|i| CRITICAL[i].swap(0, Relaxed))
}

/// Where the wait `[from, to)` for the signal `r` (set at `now`) lay.
fn critical(r: &Rec, now: u64, from: u64, to: u64) {
    let over = |a: u64, b: u64| to.min(b).saturating_sub(from.max(a));
    let lined = if r.lined == 0 { now } else { r.lined };
    let own = if r.card != 0 {
        card_done(r.card)
            .unwrap_or(if r.took != 0 { r.took } else { now })
            .max(lined)
    } else {
        lined
    };
    CRITICAL[0].fetch_add(over(0, r.called), Relaxed);
    CRITICAL[1].fetch_add(over(r.called, lined), Relaxed);
    CRITICAL[2].fetch_add(over(lined, own), Relaxed);
    CRITICAL[3].fetch_add(over(own, u64::MAX), Relaxed);
    CRITICAL[4].fetch_add(1, Relaxed);
}

/// The fence the title last waited for in its own loop (0: none yet).
static WAITED: AtomicUsize = AtomicUsize::new(0);

/// The title's wait loop asked for `fence` (a plausible blocking ask).
pub(crate) fn asked(fence: usize) {
    WAITED.store(fence, Relaxed);
}

pub(crate) fn waited(fence: usize) -> bool {
    fence != 0 && WAITED.load(Relaxed) == fence
}

/// What the line's thread does (lane categories).
pub(crate) const L_RUN: usize = 0;
pub(crate) const L_HEAP_SYNC: usize = 1;
pub(crate) const L_LANDINGS: usize = 2;
pub(crate) const L_SUBMIT_LOCK: usize = 3;
pub(crate) const L_PRESENT: usize = 4;
pub(crate) const L_OTHER: usize = 5;
pub(crate) const L_LISTS: usize = 6;
pub(crate) const L_WAIT: usize = 7;
pub(crate) const L_NOTICE: usize = 8;
pub(crate) const L_VALUE: usize = 9;
pub(crate) const L_EMPTY: usize = 10;
pub(crate) const L_LOOK: usize = 11;
const LN: usize = 12;
const L_NAMES: [&str; LN] = [
    "submissions (the rest of record+submit)",
    "heap-sync round",
    "waits for landings",
    "submission lock",
    "presents",
    "signals and waits",
    "stands at lists not translated",
    "stands at a fence Wait",
    "fence reached, not noticed",
    "stands at a memory value",
    "line empty",
    "the line's own",
];

struct Acc {
    cur: usize,
    since: u64,
    /// The fence a Wait stand stands at.
    fence: usize,
    sums: [u64; LN],
}

static ACC: Mutex<Acc> = Mutex::new(Acc { cur: L_LOOK, since: 0, fence: 0, sums: [0; LN] });

fn acc() -> std::sync::MutexGuard<'static, Acc> {
    ACC.lock().unwrap_or_else(|e| e.into_inner())
}

/// The last fences set and when (for the notice of a Wait stand).
static LAST_SET: [(AtomicUsize, AtomicU64); 16] = [const { (AtomicUsize::new(0), AtomicU64::new(0)) }; 16];

fn set_at(fence: usize) -> u64 {
    LAST_SET.iter().find(|(f, _)| f.load(Relaxed) == fence).map_or(0, |(_, t)| t.load(Relaxed))
}

fn note_set(fence: usize, at: u64) {
    let i = (fence >> 4).wrapping_mul(0x9e37_79b9) % LAST_SET.len();
    LAST_SET[i].1.store(at, Relaxed);
    LAST_SET[i].0.store(fence, Relaxed);
}

thread_local! {
    static LANE_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// This is the thread that serves the line.
pub(crate) fn lane_thread() {
    LANE_THREAD.set(true);
    on();
}

// Spans of the line's thread.

static SPANS_ON: AtomicBool = AtomicBool::new(false);
/// `VICTORY_LANE_GAPS=1`: time with no span open is charged by lane category.
static GAPS_ON: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct Spans {
    /// Open spans, the innermost last: id and name.
    open: Vec<(u32, &'static str)>,
    /// When the innermost was last charged.
    since: u64,
    last_id: u32,
    /// Ticks by name, not yet handed to [`SPAN_SUMS`].
    sums: Vec<(&'static str, u64)>,
    events: u32,
    /// With [`GAPS_ON`]: the lane category in force (none before the
    /// first), and ticks with no span open by category, not yet handed to
    /// [`GAP_SUMS`].
    lane: Option<usize>,
    outside: [u64; LN],
}

impl Spans {
    /// The innermost open span gets the time since it was last charged;
    /// with none open, the lane category in force (if followed).
    fn charge(&mut self, now: u64) {
        if let Some(&(_, name)) = self.open.last() {
            let t = now.saturating_sub(self.since);
            match self.sums.iter_mut().find(|s| s.0 == name) {
                Some(s) => s.1 += t,
                None => self.sums.push((name, t)),
            }
        } else if let Some(lane) = self.lane
            && self.since != 0
        {
            self.outside[lane] += now.saturating_sub(self.since);
        }
        self.since = now;
    }

    /// The line's thread does lane category `lane` from `now` on.
    fn lane_to(&mut self, lane: usize, now: u64) {
        self.charge(now);
        self.lane = Some(lane);
    }

    fn hand_over(&mut self) {
        self.events += 1;
        if self.events < 64 {
            return;
        }
        self.events = 0;
        for (k, t) in self.outside.iter_mut().enumerate() {
            if *t != 0 {
                GAP_SUMS[k].fetch_add(std::mem::take(t), Relaxed);
            }
        }
        let mut all = SPAN_SUMS.lock().unwrap_or_else(|e| e.into_inner());
        for (name, t) in self.sums.drain(..) {
            match all.iter_mut().find(|s| s.0 == name) {
                Some(s) => s.1 += t,
                None => all.push((name, t)),
            }
        }
    }
}

thread_local! {
    static SPANS: std::cell::RefCell<Spans> = std::cell::RefCell::new(Spans::default());
}

static SPAN_SUMS: Mutex<Vec<(&'static str, u64)>> = Mutex::new(Vec::new());
/// [`Spans::outside`] of the line's thread, handed over.
static GAP_SUMS: [AtomicU64; LN] = [const { AtomicU64::new(0) }; LN];

/// A span opens (`crate::timeline::span`): its id, 0 when not counted.
#[inline]
pub(crate) fn span_begin(name: &'static str) -> u32 {
    if !SPANS_ON.load(Relaxed) || !LANE_THREAD.get() {
        return 0;
    }
    SPANS.with_borrow_mut(|s| {
        s.charge(ticks());
        s.last_id = s.last_id.wrapping_add(1).max(1);
        s.open.push((s.last_id, name));
        s.last_id
    })
}

/// Span `id` goes on as `name`.
pub(crate) fn span_next(id: u32, name: &'static str) {
    SPANS.with_borrow_mut(|s| {
        s.charge(ticks());
        if let Some(o) = s.open.iter_mut().find(|o| o.0 == id) {
            o.1 = name;
        }
        s.hand_over();
    });
}

/// Span `id` ends (wherever it is among the open ones).
pub(crate) fn span_end(id: u32) {
    SPANS.with_borrow_mut(|s| {
        s.charge(ticks());
        s.open.retain(|o| o.0 != id);
        s.hand_over();
    });
}

impl Acc {
    fn switch(&mut self, to: usize, fence: usize, now: u64) {
        if GAPS_ON.load(Relaxed) {
            // (On the line's thread: `lane_now` and `inner` see to it. A
            // fence-Wait stand goes whole to its category, not split at the set.)
            SPANS.with_borrow_mut(|s| s.lane_to(to, now));
        }
        if self.since != 0 {
            let spent = now.saturating_sub(self.since);
            let set = if self.cur == L_WAIT { set_at(self.fence) } else { 0 };
            if set > self.since {
                let notice = now.saturating_sub(set).min(spent);
                self.sums[L_NOTICE] += notice;
                self.sums[L_WAIT] += spent - notice;
            } else {
                self.sums[self.cur] += spent;
            }
        }
        (self.cur, self.fence, self.since) = (to, fence, now);
    }

    fn at(&self, now: u64) -> [u64; LN] {
        let mut s = self.sums;
        if self.since != 0 {
            s[self.cur] += now.saturating_sub(self.since);
        }
        s
    }
}

/// The line's thread does `what` from now on (`fence`: the one a Wait
/// stand stands at).
pub(crate) fn lane_now(what: usize, fence: usize) {
    if !on() || !LANE_THREAD.get() {
        return;
    }
    acc().switch(what, fence, ticks());
}

/// Until dropped, the line's thread does `what`, inside what it did.
pub(crate) struct Inner(Option<(usize, usize)>);

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some((was, fence)) = self.0 {
            acc().switch(was, fence, ticks());
        }
    }
}

pub(crate) fn inner(what: usize) -> Inner {
    if !on() || !LANE_THREAD.get() {
        return Inner(None);
    }
    let mut a = acc();
    let was = (a.cur, a.fence);
    a.switch(what, 0, ticks());
    Inner(Some(was))
}

/// A stand of the line's thread ended: by its poll's time-out or a wake.
pub(crate) fn stand_ended(timed_out: bool) {
    if !on() || !LANE_THREAD.get() {
        return;
    }
    if acc().cur == L_WAIT {
        STANDS[usize::from(!timed_out)].fetch_add(1, Relaxed);
    }
}

/// Fence-Wait stands ended by the 1 ms poll, by a wake.
static STANDS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

static LANE_SUMS: [AtomicU64; LN] = [const { AtomicU64::new(0) }; LN];

#[derive(Clone, Copy, Default)]
struct Rec {
    fence: usize,
    value: u64,
    called: u64,
    lined: u64,
    /// The flight just before it in the line: begun, sent, host fence value.
    began: u64,
    sent: u64,
    card: u64,
    took: u64,
    copied: u64,
    after: u64,
    /// The line's thread's sums when it was called, then what they grew by
    /// until it joined the line of flights.
    lane: [u64; LN],
}

static RECS: Mutex<Vec<Rec>> = Mutex::new(Vec::new());

fn recs() -> std::sync::MutexGuard<'static, Vec<Rec>> {
    RECS.lock().unwrap_or_else(|e| e.into_inner())
}

fn with(fence: usize, value: u64, f: impl FnOnce(&mut Rec)) {
    if let Some(r) = recs().iter_mut().find(|r| r.fence == fence && r.value == value) {
        f(r);
    }
}

/// The title's queue Signal.
pub(crate) fn called(fence: usize, value: u64) {
    if !recording() || !waited(fence) {
        return;
    }
    let mut recs = recs();
    if recs.len() >= 64 {
        recs.remove(0);
    }
    let called = ticks();
    let lane = acc().at(called);
    recs.push(Rec { fence, value, called, lane, ..Rec::default() });
}

/// It joined the line of flights behind `before` (begun, sent, host fence
/// value of the flight just ahead of it), if one is there.
pub(crate) fn lined(fence: usize, value: u64, before: Option<(u64, u64, u64)>) {
    if !recording() {
        return;
    }
    static WATCH: Once = Once::new();
    WATCH.call_once(|| {
        let _ = std::thread::Builder::new().name("victory-fence-path-card".into()).spawn(watch_card);
    });
    let now = ticks();
    let lane = acc().at(now);
    with(fence, value, |r| {
        r.lined = now;
        for (k, v) in r.lane.iter_mut().enumerate() {
            *v = lane[k].saturating_sub(*v);
        }
        if let Some((began, sent, card)) = before {
            (r.began, r.sent, r.card) = (began, sent, card);
        }
    });
}

/// The thread that lands flights took it (`took`), the landing's copies
/// were done (`copied`), with `after` flights behind it in that landing.
pub(crate) fn landing(fence: usize, value: u64, took: u64, copied: u64, after: u64) {
    if !recording() {
        return;
    }
    with(fence, value, |r| (r.took, r.copied, r.after) = (took, copied, after));
}

/// Sums since the last line, in ticks where times.
const LANE: usize = 0;
const RECORD: usize = 1;
const BEHIND: usize = 2;
const OWN: usize = 3;
const PICKUP: usize = 4;
const COPIES: usize = 5;
const TELLING: usize = 6;
const TOTAL: usize = 7;
const COUNT: usize = 8;
const AT_ONCE: usize = 9;
const AFTER: usize = 10;
const NO_STAMP: usize = 11;
static SUMS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];

/// `VICTORY_SIGNAL_FIRST`: landings cut, flights put off to the next one.
pub(crate) static CUTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// `fence` was moved to `value`: the signals it covers end here.
pub(crate) fn set(fence: usize, value: u64) {
    if !recording() {
        return;
    }
    let now = ticks();
    note_set(fence, now);
    if !waited(fence) {
        return;
    }
    let done: Vec<Rec> = {
        let mut recs = recs();
        let (done, kept): (Vec<Rec>, Vec<Rec>) = recs.drain(..).partition(|r| r.fence == fence && r.value <= value);
        *recs = kept;
        done
    };
    let wait = crate::native::last_wait(fence);
    // (The wait counts once: against the newest value it covers.)
    let newest = done.iter().map(|r| r.value).max();
    for r in done {
        if let Some((from, to)) = wait
            && crate::native::critical()
            && Some(r.value) == newest
        {
            critical(&r, now, from, to);
        }
        if !on() {
            continue;
        }
        let stages = split(&r, now, card_done);
        for (k, v) in stages.iter().enumerate() {
            SUMS[k].fetch_add(*v, Relaxed);
        }
        if r.lined != 0 {
            for (k, v) in r.lane.iter().enumerate() {
                LANE_SUMS[k].fetch_add(*v, Relaxed);
            }
        }
    }
}

/// The stages of `r`, set at `now`; `done(v)` when the card finished host
/// fence value `v`, if known.
fn split(r: &Rec, now: u64, done: impl Fn(u64) -> Option<u64>) -> [u64; 12] {
    let mut s = [0u64; 12];
    s[COUNT] = 1;
    s[TOTAL] = now.saturating_sub(r.called);
    if r.lined == 0 {
        // Set at once (no flight in the air), or not by the line.
        s[LANE] = s[TOTAL];
        s[AT_ONCE] = 1;
        return s;
    }
    s[LANE] = r.lined.saturating_sub(r.called);
    if r.began != 0 {
        s[RECORD] = r.sent.min(r.lined).saturating_sub(r.began.max(r.called));
    }
    let mut end = r.lined;
    if r.card != 0 {
        let own = done(r.card);
        if own.is_none() {
            s[NO_STAMP] = 1;
        }
        let own = own.unwrap_or(if r.took != 0 { r.took } else { now });
        let before = done(r.card - 1).unwrap_or(r.lined).min(own);
        s[BEHIND] = before.saturating_sub(end);
        end = end.max(before);
        s[OWN] = own.saturating_sub(end);
        end = end.max(own);
    }
    if r.took != 0 {
        s[PICKUP] = r.took.saturating_sub(end);
        end = end.max(r.took);
        s[COPIES] = r.copied.saturating_sub(end);
        end = end.max(r.copied);
        s[AFTER] = r.after;
    }
    s[TELLING] = now.saturating_sub(end);
    s
}

/// When the card finished each host fence value (the last few thousand).
const RING: usize = 4096;
static STAMPS: [(AtomicU64, AtomicU64); RING] = [const { (AtomicU64::new(0), AtomicU64::new(0)) }; RING];

fn card_done(value: u64) -> Option<u64> {
    let (v, t) = &STAMPS[value as usize % RING];
    (v.load(Relaxed) == value).then(|| t.load(Relaxed))
}

fn stamp(value: u64, at: u64) {
    let (v, t) = &STAMPS[value as usize % RING];
    t.store(at, Relaxed);
    v.store(value, Relaxed);
}

/// Waits on the host's fence value by value and stamps when each was
/// reached.
fn watch_card() {
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    let Some(fence) = crate::host::card_fence() else {
        return;
    };
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        return;
    };
    // SAFETY: plain queries and waits on the host's fence with our event.
    unsafe {
        let mut next = fence.GetCompletedValue().wrapping_add(1);
        loop {
            if fence.SetEventOnCompletion(next, event).is_ok() {
                WaitForSingleObject(event, 500);
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
            let reached = fence.GetCompletedValue();
            if reached == u64::MAX {
                return;
            }
            if reached < next {
                continue;
            }
            let now = ticks();
            for v in next.max(reached.saturating_sub(RING as u64 - 1))..=reached {
                stamp(v, now);
            }
            next = reached + 1;
        }
    }
}

fn report() {
    let (mut at, mut at_ticks, mut frames) = (Instant::now(), ticks(), crate::queue::presented());
    let mut cuts = [0u64; 2];
    let mut stands = [0u64; 2];
    let mut span_was: Vec<(&'static str, u64)> = Vec::new();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let (now, now_ticks, now_frames) = (Instant::now(), ticks(), crate::queue::presented());
        let per_ms = now_ticks.wrapping_sub(at_ticks) as f64 / ((now - at).as_secs_f64() * 1000.0);
        let fr = now_frames.saturating_sub(frames).max(1) as f64;
        let wall = (now - at).as_secs_f64() * 1000.0 / fr;
        (at, at_ticks, frames) = (now, now_ticks, now_frames);
        let s: Vec<u64> = SUMS.iter().map(|a| a.swap(0, Relaxed)).collect();
        let c: Vec<u64> = CUTS
            .iter()
            .zip(cuts.iter_mut())
            .map(|(a, was)| {
                let n = a.load(Relaxed);
                let d = n.wrapping_sub(*was);
                *was = n;
                d
            })
            .collect();
        let n = s[COUNT].max(1) as f64;
        let ms = |k: usize| s[k] as f64 / per_ms / n;
        let lined = s[COUNT].saturating_sub(s[AT_ONCE]).max(1) as f64;
        let mut lane = String::new();
        for (k, name) in L_NAMES.iter().enumerate() {
            use std::fmt::Write;
            let v = LANE_SUMS[k].swap(0, Relaxed) as f64 / per_ms / lined;
            let _ = write!(lane, "{}{name} {v:.2}", if k == 0 { "" } else { ", " });
        }
        let st: Vec<f64> = STANDS
            .iter()
            .zip(stands.iter_mut())
            .map(|(a, was)| {
                let v = a.load(Relaxed);
                let d = v.wrapping_sub(*was);
                *was = v;
                d as f64 / fr
            })
            .collect();
        tracing::info!(
            "fence path (VICTORY_FENCE_PATH; the fence the title waits for {:#x}, its queue Signal to our write of the value): \
             {:.2} signals a frame, ms each: lane {:.2} (our record+submit of the flight before it {:.2}), card behind {:.2}, \
             card own {:.2}, pickup {:.2}, copies {:.2}, telling {:.2}, total {:.2}; set at once {}, flights landed behind it \
             {:.1}, no card stamp {}; SIGNAL_FIRST {}: cuts {:.2}, flights put off {:.2} a frame; lane split ms each (of \
             signals that joined the line): {lane}; fence-Wait stands ended by the 1 ms poll {:.1}, by a wake {:.1} a \
             frame; SET_WAKES {}",
            WAITED.load(Relaxed),
            s[COUNT] as f64 / fr,
            ms(LANE),
            ms(RECORD),
            ms(BEHIND),
            ms(OWN),
            ms(PICKUP),
            ms(COPIES),
            ms(TELLING),
            ms(TOTAL),
            s[AT_ONCE],
            s[AFTER] as f64 / n,
            s[NO_STAMP],
            crate::host::signal_first_mode(),
            c[0] as f64 / fr,
            c[1] as f64 / fr,
            st[0],
            st[1],
            crate::host::set_wakes_mode(),
        );
        // The line's thread by span.
        let mut spans: Vec<(&'static str, u64)> = {
            let all = SPAN_SUMS.lock().unwrap_or_else(|e| e.into_inner());
            all.iter()
                .map(|&(name, t)| (name, t - span_was.iter().find(|w| w.0 == name).map_or(0, |w| w.1)))
                .collect()
        };
        for &(name, t) in &spans {
            match span_was.iter_mut().find(|w| w.0 == name) {
                Some(w) => w.1 += t,
                None => span_was.push((name, t)),
            }
        }
        spans.sort_by(|a, b| b.1.cmp(&a.1));
        let total: u64 = spans.iter().map(|s| s.1).sum();
        let per_frame = |t: u64| t as f64 / per_ms / fr;
        let mut text = String::new();
        for &(name, t) in spans.iter().take(24) {
            use std::fmt::Write;
            let _ = write!(text, "; {name} {:.2}", per_frame(t));
        }
        let rest: u64 = spans.iter().skip(24).map(|s| s.1).sum();
        tracing::info!(
            "lane spans per frame (VICTORY_FENCE_PATH; the line's thread, each span's time less the spans inside it, ms): \
             in spans {:.2}{text}; the rest {:.2}",
            per_frame(total),
            per_frame(rest)
        );
        if GAPS_ON.load(Relaxed) {
            let gaps: Vec<u64> = GAP_SUMS.iter().map(|a| a.swap(0, Relaxed)).collect();
            let outside: u64 = gaps.iter().sum();
            let mut text = String::new();
            for (name, &t) in L_NAMES.iter().zip(&gaps) {
                use std::fmt::Write;
                let _ = write!(text, "; {name} {:.2}", per_frame(t));
            }
            tracing::info!(
                "lane outside spans per frame (VICTORY_LANE_GAPS; the line's thread with no span open, by the lane category in \
                 force, ms): outside {:.2}{text}; check: in spans + outside {:.2} of the wall {:.2}",
                per_frame(outside),
                per_frame(total + outside),
                wall
            );
        }
    }
}

/// Where a landing of `kinds` (per thing in the line: whether it is a
/// flight, whether it is a signal the switch cuts at) ends with
/// `VICTORY_SIGNAL_FIRST`: after the first such signal behind a flight.
pub(crate) fn cut_after(kinds: impl IntoIterator<Item = (bool, bool)>) -> Option<usize> {
    let mut flown = false;
    for (i, (flight, signal)) in kinds.into_iter().enumerate() {
        if flight {
            flown = true;
        } else if signal && flown {
            return Some(i + 1);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_landing_ends_at_the_first_signal_behind_a_flight() {
        // signal, flight, write, signal, flight, signal
        let kinds = [(false, true), (true, false), (false, false), (false, true), (true, false), (false, true)];
        assert_eq!(cut_after(kinds), Some(4));
        assert_eq!(cut_after([(true, false), (false, false)]), None);
        assert_eq!(cut_after([(false, true), (false, true)]), None);
        assert_eq!(cut_after([]), None);
    }

    #[test]
    fn a_span_is_charged_less_the_spans_inside_it() {
        let mut s = Spans::default();
        s.charge(100);
        s.open.push((1, "outer"));
        s.charge(110);
        s.open.push((2, "inner"));
        s.charge(150);
        s.open.retain(|o| o.0 != 2);
        s.charge(160);
        // A span ended out of order: the innermost still gets the time.
        s.open.push((3, "late"));
        s.charge(170);
        s.open.retain(|o| o.0 != 1);
        s.charge(200);
        s.open.retain(|o| o.0 != 3);
        let get = |n: &str| s.sums.iter().find(|x| x.0 == n).map_or(0, |x| x.1);
        assert_eq!((get("outer"), get("inner"), get("late")), (20, 40, 40));
    }

    /// `VICTORY_LANE_GAPS`: time with no span open goes to the lane category
    /// in force when it passed; with the spans it adds up to the wall time
    /// from the first charge.
    #[test]
    fn time_outside_spans_goes_to_the_lane_category() {
        let mut s = Spans::default();
        // No category known yet: nothing charged outside.
        s.charge(100);
        s.lane_to(L_EMPTY, 120);
        s.charge(150);
        s.open.push((1, "a"));
        s.charge(180);
        s.open.retain(|o| o.0 != 1);
        // Inside a span a switch charges the span, as its end would.
        s.open.push((2, "b"));
        s.lane_to(L_PRESENT, 190);
        s.charge(200);
        s.open.retain(|o| o.0 != 2);
        s.lane_to(L_LOOK, 230);
        s.charge(260);
        let get = |n: &str| s.sums.iter().find(|x| x.0 == n).map_or(0, |x| x.1);
        assert_eq!((get("a"), get("b")), (30, 20));
        assert_eq!((s.outside[L_EMPTY], s.outside[L_PRESENT], s.outside[L_LOOK]), (30, 30, 30));
        let outside: u64 = s.outside.iter().sum();
        assert_eq!(get("a") + get("b") + outside, 260 - 120);
    }

    #[test]
    fn a_wait_stand_splits_at_the_set() {
        let mut a = Acc { cur: L_LOOK, since: 0, fence: 0, sums: [0; LN] };
        a.switch(L_WAIT, 0x7770, 100);
        note_set(0x7770, 130);
        a.switch(L_LOOK, 0, 150);
        assert_eq!((a.sums[L_WAIT], a.sums[L_NOTICE]), (30, 20));
        // Set before the stand began: all of it a wait.
        a.switch(L_WAIT, 0x7770, 200);
        a.switch(L_RUN, 0, 260);
        assert_eq!((a.sums[L_WAIT], a.sums[L_NOTICE]), (90, 20));
        assert_eq!(a.at(300)[L_RUN], 40);
    }

    #[test]
    fn stages_add_up_to_the_total() {
        let r = Rec {
            fence: 1,
            value: 2,
            called: 100,
            lined: 160,
            began: 120,
            sent: 150,
            card: 7,
            took: 400,
            copied: 450,
            after: 2,
            lane: [0; LN],
        };
        let done = |v: u64| match v {
            6 => Some(200),
            7 => Some(300),
            _ => None,
        };
        let s = split(&r, 500, done);
        assert_eq!(s[LANE], 60);
        assert_eq!(s[RECORD], 30);
        assert_eq!(s[BEHIND], 40);
        assert_eq!(s[OWN], 100);
        assert_eq!(s[PICKUP], 100);
        assert_eq!(s[COPIES], 50);
        assert_eq!(s[TELLING], 50);
        let sum = s[LANE] + s[BEHIND] + s[OWN] + s[PICKUP] + s[COPIES] + s[TELLING];
        assert_eq!(sum, s[TOTAL]);
        // Set at once: all of it in the lane.
        let at_once = split(&Rec { called: 10, ..Rec::default() }, 30, done);
        assert_eq!((at_once[LANE], at_once[AT_ONCE]), (20, 1));
        // The card done before it joined: no card time.
        let early = split(&Rec { lined: 350, took: 360, copied: 370, ..r }, 400, done);
        assert_eq!((early[BEHIND], early[OWN], early[PICKUP]), (0, 0, 10));
    }
}

#[cfg(test)]
mod critical_tests {
    use super::*;

    #[test]
    fn a_wait_is_split_by_the_stages_it_overlaps() {
        let r = Rec { called: 100, lined: 200, ..Rec::default() };
        let _ = critical_taken();
        critical(&r, 300, 50, 300);
        assert_eq!(critical_taken(), [50, 100, 0, 100, 1]);
        // A wait that began after the signal joined the line.
        critical(&r, 300, 250, 300);
        assert_eq!(critical_taken(), [0, 0, 0, 50, 1]);
    }
}
