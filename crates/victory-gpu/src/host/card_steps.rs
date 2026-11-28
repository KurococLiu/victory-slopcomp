//! Steps of a submission that read title memory flights in the air may
//! still write, done on the card in the flights' order instead of on the
//! CPU after a wait for them (`VICTORY_CARD_STEPS`, see [`stage`]).

use std::sync::Arc;

use super::*;
use crate::shadow::Shadow;

/// The stage (`VICTORY_CARD_STEPS`; off by default): `1` constant buffers
/// of descriptor tables (`Step::Fill` with a slot of its own), `2` the
/// title's buffer copies (`Step::Copy`) too, with the steps of the same
/// submission that depend on them. Only with the relay's second stage
/// (`relay_exact`).
///
/// Why: eleven dispatches a frame (the skinning passes, in two early
/// submissions) write through a view of the title's whole 174 MB heap, at
/// places they read out of job records in buffers: no bound of what they
/// write is known before they ran (frame capture replay2: 17af15c4015cb4b6,
/// 55679a0547649d0b, 89d08e561897d4e5, fdd56d97a806bcca and three more,
/// all through one view at offset 5920 of the title's bindless table). The
/// title's ring of constants lies in the same heap. One constant buffer of
/// 480 bytes and one copy of 20 KiB a frame, at a new place of the ring
/// each time, waited for these passes to land: 25-30 ms of a 105 ms frame,
/// the submitting thread standing (run record-1; with `VICTORY_FILL_TITLE=1`
/// in run relaycopy-1 the copy alone took over the wait).
///
/// What is done: a list of ours goes to the card in front of the
/// submission's lists, in the same call. It copies the bytes read from the
/// host copy that the flights write into a buffer of ours, and from there
/// to the destination's host copy (a copy), or the fill's descriptor slot
/// is pointed at that buffer (a fill; the slot is the fill's alone, the
/// root signatures say such descriptors are volatile, and the list that
/// names it has not gone to the card).
///
/// Why that is the value the CPU would have read after the wait. After the
/// wait title memory holds, for every byte read, what the title wrote, or
/// what the last of the flights that wrote it wrote (the landings put it
/// there, in order). The host copy on the card holds the same when our list
/// runs: every flight that may write one of these bytes writes this same
/// host copy ([`holder`]: a write through another host copy, a read-back
/// or a value written behind a flight there, and the old wait is taken),
/// they are all ahead of our list on the queue, and the title's own bytes
/// are brought up to date by a refresh step of our list, which is prepared
/// like any other list's (also under flights' declared writes:
/// `stale_under_flights`, which settles if it cannot). Nothing of this
/// submission writes these bytes earlier than our list: the steps are done
/// in front of all its lists in either case, and among themselves in the
/// order they stand in wherever one depends on another: [`plan`] takes
/// every copy and fill of the submission that writes what a taken one
/// reads or writes, or reads what a taken one writes. Every draw that
/// reads a buffer view of the heap relies on the same refresh and the same
/// order; what is new is only that a constant buffer and a copy do too.
/// Where a page is not mapped the host copy may hold other bytes than the
/// CPU's copy would have left: refused.
///
/// For a copy's destination our list declares a shader write, exactly the
/// bytes copied, after a refresh of them: from there on it is what any
/// shader's write is. The relay compares, and puts what changed into title
/// memory before the title is told anything of this flight (its
/// bottom-of-pipe writes and fences come after, in order); CPU steps of
/// later submissions that read it find it declared and wait, or are done
/// here. Refused: a step of the submission that cannot be taken (a texture,
/// vertices expanded, a fill of memory of another kind) reads the
/// destination behind the copy, or a refresh brings another host copy of it
/// up to date ([`plan`], [`elsewhere`]). While such a copy is in the air a
/// submission that refreshes another host copy of its destination, or
/// reads it in a step that is not checked otherwise, waits for it
/// ([`copied_read`]); with the copy done on the CPU it was there at once.
///
/// What stage 2 does not see: code of ours that reads title memory away
/// from a submission's steps (the pass over textures picked by index, while
/// a list is recorded). With the CPU's copy such a read of the destination
/// found the bytes at once; now it finds them when the flight has landed.
/// The landing tells the guards (`crate::watch::landing`), so a texture
/// made from older bytes is made again. This is why stage 2 is its own.
pub(super) fn stage() -> u32 {
    static STAGE: OnceLock<u32> = OnceLock::new();
    *STAGE.get_or_init(|| match std::env::var("VICTORY_CARD_STEPS").ok().as_deref() {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    })
}

/// Whether a copy at its place in a list ([`place`]) is only in the way of
/// what is done on the card in front of the lists if that stands behind it in
/// them (`VICTORY_PLACED_ORDER=1`; off: wherever it stands), and a
/// submission where it does is cut behind the copy's list ([`cut_for`]). Off:
/// the case did not come up once in runs submit-1 to submit-3, so it has only
/// its tests behind it.
///
/// The fills of constant buffers read the title's ring (7,500 a frame in the
/// opening), and one copy of a few hundred bytes a frame writes into it at its
/// place in a list. The whole submission was refused for it, and stood 40 to
/// 60 ms until the flights had landed (run n19).
fn placed_order() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_PLACED_ORDER") {
        return on;
    }
    // Read through `crate::flip::Pair` at each plan and each cut: each
    // submission is cut and planned alike under the value it finds.
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_PLACED_ORDER");
    // (On unless `0`, as `crate::switch::on` reads it. Also with
    // `VICTORY_PLACED_FILL_REDIRECT=2`, [`redirect_mode`].)
    MODE.get().is_some_and(|v| v != "0") || redirect_mode() == 2
}

/// Why [`plan`] refuses for [`place`].
const BEHIND_PLACED: &str = "a copy at its place in a list writes what it reads, or reads or writes what it writes";

/// Why [`plan_checked`] refuses with [`placed_readers_wait`].
const READ_PENDING: &str = "a step on the CPU reads what a copy at its place writes, or it takes a source, that flights decide";

/// Whether a plan that takes steps is refused when a step left on the CPU
/// reads the destination of a copy at its place whose bytes flights in the
/// air still decide (source or destination written by them), or a copy at
/// its place out of upload memory takes a source they write
/// (`VICTORY_PLACED_READERS_WAIT=1`, ported from Vice-Tay df01b38b
/// `remaining_cpu_reader`, GPL-3.0, where it is always on; a
/// [`crate::flip::Pair`] read at each plan; 0, the default, as before).
/// Without it, once the card's steps take such a submission it does not wait
/// for the flights ([`super::late_blocked`] is not asked), and the step reads
/// title memory as it was before the copy (the copy's bytes reach title
/// memory when its flight lands), or the copy takes the source before the
/// flights' writes. [`redirect_fills`] turns it on as well.
fn placed_readers_wait() -> bool {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_PLACED_READERS_WAIT");
    MODE.get().is_some_and(|v| v.trim() == "1")
}

/// Whether, with [`placed_order`], a fill done on the card that reads bytes a
/// copy at its place ahead of it writes reads them from the copy's source
/// host copy instead of refusing the plan (`VICTORY_PLACED_FILL_REDIRECT=1`,
/// ported from Vice-Tay df01b38b and 44a942b5, GPL-3.0; their NVIDIA launcher
/// sets it since 7706eb98 / #374; a [`crate::flip::Pair`] read once at each
/// plan; 0, the default, as before). Only when the fill lies wholly inside
/// the copy's destination, the copy reads a host copy on the card (not upload
/// memory), nothing ahead of the copy in the submission writes its source
/// and no buffer copy of the submission does, nothing between the copy and
/// the fill writes the fill's bytes, and a later copy at its place over the
/// fill's bytes covers all of them (it is read from that one's source). A
/// fill left on the CPU that reads such a copy's bytes is taken to the card
/// the same way where it can be (Vice-Tay's retry). Turns
/// [`placed_readers_wait`] on. `2`: as 1, and [`placed_order`] on too (their
/// NVIDIA launch set, one factor of a flip).
pub(super) fn redirect_fills() -> bool {
    redirect_mode() > 0
}

/// `VICTORY_PLACED_FILL_REDIRECT`: 0, 1 or 2 ([`redirect_fills`]).
fn redirect_mode() -> u8 {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_PLACED_FILL_REDIRECT");
    match MODE.get().map(str::trim) {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// Since the last line: plans refused by [`placed_readers_wait`], fills read
/// through a copy at its place's source ([`redirect_fills`]), fills left on
/// the CPU taken to the card for it, and plans with such fills given up at
/// the checks before recording (the recorded source, aliases, a mapping
/// changed).
static PLACED: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// A fill of a plan that reads a copy at its place's source ([`redirect_fills`]):
/// the title address it reads instead, and the copy (its place in `does`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Redirect {
    address: usize,
    placed: usize,
}

/// The bytes of our buffer between reading and writing: what one submission
/// may do this way (each place read once, however many fills take it).
const BETWEEN: u64 = 4 << 20;

/// The most steps of a submission done this way.
const MOST: usize = 12288;

/// [`MOST`], or `VICTORY_CARD_STEPS_MOST` (a [`crate::flip::Pair`] read at
/// each plan).
fn most() -> usize {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_CARD_STEPS_MOST");
    MODE.get().and_then(|v| v.trim().parse().ok()).unwrap_or(MOST)
}

/// [`BETWEEN`], or `VICTORY_CARD_BETWEEN_MB` (a [`crate::flip::Pair`] read at
/// each submission): the bytes one submission may use of the buffer between.
fn between() -> u64 {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_CARD_BETWEEN_MB");
    between_of(MODE.get())
}

fn between_of(v: Option<&str>) -> u64 {
    v.and_then(|v| v.trim().parse::<u64>().ok()).filter(|&mb| (1..=256).contains(&mb)).map_or(BETWEEN, |mb| mb << 20)
}

/// The bytes each buffer between is made with: the larger of the two arms'
/// [`between`], so either arm fits in any of them (they are made at first
/// need and kept for the run, [`POOL`]).
fn between_made() -> u64 {
    static MADE: OnceLock<u64> = OnceLock::new();
    *MADE.get_or_init(|| {
        static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_CARD_BETWEEN_MB");
        let most = std::cell::Cell::new(BETWEEN);
        MODE.either(|v| {
            most.set(most.get().max(between_of(Some(v))));
            false
        });
        most.get()
    })
}

/// Since the last line: plans made, steps asked of them, the most asked of
/// one, steps left on the CPU by `VICTORY_CARD_ASK_NARROW`, full plans made
/// after a narrow one (`=2`); and refusals by [`refusal_kind`], of the narrow
/// plan and of the full one.
/// With `=3` also: full plans made after a narrow one refused behind a copy
/// at its place, and of them those that took the steps.
static PLANS: [std::sync::atomic::AtomicU64; 7] = [const { std::sync::atomic::AtomicU64::new(0) }; 7];
const REFUSAL_KINDS: [&str; 5] = [
    "over the most steps",
    "over the buffer between",
    "a fill the card cannot be given the bytes of",
    "behind a copy at its place",
    "other",
];
static REFUSED: [[std::sync::atomic::AtomicU64; 5]; 2] = [const { [const { std::sync::atomic::AtomicU64::new(0) }; 5] }; 2];

/// How the last submission's card steps ended, for the wait that may follow
/// ([`waited`]): took it or made no plan, the narrow plan refused, found
/// nothing to take, the full plan refused, found nothing.
const NO_PLAN: u8 = 0;
const NARROW_REFUSED: u8 = 1;
const NARROW_EMPTY: u8 = 2;
const FULL_REFUSED: u8 = 3;
const FULL_EMPTY: u8 = 4;
const ENDS: [&str; 5] = ["no plan refused", "the narrow plan refused", "the narrow plan empty", "the full plan refused", "the full plan empty"];
static LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(NO_PLAN);
/// Whether the steps the card took were a narrow plan's.
static NARROW_USED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Waits for flights after card steps, and their us, by [`LAST`].
static WAITED: [(std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64); 5] =
    [const { (std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)) }; 5];

/// A submission the card's steps left waited `us` for flights.
pub(super) fn waited(us: u64) {
    let at = (LAST.load(Ordering::Relaxed) as usize).min(4);
    WAITED[at].0.fetch_add(1, Ordering::Relaxed);
    WAITED[at].1.fetch_add(us, Ordering::Relaxed);
}

/// Whether the steps the card took for this submission were a narrow plan's.
pub(super) fn narrow_used() -> bool {
    NARROW_USED.load(Ordering::Relaxed)
}

/// Which of [`REFUSAL_KINDS`] a refusal is.
fn refusal_kind(why: &str) -> usize {
    match why {
        "too many steps depend on it" => 0,
        "too much at once" => 1,
        "a fill of memory the card cannot be given the bytes of"
        | "a fill of memory the card cannot be given the bytes of reads what it writes" => 2,
        BEHIND_PLACED | READ_PENDING => 3,
        _ => 4,
    }
}

/// How a fill's bytes get where its list reads them, if the card brings
/// them.
#[derive(Clone)]
pub(super) enum FillTo {
    /// A descriptor slot that shows the fill's memory, and nothing else does
    /// (title heap, slot): it is made to show our buffer instead.
    Slot(usize, u32),
    /// A buffer the card can write, filled from its beginning.
    Buffer(ID3D12Resource),
}

/// Title memory something in the air writes: the host copy it goes through
/// (`None`: none, the bytes reach title memory when the flight lands), from,
/// to, and whether it is the destination of a copy done here.
pub(super) struct Writer {
    shadow: Option<Arc<Shadow>>,
    from: usize,
    to: usize,
    copy: bool,
}

/// What `items` of the line write.
pub(super) fn writers(items: &[Late]) -> Vec<Writer> {
    let mut out = Vec::new();
    for item in items {
        match item {
            Late::Run(flight) => {
                for (shadow, ranges) in &flight.back {
                    out.extend(ranges.iter().map(|&(from, to)| Writer {
                        shadow: Some(shadow.clone()),
                        from,
                        to,
                        copy: false,
                    }));
                }
                out.extend(flight.texture_back_ranges.iter().map(|&(from, to)| Writer {
                    shadow: None,
                    from,
                    to,
                    copy: false,
                }));
                out.extend(flight.own.iter().flat_map(Taken::copied));
            }
            Late::Write(at, _, bytes) => out.push(Writer {
                shadow: None,
                from: *at,
                to: *at + *bytes,
                copy: false,
            }),
            Late::Signal(..) => {}
        }
    }
    out
}

/// The destinations of copies done here that have not landed.
pub(super) fn copies(line: &Line) -> Vec<Writer> {
    if stage() < 2 {
        return Vec::new();
    }
    let flying = line.line.iter().filter_map(|l| match l {
        Late::Run(flight) => flight.own.as_ref(),
        _ => None,
    });
    let landing = line.landing.iter().filter(|w| w.copy).map(|w| Writer {
        shadow: w.shadow.clone(),
        ..*w
    });
    flying.flat_map(Taken::copied).chain(landing).collect()
}

/// Whether `runs` refresh another host copy of a destination in `copies`,
/// or read it in a step that flights are not waited for otherwise
/// (`Step::Host`): that reads title memory, where the copy is not yet.
pub(super) fn copied_read(copies: &[Writer], runs: &[&HostList]) -> bool {
    if copies.is_empty() {
        return false;
    }
    runs.iter().any(|list| {
        list.deferred().copies.iter().any(|step| match step {
            Step::Refresh(shadow, at, len) => copies
                .iter()
                .any(|w| w.from < *at + *len && *at < w.to && w.shadow.as_ref().is_none_or(|s| !Arc::ptr_eq(s, shadow))),
            Step::Host(_, (from, to)) => copies.iter().any(|w| w.from < *to && *from < w.to),
            Step::Plane((at, len), _) => copies.iter().any(|w| w.from < at.saturating_add(*len) && *at < w.to),
            _ => false,
        })
    })
}

/// What a step of a submission does to title memory, as the plan sees it.
/// `asked`: flights in the air stop it from being done on the CPU now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
    Copy { dst: usize, src: usize, len: usize, asked: bool },
    /// `to`: its memory can be given the bytes on the card.
    Fill { src: usize, len: usize, asked: bool, to: bool },
    /// Another read on the CPU (a texture, vertices expanded).
    Read { from: usize, to: usize, asked: bool },
    /// A refresh of a host copy (named by its address).
    Refresh { shadow: usize, from: usize, to: usize },
    /// A copy that its list does on the card ([`place`]); `from_cpu`: out of
    /// upload memory, not a source host copy on the card.
    Placed { dst: usize, src: usize, len: usize, from_cpu: bool },
    /// A shader write the lists declare (only with [`redirect_fills`]).
    GpuWrite { from: usize, to: usize },
    /// Anything, anywhere.
    Run,
}

fn meet(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

/// The bytes `d` reads and writes as a copy or a fill (empty ranges for
/// what it does not).
fn reads_writes(d: &Does) -> Option<((usize, usize), (usize, usize))> {
    match *d {
        Does::Copy { dst, src, len, .. } => Some(((src, src + len), (dst, dst + len))),
        Does::Fill { src, len, .. } => Some(((src, src + len), (0, 0))),
        _ => None,
    }
}

fn touched(ranges: &[(usize, usize)], r: (usize, usize)) -> bool {
    touches(ranges, r.0, r.1)
}

/// The steps of `does` (by place) to be done on the card, in order, each
/// with its level; or why not. All that are asked for, and every copy and
/// fill that is in the way of one that is done there: it writes what that
/// one reads or writes, or reads what it writes, whichever comes first. So
/// what is left on the CPU writes none of their bytes, and reads of them
/// only what a taken copy has not been told to write yet: bytes a step
/// ahead of it reads, in title memory as it is.
///
/// `behind`: for [`BEHIND_PLACED`], the copy at its place and the first step
/// behind it that is in its way.
///
/// Steps of a level are done together, every read before every write; a
/// step that writes what an earlier one reads or writes, or reads what it
/// writes, is of a higher level. Our list does them level by level.
#[cfg(test)]
fn plan(does: &[Does], stage: u32, by_order: bool, behind: &mut Option<(usize, usize)>) -> Result<Vec<(usize, u32)>, &'static str> {
    plan_with(does, stage, by_order, behind, None)
}

/// [`plan`]; with `redirects` (and `by_order`), a fill behind a copy at its
/// place reads the copy's source where [`redirect_fills`] lets it: its
/// [`Redirect`] goes in `redirects` (by place in `does`), and its level is
/// found by what it reads then. Ported from Vice-Tay df01b38b (GPL-3.0).
fn plan_with(
    does: &[Does],
    stage: u32,
    by_order: bool,
    behind: &mut Option<(usize, usize)>,
    mut redirects: Option<&mut Vec<Option<Redirect>>>,
) -> Result<Vec<(usize, u32)>, &'static str> {
    let takes = |d: &Does| match *d {
        Does::Copy { .. } if stage < 2 => Err("a buffer copy (VICTORY_CARD_STEPS=2 does it on the card)"),
        Does::Fill { to: false, .. } => Err("a fill of memory the card cannot be given the bytes of"),
        _ => Ok(()),
    };
    let mut taken = vec![false; does.len()];
    // The copies and fills that can be taken: what each round looks at
    // (`VICTORY_PLAN_INDEX=1`, a [`crate::flip::Pair`] read at each plan; 0, the
    // default, looks at every step each round). The same steps are found.
    let movable: Option<Vec<usize>> = plan_index().then(|| {
        does.iter().enumerate().filter(|(_, d)| matches!(d, Does::Copy { .. } | Does::Fill { to: true, .. })).map(|(i, _)| i).collect()
    });
    let (mut read, mut written) = (Vec::new(), Vec::new());
    let mut more = Vec::new();
    for (i, d) in does.iter().enumerate() {
        match *d {
            Does::Run => return Err("a step of ours runs"),
            Does::Read { asked: true, .. } => return Err("a texture reads it"),
            Does::Copy { asked: true, .. } | Does::Fill { asked: true, .. } => more.push(i),
            _ => {}
        }
    }
    while !more.is_empty() {
        // (Joined once for the round: one by one the 2,800 fills of a frame
        // sorted the ranges each time, 16 ms of the submitting thread.)
        let (mut reads, mut writes) = (Vec::new(), Vec::new());
        for i in std::mem::take(&mut more) {
            takes(&does[i])?;
            taken[i] = true;
            if let Some((r, w)) = reads_writes(&does[i]) {
                if w.0 < w.1 && meet(r, w) {
                    return Err("a copy onto itself");
                }
                reads.push(r);
                writes.push(w);
            }
        }
        join_ranges(&mut read, reads);
        if writes.iter().any(|w| w.0 < w.1) {
            join_ranges(&mut written, writes);
        }
        if taken.iter().filter(|t| **t).count() > most() {
            return Err("too many steps depend on it");
        }
        // (`VICTORY_PLAN_INDEX`: only the copies and fills that can be taken,
        // found once, not every step of the submission at each round.)
        let (mut by_index, mut by_all);
        let each: &mut dyn Iterator<Item = usize> = match &movable {
            Some(movable) => {
                by_index = movable.iter().copied();
                &mut by_index
            }
            None => {
                by_all = 0..does.len();
                &mut by_all
            }
        };
        for i in each {
            let d = &does[i];
            // A fill that cannot be taken is looked at below.
            if taken[i] || matches!(d, Does::Fill { to: false, .. }) {
                continue;
            }
            if let Some((r, w)) = reads_writes(d)
                && (touched(&written, r) || touched(&written, w) || touched(&read, w))
            {
                more.push(i);
            }
        }
        crate::cuts::add(crate::cuts::C::PlanRounds, 1);
    }
    // A copy at its place in a list comes after what is done in front of all
    // of them: as it should after the steps ahead of it, but not after those
    // behind it that read or write its bytes.
    if let Some(r) = redirects.as_deref_mut() {
        *r = vec![None; does.len()];
    }
    for (p, d) in does.iter().enumerate() {
        if let Does::Placed { dst, src, len, from_cpu } = *d
            && (touched(&read, (dst, dst + len)) || touched(&written, (dst, dst + len)) || touched(&written, (src, src + len)))
        {
            let (to, from) = ((dst, dst + len), (src, src + len));
            let in_the_way = |i: usize| {
                reads_writes(&does[i]).is_some_and(|(r, w)| meet(r, to) || w.0 < w.1 && (meet(w, to) || meet(w, from)))
            };
            let Some(redirected) = redirects.as_deref_mut().filter(|_| by_order) else {
                let found = (p + 1..does.len()).find(|&i| taken[i] && in_the_way(i));
                *behind = found.map(|i| (p, i));
                if !by_order || found.is_some() {
                    return Err(BEHIND_PLACED);
                }
                continue;
            };
            // (`redirect_fills`, Vice-Tay df01b38b.) Nothing ahead of the copy
            // in the submission writes its source, nor any buffer copy of it.
            let src_clean = || {
                !does.iter().enumerate().any(|(k, step)| match *step {
                    Does::Copy { dst: cd, len: cl, .. } => meet((cd, cd + cl), from),
                    Does::Placed { dst: pd, len: pl, .. } if k < p => meet((pd, pd + pl), from),
                    Does::GpuWrite { from: gf, to: gt } if k < p => meet((gf, gt), from),
                    _ => false,
                })
            };
            let mut src_checked: Option<bool> = None;
            // What stands between the copy and the step looked at, gathered
            // on the way: the later copies at their places, and what else
            // writes title memory there. (A copy at its place notes the list
            // written, `HostList::place_copy`: a shader write behind it is
            // declared again as a `Step::GpuWrite` behind it.)
            let mut later_placed: Vec<(usize, usize)> = Vec::new();
            let mut writes_between: Vec<(usize, usize)> = Vec::new();
            for r in p + 1..does.len() {
                if taken[r] && in_the_way(r) {
                    *behind = Some((p, r));
                    let Does::Fill { src: f_src, len: f_len, .. } = does[r] else {
                        return Err(BEHIND_PLACED);
                    };
                    let f_range = (f_src, f_src + f_len);
                    // A later copy at its place over the fill's bytes stands
                    // in for this one if it covers all of them (it is looked
                    // at when the loop comes to it).
                    if let Some(&(ld, le)) = later_placed.iter().rev().find(|&&later| meet(later, f_range)) {
                        if f_src >= ld && f_src + f_len <= le {
                            continue;
                        }
                        return Err(BEHIND_PLACED);
                    }
                    let inside = f_src >= dst && f_src + f_len <= dst + len;
                    let dst_clean_between = !writes_between.iter().any(|&w| meet(w, f_range));
                    if from_cpu || !inside || !dst_clean_between || !*src_checked.get_or_insert_with(src_clean) {
                        return Err(BEHIND_PLACED);
                    }
                    redirected[r] = Some(Redirect { address: src + (f_src - dst), placed: p });
                    continue;
                }
                match does[r] {
                    Does::Placed { dst: pd, len: pl, .. } => later_placed.push((pd, pd + pl)),
                    Does::Copy { dst: cd, len: cl, .. } => writes_between.push((cd, cd + cl)),
                    Does::GpuWrite { from: gf, to: gt } => writes_between.push((gf, gt)),
                    _ => {}
                }
            }
            *behind = None;
        }
    }
    let order: Vec<usize> = (0..does.len()).filter(|&i| taken[i]).collect();
    // What stays on the CPU and reads what an earlier taken copy writes
    // would read it too early.
    let mut behind: Vec<(usize, usize)> = Vec::new();
    for (i, d) in does.iter().enumerate() {
        if taken[i] {
            if let Some((_, w)) = reads_writes(d)
                && w.0 < w.1
            {
                join_ranges(&mut behind, [w]);
            }
            continue;
        }
        match *d {
            Does::Read { from, to, .. } if touched(&behind, (from, to)) => {
                return Err("a texture or expanded vertices read what it writes");
            }
            Does::Fill { src, len, .. } if touched(&behind, (src, src + len)) => {
                return Err("a fill of memory the card cannot be given the bytes of reads what it writes");
            }
            _ => {}
        }
    }
    // What a step reads, as a fill read through a copy's source reads it.
    let redirects = redirects.as_deref();
    let reads_writes = |i: usize| {
        let (r, w) = reads_writes(&does[i])?;
        match redirects.and_then(|all| all[i]) {
            Some(Redirect { address, .. }) => Some(((address, address + (r.1 - r.0)), w)),
            None => Some((r, w)),
        }
    };
    let mut out: Vec<(usize, u32)> = Vec::with_capacity(order.len());
    // The copies among them, which alone put others behind them or have to
    // stand behind others.
    let mut copies: Vec<usize> = Vec::new();
    for &i in &order {
        let Some((r, w)) = reads_writes(i) else {
            continue;
        };
        let writes = w.0 < w.1;
        let mut level = 0;
        // Behind what writes what this reads or writes, and, if this
        // writes, behind what reads it.
        let ahead: Box<dyn Iterator<Item = usize>> =
            if writes { Box::new(0..out.len()) } else { Box::new(copies.iter().copied()) };
        for k in ahead {
            let (j, at): (usize, u32) = out[k];
            let Some((jr, jw)) = reads_writes(j) else {
                continue;
            };
            if at >= level && (meet(jw, r) || meet(jw, w) || meet(jr, w)) {
                level = at + 1;
            }
        }
        if writes {
            copies.push(out.len());
        }
        out.push((i, level));
    }
    Ok(out)
}

/// See [`plan`]'s `movable`.
fn plan_index() -> bool {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_PLAN_INDEX");
    MODE.get().is_some_and(|v| v.trim() == "1")
}

/// With [`placed_readers_wait`] (Vice-Tay df01b38b, 44a942b5): the first step
/// left on the CPU by `chosen` (in order of place) that reads the destination
/// of a copy at its place whose source or destination flights writing
/// `written` may write (behind the copy, or anywhere with
/// [`place::readers_before_copy`]) and that `stop` stops at, as (the copy, the
/// step); or a copy at its place out of upload memory whose source they may
/// write, as (it, it). Such a copy does not put its bytes into title memory
/// while the submission is prepared ([`place::Placed::prepare`]).
fn remaining_cpu_reader(
    does: &[Does],
    chosen: &[(usize, u32)],
    written: &[(usize, usize)],
    readers_before_copy: bool,
    mut stop: impl FnMut(usize) -> bool,
) -> Option<(usize, usize)> {
    let mut pending = Vec::new();
    for (i, step) in does.iter().enumerate() {
        if let Does::Placed { dst, src, len, from_cpu } = *step {
            let source_pending = touches(written, src, src + len);
            if from_cpu && source_pending {
                return Some((i, i));
            }
            if source_pending || touches(written, dst, dst + len) {
                pending.push((i, (dst, dst + len)));
            }
        }
    }
    if pending.is_empty() {
        return None;
    }
    // (The plan is in order of place.)
    let mut chosen = chosen.iter().peekable();
    for (i, step) in does.iter().enumerate() {
        if chosen.next_if(|c| c.0 == i).is_some() {
            continue;
        }
        let read = match *step {
            Does::Copy { src, len, .. } | Does::Fill { src, len, .. } | Does::Placed { src, len, from_cpu: true, .. } => (src, src + len),
            Does::Read { from, to, .. } => (from, to),
            _ => continue,
        };
        if let Some(&(placed, _)) = pending.iter().find(|&&(placed, dst)| (readers_before_copy || placed < i) && meet(read, dst))
            && stop(i)
        {
            return Some((placed, i));
        }
    }
    None
}

/// Whether the fill at `step` can be given its bytes on the card and the
/// last copy at its place ahead of it over its bytes reads a host copy on the
/// card and covers all of them (Vice-Tay 44a942b5 `can_promote_fill`).
fn can_promote_fill(does: &[Does], step: usize) -> bool {
    let Does::Fill { src, len, to: true, .. } = does[step] else {
        return false;
    };
    if len == 0 {
        return false;
    }
    let read = (src, src + len);
    let previous = does[..step].iter().rev().find(|d| matches!(**d, Does::Placed { dst, len, .. } if meet(read, (dst, dst + len))));
    matches!(previous, Some(Does::Placed { dst, len, from_cpu: false, .. }) if *dst <= read.0 && read.1 <= *dst + *len)
}

/// [`plan_with`], with the fills that read a copy at its place's source when
/// `redirect` ([`redirect_fills`] under [`placed_order`]), and refused for
/// [`READ_PENDING`] when `readers` ([`placed_readers_wait`]) or `redirect`:
/// the plan and the redirects by place (empty without `redirect`). With
/// `retry` and `redirect`, a plan refused so is made again with the fills
/// [`retry_fills`] adds (counted).
#[allow(clippy::too_many_arguments)]
fn plan_checked(
    does: &[Does],
    written: &[(usize, usize)],
    stage: u32,
    by_order: bool,
    redirect: bool,
    readers: bool,
    retry: bool,
    behind: &mut Option<(usize, usize)>,
) -> Result<(Vec<(usize, u32)>, Vec<Option<Redirect>>), &'static str> {
    let mut redirects = Vec::new();
    let chosen = plan_with(does, stage, by_order, behind, redirect.then_some(&mut redirects))?;
    if (readers || redirect)
        && !chosen.is_empty()
        && let Some(reader) = remaining_cpu_reader(does, &chosen, written, place::readers_before_copy(), |_| true)
    {
        if retry
            && redirect
            && let Some((again, promoted)) = retry_fills(does, &chosen, written, stage, by_order)
        {
            PLACED[2].fetch_add(promoted, Ordering::Relaxed);
            return Ok(again);
        }
        *behind = Some(reader);
        return Err(READ_PENDING);
    }
    Ok((chosen, redirects))
}

/// After [`READ_PENDING`] of `chosen` with `redirect`: the fills it left on
/// the CPU that read a copy at its place still decided by flights asked of
/// the card as well, if every such reader is a fill [`can_promote_fill`] lets
/// go there and each is then read through a copy's source; the plan, its
/// redirects, and how many fills were added (Vice-Tay 44a942b5
/// `retry_cpu_fills`).
fn retry_fills(
    does: &[Does],
    chosen: &[(usize, u32)],
    written: &[(usize, usize)],
    stage: u32,
    by_order: bool,
) -> Option<((Vec<(usize, u32)>, Vec<Option<Redirect>>), u64)> {
    let mut promoted = Vec::new();
    let still = remaining_cpu_reader(does, chosen, written, place::readers_before_copy(), |i| {
        if matches!(does[i], Does::Fill { asked: false, .. }) && can_promote_fill(does, i) {
            promoted.push(i);
            false
        } else {
            true
        }
    });
    if still.is_some() || promoted.is_empty() {
        return None;
    }
    let mut retry = does.to_vec();
    for &i in &promoted {
        if let Does::Fill { asked, .. } = &mut retry[i] {
            *asked = true;
        }
    }
    let (chosen, redirects) = plan_checked(&retry, written, stage, by_order, true, true, false, &mut None).ok()?;
    let all = promoted.iter().all(|&i| chosen.binary_search_by_key(&i, |c| c.0).is_ok() && redirects[i].is_some());
    all.then_some(((chosen, redirects), promoted.len() as u64))
}

/// Before a fill is read through the source of the copy at its place that is
/// `step` (its list by address, its place in it): the copy was recorded out
/// of `resolved`, the host copy the plan reads, and neither its source nor
/// its destination is title memory shown at another address (Vice-Tay
/// df01b38b `verify_redirect`).
fn verify_redirect(runs: &[&HostList], step: (usize, usize), resolved: &Arc<Shadow>) -> Result<(), &'static str> {
    let list = runs
        .iter()
        .find(|l| std::ptr::from_ref::<HostList>(l) as usize == step.0)
        .ok_or("the placed copy's recorded list is missing")?;
    let (src, dst, len) = {
        let deferred = list.deferred();
        let Some(Step::Placed(placed)) = deferred.copies.get(step.1) else {
            return Err("the placed copy's recorded step is missing");
        };
        if !placed.source.as_ref().is_some_and(|source| Arc::ptr_eq(source, resolved)) {
            return Err("a redirected fill would read a different host copy than the placed copy");
        }
        // (Ours: shader writes the lists do not declare would pass the plan's
        // checks unseen, `VICTORY_WC_NO_BACK`, `VICTORY_NO_BACK_PROT`.)
        if resolved.writes_undeclared() || placed.shadow.writes_undeclared() {
            return Err("a redirected fill depends on a host copy whose shader writes are not declared");
        }
        (placed.src, placed.dst, placed.len)
    };
    let _mapping = crate::watch::title_memory_reading_now().ok_or("title memory is being remapped while redirecting a fill")?;
    if crate::inplace::has_alias(src, src + len) || crate::inplace::has_alias(dst, dst + len) {
        return Err("a redirected fill depends on a placed copy of aliased title memory");
    }
    Ok(())
}

/// Whether a refresh of `does` brings a host copy other than `shadow` up to
/// date in `[from, to)`.
fn elsewhere(does: &[Does], shadow: usize, from: usize, to: usize) -> bool {
    does.iter().any(|d| match *d {
        Does::Refresh { shadow: s, from: a, to: b } => s != shadow && meet((a, b), (from, to)),
        _ => false,
    })
}

/// The host copy that holds `[from, to)` on the card once what `writers`
/// write is there: the one they all write it through, or without any the
/// one shaders would be given.
fn holder(writers: &[Writer], from: usize, to: usize) -> Result<Arc<Shadow>, &'static str> {
    let mut found: Option<&Arc<Shadow>> = None;
    for w in writers.iter().filter(|w| meet((w.from, w.to), (from, to))) {
        match (&w.shadow, found) {
            (None, _) => return Err("a read-back or a value behind a flight is written there"),
            (Some(s), Some(f)) if !Arc::ptr_eq(s, f) => return Err("flights write it through two host copies"),
            (Some(s), _) => found = Some(s),
        }
    }
    let shadow = match found {
        Some(s) => s.clone(),
        None => crate::shadow::find(from as u64, (to - from) as u64).ok_or("no host copy of it")?,
    };
    let (start, len) = shadow.span();
    if shadow.in_place() || (from as u64) < start || to as u64 > start + len {
        return Err("no host copy holds all of it");
    }
    Ok(shadow)
}

/// What the steps of `runs` do, and which step each is (its list by address,
/// its place in it). `written`: what flights may write. `gpu_writes`: the
/// shader writes the lists declare are steps too ([`redirect_fills`]).
fn does_of(written: &[(usize, usize)], runs: &[&HostList], narrow: bool, gpu_writes: bool) -> (Vec<Does>, Vec<(usize, usize)>) {
    let began = std::time::Instant::now();
    let mut does = Vec::new();
    // Which step each is. One list's lock at a time: a submission may
    // name a list twice.
    let mut steps = Vec::new();
    // Room for every step first (`VICTORY_DOES_ROOM`, a `crate::flip::Pair`
    // read at each call; 0, the default, grows them one push at a time: some
    // 0.4 ms a frame of the submitting thread in reallocations, cf-base).
    static ROOM: crate::flip::Pair = crate::flip::Pair::new("VICTORY_DOES_ROOM");
    if ROOM.get().is_some_and(|v| v.trim() == "1") {
        let all: usize = runs.iter().map(|list| list.deferred().copies.len()).sum();
        does.reserve(all);
        steps.reserve(all);
    }
    // `narrow` (`VICTORY_CARD_ASK_NARROW`): what the CPU may read now as the
    // skip of `VICTORY_READ_UNLANDED` lets it is not asked of the card.
    let mut left = 0u64;
    for list in runs {
        for (i, step) in list.deferred().copies.iter().enumerate() {
            let mut d = match step {
                &Step::Copy(dst, src, len) => Does::Copy {
                    dst,
                    src,
                    len,
                    asked: copy_blocked(written, dst, src, len).is_some(),
                },
                Step::Fill(_, src, len, to) => Does::Fill {
                    src: *src,
                    len: *len,
                    asked: read_blocked(written, *src, *len),
                    to: to.is_some(),
                },
                Step::Texture(staging) => {
                    let (at, len) = staging.memory();
                    Does::Read {
                        from: at,
                        to: at + len,
                        asked: touches(written, at, at + len),
                    }
                }
                &Step::Plane((at, len), _) => Does::Read {
                    from: at,
                    to: at.saturating_add(len),
                    asked: touches(written, at, at.saturating_add(len)),
                },
                &Step::Host(_, (from, to)) if from < to => Does::Read { from, to, asked: false },
                Step::Refresh(shadow, at, len) => Does::Refresh {
                    shadow: Arc::as_ptr(shadow) as usize,
                    from: *at,
                    to: *at + *len,
                },
                Step::RawCopy { .. } => Does::Run,
                Step::Placed(p) => Does::Placed { dst: p.dst, src: p.src, len: p.len, from_cpu: p.reads_upload() },
                &Step::GpuWrite(_, address, len) if gpu_writes && len > 0 => Does::GpuWrite { from: address, to: address + len },
                Step::GpuWrite(..) | Step::Host(..) => continue,
            };
            if narrow
                && let Does::Copy { asked: a, .. } | Does::Fill { asked: a, .. } | Does::Read { asked: a, .. } = &mut d
                && *a
                && readwait::left_on_cpu(step, written)
            {
                *a = false;
                left += 1;
            }
            does.push(d);
            steps.push((std::ptr::from_ref::<HostList>(list) as usize, i));
        }
    }
    if left > 0 {
        PLANS[3].fetch_add(left, Ordering::Relaxed);
    }
    crate::cuts::add(crate::cuts::C::DoesNs, began.elapsed().as_nanos() as u64);
    (does, steps)
}

/// With flights in the air: before which of `runs` the submission is cut so
/// that what reads or writes the bytes of a copy at its place in an earlier
/// list ([`BEHIND_PLACED`]) is done on the card in front of a submission of
/// its own, behind that copy.
pub(super) fn cut_for(runs: &[&HostList]) -> Option<usize> {
    if stage() == 0 || !relay_exact() || !placed_order() || runs.len() < 2 {
        return None;
    }
    // (Most submissions have none.)
    let first = runs.iter().position(|l| l.deferred().copies.iter().any(|s| matches!(s, Step::Placed(_))))?;
    if first + 1 == runs.len() {
        return None;
    }
    let written = line().written.clone();
    blocked_by(&written, runs, false)?;
    // (Read once: the steps and the plan go by the same value.)
    let redirect = redirect_fills();
    let (does, steps) = does_of(&written, runs, readwait::ask_narrow() > 0, redirect);
    let mut behind = None;
    let planned = plan_checked(&does, &written, stage(), true, redirect, placed_readers_wait() || redirect, false, &mut behind);
    if !matches!(planned, Err(BEHIND_PLACED | READ_PENDING)) {
        return None;
    }
    let (placed, reader) = behind?;
    let place = |i: usize| runs.iter().position(|l| std::ptr::from_ref::<HostList>(l) as usize == steps[i].0);
    let cut = place(placed)? + 1;
    (place(reader)? >= cut).then_some(cut)
}

/// Whether every page of `[from, to)` can be read (through the kernel:
/// asking Windows walks the page tables, milliseconds in the title's heap).
/// `known`: pages that could be, of the same submission: its fills' places
/// lie eight to a page, and each was read whole to find out.
fn mapped(from: usize, to: usize, known: &mut HashMap<usize, ()>) -> bool {
    const PAGE: usize = 4096;
    let keep = probe_keep();
    (from / PAGE..to.div_ceil(PAGE)).all(|page| {
        known.contains_key(&page) || {
            // `VICTORY_PROBE_KEEP`: pages found readable earlier in the frame,
            // by another submission's steps.
            let was_kept = keep > 0 && kept(page, false);
            if was_kept {
                crate::cuts::add(crate::cuts::C::ProbeRepeat, 1);
            }
            if was_kept && keep == 1 {
                crate::cuts::add(crate::cuts::C::ProbeKept, 1);
                known.insert(page, ());
                return true;
            }
            crate::cuts::add(crate::cuts::C::StepProbes, 1);
            let there = read_into((page * PAGE).max(from) as *const u8, &mut [0]);
            if was_kept && !there {
                crate::cuts::add(crate::cuts::C::ProbeKeptGone, 1);
            }
            if there {
                known.insert(page, ());
                if keep > 0 {
                    if !was_kept {
                        crate::cuts::add(crate::cuts::C::ProbeDistinct, 1);
                    }
                    let _ = kept(page, true);
                }
            }
            there
        }
    })
}

/// Whether the steps done on the card take a page found readable earlier in
/// the frame for readable (`VICTORY_PROBE_KEEP`, a [`crate::flip::Pair`] read
/// at each look): 1 does; 2 reads it all the same and counts the kept pages
/// that could not be read (must be 0); 0, the default, reads each page once a
/// submission. What is kept goes at the next frame.
fn probe_keep() -> u8 {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_PROBE_KEEP");
    MODE.get().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

/// The pages found readable this frame ([`probe_keep`]): whether `page` is
/// one; with `put`, it is one from now on.
fn kept(page: usize, put: bool) -> bool {
    static KEPT: Mutex<(u64, Option<HashMap<usize, ()>>)> = Mutex::new((0, None));
    let frame = crate::frame::current();
    let mut k = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    if k.0 != frame {
        *k = (frame, None);
    }
    let pages = k.1.get_or_insert_with(HashMap::default);
    if put {
        pages.insert(page, ());
        true
    } else {
        pages.contains_key(&page)
    }
}

/// A table by addresses and numbers of ours.
type HashMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<AddressHash>>;

/// Whether [`Host::card_steps`] takes where the chosen fills' bytes go under
/// one lock of each list (`VICTORY_FILL_TO_ONCE`, a [`crate::flip::Pair`] read
/// at each submission): 1 does; 2 does and takes each again as before,
/// counting those that differ (`crate::cuts`: must be 0; the old one is used);
/// 0, the default, takes each under a lock of its own ([`fill_to`]).
fn fill_to_once() -> u8 {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_FILL_TO_ONCE");
    MODE.get().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

/// [`fill_to`] of each chosen fill of `does`, by its step: each list's lock
/// once.
fn fill_tos(
    runs: &[&HostList],
    chosen: &[(usize, u32)],
    steps: &[(usize, usize)],
    does: &[Does],
) -> HashMap<(usize, usize), Option<FillTo>> {
    let mut out: HashMap<(usize, usize), Option<FillTo>> = HashMap::default();
    for list in runs {
        let at = std::ptr::from_ref::<HostList>(list) as usize;
        if out.keys().any(|k| k.0 == at) {
            continue;
        }
        let deferred = list.deferred();
        for &(i, _) in chosen {
            if steps[i].0 != at || !matches!(does[i], Does::Fill { .. }) {
                continue;
            }
            let to = match deferred.copies.get(steps[i].1) {
                Some(Step::Fill(_, _, _, to)) => to.clone(),
                _ => None,
            };
            out.insert(steps[i], to);
        }
    }
    out
}

/// Whether two of [`fill_to`]'s answers are the same.
fn same_fill_to(a: &Option<FillTo>, b: &Option<FillTo>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(FillTo::Slot(h, i)), Some(FillTo::Slot(g, j))) => h == g && i == j,
        (Some(FillTo::Buffer(x)), Some(FillTo::Buffer(y))) => x.as_raw() == y.as_raw(),
        _ => false,
    }
}

/// The parts of [`Host::take_steps`] timed for the cuts' line: the steps
/// looked at, the plan, what flights write gathered, the ops (what holds the
/// bytes, where they go), the list recorded.
const P_DOES: usize = 0;
const P_PLAN: usize = 1;
const P_WRITERS: usize = 2;
const P_OPS: usize = 3;
const P_LIST: usize = 4;

struct Phases(std::time::Instant);

impl Phases {
    fn begin() -> Phases {
        Phases(std::time::Instant::now())
    }

    fn next(&mut self, part: usize) {
        use crate::cuts::C;
        let now = std::time::Instant::now();
        let which = [C::StepDoesNs, C::StepPlanNs, C::StepWritersNs, C::StepOpsNs, C::StepListNs][part];
        crate::cuts::add(which, (now - self.0).as_nanos() as u64);
        self.0 = now;
    }
}
/// Where the bytes of the fill that is `step` (its list by address, its place
/// in it) go.
fn fill_to(runs: &[&HostList], step: (usize, usize)) -> Option<FillTo> {
    let list = runs.iter().find(|l| std::ptr::from_ref::<HostList>(l) as usize == step.0)?;
    match list.deferred().copies.get(step.1)? {
        Step::Fill(_, _, _, to) => to.clone(),
        _ => None,
    }
}

/// A step done on the card.
struct Op {
    from: (Arc<Shadow>, usize),
    len: usize,
    /// Its place in the buffer between.
    at: u64,
    level: u32,
    to: To,
}

enum To {
    /// A host copy, and the title address.
    Copy(Arc<Shadow>, usize),
    /// A descriptor slot (title heap, slot).
    Slot(usize, u32),
    /// A buffer's beginning.
    Buffer(ID3D12Resource),
}

/// Records a level of what [`stage`] describes into `list` (open): `reads`
/// are copied into `between` (source, offset in it, offset in `between`,
/// bytes), then `writes` out of it (destination, offset in it, offset in
/// `between`, bytes). `between` is left readable as constants (and must be
/// so, unless this is the `first` level), the others in the common state,
/// as the submission's lists expect them.
fn record(
    first: bool,
    list: &ID3D12GraphicsCommandList,
    between: &ID3D12Resource,
    reads: &[(&ID3D12Resource, u64, u64, u64)],
    writes: &[(&ID3D12Resource, u64, u64, u64)],
) {
    let common = D3D12_RESOURCE_STATE_COMMON;
    let (source, dest) = (D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
    let mut sources: Vec<&ID3D12Resource> = Vec::new();
    let mut dests: Vec<&ID3D12Resource> = Vec::new();
    for (all, list) in [(reads, &mut sources), (writes, &mut dests)] {
        for &(buffer, ..) in all {
            if !list.iter().any(|b| b.as_raw() == buffer.as_raw()) {
                list.push(buffer);
            }
        }
    }
    let both = |b: &ID3D12Resource| dests.iter().any(|d| d.as_raw() == b.as_raw());
    let constants = source | D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER;
    let mut barriers = vec![transition(between, dest, constants)];
    barriers.extend(sources.iter().map(|b| transition(b, source, if both(b) { dest } else { common })));
    let done: Vec<D3D12_RESOURCE_BARRIER> = dests.iter().map(|b| transition(b, dest, common)).collect();
    // SAFETY: an open list; live buffers, and the callers' ranges lie in
    // them. The buffers start in the common state (the list is the first of
    // its call) and are promoted by their first use.
    unsafe {
        if first {
            // What earlier lists' shaders wrote, first.
            list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                        pResource: std::mem::ManuallyDrop::new(None),
                    }),
                },
            }]);
        } else {
            list.ResourceBarrier(&[transition(between, constants, dest)]);
        }
        for (buffer, offset, at, len) in joined(reads) {
            list.CopyBufferRegion(between, at, buffer, offset, len);
        }
        list.ResourceBarrier(&barriers);
        for (buffer, offset, at, len) in joined(writes) {
            list.CopyBufferRegion(buffer, offset, between, at, len);
        }
        if !done.is_empty() {
            list.ResourceBarrier(&done);
        }
    }
}

/// `VICTORY_STEPS_JOINED` (a `crate::flip::Pair` read at each level recorded;
/// default 0): `1` = copies of a level that follow one another in the same
/// buffer, each beginning where the one before it ends in both the buffer and
/// the buffer between, are recorded as one `CopyBufferRegion` (the same bytes
/// go to the same places; fills of constants lie next to each other in the
/// title's ring and in the buffer between, at multiples of 256 bytes); `2` =
/// recorded one by one as before, the copies that would be joined counted.
/// A call into the runtime is ~0.15 us; "steps on the card: the list" was
/// 0.85 ms a frame, of which the copies' recording 0.4 ms (cf-base sampler).
fn steps_joined() -> u8 {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_STEPS_JOINED");
    MODE.get().and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

/// Copies recorded and copies that were (or, with `2`, would be) joined to
/// the one before them, since the last line.
static JOINED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// `copies` (buffer, offset in it, offset in the buffer between, bytes) as
/// recorded ([`steps_joined`]): next ones that continue one another joined.
fn joined<'a>(copies: &[(&'a ID3D12Resource, u64, u64, u64)]) -> Vec<(&'a ID3D12Resource, u64, u64, u64)> {
    let mode = steps_joined();
    let mut out: Vec<(&ID3D12Resource, u64, u64, u64)> = Vec::with_capacity(copies.len());
    let mut joins = 0u64;
    for &(buffer, offset, at, len) in copies {
        if let Some(last) = out.last_mut()
            && last.0.as_raw() == buffer.as_raw()
            && last.1 + last.3 == offset
            && last.2 + last.3 == at
        {
            joins += 1;
            if mode == 1 {
                last.3 += len;
                continue;
            }
        }
        out.push((buffer, offset, at, len));
    }
    JOINED[0].fetch_add(copies.len() as u64, Ordering::Relaxed);
    JOINED[1].fetch_add(joins, Ordering::Relaxed);
    out
}

/// [`JOINED`], taken: copies, joined.
fn joined_stats() -> [u64; 2] {
    [0, 1].map(|i| JOINED[i].swap(0, Ordering::Relaxed))
}

/// The list in front of a submission's, and its buffer ([`BETWEEN`] bytes).
struct Own {
    list: HostList,
    between: ID3D12Resource,
}

// SAFETY: D3D12 objects are free-threaded, and the list is touched by one
// thread at a time (the submitting one until it is sent, then the one that
// lands it, then nobody until it is taken out of `POOL`).
unsafe impl Send for Own {}

/// Those that have landed: closed, their steps dropped.
static POOL: Mutex<Vec<Own>> = Mutex::new(Vec::new());

/// Since the last frame-rate line: fills and copies done on the card, their
/// bytes, and submissions that waited instead, refused by a check.
static DONE: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What [`Host::card_steps`] took off a submission: the list that does it,
/// for the submission to run first, and the steps the CPU leaves out (their
/// list by address, their place in it).
pub(super) struct Taken {
    own: Own,
    steps: std::collections::HashSet<(usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    copied: Vec<(Arc<Shadow>, usize, usize)>,
}

impl Taken {
    pub(super) fn list(&self) -> &HostList {
        &self.own.list
    }

    /// Whether step `i` of `list` is done by this.
    pub(super) fn takes(&self, list: &HostList, i: usize) -> bool {
        self.steps.contains(&(std::ptr::from_ref(list) as usize, i))
    }

    /// The title memory its copies on the card write (`super::stages`: what a
    /// submission prepared behind it may not read before it is in the line).
    pub(super) fn copied_ranges(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.copied.iter().map(|(_, from, to)| (*from, *to))
    }

    fn copied(&self) -> impl Iterator<Item = Writer> {
        self.copied.iter().map(|(shadow, from, to)| Writer {
            shadow: Some(shadow.clone()),
            from: *from,
            to: *to,
            copy: true,
        })
    }

    /// The submission has run and landed: the list and its buffer are free.
    pub(super) fn landed(self) {
        // The host copies its steps held go; its commands stay until the
        // next use resets it.
        drop(std::mem::take(&mut *self.own.list.deferred()));
        POOL.lock().unwrap_or_else(|e| e.into_inner()).push(self.own);
    }
}

impl Host {
    /// With flights in the air: if what keeps `runs` from being prepared
    /// now is reads of title memory that can all be done on the card
    /// ([`stage`]), the list that does them. `None` if nothing is in the
    /// way or the old wait is due. Under the submission lock.
    pub(super) fn card_steps(&self, runs: &[&HostList]) -> Option<Taken> {
        LAST.store(NO_PLAN, Ordering::Relaxed);
        if stage() == 0 || !relay_exact() {
            return None;
        }
        let (written, copies) = {
            let line = line();
            if line.written.is_empty() {
                return None;
            }
            (line.written.clone(), copies(&line))
        };
        let looked = crate::timeline::span("steps on the card: whether in the way");
        blocked_by(&written, runs, false)?;
        let read = copied_read(&copies, runs);
        looked.end();
        let taken = if read {
            let why = "a copy done on the card is read through another host copy";
            LAST.store(FULL_REFUSED, Ordering::Relaxed);
            REFUSED[1][refusal_kind(why)].fetch_add(1, Ordering::Relaxed);
            Err(why)
        } else {
            self.take_steps(&written, runs)
        };
        match taken {
            Ok(taken) => taken,
            Err(why) => {
                DONE[3].fetch_add(1, Ordering::Relaxed);
                readwait::steps_refused(why);
                #[cfg(feature = "diagnostics")]
                refused(why);
                let _ = why;
                None
            }
        }
    }

    /// [`Host::take_steps_as`] with the plan [`readwait::ask_narrow`] asks for:
    /// 0 the full one; 1 the narrow one; 2 the narrow one, and the full one
    /// if that refuses or finds nothing to take (as with 0 then), except
    /// behind a copy at its place; 3 as 2, there too.
    fn take_steps(&self, written: &[(usize, usize)], runs: &[&HostList]) -> Result<Option<Taken>, &'static str> {
        let narrow = readwait::ask_narrow();
        NARROW_USED.store(false, Ordering::Relaxed);
        if narrow > 0 {
            let r = self.take_steps_as(written, runs, true);
            match &r {
                Ok(Some(_)) => {
                    NARROW_USED.store(true, Ordering::Relaxed);
                    LAST.store(NO_PLAN, Ordering::Relaxed);
                    return r;
                }
                Ok(None) => LAST.store(NARROW_EMPTY, Ordering::Relaxed),
                Err(why) => {
                    REFUSED[0][refusal_kind(why)].fetch_add(1, Ordering::Relaxed);
                    LAST.store(NARROW_REFUSED, Ordering::Relaxed);
                }
            }
            // (The full plan takes all the narrow one takes, and more: it is
            // behind the copy at its place too.)
            // With 3 it is made all the same, and counted: whether it ever
            // takes what the narrow one was refused for.
            let behind = matches!(r.as_ref().err(), Some(&BEHIND_PLACED | &READ_PENDING));
            if narrow == 1 || narrow == 2 && behind {
                return r;
            }
            PLANS[4].fetch_add(1, Ordering::Relaxed);
            if behind {
                PLANS[5].fetch_add(1, Ordering::Relaxed);
                let r = self.take_steps_as(written, runs, false);
                if matches!(r, Ok(Some(_))) {
                    PLANS[6].fetch_add(1, Ordering::Relaxed);
                }
                ended(&r);
                return r;
            }
        }
        let r = self.take_steps_as(written, runs, false);
        ended(&r);
        r
    }
}

/// How the full plan `r` ended, for [`LAST`] and [`REFUSED`].
fn ended(r: &Result<Option<Taken>, &'static str>) {
    match r {
        Ok(Some(_)) => LAST.store(NO_PLAN, Ordering::Relaxed),
        Ok(None) => LAST.store(FULL_EMPTY, Ordering::Relaxed),
        Err(why) => {
            REFUSED[1][refusal_kind(why)].fetch_add(1, Ordering::Relaxed);
            LAST.store(FULL_REFUSED, Ordering::Relaxed);
        }
    }
}

impl Host {
    fn take_steps_as(&self, written: &[(usize, usize)], runs: &[&HostList], narrow: bool) -> Result<Option<Taken>, &'static str> {
        let mut spent = crate::timeline::span("steps on the card: chosen");
        let mut phase = Phases::begin();
        // (Each read once: the steps, the plan and the checks go by the same
        // values.)
        let by_order = placed_order();
        let redirect_on = redirect_fills();
        let redirect = by_order && redirect_on;
        let readers = placed_readers_wait() || redirect_on;
        let (does, steps) = does_of(written, runs, narrow, redirect);
        let asked = does
            .iter()
            .filter(|d| matches!(d, Does::Copy { asked: true, .. } | Does::Fill { asked: true, .. } | Does::Read { asked: true, .. }))
            .count() as u64;
        PLANS[0].fetch_add(1, Ordering::Relaxed);
        PLANS[1].fetch_add(asked, Ordering::Relaxed);
        PLANS[2].fetch_max(asked, Ordering::Relaxed);
        phase.next(P_DOES);
        let (chosen, redirects) = plan_checked(&does, written, stage(), by_order, redirect, readers, true, &mut None).inspect_err(|&why| {
            if why == READ_PENDING {
                PLACED[0].fetch_add(1, Ordering::Relaxed);
            }
        })?;
        phase.next(P_PLAN);
        if chosen.is_empty() {
            return Ok(None);
        }
        // (`redirect_fills`) Title memory's mapping as the redirected fills
        // are checked: it must not change before the list is recorded.
        let mapping = redirects.iter().any(Option::is_some).then(crate::watch::changes);
        let gave_up = |why: &'static str| {
            PLACED[3].fetch_add(1, Ordering::Relaxed);
            why
        };
        spent.next("steps on the card: what holds their bytes");
        let mut writers = {
            let line = line();
            let mut all = writers(&line.line);
            all.extend(line.landing.iter().map(|w| Writer {
                shadow: w.shadow.clone(),
                ..*w
            }));
            all
        };
        phase.next(P_WRITERS);
        // `VICTORY_FILL_TO_ONCE`: where each chosen fill's bytes go, taken under
        // one lock of each list (`fill_to` took a list's lock for each fill).
        let once = fill_to_once();
        let fill_tos = (once > 0).then(|| fill_tos(runs, &chosen, &steps, &does));
        let mut ops: Vec<Op> = Vec::with_capacity(chosen.len());
        // The places read (host copy, address, bytes, level): where in the
        // buffer between their bytes are.
        let mut places: HashMap<(usize, usize, usize, u32), u64> = HashMap::default();
        // Some 2,800 fills a frame, of a few hundred places: what holds each
        // is looked for once, as long as no copy is added to the writers.
        let mut held: HashMap<(usize, usize), Arc<Shadow>> = HashMap::default();
        let mut room = HashMap::default();
        let mut end = 0u64;
        for &(i, level) in &chosen {
            let Some(((src, _), (dst, _))) = reads_writes(&does[i]) else {
                continue;
            };
            let (Does::Copy { len, .. } | Does::Fill { len, .. }) = does[i] else {
                continue;
            };
            if len == 0 {
                return Err("nothing to read");
            }
            // (`redirect_fills`) A fill read through a copy at its place's
            // source reads that.
            let through = redirects.get(i).copied().flatten();
            let src = through.map_or(src, |r| r.address);
            let from = match held.get(&(src, len)) {
                Some(from) => from.clone(),
                None => {
                    let from = holder(&writers, src, src + len)?;
                    held.insert((src, len), from.clone());
                    from
                }
            };
            if let Some(r) = through {
                verify_redirect(runs, steps[r.placed], &from).map_err(gave_up)?;
            }
            let place = (Arc::as_ptr(&from) as usize, src, len, level);
            let at = match places.get(&place) {
                Some(&at) => at,
                None => {
                    if end + len as u64 > between() {
                        return Err("too much at once");
                    }
                    if !mapped(src, src + len, &mut room) {
                        return Err("not all of what it reads is mapped");
                    }
                    let at = end;
                    end = (end + len as u64).next_multiple_of(256);
                    places.insert(place, at);
                    at
                }
            };
            let to = match does[i] {
                Does::Copy { .. } => {
                    let to = holder(&writers, dst, dst + len)?;
                    if elsewhere(&does, Arc::as_ptr(&to) as usize, dst, dst + len) {
                        return Err("another host copy of what it writes is read");
                    }
                    if !mapped(dst, dst + len, &mut room) {
                        return Err("not all of what it writes is mapped");
                    }
                    // What the steps behind it read of it is in that host
                    // copy, or nowhere.
                    writers.push(Writer {
                        shadow: Some(to.clone()),
                        from: dst,
                        to: dst + len,
                        copy: true,
                    });
                    held.clear();
                    To::Copy(to, dst)
                }
                _ => match match &fill_tos {
                    Some(found) => {
                        let to = found.get(&steps[i]).cloned().flatten();
                        if once == 2 {
                            let each = fill_to(runs, steps[i]);
                            crate::cuts::add(crate::cuts::C::FillToChecked, 1);
                            if !same_fill_to(&to, &each) {
                                crate::cuts::add(crate::cuts::C::FillToDiffer, 1);
                            }
                            each
                        } else {
                            to
                        }
                    }
                    None => fill_to(runs, steps[i]),
                } {
                    Some(FillTo::Slot(heap, index)) => To::Slot(heap, index),
                    Some(FillTo::Buffer(buffer)) => To::Buffer(buffer),
                    None if through.is_some() => return Err(gave_up("a redirected fill has no recorded GPU destination")),
                    None => continue,
                },
            };
            ops.push(Op {
                from: (from, src),
                len,
                at,
                level,
                to,
            });
        }
        if mapping.is_some_and(|before| before != crate::watch::changes()) {
            return Err(gave_up("title memory changed while checking redirected fills"));
        }
        phase.next(P_OPS);
        crate::cuts::add(crate::cuts::C::StepOps, ops.len() as u64);
        crate::cuts::add(crate::cuts::C::StepPlaces, places.len() as u64);
        spent.next("steps on the card: the list");
        let Some(own) = self.own_list() else {
            return Err("no host list or buffer for it");
        };
        // First every refresh, then the writes: the bytes compared with are
        // the title's. (One step for each host copy, over all that is read of
        // it: a flush brings a copy up to date from the first range asked for
        // to the last, whatever the steps.)
        let mut spans: ByCopy<(Arc<Shadow>, usize, usize)> = ByCopy::default();
        for op in &ops {
            let to = match &op.to {
                To::Copy(to, dst) => Some((to, *dst)),
                _ => None,
            };
            for (shadow, at) in std::iter::once((&op.from.0, op.from.1)).chain(to) {
                let span = spans.entry(Arc::as_ptr(shadow) as usize).or_insert_with(|| (shadow.clone(), at, at + op.len));
                (span.1, span.2) = (span.1.min(at), span.2.max(at + op.len));
            }
        }
        for (shadow, from, to) in spans.into_values() {
            shadow.refresh(&own.list, from as u64, (to - from) as u64);
        }
        let mut copied = Vec::new();
        for op in &ops {
            if let To::Copy(to, dst) = &op.to {
                to.gpu_writes(&own.list, *dst as u64, op.len as u64);
                copied.push((to.clone(), *dst, *dst + op.len));
            }
        }
        #[cfg(feature = "diagnostics")]
        own.list.note_op(|| format!("{} copies of title memory done on the card, {end} bytes (VICTORY_CARD_STEPS)", ops.len()));
        let levels = ops.iter().map(|op| op.level).max().unwrap_or(0);
        for level in 0..=levels {
            let mut reads = Vec::new();
            let mut writes = Vec::new();
            for op in ops.iter().filter(|op| op.level == level) {
                let len = op.len as u64;
                let read = (&op.from.0.buffer, op.from.0.offset(op.from.1 as u64), op.at, len);
                // (Each place once.)
                if places.remove(&(Arc::as_ptr(&op.from.0) as usize, op.from.1, op.len, level)).is_some() {
                    reads.push(read);
                }
                match &op.to {
                    To::Copy(to, dst) => writes.push((&to.buffer, to.offset(*dst as u64), op.at, len)),
                    To::Buffer(buffer) => writes.push((buffer, 0, op.at, len)),
                    To::Slot(..) => {}
                }
            }
            record(level == 0, &own.list.list, &own.between, &reads, &writes);
        }
        own.list.close();
        phase.next(P_LIST);
        // SAFETY: a live buffer.
        let gpu = unsafe { own.between.GetGPUVirtualAddress() };
        spent.next("steps on the card: the slots");
        // (11,000 slots a frame in a street, two descriptors each: on
        // several threads, a slot always on the same one, in the steps'
        // order.)
        let parts = if ops.len() < 256 { 1 } else { 8 };
        // The buffer between lives as long as the process (its `Own` goes back
        // to `POOL`, which never lets one go): with `VICTORY_SLOT_LASTING=1` (a
        // `crate::flip::Pair` read here; 0, the default, as before) the slots do
        // not hold it, and a slot that showed another buffer between is no
        // change for its holder: no retirement and its lock, 11,000 a frame on
        // eight threads.
        static LASTING: crate::flip::Pair = crate::flip::Pair::new("VICTORY_SLOT_LASTING");
        let lasting = LASTING.get().is_some_and(|v| v.trim() == "1");
        let slots = std::sync::atomic::AtomicU64::new(0);
        let began = std::time::Instant::now();
        crate::land::each_under(parts, &|part| {
            for op in &ops {
                if let To::Slot(heap, index) = &op.to
                    && *index as usize / 4 % parts == part
                {
                    // (A heap that is gone: nothing can read the slot.)
                    crate::descriptor::constant_slot(*heap, *index, &own.between, gpu + op.at, op.len as u32, lasting);
                    slots.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        crate::cuts::add(crate::cuts::C::SlotsNs, began.elapsed().as_nanos() as u64);
        crate::cuts::add(if lasting { crate::cuts::C::SlotsLasting } else { crate::cuts::C::SlotsHeld }, slots.into_inner());
        let copies = ops.iter().filter(|op| matches!(op.to, To::Copy(..))).count();
        DONE[0].fetch_add((ops.len() - copies) as u64, Ordering::Relaxed);
        DONE[1].fetch_add(copies as u64, Ordering::Relaxed);
        DONE[2].fetch_add(ops.iter().map(|op| op.len as u64).sum(), Ordering::Relaxed);
        PLACED[1].fetch_add(redirects.iter().filter(|r| r.is_some()).count() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        noted(&ops);
        spent.end();
        Ok(Some(Taken {
            own,
            steps: chosen.iter().map(|&(i, _)| steps[i]).collect(),
            copied,
        }))
    }

    /// A list of ours open for recording, and its buffer.
    fn own_list(&self) -> Option<Own> {
        let pooled = POOL.lock().unwrap_or_else(|e| e.into_inner()).pop();
        if let Some(own) = pooled {
            own.list.reset();
            return Some(own);
        }
        let between = self.uav_buffer(between_made())?;
        name(&between, || "copies of title memory on the card".into());
        let list = self.new_list().ok()?;
        Some(Own { list, between })
    }
}

/// Diagnostics: the copies and fills done on the card since the last
/// frame-rate line, by bytes, host copy read and host copy written (start
/// and length; zeros for a fill): how many, and the last title addresses.
#[cfg(feature = "diagnostics")]
type Noted = std::collections::HashMap<(usize, (u64, u64), (u64, u64)), (u64, usize, usize)>;
#[cfg(feature = "diagnostics")]
static NOTED: Mutex<Option<Noted>> = Mutex::new(None);

#[cfg(feature = "diagnostics")]
fn noted(ops: &[Op]) {
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Default::default);
    for op in ops {
        let (to, dst) = match &op.to {
            To::Copy(to, dst) => (to.span(), *dst),
            To::Slot(..) | To::Buffer(_) => ((0, 0), 0),
        };
        let e = noted.entry((op.len, op.from.0.span(), to)).or_default();
        *e = (e.0 + 1, op.from.1, dst);
    }
}

/// For the frame-rate line.
pub(super) fn log(frames: f64) {
    if stage() == 0 {
        return;
    }
    let d: Vec<f64> = DONE.iter().map(|d| d.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "steps done on the card instead of waiting for flights, per frame (VICTORY_CARD_STEPS={}): {:.2} fills, {:.2} buffer \
         copies, {:.1} KB; {:.2} submissions refused and waited",
        stage(),
        d[0],
        d[1],
        d[2] / 1024.0,
        d[3],
    );
    let p: Vec<u64> = PLANS.iter().map(|a| a.swap(0, Ordering::Relaxed)).collect();
    let refused = |plan: usize| -> String {
        REFUSAL_KINDS
            .iter()
            .zip(&REFUSED[plan])
            .map(|(kind, n)| format!("{kind} {:.2}", n.swap(0, Ordering::Relaxed) as f64 / frames))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let (narrow_refused, full_refused) = (refused(0), refused(1));
    let waits: Vec<String> = ENDS
        .iter()
        .zip(&WAITED)
        .map(|(end, (n, us))| {
            let (n, us) = (n.swap(0, Ordering::Relaxed), us.swap(0, Ordering::Relaxed));
            format!("{end} {:.2} waits {:.2} ms", n as f64 / frames, us as f64 / 1e3 / frames)
        })
        .collect();
    tracing::info!(
        "card steps' plans per frame: {:.2} plans, {:.1} steps asked each (most {}), {:.1} steps left on the CPU as unlanded \
         (VICTORY_CARD_ASK_NARROW {}), {:.2} full plans after a narrow one, of them {:.2} after one refused behind a copy at \
         its place (=3), {:.2} of those took the steps; refused by the narrow plan: {narrow_refused}; \
         refused by the full plan: {full_refused} (VICTORY_CARD_STEPS_MOST {}, VICTORY_CARD_BETWEEN_MB {}, buffers made {} MB); \
         waits for flights after card steps, by how they ended: {}",
        p[0] as f64 / frames,
        p[1] as f64 / p[0].max(1) as f64,
        p[2],
        p[3] as f64 / frames,
        readwait::ask_narrow(),
        p[4] as f64 / frames,
        p[5] as f64 / frames,
        p[6] as f64 / frames,
        most(),
        between() >> 20,
        between_made() >> 20,
        waits.join(", "),
    );
    let placed: Vec<f64> = PLACED.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "copies at their place and the card's steps, per frame (VICTORY_PLACED_READERS_WAIT {}, VICTORY_PLACED_FILL_REDIRECT {}, \
         VICTORY_PLACED_ORDER {}): {:.2} plans refused for a step left on the CPU that reads what such a copy writes while flights \
         decide it; {:.2} fills read through such a copy's source, {:.2} fills taken to the card for it, {:.2} plans given up at \
         the checks",
        u8::from(placed_readers_wait()),
        redirect_mode(),
        u8::from(placed_order()),
        placed[0],
        placed[1],
        placed[2],
        placed[3],
    );
    let [copies, joins] = joined_stats().map(|n| n as f64 / frames);
    tracing::info!(
        "card steps' copies recorded per frame: {copies:.0}, of them {joins:.0} continue the one before (VICTORY_STEPS_JOINED:          1 joins them, 2 counts only; now {})",
        steps_joined()
    );
    #[cfg(feature = "diagnostics")]
    {
        let r: Vec<f64> = place::READERS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        if r.iter().any(|&n| n > 0.0) {
            tracing::info!(
                "what a copy at its place writes, found read on the CPU behind it, per frame (looks, all threads): {:.2} by \
                 another such copy, {:.2} by a buffer copy, {:.2} by a fill, {:.2} by a texture, {:.2} by a step of ours",
                r[0],
                r[1],
                r[2],
                r[3],
                r[4]
            );
        }
        let noted = NOTED.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
        let mut noted: Vec<_> = noted.into_iter().collect();
        noted.sort_unstable_by_key(|(_, e)| std::cmp::Reverse(e.0));
        for ((len, from, to), (n, src, dst)) in noted.into_iter().take(5) {
            let n = n as f64 / frames;
            if to.1 == 0 {
                tracing::info!("done on the card, per frame: {n:.2} fills of {len:#x} bytes from the host copy of {:#x}+{:#x} (last {src:#x})", from.0, from.1);
            } else {
                tracing::info!(
                    "done on the card, per frame: {n:.2} copies of {len:#x} bytes from the host copy of {:#x}+{:#x} (last {src:#x}) \
                     to that of {:#x}+{:#x} (last {dst:#x})",
                    from.0,
                    from.1,
                    to.0,
                    to.1
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_are_told_by_their_kind() {
        assert_eq!(REFUSAL_KINDS[refusal_kind("too many steps depend on it")], "over the most steps");
        assert_eq!(REFUSAL_KINDS[refusal_kind("too much at once")], "over the buffer between");
        assert_eq!(refusal_kind("a fill of memory the card cannot be given the bytes of"), 2);
        assert_eq!(refusal_kind("a fill of memory the card cannot be given the bytes of reads what it writes"), 2);
        assert_eq!(refusal_kind(BEHIND_PLACED), 3);
        assert_eq!(refusal_kind("no host copy of it"), 4);
    }

    #[test]
    fn a_narrow_plan_behind_a_placed_copy_is_a_full_one_behind_it_too() {
        // A copy at its place writes 2048..2304; fills read around it.
        let placed = Does::Placed { dst: 2048, src: 9000, len: 256, from_cpu: false };
        let does = |near_asked: bool| vec![fill(100, 64, true), fill(2100, 64, near_asked), placed, fill(4000, 64, true)];
        // Narrow: the fill of the placed bytes is left on the CPU.
        assert!(plan(&does(false), 2, false, &mut None).is_ok());
        // Full: it is asked, and the plan is behind the copy.
        assert_eq!(plan(&does(true), 2, false, &mut None).err(), Some(BEHIND_PLACED));
        // Whatever the narrow plan is refused for, the full one is too.
        let narrow = vec![fill(2100, 64, true), placed, fill(100, 64, false)];
        let full = vec![fill(2100, 64, true), placed, fill(100, 64, true)];
        assert_eq!(plan(&narrow, 2, false, &mut None).err(), Some(BEHIND_PLACED));
        assert_eq!(plan(&full, 2, false, &mut None).err(), Some(BEHIND_PLACED));
    }

    #[test]
    fn the_buffer_between_is_four_megabytes_unless_set() {
        assert_eq!(between_of(None), 4 << 20);
        assert_eq!(between_of(Some(" 16 ")), 16 << 20);
        assert_eq!(between_of(Some("0")), 4 << 20);
        assert_eq!(between_of(Some("x")), 4 << 20);
        assert_eq!(most(), 12288);
    }

    fn copy(dst: usize, src: usize, len: usize, asked: bool) -> Does {
        Does::Copy { dst, src, len, asked }
    }

    fn fill(src: usize, len: usize, asked: bool) -> Does {
        Does::Fill { src, len, asked, to: true }
    }

    fn stuck(src: usize, len: usize) -> Does {
        Does::Fill { src, len, asked: false, to: false }
    }

    /// What is done on the card, as (place, level), in stage 2.
    fn planned(does: &[Does]) -> Vec<(usize, u32)> {
        plan(does, 2, true, &mut None).unwrap()
    }

    /// Only what is asked for is taken, all of it, and a step that stands
    /// in none of their ways stays where it is.
    #[test]
    fn steps_apart_from_one_another_are_taken() {
        let does = [
            copy(1000, 5000, 100, false),
            fill(2000, 64, true),
            Does::Refresh { shadow: 1, from: 0, to: 9000 },
            copy(3000, 6000, 100, true),
            fill(1000, 64, false),
            Does::Read { from: 3100, to: 4000, asked: false },
            stuck(3100, 5),
        ];
        assert_eq!(planned(&does), [(1, 0), (3, 0)]);
        // Two fills of the same bytes.
        assert_eq!(plan(&[fill(0, 64, true), fill(32, 64, true)], 1, true, &mut None), Ok(vec![(0, 0), (1, 0)]));
        assert_eq!(plan(&[fill(0, 64, false)], 1, true, &mut None), Ok(vec![]));
        // Ends that touch are apart.
        let does = [
            copy(1000, 5000, 100, true),
            copy(900, 9000, 100, false),
            copy(1100, 9000, 5, false),
            copy(4900, 9000, 100, false),
        ];
        assert_eq!(planned(&does), [(0, 0)]);
    }

    /// What depends on a taken step, or it on it, is taken too, on the level
    /// the order of the steps asks for.
    #[test]
    fn steps_that_depend_on_one_another_are_taken_in_order() {
        let taken = copy(1000, 5000, 100, true);
        // Reads what it writes, behind and ahead of it.
        assert_eq!(planned(&[taken, fill(1099, 64, false)]), [(0, 0), (1, 1)]);
        assert_eq!(planned(&[fill(1099, 64, false), taken]), [(0, 0), (1, 1)]);
        assert_eq!(planned(&[taken, copy(7000, 1050, 10, false)]), [(0, 0), (1, 1)]);
        // Writes what it reads, and what it writes.
        assert_eq!(planned(&[copy(5099, 9000, 1, false), taken]), [(0, 0), (1, 1)]);
        assert_eq!(planned(&[taken, copy(5099, 9000, 1, false)]), [(0, 0), (1, 1)]);
        assert_eq!(planned(&[taken, copy(999, 9000, 2, false)]), [(0, 0), (1, 1)]);
        // The same list twice.
        assert_eq!(planned(&[taken, taken]), [(0, 0), (1, 1)]);
        // A chain, with steps apart from it in between, and two fills of one
        // copy on one level.
        let does = [
            copy(8000, 7000, 50, false),
            taken,
            copy(2000, 1010, 20, false),
            fill(90_000, 10, false),
            fill(2000, 20, false),
            fill(2010, 20, true),
            copy(1000, 2005, 5, false),
            fill(1000, 100, false),
        ];
        assert_eq!(planned(&does), [(1, 0), (2, 1), (4, 2), (5, 2), (6, 2), (7, 3)]);
        // A fill is in nobody's way.
        assert_eq!(planned(&[taken, fill(5000, 100, false)]), [(0, 0)]);
        // A copy ahead that a taken one only shares its source with.
        assert_eq!(planned(&[copy(7000, 5000, 10, false), taken]), [(1, 0)]);
    }

    /// A copy at its place in a list is in the way of what reads or writes its
    /// bytes behind it, not of what did ahead of it.
    #[test]
    fn copies_at_their_place_stand_in_the_way_of_what_is_behind_them() {
        let placed = Does::Placed { dst: 2000, src: 3000, len: 64, from_cpu: false };
        let behind = |does: &[Does]| {
            let mut found = None;
            let refused = plan(does, 2, true, &mut found);
            assert!(refused.is_ok() || found.is_some() && refused == Err(BEHIND_PLACED));
            assert_eq!(plan(does, 2, false, &mut None).is_err(), does.len() > 1 && !matches!(does, [_, Does::Fill { src: 5000, .. }]));
            found
        };
        assert_eq!(behind(&[fill(2032, 64, true), placed]), None);
        assert_eq!(behind(&[placed, fill(2032, 64, true)]), Some((0, 1)));
        assert_eq!(behind(&[placed, fill(5000, 64, true)]), None);
        assert_eq!(behind(&[fill(2000, 8, true), placed, fill(2000, 8, true)]), Some((1, 2)));
        // One that writes what it copies from, and one that writes over it.
        assert_eq!(behind(&[copy(3000, 5000, 8, true), placed]), None);
        assert_eq!(behind(&[placed, copy(3000, 5000, 8, true)]), Some((0, 1)));
        assert_eq!(behind(&[copy(2060, 5000, 8, true), placed]), None);
        assert_eq!(behind(&[placed, copy(2060, 5000, 8, true)]), Some((0, 1)));
    }

    /// [`plan_with`] with redirects, under `by_order`: the plan as (place,
    /// level), and the redirected fills as (place, address read).
    fn redirected(does: &[Does]) -> Result<(Vec<(usize, u32)>, Vec<(usize, usize)>), &'static str> {
        let mut r = Vec::new();
        let chosen = plan_with(does, 2, true, &mut None, Some(&mut r))?;
        Ok((chosen, r.iter().enumerate().filter_map(|(i, r)| r.map(|r| (i, r.address))).collect()))
    }

    /// Vice-Tay df01b38b's cases: a fill wholly inside a copy at its place out
    /// of a host copy reads that copy's source; everything else is refused.
    #[test]
    fn fills_behind_a_copy_at_its_place_read_its_source() {
        let placed = Does::Placed { dst: 2000, src: 3000, len: 64, from_cpu: false };
        let refused = |does: &[Does]| redirected(does) == Err(BEHIND_PLACED);
        assert_eq!(
            redirected(&[fill(2000, 8, true), placed, fill(2016, 16, true)]),
            Ok((vec![(0, 0), (2, 0)], vec![(2, 3016)]))
        );
        // Without redirects, as before.
        assert_eq!(plan(&[placed, fill(2016, 16, true)], 2, true, &mut None), Err(BEHIND_PLACED));
        assert_eq!(plan_with(&[placed, fill(2016, 16, true)], 2, false, &mut None, Some(&mut Vec::new())), Err(BEHIND_PLACED));
        // Partly over the copy's bytes, out of upload memory, a chained source.
        assert!(refused(&[placed, fill(2032, 64, true)]));
        assert!(refused(&[placed, fill(1992, 16, true)]));
        assert!(refused(&[Does::Placed { dst: 2000, src: 3000, len: 64, from_cpu: true }, fill(2000, 8, true)]));
        assert!(refused(&[placed_of(3000, 4000, 64), placed, fill(2000, 8, true)]));
        assert!(refused(&[copy(3000, 5000, 8, false), placed, fill(2000, 8, true)]));
        assert!(refused(&[placed, fill(2000, 8, true), copy(3000, 5000, 8, false)]));
        // Two copies to the same bytes: the newer one's source.
        assert_eq!(redirected(&[placed, placed_of(2000, 4000, 64), fill(2008, 16, true)]), Ok((vec![(2, 0)], vec![(2, 4008)])));
        assert!(refused(&[placed, placed_of(2000, 4000, 32), fill(2000, 64, true)]));
        // Shader writes: ahead of the copy into its source, between into the fill's bytes.
        assert!(refused(&[Does::GpuWrite { from: 3000, to: 3016 }, placed, fill(2000, 16, true)]));
        assert_eq!(
            redirected(&[placed, Does::GpuWrite { from: 3000, to: 3016 }, fill(2000, 16, true)]),
            Ok((vec![(2, 0)], vec![(2, 3000)]))
        );
        assert!(refused(&[placed, Does::GpuWrite { from: 2008, to: 2024 }, fill(2000, 16, true)]));
        assert!(refused(&[placed, copy(2016, 5000, 16, false), fill(2016, 16, true)]));
        // A copy, not a fill, behind it.
        assert!(refused(&[placed, copy(2060, 5000, 8, true)]));
    }

    fn placed_of(dst: usize, src: usize, len: usize) -> Does {
        Does::Placed { dst, src, len, from_cpu: false }
    }

    /// Vice-Tay df01b38b / 44a942b5: a plan that takes steps is refused while a
    /// step left on the CPU reads a copy at its place whose bytes flights decide;
    /// with redirects, such a fill is taken to the card instead where it can be.
    #[test]
    fn readers_of_a_copy_flights_decide_wait() {
        let placed = placed_of(200, 100, 16);
        let air = [(100, 116), (200, 204)];
        let checked = |does: &[Does], redirect: bool, retry: bool| {
            let mut behind = None;
            let r = plan_checked(does, &air, 2, true, redirect, true, retry, &mut behind);
            (r.map(|(c, r)| (c, r.iter().enumerate().filter_map(|(i, r)| r.map(|r| (i, r.address))).collect::<Vec<_>>())), behind)
        };
        assert_eq!(checked(&[placed, fill(200, 4, true)], true, false).0, Ok((vec![(1, 0)], vec![(1, 100)])));
        for reader in [Does::Read { from: 204, to: 208, asked: false }, fill(204, 4, false), copy(400, 204, 4, false), Does::Placed {
            dst: 400,
            src: 204,
            len: 4,
            from_cpu: true,
        }] {
            assert_eq!(checked(&[placed, fill(200, 4, true), reader], true, false), (Err(READ_PENDING), Some((0, 2))), "{reader:?}");
        }
        // Without redirects: a taken step elsewhere, the reader on the CPU.
        let mut behind = None;
        let does = [placed, fill(900, 4, true), fill(204, 4, false)];
        let air2 = [(100, 116), (900, 904)];
        assert!(plan_checked(&does, &air2, 2, false, false, false, false, &mut behind).is_ok());
        assert_eq!(plan_checked(&does, &air2, 2, false, false, true, false, &mut behind), Err(READ_PENDING));
        assert_eq!(behind, Some((0, 2)));
        // Ahead of the copy it reads what was there before (unless
        // `VICTORY_PLACED_READERS=0`).
        assert!(plan_checked(&[fill(204, 4, false), placed, fill(900, 4, true)], &air2, 2, false, false, true, false, &mut None).is_ok());
        // Out of upload memory with a source flights write: refused as (it, it).
        let up = Does::Placed { dst: 200, src: 100, len: 16, from_cpu: true };
        let mut behind = None;
        assert_eq!(plan_checked(&[up, fill(900, 4, true)], &air2, 2, false, false, true, false, &mut behind), Err(READ_PENDING));
        assert_eq!(behind, Some((0, 0)));
        // The retry takes the second fill too, read through the copy's source.
        assert_eq!(checked(&[placed, fill(200, 4, true), fill(204, 4, false)], true, true).0, Ok((vec![(1, 0), (2, 0)], vec![(1, 100), (2, 104)])));
        // Not with a fill the card cannot be given the bytes of left.
        assert_eq!(checked(&[placed, fill(200, 4, true), fill(204, 4, false), stuck(208, 4)], true, true).0, Err(READ_PENDING));
        // Not with a shader write ahead into the copy's source.
        let does = [Does::GpuWrite { from: 104, to: 108 }, fill(400, 4, true), placed, fill(204, 4, false)];
        assert_eq!(plan_checked(&does, &[(100, 116), (400, 404)], 2, true, true, true, true, &mut None), Err(READ_PENDING));
    }

    /// Vice-Tay df01b38b's randomized check: whatever the steps, a redirected
    /// fill reads what it reads when the steps are done one after the other.
    #[test]
    fn redirected_fills_read_what_they_read_in_order() {
        let mut seed = 98765u32;
        let mut random = move |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) % n
        };
        let (mut redirects, mut refused) = (0, 0);
        for case in 0..8000u32 {
            let does: Vec<Does> = (0..2 + random(7))
                .map(|_| {
                    let (a, b, len) = (random(40) as usize, random(40) as usize, 1 + random(8) as usize);
                    match random(7) {
                        0..2 => Does::Placed { dst: a, src: b, len, from_cpu: random(5) == 0 },
                        2..4 => fill(a, len, random(2) == 0),
                        4 => copy(a, b, len, random(3) == 0),
                        5 => Does::GpuWrite { from: a, to: a + len },
                        _ => Does::Read { from: a, to: a + len, asked: false },
                    }
                })
                .collect();
            let mut r = Vec::new();
            let Ok(chosen) = plan_with(&does, 2, true, &mut None, Some(&mut r)) else {
                refused += 1;
                continue;
            };
            if r.iter().any(Option::is_some) {
                redirects += 1;
            }
            let start: Vec<u32> = (0..64).collect();
            // One after the other: what each step reads (shaders write words
            // of their own).
            let mut seq = start.clone();
            let mut wanted: Vec<Option<Vec<u32>>> = Vec::new();
            for (k, d) in does.iter().enumerate() {
                match *d {
                    Does::Copy { dst, src, len, .. } => {
                        wanted.push(Some(seq[src..src + len].to_vec()));
                        seq.copy_within(src..src + len, dst);
                    }
                    Does::Placed { dst, src, len, .. } => {
                        wanted.push(None);
                        seq.copy_within(src..src + len, dst);
                    }
                    Does::GpuWrite { from, to } => {
                        wanted.push(None);
                        for (off, slot) in seq[from..to].iter_mut().enumerate() {
                            *slot = 0x1000_0000 ^ (case << 12) ^ ((k as u32) << 6) ^ off as u32;
                        }
                    }
                    Does::Fill { src, len, .. } => wanted.push(Some(seq[src..src + len].to_vec())),
                    Does::Read { from, to, .. } => wanted.push(Some(seq[from..to].to_vec())),
                    _ => wanted.push(None),
                }
            }
            // The CPU's copies first, then the card's steps level by level.
            let mut mem = start.clone();
            let taken = |i: usize| chosen.iter().any(|c| c.0 == i);
            for (i, d) in does.iter().enumerate() {
                if !taken(i)
                    && let Does::Copy { dst, src, len, .. } = *d
                {
                    mem.copy_within(src..src + len, dst);
                }
            }
            let shaders = does.iter().any(|d| matches!(d, Does::GpuWrite { .. }));
            for level in 0..=chosen.iter().map(|c| c.1).max().unwrap_or(0) {
                let before = mem.clone();
                for &(i, _) in chosen.iter().filter(|c| c.1 == level) {
                    let ((src, end), (dst, _)) = reads_writes(&does[i]).unwrap();
                    let from = r[i].map_or(src, |r| r.address);
                    let len = end - src;
                    if r[i].is_some() || !shaders {
                        assert_eq!(before[from..from + len], wanted[i].as_deref().unwrap()[..], "step {i} of {does:?}: {chosen:?}");
                    }
                    if matches!(does[i], Does::Copy { .. }) {
                        mem[dst..dst + len].copy_from_slice(&before[from..from + len]);
                    }
                }
            }
        }
        assert!(redirects > 50 && refused > 50, "{redirects} {refused}");
    }

    /// Whatever the steps, done level by level (in a level every read
    /// before every write) they read and leave what they read and leave one
    /// after the other, the CPU's steps ahead of all of them.
    #[test]
    fn levels_do_what_the_order_does() {
        let mut seed = 12345u32;
        let mut random = move |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) % n
        };
        let (mut done, mut refused) = (0, 0);
        for _ in 0..4000 {
            let does: Vec<Does> = (0..2 + random(9))
                .map(|_| {
                    let (at, other, len) = (random(60) as usize, random(60) as usize, 1 + random(8) as usize);
                    let asked = random(4) == 0;
                    match random(8) {
                        0..4 => copy(at, other, len, asked),
                        4..6 => fill(at, len, asked),
                        6 => stuck(at, len),
                        _ => Does::Read { from: at, to: at + len, asked: false },
                    }
                })
                .collect();
            let Ok(chosen) = plan(&does, 2, true, &mut None) else {
                refused += 1;
                continue;
            };
            done += 1;
            let start: Vec<u32> = (0..80).collect();
            // One after the other: what each reads, and what is left.
            let mut memory = start.clone();
            let mut wanted = Vec::new();
            for d in &does {
                let (from, to) = match *d {
                    Does::Read { from, to, .. } => (from, to),
                    _ => reads_writes(d).unwrap().0,
                };
                wanted.push(memory[from..to].to_vec());
                if let Does::Copy { dst, src, len, .. } = *d {
                    memory.copy_within(src..src + len, dst);
                }
            }
            // The CPU's, then the card's.
            let mut cpu = start.clone();
            let taken = |i: usize| chosen.iter().any(|c| c.0 == i);
            for (i, d) in does.iter().enumerate().filter(|&(i, _)| !taken(i)) {
                let (from, to) = match *d {
                    Does::Read { from, to, .. } => (from, to),
                    _ => reads_writes(d).unwrap().0,
                };
                assert_eq!(cpu[from..to], wanted[i][..], "step {i} of {does:?}");
                if let Does::Copy { dst, src, len, .. } = *d {
                    cpu.copy_within(src..src + len, dst);
                }
            }
            let mut card = cpu.clone();
            for level in 0..=chosen.iter().map(|c| c.1).max().unwrap_or(0) {
                let of: Vec<usize> = chosen.iter().filter(|c| c.1 == level).map(|c| c.0).collect();
                let before = card.clone();
                for i in of {
                    let ((from, to), (dst, _)) = reads_writes(&does[i]).unwrap();
                    assert_eq!(before[from..to], wanted[i][..], "step {i} of {does:?}: {chosen:?}");
                    if matches!(does[i], Does::Copy { .. }) {
                        card[dst..dst + to - from].copy_from_slice(&before[from..to]);
                    }
                }
            }
            assert_eq!(card, memory, "{does:?}: {chosen:?}");
        }
        assert!(done > 500 && refused > 100, "{done} {refused}");
    }

    /// What cannot be done on the card refuses the lot, where it stands in
    /// the way.
    #[test]
    fn steps_in_the_way_are_refused() {
        let taken = copy(1000, 5000, 100, true);
        assert!(plan(&[taken, Does::Run], 2, true, &mut None).is_err());
        // A texture that itself waits for flights; a fill that cannot be
        // taken but waits.
        assert!(plan(&[taken, Does::Read { from: 1, to: 2, asked: true }], 2, true, &mut None).is_err());
        assert!(plan(&[Does::Fill { src: 1, len: 1, asked: true, to: false }], 2, true, &mut None).is_err());
        // Reads on the CPU of what it writes: behind it, not ahead of it.
        for read in [Does::Read { from: 900, to: 1001, asked: false }, stuck(1050, 3)] {
            assert!(plan(&[taken, read], 2, true, &mut None).is_err(), "{read:?} behind");
            assert_eq!(planned(&[read, taken]), [(1, 0)], "{read:?} ahead");
        }
        // Also of what is taken along.
        assert!(plan(&[taken, copy(3000, 1000, 10, false), stuck(3005, 1)], 2, true, &mut None).is_err());
        // Into itself, and copies without stage 2.
        assert!(plan(&[copy(1000, 1050, 100, true)], 2, true, &mut None).is_err());
        assert!(plan(&[taken], 1, true, &mut None).is_err());
        assert!(plan(&[fill(1000, 4, true), copy(1000, 5000, 100, false)], 1, true, &mut None).is_err());
    }

    #[test]
    fn a_refresh_of_another_host_copy_is_seen() {
        let does = [Does::Refresh { shadow: 7, from: 100, to: 200 }];
        assert!(!elsewhere(&does, 7, 100, 200));
        assert!(elsewhere(&does, 8, 199, 300));
        assert!(!elsewhere(&does, 8, 200, 300));
    }

    /// A value written behind a flight, or a read-back, is in no host copy
    /// before it lands.
    #[test]
    fn what_no_host_copy_holds_is_refused() {
        let writers = [Writer { shadow: None, from: 100, to: 108, copy: false }];
        assert!(holder(&writers, 104, 120).is_err());
    }

    /// Reads are all before writes, between two buffers and within one, and
    /// the buffers are usable in the lists that follow in the same call.
    #[test]
    fn the_card_copies_what_is_recorded() {
        let Some(host) = host() else {
            return; // no host GPU
        };
        let (a, a_data) = host.shared_buffer(1 << 16).unwrap();
        let (b, b_data) = host.shared_buffer(1 << 16).unwrap();
        // SAFETY: mappings of 64 KiB.
        let (a_bytes, b_bytes) =
            unsafe { (std::slice::from_raw_parts_mut(a_data, 1 << 16), std::slice::from_raw_parts_mut(b_data, 1 << 16)) };
        for (i, (x, y)) in a_bytes.iter_mut().zip(b_bytes.iter_mut()).enumerate() {
            (*x, *y) = (i as u8 ^ (i >> 8) as u8, 0xee);
        }
        let was = a_bytes.to_vec();
        let own = host.own_list().unwrap();
        // Within `a` (there and back), from `a` to `b`, and a read alone.
        record(
            true,
            &own.list.list,
            &own.between,
            &[(&a, 33, 0, 100), (&a, 2000, 256, 100), (&a, 5001, 512, 7), (&a, 9, 1024, 4)],
            &[(&a, 2000, 0, 100), (&a, 33, 256, 100), (&b, 77, 512, 7)],
        );
        // A level behind it, of what it wrote.
        record(false, &own.list.list, &own.between, &[(&b, 77, 2048, 7)], &[(&b, 1077, 2048, 7)]);
        own.list.close();
        // A list behind it that uses the buffers in other ways.
        let next = host.new_list().unwrap();
        let (out, out_data) = host.shared_buffer(1 << 16).unwrap();
        // SAFETY: an open list; live buffers.
        unsafe {
            next.list.CopyBufferRegion(&out, 0, &own.between, 1024, 4);
            next.list.CopyBufferRegion(&b, 4096, &a, 33, 100);
        }
        next.close();
        host.execute(&[&own.list, &next]);
        // With the debug layer (`VICTORY_D3D12_DEBUG=1`, diagnostics).
        assert_eq!(host.log_messages(), None);
        assert_eq!(a_bytes[2000..2100], was[33..133]);
        assert_eq!(a_bytes[33..133], was[2000..2100]);
        assert_eq!(b_bytes[77..84], was[5001..5008]);
        assert_eq!(b_bytes[1077..1084], was[5001..5008]);
        assert_eq!(b_bytes[4096..4196], was[2000..2100]);
        // SAFETY: a mapping of 64 KiB.
        assert_eq!(unsafe { std::slice::from_raw_parts(out_data, 4) }, &was[9..13]);
        assert!(b_bytes[..77].iter().all(|&x| x == 0xee));
        a_bytes[2000..2100].copy_from_slice(&was[2000..2100]);
        a_bytes[33..133].copy_from_slice(&was[33..133]);
        assert_eq!(a_bytes, &was[..]);
        // As the landing does: its next use records anew.
        POOL.lock().unwrap().push(own);
        let own = host.own_list().unwrap();
        own.list.close();
    }

    /// The whole way, in a process of its own with the relay on:
    /// `VICTORY_RELAY=2 VICTORY_CARD_STEPS=2 cargo test -p victory-gpu --lib
    /// card_steps -- --ignored --test-threads=1`. A flight's list writes
    /// part of what the next submission's copy reads, the title wrote the
    /// rest; the copy is done on the card behind the flight, and a second
    /// one reads what the first wrote. Title memory ends as on the CPU.
    #[test]
    #[ignore = "wants VICTORY_RELAY=2 VICTORY_CARD_STEPS=2 and a process of its own"]
    fn a_copy_behind_a_flight_reads_what_the_flight_wrote() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        const LEN: usize = 4 << 20;
        // Without it (`TEST_UNWATCHED=1`) the title's bytes cannot be put in
        // under a flight's writes: the flights that declared them are waited
        // for.
        let write_watch = if std::env::var_os("TEST_UNWATCHED").is_some() { 0 } else { 0x20_0000 };
        let Some(host) = host() else {
            return;
        };
        assert!(relay_exact() && stage() == 2, "set VICTORY_RELAY=2 VICTORY_CARD_STEPS=2");
        // Two title buffers: in the first a copy within it, from it into the
        // second, and back.
        let (title, start) = {
            // SAFETY: memory of our own, never freed.
            let base = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT | write_watch, PAGE_READWRITE) }.cast::<u8>();
            assert!(!base.is_null());
            // SAFETY: `LEN` bytes just committed.
            (unsafe { std::slice::from_raw_parts_mut(base, LEN) }, base as usize)
        };
        const HALF: usize = LEN / 2;
        crate::shadow::register(0x1111, start as u64, HALF as u64);
        crate::shadow::register(0x2222, (start + HALF) as u64, HALF as u64);
        let first = crate::shadow::find(start as u64, 64).unwrap();
        let (slow_from, slow_to) = (host.uav_buffer(64 << 20).unwrap(), host.uav_buffer(64 << 20).unwrap());
        let before = DONE[1].load(Ordering::Relaxed);
        let mut lists = Vec::new();
        for round in 0..8usize {
            // The title writes; then a "shader" of a flight writes 300 bytes
            // of what the copy reads, behind some work.
            let seed = |i: usize| (i * 7 + round * 13 + i / 251) as u8;
            for (i, b) in title[4000..6000].iter_mut().enumerate() {
                *b = seed(i);
            }
            let (upload, data) = host.upload_buffer(4096).unwrap();
            for i in 0..300 {
                // SAFETY: inside the mapping.
                unsafe { data.add(i).write(0x80 | (round * 31 + i) as u8) };
            }
            let a = host.new_list().unwrap();
            first.refresh(&a, start as u64, HALF as u64);
            first.gpu_writes(&a, start as u64, HALF as u64);
            // SAFETY: an open list; live buffers.
            unsafe {
                for _ in 0..24 {
                    a.list.CopyBufferRegion(&slow_to, 0, &slow_from, 0, 64 << 20);
                }
                a.list.CopyBufferRegion(&first.buffer, 4500, &upload, 0, 300);
                a.list
                    .ResourceBarrier(&[transition(&first.buffer, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
            }
            a.close();
            host.execute_own(&a);
            // With the flight in the air, beside what it writes.
            for (i, b) in title[5300..5400].iter_mut().enumerate() {
                *b = seed(1300 + i) ^ 0x5c;
            }
            // Thousands of runs of bytes of its own.
            for b in title[1_700_000..1_708_000].iter_mut().step_by(2) {
                *b = 1 + round as u8;
            }
            // Into the second buffer, and within the first.
            let b = host.new_list().unwrap();
            b.defer_copy((start + HALF + 100) as *mut u8, (start + 4001) as *const u8, 1500);
            b.defer_copy((start + 900_001) as *mut u8, (start + 4400) as *const u8, 777);
            b.defer_copy((start + HALF + 10_000) as *mut u8, (start + 1_700_000) as *const u8, 8000);
            // What depends on them: a copy of the first copy, upload memory
            // filled from that, and the first one's bytes copied over.
            b.defer_copy((start + 1_500_000) as *mut u8, (start + HALF + 600) as *const u8, 700);
            let (staging, staged) = b.upload(host, 4096).unwrap();
            b.defer_fill_buffer(&staging, staged, (start + 1_500_100) as *const u8, 500);
            b.defer_copy((start + HALF + 300) as *mut u8, (start + 8000) as *const u8, 64);
            b.close();
            host.execute_own(&b);
            // What the first wrote, read by the next submission.
            let c = host.new_list().unwrap();
            c.defer_copy((start + 1_200_000) as *mut u8, (start + HALF + 100) as *const u8, 1500);
            c.close();
            let (number, _) = host.execute_own(&c);
            settle_now(WHY_SYNC);
            assert!(FINISHED.load(Ordering::Acquire) >= number);
            let wanted: Vec<u8> = (0..2000)
                .map(|i| match i {
                    500..800 => 0x80 | (round * 31 + i - 500) as u8,
                    1300..1400 => seed(i) ^ 0x5c,
                    _ => seed(i),
                })
                .collect();
            assert!(title[4000..6000] == wanted[..], "what the flight wrote, round {round}");
            // (The copy over the first one's bytes came last.)
            let mut over = wanted[1..1501].to_vec();
            over[200..264].fill(0);
            assert!(title[HALF + 100..HALF + 1600] == over[..], "the copy to the other buffer, round {round}");
            assert!(title[1_500_000..1_500_700] == wanted[501..1201], "the copy behind a copy, round {round}");
            // SAFETY: the mapping, which the flight wrote and has landed.
            let staged = unsafe { std::slice::from_raw_parts(staged, 500) };
            assert!(staged == &wanted[601..1101], "the fill behind it, round {round}");
            assert!(title[900_001..900_778] == wanted[400..1177], "the copy within the buffer, round {round}");
            assert!(title[1_200_000..1_201_500] == over[..], "the copy of the copy, round {round}");
            assert!(title[HALF..HALF + 100].iter().all(|&x| x == 0));
            assert!(title[HALF + 1600..HALF + 10_000].iter().all(|&x| x == 0));
            assert!(title[HALF + 18_000..].iter().all(|&x| x == 0));
            let runs = &title[HALF + 10_000..HALF + 18_000];
            assert!(runs.chunks(2).all(|b| b == [1 + round as u8, 0]), "the runs, round {round}");
            a.keep(&upload);
            lists.extend([a, b, c]);
        }
        assert_eq!(host.log_messages(), None);
        let done = DONE[1].load(Ordering::Relaxed) - before;
        eprintln!("{done} of 48 copies were done on the card, {} submissions waited", DONE[3].load(Ordering::Relaxed));
        eprintln!("settles for title memory under shader writes: {}", LATE_STATS[WHY_STALE].load(Ordering::Relaxed));
        assert!(done >= 20, "only {done} copies were done on the card");
    }
}
