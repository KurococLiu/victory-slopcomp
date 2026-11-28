//! How much of what goes up from title memory into host copies is what went
//! up last time (`VICTORY_UP_SAME=1`, through `crate::flip::Pair`; counting
//! only, off by default).
//!
//! The round-trip census (deck, 11-27 01:47) found the ~90 MB a frame that
//! goes up at busy frames is not an echo of the copy-back (1.1 of 9 MB).
//! Whether skipping unchanged pages could pay depends on how many go up
//! byte-identical: a page the write watch or the guards report written may
//! hold what it held. Measured where a copy takes title memory whole
//! (`Shadow::copy`), per 4 KiB page, before the copy:
//! - windows (copies in card memory the CPU maps, write-combined): by a
//!   64-bit hash of the page as it last went up, kept on our side, so their
//!   memory is never read;
//! - the CPU side of copies in the card's memory, and copies in the PC's
//!   memory: compared with the copy's own bytes, which are what went up.
//!
//! The paths that compare already (`Shadow::take` with `VICTORY_SEND_CHANGED`,
//! the refresh's noted pages) have their own counters. With the switch, each
//! page is read once more (into this thread's buffer) and hashed or compared:
//! it costs, so it is off by default.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Whether pages are counted now.
pub(crate) fn on() -> bool {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_UP_SAME");
    ON.get() == Some("1")
}

/// This thread's page buffer.
pub(crate) fn with_page<R>(f: impl FnOnce(&mut [u8]) -> R) -> R {
    thread_local! {
        static PAGE: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(vec![0; 4096]);
    }
    PAGE.with_borrow_mut(|page| f(page))
}

/// A 64-bit hash of `bytes` that lie `offset` into their page: eight lanes
/// side by side (about 60 bytes a cycle's worth of independent multiplies),
/// so that a page is hashed in well under the time a write of it into card
/// memory takes.
pub(crate) fn hash(offset: usize, bytes: &[u8]) -> u64 {
    const K: u64 = 0xff51_afd7_ed55_8ccd;
    let mut lanes: [u64; 8] =
        std::array::from_fn(|i| 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(i as u64 + 1));
    let mut blocks = bytes.chunks_exact(64);
    for block in &mut blocks {
        for (i, lane) in lanes.iter_mut().enumerate() {
            let w = u64::from_le_bytes(block[i * 8..i * 8 + 8].try_into().unwrap_or_default());
            *lane = (*lane ^ w).wrapping_mul(K);
            *lane ^= *lane >> 32;
        }
    }
    let mut h = (offset as u64) << 32 ^ bytes.len() as u64;
    for lane in lanes {
        h = (h ^ lane).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        h ^= h >> 29;
    }
    for &b in blocks.remainder() {
        h = (h ^ u64::from(b)).wrapping_mul(K);
    }
    // (0 is "nothing went up yet".)
    (h ^ h >> 31) | 1
}

/// Whether whole copies leave pages that hold what went up last time
/// (`VICTORY_UP_SKIP`, through `crate::flip::Pair`, read per copy: 1 they
/// are left, 2 they are written as before and compared, the bytes that
/// differ counted (must be 0); unset or 0 off). Per copy, so safe to change
/// mid-run: the hashes of windows are kept under every arm that reads them,
/// and a page whose hash is not known goes up.
///
/// The deck (11-27 02:25, `VICTORY_UP_SAME=1`): of the windows' 21-25 MB a
/// busy frame 90-92 % went up byte-identical, of the card copies' CPU sides'
/// 29-34 MB 65-68 %. A window's page left is a write over the bus not made;
/// a card copy's, a 4 KiB copy and its send to the card's side not made.
pub(crate) fn skip() -> u8 {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_UP_SKIP");
    match MODE.get() {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// With [`skip`], by kind: bytes looked at, left (or that would be), not
/// there (gone as before); with 2, bytes that differed where a page would
/// have been left, and those pages.
static SKIPS: [[AtomicU64; 5]; KINDS] = [const { [const { AtomicU64::new(0) }; 5] }; KINDS];

/// A page part of `n` bytes of kind `kind` went through [`skip`]: `same`
/// it held what went up last time; `differ` bytes of it differed (the check).
pub(crate) fn skipped(kind: usize, n: usize, same: bool, differ: usize) {
    let Some(k) = SKIPS.get(kind) else {
        return;
    };
    k[0].fetch_add(n as u64, Relaxed);
    if same {
        k[1].fetch_add(n as u64, Relaxed);
    }
    if differ > 0 {
        k[3].fetch_add(differ as u64, Relaxed);
        k[4].fetch_add(1, Relaxed);
    }
}
/// By `crate::roundtrip`'s up kind (buffer, card-side, window): bytes
/// looked at, the same as last time, not there to read.
const KINDS: usize = 3;
static STATS: [[AtomicU64; 3]; KINDS] = [const { [const { AtomicU64::new(0) }; 3] }; KINDS];

/// A page part of `n` bytes went up (`kind`, a `roundtrip::UP_` place):
/// `same` it held what went up last time, `None` it could not be read.
pub(crate) fn count(kind: usize, n: usize, same: Option<bool>) {
    let Some(k) = STATS.get(kind) else {
        return;
    };
    k[0].fetch_add(n as u64, Relaxed);
    match same {
        Some(true) => {
            k[1].fetch_add(n as u64, Relaxed);
        }
        Some(false) => {}
        None => {
            k[2].fetch_add(n as u64, Relaxed);
        }
    }
}

/// The line, once a second.
pub(crate) fn line(frames: f64) {
    let s: Vec<[f64; 3]> = STATS
        .iter()
        .map(|k| [0, 1, 2].map(|i| k[i].swap(0, Relaxed) as f64 / frames / (1 << 20) as f64))
        .collect();
    if s.iter().all(|k| k[0] == 0.0) {
        return;
    }
    let names = ["buffer", "card-side", "window"];
    let parts: Vec<String> = names
        .iter()
        .zip(&s)
        .map(|(name, k)| {
            format!(
                "{name} {:.2} MB of which {:.2} MB the same ({:.0}%), {:.2} MB not there",
                k[0],
                k[1],
                100.0 * k[1] / k[0].max(1e-9),
                k[2]
            )
        })
        .collect();
    tracing::info!(
        "whole copies of title memory per frame, by the bytes that went up last time (VICTORY_UP_SAME=1): {}",
        parts.join("; ")
    );
}

/// Where a copy's refresh (`Shadow::update`, the copies of the preparing
/// line) goes, on whatever thread: asking the write watch and the guards
/// what was written; taking what was (copy_stale: its pages, then the
/// copies), for refreshes that took something and for those that took
/// nothing; and copies of unwatched memory, taken whole.
pub(crate) const SPLIT_ASK: usize = 0;
pub(crate) const SPLIT_TAKE: usize = 1;
pub(crate) const SPLIT_NONE: usize = 2;
pub(crate) const SPLIT_WHOLE: usize = 3;
/// Of taking: waiting for the copy's page notes (`copied`); walking the
/// pages and building runs (bytes: pages reported written); the written
/// parts of pages (`parts_written`, `by_parts`; bytes: pages taken again);
/// `take_all` on the refreshing thread, wall (with its spread over threads);
/// and each `take` on whatever thread (the reads, compares and writes).
pub(crate) const SPLIT_LOCK: usize = 4;
pub(crate) const SPLIT_WALK: usize = 5;
pub(crate) const SPLIT_PARTS: usize = 6;
pub(crate) const SPLIT_TAKE_ALL: usize = 7;
pub(crate) const SPLIT_TAKE_ONE: usize = 8;
/// Per part: nanoseconds, times, bytes.
static SPLIT: [[AtomicU64; 3]; 9] = [const { [const { AtomicU64::new(0) }; 3] }; 9];

/// A part of a refresh that began at `from` and took `bytes`; now.
pub(crate) fn split(part: usize, from: std::time::Instant, bytes: usize) -> std::time::Instant {
    let now = std::time::Instant::now();
    let p = &SPLIT[part];
    p[0].fetch_add((now - from).as_nanos() as u64, Relaxed);
    p[1].fetch_add(1, Relaxed);
    p[2].fetch_add(bytes as u64, Relaxed);
    now
}

/// The line of [`split`], once a second.
pub(crate) fn split_line(frames: f64) {
    let s: Vec<[f64; 3]> = SPLIT
        .iter()
        .map(|p| [0, 1, 2].map(|i| p[i].swap(0, Relaxed) as f64 / frames))
        .collect();
    if s.iter().all(|p| p[1] == 0.0) {
        return;
    }
    let part = |p: &[f64; 3]| {
        format!(
            "{:.2} ms in {:.0}, {:.1} MB",
            p[0] / 1e6,
            p[1],
            p[2] / (1 << 20) as f64
        )
    };
    tracing::info!(
        "copies' refreshes per frame (all threads): asking what was written {}; taking it {}; asking that found nothing to take {}; \
         unwatched memory taken whole {}",
        part(&s[SPLIT_ASK]),
        part(&s[SPLIT_TAKE]),
        part(&s[SPLIT_NONE]),
        part(&s[SPLIT_WHOLE]),
    );
    let count = |p: &[f64; 3]| format!("{:.2} ms in {:.0}, {:.0} pages", p[0] / 1e6, p[1], p[2]);
    tracing::info!(
        "taking, split (all threads): waiting for the page notes {}; walking pages and building runs {} written; parts of pages {} \
         taken again; take_all on the refreshing thread {}; each take (reads, compares, writes; any thread) {}",
        part(&s[SPLIT_LOCK]),
        count(&s[SPLIT_WALK]),
        count(&s[SPLIT_PARTS]),
        part(&s[SPLIT_TAKE_ALL]),
        part(&s[SPLIT_TAKE_ONE]),
    );
}

/// Whether [`skip`] judges the CPU sides of copies in the card's memory by
/// hashes of what went up last time, as it does windows, instead of reading
/// their bytes (`VICTORY_UP_HASH`, through `crate::flip::Pair` per copy: 1;
/// 2 also reads them and counts pages the hash called the same that are not,
/// which are then taken as before (must be 0); unset or 0 off). Batch 18: the
/// takes' reads and compares were 13 ms a frame on all threads for 53 MB.
/// Every other writer of a copy's bytes forgets the hashes of what it wrote
/// (`Shadow::forget_up`), so a hash stands only for bytes this path put there.
pub(crate) fn hash_mode() -> u8 {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_UP_HASH");
    match MODE.get() {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// With [`hash_mode`]: bytes judged by hash; with 2, bytes and pages the hash
/// called the same that differed.
static HASHED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(crate) fn hashed(n: usize, stale: usize) {
    HASHED[0].fetch_add(n as u64, Relaxed);
    if stale > 0 {
        HASHED[1].fetch_add(stale as u64, Relaxed);
        HASHED[2].fetch_add(1, Relaxed);
    }
}

/// The line of [`hash_mode`], once a second.
pub(crate) fn hash_line(frames: f64) {
    let s: Vec<f64> = HASHED
        .iter()
        .map(|a| a.swap(0, Relaxed) as f64 / frames)
        .collect();
    if s[0] == 0.0 {
        return;
    }
    tracing::info!(
        "card copies' pages judged by hash per frame (VICTORY_UP_HASH={}): {:.2} MB; check: {:.0} bytes in {:.0} pages stale (must be 0)",
        hash_mode(),
        s[0] / (1 << 20) as f64,
        s[1],
        s[2]
    );
}

/// `VICTORY_COPY_FINE` (`crate::flip::Pair`, read at each take): 1 = a take
/// (`Shadow::take`) keeps the hashes [`skip`] just made of the 4 KiB pieces
/// it left or wrote, so that the next take of a window (or of a card copy
/// under [`hash_mode`]) leaves the pieces that hold what went up; any other
/// value: they are forgotten after every take, as before (since `a9d257e5`,
/// which left 0 MB of windows: batch 50 and later). Set (either arm): the
/// counters of [`fine_line`]. Unset: as before, nothing counted.
pub(crate) fn fine() -> Option<u8> {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_COPY_FINE");
    MODE.get().map(|v| u8::from(v == "1"))
}

/// With [`fine`] set: bytes through `Shadow::take`; calls of
/// `Shadow::copy_unchanged` and their nanoseconds; by kind (as [`SKIPS`]),
/// 4 KiB pieces judged, those left as equal, bytes written into the copy.
static FINE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static FINE_KINDS: [[AtomicU64; 3]; KINDS] = [const { [const { AtomicU64::new(0) }; 3] }; KINDS];

pub(crate) fn fine_taken(bytes: usize) {
    FINE[0].fetch_add(bytes as u64, Relaxed);
}

pub(crate) fn fine_call(ns: u64) {
    FINE[1].fetch_add(1, Relaxed);
    FINE[2].fetch_add(ns, Relaxed);
}

/// A piece of `n` bytes of kind `kind` was judged: `left` as it was, or
/// written.
pub(crate) fn fine_piece(kind: usize, n: usize, left: bool) {
    let Some(k) = FINE_KINDS.get(kind) else {
        return;
    };
    k[0].fetch_add(1, Relaxed);
    if left {
        k[1].fetch_add(1, Relaxed);
    } else {
        k[2].fetch_add(n as u64, Relaxed);
    }
}

/// The line of [`fine`], once a second.
pub(crate) fn fine_line(frames: f64) {
    let Some(arm) = fine() else {
        return;
    };
    let f: Vec<f64> = FINE.iter().map(|a| a.swap(0, Relaxed) as f64 / frames).collect();
    let k: Vec<[f64; 3]> = FINE_KINDS
        .iter()
        .map(|k| [0, 1, 2].map(|i| k[i].swap(0, Relaxed) as f64 / frames))
        .collect();
    let mb = |v: f64| v / (1 << 20) as f64;
    let parts: Vec<String> = ["buffer", "card-side", "window"]
        .iter()
        .zip(&k)
        .filter(|(_, k)| k[0] > 0.0)
        .map(|(name, k)| format!("{name} {:.0} pieces, {:.0} left as equal, {:.2} MB sent", k[0], k[1], mb(k[2])))
        .collect();
    tracing::info!(
        "copy fine per frame (VICTORY_COPY_FINE={arm} now; 1 = takes keep the 4 KiB pieces' hashes): taken {:.2} MB (every \
         Shadow::take); 4 KiB pieces judged under VICTORY_UP_SKIP={}: {}; compare-and-copy {:.0} calls, {:.2} ms (all threads: \
         read title memory, hash or compare each piece, write the differing ones)",
        mb(f[0]),
        skip(),
        if parts.is_empty() { "none".to_owned() } else { parts.join("; ") },
        f[1],
        f[2] / 1e6
    );
}

/// The line of [`skip`], once a second.
pub(crate) fn skip_line(frames: f64) {
    let s: Vec<[f64; 5]> = SKIPS
        .iter()
        .map(|k| [0, 1, 2, 3, 4].map(|i| k[i].swap(0, Relaxed) as f64 / frames))
        .collect();
    if s.iter().all(|k| k[0] == 0.0) {
        return;
    }
    let mb = |v: f64| v / (1 << 20) as f64;
    let left = if skip() == 1 {
        "left as it was"
    } else {
        "that would be left"
    };
    let parts: Vec<String> = ["buffer", "card-side", "window"]
        .iter()
        .zip(&s)
        .filter(|(_, k)| k[0] > 0.0)
        .map(|(name, k)| {
            format!(
                "{name} {:.2} MB, {:.2} MB of it {left}; check: {:.0} bytes in {:.0} pages differed (must be 0)",
                mb(k[0]),
                mb(k[1]),
                k[3],
                k[4]
            )
        })
        .collect();
    tracing::info!(
        "whole copies of title memory per frame (VICTORY_UP_SKIP={}): {}",
        skip(),
        parts.join("; ")
    );
}

#[cfg(test)]
mod tests {
    use super::hash;

    #[test]
    fn the_hash_sees_bytes_and_their_place() {
        let a = vec![7u8; 4096];
        let mut b = a.clone();
        assert_eq!(hash(0, &a), hash(0, &b));
        b[4000] = 8;
        assert_ne!(hash(0, &a), hash(0, &b));
        assert_ne!(hash(0, &a[..100]), hash(16, &a[..100]));
        assert_ne!(hash(0, &a), 0);
    }
}
