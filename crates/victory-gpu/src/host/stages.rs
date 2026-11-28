//! Two stages of the submit line (`VICTORY_SUBMIT_STAGES=2`; 1, the one
//! thread, by default). Ported from `local/cf-submit2` 57f8657a (the map of what
//! one submission shares with the next is `gaps\cfbase-submit2.md`).
//!
//! The line's thread (`crate::queue::behind`) prepares and sends every
//! submission, and it is the frame's critical path: the title's fence signals
//! wait in the line for the submissions ahead of them. Here a second thread
//! (`victory-send`) takes the end of each submission off it: the copies in the
//! card's memory (`Host::card_before`), the sending and its signal, the flight
//! into the line, the settles due after it and the landed lists' reset. The
//! line's thread prepares the next submission meanwhile (its asking, card
//! steps, refreshes in front, steps, flush), as far as nothing it does depends
//! on the one being sent.
//!
//! What is kept, and where:
//! - A submission's shader writes are declared (`Shadow::writing`) before it
//!   is handed over, under its own number: the next one's refreshes leave
//!   them alone and its stale check sees them, as before.
//! - What the submissions in hand write when they land ([`Hand::written`]) is
//!   not in the line yet: a submission that reads any of it, copies into it,
//!   or runs a step of ours, waits until the hand is empty ([`gate`]); then
//!   the checks of the line see them.
//! - Their bottom-of-pipe writes count for the waits for memory values
//!   ([`with_hand`], under the line's lock: they leave the hand inside the
//!   lock that puts them in the line).
//! - Every settle, every other submission (presents, the translators', the
//!   timeline's), every drain of the title's, a present, and the sweep
//!   ("nothing in the air") first wait until the hand is empty: values on the
//!   host fence reach the queue in order, and what waits for landings waits
//!   for these too. The thread that sends takes no lock of the submission's,
//!   so a holder of it can wait for that thread.
//! - Fence signals that come while it holds anything go behind it (FIFO).
//! - The journal's one standing asking is the preparing's alone: the thread
//!   that sends asks nothing (`card_before` reads the copies' marks, not the
//!   write watch), and the asking of submission N+1 begins after N was
//!   handed over, as it began after N was sent.
//!
//! The switch is a [`crate::flip::Pair`], taken only at a present, after the
//! hand is emptied: a frame is submitted one way throughout, and the way with
//! one thread starts with nothing in hand. It needs the relay.
//!
//! Nothing is skipped: each submission's work is the same, in the same order;
//! only the thread of its last part changes. So there is no verify mode; the
//! line counts the waits of each kind (a "reads what it sends" wait is a
//! submission prepared behind one in hand that had to wait for it).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use super::{HostList, Prepared};

/// What the thread that sends is given, in order.
enum Task {
    Send(Box<Prepared>),
    /// A fence signal (the fence, held, and the value) behind what it holds.
    Signal(crate::fence::FenceRef, u64),
}

// SAFETY: D3D12 objects (free-threaded) and host lists no one records into;
// a task is touched by the thread that hands it over and then by the thread
// that sends, one after the other.
unsafe impl Send for Task {}

/// Of a submission in hand: what the line will learn of it.
pub(super) struct Hand {
    number: u64,
    /// Title memory it writes (in order, joined).
    pub(super) written: Vec<(usize, usize)>,
    /// Its bottom-of-pipe writes.
    pub(super) writes: Vec<(usize, crate::queue::Written, usize)>,
}

struct State {
    tasks: VecDeque<Task>,
    /// A task taken and not done.
    running: bool,
    /// The submissions handed over and not in the line yet, oldest first.
    hand: VecDeque<Hand>,
}

static STATE: Mutex<State> = Mutex::new(State {
    tasks: VecDeque::new(),
    running: false,
    hand: VecDeque::new(),
});
/// A task came.
static WORK: Condvar = Condvar::new();
/// A task was done.
static MOVED: Condvar = Condvar::new();

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

thread_local! {
    static SENDS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Submissions the thread that sends may hold before the line's thread waits
/// for room.
const MOST: usize = 2;

/// Why something waited for the thread that sends to hold nothing.
#[derive(Clone, Copy)]
pub(crate) enum Why {
    /// The line's thread: no room in the hand.
    Room = 0,
    /// It reads (or copies into, or runs a step of ours over) what the hand
    /// writes ([`gate`]).
    Reads,
    /// A settle or a wait for landings.
    Settle,
    /// A present.
    Present,
    /// Another submission (not split), or the timeline's.
    Serial,
    /// A settle due right after the submission handed over.
    After,
    /// A thread of the title (its settles and drains), never the line's.
    Title,
}
const WHYS: usize = 7;
const WHY_NAMES: [&str; WHYS] = [
    "room",
    "reads what it sends",
    "a settle",
    "a present",
    "another submission",
    "a settle after it",
    "title threads",
];

/// Since the last frame-rate line: per [`Why`], waits and microseconds.
static WAITED: [[AtomicU64; 2]; WHYS] = [const { [const { AtomicU64::new(0) }; 2] }; WHYS];
/// Microseconds of the thread that sends, by what: copies in the card's
/// memory, the sending, what follows; idle; times it found nothing.
pub(super) const B_CARD: usize = 0;
pub(super) const B_EXEC: usize = 1;
pub(super) const B_AFTER: usize = 2;
const B_IDLE: usize = 3;
const B_EMPTY: usize = 4;
/// Submissions handed over, signals put behind them, the most in hand; the
/// microseconds the thread that sends worked while the line's thread was
/// preparing the next submission (the overlap).
const HANDED: usize = 5;
const SIGNALS: usize = 6;
const DEEPEST: usize = 7;
const OVERLAP: usize = 8;
/// The line's thread: its look at what the hand writes ([`gate`]), and its
/// waits for the submission lock.
const GATE: usize = 9;
const LOCK: usize = 10;
/// Other threads' settles (`settle_now`): the submission lock held while
/// they wait for landings, and how many.
const HELD: usize = 11;
const HELD_N: usize = 12;
/// `VICTORY_STAGES_EARLY`: gates that waited for the blocking submissions
/// alone, their microseconds, and (2) those still blocked after (must be 0).
const EARLY_N: usize = 13;
const EARLY_US: usize = 14;
const EARLY_MISSED: usize = 15;
static STATS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];

/// Whether the line's thread is preparing a submission now (for the overlap).
static PREPARING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) fn spent(i: usize, began: Instant) {
    STATS[i].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
}

/// The line's thread begins (true) or ends preparing a split submission.
pub(super) fn preparing(on: bool) {
    PREPARING.store(on, Relaxed);
}

/// Whether the line's thread hands its submissions over: the arm in force
/// for this frame.
pub(crate) fn split() -> bool {
    match ARM.load(Relaxed) {
        0 => {
            let on = asked();
            ARM.store(1 + u8::from(on), Relaxed);
            on
        }
        arm => arm == 2,
    }
}

/// 0 not asked yet, 1 one thread, 2 two stages.
static ARM: AtomicU8 = AtomicU8::new(0);

fn asked() -> bool {
    static STAGES: crate::flip::Pair = crate::flip::Pair::new("VICTORY_SUBMIT_STAGES");
    STAGES.get().is_some_and(|v| v.trim() == "2") && allowed() && started()
}

/// What two stages need: the relay (a settle waits for the landing thread,
/// and never needs the submission lock's value); not with levels given memory
/// on demand (their tile mappings go to the queue while a submission is
/// prepared, and would overtake the one in hand) nor with the uploads' check
/// (it compares at rest).
fn allowed() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        let ok = super::relay() && !crate::tiles::wanted() && !super::upcheck::on();
        if !ok && asked_at_all() {
            tracing::warn!("VICTORY_SUBMIT_STAGES=2 needs the relay, and not VICTORY_LEVELS_ON_DEMAND or the uploads' check: one thread");
        }
        ok
    })
}

/// Whether the switch is set at all.
fn asked_at_all() -> bool {
    static SET: OnceLock<bool> = OnceLock::new();
    *SET.get_or_init(|| std::env::var_os("VICTORY_SUBMIT_STAGES").is_some())
}

/// A present in the line (on the line's thread): the hand is emptied, the
/// present is shown, and the arm for the next frame taken.
pub(crate) fn present(show: impl FnOnce()) {
    AFTER_PRESENT.store(true, Relaxed);
    idle_wait(Why::Present);
    show();
    if ARM.load(Relaxed) != 0 {
        ARM.store(1 + u8::from(asked()), Relaxed);
    }
}

/// Starts the thread, once: whether there is one.
fn started() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let made = std::thread::Builder::new().name("victory-send".into()).spawn(|| {
            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
            // SAFETY: this thread's own priority.
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
            crate::cores::keep_on_fast_cores("victory-send");
            SENDS.set(true);
            // (It waits for nothing the line holds.)
            crate::queue::no_drain_here();
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(serve));
            if ended.is_err() {
                super::fail(format_args!("the thread that sends prepared submissions panicked"));
            }
        });
        match made {
            Ok(_) => {
                tracing::info!(most = MOST, "submissions are prepared by the line's thread and sent by another (VICTORY_SUBMIT_STAGES=2)");
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "no thread to send prepared submissions: one thread does both");
                false
            }
        }
    })
}

fn serve() -> ! {
    let host = super::host();
    loop {
        let task = {
            let mut s = state();
            if s.tasks.is_empty() {
                STATS[B_EMPTY].fetch_add(1, Relaxed);
                let idle = Instant::now();
                let _idle = crate::split::timed(crate::split::Kind::Empty);
                while s.tasks.is_empty() {
                    s = WORK.wait(s).unwrap_or_else(|e| e.into_inner());
                }
                spent(B_IDLE, idle);
            }
            s.running = true;
            s.tasks.pop_front()
        };
        {
            let _split = crate::split::timed(crate::split::Kind::Jobs);
            let began = Instant::now();
            let overlapped = PREPARING.load(Relaxed);
            match task {
                Some(Task::Send(p)) => match host {
                    Some(host) => host.send_prepared(*p),
                    None => drop(p),
                },
                Some(Task::Signal(fence, value)) => set(fence, value),
                None => {}
            }
            if overlapped || PREPARING.load(Relaxed) {
                spent(OVERLAP, began);
            }
        }
        state().running = false;
        MOVED.notify_all();
    }
}

/// A fence signal, behind the flights in the air or now.
fn set(fence: crate::fence::FenceRef, value: u64) {
    if !super::late_signal(fence.as_this(), value) {
        crate::fence::set(fence.as_this(), value);
    }
}

/// Whether the thread that sends holds anything.
pub(super) fn busy() -> bool {
    let s = state();
    s.running || !s.tasks.is_empty()
}

/// Waits until the thread that sends holds nothing (not on that thread).
pub(crate) fn idle_wait(why: Why) {
    if SENDS.get() {
        return;
    }
    let mut s = state();
    if !s.running && s.tasks.is_empty() {
        return;
    }
    let why = if crate::queue::line_thread() { why } else { Why::Title };
    let began = Instant::now();
    while s.running || !s.tasks.is_empty() {
        s = MOVED.wait(s).unwrap_or_else(|e| e.into_inner());
    }
    drop(s);
    WAITED[why as usize][0].fetch_add(1, Relaxed);
    WAITED[why as usize][1].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
}

/// Before a split submission of `runs` is prepared: if it reads what one in
/// hand writes when it lands, the hand is emptied first.
pub(super) fn gate(runs: &[&HostList]) {
    let began = Instant::now();
    let blocked = if gate_once() {
        // What the hand writes, joined, looked at once and outside the
        // state's lock (which the thread that sends takes at every step): a
        // look over all of the submission's steps for each submission in hand,
        // under the lock, was ~16 ms a frame of the line's thread on the deck.
        // (The hand only shrinks meanwhile: the line's thread alone adds.)
        let mut written = Vec::new();
        {
            let s = state();
            if s.hand.is_empty() {
                return;
            }
            for h in &s.hand {
                super::join_ranges(&mut written, h.written.iter().copied());
            }
        }
        super::blocked_by(&written, runs, false).is_some()
    } else {
        state().hand.iter().any(|h| super::blocked_by(&h.written, runs, false).is_some())
    };
    spent(GATE, began);
    if !blocked {
        return;
    }
    let early = stages_early();
    if early == 0 {
        idle_wait(Why::Reads);
        return;
    }
    // `VICTORY_STAGES_EARLY`: only until the submissions in hand that it
    // reads are in the line (sent, their writes noted there, where the checks
    // of the line see them), not until the thread that sends holds nothing
    // (their settles after them and the landed lists' reset, the tasks behind).
    let waited = Instant::now();
    let mut s = state();
    let blocking: Vec<u64> = s.hand.iter().filter(|h| super::blocked_by(&h.written, runs, false).is_some()).map(|h| h.number).collect();
    while s.hand.iter().any(|h| blocking.contains(&h.number)) {
        s = MOVED.wait(s).unwrap_or_else(|e| e.into_inner());
    }
    // The check (2): what is left in hand blocks none of it (must stay 0).
    if early == 2 && s.hand.iter().any(|h| super::blocked_by(&h.written, runs, false).is_some()) {
        STATS[EARLY_MISSED].fetch_add(1, Relaxed);
    }
    drop(s);
    STATS[EARLY_N].fetch_add(1, Relaxed);
    spent(EARLY_US, waited);
    WAITED[Why::Reads as usize][0].fetch_add(1, Relaxed);
    WAITED[Why::Reads as usize][1].fetch_add(waited.elapsed().as_micros() as u64, Relaxed);
}

/// Whether [`gate`] waits only for the submissions in hand that the next one
/// reads to be in the line (`VICTORY_STAGES_EARLY`, a [`crate::flip::Pair`
/// read at each submission): 1 does; 2 does and checks that nothing left in
/// hand blocks it (counts those that do: must be 0); 0, the default, waits for
/// the thread that sends to hold nothing.
fn stages_early() -> u8 {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_STAGES_EARLY");
    MODE.get().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

/// Whether [`gate`] looks at the hand's writes joined, once, outside the
/// state's lock (`VICTORY_STAGES_GATE`, a [`crate::flip::Pair`] read at each
/// submission; 0, the default: once per submission in hand, under the lock).
/// Either way the same submissions wait.
fn gate_once() -> bool {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_STAGES_GATE");
    MODE.get().is_some_and(|v| v.trim() == "1")
}

/// The line's thread waited `began` until now for the submission lock (both
/// arms; for the line).
pub(super) fn lock_waited(began: Instant) {
    spent(LOCK, began);
}

/// A settle of another thread's held the submission lock `began` until now.
pub(super) fn held(began: Instant) {
    spent(HELD, began);
    STATS[HELD_N].fetch_add(1, Relaxed);
}

/// The title memory a submission of `runs` writes when it lands, as
/// [`super::joinable`] gathers it, with the picked views' and the textures'
/// copy-backs: in order, joined.
pub(super) fn written_by(
    runs: &[&HostList],
    declared: &[super::Declared],
    picked: &crate::picked::Ranges,
    texture_backs: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let mut written: Vec<(usize, usize)> = declared.iter().flat_map(|(_, ranges)| ranges.iter().copied()).collect();
    written.extend(picked.written.iter().map(|(_, at, len)| (*at, *at + *len)));
    written.extend(texture_backs.iter().copied());
    for list in runs {
        written.extend(list.deferred().writes.iter().map(|&(at, _, bytes)| (at, at + bytes)));
    }
    let mut joined = Vec::new();
    super::join_ranges(&mut joined, written);
    joined
}

/// Hands a prepared submission over (on the line's thread, under the
/// submission lock, which the thread that sends never takes).
pub(super) fn hand(p: Box<Prepared>) {
    let mut s = state();
    if s.tasks.len() + usize::from(s.running) >= MOST {
        let began = Instant::now();
        while s.tasks.len() + usize::from(s.running) >= MOST {
            s = MOVED.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        WAITED[Why::Room as usize][0].fetch_add(1, Relaxed);
        WAITED[Why::Room as usize][1].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
    }
    s.hand.push_back(Hand {
        number: p.number,
        written: p.written.clone(),
        writes: p.writes.clone(),
    });
    s.tasks.push_back(Task::Send(p));
    STATS[HANDED].fetch_add(1, Relaxed);
    STATS[DEEPEST].fetch_max((s.tasks.len() + usize::from(s.running)) as u64, Relaxed);
    drop(s);
    WORK.notify_one();
}

/// Submission `number` was put in the line (under the line's lock): it
/// leaves the hand.
pub(super) fn in_line(number: u64) {
    let mut s = state();
    if let Some(at) = s.hand.iter().position(|h| h.number == number) {
        s.hand.remove(at);
    }
    drop(s);
    // (A gate may wait for this one alone: `VICTORY_STAGES_EARLY`.)
    MOVED.notify_all();
}

/// `f` of the submissions in hand (the caller holds the line's lock).
pub(super) fn with_hand<R>(f: impl FnOnce(&VecDeque<Hand>) -> R) -> R {
    f(&state().hand)
}

/// A fence signal of a queue: behind what the thread that sends holds, if
/// it holds anything; else behind the flights in the air, or now.
pub(crate) fn signal(fence: crate::fence::FenceRef, value: u64) {
    {
        let mut s = state();
        if s.running || !s.tasks.is_empty() {
            s.tasks.push_back(Task::Signal(fence, value));
            STATS[SIGNALS].fetch_add(1, Relaxed);
            drop(s);
            WORK.notify_one();
            return;
        }
    }
    set(fence, value);
}

/// The line's thread's span "submit: the submission lock", per frame
/// ([`lock_span`]): all of it, the lock, the gate (its look and its wait for
/// the hand), the upscalings noted (the streamline loop); submissions; those
/// over a millisecond, their time, of them the first after a present and those
/// with pipelines being made; the longest.
static SPAN: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];
const S_ALL: usize = 0;
const S_LOCK: usize = 1;
const S_GATE: usize = 2;
const S_UPSCALE: usize = 3;
const S_N: usize = 4;
const S_SPIKES: usize = 5;
const S_SPIKE_US: usize = 6;
const S_SPIKE_PRESENT: usize = 7;
const S_SPIKE_MAKING: usize = 8;
const S_LONGEST: usize = 9;
const S_REST: usize = 10;
/// A present went by since the last submission's span.
static AFTER_PRESENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The span began at `began`; `at`: the lock had, the gate done, the
/// upscalings noted; it ends now.
pub(super) fn lock_span(began: Instant, at: [Instant; 3]) {
    let us = |a: Instant, b: Instant| b.saturating_duration_since(a).as_micros() as u64;
    let now = Instant::now();
    let all = us(began, now);
    SPAN[S_ALL].fetch_add(all, Relaxed);
    SPAN[S_LOCK].fetch_add(us(began, at[0]), Relaxed);
    SPAN[S_GATE].fetch_add(us(at[0], at[1]), Relaxed);
    SPAN[S_UPSCALE].fetch_add(us(at[1], at[2]), Relaxed);
    SPAN[S_REST].fetch_add(us(at[2], now), Relaxed);
    SPAN[S_N].fetch_add(1, Relaxed);
    SPAN[S_LONGEST].fetch_max(all, Relaxed);
    let after_present = AFTER_PRESENT.swap(false, Relaxed);
    if all >= 1000 {
        SPAN[S_SPIKES].fetch_add(1, Relaxed);
        SPAN[S_SPIKE_US].fetch_add(all, Relaxed);
        if after_present {
            SPAN[S_SPIKE_PRESENT].fetch_add(1, Relaxed);
        }
        if crate::pipeline::making() > 0 {
            SPAN[S_SPIKE_MAKING].fetch_add(1, Relaxed);
        }
    }
}

fn lock_span_line(frames: f64) {
    let s: Vec<f64> = SPAN.iter().map(|s| s.swap(0, Relaxed) as f64).collect();
    if s[S_N] == 0.0 {
        return;
    }
    let ms = |us: f64| us / 1000.0 / frames;
    tracing::info!(
        "the line's span 'submit: the submission lock' per frame: {:.2} ms over {:.1} submissions (the lock {:.2}, the gate {:.2}, \
         the upscalings noted {:.2}, the rest {:.2}); over 1 ms: {:.1}x {:.2} ms, of them the first after a present {:.1}x, \
         with pipelines being made {:.1}x; the longest {:.2} ms",
        ms(s[S_ALL]),
        s[S_N] / frames,
        ms(s[S_LOCK]),
        ms(s[S_GATE]),
        ms(s[S_UPSCALE]),
        ms(s[S_REST]),
        s[S_SPIKES] / frames,
        ms(s[S_SPIKE_US]),
        s[S_SPIKE_PRESENT] / frames,
        s[S_SPIKE_MAKING] / frames,
        s[S_LONGEST] / 1000.0,
    );
}
/// For the frame-rate line, once the switch was asked for.
pub(super) fn line(frames: f64) {
    lock_span_line(frames);
    if !asked_at_all() {
        return;
    }
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Relaxed) as f64).collect();
    let ms = |us: f64| us / 1000.0 / frames;
    let mut reads = 0.0;
    let waits: Vec<String> = WAITED
        .iter()
        .zip(WHY_NAMES)
        .enumerate()
        .map(|(i, (w, name))| {
            let (n, us) = (w[0].swap(0, Relaxed) as f64, w[1].swap(0, Relaxed) as f64);
            if i == Why::Reads as usize {
                reads = n;
            }
            format!("{name} {:.1}x {:.1} ms", n / frames, ms(us))
        })
        .collect();
    let busy = ms(s[B_CARD] + s[B_EXEC] + s[B_AFTER]);
    tracing::info!(
        "two-stage submit line per frame (VICTORY_SUBMIT_STAGES): arm {}, {:.1} submissions handed over ({:.1} prepared ahead \
         without a wait for the one in hand, {:.1} that waited for it), {:.1} signals put behind them, at most {:.0} in hand; \
         overlap {:.1} ms; the line's thread: the gate's look {:.2} ms, the submission lock waited {:.2} ms; other threads' settles held that lock {:.2} ms ({:.1}x); waited for the sending thread to hold nothing: {}; the sending thread busy {busy:.1} ms (copies in \
         the card's memory {:.1}, sending {:.1}, after it {:.1}), idle {:.1} ms, found nothing {:.1}x; VICTORY_STAGES_EARLY waited for the blocking ones alone {:.1}x {:.2} ms, still blocked after {} (must be 0)",
        if ARM.load(Relaxed) == 2 { 2 } else { 1 },
        s[HANDED] / frames,
        (s[HANDED] - reads).max(0.0) / frames,
        reads / frames,
        s[SIGNALS] / frames,
        s[DEEPEST],
        ms(s[OVERLAP]),
        ms(s[GATE]),
        ms(s[LOCK]),
        ms(s[HELD]),
        s[HELD_N] / frames,
        waits.join(", "),
        ms(s[B_CARD]),
        ms(s[B_EXEC]),
        ms(s[B_AFTER]),
        ms(s[B_IDLE]),
        s[B_EMPTY] / frames,
        s[EARLY_N] / frames,
        ms(s[EARLY_US]),
        s[EARLY_MISSED],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The gate's ranges: declared writes, bottom-of-pipe writes and texture
    /// backs, joined.
    #[test]
    fn what_a_submission_writes_is_joined() {
        let picked = crate::picked::Ranges::default();
        assert_eq!(written_by(&[], &[], &picked, &[(30, 40), (10, 20), (20, 25)]), [(10, 25), (30, 40)]);
    }

    /// With nothing held a wait returns at once, and a submission in hand
    /// leaves it when it is put in the line.
    #[test]
    fn the_hand_empties_when_put_in_the_line() {
        state().hand.push_back(Hand {
            number: 7,
            written: vec![(0x1000, 0x2000)],
            writes: Vec::new(),
        });
        assert!(with_hand(|h| h.iter().any(|h| h.written == [(0x1000, 0x2000)])));
        in_line(7);
        assert!(with_hand(|h| h.is_empty()));
        assert!(!busy());
        idle_wait(Why::Serial);
    }
}
