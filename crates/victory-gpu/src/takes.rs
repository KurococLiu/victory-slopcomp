//! Who takes the bytes of the copies' refreshes, and whether they differ from
//! what the copy held (`VICTORY_TAKE_COUNT=1`, through `crate::flip::Pair`;
//! counting only, off by default): a frame's refreshes take ~95 MB of which
//! ~14 MB differ ([`crate::spec`] found half of them in ranges no list names
//! at its close).
//!
//! Every taken byte passes `Shadow::copy_stale`, which tells [`taken`] its
//! runs before it takes them. Split by: the big heap's copy (a copy of
//! [`HEAP`] bytes or more) or another; pages never taken or taken before and
//! written since; the path that asked for the refresh ([`Caller`]). Of the
//! re-taken runs one 64 KiB page in [`SAMPLE`] is compared, in 4 KiB pieces,
//! with what the copy held (scaled by [`SAMPLE`]). The top copies by bytes
//! taken are named.
//!
//! Why a re-taken page was noted written: [`Noting`] names the source of the
//! notes a thread makes (the kernel's write watch, the guards, our own
//! `watch::wrote` and which of its callers, a raw copy, a landing beside);
//! `Shard::note` hands each to [`noted`], which keeps the latest per page;
//! [`taken`] adds the re-taken bytes (and the sampled differing ones) to the
//! source of their page's latest note, and says whether that note was the
//! whole page or narrowed to parts.
//!
//! Why the guards or the kernel said so (the `takes by reason` line): each
//! note of theirs carries a reason ([`why`], `G_*` / `K_*`). A guarded block
//! told as written is so by what last took its clean state: `watch` tags
//! the block where that happens ([`tag`]: a fault, another view of its page,
//! a landing or another write of ours, a file read, a mapping change, a lost
//! claim, a refused protection), or by its state at the asking (resting,
//! left alone, foreign, bytes put beside, back from absent, never seen). A
//! page the kernel names written is ours where one of our own writes into
//! title memory marked the parts it names ([`ours`]). Both tables are fixed
//! (a slot per block by a hash; one taken by another block forgets), written
//! with atomics only (the fault handler tags), and only while the switch is
//! seen on ([`tagging`]).

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

const PAGE: usize = 64 << 10;
const PIECE: usize = 4 << 10;
pub(crate) const SAMPLE: usize = 16;
/// A copy this long is "the heap's".
const HEAP: usize = 32 << 20;

pub(crate) fn on() -> bool {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_TAKE_COUNT");
    ON.get() == Some("1") || crate::trace::enabled() || crate::copywhy::on()
}

/// The path that asked for a refresh.
pub(crate) const OTHER: u8 = 0;
pub(crate) const FRONT: u8 = 1;
pub(crate) const AHEAD: u8 = 2;
pub(crate) const FLUSH_ALL: u8 = 3;
pub(crate) const FLUSH_ONE: u8 = 4;
const CALLERS: [&str; 5] = ["other", "front/spans", "ahead", "flush_all", "flush_one"];

thread_local! {
    static CALLER: Cell<u8> = const { Cell::new(OTHER) };
}

/// Names the path for the refreshes this thread makes while it lives.
pub(crate) struct Caller(bool);

impl Caller {
    pub(crate) fn new(path: u8) -> Caller {
        let on = on();
        if on {
            CALLER.set(path);
        }
        Caller(on)
    }
}

impl Drop for Caller {
    fn drop(&mut self) {
        if self.0 {
            CALLER.set(OTHER);
        }
    }
}

/// The source of a write note.
pub(crate) const S_KERNEL: u8 = 1;
pub(crate) const S_GUARD: u8 = 2;
pub(crate) const S_WROTE: u8 = 3;
pub(crate) const S_RAW: u8 = 4;
pub(crate) const S_LANDED: u8 = 5;
/// No note on record (made before the switch was on).
const S_NONE: usize = 6;
const SOURCES: [&str; 7] = ["other", "kernel watch", "guards", "wrote", "raw copy", "landed beside", "unrecorded"];
/// Which caller of `watch::wrote`.
pub(crate) const W_COPY: u8 = 1;
pub(crate) const W_PLACE: u8 = 2;
pub(crate) const W_ENTRY: u8 = 3;
pub(crate) const W_TAKE: u8 = 4;
const WHOS: [&str; 5] = ["untagged", "host copy (host.rs)", "place.prepare", "memory entry", "memory take"];

thread_local! {
    static SOURCE: Cell<(u8, u8)> = const { Cell::new((0, 0)) };
}

/// Names the source of the write notes this thread makes while it lives
/// (the one before is back after).
pub(crate) struct Noting(Option<(u8, u8)>);

impl Noting {
    pub(crate) fn new(source: u8, who: u8) -> Noting {
        WHY.set(0);
        Noting(on().then(|| SOURCE.replace((source, who))))
    }
}

impl Drop for Noting {
    fn drop(&mut self) {
        WHY.set(0);
        if let Some(before) = self.0 {
            SOURCE.set(before);
        }
    }
}

thread_local! {
    static WHO_NOW: Cell<u8> = const { Cell::new(0) };
}

/// Names the caller of `watch::wrote` while it lives (a tag, as [`Noting`]).
pub(crate) struct Who(Option<u8>);

impl Who {
    pub(crate) fn new(who: u8) -> Who {
        Who(on().then(|| WHO_NOW.replace(who)))
    }
}

impl Drop for Who {
    fn drop(&mut self) {
        if let Some(before) = self.0 {
            WHO_NOW.set(before);
        }
    }
}

/// The caller of `watch::wrote` this thread is in.
pub(crate) fn who() -> u8 {
    WHO_NOW.get()
}

/// Why the guards or the kernel's write watch said a page was written (the
/// `takes by reason` line), decided where the note is made (`watch`) and set
/// for it with [`why`]. The guards': what took the block's clean state, as
/// the block's last tag ([`tag`]) or its state at the asking says. The
/// kernel's: whether one of our own writes into title memory was marked on
/// the parts it names ([`ours`], [`ours_take`]).
pub(crate) const G_FAULT: u8 = 1;
pub(crate) const G_REST: u8 = 2;
pub(crate) const G_ALIAS: u8 = 3;
pub(crate) const G_ALIAS_HELD: u8 = 4;
pub(crate) const G_COVER: u8 = 5;
pub(crate) const G_LANDING: u8 = 6;
pub(crate) const G_OURS: u8 = 7;
pub(crate) const G_FILE: u8 = 8;
pub(crate) const G_PAGES: u8 = 9;
pub(crate) const G_MAPPING: u8 = 10;
pub(crate) const G_CLAIM: u8 = 11;
pub(crate) const G_FAILED: u8 = 12;
pub(crate) const G_LEFT: u8 = 13;
pub(crate) const G_FOREIGN: u8 = 14;
pub(crate) const G_BESIDE: u8 = 15;
pub(crate) const G_CAME: u8 = 16;
pub(crate) const G_UNSEEN: u8 = 17;
pub(crate) const G_LOST: u8 = 18;
pub(crate) const K_TITLE: u8 = 19;
pub(crate) const K_LANDING: u8 = 20;
pub(crate) const K_OURS: u8 = 21;
pub(crate) const K_WROTE: u8 = 22;
pub(crate) const K_FILE: u8 = 23;
pub(crate) const K_MIXED: u8 = 24;
/// [`G_ALIAS`] split by the opener of the other view (appended, so the trace's
/// numbers above stay): a fault, a landing, a mapping change, anything else.
pub(crate) const G_ALIAS_FAULT: u8 = 25;
pub(crate) const G_ALIAS_LANDING: u8 = 26;
pub(crate) const G_ALIAS_MAPPING: u8 = 27;
pub(crate) const G_ALIAS_OURS: u8 = 28;
const WHYS: [&str; 29] = [
    "other",
    "guard-fault",
    "guard-rest",
    "guard-alias",
    "guard-alias-held",
    "guard-cover",
    "guard-landing",
    "guard-ours",
    "guard-file",
    "guard-pagewrites",
    "guard-mapping",
    "guard-claim",
    "guard-protect-failed",
    "guard-left-alone",
    "guard-foreign",
    "guard-beside",
    "guard-came-back",
    "guard-unseen",
    "guard-lost",
    "kernel-title",
    "kernel-landing",
    "kernel-ours",
    "kernel-wrote",
    "kernel-file",
    "kernel-mixed",
    "guard-alias-fault",
    "guard-alias-landing",
    "guard-alias-mapping",
    "guard-alias-ours",
];
/// The other-view reasons: [`G_ALIAS`] and its split, in the order of [`ALIAS_BLOCKS`].
const ALIASES: [u8; 5] = [G_ALIAS, G_ALIAS_FAULT, G_ALIAS_LANDING, G_ALIAS_MAPPING, G_ALIAS_OURS];

/// The reason another view's block gets when a block of its page is opened
/// for `why` (`watch::open_given`).
pub(crate) fn alias_by(why: u8) -> u8 {
    match why {
        G_FAULT => G_ALIAS_FAULT,
        G_LANDING => G_ALIAS_LANDING,
        G_MAPPING => G_ALIAS_MAPPING,
        _ => G_ALIAS_OURS,
    }
}
/// The reasons that are our own writes, whose bytes we know.
const OURS: [u8; 5] = [G_LANDING, G_OURS, K_LANDING, K_OURS, K_WROTE];
/// Tags of [`tag`] that are no reason: guarded and clean; noted absent.
pub(crate) const T_GUARDED: u8 = 30;
pub(crate) const T_ABSENT: u8 = 31;

thread_local! {
    static WHY: Cell<u8> = const { Cell::new(0) };
}

/// The reason of this thread's next notes (until [`Noting`] ends or the next
/// call).
pub(crate) fn why(reason: u8) {
    WHY.set(reason);
}

/// Whether the tables below are kept: [`on`] as last seen by the line's
/// thread or a refresh. An atomic only: the guards' fault handler asks.
static TAGGING: AtomicBool = AtomicBool::new(false);

pub(crate) fn tagging() -> bool {
    TAGGING.load(Relaxed)
}

/// Whether [`alias_same`] is on under either arm (as last seen): then the
/// blocks' tags ([`tag`]), the guards' reasons and [`SAME_NOTES`] are kept
/// with counting off too. An atomic only: the guards' fault handler asks.
static SAME_KEPT: AtomicBool = AtomicBool::new(false);

/// Whether the reasons of the guards' notes are found: [`on`], or
/// [`alias_same`] on under either arm.
pub(crate) fn reasons() -> bool {
    SAME_KEPT.load(Relaxed) || on()
}

/// Whether a take of a page a copy held before and whose latest write note
/// was [`G_ALIAS_FAULT`] for the whole page compares title memory with the
/// copy, 4 KiB at a time, and takes the pieces that differ only
/// (`VICTORY_ALIAS_SAME`, through `crate::flip::Pair`: 1; 2 takes every piece
/// as with 0 and counts what 1 would leave, and checks that those were the
/// same; 0, the default: the page whole, as before). `Shadow::take_alias`.
///
/// A write of the title's through a view no copy holds (215 a frame in a
/// quiet scene) opens the page's other views, and their copies took the
/// whole page again: 13.8 MB a frame, 3.07 ms of take time, 95% of the
/// pages with no differing 4 KiB piece.
pub(crate) fn alias_same() -> u8 {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_ALIAS_SAME");
    static EITHER: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let either = *EITHER.get_or_init(|| {
        let either = MODE.either(|v| matches!(v, "1" | "2"));
        SAME_KEPT.store(either, Relaxed);
        either
    });
    if !either {
        return 0;
    }
    match MODE.get() {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// Page -> `page + 1` while its latest write note is [`G_ALIAS_FAULT`] for
/// the whole page ([`SMALL`] slots: a page whose slot another took is taken
/// whole, as before).
static SAME_NOTES: [AtomicU64; SMALL] = [const { AtomicU64::new(0) }; SMALL];

/// `page`'s latest write note is made, with reason `why`, `whole` or by parts.
pub(crate) fn same_note(page: usize, whole: bool, why: u8) {
    let s = &SAME_NOTES[small(page)];
    let key = page as u64 + 1;
    if whole && why == G_ALIAS_FAULT {
        s.store(key, Relaxed);
    } else {
        let _ = s.compare_exchange(key, 0, Relaxed, Relaxed);
    }
}

/// Whether `page`'s latest write note is [`G_ALIAS_FAULT`] for the whole
/// page, as far as [`SAME_NOTES`] knows.
pub(crate) fn alias_noted(page: usize) -> bool {
    SAME_NOTES[small(page)].load(Relaxed) == page as u64 + 1
}

/// [`alias_same`]'s takes since the last line: pages compared, 4 KiB pieces
/// compared, those taken (mode 2: those 1 would take), bytes left (2: that 1
/// would leave), ns of the compare and take, bytes of the pieces 1 would
/// leave that were not what the take put there (2 only), and pages taken
/// whole as before as they are of a copy in the card's memory that shaders
/// were declared to write.
static SAME: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// Counted by `Shadow::take_alias` (with [`on`] only).
pub(crate) fn same_took(pages: u64, pieces: u64, taken: u64, left: u64, ns: u64, mismatched: u64) {
    for (s, n) in SAME.iter().zip([pages, pieces, taken, left, ns, mismatched]) {
        s.fetch_add(n, Relaxed);
    }
}

/// `pages` guard-alias-fault pages taken whole: a copy in the card's memory
/// that shaders were declared to write (with [`on`] only).
pub(crate) fn same_whole(pages: u64) {
    SAME[6].fetch_add(pages, Relaxed);
}

/// Why a take of pages whose latest note, as counted, is guard-alias-fault
/// did not go through [`alias_same`]'s compare: the copy did not hold them
/// before; a window in card memory the CPU maps; `VICTORY_UPCOPY_CHECK`; a
/// copy whose card's side takes changed dwords only (`changes_only`, or
/// `VICTORY_SEND_CHANGED`); [`alias_noted`] said no at the take; the switch is
/// 0 under the arm in force.
pub(crate) const MISS_UNKNOWN: usize = 0;
pub(crate) const MISS_MAPPED: usize = 1;
pub(crate) const MISS_UPCHECK: usize = 2;
pub(crate) const MISS_DWORDS: usize = 3;
pub(crate) const MISS_UNNOTED: usize = 4;
pub(crate) const MISS_OFF: usize = 5;
static MISSED: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// `pages` such pages missed the compare for `why` (`MISS_*`; with [`on`] only).
pub(crate) fn same_missed(why: usize, pages: u64) {
    MISSED[why].fetch_add(pages, Relaxed);
}

/// Of pages `[first, last)`: those whose latest note, as counted (counting
/// only), is guard-alias-fault for the whole page.
pub(crate) fn counted_alias(first: usize, last: usize) -> u64 {
    let notes = NOTES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(notes) = notes.as_ref() else {
        return 0;
    };
    (first..last).filter(|p| notes.get(p).is_some_and(|n| n.2 && n.3 == G_ALIAS_FAULT)).count() as u64
}

const TABLE: usize = 1 << 20;

fn slot(block: usize) -> usize {
    ((block as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - TABLE.trailing_zeros())) as usize
}

/// 64 KiB block -> its last tag: `(block + 1) << 8 | tag`; another block in
/// the slot since: none known.
static TAGS: [AtomicU64; TABLE] = [const { AtomicU64::new(0) }; TABLE];

/// What last changed `block`'s guard: a reason (`G_*`) or `T_*`. Atomics only
/// (the fault handler tags).
pub(crate) fn tag(block: usize, what: u8) {
    if tagging() || SAME_KEPT.load(Relaxed) {
        TAGS[slot(block)].store(((block as u64 + 1) << 8) | u64::from(what), Relaxed);
    }
}

/// [`tag`] of each of `blocks`.
pub(crate) fn tag_all(blocks: impl IntoIterator<Item = usize>, what: u8) {
    if tagging() || SAME_KEPT.load(Relaxed) {
        blocks.into_iter().for_each(|block| tag(block, what));
    }
}

/// `block`'s last tag, if its slot still holds it.
pub(crate) fn tag_of(block: usize) -> Option<u8> {
    let e = TAGS[slot(block)].load(Relaxed);
    (e >> 8 == block as u64 + 1).then_some(e as u8)
}

/// 64 KiB block -> the 4 KiB parts our own writes put bytes into since the
/// kernel last named them: `(block + 1) << 24 | parts << 8 | reason`.
static OUR_WRITES: [AtomicU64; TABLE] = [const { AtomicU64::new(0) }; TABLE];

/// We are about to write (or wrote) title memory `[at, at + len)`, as
/// `reason` (`K_*`).
pub(crate) fn ours(at: usize, len: usize, reason: u8) {
    if !tagging() || len == 0 {
        return;
    }
    let end = at.saturating_add(len);
    for block in at / PAGE..end.div_ceil(PAGE) {
        let (a, b) = ((block * PAGE).max(at) - block * PAGE, (((block + 1) * PAGE).min(end) - 1) - block * PAGE);
        let parts = ((u32::MAX << (a / PIECE)) & (u32::MAX >> (31 - b / PIECE))) as u64 & 0xffff;
        let s = &OUR_WRITES[slot(block)];
        let key = block as u64 + 1;
        let _ = s.fetch_update(Relaxed, Relaxed, |e| {
            let had = if e >> 24 == key { (e >> 8) & 0xffff } else { 0 };
            Some(key << 24 | (had | parts) << 8 | u64::from(reason))
        });
    }
}

/// Why the kernel named `parts` of `block` written: whose marks of [`ours`]
/// cover them (all: theirs; some: mixed; none: the title's). The marks of
/// those parts go.
pub(crate) fn ours_take(block: usize, parts: u16) -> u8 {
    let s = &OUR_WRITES[slot(block)];
    let key = block as u64 + 1;
    let e = s.load(Relaxed);
    if e >> 24 != key {
        return K_TITLE;
    }
    let had = ((e >> 8) & 0xffff) as u16;
    let _ = s.fetch_update(Relaxed, Relaxed, |e| {
        if e >> 24 != key {
            return None;
        }
        let left = ((e >> 8) & 0xffff) as u16 & !parts;
        Some(if left == 0 { 0 } else { key << 24 | u64::from(left) << 8 | (e & 0xff) })
    });
    match had & parts {
        0 => K_TITLE,
        both if both == parts => e as u8,
        _ => K_MIXED,
    }
}

/// 64 KiB page number -> (source, caller, the note was the whole page, why).
static NOTES: Mutex<Option<HashMap<usize, (u8, u8, bool, u8)>>> = Mutex::new(None);

/// `page` was noted written by this thread's source, `whole` or by parts.
pub(crate) fn noted(page: usize, whole: bool) {
    let why = WHY.get();
    if SAME_KEPT.load(Relaxed) {
        same_note(page, whole, why);
    }
    if !on() {
        return;
    }
    let (source, who) = SOURCE.get();
    NOTES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(page, (source, who, whole, why));
}

/// By source (and by caller of `wrote`): re-taken bytes, those compared,
/// those compared that differ.
static CAUSE: [[AtomicU64; 3]; 7] = [const { [const { AtomicU64::new(0) }; 3] }; 7];
static WHO: [[AtomicU64; 3]; 5] = [const { [const { AtomicU64::new(0) }; 3] }; 5];
/// Re-taken bytes of pages whose latest note was whole, narrowed.
static WHOLE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// By the reason of the page's latest note: re-taken bytes, those compared,
/// those compared that differ.
static BY_WHY: [[AtomicU64; 3]; WHYS.len()] = [const { [const { AtomicU64::new(0) }; 3] }; WHYS.len()];
/// By other-view reason ([`ALIASES`]): 64 KiB page takes, those compared,
/// those compared with no differing piece.
static ALIAS_BLOCKS: [[AtomicU64; 3]; ALIASES.len()] = [const { [const { AtomicU64::new(0) }; 3] }; ALIASES.len()];

/// The `takes alias detail` line. Smaller tables, keyed as [`TAGS`] (a slot
/// taken by another block forgets).
const SMALL: usize = 1 << 16;

fn small(block: usize) -> usize {
    slot(block) & (SMALL - 1)
}

/// Other view's block -> the block whose fault last tagged it: `(other + 1)
/// << 32 | faulting` (block numbers of 47-bit addresses fit in 32 bits).
static FAULTER: [AtomicU64; SMALL] = [const { AtomicU64::new(0) }; SMALL];
/// Faulting block -> its last fault tagged other views (`block + 1`) or none
/// (0 in the slot, or another block).
static FAULT_ALIASED: [AtomicU64; SMALL] = [const { AtomicU64::new(0) }; SMALL];
/// Pages a copy took while counting: `page + 1`.
static SEEN: [AtomicU64; TABLE] = [const { AtomicU64::new(0) }; TABLE];
/// Guard faults, those that tagged another view, the views tagged so, the
/// most one fault tagged.
static FAULTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// guard-fault re-takes by [the fault tagged other views, not]: bytes,
/// compared, compared that differ.
static FAULT_SPLIT: [[AtomicU64; 3]; 2] = [const { [const { AtomicU64::new(0) }; 3] }; 2];
/// guard-alias-fault block takes: the faulting block known, of those taken by
/// a copy while counting.
static FAULTER_SEEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// By reason (and last: never taken before): ns of the take calls, split by
/// their bytes.
static TAKE_NS: [AtomicU64; WHYS.len() + 1] = [const { AtomicU64::new(0) }; WHYS.len() + 1];
/// By the reason of the next compared take of a page a copy took for another
/// view's reason: those takes, those with a differing piece.
static NEXT: [[AtomicU64; 2]; WHYS.len()] = [const { [const { AtomicU64::new(0) }; 2] }; WHYS.len()];
/// (copy, page) taken for another view's reason and compared, waiting for its
/// next compared take.
static FOLLOW: Mutex<Option<std::collections::HashSet<(u64, usize)>>> = Mutex::new(None);

thread_local! {
    /// This thread's last [`taken`] bytes by reason, for [`took`].
    static TAKING: std::cell::RefCell<[u64; WHYS.len() + 1]> = const { std::cell::RefCell::new([0; WHYS.len() + 1]) };
}

/// A fault opened `block` and tagged `others` other views' blocks. Atomics
/// only (the fault handler).
pub(crate) fn fault_tagged(block: usize, others: u64) {
    if !tagging() {
        return;
    }
    FAULTS[0].fetch_add(1, Relaxed);
    FAULT_ALIASED[small(block)].store(if others == 0 { 0 } else { block as u64 + 1 }, Relaxed);
    if others != 0 {
        FAULTS[1].fetch_add(1, Relaxed);
        FAULTS[2].fetch_add(others, Relaxed);
        FAULTS[3].fetch_max(others, Relaxed);
    }
}

/// A fault of `faulting` tagged `other`.
pub(crate) fn faulted_from(other: usize, faulting: usize) {
    if tagging() {
        FAULTER[small(other)].store(((other as u64 + 1) << 32) | (faulting as u64 & 0xffff_ffff), Relaxed);
    }
}

/// The faulting block of `other`'s last tag by a fault, if its slot holds it.
fn faulter_of(other: usize) -> Option<usize> {
    let e = FAULTER[small(other)].load(Relaxed);
    (e >> 32 == other as u64 + 1).then_some((e & 0xffff_ffff) as usize)
}

/// Copy `id` compared its take of `page`, for another view's reason
/// (`alias`) or not: whether this follows such a take (its next).
fn follow(id: u64, page: usize, alias: bool) -> bool {
    let mut follow = FOLLOW.lock().unwrap_or_else(|e| e.into_inner());
    let set = follow.get_or_insert_with(Default::default);
    let next = set.remove(&(id, page));
    if alias {
        if set.len() >= SMALL {
            set.clear();
        }
        set.insert((id, page));
    }
    next
}

/// The take calls after the last [`taken`] of this thread lasted `ns` (wall).
pub(crate) fn took(ns: u64) {
    TAKING.with_borrow_mut(|by| {
        let all: u64 = by.iter().sum();
        if all != 0 {
            for (r, n) in by.iter().enumerate().filter(|(_, n)| **n != 0) {
                TAKE_NS[r].fetch_add((u128::from(ns) * u128::from(*n) / u128::from(all)) as u64, Relaxed);
            }
        }
        *by = [0; WHYS.len() + 1];
    });
}

/// Since the last line, by [heap, other]: bytes taken, never taken before,
/// taken before and written since, of those sampled, of the sampled those in
/// pieces that differ.
static BYTES: [[AtomicU64; 2]; 5] = [const { [const { AtomicU64::new(0) }; 2] }; 5];
const TAKEN: usize = 0;
const NEW: usize = 1;
const AGAIN: usize = 2;
const SAMPLED: usize = 3;
const DIFFER: usize = 4;
static PATH: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// Copy id -> (bytes taken, title start, length).
static COPIES: Mutex<Option<HashMap<u64, (u64, usize, usize)>>> = Mutex::new(None);

fn sampled(page: usize) -> bool {
    page.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 60 == 0
}

/// A copy (`id`, title range `start..start + len`, mapped at `data`) is about
/// to take `runs` (from, to, known).
pub(crate) fn taken(id: u64, start: usize, len: usize, data: *const u8, runs: &[(usize, usize, bool)]) {
    if !on() {
        return;
    }
    TAGGING.store(true, Relaxed);
    thread_local! {
        static TITLE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let k = usize::from(len < HEAP);
    let path = usize::from(CALLER.get()).min(CALLERS.len() - 1);
    let mut all = 0;
    TAKING.with_borrow_mut(|by| *by = [0; WHYS.len() + 1]);
    for &(from, to, known) in runs {
        let n = to - from;
        all += n;
        BYTES[if known { AGAIN } else { NEW }][k].fetch_add(n as u64, Relaxed);
        for page in from / PAGE..to.div_ceil(PAGE) {
            SEEN[slot(page)].store(page as u64 + 1, Relaxed);
        }
        if !known {
            TAKING.with_borrow_mut(|by| by[WHYS.len()] += n as u64);
            continue;
        }
        for page in from / PAGE..to.div_ceil(PAGE) {
            let (a, b) = ((page * PAGE).max(from), ((page + 1) * PAGE).min(to));
            let (src, who, whole, why) = match NOTES.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|n| n.get(&page)) {
                Some(&(s, w, whole, why)) => {
                    (usize::from(s).min(S_NONE - 1), usize::from(w).min(WHOS.len() - 1), whole, usize::from(why).min(WHYS.len() - 1))
                }
                None => (S_NONE, 0, false, 0),
            };
            crate::trace::take(id, start, data, page, (a, b), src as u8, whole, why as u8);
            let n = (b - a) as u64;
            CAUSE[src][0].fetch_add(n, Relaxed);
            BY_WHY[why][0].fetch_add(n, Relaxed);
            WHOLE[usize::from(!whole)].fetch_add(n, Relaxed);
            let alias = ALIASES.iter().position(|&r| usize::from(r) == why);
            if let Some(i) = alias {
                ALIAS_BLOCKS[i][0].fetch_add(1, Relaxed);
            }
            TAKING.with_borrow_mut(|by| by[why] += n);
            let fault_aliased = usize::from(FAULT_ALIASED[small(page)].load(Relaxed) != page as u64 + 1);
            if why == usize::from(G_FAULT) {
                FAULT_SPLIT[fault_aliased][0].fetch_add(n, Relaxed);
            }
            if why == usize::from(G_ALIAS_FAULT)
                && let Some(faulting) = faulter_of(page)
            {
                FAULTER_SEEN[0].fetch_add(1, Relaxed);
                FAULTER_SEEN[1].fetch_add(u64::from(SEEN[slot(faulting)].load(Relaxed) == faulting as u64 + 1), Relaxed);
            }
            if src == usize::from(S_WROTE) {
                WHO[who][0].fetch_add(n, Relaxed);
            }
            let why_on = crate::copywhy::seen();
            let faulter = match why as u8 {
                G_FAULT => Some(page),
                G_ALIAS_FAULT => faulter_of(page),
                _ => None,
            };
            if !sampled(page) {
                if why_on {
                    crate::copywhy::taken(page, (a, b), k == 0, why as u8, src as u8, faulter, None);
                }
                continue;
            }
            TITLE.with_borrow_mut(|title| {
                title.resize(b - a, 0);
                if !crate::host::read_into(a as *const u8, title) {
                    if why_on {
                        crate::copywhy::taken(page, (a, b), k == 0, why as u8, src as u8, faulter, None);
                    }
                    return;
                }
                // SAFETY: inside the copy's mapping (`from`, `to` lie in the
                // buffer); counting only, a racing write only blurs a figure.
                let held = unsafe { std::slice::from_raw_parts(data.add(a - start), b - a) };
                let (mut differ, mut changed) = (0, 0);
                for (t, h) in title.chunks(PIECE).zip(held.chunks(PIECE)) {
                    if t != h {
                        differ += t.len();
                        if why_on {
                            changed += t.iter().zip(h).filter(|(t, h)| t != h).count();
                        }
                    }
                }
                if why_on {
                    crate::copywhy::taken(page, (a, b), k == 0, why as u8, src as u8, faulter, Some((differ, changed)));
                }
                BYTES[SAMPLED][k].fetch_add((b - a) as u64, Relaxed);
                BYTES[DIFFER][k].fetch_add(differ as u64, Relaxed);
                CAUSE[src][1].fetch_add((b - a) as u64, Relaxed);
                CAUSE[src][2].fetch_add(differ as u64, Relaxed);
                BY_WHY[why][1].fetch_add((b - a) as u64, Relaxed);
                BY_WHY[why][2].fetch_add(differ as u64, Relaxed);
                if let Some(i) = alias {
                    ALIAS_BLOCKS[i][1].fetch_add(1, Relaxed);
                    ALIAS_BLOCKS[i][2].fetch_add(u64::from(differ == 0), Relaxed);
                }
                if why == usize::from(G_FAULT) {
                    FAULT_SPLIT[fault_aliased][1].fetch_add((b - a) as u64, Relaxed);
                    FAULT_SPLIT[fault_aliased][2].fetch_add(differ as u64, Relaxed);
                }
                if follow(id, page, alias.is_some()) {
                    NEXT[why][0].fetch_add(1, Relaxed);
                    NEXT[why][1].fetch_add(u64::from(differ != 0), Relaxed);
                }
                if src == usize::from(S_WROTE) {
                    WHO[who][1].fetch_add((b - a) as u64, Relaxed);
                    WHO[who][2].fetch_add(differ as u64, Relaxed);
                }
            });
        }
    }
    BYTES[TAKEN][k].fetch_add(all as u64, Relaxed);
    PATH[path].fetch_add(all as u64, Relaxed);
    let mut copies = COPIES.lock().unwrap_or_else(|e| e.into_inner());
    copies.get_or_insert_with(HashMap::new).entry(id).or_insert((0, start, len)).0 += all as u64;
}

/// The line, once a second.
pub(crate) fn line(frames: f64) {
    crate::trace::flush();
    // (Sets [`SAME_KEPT`] before any take asks.)
    alias_same();
    TAGGING.store(on(), Relaxed);
    if !on() {
        return;
    }
    let b: Vec<[u64; 2]> = BYTES.iter().map(|p| [p[0].swap(0, Relaxed), p[1].swap(0, Relaxed)]).collect();
    let paths: Vec<u64> = PATH.iter().map(|a| a.swap(0, Relaxed)).collect();
    let copies = COPIES.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    if b[TAKEN][0] + b[TAKEN][1] == 0 {
        return;
    }
    let mb = |n: u64| n as f64 / frames / (1 << 20) as f64;
    let sc = |n: u64| mb(n * SAMPLE as u64);
    let mut top: Vec<_> = copies.into_iter().collect();
    top.sort_unstable_by_key(|c| std::cmp::Reverse(c.1.0));
    let top: Vec<String> = top
        .iter()
        .take(4)
        .map(|(id, (n, start, len))| format!("#{id} {:#x}+{:.1}MB {:.1}MB", start, *len as f64 / (1 << 20) as f64, mb(*n)))
        .collect();
    let way: Vec<String> = CALLERS.iter().zip(&paths).map(|(n, p)| format!("{n} {:.1}", mb(*p))).collect();
    tracing::info!(
        "takes per frame (VICTORY_TAKE_COUNT=1; MB; heap = copies of {} MB or more; re-taken compared 1 page in {SAMPLE} in 4 KiB pieces, \
         scaled): taken heap {:.1} other {:.1}; never taken before heap {:.1} other {:.1}; re-taken heap {:.1} other {:.1}; of re-taken \
         differing heap {:.1} other {:.1} (compared {:.1} / {:.1}); by path: {}; top copies (id start+len taken): {}",
        HEAP >> 20,
        mb(b[TAKEN][0]),
        mb(b[TAKEN][1]),
        mb(b[NEW][0]),
        mb(b[NEW][1]),
        mb(b[AGAIN][0]),
        mb(b[AGAIN][1]),
        sc(b[DIFFER][0]),
        sc(b[DIFFER][1]),
        sc(b[SAMPLED][0]),
        sc(b[SAMPLED][1]),
        way.join(", "),
        top.join("; "),
    );
}

/// The second line: why the re-taken pages were noted written.
pub(crate) fn cause_line(frames: f64) {
    if !on() {
        return;
    }
    let mb = |n: u64| n as f64 / frames / (1 << 20) as f64;
    let sc = |n: u64| mb(n * SAMPLE as u64);
    let cut = |name: &str, a: [u64; 3]| format!("{name} {:.1} (differing {:.1}, compared {:.1})", mb(a[0]), sc(a[2]), sc(a[1]));
    let by: Vec<[u64; 3]> = CAUSE.iter().map(|c| [0, 1, 2].map(|i| c[i].swap(0, Relaxed))).collect();
    let who: Vec<[u64; 3]> = WHO.iter().map(|c| [0, 1, 2].map(|i| c[i].swap(0, Relaxed))).collect();
    let whole = [WHOLE[0].swap(0, Relaxed), WHOLE[1].swap(0, Relaxed)];
    let whys: Vec<[u64; 3]> = BY_WHY.iter().map(|c| [0, 1, 2].map(|i| c[i].swap(0, Relaxed))).collect();
    if by.iter().all(|a| a[0] == 0) {
        return;
    }
    let ours = OURS.iter().fold([0; 3], |s, &r| [0, 1, 2].map(|i| s[i] + whys[usize::from(r)][i]));
    let blocks: Vec<[u64; 3]> = ALIAS_BLOCKS.iter().map(|c| [0, 1, 2].map(|i| c[i].swap(0, Relaxed))).collect();
    let per = |n: u64| n as f64 / frames;
    let named: Vec<String> = (0..WHYS.len())
        .map(|r| match ALIASES.iter().position(|&a| usize::from(a) == r) {
            Some(i) => format!(
                "{} [blocks taken {:.0}, compared {:.0}, none differing {:.0}]",
                cut(WHYS[r], whys[r]),
                per(blocks[i][0]),
                per(blocks[i][1] * SAMPLE as u64),
                per(blocks[i][2] * SAMPLE as u64),
            ),
            None => cut(WHYS[r], whys[r]),
        })
        .collect();
    tracing::info!(
        "takes by reason per frame (VICTORY_TAKE_COUNT=1; MB re-taken by why the page's latest write note was made, differing = compared \
         1 page in {SAMPLE} in 4 KiB pieces, scaled; alias reasons add 64 KiB page takes per frame, compared and of those with no \
         differing piece scaled): {}; ours {}",
        named.join(", "),
        cut("total", ours),
    );
    let by: Vec<String> = SOURCES.iter().zip(&by).map(|(n, a)| cut(n, *a)).collect();
    let who: Vec<String> = WHOS.iter().zip(&who).map(|(n, a)| cut(n, *a)).collect();
    tracing::info!(
        "takes by cause per frame (VICTORY_TAKE_COUNT=1; MB re-taken by the source of the page's latest write note, differing = compared          1 page in {SAMPLE} in 4 KiB pieces, scaled): {}; of wrote by caller: {}; re-taken from pages whose latest note was whole {:.1}          narrowed to parts {:.1}",
        by.join(", "),
        who.join(", "),
        mb(whole[0]),
        mb(whole[1]),
    );
    detail_line(frames);
}

/// The third line: the other views' takes in detail.
fn detail_line(frames: f64) {
    let mb = |n: u64| n as f64 / frames / (1 << 20) as f64;
    let sc = |n: u64| mb(n * SAMPLE as u64);
    let per = |n: u64| n as f64 / frames;
    let ns: Vec<u64> = TAKE_NS.iter().map(|a| a.swap(0, Relaxed)).collect();
    let faults = FAULTS.each_ref().map(|a| a.swap(0, Relaxed));
    let split = FAULT_SPLIT.each_ref().map(|c| [0, 1, 2].map(|i| c[i].swap(0, Relaxed)));
    let seen = FAULTER_SEEN.each_ref().map(|a| a.swap(0, Relaxed));
    let next: Vec<[u64; 2]> = NEXT.iter().map(|c| [c[0].swap(0, Relaxed), c[1].swap(0, Relaxed)]).collect();
    let us = |r: u8| format!("{} {:.0}", WHYS[usize::from(r)], ns[usize::from(r)] as f64 / frames / 1000.0);
    let time: Vec<String> = [G_FAULT, G_REST, G_COVER].iter().chain(&ALIASES).map(|&r| us(r)).collect();
    let next: Vec<String> = next
        .iter()
        .enumerate()
        .filter(|(_, n)| n[0] != 0)
        .map(|(r, n)| format!("{} {:.0} (differing {:.0})", WHYS[r], per(n[0] * SAMPLE as u64), per(n[1] * SAMPLE as u64)))
        .collect();
    let cut = |a: [u64; 3]| format!("{:.1} (differing {:.1}, compared {:.1})", mb(a[0]), sc(a[2]), sc(a[1]));
    tracing::info!(
        "takes alias detail per frame (VICTORY_TAKE_COUNT=1): take time in us per frame (wall time of each copy's take call, its helper \
         threads not summed, the compare excluded, split over the call's bytes by reason): {}, never taken before {:.0}; guard faults {:.1} \
         a frame, {:.1} of them tagged another view's block, blocks tagged per such fault mean {:.2} max {} (max over the second); \
         guard-fault MB re-taken (differing = compared 1 page in {SAMPLE} in 4 KiB pieces, scaled) of blocks whose last fault tagged \
         another view {} / tagged none {}; guard-alias-fault block takes with the faulting block known {:.0}, of those the faulting block \
         taken by some copy while counting {:.0} (slot tables: a block whose slot another took is not known); next compared take by the \
         same copy of a page taken for another view's reason, by the next take's reason (pages a frame, sampled 1 in {SAMPLE}, scaled; \
         differing = any 4 KiB piece differs): {}",
        time.join(", "),
        ns[WHYS.len()] as f64 / frames / 1000.0,
        per(faults[0]),
        per(faults[1]),
        if faults[1] == 0 { 0.0 } else { faults[2] as f64 / faults[1] as f64 },
        faults[3],
        cut(split[0]),
        cut(split[1]),
        per(seen[0]),
        per(seen[1]),
        if next.is_empty() { "none".to_owned() } else { next.join(", ") },
    );
    let same = SAME.each_ref().map(|a| a.swap(0, Relaxed));
    let missed = MISSED.each_ref().map(|a| a.swap(0, Relaxed));
    tracing::info!(
        "takes alias same per frame (VICTORY_TAKE_COUNT=1; VICTORY_ALIAS_SAME={} now: 1 takes only the differing 4 KiB pieces of pages \
         whose latest note is guard-alias-fault, 2 takes all and checks): pages compared {:.1}, 4 KiB pieces compared {:.0}, pieces \
         taken {:.0} (2: that 1 would take), MB left {:.2} (2: that 1 would leave), compare and take {:.0} us (wall, summed over threads); \
         bytes 1 would leave that the take changed {} since the last line (2 only, must be 0); pages taken whole as of a card copy shaders \
         write {:.1}; guard-alias-fault pages (latest note as counted) not compared, pages a frame: not held before {:.1}, window \
         mapped on the card {:.1}, VICTORY_UPCOPY_CHECK {:.1}, card side takes changed dwords only {:.1}, not alias-noted at the take \
         {:.1}, switch 0 under this arm {:.1}",
        alias_same(),
        per(same[0]),
        per(same[1]),
        per(same[2]),
        mb(same[3]),
        same[4] as f64 / frames / 1000.0,
        same[5],
        per(same[6]),
        per(missed[MISS_UNKNOWN]),
        per(missed[MISS_MAPPED]),
        per(missed[MISS_UPCHECK]),
        per(missed[MISS_DWORDS]),
        per(missed[MISS_UNNOTED]),
        per(missed[MISS_OFF]),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn our_writes_name_the_parts_they_cover() {
        TAGGING.store(true, Relaxed);
        let block = 0x7123_4567usize;
        let at = block * PAGE;
        // Parts 1 and 2 (the last byte of 1, the first of 2), then part 15.
        ours(at + 2 * PIECE - 1, 2, K_LANDING);
        ours(at + 15 * PIECE + 100, 1, K_LANDING);
        assert_eq!(ours_take(block, 0b110), K_LANDING);
        // Those went; part 15 is left.
        assert_eq!(ours_take(block, 0b110), K_TITLE);
        assert_eq!(ours_take(block, 1 << 15 | 1), K_MIXED);
        assert_eq!(ours_take(block, 1 << 15), K_TITLE);
        // A write over two blocks marks the end of one and the start of the next.
        ours(at + PAGE - 10, 20, K_WROTE);
        assert_eq!(ours_take(block, 1 << 15), K_WROTE);
        assert_eq!(ours_take(block + 1, 1), K_WROTE);
        tag(block, G_FAULT);
        assert_eq!(tag_of(block), Some(G_FAULT));
        assert_eq!(tag_of(block + 1), None);
    }

    #[test]
    fn alias_detail_follows_faults_and_takes() {
        TAGGING.store(true, Relaxed);
        let (a, b) = (0x7234_5678usize, 0x7234_9999usize);
        faulted_from(b, a);
        assert_eq!(faulter_of(b), Some(a));
        assert_eq!(faulter_of(a), None);
        fault_tagged(a, 3);
        assert_eq!(FAULT_ALIASED[small(a)].load(Relaxed), a as u64 + 1);
        fault_tagged(a, 0);
        assert_eq!(FAULT_ALIASED[small(a)].load(Relaxed), 0);
        // The take's time goes by bytes, once.
        TAKE_NS.iter().for_each(|n| n.store(0, Relaxed));
        TAKING.with_borrow_mut(|by| {
            by[usize::from(G_FAULT)] = 3;
            by[WHYS.len()] = 1;
        });
        took(400);
        took(400);
        assert_eq!(TAKE_NS[usize::from(G_FAULT)].load(Relaxed), 300);
        assert_eq!(TAKE_NS[WHYS.len()].load(Relaxed), 100);
        // The next take of the same copy's page after an alias take, only.
        assert!(!follow(9, 5, true));
        assert!(!follow(8, 5, false));
        assert!(follow(9, 5, false));
        assert!(!follow(9, 5, false));
    }

    #[test]
    fn alias_same_knows_the_latest_note_only() {
        let page = 0x7345_6789usize;
        same_note(page, true, G_ALIAS_FAULT);
        assert!(alias_noted(page));
        assert!(!alias_noted(page + 1));
        // A later note of another reason, or by parts, forgets it.
        same_note(page, true, G_FAULT);
        assert!(!alias_noted(page));
        same_note(page, true, G_ALIAS_FAULT);
        same_note(page, false, G_ALIAS_FAULT);
        assert!(!alias_noted(page));
        // Another page's note leaves the slot's page as it is.
        let other = (page..).skip(1).find(|&p| small(p) == small(page)).unwrap_or(page);
        assert_ne!(other, page);
        same_note(page, true, G_ALIAS_FAULT);
        same_note(other, true, G_ALIAS);
        assert!(alias_noted(page));
        // ...and one that takes the slot forgets it: taken whole, as before.
        same_note(other, true, G_ALIAS_FAULT);
        assert!(!alias_noted(page));
        assert!(alias_noted(other));
    }

    #[test]
    fn other_views_are_split_by_opener() {
        assert_eq!(alias_by(G_FAULT), G_ALIAS_FAULT);
        assert_eq!(alias_by(G_LANDING), G_ALIAS_LANDING);
        assert_eq!(alias_by(G_MAPPING), G_ALIAS_MAPPING);
        for why in [G_OURS, G_FILE, G_PAGES, G_CLAIM, 0] {
            assert_eq!(alias_by(why), G_ALIAS_OURS);
        }
        // Appended: the trace's numbers before stay.
        assert_eq!(WHYS[usize::from(G_ALIAS)], "guard-alias");
        assert_eq!(WHYS[usize::from(K_MIXED)], "kernel-mixed");
        assert_eq!(WHYS[usize::from(G_ALIAS_FAULT)], "guard-alias-fault");
        assert_eq!(WHYS[usize::from(G_ALIAS_LANDING)], "guard-alias-landing");
        assert_eq!(WHYS[usize::from(G_ALIAS_MAPPING)], "guard-alias-mapping");
        assert_eq!(WHYS[usize::from(G_ALIAS_OURS)], "guard-alias-ours");
        // Below the tags that are no reason.
        assert!(WHYS.len() <= usize::from(T_GUARDED));
    }
}
