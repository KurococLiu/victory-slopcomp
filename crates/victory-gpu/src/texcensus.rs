//! `VICTORY_TEX_CENSUS=1` (a `crate::flip::Pair`, read at every count; default
//! off): counting only, for where a texture waits between the title asking
//! for it and its level on screen. Two lines a second, every field in a fixed
//! place (`line`):
//!
//! - `tex census stream:` the title's DirectStorage requests (`victory-hle`
//!   `dstorage`: enqueue, submit, our workers' read and decode, completion,
//!   the status entry the title polls) and its memory calls (`xmem`: mapping
//!   pages, the GPU's page-mapping copies, allocating pages, the working-set
//!   figures it budgets from).
//! - `tex census textures:` the queue of textures picked by index
//!   (`draw.rs` `heap_textures`): its counts, the passes, what stopped them
//!   (by cap), how long slots took to be shown (`crate::texlate`'s kinds, this
//!   second), and once a second what the host slots show against what the
//!   title's records ask for, by level.
//!
//! Atomics only where it counts; the level walk (a lock of the queue, a
//! vector) runs at most once a second in a pass. Rates are per second of the
//! window (`secs`); times are means and the longest in the window. A request
//! or a mapping call is counted by the arm in force when it began; a window
//! in which the switch flipped counts part of it.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};

pub fn on() -> bool {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_TEX_CENSUS");
    ON.get() == Some("1")
}

/// Counters of a window (taken to 0 by the line).
const ENQ: usize = 0; // requests enqueued
const DONE: usize = 1; // requests finished by a worker
const FAIL: usize = 2; // of them failed
const READ_B: usize = 3; // source bytes read from files
const MEM_B: usize = 4; // source bytes from memory
const OUT_B: usize = 5; // destination bytes
const ZLIB: usize = 6; // finished requests with zlib (alone or then BCPack)
const BCPACK: usize = 7; // with BCPack (alone or after zlib)
const RAW: usize = 8; // with neither
const TIMED: usize = 9; // finished requests timed from their enqueue
const HOLD_NS: usize = 10; // enqueue to the title's submit
const QUEUE_NS: usize = 11; // submit to a worker's start
const READ_NS: usize = 12; // the worker's file reads
const DECODE_NS: usize = 13; // the rest of the run: inflate, BCPack, writing the destination
const TOTAL_NS: usize = 14; // enqueue to finished
const STAGING_WAITS: usize = 15; // starts refused for the staging buffer (32 MB of source)
const BUSY_NS: usize = 16; // workers' time running requests
const STATUS: usize = 17; // status entries written
const STATUS_MS: usize = 18; // enqueue of the status entry to its writing
const SEEN: usize = 19; // status entries the title looked at after their writing
const SEEN_MS: usize = 20; // writing to that look
const LIST_WAITS: usize = 21; // destinations whose page list was not filled in yet
const LIST_MS: usize = 22; // ms waited for them
const RETRIES: usize = 23; // retries of a write into physical pages
// Mapping calls by kind (0 `XMemMapPhysicalPages`, 1 its scatter, 2 the GPU's
// page-mapping copies): calls, pages, ns, failures.
const MAP: usize = 24; // ..36
const MAP_LOCK_NS: usize = 36; // waits for the views' lock in `XMemMapPhysicalPages`
const ALLOC: usize = 37; // `XMemAllocatePhysicalPages` calls
const ALLOC_B: usize = 38;
const ALLOC_FAIL: usize = 39;
const FREE: usize = 40; // `XMemFreePhysicalPages` calls
const FREE_B: usize = 41;
const WS_ASKS: usize = 42; // `XMemGetWorkingSetStatistics` calls
// The texture pass.
const PASSES: usize = 43;
const BAKE_PASSES: usize = 44;
const PASS_NS: usize = 45;
const LOOKED: usize = 46; // due slots the passes began on
const AWAY: usize = 47; // of them with no byte of their memory mapped
const NO_MORE: usize = 48; // uploaded in part, no more mapped since
const FULL_PASSES: usize = 49; // passes that began without room on the card
const HELD: usize = 50; // slots held back for card room
// Passes stopped, and the due slots left behind, by cap: bytes a frame, time a
// pass, commit reserve, an allocation that failed lately, staging deferred,
// the card full (more than 1,024 or 256 held).
const STOPS: usize = 51; // ..63, pairs
const SNAPSHOT_LEFT: usize = 63; // due slots past the pass's snapshot (4,096)
// Waits by `crate::texlate` kind: n, ms, and five buckets.
const WAIT: usize = 64; // ..64 + 6 * 7
// Views kept in the runtime's books (`xmem`, `VICTORY_SOFT_VIEWS`; with
// `check` the books' views are mapped too): mapping calls that noted views in
// the books and their pages; views made real on demand, their pages, ns;
// reads served from the books' pages and their bytes; views mapped by the
// host instead, by reason (no view of the section: views, pages; no
// placeholder of their own: views, pages); `check`: bytes compared, bytes
// that differed, bytes that differed only while the memory changed.
const SOFT: usize = WAIT + KINDS * 7;
const SOFT_CALLS: usize = SOFT;
const SOFT_PAGES: usize = SOFT + 1;
const SOFT_REAL: usize = SOFT + 2;
const SOFT_REAL_PAGES: usize = SOFT + 3;
const SOFT_REAL_NS: usize = SOFT + 4;
const SOFT_READS: usize = SOFT + 5;
const SOFT_READ_B: usize = SOFT + 6;
const SOFT_FALLBACK: usize = SOFT + 7; // ..+11, pairs by [`SoftFallback`]
const CHECK_B: usize = SOFT + 11;
const CHECK_DIFF: usize = SOFT + 12;
const CHECK_RACED: usize = SOFT + 13;
const COUNTS: usize = SOFT + 14;

const KINDS: usize = 6;
/// Upper bounds of the wait buckets in ms (the last is open).
const BOUNDS: [u64; 4] = [100, 500, 2000, 10_000];

static C: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

/// The longest in the window (ns, or ms where named so).
const M_HOLD: usize = 0;
const M_QUEUE: usize = 1;
const M_READ: usize = 2;
const M_DECODE: usize = 3;
const M_TOTAL: usize = 4;
const M_STATUS_MS: usize = 5;
const M_SEEN_MS: usize = 6;
const M_MAP: usize = 7; // ..10 by kind
const M_PASS: usize = 10;
const M_DEPTH: usize = 11;
const M_RUNNING: usize = 12;
const M_WAIT: usize = 13; // ..19 by kind, ms
const MOSTS: usize = 19;

static M: [AtomicU64; MOSTS] = [const { AtomicU64::new(0) }; MOSTS];

/// Gauges, not taken by the line: requests enqueued and not submitted,
/// submitted and not started, running; since the start: enqueued, finished,
/// dropped with their closed queue.
static UNSUB: AtomicI64 = AtomicI64::new(0);
static WAITING: AtomicI64 = AtomicI64::new(0);
static RUNNING: AtomicI64 = AtomicI64::new(0);
static ALL: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// The streaming workers there are; the title's last working-set figures
/// (limit, used; MB); the pass's longest frames between two looks at a slot
/// whose memory is away, and the ms since the pass before ([`look`]).
static WORKERS: AtomicU64 = AtomicU64::new(0);
static WS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static LOOK: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// The last level walk ([`levels`]).
static LEVELS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
static LEVELS_AT: AtomicU64 = AtomicU64::new(0);

fn add(i: usize, v: u64) {
    C[i].fetch_add(v, Relaxed);
}

fn most(i: usize, v: u64) {
    M[i].fetch_max(v, Relaxed);
}

fn depth() -> i64 {
    UNSUB.load(Relaxed) + WAITING.load(Relaxed) + RUNNING.load(Relaxed)
}

/// The streaming pool has `n` workers.
pub fn workers(n: usize) {
    WORKERS.store(n as u64, Relaxed);
}

/// A request was enqueued (counted: the caller noted it as counted).
pub fn enqueued() {
    add(ENQ, 1);
    ALL[0].fetch_add(1, Relaxed);
    UNSUB.fetch_add(1, Relaxed);
    most(M_DEPTH, depth().max(0) as u64);
}

/// A counted request was submitted.
pub fn submitted() {
    UNSUB.fetch_sub(1, Relaxed);
    WAITING.fetch_add(1, Relaxed);
}

/// A worker starts a counted request; `queued`: since its submit, if timed.
pub fn started(queued: Option<std::time::Duration>) {
    WAITING.fetch_sub(1, Relaxed);
    let running = RUNNING.fetch_add(1, Relaxed) + 1;
    most(M_RUNNING, running.max(0) as u64);
    if let Some(q) = queued {
        let ns = q.as_nanos() as u64;
        add(QUEUE_NS, ns);
        most(M_QUEUE, ns);
    }
}

/// A start was refused: the staging buffer is full.
pub fn staging_wait() {
    add(STAGING_WAITS, 1);
}

/// What a finished request was, for [`finished`].
pub struct Request {
    pub ok: bool,
    /// Source bytes, from a file (else from memory).
    pub source: u64,
    pub from_file: bool,
    pub destination: u64,
    pub zlib: bool,
    pub bcpack: bool,
    /// Enqueue to submit, if timed.
    pub hold: Option<std::time::Duration>,
    /// Enqueue to now, if timed.
    pub total: Option<std::time::Duration>,
    /// The run, and of it the file reads.
    pub run: std::time::Duration,
    pub read: std::time::Duration,
}

/// A worker finished a counted request.
pub fn finished(r: &Request) {
    RUNNING.fetch_sub(1, Relaxed);
    ALL[1].fetch_add(1, Relaxed);
    add(DONE, 1);
    add(FAIL, u64::from(!r.ok));
    add(if r.from_file { READ_B } else { MEM_B }, r.source);
    add(OUT_B, r.destination);
    add(ZLIB, u64::from(r.zlib));
    add(BCPACK, u64::from(r.bcpack));
    add(RAW, u64::from(!r.zlib && !r.bcpack));
    let run = r.run.as_nanos() as u64;
    let read = (r.read.as_nanos() as u64).min(run);
    add(BUSY_NS, run);
    add(READ_NS, read);
    most(M_READ, read);
    add(DECODE_NS, run - read);
    most(M_DECODE, run - read);
    if let (Some(hold), Some(total)) = (r.hold, r.total) {
        add(TIMED, 1);
        let (hold, total) = (hold.as_nanos() as u64, total.as_nanos() as u64);
        add(HOLD_NS, hold);
        most(M_HOLD, hold);
        add(TOTAL_NS, total);
        most(M_TOTAL, total);
    }
}

/// Counted requests dropped with their closed queue: `unsubmitted` not yet
/// submitted, `waiting` submitted and not started.
pub fn dropped(unsubmitted: u64, waiting: u64) {
    UNSUB.fetch_sub(unsubmitted as i64, Relaxed);
    WAITING.fetch_sub(waiting as i64, Relaxed);
    ALL[2].fetch_add(unsubmitted + waiting, Relaxed);
}

/// A status entry was written, `ms` after it was enqueued.
pub fn status_written(ms: u64) {
    add(STATUS, 1);
    add(STATUS_MS, ms);
    most(M_STATUS_MS, ms);
}

/// The title looked at a status entry `ms` after its writing (whole ms of
/// the clock the entries are stamped by).
pub fn status_seen(ms: u64) {
    add(SEEN, 1);
    add(SEEN_MS, ms);
    most(M_SEEN_MS, ms);
}

/// A destination's page list was not filled in yet: waited `ms` for it.
pub fn list_waited(ms: u64) {
    add(LIST_WAITS, 1);
    add(LIST_MS, ms);
}

/// A write into physical pages was tried again.
pub fn write_retried() {
    add(RETRIES, 1);
}

/// What a mapping call is ([`Mapping`]).
#[derive(Clone, Copy)]
pub enum Map {
    Pages = 0,
    Scatter = 1,
    Copies = 2,
}

thread_local! {
    /// Mapping calls under way on this thread (one inside another counts once).
    static DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Pages the outermost mapping call under way noted in the runtime's
    /// books ([`soft_noted`]).
    static SOFT_HERE: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Times a mapping call until [`Mapping::done`] or its drop (which counts it
/// as failed, with no pages); the outermost of a thread alone. The second
/// field: this call is on the thread's depth.
pub struct Mapping(Option<(Map, std::time::Instant)>, bool);

impl Mapping {
    pub fn begin(kind: Map) -> Mapping {
        if !on() {
            return Mapping(None, false);
        }
        let depth = DEPTH.with(|d| d.replace(d.get() + 1));
        Mapping(
            (depth == 0).then(|| (kind, std::time::Instant::now())),
            true,
        )
    }

    /// The call is over; `ok`: the host did as asked; `pages`: 64 KiB pages
    /// it mapped or unmapped.
    pub fn done(mut self, ok: bool, pages: u64) {
        self.end(ok, pages);
    }

    fn end(&mut self, ok: bool, pages: u64) {
        if !std::mem::take(&mut self.1) {
            return;
        }
        DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        let Some((kind, began)) = self.0.take() else {
            return;
        };
        let soft = SOFT_HERE.replace(0);
        if soft != 0 {
            add(SOFT_CALLS, 1);
            add(SOFT_PAGES, soft);
        }
        let k = MAP + kind as usize * 4;
        let ns = began.elapsed().as_nanos() as u64;
        add(k, 1);
        add(k + 1, pages);
        add(k + 2, ns);
        add(k + 3, u64::from(!ok));
        most(M_MAP + kind as usize, ns);
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        self.end(false, 0);
    }
}

/// The runtime noted a view of `pages` in its books (`VICTORY_SOFT_VIEWS`):
/// counted with the mapping call under way, or as a call of its own.
pub fn soft_noted(pages: u64) {
    if !on() {
        return;
    }
    if DEPTH.with(|d| d.get()) == 0 {
        add(SOFT_CALLS, 1);
        add(SOFT_PAGES, pages);
        return;
    }
    SOFT_HERE.with(|n| n.set(n.get() + pages));
}

/// The runtime made a view of `pages` in its books a host view on demand,
/// in `ns` (its wait for the views' lock in it).
pub fn soft_resolved(pages: u64, ns: u64) {
    if on() {
        add(SOFT_REAL, 1);
        add(SOFT_REAL_PAGES, pages);
        add(SOFT_REAL_NS, ns);
    }
}

/// A read of `bytes` served from the pages of a view in the books.
pub fn soft_read(bytes: u64) {
    if on() {
        add(SOFT_READS, 1);
        add(SOFT_READ_B, bytes);
    }
}

/// Why the runtime mapped a view on the host that it would have kept in its
/// books ([`soft_fallback`]).
#[derive(Clone, Copy)]
pub enum SoftFallback {
    /// The section has no view of ours to read its pages through.
    NoWindow = 0,
    /// The addresses could not be made one placeholder of their own.
    NoPlaceholder = 1,
}

/// A view of `pages` mapped on the host for `why`.
pub fn soft_fallback(why: SoftFallback, pages: u64) {
    if on() {
        add(SOFT_FALLBACK + why as usize * 2, 1);
        add(SOFT_FALLBACK + why as usize * 2 + 1, pages);
    }
}

/// Views in the books now (a gauge, not taken by the line).
static SOFT_NOW: AtomicU64 = AtomicU64::new(0);

/// How many views the books hold now.
pub fn soft_views_now(n: u64) {
    SOFT_NOW.store(n, Relaxed);
}

/// `VICTORY_SOFT_VIEWS=check`: a read compared `bytes` with the books;
/// `differing` differed twice with no mapping change meanwhile, `raced` only
/// once or while one changed.
pub(crate) fn soft_checked(bytes: u64, differing: u64, raced: u64) {
    if on() {
        add(CHECK_B, bytes);
        add(CHECK_DIFF, differing);
        add(CHECK_RACED, raced);
    }
}

/// `XMemMapPhysicalPages` waited `ns` for the views' lock.
pub fn map_lock_waited(ns: u64) {
    add(MAP_LOCK_NS, ns);
}

/// `XMemAllocatePhysicalPages` of `bytes`; `ok`: given.
pub fn allocated(bytes: u64, ok: bool) {
    add(ALLOC, 1);
    if ok {
        add(ALLOC_B, bytes);
    } else {
        add(ALLOC_FAIL, 1);
    }
}

/// `XMemFreePhysicalPages` of `bytes`.
pub fn freed(bytes: u64) {
    add(FREE, 1);
    add(FREE_B, bytes);
}

/// The title was told its working set: limit and use, bytes.
pub fn working_set(limit: u64, used: u64) {
    add(WS_ASKS, 1);
    WS[0].store(limit >> 20, Relaxed);
    WS[1].store(used >> 20, Relaxed);
}

/// The texture pass (`draw.rs` `heap_textures`).
pub(crate) fn pass(bake: bool, began: std::time::Instant) {
    let ns = began.elapsed().as_nanos() as u64;
    add(PASSES, 1);
    add(BAKE_PASSES, u64::from(bake));
    add(PASS_NS, ns);
    most(M_PASS, ns);
}

/// Of a pass: due slots begun on, their memory away, uploaded in part with
/// no more since; begun without room; slots held for room.
pub(crate) fn looked() {
    add(LOOKED, 1);
}
pub(crate) fn away() {
    add(AWAY, 1);
}
pub(crate) fn no_more() {
    add(NO_MORE, 1);
}
pub(crate) fn full_pass() {
    add(FULL_PASSES, 1);
}
pub(crate) fn held() {
    add(HELD, 1);
}

/// What stopped a pass ([`stopped`]).
#[derive(Clone, Copy)]
pub(crate) enum Stop {
    Bytes = 0,
    Span = 1,
    Commit = 2,
    Refused = 3,
    Staging = 4,
    Full = 5,
}

/// A pass stopped at `stop` with `left` due slots of its snapshot not begun on
/// (the one it stopped at among them).
pub(crate) fn stopped(stop: Stop, left: u64) {
    add(STOPS + stop as usize * 2, 1);
    add(STOPS + stop as usize * 2 + 1, left);
}

/// Due slots left out of a pass's snapshot.
pub(crate) fn snapshot_left(n: u64) {
    add(SNAPSHOT_LEFT, n);
}

/// The longest frames between looks at a slot whose memory is away, and the
/// ms since the pass before (what the longest is made from when
/// `VICTORY_TEXTURE_LOOK_MS` is unset).
pub(crate) fn look(most: u64, gap_ms: u64) {
    LOOK[0].store(most, Relaxed);
    LOOK[1].store(gap_ms, Relaxed);
}

/// One of `crate::texlate`'s kinds took `ms`.
pub(crate) fn waited(kind: usize, ms: u64) {
    if kind >= KINDS {
        return;
    }
    let at = WAIT + kind * 7;
    add(at, 1);
    add(at + 1, ms);
    let bucket = BOUNDS.iter().position(|&b| ms < b).unwrap_or(BOUNDS.len());
    add(at + 2 + bucket, 1);
    most(M_WAIT + kind, ms);
}

/// Whether the level walk is due (at most once a second); takes the turn.
pub(crate) fn levels_due() -> bool {
    let now = crate::host::now_ms().max(1);
    let at = LEVELS_AT.load(Relaxed);
    now >= at + 1000
        && LEVELS_AT
            .compare_exchange(at, now, Relaxed, Relaxed)
            .is_ok()
}

/// The level walk's counts (`HostHeap::level_census`).
pub(crate) fn levels(counts: [u64; 9]) {
    for (to, n) in LEVELS.iter().zip(counts) {
        to.store(n, Relaxed);
    }
}

/// The two lines; once a second (the frame meter's).
pub(crate) fn line() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    static UPLOADED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
    if !on() {
        return;
    }
    let now = crate::host::now_ms();
    let last = LAST.swap(now, Relaxed);
    // Since-the-start counts, as deltas over the window.
    let delta = |i: usize, now: u64| now.saturating_sub(UPLOADED[i].swap(now, Relaxed));
    let uploads = delta(0, crate::draw::HEAP_TEXTURES.load(Relaxed));
    let upload_b = delta(1, crate::draw::HEAP_TEXTURE_BYTES.load(Relaxed));
    let notices = delta(2, crate::descriptor::host::STALE[3].load(Relaxed));
    if last == 0 {
        // The first window: from here on.
        for c in C.iter().chain(M.iter()) {
            c.store(0, Relaxed);
        }
        return;
    }
    let secs = (now.saturating_sub(last) as f64 / 1e3).max(1e-3);
    let c: [u64; COUNTS] = std::array::from_fn(|i| C[i].swap(0, Relaxed));
    let m: [u64; MOSTS] = std::array::from_fn(|i| M[i].swap(0, Relaxed));
    // The gauges' highs start again from where they are.
    let (unsub, waiting, running) = (
        UNSUB.load(Relaxed),
        WAITING.load(Relaxed),
        RUNNING.load(Relaxed),
    );
    M[M_DEPTH].fetch_max((unsub + waiting + running).max(0) as u64, Relaxed);
    M[M_RUNNING].fetch_max(running.max(0) as u64, Relaxed);
    let rate = |n: u64| n as f64 / secs;
    let mb = |b: u64| b as f64 / 1e6 / secs;
    let mean_ms = |ns: u64, n: u64| ns as f64 / 1e6 / n.max(1) as f64;
    let ms = |ns: u64| ns as f64 / 1e6;
    let check = ALL[0].load(Relaxed) as i64
        - ALL[1].load(Relaxed) as i64
        - ALL[2].load(Relaxed) as i64
        - (unsub + waiting + running);
    let maps: Vec<String> = (0..3)
        .map(|k| {
            let at = MAP + k * 4;
            format!(
                "{:.0}/{:.0}/{:.2}/{:.2}/{:.1}/{}",
                rate(c[at]),
                rate(c[at + 1]),
                ms(c[at + 2]) / secs,
                mean_ms(c[at + 2], c[at]),
                ms(m[M_MAP + k]),
                c[at + 3]
            )
        })
        .collect();
    tracing::info!(
        "tex census stream: secs {secs:.2} enq {:.0} done {:.0} fail {} readmb {:.1} memmb {:.1} outmb {:.1} \
         zlib {:.0} bcpack {:.0} raw {:.0} depth {} unsub {unsub} waiting {waiting} running {running} depthmost {} \
         runmost {} workers {} busy {:.2} stagingwaits {:.0} timed {:.0} holdms {:.2}/{:.1} queuems {:.2}/{:.1} \
         readms {:.2}/{:.1} decodems {:.2}/{:.1} totalms {:.2}/{:.1} status {:.0} statusms {:.1}/{} seen {:.0} \
         seenms {:.1}/{} listwaits {} listms {} retries {} check {check} \
         map {} scatter {} copies {} lockms {:.2} alloc {:.1} allocmb {:.1} allocfail {} free {:.1} freemb {:.1} \
         wsasks {:.1} wslimitmb {} wsusedmb {}          soft {:.0}/{:.0}/{:.0}/{:.0}/{:.2} softreads {:.0}/{:.1} softfallback {}/{}/{}/{} softnow {}          softcheck {:.1}/{}/{}",
        rate(c[ENQ]),
        rate(c[DONE]),
        c[FAIL],
        mb(c[READ_B]),
        mb(c[MEM_B]),
        mb(c[OUT_B]),
        rate(c[ZLIB]),
        rate(c[BCPACK]),
        rate(c[RAW]),
        unsub + waiting + running,
        m[M_DEPTH],
        m[M_RUNNING],
        WORKERS.load(Relaxed),
        ms(c[BUSY_NS]) / 1e3 / secs,
        rate(c[STAGING_WAITS]),
        rate(c[TIMED]),
        mean_ms(c[HOLD_NS], c[TIMED]),
        ms(m[M_HOLD]),
        mean_ms(c[QUEUE_NS], c[TIMED]),
        ms(m[M_QUEUE]),
        mean_ms(c[READ_NS], c[DONE]),
        ms(m[M_READ]),
        mean_ms(c[DECODE_NS], c[DONE]),
        ms(m[M_DECODE]),
        mean_ms(c[TOTAL_NS], c[TIMED]),
        ms(m[M_TOTAL]),
        rate(c[STATUS]),
        c[STATUS_MS] as f64 / c[STATUS].max(1) as f64,
        m[M_STATUS_MS],
        rate(c[SEEN]),
        c[SEEN_MS] as f64 / c[SEEN].max(1) as f64,
        m[M_SEEN_MS],
        c[LIST_WAITS],
        c[LIST_MS],
        c[RETRIES],
        maps[0],
        maps[1],
        maps[2],
        ms(c[MAP_LOCK_NS]) / secs,
        rate(c[ALLOC]),
        mb(c[ALLOC_B]),
        c[ALLOC_FAIL],
        rate(c[FREE]),
        mb(c[FREE_B]),
        rate(c[WS_ASKS]),
        WS[0].load(Relaxed),
        WS[1].load(Relaxed),
        rate(c[SOFT_CALLS]),
        rate(c[SOFT_PAGES]),
        rate(c[SOFT_REAL]),
        rate(c[SOFT_REAL_PAGES]),
        ms(c[SOFT_REAL_NS]) / secs,
        rate(c[SOFT_READS]),
        mb(c[SOFT_READ_B]),
        c[SOFT_FALLBACK],
        c[SOFT_FALLBACK + 1],
        c[SOFT_FALLBACK + 2],
        c[SOFT_FALLBACK + 3],
        SOFT_NOW.load(Relaxed),
        mb(c[CHECK_B]),
        c[CHECK_DIFF],
        c[CHECK_RACED],
    );
    let queue: [u64; 5] =
        std::array::from_fn(|i| crate::draw::HEAP_TEXTURES_QUEUE[i].load(Relaxed));
    let stops: Vec<String> = (0..6)
        .map(|s| format!("{}/{}", c[STOPS + s * 2], c[STOPS + s * 2 + 1]))
        .collect();
    let waits: Vec<String> = (0..KINDS)
        .map(|k| {
            let at = WAIT + k * 7;
            format!(
                "{}/{:.0}/{}/{}/{}/{}/{}/{}",
                c[at],
                c[at + 1] as f64 / c[at].max(1) as f64,
                m[M_WAIT + k],
                c[at + 2],
                c[at + 3],
                c[at + 4],
                c[at + 5],
                c[at + 6]
            )
        })
        .collect();
    let l: [u64; 9] = std::array::from_fn(|i| LEVELS[i].load(Relaxed));
    let level_check = l[0] as i64 - l[1..].iter().sum::<u64>() as i64;
    tracing::info!(
        "tex census textures: secs {secs:.2} queued {} due {} waiting {} partly {} oldest {} passes {:.1} \
         bakepasses {:.1} passms {:.2}/{:.1} looked {:.0} away {:.0} nomore {:.0} uploads {:.0} uploadmb {:.1} \
         notices {:.0} lookmost {} passgapms {} fullpasses {:.1} held {:.0} \
         stops bytes {} span {} commit {} refused {} staging {} full {} snapshot {:.0} \
         waits ready {} waited {} sharper {} new {} whole {} noticed {} \
         levels slots {} current {} coarser1 {} coarser2 {} coarser3 {} finer {} nothing {} other {} unknown {} \
         check {level_check}",
        queue[0],
        queue[1],
        queue[2],
        queue[3],
        queue[4],
        rate(c[PASSES]),
        rate(c[BAKE_PASSES]),
        mean_ms(c[PASS_NS], c[PASSES]),
        ms(m[M_PASS]),
        rate(c[LOOKED]),
        rate(c[AWAY]),
        rate(c[NO_MORE]),
        rate(uploads),
        mb(upload_b),
        rate(notices),
        LOOK[0].load(Relaxed),
        LOOK[1].load(Relaxed),
        rate(c[FULL_PASSES]),
        rate(c[HELD]),
        stops[0],
        stops[1],
        stops[2],
        stops[3],
        stops[4],
        stops[5],
        rate(c[SNAPSHOT_LEFT]),
        waits[0],
        waits[1],
        waits[2],
        waits[3],
        waits[4],
        waits[5],
        l[0],
        l[1],
        l[2],
        l[3],
        l[4],
        l[5],
        l[6],
        l[7],
        l[8],
    );
}
