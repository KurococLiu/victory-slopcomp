//! The submitting thread's waits for landings because preparing a
//! submission reads title memory that flights in the air may write
//! (`WHY_READ`, "waiting for landings: title memory read"), and a switch to
//! skip the waits for reads of memory no landing wrote lately.
//!
//! Census (`VICTORY_FENCE_PATH=1`, or the switch set; counting only, a
//! `read waits per frame` line a second): per wait, its time, the kind of
//! the first step that stopped it (a buffer copy's source or destination, a
//! fill of upload memory, a texture, a movie plane, a copy at its place,
//! what such a copy writes or a copy on the card), the bytes and 4 KiB pages
//! of all the steps that stop it, the size of the declared write range the
//! first one lies in, the flights in the air and how many of them declare a
//! range those reads touch, and the reads whose pages got no landing in the
//! last [`LATELY`] frames (`crate::watch::landed_lately`).
//!
//! `VICTORY_READ_UNLANDED` (`crate::flip::Pair`, read at every submission;
//! default 0): 1 = a copy, fill, texture or movie-plane read that a flight
//! in the air declares it may write goes on without waiting when none of
//! its pages got a landing in the last [`LATELY`] frames; 2 = verify: it
//! waits as before, and the bytes of the reads 1 would let go on (up to
//! [`HASHED`] a wait) are hashed before and after the wait: `changed` (a
//! landing wrote them meanwhile: 1 would have read them stale) must be 0.
//! 3 = as 1, and a fill of upload memory never stops the submission up front:
//! each fill a flight in the air may write waits on its own, where it is
//! done ([`fill_waits`], in the lists' steps), until no flight in the air
//! declares a write its bytes lie in, unless its pages got no landing in
//! [`LATELY`] frames (then it goes on, as with 1). What else the submission
//! does before its fills (card steps, the sweep, asking, refreshes) no longer
//! waits for the few fills of landed pages. Nothing more is skipped than
//! with 1: flip `2|3` to verify it (2 hashes the reads 1 and 3 let through).
//! 4 = as 1 with the window the whole run: a read goes on only if its pages
//! never got a landing.
//!
//! The verify (2) tells a changed read's cause: a landing put shader writes
//! into its bytes during the wait (`watch::landing`, `watch::landed_beside`,
//! texture and buffer read-backs and bottom-of-pipe writes tell
//! [`landed_into`] while a verify wait is under way): a stale read 1 would
//! have let through; or nothing of ours landed there (the title's own CPU
//! write meanwhile). And of those a landing changed,
//! the ones whose pages had never got a landing before (4 lets those through
//! too).
//!
//! What can go wrong with 1: a shader write into memory none landed in for
//! [`LATELY`] frames, read before it lands (the verify counts it, or the
//! title's own write meanwhile, which errs on the side of a count).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use super::{HostList, Late, Step, line, place, touches};

/// Frames without a landing in a page for its read to go on (mode 1).
const LATELY: u64 = 600;
/// Bytes hashed at most per wait (mode 2).
const HASHED: usize = 4 << 20;

static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_READ_UNLANDED");

fn mode() -> u8 {
    match MODE.get() {
        Some("1") => 1,
        Some("2") => 2,
        Some("3") if super::relay_exact() => 3,
        Some("3") => 1,
        Some("4") => 4,
        _ => 0,
    }
}

fn counting() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::fencepath::on() || MODE.either(|v| matches!(v, "1" | "2" | "3" | "4"));
        if on {
            static REPORT: Once = Once::new();
            REPORT.call_once(|| {
                let _ = std::thread::Builder::new().name("victory-read-waits".into()).spawn(report);
            });
        }
        on
    })
}

fn unlanded(at: usize, len: usize) -> bool {
    let frames = if mode() == 4 { crate::frame::current() } else { LATELY };
    !crate::watch::landed_lately(at, len, frames)
}

/// Whether no landing ever went into the pages of `[at, at + len)`.
fn never_landed(at: usize, len: usize) -> bool {
    !crate::watch::landed_lately(at, len, crate::frame::current())
}

/// While a verify wait is under way: the ranges it hashed (in order of
/// address) and whether a landing went into each meanwhile.
static WATCHING: AtomicBool = AtomicBool::new(false);
static WATCHED: Mutex<Vec<(usize, usize, bool)>> = Mutex::new(Vec::new());

/// What shaders wrote goes into title memory at `[at, at + len)`.
pub(crate) fn landed_into(at: usize, len: usize) {
    if !WATCHING.load(Relaxed) {
        return;
    }
    let mut w = WATCHED.lock().unwrap_or_else(|e| e.into_inner());
    let end = at.saturating_add(len);
    // Ranges start in order; a range that starts at or after `end` cannot touch.
    let last = w.partition_point(|r| r.0 < end);
    for r in w[..last].iter_mut().rev() {
        if r.0 + r.1 > at {
            r.2 = true;
        }
    }
}

/// The ranges of `step` a flight writing `written` stops, and its kind.
fn stops(step: &Step, written: &[(usize, usize)]) -> Vec<(usize, usize, usize)> {
    let hit = |kind: usize, at: usize, len: usize| touches(written, at, at.saturating_add(len)).then_some((kind, at, len));
    match step {
        &Step::Copy(dst, src, len) => [hit(SOURCE, src, len), hit(DESTINATION, dst, len)].into_iter().flatten().collect(),
        &Step::Fill(_, src, len, _) => hit(FILL, src, len).into_iter().collect(),
        Step::Texture(staging) => {
            let (at, len) = staging.memory();
            hit(TEXTURE, at, len).into_iter().collect()
        }
        &Step::Plane((at, len), _) => hit(PLANE, at, len).into_iter().collect(),
        Step::Placed(p) => match p.waits(written) {
            place::Waits::Yes => vec![(PLACED, p.src, p.len)],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Mode 1: whether `step`, which may stop the submission, goes on: every
/// range of it that flights writing `written` stop is unlanded. Copies at
/// their place and the rest are left as they were.
pub(super) fn passes(step: &Step, written: &[(usize, usize)]) -> bool {
    let mode = mode();
    if mode == 3 && matches!(step, Step::Fill(..)) {
        // It waits where it is done, if it has to ([`fill_waits`]).
        return true;
    }
    if !matches!(mode, 1 | 3 | 4) || matches!(step, Step::Placed(_)) {
        return false;
    }
    let ranges = stops(step, written);
    !ranges.is_empty() && ranges.iter().all(|&(_, at, len)| unlanded(at, len))
}

/// `VICTORY_CARD_ASK_NARROW` (`crate::flip::Pair`, read at each plan; default
/// 0): 1 = the steps done on the card (`card_steps`) are asked only for what
/// the skip of this switch does not let go on ([`left_on_cpu`]): with mode 1,
/// 3 or 4 the CPU reads the rest now, as it would on the way of a wait; with
/// mode 2 it reads them after a wait for their writers, hashed before and
/// after ([`verify_left`]). With mode 0 nothing changes.
///
/// Why: a submission of the busy street asks the card for some 13,200 fills
/// (more than the plan's most steps, so it is refused and waits ~17 ms for
/// every flight), of which some 50 read pages a landing went into lately.
/// 2 = as 1, and where the narrow plan refuses or finds nothing to take, the
/// full plan is made as with 0 (`card_steps`: a plan refused for a copy at its
/// place, or none made where the full one would have taken the unlanded steps,
/// left waits 0 did not have). 3 = as 2, and the full plan is made also where
/// the narrow one was refused behind a copy at its place (counted: whether it
/// then takes the steps).
pub(super) fn ask_narrow() -> u8 {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_CARD_ASK_NARROW");
    match MODE.get().map(str::trim) {
        Some("1") => 1,
        Some("2") => 2,
        Some("3") => 3,
        _ => 0,
    }
}

/// With [`ask_narrow`]: whether `step` stays on the CPU, as mode 1 lets it go
/// on: every range of it flights writing `written` stop is unlanded (mode 2
/// counts as 1 here; mode 0 never; a copy at its place never).
pub(super) fn left_on_cpu(step: &Step, written: &[(usize, usize)]) -> bool {
    if mode() == 0 || matches!(step, Step::Placed(_)) {
        return false;
    }
    let ranges = stops(step, written);
    !ranges.is_empty() && ranges.iter().all(|&(_, at, len)| unlanded(at, len))
}

/// Mode 2 with [`ask_narrow`], once the card's steps took what was asked of
/// them: the steps of `runs` left on the CPU ([`left_on_cpu`]) are hashed (up
/// to [`HASHED`] bytes), waited for until no flight in the air declares a
/// write they lie in, and hashed again: counted with the verify's `changed`
/// (must be 0) as mode 2's own waits are.
pub(super) fn verify_left(runs: &[&HostList]) {
    if mode() != 2 || !super::card_steps::narrow_used() {
        return;
    }
    counting();
    let written = line().written.clone();
    if written.is_empty() {
        return;
    }
    let mut hashed = Vec::new();
    let mut budget = HASHED;
    for list in runs {
        for step in &list.deferred().copies {
            if !left_on_cpu(step, &written) {
                continue;
            }
            for (_, at, len) in stops(step, &written) {
                if len == 0 || len > budget {
                    continue;
                }
                budget -= len;
                hashed.push((at, len, hash(at, len), never_landed(at, len)));
            }
        }
    }
    if hashed.is_empty() {
        return;
    }
    hashed.sort_unstable_by_key(|h| h.0);
    *WATCHED.lock().unwrap_or_else(|e| e.into_inner()) = hashed.iter().map(|h| (h.0, h.1, false)).collect();
    WATCHING.store(true, Relaxed);
    let ranges: Vec<(usize, usize)> = hashed.iter().map(|h| (h.0, h.1)).collect();
    super::relay_wait(super::WHY_READ, |line| ranges.iter().all(|&(at, len)| !touches(&line.written, at, at + len)));
    tally(hashed);
}

/// The verify's end: `hashed` (ranges in order of address, hashes before,
/// whether never landed) against their bytes now.
fn tally(hashed: Vec<(usize, usize, u64, bool)>) {
    WATCHING.store(false, Relaxed);
    let landed = std::mem::take(&mut *WATCHED.lock().unwrap_or_else(|e| e.into_inner()));
    for (i, (at, len, before, never)) in hashed.into_iter().enumerate() {
        SUMS[HASHED_READS].fetch_add(1, Relaxed);
        if hash(at, len) == before {
            SUMS[UNCHANGED].fetch_add(1, Relaxed);
            continue;
        }
        SUMS[CHANGED].fetch_add(1, Relaxed);
        if landed.get(i).is_some_and(|w| w.2) {
            SUMS[CHANGED_LANDED].fetch_add(1, Relaxed);
            if never {
                SUMS[CHANGED_NEVER].fetch_add(1, Relaxed);
            }
        } else {
            SUMS[CHANGED_TITLE].fetch_add(1, Relaxed);
        }
    }
}

/// Mode 1, per submission that `blocked_by` let go by them: the steps that
/// went on without waiting, and their bytes.
pub(super) fn passed(runs: &[&HostList], written: &[(usize, usize)]) {
    if !matches!(mode(), 1 | 3 | 4) || written.is_empty() {
        return;
    }
    counting();
    let mut n = 0u64;
    let mut bytes = 0u64;
    for list in runs {
        for step in &list.deferred().copies {
            // (Fills of landed pages wait later with 3: counted there.)
            let later = matches!(step, Step::Fill(..)) && !stops(step, written).iter().all(|&(_, at, len)| unlanded(at, len));
            if passes(step, written) && !later {
                n += 1;
                bytes += stops(step, written).iter().map(|r| r.2 as u64).sum::<u64>();
            }
        }
    }
    if n > 0 {
        SUMS[SKIPS].fetch_add(n, Relaxed);
        SUMS[SKIPPED_BYTES].fetch_add(bytes, Relaxed);
    }
}

const SOURCE: usize = 0;
const DESTINATION: usize = 1;
const FILL: usize = 2;
const TEXTURE: usize = 3;
const PLANE: usize = 4;
const PLACED: usize = 5;
/// No step found: what a copy at its place writes, a copy on the card.
const ELSE: usize = 6;
const KINDS: usize = 7;
const KIND_NAMES: [&str; KINDS] = [
    "a buffer copy's source",
    "a buffer copy's destination",
    "a fill of upload memory",
    "a texture",
    "a movie plane",
    "a copy at its place",
    "what a copy at its place writes or a copy on the card",
];

// Sums since the last line.
const WAITS: usize = 0;
const US: usize = 1;
const BYTES: usize = 2;
const PAGES: usize = 3;
const READS: usize = 4;
const DECLARED: usize = 5;
const FLIGHTS: usize = 6;
const DECLARING: usize = 7;
const UNLANDED_READS: usize = 8;
/// Waits all of whose reads were unlanded (mode 1 skips them), and their us.
const ALL_UNLANDED: usize = 9;
const ALL_UNLANDED_US: usize = 10;
const HASHED_READS: usize = 11;
const UNCHANGED: usize = 12;
const CHANGED: usize = 13;
const SKIPS: usize = 14;
const SKIPPED_BYTES: usize = 15;
/// Mode 3: fills that waited where they were done, waits that found
/// something in the air, their us.
const FILL_LATER: usize = 16;
const FILL_WAITED: usize = 17;
const FILL_US: usize = 18;
/// Verify: changed reads a landing went into during the wait, of them those
/// whose pages never got a landing before, and changed with no landing there.
const CHANGED_LANDED: usize = 19;
const CHANGED_NEVER: usize = 20;
const CHANGED_TITLE: usize = 21;
const SUMN: usize = 22;
static SUMS: [AtomicU64; SUMN] = [const { AtomicU64::new(0) }; SUMN];
/// Waits and us by the first kind.
static BY_KIND: [(AtomicU64, AtomicU64); KINDS] = [const { (AtomicU64::new(0), AtomicU64::new(0)) }; KINDS];

/// Mode 3: a fill of `len` bytes at `src` is about to be done; `air` is what
/// flights in the air may write, as it was when the lists' steps began (none
/// were sent since: the submission lock is held). Waits for the landings it
/// needs: none if it touches nothing of that, or its pages got no landing in
/// [`LATELY`] frames.
pub(super) fn fill_waits(air: &[(usize, usize)], src: usize, len: usize) {
    if mode() != 3 || !touches(air, src, src.saturating_add(len)) || unlanded(src, len) {
        return;
    }
    SUMS[FILL_LATER].fetch_add(1, Relaxed);
    let began = Instant::now();
    let waited = std::cell::Cell::new(false);
    super::relay_wait(super::WHY_READ, |line| {
        let done = !touches(&line.written, src, src.saturating_add(len));
        waited.set(waited.get() || !done);
        done
    });
    if waited.get() {
        SUMS[FILL_WAITED].fetch_add(1, Relaxed);
    }
    SUMS[FILL_US].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
}

/// A wait under way.
pub(super) struct Wait {
    began: Instant,
    kind: usize,
    all_unlanded: bool,
    /// Mode 2: read ranges (in order of address), their hashes before, and
    /// whether their pages never got a landing.
    hashed: Vec<(usize, usize, u64, bool)>,
}

fn hash(at: usize, len: usize) -> u64 {
    // SAFETY: memory the submission's steps read on the CPU as they are
    // prepared: mapped and readable.
    let bytes = unsafe { std::slice::from_raw_parts(at as *const u8, len) };
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut chunks = bytes.chunks_exact(8);
    for c in &mut chunks {
        let v = u64::from_le_bytes(c.try_into().unwrap_or([0; 8]));
        h = (h ^ v).wrapping_mul(0x0100_0000_01b3).rotate_left(29);
    }
    for &b in chunks.remainder() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// A wait for landings for `runs` begins.
pub(super) fn begin(runs: &[&HostList]) -> Option<Wait> {
    if !counting() {
        return None;
    }
    let (written, flights) = {
        let line = line();
        let flights: Vec<Vec<(usize, usize)>> = line
            .line
            .iter()
            .filter_map(|l| match l {
                Late::Run(f) => Some(
                    f.back
                        .iter()
                        .flat_map(|(_, r)| r.iter().copied())
                        .chain(f.texture_back_ranges.iter().copied())
                        .collect(),
                ),
                _ => None,
            })
            .collect();
        (line.written.clone(), flights)
    };
    let mut reads: Vec<(usize, usize, usize)> = Vec::new();
    for list in runs {
        for step in &list.deferred().copies {
            reads.extend(stops(step, &written));
        }
    }
    let kind = reads.first().map_or(ELSE, |r| r.0);
    let bytes: u64 = reads.iter().map(|r| r.2 as u64).sum();
    let pages: u64 = reads.iter().map(|&(_, at, len)| ((at + len.max(1) - 1) / 4096 - at / 4096 + 1) as u64).sum();
    let declared = reads.first().map_or(0, |&(_, at, _)| {
        let i = written.partition_point(|r| r.1 <= at);
        written.get(i).map_or(0, |r| (r.1 - r.0) as u64)
    });
    let declaring = flights
        .iter()
        .filter(|ranges| reads.iter().any(|&(_, at, len)| ranges.iter().any(|&(a, b)| a < at + len && at < b)))
        .count() as u64;
    let unlanded_reads: Vec<&(usize, usize, usize)> =
        reads.iter().filter(|&&(k, at, len)| k != PLACED && unlanded(at, len)).collect();
    let all_unlanded = !reads.is_empty() && unlanded_reads.len() == reads.len();
    let mut hashed = Vec::new();
    if mode() == 2 {
        let mut budget = HASHED;
        for &&(_, at, len) in &unlanded_reads {
            if len > budget {
                break;
            }
            budget -= len;
            hashed.push((at, len, hash(at, len), never_landed(at, len)));
        }
        hashed.sort_unstable_by_key(|h| h.0);
        *WATCHED.lock().unwrap_or_else(|e| e.into_inner()) = hashed.iter().map(|h| (h.0, h.1, false)).collect();
        WATCHING.store(!hashed.is_empty(), Relaxed);
    }
    for (k, v) in [
        (WAITS, 1),
        (BYTES, bytes),
        (PAGES, pages),
        (READS, reads.len() as u64),
        (DECLARED, declared),
        (FLIGHTS, flights.len() as u64),
        (DECLARING, declaring),
        (UNLANDED_READS, unlanded_reads.len() as u64),
        (ALL_UNLANDED, u64::from(all_unlanded)),
    ] {
        SUMS[k].fetch_add(v, Relaxed);
    }
    Some(Wait { began: Instant::now(), kind, all_unlanded, hashed })
}

impl Wait {
    pub(super) fn end(self) {
        let us = self.began.elapsed().as_micros() as u64;
        SUMS[US].fetch_add(us, Relaxed);
        if self.all_unlanded {
            SUMS[ALL_UNLANDED_US].fetch_add(us, Relaxed);
        }
        BY_KIND[self.kind].0.fetch_add(1, Relaxed);
        BY_KIND[self.kind].1.fetch_add(us, Relaxed);
        if self.hashed.is_empty() {
            return;
        }
        tally(self.hashed);
    }
}

fn report() {
    let mut frames = crate::queue::presented();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let now_frames = crate::queue::presented();
        let fr = now_frames.saturating_sub(frames).max(1) as f64;
        frames = now_frames;
        let s: Vec<u64> = SUMS.iter().map(|a| a.swap(0, Relaxed)).collect();
        let n = s[WAITS].max(1) as f64;
        let mut kinds = String::new();
        for (k, name) in KIND_NAMES.iter().enumerate() {
            let (w, us) = (BY_KIND[k].0.swap(0, Relaxed), BY_KIND[k].1.swap(0, Relaxed));
            if w > 0 {
                use std::fmt::Write;
                let _ = write!(kinds, "; {name} {:.2} waits {:.2} ms", w as f64 / fr, us as f64 / 1e3 / fr);
            }
        }
        tracing::info!(
            "read waits per frame (VICTORY_READ_UNLANDED {}; waits for landings because preparing reads title memory flights \
             may write): {:.2} waits, {:.2} ms; by the first step that stopped it{kinds}; each: {:.1} reads, {:.0} KB, {:.1} \
             pages, declared range {:.1} MB, {:.1} flights in the air of which {:.1} declare what is read, {:.1} reads unlanded \
             for {LATELY} frames; all unlanded {:.2} waits {:.2} ms; verify: hashed {}, unchanged {}, changed {} (must be 0; by a landing {}, of them \
             never landed before {}; with no landing, the title's {}); \
             skipped {:.2} reads {:.0} KB; fills that waited where done (3) {:.2}, of them found flights {:.2}, {:.2} ms",
            mode(),
            s[WAITS] as f64 / fr,
            s[US] as f64 / 1e3 / fr,
            s[READS] as f64 / n,
            s[BYTES] as f64 / 1024.0 / n,
            s[PAGES] as f64 / n,
            s[DECLARED] as f64 / 1048576.0 / n,
            s[FLIGHTS] as f64 / n,
            s[DECLARING] as f64 / n,
            s[UNLANDED_READS] as f64 / n,
            s[ALL_UNLANDED] as f64 / fr,
            s[ALL_UNLANDED_US] as f64 / 1e3 / fr,
            s[HASHED_READS],
            s[UNCHANGED],
            s[CHANGED],
            s[CHANGED_LANDED],
            s[CHANGED_NEVER],
            s[CHANGED_TITLE],
            s[SKIPS] as f64 / fr,
            s[SKIPPED_BYTES] as f64 / 1024.0 / fr,
            s[FILL_LATER] as f64 / fr,
            s[FILL_WAITED] as f64 / fr,
            s[FILL_US] as f64 / 1e3 / fr,
        );
    }
}

// `VICTORY_READ_WAIT_WHO=1` (`crate::flip::Pair`, read at each wait;
// counting only): who each wait for landings because of a title memory
// read is for. Only the submission that waits does the work: the steps that
// really stop it (what `blocked_by` returns on, after mode 1's skips), the
// host copy each lies in, the flights in the air and which of them declare
// a write those ranges lie in, the oldest one's age, why the card's steps
// refused the submission, and whether the bytes read changed over the wait.
// A line a second, and the three (host copy, step) pairs that waited longest.

static WHO: crate::flip::Pair = crate::flip::Pair::new("VICTORY_READ_WAIT_WHO");

/// Labels of what a stopping step is ([`stopper`]).
const WHO_LABELS: [&str; 8] = [
    "a title buffer copy's source",
    "a title buffer copy's destination",
    "a fill of a descriptor table's constants (slot)",
    "a fill of a buffer's beginning (a texture copy's source)",
    "a fill of scratch for a root view (64 KiB at most)",
    "a texture",
    "a movie plane",
    "a copy at its place",
];

/// A step that stops the submission as `blocked_by` sees it: label, at, bytes.
fn stopper(step: &Step, written: &[(usize, usize)]) -> Option<(u8, usize, usize)> {
    if passes(step, written) {
        return None;
    }
    match step {
        &Step::Copy(dst, src, len) => {
            super::copy_blocked(written, dst, src, len).map(|read| if read { (0, src, len) } else { (1, dst, len) })
        }
        Step::Fill(_, src, len, to) => super::read_blocked(written, *src, *len).then_some((
            match to {
                Some(super::card_steps::FillTo::Slot(..)) => 2,
                Some(super::card_steps::FillTo::Buffer(_)) => 3,
                None => 4,
            },
            *src,
            *len,
        )),
        Step::Texture(staging) => {
            let (at, len) = staging.memory();
            touches(written, at, at + len).then_some((5, at, len))
        }
        &Step::Plane((at, len), _) => touches(written, at, at.saturating_add(len)).then_some((6, at, len)),
        Step::Placed(p) => matches!(p.waits(written), place::Waits::Yes).then_some((7, p.src, p.len)),
        _ => None,
    }
}

/// Of `flights` (each one's declared ranges, `[from, to)`, oldest first):
/// how many declare a range one of `reads` (at, bytes) touches, how many
/// declare nothing, and the place from the youngest of the youngest that
/// does (0: the youngest flight itself).
fn against(flights: &[Vec<(usize, usize)>], reads: &[(usize, usize)]) -> (u64, u64, Option<usize>) {
    let mut declaring = 0;
    let mut newest = None;
    for (i, ranges) in flights.iter().enumerate() {
        if ranges.iter().any(|&(a, b)| reads.iter().any(|&(at, len)| a < at + len.max(1) && at < b)) {
            declaring += 1;
            newest = Some(flights.len() - 1 - i);
        }
    }
    let undeclared = flights.iter().filter(|r| r.is_empty()).count() as u64;
    (declaring, undeclared, newest)
}

/// The `n` keys of `all` that waited longest (by the second of the value).
fn longest<K: Clone + Ord>(all: &std::collections::HashMap<K, (u64, u64, usize, usize)>, n: usize) -> Vec<(K, (u64, u64, usize, usize))> {
    let mut v: Vec<_> = all.iter().map(|(k, v)| (k.clone(), *v)).collect();
    v.sort_by(|a, b| b.1.1.cmp(&a.1.1).then_with(|| a.0.cmp(&b.0)));
    v.truncate(n);
    v
}

/// Ticks of `crate::split::ticks` in ms, by how fast they went since the first call.
fn ticks_ms(ticks: u64) -> f64 {
    static AT: OnceLock<(Instant, u64)> = OnceLock::new();
    let &(t0, k0) = AT.get_or_init(|| (Instant::now(), crate::split::ticks()));
    let (ns, k) = (t0.elapsed().as_nanos() as f64, crate::split::ticks().wrapping_sub(k0) as f64);
    if ns < 1e8 || k <= 0.0 { f64::NAN } else { ticks as f64 * ns / k / 1e6 }
}

/// Why the card's steps last refused a submission (with the switch on).
static REFUSAL: Mutex<Option<&'static str>> = Mutex::new(None);

/// `card_steps` refused a submission for `why`.
pub(super) fn steps_refused(why: &'static str) {
    if WHO.get().is_some_and(|v| v.trim() == "1") {
        *REFUSAL.lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
    }
}

// Sums since the last line.
const W_WAITS: usize = 0;
const W_US: usize = 1;
const W_FOUND: usize = 2;
const W_STOPPERS: usize = 3;
const W_BYTES: usize = 4;
const W_FLIGHTS: usize = 5;
const W_DECLARING: usize = 6;
const W_UNDECLARED: usize = 7;
const W_UNDECLARED_LISTS: usize = 8;
const W_UNDECLARED_OWN: usize = 9;
const W_NEWEST: usize = 10;
const W_YOUNGEST: usize = 11;
const W_OLDEST_US: usize = 12;
const W_WRITER_US: usize = 13;
const W_STAGED: usize = 14;
const W_HASHED: usize = 15;
const W_CHANGED: usize = 16;
const W_WAITS_CHANGED: usize = 17;
const W_HAS_WRITER: usize = 18;
const W_N: usize = 19;

#[derive(Default)]
struct WhoSums {
    s: [u64; W_N],
    /// By the first stopper's label: waits, us.
    first: [(u64, u64); WHO_LABELS.len()],
    /// Why the card's steps refused: waits, us.
    refused: std::collections::HashMap<&'static str, (u64, u64)>,
    /// By (host copy start, its bytes, in place, label): waits, us, last at, bytes.
    pairs: std::collections::HashMap<(u64, u64, bool, u8), (u64, u64, usize, usize)>,
}

static WHO_SUMS: Mutex<Option<WhoSums>> = Mutex::new(None);

/// A wait [`who`] looks at.
pub(super) struct Who {
    began: Instant,
    /// The stoppers' ranges and their hashes before (up to [`HASHED`] bytes).
    hashed: Vec<(usize, usize, u64)>,
    /// What is summed once it ended.
    s: [u64; W_N],
    first: Option<u8>,
    refused: &'static str,
    pairs: Vec<(u64, u64, bool, u8, usize, usize)>,
}

/// With `VICTORY_READ_WAIT_WHO=1`: a wait for landings for `runs` begins.
pub(super) fn who(runs: &[&HostList]) -> Option<Who> {
    static REPORT: Once = Once::new();
    if !WHO.either(|v| v.trim() == "1") {
        return None;
    }
    REPORT.call_once(|| {
        let _ = ticks_ms(0);
        let _ = std::thread::Builder::new().name("victory-read-who".into()).spawn(who_report);
    });
    if WHO.get().is_none_or(|v| v.trim() != "1") {
        return None;
    }
    let refused = REFUSAL.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or("none (not refused, or nothing asked of them)");
    // What is in the air: written, and each flight's ranges, lists, list of
    // ours (card steps) and when it was sent.
    let now = crate::split::ticks();
    let (written, flights) = {
        let line = line();
        let flights: Vec<(Vec<(usize, usize)>, u64, bool, u64)> = line
            .line
            .iter()
            .filter_map(|l| match l {
                Late::Run(f) => Some((
                    f.back.iter().flat_map(|(_, r)| r.iter().copied()).chain(f.texture_back_ranges.iter().copied()).collect(),
                    f.order.len().max(1) as u64,
                    f.own.is_some(),
                    f.sent_at,
                )),
                _ => None,
            })
            .collect();
        (line.written.clone(), flights)
    };
    let mut stoppers: Vec<(u8, usize, usize)> = Vec::new();
    for list in runs {
        for step in &list.deferred().copies {
            stoppers.extend(stopper(step, &written));
        }
    }
    let mut s = [0u64; W_N];
    s[W_WAITS] = 1;
    s[W_FOUND] = u64::from(!stoppers.is_empty());
    s[W_STOPPERS] = stoppers.len() as u64;
    s[W_BYTES] = stoppers.iter().map(|r| r.2 as u64).sum();
    let ranges: Vec<Vec<(usize, usize)>> = flights.iter().map(|f| f.0.clone()).collect();
    let reads: Vec<(usize, usize)> = stoppers.iter().map(|r| (r.1, r.2)).collect();
    let (declaring, undeclared, newest) = against(&ranges, &reads);
    s[W_FLIGHTS] = flights.len() as u64;
    s[W_DECLARING] = declaring;
    s[W_UNDECLARED] = undeclared;
    for f in flights.iter().filter(|f| f.0.is_empty()) {
        s[W_UNDECLARED_LISTS] += f.1;
        s[W_UNDECLARED_OWN] += u64::from(f.2);
    }
    if let Some(n) = newest {
        s[W_HAS_WRITER] = 1;
        s[W_NEWEST] = n as u64;
        s[W_YOUNGEST] = u64::from(n == 0);
        let writer = &flights[flights.len() - 1 - n];
        s[W_WRITER_US] = (ticks_ms(now.wrapping_sub(writer.3)) * 1e3) as u64;
    }
    if let Some(oldest) = flights.first() {
        s[W_OLDEST_US] = (ticks_ms(now.wrapping_sub(oldest.3)) * 1e3) as u64;
    }
    s[W_STAGED] = u64::from(super::stages::busy());
    // The host copy each lies in (outside the line's lock), one entry per pair.
    let mut pairs: Vec<(u64, u64, bool, u8, usize, usize)> = Vec::new();
    for &(label, at, len) in &stoppers {
        let (start, bytes, in_place) =
            crate::shadow::find(at as u64, len.max(1) as u64).map_or((0, 0, false), |c| (c.span().0, c.span().1, c.in_place()));
        match pairs.iter_mut().find(|p| (p.0, p.1, p.2, p.3) == (start, bytes, in_place, label)) {
            Some(p) => (p.4, p.5) = (at, p.5 + len),
            None => pairs.push((start, bytes, in_place, label, at, len)),
        }
    }
    let mut hashed = Vec::new();
    let mut budget = HASHED;
    for &(_, at, len) in &stoppers {
        if len == 0 || len > budget {
            continue;
        }
        budget -= len;
        hashed.push((at, len, hash(at, len)));
    }
    Some(Who {
        began: Instant::now(),
        hashed,
        s,
        first: stoppers.first().map(|r| r.0),
        refused,
        pairs,
    })
}

impl Who {
    pub(super) fn end(mut self) {
        let us = self.began.elapsed().as_micros() as u64;
        self.s[W_US] = us;
        let changed = self.hashed.iter().filter(|&&(at, len, before)| hash(at, len) != before).count() as u64;
        self.s[W_HASHED] = self.hashed.len() as u64;
        self.s[W_CHANGED] = changed;
        self.s[W_WAITS_CHANGED] = u64::from(changed > 0);
        let mut all = WHO_SUMS.lock().unwrap_or_else(|e| e.into_inner());
        let all = all.get_or_insert_with(WhoSums::default);
        for (a, b) in all.s.iter_mut().zip(self.s) {
            *a += b;
        }
        if let Some(first) = self.first {
            let f = &mut all.first[first as usize];
            *f = (f.0 + 1, f.1 + us);
        }
        let r = all.refused.entry(self.refused).or_default();
        *r = (r.0 + 1, r.1 + us);
        for (start, bytes, in_place, label, at, len) in self.pairs {
            let p = all.pairs.entry((start, bytes, in_place, label)).or_default();
            *p = (p.0 + 1, p.1 + us, at, len);
        }
    }
}

fn who_report() {
    let mut frames = crate::queue::presented();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let now_frames = crate::queue::presented();
        let fr = now_frames.saturating_sub(frames).max(1) as f64;
        frames = now_frames;
        let Some(w) = WHO_SUMS.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            continue;
        };
        let s = w.s;
        let n = s[W_WAITS].max(1) as f64;
        let writers = s[W_HAS_WRITER].max(1) as f64;
        use std::fmt::Write;
        let mut first = String::new();
        for (k, name) in WHO_LABELS.iter().enumerate() {
            let (c, us) = w.first[k];
            if c > 0 {
                let _ = write!(first, "; {name} {:.2} waits {:.2} ms", c as f64 / fr, us as f64 / 1e3 / fr);
            }
        }
        let mut refused: Vec<_> = w.refused.iter().collect();
        refused.sort_by(|a, b| b.1.1.cmp(&a.1.1));
        let refused: Vec<String> =
            refused.iter().map(|(why, (c, us))| format!("{why} {:.2} waits {:.2} ms", *c as f64 / fr, *us as f64 / 1e3 / fr)).collect();
        tracing::info!(
            "read waits, who (VICTORY_READ_WAIT_WHO 1; per frame): {:.2} waits, {:.2} ms, {:.2} with steps that stop it; by the first \
             step that stops it{first}; each: {:.1} steps that stop it, {:.1} KB, {:.1} flights in the air, {:.1} of them declare a \
             write those lie in, {:.1} declare none ({:.1} lists in them, {:.2} with a list of card steps), oldest sent {:.2} ms ago; \
             of waits with a declaring flight ({:.2}): the youngest that declares is {:.2} from the youngest (youngest itself {:.2} \
             waits), sent {:.2} ms ago; submissions waiting to be sent at the wait {:.2}; bytes read changed over the wait: {:.2} \
             waits, {:.1} of {:.1} ranges hashed each; card steps refused for: {}",
            s[W_WAITS] as f64 / fr,
            s[W_US] as f64 / 1e3 / fr,
            s[W_FOUND] as f64 / fr,
            s[W_STOPPERS] as f64 / n,
            s[W_BYTES] as f64 / 1024.0 / n,
            s[W_FLIGHTS] as f64 / n,
            s[W_DECLARING] as f64 / n,
            s[W_UNDECLARED] as f64 / n,
            s[W_UNDECLARED_LISTS] as f64 / n,
            s[W_UNDECLARED_OWN] as f64 / n,
            s[W_OLDEST_US] as f64 / 1e3 / n,
            s[W_HAS_WRITER] as f64 / fr,
            s[W_NEWEST] as f64 / writers,
            s[W_YOUNGEST] as f64 / fr,
            s[W_WRITER_US] as f64 / 1e3 / writers,
            s[W_STAGED] as f64 / fr,
            s[W_WAITS_CHANGED] as f64 / fr,
            s[W_CHANGED] as f64 / n,
            s[W_HASHED] as f64 / n,
            refused.join(", "),
        );
        for (i, ((start, bytes, in_place, label), (c, us, at, len))) in longest(&w.pairs, 3).into_iter().enumerate() {
            tracing::info!(
                "read waits, who, top {}: {:.2} ms in {:.2} waits per frame for {} in {} {start:#x}+{bytes:#x} (last at {at:#x}, \
                 {len} bytes of such steps in that wait)",
                i + 1,
                us as f64 / 1e3 / fr,
                c as f64 / fr,
                WHO_LABELS[label as usize],
                match (bytes, in_place) {
                    (0, _) => "no host copy",
                    (_, true) => "title memory in place",
                    _ => "the host copy of title buffer",
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flights_that_declare_a_read_range_are_counted_from_the_youngest() {
        let flights = vec![vec![(0x1000, 0x2000)], vec![], vec![(0x5000, 0x6000)], vec![(0x1800, 0x1900)], vec![]];
        // Reads in the first and fourth flights' ranges.
        assert_eq!(against(&flights, &[(0x1880, 0x10)]), (2, 2, Some(1)));
        // A read touching nothing.
        assert_eq!(against(&flights, &[(0x8000, 0x10)]), (0, 2, None));
        // A range ends where a read begins: no touch.
        assert_eq!(against(&flights, &[(0x6000, 4)]), (0, 2, None));
        assert_eq!(against(&[vec![(0, 8)]], &[(4, 0)]), (1, 0, Some(0)));
    }

    #[test]
    fn without_the_skip_nothing_is_left_on_the_cpu() {
        // (`VICTORY_READ_UNLANDED` unset: mode 0.)
        let written = [(0x1000, 0x2000)];
        assert!(!left_on_cpu(&Step::Fill(0, 0x1800, 0x10, None), &written));
        assert_eq!(ask_narrow(), 0);
    }

    #[test]
    fn the_longest_waits_come_first() {
        let mut all = std::collections::HashMap::new();
        all.insert(1u8, (1, 10, 0, 0));
        all.insert(2u8, (5, 50, 0, 0));
        all.insert(3u8, (2, 30, 0, 0));
        all.insert(4u8, (9, 5, 0, 0));
        let top: Vec<u8> = longest(&all, 3).into_iter().map(|e| e.0).collect();
        assert_eq!(top, [2, 3, 1]);
    }

    #[test]
    fn a_fill_that_touches_what_flights_write_stops_by_its_kind() {
        let written = [(0x1000, 0x2000)];
        assert_eq!(stopper(&Step::Fill(0, 0x1800, 0x10, None), &written), Some((4, 0x1800, 0x10)));
        assert_eq!(stopper(&Step::Fill(0, 0x3000, 0x10, None), &written), None);
        assert_eq!(stopper(&Step::Copy(0x4000, 0x0f00, 0x200), &written), Some((0, 0x0f00, 0x200)));
        assert_eq!(stopper(&Step::Copy(0x1f00, 0x4000, 0x200), &written), Some((1, 0x1f00, 0x200)));
    }

    #[test]
    fn a_step_is_stopped_where_it_touches_what_flights_write() {
        let written = [(0x1000, 0x2000), (0x8000, 0x9000)];
        // Source inside, destination outside.
        assert_eq!(stops(&Step::Copy(0x4000, 0x1800, 0x100), &written), vec![(SOURCE, 0x1800, 0x100)]);
        // Both.
        assert_eq!(stops(&Step::Copy(0x8f00, 0x1f00, 0x200), &written).len(), 2);
        // Neither.
        assert!(stops(&Step::Copy(0x3000, 0x4000, 0x100), &written).is_empty());
        assert!(stops(&Step::RawCopy { dst: 0x1000, src: 0x1000, len: 4 }, &written).is_empty());
    }

    #[test]
    fn a_landing_marks_the_watched_ranges_it_touches() {
        *WATCHED.lock().unwrap() = vec![(0x1000, 0x100, false), (0x2000, 0x100, false), (0x3000, 0x100, false)];
        WATCHING.store(true, Relaxed);
        landed_into(0x20f0, 0x20);
        landed_into(0x0f00, 0x100);
        WATCHING.store(false, Relaxed);
        landed_into(0x1000, 0x10);
        let w: Vec<bool> = WATCHED.lock().unwrap().iter().map(|r| r.2).collect();
        assert_eq!(w, [false, true, false]);
    }

    #[test]
    fn the_hash_sees_a_changed_byte() {
        let mut bytes = vec![7u8; 4099];
        let (at, len) = (bytes.as_ptr() as usize, bytes.len());
        let before = hash(at, len);
        bytes[4098] = 8;
        assert_ne!(before, hash(bytes.as_ptr() as usize, len));
    }
}
