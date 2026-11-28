//! What the copy-back fetches of a piece the card's compare flagged: the
//! whole 64 KiB, or only its 4 KiB pages that changed (`VICTORY_PAGE_FETCH`,
//! read through `crate::flip::Pair`: `0` or unset whole pieces, `1` pages,
//! `2` whole pieces and a check of what pages would have left out).
//!
//! Why the work exists: a piece is flagged when one of its bytes is not what
//! the compare hashed last, and the landing fetches it whole and merges it
//! whole, 32 bytes at a time against the CPU's side (`crate::land`). Of the
//! 15,700 pages of 4 KiB fetched a frame on the deck (vt-base, 11-26), 8,700
//! had no new byte: 35 MB a frame fetched over the bus and compared on the
//! landing threads (24 ms of their time a frame) for nothing.
//!
//! So the compare (`CARD_COMPARE`) also keeps two words per 4 KiB page of a
//! piece (an XOR of a mix of every 16 bytes with their place), behind the
//! pieces' hashes, and gives each piece a mask of the pages whose words are
//! not those it stored last, behind the flags. It does so whatever the
//! switch says, so the switch can change between any two landings: the
//! words are kept the same way under both arms.
//!
//! Safe because a page's words change whenever a byte the shader loads for
//! the page changes, as a piece's hash does for the piece: the page masks
//! are the flag cut finer, kept and stored in the same passes. Where they say
//! nothing of a flagged piece (no page, a hash meeting by chance), a piece
//! not compared, or one fetched for another reason (`torn`'s suspects), the
//! piece is fetched whole as before. The 16 bytes the shader loads at a
//! place may run into the next page: a page is fetched with the 16 bytes
//! behind it.
//!
//! The check (`2`): pieces come down whole as before, and before they are
//! merged the bytes pages would have left out are compared with the CPU's
//! side (outside what the merge leaves out). Bytes that differ there, under
//! no flight still in the air (whose landing would bring them), are what
//! pages would have lost: the line says how many; it must be 0. Those under
//! a flight in the air are counted apart (the fetch on the copy queue runs
//! beside later flights).

use super::*;

/// The pages of a piece.
const PAGE: usize = 4096;
/// Every page of a piece.
pub(super) const ALL: u16 = 0xFFFF;

/// What a landing fetches (read at each landing): 0 whole pieces, 1 pages,
/// 2 whole pieces and the check.
pub(super) fn mode() -> u8 {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_PAGE_FETCH");
    match MODE.get() {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// The masks of the compare's results `differs` (a dword per piece), which
/// lie right behind them in the same mapping (`make_card_work`).
///
/// # Safety
/// `differs` is the mapping's first half, as the landing takes it.
pub(super) unsafe fn masks(differs: &[u32]) -> &[u32] {
    // SAFETY: the caller's; the mapping holds twice as many.
    unsafe { std::slice::from_raw_parts(differs.as_ptr().add(differs.len()), differs.len()) }
}

/// The pages to fetch of a piece wanted for its range: `compared` (the
/// compare ran over it), `flagged` (the compare flagged it), `mask` the
/// compare's page mask.
pub(super) fn mask_of(compared: bool, flagged: bool, mask: Option<&u32>) -> u16 {
    if !compared || !flagged {
        return ALL;
    }
    match mask.map(|&m| m as u16) {
        Some(m) if m != 0 => m,
        _ => {
            count(FALLBACK, 1);
            ALL
        }
    }
}

/// Offsets `[lo, hi)` of a piece (as `Shadow::card_piece` cuts it) as runs of
/// the pages `mask` names, each with the 16 bytes behind it. `base` is the
/// offset in the copy where the piece's page 0 begins (below 0 for the
/// first piece of a copy that does not begin on a piece).
pub(crate) fn cut(mask: u16, lo: usize, hi: usize, base: isize) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for page in (0..16).filter(|p| mask >> p & 1 != 0) {
        let from = (base + (page * PAGE) as isize).max(lo as isize) as usize;
        let to = ((base + ((page + 1) * PAGE + 16) as isize).max(0) as usize).min(hi);
        if from >= to {
            continue;
        }
        match runs.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => runs.push((from, to)),
        }
    }
    runs
}

/// `[lo, hi)` without `runs` (in order, inside it).
pub(super) fn left_out(lo: usize, hi: usize, runs: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut at = lo;
    for &(a, b) in runs {
        if a > at {
            out.push((at, a));
        }
        at = at.max(b);
    }
    if at < hi {
        out.push((at, hi));
    }
    out
}

/// Since the last frame-rate line.
const PIECES: usize = 0;
const FALLBACK: usize = 1;
const WHOLE: usize = 2;
const FETCHED: usize = 3;
const CHECKED: usize = 4;
const LOST: usize = 5;
const IN_AIR: usize = 6;
const MERGED: usize = 7;
static STATS: [std::sync::atomic::AtomicU64; 8] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 8];

fn count(which: usize, n: u64) {
    STATS[which].fetch_add(n, Ordering::Relaxed);
}

/// A flagged piece of `whole` bytes, of which `fetched` are fetched.
pub(super) fn fetching(whole: usize, fetched: usize) {
    count(PIECES, 1);
    count(WHOLE, whole as u64);
    count(FETCHED, fetched as u64);
}

/// Bytes the landing merged that came down with a fetch.
pub(super) fn merged(bytes: u64) {
    count(MERGED, bytes);
}

/// With the check: `left` (copy, offsets from, to) were left out of what
/// pages would fetch, and came down whole in `pieces` (copy, from, to, where
/// in `data`), of which the fetch ran behind sends up to `after`. Counted:
/// bytes that are not what the CPU's side holds, under a flight in the air
/// and not.
pub(super) fn check(
    left: &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)],
    pieces: &[torn::Landed],
    data: usize,
    after: u64,
) {
    if left.is_empty() {
        return;
    }
    // What the flights in the air (those not being landed) may write.
    let air: Vec<(usize, usize)> = {
        let line = line();
        let mut ranges = Vec::new();
        for item in &line.line {
            if let Late::Run(flight) = item {
                ranges.extend(flight.back.iter().flat_map(|(_, r)| r.iter().copied()));
            }
        }
        drop(line);
        let mut joined = Vec::new();
        join_ranges(&mut joined, ranges);
        joined
    };
    let mut by_copy: std::collections::HashMap<usize, Vec<(usize, usize, u64)>> =
        std::collections::HashMap::new();
    for (shadow, lo, hi, at) in pieces {
        by_copy
            .entry(std::sync::Arc::as_ptr(shadow) as usize)
            .or_default()
            .push((*lo, *hi, *at));
    }
    for (shadow, a, b) in left {
        count(CHECKED, (b - a) as u64);
        let Some(fetched) = by_copy.get(&(std::sync::Arc::as_ptr(shadow) as usize)) else {
            continue;
        };
        let Some(&(lo, _, at)) = fetched.iter().find(|(lo, hi, _)| lo <= a && b <= hi) else {
            continue;
        };
        // SAFETY: the fetched bytes of `[lo, hi)` are at `data + at`, and
        // nothing writes them before the merge, which comes after this.
        let differ = unsafe {
            shadow.card_unfetched_differ(
                *a,
                *b,
                (data + at as usize + (a - lo)) as *const u8,
                after,
            )
        };
        if differ == 0 {
            continue;
        }
        let title = shadow.span().0 as usize;
        let (from, to) = (title + a, title + b);
        let i = air.partition_point(|r| r.1 <= from);
        let under = air.get(i).is_some_and(|r| r.0 < to);
        count(if under { IN_AIR } else { LOST }, differ as u64);
    }
}

/// The line, once a second (with the landing's): `card_all_us` is the
/// landing threads' time merging what was fetched, per frame.
pub(crate) fn log(frames: f64, card_all_us: f64) {
    let s: Vec<f64> = STATS
        .iter()
        .map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames)
        .collect();
    if s[PIECES] == 0.0 {
        return;
    }
    let mb = |v: f64| v / (1 << 20) as f64;
    let left = s[WHOLE] - s[FETCHED];
    // At what the merge cost per byte fetched this second.
    let saved = if s[MERGED] > 0.0 {
        left * card_all_us / s[MERGED] / 1000.0
    } else {
        0.0
    };
    tracing::info!(
        "copy-back by pages per frame (VICTORY_PAGE_FETCH={}): {:.0} flagged pieces fetched, {:.0} of them whole for want of a \
         page mask; {:.1} MB of their {:.1} MB fetched, {:.1} MB left out (~{:.2} ms of the landing threads' merging at this \
         second's rate); check: {:.1} MB looked at, {:.0} bytes lost (must be 0), {:.0} bytes under flights in the air",
        mode(),
        s[PIECES],
        s[FALLBACK],
        mb(s[FETCHED]),
        mb(s[WHOLE]),
        mb(left),
        saved,
        mb(s[CHECKED]),
        s[LOST],
        s[IN_AIR],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_are_cut_with_the_bytes_behind_them() {
        // A piece that begins on its page 0.
        assert_eq!(cut(ALL, 0, 65536, 0), [(0, 65536)]);
        assert_eq!(cut(0b1, 0, 65536, 0), [(0, 4112)]);
        assert_eq!(cut(0b101, 0, 65536, 0), [(0, 4112), (8192, 12304)]);
        assert_eq!(cut(0b11, 0, 65536, 0), [(0, 8208)]);
        assert_eq!(cut(1 << 15, 0, 65536, 0), [(61440, 65536)]);
        // Cut to the range of the piece that is fetched.
        assert_eq!(cut(0b110, 5000, 9000, 0), [(5000, 9000)]);
        assert!(cut(0b1, 5000, 9000, 0).is_empty());
        // A copy that begins 0x1f00 into its first piece: page 0 begins
        // below the copy.
        assert_eq!(
            cut(0b11, 0, 65536 - 0x1f00, -0x1f00),
            [(0, 2 * 4096 + 16 - 0x1f00)]
        );
        assert_eq!(cut(ALL, 0, 65536 - 0x1f00, -0x1f00), [(0, 65536 - 0x1f00)]);
        // The next piece of that copy.
        let base = 65536 - 0x1f00;
        assert_eq!(
            cut(1 << 3, base as usize, base as usize + 65536, base),
            [(base as usize + 3 * 4096, base as usize + 4 * 4096 + 16)]
        );
    }

    #[test]
    fn what_is_left_out_is_the_rest() {
        assert_eq!(
            left_out(0, 100, &[(10, 20), (30, 40)]),
            [(0, 10), (20, 30), (40, 100)]
        );
        assert_eq!(left_out(0, 100, &[(0, 100)]), []);
        assert_eq!(left_out(0, 100, &[]), [(0, 100)]);
    }

    #[test]
    fn a_flag_without_a_mask_fetches_the_piece_whole() {
        assert_eq!(mask_of(true, true, Some(&0b1010)), 0b1010);
        assert_eq!(mask_of(true, true, Some(&0)), ALL);
        assert_eq!(mask_of(true, true, None), ALL);
        assert_eq!(mask_of(false, true, Some(&0b1)), ALL);
        // Fetched though not flagged (a suspect): whole.
        assert_eq!(mask_of(true, false, Some(&0b1)), ALL);
    }
}
