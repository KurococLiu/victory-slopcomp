//! A trace of the pages the copies' refreshes take, the title's write faults
//! on guarded blocks and the guards put back, to replay offline under other
//! guard policies (`gaps\guard-sim.py`). Diagnostic only; no behaviour change.
//!
//! `VICTORY_TAKE_TRACE=<file>`: read once at start, not through
//! `crate::flip::Pair`: it opens a file, so it is launch-time by nature (not a
//! perf switch). `VICTORY_TAKE_TRACE_FRAMES=<n>` (default 600): the trace stops
//! n frames after its first record. While it is set `takes::on()` is true too
//! (the notes' sources are needed).
//!
//! Records are made on any thread, the write fault handler's included, so
//! they never take a lock, allocate or touch the file there: each is pushed
//! into a fixed ring of [`RING`] slots (lock-free; a full ring drops the
//! record and counts it) that [`flush`] drains into the buffered file once a
//! second, from `takes::line`, on our own thread. The file is only ever
//! touched by [`flush`] (and [`enabled`] at the first call, at start).
//!
//! One page in [`SAMPLE`] (a hash of the 64 KiB page index, as
//! `takes::sampled`, but the same pages every frame) is followed; record
//! counts must be scaled by [`SAMPLE`].
//!
//! File, little endian: a header of 24 bytes, `b"VTTAKE01"`, u32 sample
//! (one page in this many), u32 piece (4096), u32 page (65536), u32 frame
//! limit; then 20-byte records `<BBBBIIIHH`: kind, a, b, c, frame, page
//! (title address / 64 KiB), x, p, q; c is 0 but where said (traces made
//! before it was used have 0 there, "other"):
//! - TAKE (kind 1): a = source of the page's latest write note (`takes` S_*:
//!   0 other, 1 kernel watch, 2 guards, 3 wrote, 4 raw copy, 5 landed
//!   beside, 6 none on record), b = 1 if that note was the whole page,
//!   c = why that note was made (`takes` G_* / K_*, the order of the
//!   `takes by reason` line: 0 other, 1 guard-fault ... 24 kernel-mixed,
//!   then 3 guard-alias split by the other view's opener: 25 guard-alias-fault,
//!   26 guard-alias-landing, 27 guard-alias-mapping, 28 guard-alias-ours;
//!   traces made before the split have 3 there),
//!   x = copy id (low 32 bits), p = mask of the 4 KiB pieces taken (bit i =
//!   piece i; a piece counts if any byte of it is taken), q = mask of the
//!   pieces among them whose bytes in title memory differ from the copy just
//!   before the take. Only pages taken before (re-taken) are recorded. A
//!   page taken in several runs gives several records.
//! - FAULT (kind 2): a = piece (0..15) of the faulting address, x = thread id.
//!   One per write fault that opened a block (the emulated stores of
//!   `titlewrite::store` open nothing and are not recorded).
//! - REGUARD (kind 3): a = 1 for the first block of one protection call (so
//!   protect calls are countable), a block made read-only again.
//!
//! Records of different threads are in the order their slots were taken.

use std::io::Write;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::{Acquire, Relaxed, Release}};

const PAGE: usize = 64 << 10;
const PIECE: usize = 4 << 10;
const SAMPLE: u32 = 4;
const TAKE: u8 = 1;
const FAULT: u8 = 2;
const REGUARD: u8 = 3;
/// Slots in the ring (a power of two).
const RING: usize = 1 << 16;

struct Trace {
    out: Mutex<Option<std::io::BufWriter<std::fs::File>>>,
    frames: u64,
}

static T: OnceLock<Option<Trace>> = OnceLock::new();

fn open() -> Option<Trace> {
    let path = std::env::var("VICTORY_TAKE_TRACE").ok().filter(|p| !p.is_empty())?;
    let frames = std::env::var("VICTORY_TAKE_TRACE_FRAMES").ok().and_then(|v| v.parse().ok()).unwrap_or(600);
    let file = std::fs::File::create(&path).ok()?;
    let mut out = std::io::BufWriter::with_capacity(1 << 20, file);
    let mut head = Vec::from(*b"VTTAKE01");
    for v in [SAMPLE, PIECE as u32, PAGE as u32, frames as u32] {
        head.extend_from_slice(&v.to_le_bytes());
    }
    out.write_all(&head).ok()?;
    Some(Trace { out: Mutex::new(Some(out)), frames })
}

/// Whether the trace is on. The first call (made at start, from
/// `takes::on`) opens the file; the record sites below only look.
pub(crate) fn enabled() -> bool {
    T.get_or_init(open).is_some()
}

/// The first record's frame (`u64::MAX`: none yet) and whether it has stopped.
static START: AtomicU64 = AtomicU64::new(u64::MAX);
static DONE: AtomicBool = AtomicBool::new(false);

/// A slot: the record's words, and `seq` = its number + 1 once complete.
struct Slot {
    w: [AtomicU64; 3],
    seq: AtomicU64,
}
static SLOTS: [Slot; RING] = [const { Slot { w: [const { AtomicU64::new(0) }; 3], seq: AtomicU64::new(0) } }; RING];
/// Slots taken, slots drained, records dropped (ring full).
static HEAD: AtomicU64 = AtomicU64::new(0);
static TAIL: AtomicU64 = AtomicU64::new(0);
static DROPS: AtomicU64 = AtomicU64::new(0);

/// Whether a record for `page` is wanted: the trace is on (no lookup that
/// could initialise it), not stopped, the page in the subset.
fn wanted(page: usize) -> bool {
    !DONE.load(Relaxed) && (page.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 62) == 0 && matches!(T.get(), Some(Some(_)))
}

/// Pushes a record: no lock, no allocation, no file.
#[allow(clippy::too_many_arguments)]
fn put(kind: u8, a: u8, b: u8, c: u8, page: usize, x: u32, p: u16, q: u16) {
    let frame = crate::frame::current();
    let start = START.compare_exchange(u64::MAX, frame, Relaxed, Relaxed).unwrap_or_else(|s| s);
    let frames = match T.get() {
        Some(Some(t)) => t.frames,
        _ => return,
    };
    if frame >= start.saturating_add(frames) {
        DONE.store(true, Relaxed);
        return;
    }
    let at = loop {
        let head = HEAD.load(Relaxed);
        if head - TAIL.load(Acquire) >= RING as u64 {
            DROPS.fetch_add(1, Relaxed);
            return;
        }
        if HEAD.compare_exchange_weak(head, head + 1, Relaxed, Relaxed).is_ok() {
            break head;
        }
    };
    let slot = &SLOTS[at as usize % RING];
    slot.w[0].store(u64::from(kind) | u64::from(a) << 8 | u64::from(b) << 16 | u64::from(c) << 24 | (frame as u32 as u64) << 32, Relaxed);
    slot.w[1].store(page as u32 as u64 | u64::from(x) << 32, Relaxed);
    slot.w[2].store(u64::from(p) | u64::from(q) << 16, Relaxed);
    slot.seq.store(at + 1, Release);
}

/// Drains the ring into the file and flushes it (once a second, from
/// `takes::line`); closes the file when the trace has stopped.
pub(crate) fn flush() {
    let Some(Some(t)) = T.get() else { return };
    let mut out = t.out.lock().unwrap_or_else(|e| e.into_inner());
    let Some(w) = out.as_mut() else { return };
    let mut tail = TAIL.load(Relaxed);
    while tail < HEAD.load(Relaxed) {
        let slot = &SLOTS[tail as usize % RING];
        if slot.seq.load(Acquire) != tail + 1 {
            break; // still being written: the next second
        }
        let (w0, w1, w2) = (slot.w[0].load(Relaxed), slot.w[1].load(Relaxed), slot.w[2].load(Relaxed));
        let mut r = [0u8; 20];
        r[0..4].copy_from_slice(&(w0 as u32).to_le_bytes());
        r[4..8].copy_from_slice(&((w0 >> 32) as u32).to_le_bytes());
        r[8..12].copy_from_slice(&(w1 as u32).to_le_bytes());
        r[12..16].copy_from_slice(&((w1 >> 32) as u32).to_le_bytes());
        r[16..20].copy_from_slice(&(w2 as u32).to_le_bytes());
        let _ = w.write_all(&r);
        tail += 1;
        TAIL.store(tail, Release);
    }
    let _ = w.flush();
    if DONE.load(Relaxed) && tail == HEAD.load(Relaxed) {
        let drops = DROPS.load(Relaxed);
        tracing::info!("VICTORY_TAKE_TRACE: done, {drops} records dropped (ring full)");
        out.take();
    }
}

/// A copy (`id`, title range from `start`, mapped at `data`) is about to take
/// bytes `a..b` of `page` (taken before), whose latest note is `source`,
/// `whole` or not.
#[allow(clippy::too_many_arguments)]
pub(crate) fn take(id: u64, start: usize, data: *const u8, page: usize, (a, b): (usize, usize), source: u8, whole: bool, why: u8) {
    if !wanted(page) {
        return;
    }
    thread_local! {
        static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let base = page * PAGE;
    let (first, last) = ((a - base) / PIECE, (b - 1 - base) / PIECE);
    let mut taken = 0u16;
    let mut differ = 0u16;
    TITLE.with_borrow_mut(|title| {
        title.resize(b - a, 0);
        let read = crate::host::read_into(a as *const u8, title);
        for piece in first..=last {
            taken |= 1 << piece;
            if !read {
                continue;
            }
            let (x, y) = ((base + piece * PIECE).max(a), (base + (piece + 1) * PIECE).min(b));
            // SAFETY: inside the copy's mapping (`a..b` lies in the buffer);
            // counting only, a racing write only blurs a figure.
            let held = unsafe { std::slice::from_raw_parts(data.add(x - start), y - x) };
            if held != &title[x - a..y - a] {
                differ |= 1 << piece;
            }
        }
    });
    put(TAKE, source, u8::from(whole), why, page, id as u32, taken, differ);
}

/// A write fault of the title's at `at` opened its block (may run in the
/// fault handler: ring only).
pub(crate) fn fault(at: usize) {
    let page = at / PAGE;
    if !wanted(page) {
        return;
    }
    // SAFETY: a plain query.
    let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    put(FAULT, ((at % PAGE) / PIECE) as u8, 0, 0, page, tid, 0, 0);
}

/// Blocks `from..to` were made read-only again by one protection call (may
/// run under the guards' lock: ring only).
pub(crate) fn reguard(from: usize, to: usize) {
    for page in from..to {
        if wanted(page) {
            put(REGUARD, u8::from(page == from), 0, 0, page, 0, 0, 0);
        }
    }
}
