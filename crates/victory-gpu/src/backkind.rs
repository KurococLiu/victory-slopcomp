//! What the copy-back lands, by the kind of title memory it lands in (the
//! protection the title asked for, with the console's bits for how each
//! processor reaches it), and a switch that leaves shader writes on the card
//! for chosen kinds, as `crate::wcback` does for write-combined memory.
//!
//! - `VICTORY_BACK_KINDS=1` (through `crate::flip::Pair`, counting only): once
//!   a second, MB fetched and put into title memory per kind, and the copies
//!   that took the most, with their kind, size and pieces. At the deck's busy
//!   frames (11k draws) the landing is 22-31 ms of the landing threads and
//!   24-28 MB put a frame; write-combined memory was most of it (the
//!   `VICTORY_WC_NO_BACK` flip: process cpu -92 ms). This says what the rest
//!   is, before anything more is left out.
//! - `VICTORY_NO_BACK_PROT=<p>[,<p>..]` (a `crate::flip::Pair`, hex
//!   protections as the xmem line names them, e.g. `0x22004`): copies of at
//!   least `VICTORY_WC_NO_BACK_MIN_KB` wholly in memory asked for so are not
//!   declared shader-written, as `VICTORY_WC_NO_BACK=1` does. With a leading
//!   `?` (`?0x22004`) they are declared as before and what the landing puts
//!   into their title memory is counted: what the skip would leave older for
//!   the title's CPU. The same risks as `crate::wcback`'s; only for kinds the
//!   census and the check say the title does not read back.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

/// Title memory as the title asked for it: `[start, end)`, protection.
static REGIONS: RwLock<Vec<(u64, u64, u32)>> = RwLock::new(Vec::new());

/// The title was given `[at, at + len)` asked for with `protect`.
pub fn title_memory_protection(at: usize, len: usize, protect: u32) {
    if len == 0 {
        return;
    }
    let mut all = REGIONS.write().unwrap_or_else(|e| e.into_inner());
    // (Committing what was reserved: the newer protection.)
    all.retain(|&(from, to, _)| !(from == at as u64 && to == (at + len) as u64));
    all.push((at as u64, (at + len) as u64, protect));
}

/// The title let go of `[at, at + len)` (`len` 0: of the allocation at `at`).
pub(crate) fn freed(at: usize, len: usize) {
    let (at, end) = (at as u64, at.saturating_add(len) as u64);
    let mut all = REGIONS.write().unwrap_or_else(|e| e.into_inner());
    if all.is_empty() {
        return;
    }
    all.retain(|&(from, to, _)| {
        if len == 0 {
            from != at
        } else {
            to <= at || from >= end
        }
    });
}

/// The protection of the newest region that holds all of `[start, start +
/// len)`, if one does.
pub(crate) fn protection_of(start: u64, len: u64) -> Option<u32> {
    REGIONS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .find(|&&(from, to, _)| from <= start && start + len <= to)
        .map(|r| r.2)
}

/// Whether the census is on.
pub(crate) fn census_on() -> bool {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_BACK_KINDS");
    ON.get() == Some("1")
}

/// The kinds left on the card, and whether only counted. Asked for every
/// declared range: each arm's value is read once (a pair has two).
fn chosen() -> Option<&'static (bool, Vec<u32>)> {
    static PROT: crate::flip::Pair = crate::flip::Pair::new("VICTORY_NO_BACK_PROT");
    static PARSED: [std::sync::OnceLock<(usize, Option<(bool, Vec<u32>)>)>; 2] =
        [const { std::sync::OnceLock::new() }; 2];
    let v = PROT.get()?;
    let at = v.as_ptr() as usize;
    let parse = || {
        let v = v.trim();
        let (check, list) = match v.strip_prefix('?') {
            Some(rest) => (true, rest),
            None => (false, v),
        };
        let kinds: Vec<u32> = list
            .split(',')
            .filter_map(|p| u32::from_str_radix(p.trim().trim_start_matches("0x"), 16).ok())
            .collect();
        (at, (!kinds.is_empty()).then_some((check, kinds)))
    };
    // The arms' strings live as long as the pair: known by where they are.
    for slot in &PARSED {
        let (key, parsed) = slot.get_or_init(parse);
        if *key == at {
            return parsed.as_ref();
        }
    }
    None
}

/// For a copy of `len` bytes whose memory is of kind `prot`: 0 nothing, 1
/// its shader writes stay on the card, 2 they are declared and counted.
pub(crate) fn rule(prot: Option<u32>, len: u64) -> u8 {
    let (Some(prot), Some(&(check, ref kinds))) = (prot, chosen()) else {
        return 0;
    };
    if len < crate::wcback::min() || !kinds.contains(&prot) {
        return 0;
    }
    if check { 2 } else { 1 }
}

/// Since the last line: declared bytes the rule left on the card (or would),
/// ranges; with the check, bytes landed in such copies, pieces.
static RULE: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(crate) fn left(len: u64) {
    RULE[0].fetch_add(len, Ordering::Relaxed);
    RULE[1].fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn checked(bytes: u64) {
    if bytes > 0 {
        RULE[2].fetch_add(bytes, Ordering::Relaxed);
        RULE[3].fetch_add(1, Ordering::Relaxed);
    }
}

/// Per copy (title start, bytes): its kind, bytes fetched, bytes put, pieces.
type Copies = std::collections::HashMap<(u64, u64), (Option<u32>, u64, u64, u64)>;
static COPIES: Mutex<Option<Copies>> = Mutex::new(None);

/// With the census: a piece of `fetched` bytes of the copy of `[start, start
/// + len)` (of kind `prot`) landed, `put` of them into title memory.
pub(crate) fn landed(start: u64, len: u64, prot: Option<u32>, fetched: u64, put: u64) {
    let mut copies = COPIES.lock().unwrap_or_else(|e| e.into_inner());
    let e = copies
        .get_or_insert_with(Default::default)
        .entry((start, len))
        .or_insert((prot, 0, 0, 0));
    e.1 += fetched;
    e.2 += put;
    e.3 += 1;
}

/// The lines, once a second (with the landing's).
pub(crate) fn log(frames: f64) {
    let mb = |v: f64| v / (1 << 20) as f64;
    let r: Vec<f64> = RULE
        .iter()
        .map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames)
        .collect();
    if r[1] > 0.0 || r[3] > 0.0 {
        tracing::info!(
            "copies of the kinds VICTORY_NO_BACK_PROT names per frame: {:.1} MB declared shader-written in {:.0} ranges {}; check: \
             {:.3} MB in {:.0} pieces put into their title memory (what the skip leaves older for the title's CPU)",
            mb(r[0]),
            r[1],
            if chosen().is_some_and(|c| !c.0) {
                "left on the card"
            } else {
                "that the skip would leave on the card"
            },
            mb(r[2]),
            r[3],
        );
    }
    let Some(copies) = COPIES.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    let mut kinds: std::collections::BTreeMap<Option<u32>, (u64, u64, u64)> = Default::default();
    for &(prot, fetched, put, pieces) in copies.values() {
        let k = kinds.entry(prot).or_default();
        k.0 += fetched;
        k.1 += put;
        k.2 += pieces;
    }
    let by_kind: Vec<String> = kinds
        .iter()
        .map(|(prot, (f, p, n))| {
            format!(
                "{}: fetched {:.1} MB, put {:.2} MB, {:.0} pieces",
                prot.map_or("no region".to_owned(), |p| format!("{p:#x}")),
                mb(*f as f64 / frames),
                mb(*p as f64 / frames),
                *n as f64 / frames
            )
        })
        .collect();
    let mut top: Vec<(&(u64, u64), &(Option<u32>, u64, u64, u64))> = copies.iter().collect();
    top.sort_by_key(|(_, v)| std::cmp::Reverse(v.1));
    let top: Vec<String> = top
        .iter()
        .take(10)
        .map(|((start, len), (prot, f, p, n))| {
            format!(
                "{start:#x}+{:.1} MB ({}): fetched {:.2} MB, put {:.3} MB, {:.0} pieces",
                mb(*len as f64),
                prot.map_or("no region".to_owned(), |p| format!("{p:#x}")),
                mb(*f as f64 / frames),
                mb(*p as f64 / frames),
                *n as f64 / frames
            )
        })
        .collect();
    tracing::info!(
        "copy-back by kind of title memory per frame (VICTORY_BACK_KINDS=1): {}; {} copies landed in; the most fetched: {}",
        by_kind.join("; "),
        copies.len(),
        top.join("; ")
    );
}

#[cfg(test)]
mod tests {
    use super::{freed, protection_of, title_memory_protection};

    #[test]
    fn a_range_has_the_kind_of_the_region_that_holds_it() {
        let base = 0x7e00_0000_0000usize;
        title_memory_protection(base, 0x100_0000, 0x22004);
        title_memory_protection(base + 0x100_0000, 0x100_0000, 0x2004);
        assert_eq!(protection_of(base as u64 + 0x1000, 0x1000), Some(0x22004));
        assert_eq!(
            protection_of(base as u64 + 0x100_0000, 0x1000),
            Some(0x2004)
        );
        assert_eq!(
            protection_of(base as u64 + 0xff_f000, 0x2000),
            None,
            "across two"
        );
        // Committed again with another protection: the newer.
        title_memory_protection(base, 0x100_0000, 0x4);
        assert_eq!(protection_of(base as u64, 0x10), Some(0x4));
        freed(base, 0);
        assert_eq!(protection_of(base as u64, 0x10), None);
    }
}
