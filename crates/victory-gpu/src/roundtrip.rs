//! Round trips between title memory and the card, counted per frame for one
//! log line a second (release builds too): what goes up (CPU to GPU), what
//! comes back (GPU to CPU), and the relay waits for flights that copied
//! something back.
//!
//! Always counted (relaxed atomics, a few adds per range):
//! - up, by kind: refresh reads of title memory into host copies in PC
//!   memory (`buffer`), into the CPU side of copies in the card's memory
//!   (`card-side`), into windows of title memory (`window`); fills of upload
//!   memory (`fill`); texture refresh reads (`texture`); and the card's own
//!   sends of the CPU side to its memory (`card sends`, a GPU copy), split
//!   by whether shader writes were ever declared for the copy.
//! - back, by kind: bytes written into title memory by the merges of copies
//!   in the card's memory (`card`) and of host copies in PC memory (`host`),
//!   read-back rows (`rows`), textures tiled back (`texture`); and the GPU
//!   results the merges read (`fetched`).
//! - the submitting thread's relay waits, split by whether a copy-back wrote
//!   title memory while it waited.
//!
//! With `VICTORY_ROUNDTRIP=<n>` (counting only, read once; n = submissions
//! of the window, 8 is a fair start): every 4 KiB page a copy-back writes is
//! stamped in a fixed table (2^20 entries, direct-mapped, races tolerated:
//! a census, not bookkeeping) with the submission number, the part of the
//! page written and a hash of those bytes. Within n submissions:
//! - an up of a stamped page is an ECHO; the stamped bytes are hashed again
//!   in title memory: the same hash means the CPU did not change them in
//!   between (a pure GPU -> CPU -> GPU trip);
//! - a read of ours that is not an up (host reads, title buffer copies'
//!   sources) is a READ by our code;
//! - a guard fault (the title writing view memory a refresh had guarded) is
//!   a title write: a lower bound (one fault per guarded block, view memory
//!   only; write-watched memory reports our own copy-back writes too).
//!
//! The title's own CPU reads are not seen: that needs the page held
//! `PAGE_NOACCESS` (or `PAGE_GUARD`) until touched, as a lazy copy-back
//! does. "untouched" is therefore an upper bound of what a lazy copy-back
//! would never merge.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

pub(crate) const UP_BUFFER: usize = 0;
pub(crate) const UP_CARD_SIDE: usize = 1;
pub(crate) const UP_WINDOW: usize = 2;
pub(crate) const UP_FILL: usize = 3;
pub(crate) const UP_TEXTURE: usize = 4;
pub(crate) const UP_CARD: usize = 5;
/// Card sends of copies no shader write was ever declared for (no
/// "before" twin): what a GPU upload heap could take with no CPU mirror
/// ([`crate::upload_heap`]).
pub(crate) const UP_CARD_UNWRITTEN: usize = 6;
const UPS: usize = 7;
const UP_NAMES: [&str; UPS] = [
    "buffer",
    "card-side",
    "window",
    "fill",
    "texture",
    "card sends",
    "card sends never shader-written",
];

pub(crate) const BACK_CARD: usize = 0;
pub(crate) const BACK_HOST: usize = 1;
pub(crate) const BACK_ROWS: usize = 2;
pub(crate) const BACK_TEXTURE: usize = 3;
const BACKS: usize = 4;
const BACK_NAMES: [&str; BACKS] = ["card", "host copies", "read-back rows", "textures"];

static UP_BYTES: [AtomicU64; UPS] = [const { AtomicU64::new(0) }; UPS];
static UP_RANGES: [AtomicU64; UPS] = [const { AtomicU64::new(0) }; UPS];
static BACK_BYTES: [AtomicU64; BACKS] = [const { AtomicU64::new(0) }; BACKS];
static BACK_RANGES: [AtomicU64; BACKS] = [const { AtomicU64::new(0) }; BACKS];
static FETCHED: [AtomicU64; BACKS] = [const { AtomicU64::new(0) }; BACKS];
/// Bytes written back ever (not reset): what a wait looks at.
static BACK_SEQ: AtomicU64 = AtomicU64::new(0);
/// Relay waits: [count, us] while a copy-back wrote title memory, then
/// [count, us] while none did.
static WAITS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Echo volume by up kind: all, the same bytes, changed, not comparable.
static ECHO: [[AtomicU64; UPS]; 4] = [const { [const { AtomicU64::new(0) }; UPS] }; 4];
/// Of the stamped bytes (each stamp counted once): stamped, first touched
/// by any, by an echo, by a read of ours, by a title write; restamped with
/// no touch; our reads' volume.
const T_STAMPED: usize = 0;
const T_TOUCHED: usize = 1;
const T_ECHOED: usize = 2;
const T_OURS: usize = 3;
const T_TITLE: usize = 4;
const T_REBACKED: usize = 5;
const T_READ_VOLUME: usize = 6;
static TRACKED: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

const F_ECHO: u64 = 1;
const F_OURS: u64 = 2;
const F_TITLE: u64 = 4;
/// Two writes into the page under one stamp: the span is their union, its
/// hash unknown.
const F_NOHASH: u64 = 8;
const TOUCH: u64 = F_ECHO | F_OURS | F_TITLE;

const PAGE: usize = 4096;
const BITS: u32 = 20;
const STAMP_MASK: u64 = (1 << 20) - 1;

/// One page: `[page:40 | stamp:20 | flags:4]`, `[hash:32 | off:16 | len:16]`.
struct Slot(AtomicU64, AtomicU64);
static TABLE: [Slot; 1 << BITS] = [const { Slot(AtomicU64::new(0), AtomicU64::new(0)) }; 1 << BITS];

/// The window in submissions; 0: no page table.
static WINDOW: AtomicU32 = AtomicU32::new(u32::MAX);

fn window() -> u64 {
    let w = WINDOW.load(Relaxed);
    if w != u32::MAX {
        return u64::from(w);
    }
    let n = std::env::var("VICTORY_ROUNDTRIP")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0)
        .min(1 << 16);
    if n > 0 {
        tracing::info!(
            window = n,
            "round trips: copied-back pages tracked for echoes and reads (VICTORY_ROUNDTRIP)"
        );
    }
    WINDOW.store(n, Relaxed);
    u64::from(n)
}

fn now() -> u64 {
    #[cfg(not(test))]
    return crate::host::STARTED.load(Relaxed) & STAMP_MASK;
    #[cfg(test)]
    return tests::NOW.load(Relaxed) & STAMP_MASK;
}

fn slot(page: u64) -> &'static Slot {
    &TABLE[(page.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - BITS)) as usize]
}

fn hash(bytes: &[u8]) -> u32 {
    let mut h: u64 = bytes.len() as u64;
    let mut words = bytes.chunks_exact(8);
    for w in &mut words {
        h = (h ^ u64::from_le_bytes(w.try_into().unwrap_or_default()))
            .wrapping_mul(0xf135_7aea_2e62_a9c5);
        h ^= h >> 29;
    }
    for &b in words.remainder() {
        h = (h ^ u64::from(b)).wrapping_mul(0xf135_7aea_2e62_a9c5);
    }
    (h ^ (h >> 32)) as u32
}

/// The hash of title memory `[at, at + len)` (`len` <= a page), `None` if
/// not mapped.
fn hash_title(at: usize, len: usize) -> Option<u32> {
    let mut buf = [0u8; PAGE];
    crate::host::read_into(at as *const u8, &mut buf[..len]).then(|| hash(&buf[..len]))
}

/// The pages of `[at, at + len)` with the part of each inside the range.
fn pages(at: usize, len: usize) -> impl Iterator<Item = (u64, usize, usize)> {
    let end = at.saturating_add(len);
    (at / PAGE..end.div_ceil(PAGE)).map(move |p| {
        let (lo, hi) = (at.max(p * PAGE), end.min((p + 1) * PAGE));
        (p as u64, lo, hi)
    })
}

/// A stamped page found within the window: its entry's words.
fn stamped(page: u64, now: u64, window: u64) -> Option<(&'static Slot, u64, u64)> {
    let s = slot(page);
    let w0 = s.0.load(Relaxed);
    if w0 >> 24 != page || w0 == 0 {
        return None;
    }
    let age = now.wrapping_sub((w0 >> 4) & STAMP_MASK) & STAMP_MASK;
    (age <= window).then(|| (s, w0, s.1.load(Relaxed)))
}

/// Sets `flag` on a stamped page: counts its stamped bytes as touched (the
/// first touch of any kind) and as touched this way (the first such).
fn touch(s: &Slot, w0: u64, w1: u64, flag: u64, counter: usize) {
    if w0 & flag != 0 {
        return;
    }
    let len = w1 & 0xffff;
    let old = s.0.fetch_or(flag, Relaxed);
    if old >> 24 != w0 >> 24 || old & flag != 0 {
        return;
    }
    if old & TOUCH == 0 {
        TRACKED[T_TOUCHED].fetch_add(len, Relaxed);
    }
    TRACKED[counter].fetch_add(len, Relaxed);
}

/// Title memory `[at, at + len)` was read to go up to the card (`kind`, an
/// `UP_` place).
#[inline]
pub(crate) fn up(kind: usize, at: usize, len: usize) {
    if len == 0 {
        return;
    }
    UP_BYTES[kind].fetch_add(len as u64, Relaxed);
    UP_RANGES[kind].fetch_add(1, Relaxed);
    let window = window();
    if window == 0 {
        return;
    }
    let now = now();
    for (page, lo, hi) in pages(at, len) {
        let Some((s, w0, w1)) = stamped(page, now, window) else {
            continue;
        };
        let (off, n) = (((w1 >> 16) & 0xffff) as usize, (w1 & 0xffff) as usize);
        let (a, b) = (page as usize * PAGE + off, page as usize * PAGE + off + n);
        let overlap = hi.min(b).saturating_sub(lo.max(a)) as u64;
        if overlap == 0 {
            continue;
        }
        ECHO[0][kind].fetch_add(overlap, Relaxed);
        let which = if lo <= a && b <= hi && w0 & F_NOHASH == 0 {
            match hash_title(a, n) {
                Some(h) if h == (w1 >> 32) as u32 => 1,
                Some(_) => 2,
                None => 3,
            }
        } else {
            3
        };
        ECHO[which][kind].fetch_add(overlap, Relaxed);
        touch(s, w0, w1, F_ECHO, T_ECHOED);
    }
}

/// Title memory `[at, at + len)` read by our code for something other than
/// an up (a host read, a title buffer copy's source).
#[inline]
pub(crate) fn read(at: usize, len: usize) {
    let window = window();
    if window == 0 || len == 0 {
        return;
    }
    let now = now();
    for (page, lo, hi) in pages(at, len) {
        if let Some((s, w0, w1)) = stamped(page, now, window) {
            TRACKED[T_READ_VOLUME].fetch_add((hi - lo) as u64, Relaxed);
            touch(s, w0, w1, F_OURS, T_OURS);
        }
    }
}

/// The title wrote at `at` (a fault on a guarded block). Safe in the fault
/// handler: no lock, no allocation.
#[inline]
pub(crate) fn title_wrote(at: usize) {
    // Not `window()`: its first call reads the environment and logs.
    let window = WINDOW.load(Relaxed);
    if window == 0 || window == u32::MAX {
        return;
    }
    let window = u64::from(window);
    if let Some((s, w0, w1)) = stamped((at / PAGE) as u64, now(), window) {
        touch(s, w0, w1, F_TITLE, T_TITLE);
    }
}

/// GPU results `n` bytes long read by a merge (`kind`, a `BACK_` place).
#[inline]
pub(crate) fn fetched(kind: usize, n: usize) {
    FETCHED[kind].fetch_add(n as u64, Relaxed);
}

/// `bytes` go into title memory at `at` from GPU results (`kind`, a
/// `BACK_` place).
#[inline]
pub(crate) fn back(kind: usize, at: usize, bytes: &[u8]) {
    back_with(kind, at, bytes.len(), |lo, hi| {
        Some(hash(&bytes[lo - at..hi - at]))
    });
}

/// [`back`] after the bytes are in title memory (hashed from there).
#[inline]
pub(crate) fn back_at(kind: usize, at: usize, len: usize) {
    back_with(kind, at, len, |lo, hi| hash_title(lo, hi - lo));
}

fn back_with(kind: usize, at: usize, len: usize, hashed: impl Fn(usize, usize) -> Option<u32>) {
    if len == 0 {
        return;
    }
    BACK_BYTES[kind].fetch_add(len as u64, Relaxed);
    BACK_RANGES[kind].fetch_add(1, Relaxed);
    BACK_SEQ.fetch_add(len as u64, Relaxed);
    if window() == 0 {
        return;
    }
    let now = now();
    for (page, lo, hi) in pages(at, len) {
        let s = slot(page);
        let (old, old1) = (s.0.load(Relaxed), s.1.load(Relaxed));
        let (mut off, mut n) = ((lo % PAGE) as u64, (hi - lo) as u64);
        let mut flags = 0;
        let h = hashed(lo, hi);
        if old >> 24 == page && old != 0 {
            let (o_off, o_n) = ((old1 >> 16) & 0xffff, old1 & 0xffff);
            if (old >> 4) & STAMP_MASK == now {
                // Another write under this stamp: the union, hash unknown;
                // only the new bytes are counted as stamped.
                let (a, b) = (off.min(o_off), (off + n).max(o_off + o_n));
                TRACKED[T_STAMPED].fetch_add((b - a).saturating_sub(o_n), Relaxed);
                flags = (old & TOUCH) | F_NOHASH;
                (off, n) = (a, b - a);
                s.1.store(off << 16 | n, Relaxed);
                s.0.store(page << 24 | now << 4 | flags, Relaxed);
                continue;
            }
            if old & TOUCH == 0 {
                TRACKED[T_REBACKED].fetch_add(o_n, Relaxed);
            }
        }
        if h.is_none() {
            flags |= F_NOHASH;
        }
        TRACKED[T_STAMPED].fetch_add(n, Relaxed);
        s.1.store(u64::from(h.unwrap_or(0)) << 32 | off << 16 | n, Relaxed);
        s.0.store(page << 24 | now << 4 | flags, Relaxed);
    }
}

/// At the start of a relay wait: what [`waited`] takes.
#[inline]
pub(crate) fn wait_start() -> u64 {
    BACK_SEQ.load(Relaxed)
}

/// A relay wait of `us` that began at `start` ([`wait_start`]).
#[inline]
pub(crate) fn waited(start: u64, us: u64) {
    let i = if BACK_SEQ.load(Relaxed) != start {
        0
    } else {
        2
    };
    WAITS[i].fetch_add(1, Relaxed);
    WAITS[i + 1].fetch_add(us, Relaxed);
}

/// The line(s), per frame over `frames`.
pub(crate) fn line(frames: f64) {
    let mb = |v: u64| v as f64 / frames / (1 << 20) as f64;
    let per = |v: u64| v as f64 / frames;
    let take = |a: &AtomicU64| a.swap(0, Relaxed);
    let up: Vec<(u64, u64)> = (0..UPS)
        .map(|i| (take(&UP_BYTES[i]), take(&UP_RANGES[i])))
        .collect();
    let back: Vec<(u64, u64)> = (0..BACKS)
        .map(|i| (take(&BACK_BYTES[i]), take(&BACK_RANGES[i])))
        .collect();
    let fetched: Vec<u64> = FETCHED.iter().map(take).collect();
    let w: Vec<u64> = WAITS.iter().map(take).collect();
    let list = |names: &[&str], v: &[(u64, u64)]| {
        names
            .iter()
            .zip(v)
            .map(|(n, &(b, r))| format!("{n} {:.2}/{:.0}", mb(b), per(r)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let back_total: u64 = back.iter().map(|b| b.0).sum();
    tracing::info!(
        "round trips per frame (MB/ranges): up {:.2} MB ({}); back {:.2} MB into title memory ({}), GPU results read by merges {:.2} MB (card {:.2}, host copies {:.2}); \
         relay waits {:.1} ms in {:.1} ({:.1} ms in {:.1} while a copy-back wrote title memory, {:.1} ms in {:.1} while none did)",
        mb(up.iter().take(UP_CARD).map(|u| u.0).sum()),
        list(&UP_NAMES, &up),
        mb(back_total),
        list(&BACK_NAMES, &back),
        mb(fetched.iter().sum()),
        mb(fetched[BACK_CARD]),
        mb(fetched[BACK_HOST]),
        (w[1] + w[3]) as f64 / 1000.0 / frames,
        per(w[0] + w[2]),
        w[1] as f64 / 1000.0 / frames,
        per(w[0]),
        w[3] as f64 / 1000.0 / frames,
        per(w[2]),
    );
    let window = window();
    if window == 0 {
        return;
    }
    let t: Vec<u64> = TRACKED.iter().map(take).collect();
    let e: Vec<Vec<u64>> = ECHO.iter().map(|k| k.iter().map(take).collect()).collect();
    let pct = |v: u64| {
        if t[T_STAMPED] > 0 {
            100.0 * v as f64 / t[T_STAMPED] as f64
        } else {
            0.0
        }
    };
    let echo_total = |i: usize| e[i].iter().sum::<u64>();
    let by_kind = (0..UPS)
        .filter(|&k| e[0][k] > 0)
        .map(|k| {
            format!(
                "{} {:.2} ({:.2}/{:.2}/{:.2})",
                UP_NAMES[k],
                mb(e[0][k]),
                mb(e[1][k]),
                mb(e[2][k]),
                mb(e[3][k])
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    tracing::info!(
        "round trips within {window} submissions (VICTORY_ROUNDTRIP) per frame: of {:.2} MB copied back: echoed up {:.2} MB ({:.0}%), read by our code {:.2} MB ({:.0}%), \
         written by the title {:.2} MB ({:.0}%, guard faults: a lower bound), touched at all {:.2} MB, untouched {:.2} MB ({:.0}%: lazy copy-back ceiling, title CPU reads not seen), \
         copied back again untouched {:.2} MB; echo volume {:.2} MB (same bytes {:.2}, changed {:.2}, not compared {:.2}) by kind [all (same/changed/not compared)]: {}; our reads over copied-back pages {:.2} MB",
        mb(t[T_STAMPED]),
        mb(t[T_ECHOED]),
        pct(t[T_ECHOED]),
        mb(t[T_OURS]),
        pct(t[T_OURS]),
        mb(t[T_TITLE]),
        pct(t[T_TITLE]),
        mb(t[T_TOUCHED]),
        mb(t[T_STAMPED].saturating_sub(t[T_TOUCHED])),
        pct(t[T_STAMPED].saturating_sub(t[T_TOUCHED])),
        mb(t[T_REBACKED]),
        mb(echo_total(0)),
        mb(echo_total(1)),
        mb(echo_total(2)),
        mb(echo_total(3)),
        if by_kind.is_empty() {
            "none".into()
        } else {
            by_kind
        },
        mb(t[T_READ_VOLUME]),
    );
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) static NOW: AtomicU64 = AtomicU64::new(0);

    fn reset() {
        for a in UP_BYTES
            .iter()
            .chain(&UP_RANGES)
            .chain(&BACK_BYTES)
            .chain(&BACK_RANGES)
            .chain(&TRACKED)
        {
            a.store(0, Relaxed);
        }
        for k in &ECHO {
            for a in k {
                a.store(0, Relaxed);
            }
        }
    }

    /// One test (the counters are shared): stamps, echoes with the same and
    /// changed bytes, reads, title writes, restamps, the window.
    #[test]
    fn copied_back_pages_are_traced_to_echoes_reads_and_restamps() {
        WINDOW.store(4, Relaxed);
        reset();
        NOW.store(100, Relaxed);
        // Six pages of "title memory", page-aligned inside.
        let mut mem = vec![0u8; 7 * PAGE];
        let base = (mem.as_ptr() as usize).next_multiple_of(PAGE);
        let off = base - mem.as_ptr() as usize;
        let at = |p: usize| base + p * PAGE;

        // Page 0: written back whole, echoed with the same bytes.
        mem[off..off + PAGE].fill(7);
        back_at(BACK_CARD, at(0), PAGE);
        // Page 1: 100 bytes from 200, then the title changes one of them.
        let new = [9u8; 100];
        mem[off + PAGE + 200..off + PAGE + 300].copy_from_slice(&new);
        back(BACK_HOST, at(1) + 200, &new);
        mem[off + PAGE + 250] = 1;
        // Page 2: written back, never touched, then written back again.
        back_at(BACK_CARD, at(2), PAGE);
        // Page 3: read by our code; page 4: written by the title.
        back_at(BACK_CARD, at(3), PAGE);
        back_at(BACK_CARD, at(4), PAGE);
        assert_eq!(TRACKED[T_STAMPED].load(Relaxed), 4 * PAGE as u64 + 100);

        NOW.store(102, Relaxed);
        up(UP_BUFFER, at(0), 2 * PAGE);
        assert_eq!(ECHO[0][UP_BUFFER].load(Relaxed), PAGE as u64 + 100);
        assert_eq!(ECHO[1][UP_BUFFER].load(Relaxed), PAGE as u64);
        assert_eq!(ECHO[2][UP_BUFFER].load(Relaxed), 100);
        // A second echo counts volume, not a new touch.
        up(UP_FILL, at(0), 16);
        assert_eq!(ECHO[0][UP_FILL].load(Relaxed), 16);
        assert_eq!(ECHO[3][UP_FILL].load(Relaxed), 16);
        assert_eq!(TRACKED[T_ECHOED].load(Relaxed), PAGE as u64 + 100);
        read(at(3) + 10, 20);
        assert_eq!(TRACKED[T_OURS].load(Relaxed), PAGE as u64);
        title_wrote(at(4) + 5);
        title_wrote(at(4) + 6);
        assert_eq!(TRACKED[T_TITLE].load(Relaxed), PAGE as u64);
        assert_eq!(TRACKED[T_TOUCHED].load(Relaxed), 3 * PAGE as u64 + 100);

        NOW.store(103, Relaxed);
        back_at(BACK_CARD, at(2), PAGE);
        assert_eq!(TRACKED[T_REBACKED].load(Relaxed), PAGE as u64);
        // Two writes under one stamp: the union, counted once.
        back_at(BACK_CARD, at(5), 100);
        back_at(BACK_CARD, at(5) + 50, 100);
        assert_eq!(
            TRACKED[T_STAMPED].load(Relaxed),
            5 * PAGE as u64 + 100 + 150
        );
        up(UP_CARD_SIDE, at(5), PAGE);
        assert_eq!(ECHO[3][UP_CARD_SIDE].load(Relaxed), 150);

        // Out of the window: nothing.
        NOW.store(110, Relaxed);
        up(UP_BUFFER, at(2), PAGE);
        read(at(2), PAGE);
        assert_eq!(ECHO[0][UP_BUFFER].load(Relaxed), PAGE as u64 + 100);
        assert_eq!(UP_BYTES[UP_BUFFER].load(Relaxed), 3 * PAGE as u64);
        WINDOW.store(0, Relaxed);
        drop(mem);
    }
}
