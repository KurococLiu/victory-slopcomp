//! How much of what a submission's refreshes take at hand-over was already
//! final when its lists were closed (`VICTORY_SPEC_COUNT=1`, through
//! `crate::flip::Pair`; counting only, off by default): the measure for a
//! speculative refresh at list close.
//!
//! The title's frame pacer waits on each submission's fence, and ~80% of that
//! wait is our lane after the hand-over (batch 26's title critical-path line);
//! the lane's "work spread over threads" (5.6 ms) and "a copy's refresh"
//! (~3 ms) are the refreshes. Refreshing a range when the list that reads it
//! is closed, on the translating thread, would leave at hand-over only what
//! the title writes between the close and the submission.
//!
//! With the switch, when a translating thread has translated a list to its
//! close, it hashes one in [`SAMPLE`] of the 64 KiB pages of every range the
//! list refreshes (title memory as it is then). When a refresh then takes a
//! page that was hashed, the page is hashed again: the same bytes mean a
//! refresh at close would have taken what is taken now; others, that the
//! title wrote it after the close. Pages taken that no close hashed are
//! counted apart. The sampled figures are scaled by [`SAMPLE`].

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// The page, as `crate::shadow`'s refreshes take them.
const PAGE: usize = 64 << 10;
/// One page in this many is hashed.
const SAMPLE: usize = 16;
/// The most pages hashed for one list.
const MOST: usize = 4096;

pub(crate) fn on() -> bool {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_SPEC_COUNT");
    ON.get() == Some("1")
}

fn sampled(page: usize) -> bool {
    page.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 60 == 0
}

/// Page -> hash of its title bytes at a list's close, and when.
static CLOSED: Mutex<Option<HashMap<usize, (u64, std::time::Instant, bool)>>> = Mutex::new(None);

/// Since the last line: pages hashed at close, ns spent; pages taken that
/// were hashed: the same, written since; pages taken never hashed; the
/// microseconds from close to take, of those compared.
static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const NOTED: usize = 0;
const NOTE_NS: usize = 1;
const SAME: usize = 2;
const CHANGED: usize = 3;
const UNNOTED: usize = 4;
const GAP_US: usize = 5;
const TAKEN: usize = 6;
/// Of those compared: taken before since that close (a later submission).
const AGAIN: usize = 7;

fn hash_page(page: usize) -> Option<u64> {
    thread_local! {
        static BUF: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(vec![0; PAGE]);
    }
    BUF.with_borrow_mut(|buf| {
        crate::host::read_into((page * PAGE) as *const u8, buf).then(|| crate::upsame::hash(0, buf))
    })
}
/// A list was translated to its close: `ranges` (title address, bytes) are
/// what it refreshes.
pub(crate) fn closed(ranges: impl Iterator<Item = (usize, usize)>) {
    if !on() {
        return;
    }
    let began = std::time::Instant::now();
    let mut pages: Vec<usize> = Vec::new();
    for (at, len) in ranges {
        if len == 0 {
            continue;
        }
        for page in at / PAGE..(at + len).div_ceil(PAGE) {
            if sampled(page) && pages.len() < MOST {
                pages.push(page);
            }
        }
    }
    pages.sort_unstable();
    pages.dedup();
    let now = std::time::Instant::now();
    let hashed: Vec<(usize, u64)> = pages
        .into_iter()
        .filter_map(|p| hash_page(p).map(|h| (p, h)))
        .collect();
    STATS[NOTED].fetch_add(hashed.len() as u64, Relaxed);
    {
        let mut map = CLOSED.lock().unwrap_or_else(|e| e.into_inner());
        let map = map.get_or_insert_with(HashMap::new);
        for (page, hash) in hashed {
            map.insert(page, (hash, now, false));
        }
    }
    STATS[NOTE_NS].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
}

/// A refresh takes title memory `[from, to)` (whole pages but at its ends).
pub(crate) fn taken(from: usize, to: usize) {
    if !on() || from >= to {
        return;
    }
    for page in from / PAGE..to.div_ceil(PAGE) {
        if !sampled(page) {
            continue;
        }
        STATS[TAKEN].fetch_add(1, Relaxed);
        // (Kept: later submissions take the same page again; each is judged
        // against the latest close that hashed it.)
        let found = CLOSED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .and_then(|m| {
                m.get_mut(&page).map(|e| {
                    let again = std::mem::replace(&mut e.2, true);
                    (e.0, e.1, again)
                })
            });
        let Some((hash, at, again)) = found else {
            STATS[UNNOTED].fetch_add(1, Relaxed);
            continue;
        };
        if again {
            STATS[AGAIN].fetch_add(1, Relaxed);
        }
        STATS[GAP_US].fetch_add(at.elapsed().as_micros() as u64, Relaxed);
        if hash_page(page) == Some(hash) {
            STATS[SAME].fetch_add(1, Relaxed);
        } else {
            STATS[CHANGED].fetch_add(1, Relaxed);
        }
    }
}

/// The line, once a second.
pub(crate) fn line(frames: f64) {
    let s: Vec<u64> = STATS.iter().map(|a| a.swap(0, Relaxed)).collect();
    if s[NOTED] == 0 && s[TAKEN] == 0 {
        return;
    }
    // (What was hashed at close and never taken goes after a while.)
    if let Some(map) = CLOSED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        map.retain(|_, (_, at, _)| at.elapsed() < std::time::Duration::from_secs(1));
    }
    let mb = |pages: u64| (pages as usize * SAMPLE * PAGE) as f64 / frames / (1 << 20) as f64;
    let compared = s[SAME] + s[CHANGED];
    tracing::info!(
        "refreshes against list close per frame (VICTORY_SPEC_COUNT=1, 1 page in {SAMPLE}, scaled): taken {:.1} MB, of them as they were \
         at close {:.1} MB, written since close {:.1} MB, not seen at a close {:.1} MB; of those compared {:.1} MB taken already since that close; close to take {:.2} ms on average; hashing at \
         close {:.2} ms (translating threads)",
        mb(s[TAKEN]),
        mb(s[SAME]),
        mb(s[CHANGED]),
        mb(s[UNNOTED]),
        mb(s[AGAIN]),
        if compared > 0 {
            s[GAP_US] as f64 / compared as f64 / 1000.0
        } else {
            0.0
        },
        s[NOTE_NS] as f64 / 1e6 / frames,
    );
}
