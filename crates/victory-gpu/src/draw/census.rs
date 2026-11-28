//! `VICTORY_SLOT_CENSUS` (a `crate::flip::Pair`, read at every count; default
//! off): a census of the shader-visible view heap, counting only, for where
//! to attack the dynamic slots from: the title's share of the host's
//! 1,000,000 views, and what our dynamic region holds and why. Two lines a
//! second (`line`), every field in a fixed place.
//!
//! Counted only while it is on; the walks (the title's slots once a second,
//! the dynamic bitmap and the line at a refusal) only then too. A window in
//! which it was flipped counts part of the window: its check fields say so.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};

/// `1`: the light set, for long sessions (at most a few atomic operations
/// an event, and walks once a second); `2`: everything, also a mutex at
/// every fresh table made (the tables of other lists), the bitmap and the
/// line walked at every refusal, and the pipelines seen.
fn mode() -> u8 {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_SLOT_CENSUS");
    match ON.get() {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

pub(crate) fn on() -> bool {
    mode() != 0
}

fn full() -> bool {
    mode() == 2
}

/// What took dynamic slots ([`taken`]).
pub(super) const FRESH: usize = 0;
pub(super) const ROOT_UAV: usize = 1;
pub(super) const ROOT_SRV: usize = 2;

/// Since the last line (sums; the line divides by frames or by refusals):
const P_TABLES: usize = 0; // ..3: tables by purpose
const P_SLOTS: usize = 3; // ..6: their slots
const LEAD: usize = 6; // fresh tables whose reads are known: slots before the first read
const UNREAD: usize = 7; // and slots of the run no shader reads
const KNOWN: usize = 8; // fresh tables made whose reads are known
const UNKNOWN: usize = 9; // and whose reads are not (no used-resource list, or indexed)
const HIT: usize = 10; // fresh tables found made in the list
const MISS: usize = 11; // and made afresh
const SHARED: usize = 12; // of those, the same slots and contents as another list's this frame
const SHARED_SLOTS: usize = 13;
const LISTS: usize = 14; // lists whose tables' slots went back, with at least one table
const LIST_TABLES: usize = 15;
const LIST_SLOTS: usize = 16;
const LIST_BANDS: usize = 17; // ..22: such lists by slots: 1-16, 17-64, 65-256, 257-1024, more
const TAIL: usize = 22; // chunk slots never cut (`VICTORY_SLOT_CHUNKS`)
const REFUSALS: usize = 23; // refusals looked at
const R_REST: usize = 24; // ..30 at the refusals: not in the air (as i64), not run, run, free, longest, chunks
const COUNTS: usize = 30;

static C: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];
/// Distinct title slots reached through direct tables, by 64K band, summed
/// over frames ([`reached`]).
static BANDS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
/// The fewest slots a list took (since the last line).
static LIST_LEAST: AtomicU64 = AtomicU64::new(u64::MAX);
/// The highest title slot holding a made view, at any line since the start.
static HIGHEST_EVER: AtomicU64 = AtomicU64::new(0);

fn add(i: usize, v: u64) {
    C[i].fetch_add(v, Relaxed);
}

/// A table's `n` dynamic slots were taken, for `purpose`.
pub(super) fn taken(purpose: usize, n: u32) {
    if !on() {
        return;
    }
    add(P_TABLES + purpose, 1);
    add(P_SLOTS + purpose, u64::from(n));
}

/// A fresh table was found made in its list (its run is used again).
pub(super) fn fresh_hit() {
    if on() {
        add(HIT, 1);
    }
}

/// A fresh table of `n` slots (contents `hash`) is made for the list at
/// `list`; `reads`: the entries a shader reads of it, in order, when known.
pub(super) fn fresh_miss(n: u32, hash: u64, list: usize, reads: Option<&[u32]>) {
    if !on() {
        return;
    }
    add(MISS, 1);
    match reads {
        Some(reads) => {
            let (lead, unread) = unread(n, reads);
            add(KNOWN, 1);
            add(LEAD, u64::from(lead));
            add(UNREAD, u64::from(unread));
        }
        None => add(UNKNOWN, 1),
    }
    if !full() {
        return;
    }
    // One frame's tables by slots and contents, and the list that made each first.
    static SEEN: Mutex<(u64, Option<std::collections::HashMap<(u32, u64), usize>>)> = Mutex::new((0, None));
    let frame = crate::frame::current();
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if seen.0 != frame {
        *seen = (frame, Some(Default::default()));
    }
    let first = *seen.1.get_or_insert_with(Default::default).entry((n, hash)).or_insert(list);
    if first != list {
        add(SHARED, 1);
        add(SHARED_SLOTS, u64::from(n));
    }
}

/// Of a run of `n` slots whose entries `reads` (in order) a shader reads:
/// the slots before the first read, and the slots not read in all.
pub(super) fn unread(n: u32, reads: &[u32]) -> (u32, u32) {
    let read = reads.iter().filter(|&&k| k < n).count() as u32;
    (reads.first().copied().unwrap_or(n).min(n), n - read.min(n))
}

/// A list's dynamic slots went back: it had taken `tables` tables in
/// `slots` slots, and left `tail` slots of its chunk uncut.
pub(super) fn list_done(tables: u32, slots: u64, tail: u32) {
    if !on() {
        return;
    }
    add(TAIL, u64::from(tail));
    if tables == 0 {
        return;
    }
    add(LISTS, 1);
    add(LIST_TABLES, u64::from(tables));
    add(LIST_SLOTS, slots);
    add(LIST_BANDS + list_band(slots), 1);
    LIST_LEAST.fetch_min(slots, Relaxed);
}

/// The band of a list by its slots: 1-16, 17-64, 65-256, 257-1024, more.
pub(super) fn list_band(slots: u64) -> usize {
    match slots {
        0..=16 => 0,
        17..=64 => 1,
        65..=256 => 2,
        257..=1024 => 3,
        _ => 4,
    }
}

/// A list left `tail` slots of a chunk uncut when it took another.
pub(super) fn tail(tail: u32) {
    if on() {
        add(TAIL, u64::from(tail));
    }
}

/// The frame each title slot was last reached in ([`reached`]), as
/// `frame % 255 + 1` (0: never); made on first use.
static STAMPS: std::sync::OnceLock<Box<[AtomicU8]>> = std::sync::OnceLock::new();

/// The stamp of frame `frame` ([`STAMPS`]).
pub(super) fn stamp(frame: u64) -> u8 {
    (frame % 255) as u8 + 1
}

/// The band of 64K slots title slot `index` lies in (the last takes the rest).
pub(super) fn band(index: u32) -> usize {
    ((index >> 16) as usize).min(15)
}

/// A draw reached title slot `index` through a direct table: counted once
/// a frame. (A slot last reached exactly 255 frames before is not seen
/// again: the stamps go round.)
pub(super) fn reached(index: u32) {
    if !on() {
        return;
    }
    let stamps = STAMPS.get_or_init(|| (0..1 << 20).map(|_| AtomicU8::new(0)).collect());
    let Some(at) = stamps.get(index as usize) else {
        return;
    };
    let now = stamp(crate::frame::current());
    if at.swap(now, Relaxed) != now {
        BANDS[band(index)].fetch_add(1, Relaxed);
    }
}

/// Where the slots of `host`'s dynamic region are now: not in the air
/// (lists recording, closed, or submitted and not sent; the rest of the
/// region, so negative only if a count is wrong), in flights the card has
/// not run, in flights it has run not given back, free, the longest free
/// run, the free 64-slot chunks; and the free slots as `free` counts them.
fn where_held(host: &crate::descriptor::host::HostHeap) -> ([i64; 6], u32) {
    let (unrun, back) = crate::host::held_in_air();
    let (free, longest, chunks) = host.census_free();
    let (_, size) = host.dynamic_region();
    // (`VICTORY_SLOT_HOLE`) Runs in the title's unused slots are held by
    // lists like the region's: counted in with them.
    let [cells, _, _, _, cell, _, _] = host.hole_census();
    let hole = cells * cell;
    let rest = i64::from(size) + hole as i64 - i64::from(free) - unrun as i64 - back as i64;
    ([rest, unrun as i64, back as i64, i64::from(free), i64::from(longest), i64::from(chunks)], host.dynamic_free())
}

/// A table was refused its slots of `host`.
pub(super) fn refused(host: &crate::descriptor::host::HostHeap) {
    if !full() {
        return;
    }
    let (held, _) = where_held(host);
    add(REFUSALS, 1);
    for (k, v) in held.into_iter().enumerate() {
        C[R_REST + k].fetch_add(v as u64, Relaxed);
    }
}

/// The census lines. `served` and `taken`: the frame line's tables given
/// slots (asked less dropped) and slots taken in the same window, for the
/// checks.
pub(super) fn line(frames: f64, served: u64, taken: u64) {
    let c = C.each_ref().map(|v| v.swap(0, Relaxed));
    let bands = BANDS.each_ref().map(|v| v.swap(0, Relaxed));
    let least = LIST_LEAST.swap(u64::MAX, Relaxed);
    if !on() {
        return;
    }
    let f = frames.max(1.0);
    let per = |v: u64| v as f64 / f;
    let heap = crate::descriptor::with_view_heap_counted(|title, host| {
        let made = host.census_made();
        let (start, size) = host.dynamic_region();
        let (held, free) = where_held(host);
        (title, host.count(), start, size, made, held, free)
    });
    let Some((title, count, start, size, made, held, free)) = heap else {
        return;
    };
    let (live, highest) = (made.live, made.highest);
    let ever = HIGHEST_EVER.fetch_max(u64::from(highest), Relaxed).max(u64::from(highest));
    let null = victory_shader::emit::view_heap_limit();
    let b = bands.map(per);
    tracing::info!(
        "slot census, the view heap: {title} title slots, {count} with host slots, null slot {null}, dynamic region {size} \
         from slot {start}; {live} title slots hold a made view now, the highest {highest} ({ever} since the start); per \
         frame {:.0} distinct title slots reached through direct tables, by 64K bands: {:.0} {:.0} {:.0} {:.0} {:.0} \
         {:.0} {:.0} {:.0} {:.0} {:.0} {:.0} {:.0} {:.0} {:.0} {:.0} {:.0}",
        b.iter().sum::<f64>(),
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15],
    );
    let refusals = c[REFUSALS];
    let at = |k: usize| if refusals > 0 { (c[R_REST + k] as i64) as f64 / refusals as f64 } else { 0.0 };
    let lists = c[LISTS];
    let a_list = |v: u64| if lists > 0 { v as f64 / lists as f64 } else { 0.0 };
    let purposes = c[P_SLOTS] + c[P_SLOTS + 1] + c[P_SLOTS + 2];
    let purpose_tables = c[P_TABLES] + c[P_TABLES + 1] + c[P_TABLES + 2];
    tracing::info!(
        "slot census, dynamic slots per frame: fresh tables {:.0} in {:.0} slots, root UAV tables {:.0} in {:.0}, root SRV \
         tables {:.0} in {:.0}; fresh tables made {:.0} of which reads known {:.0} (not known {:.0}): {:.0} slots before the \
         first read, {:.0} not read in all; found made in the list {:.0}, made {:.0}, of those the same as another list's this \
         frame (=2) {:.0} in {:.0} slots; {:.1} lists gave tables back, {:.1} tables and {:.0} slots a list, fewest {}, by slots \
         1-16 {:.1}, 17-64 {:.1}, 65-256 {:.1}, 257-1024 {:.1}, more {:.1}; chunk tails {:.0} slots; held now: {} not in the \
         air, {} in flights not run, {} run not given back, {} free ({free} by the count), longest free run {}, {} free \
         64-slot chunks; at {:.1} refusals (=2): {:.0} not in the air, {:.0} not run, {:.0} run not given back, {:.0} free, longest \
         {:.0}, {:.0} free chunks; checks: tables by purpose {purpose_tables} - served {served} = {}, slots by purpose \
         {purposes} - taken {taken} = {}, free by the bitmap - by the count = {}",
        per(c[P_TABLES]),
        per(c[P_SLOTS]),
        per(c[P_TABLES + 1]),
        per(c[P_SLOTS + 1]),
        per(c[P_TABLES + 2]),
        per(c[P_SLOTS + 2]),
        per(c[MISS]),
        per(c[KNOWN]),
        per(c[UNKNOWN]),
        per(c[LEAD]),
        per(c[UNREAD]),
        per(c[HIT]),
        per(c[MISS]),
        per(c[SHARED]),
        per(c[SHARED_SLOTS]),
        per(lists),
        a_list(c[LIST_TABLES]),
        a_list(c[LIST_SLOTS]),
        if least == u64::MAX { 0 } else { least },
        per(c[LIST_BANDS]),
        per(c[LIST_BANDS + 1]),
        per(c[LIST_BANDS + 2]),
        per(c[LIST_BANDS + 3]),
        per(c[LIST_BANDS + 4]),
        per(c[TAIL]),
        held[0],
        held[1],
        held[2],
        held[3],
        held[4],
        held[5],
        per(refusals),
        at(0),
        at(1),
        at(2),
        at(3),
        at(4),
        at(5),
        purpose_tables as i64 - served as i64,
        purposes as i64 - taken as i64,
        held[3] - i64::from(free),
    );
    title_line(f, &made, count);
}

/// Since the last line: title slots past the host slots named through
/// [`crate::descriptor::host::HostHeap::mirror`] for a draw (its tables),
/// for the rest (record writes, copies of records, the passes over the
/// heap), and fresh tables whose title slots run past the host slots; then
/// draws and dispatches whose pipeline picks views from the heap by index,
/// and those with tables only.
static TITLE: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// The same, since the start (summed at each line).
static TITLE_ALL: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// A bit per title slot past the host slots ever named (indices below
/// 2^21; one above is counted, not kept).
static ABOVE: [AtomicU64; 1 << 15] = [const { AtomicU64::new(0) }; 1 << 15];
/// (`=2`) The host pipelines seen since the start, by whether they pick
/// views by index.
static PIPELINES: Mutex<Option<std::collections::HashSet<(usize, bool)>>> = Mutex::new(None);

/// Title slot `index`, past the host slots, was named (`for_draw`: by a
/// draw's table).
pub(crate) fn above(index: u32, for_draw: bool) {
    if !on() {
        return;
    }
    TITLE[usize::from(!for_draw)].fetch_add(1, Relaxed);
    if let Some(word) = ABOVE.get(index as usize / 64) {
        word.fetch_or(1 << (index % 64), Relaxed);
    }
}

/// A fresh table's title slots run past the host slots (its slots are made
/// null).
pub(super) fn fresh_past() {
    if on() {
        TITLE[2].fetch_add(1, Relaxed);
    }
}

/// A draw or dispatch is prepared with host pipeline `pso`, which `picks`
/// views from the heap by index or not.
pub(super) fn pipeline(picks: bool, pso: usize) {
    TITLE[if picks { 3 } else { 4 }].fetch_add(1, Relaxed);
    if full() {
        PIPELINES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert((pso, picks));
    }
}

/// Of a bit set: the bits set, the lowest and the highest (`None`: none).
pub(super) fn bits_census(words: &[AtomicU64]) -> (u64, Option<(u64, u64)>) {
    let mut all = 0;
    let mut range: Option<(u64, u64)> = None;
    for (w, word) in words.iter().enumerate() {
        let bits = word.load(Relaxed);
        if bits == 0 {
            continue;
        }
        all += u64::from(bits.count_ones());
        let low = (w * 64) as u64 + u64::from(bits.trailing_zeros());
        let high = (w * 64) as u64 + 63 - u64::from(bits.leading_zeros());
        range = Some(range.map_or((low, high), |(l, _)| (l, high)));
    }
    (all, range)
}

/// The third line: the title's slots by band, now and at any time; those
/// past the host slots; pipelines that pick views by index.
fn title_line(f: f64, made: &crate::descriptor::host::MadeCensus, count: u32) {
    use crate::descriptor::host::BANDS;
    let t = TITLE.each_ref().map(|v| v.swap(0, Relaxed));
    for k in 0..3 {
        TITLE_ALL[k].fetch_add(t[k], Relaxed);
    }
    let all = TITLE_ALL.each_ref().map(|v| v.load(Relaxed));
    let (distinct, range) = bits_census(&ABOVE);
    let (picks, tables) = PIPELINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or((0, 0), |s| (s.iter().filter(|p| p.1).count(), s.iter().filter(|p| !p.1).count()));
    let n = made.now;
    let e = made.ever;
    let now_sum: u32 = n.iter().sum();
    let ever_sum: u32 = e.iter().sum();
    let short = (0..BANDS).filter(|&b| e[b] < n[b]).count();
    let none = |v: u32| if v == u32::MAX { 0 } else { v };
    tracing::info!(
        "slot census, title slots by 64K band: made now {} {} {} {} {} {} {} {} {} {} {} {} (lowest {}); made at any time \
         since the census began {} {} {} {} {} {} {} {} {} {} {} {}, {} in all, lowest {}, highest {}; past the host slots \
         (from {count}): named per frame {:.1} by draws' tables, {:.1} by record writes and passes, {:.1} fresh tables run \
         past; since the start {} by draws, {} by the rest, {} fresh tables, {distinct} distinct slots, highest {}; draws and \
         dispatches per frame: {:.0} whose pipeline picks views by index, {:.0} with tables only; host pipelines seen (=2) \
         {picks} and {tables}; checks: made now by band - made now = {}, made at any time by band - in all = {}, bands made \
         now above at any time {short}",
        n[0], n[1], n[2], n[3], n[4], n[5], n[6], n[7], n[8], n[9], n[10], n[11],
        if made.live == 0 { 0 } else { made.lowest },
        e[0], e[1], e[2], e[3], e[4], e[5], e[6], e[7], e[8], e[9], e[10], e[11],
        made.ever_all,
        none(made.ever_lowest),
        made.ever_highest,
        t[0] as f64 / f,
        t[1] as f64 / f,
        t[2] as f64 / f,
        all[0],
        all[1],
        all[2],
        range.map_or(0, |r| r.1),
        t[3] as f64 / f,
        t[4] as f64 / f,
        i64::from(now_sum) - i64::from(made.live),
        i64::from(ever_sum) - i64::from(made.ever_all),
    );
}

#[cfg(test)]
mod tests {
    use super::{band, bits_census, list_band, stamp, unread};
    use crate::descriptor::host::{BANDS, band_of, census_made};
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    /// Twelve bands of 64K title slots, the last taking the rest; slots made
    /// now go into the bits of slots made at any time, which keep slots no
    /// longer made; every band holds at least as many at any time as now.
    #[test]
    fn title_slots_by_band_now_and_at_any_time() {
        assert_eq!(band_of(0), 0);
        assert_eq!(band_of(65_535), 0);
        assert_eq!(band_of(65_536), 1);
        assert_eq!(band_of(720_895), 10);
        assert_eq!(band_of(720_896), 11);
        assert_eq!(band_of(737_854), 11);
        assert_eq!(band_of(2_000_000), BANDS - 1);
        let count: usize = 737_855;
        let keys: Vec<AtomicU64> = (0..count).map(|_| AtomicU64::new(0)).collect();
        let ever: Vec<AtomicU64> = (0..count.div_ceil(64)).map(|_| AtomicU64::new(0)).collect();
        for i in [327_680, 400_000, 737_854] {
            keys[i].store(5, Relaxed);
        }
        // Made once and no longer: only in the bits.
        ever[70_000 / 64].fetch_or(1 << (70_000 % 64), Relaxed);
        let c = census_made(&keys, &ever);
        assert_eq!((c.live, c.lowest, c.highest), (3, 327_680, 737_854));
        assert_eq!(c.now[5], 1);
        assert_eq!(c.now[6], 1);
        assert_eq!(c.now[11], 1);
        assert_eq!(c.now.iter().sum::<u32>(), c.live);
        assert_eq!((c.ever_all, c.ever_lowest, c.ever_highest), (4, 70_000, 737_854));
        assert_eq!(c.ever[1], 1);
        assert_eq!(c.ever.iter().sum::<u32>(), c.ever_all);
        assert!((0..BANDS).all(|b| c.ever[b] >= c.now[b]));
        // A slot made again later is still one slot.
        keys[70_000].store(9, Relaxed);
        let again = census_made(&keys, &ever);
        assert_eq!((again.live, again.ever_all), (4, 4));
        // None made: lowest stays at its "none".
        let empty = census_made(&keys[..10], &ever[..1]);
        assert_eq!((empty.live, empty.lowest), (0, u32::MAX));
    }

    /// A bit set's count and its lowest and highest bits, across words.
    #[test]
    fn a_bit_set_is_counted_with_its_lowest_and_highest() {
        let words: Vec<AtomicU64> = (0..4).map(|_| AtomicU64::new(0)).collect();
        assert_eq!(bits_census(&words), (0, None));
        words[1].store(1 << 3 | 1 << 63, Relaxed);
        words[3].store(1, Relaxed);
        assert_eq!(bits_census(&words), (3, Some((67, 192))));
    }

    /// Slots before the first read and slots not read, of runs whose reads
    /// are known: a read past the run is not the run's.
    #[test]
    fn unread_slots_of_a_run_are_counted_from_its_reads() {
        assert_eq!(unread(8, &[2, 3, 7]), (2, 5));
        assert_eq!(unread(8, &[0, 1, 2, 3, 4, 5, 6, 7]), (0, 0));
        assert_eq!(unread(4, &[]), (4, 4));
        assert_eq!(unread(4, &[1, 9]), (1, 3));
        assert_eq!(unread(1, &[0]), (0, 0));
    }

    /// Bands of 64K title slots, the last taking the rest; lists by slots.
    #[test]
    fn bands_of_slots_and_lists_are_fixed() {
        assert_eq!(band(0), 0);
        assert_eq!(band(65_535), 0);
        assert_eq!(band(65_536), 1);
        assert_eq!(band(983_039), 14);
        assert_eq!(band(983_040), 15);
        assert_eq!(band(999_999), 15);
        assert_eq!(band(u32::MAX), 15);
        assert_eq!([1, 16, 17, 64, 65, 256, 257, 1024, 1025].map(list_band), [0, 0, 1, 1, 2, 2, 3, 3, 4]);
    }

    /// A frame's stamp is never 0 (never reached), and frames next to each
    /// other differ.
    #[test]
    fn frame_stamps_are_never_zero_and_go_round_in_255() {
        assert!((0..1000).all(|f| stamp(f) != 0));
        assert!((0..1000).all(|f| stamp(f) != stamp(f + 1)));
        assert_eq!(stamp(7), stamp(7 + 255));
    }
}
