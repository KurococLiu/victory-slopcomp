//! Counters of the submitting thread's cuts (work skipped or made cheaper,
//! each behind a `crate::flip::Pair`), and their line once a second:
//! `submit cuts per frame: ...`. Each cut counts what it did under either arm,
//! so the two arms' windows can be told apart in the log by the counts too.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// What is counted.
#[derive(Clone, Copy)]
pub(crate) enum C {
    /// `shadow::card_dirty`: its nanoseconds, under either arm.
    CardDirtyNs,
    /// `VICTORY_CARD_TOUCHED` 1/2: calls, copies taken from the list.
    CardTouchedCalls,
    CardTouchedListed,
    /// Copies in the card's memory, as last counted (`set`).
    CardCopies,
    /// `VICTORY_CARD_TOUCHED=2`: touched copies the list did not hold (must be 0).
    CardTouchedMissed,
    /// The submission's spans for its asking and `stale_under_flights`: their
    /// nanoseconds under either arm; `VICTORY_SPANS_ONCE=2`: compares, and those
    /// that differed (must be 0).
    SpansNs,
    SpansChecked,
    SpansDiffer,
    /// `VICTORY_SPANS_ONCE=2`: of those, the stale check's (the rest are the asking's).
    SpansDifferStale,
    /// `shadow::wide`: calls, and helpers left asleep (`VICTORY_WIDE_WAKE=1`).
    WideCalls,
    WideWakesLeft,
    /// `VICTORY_FRESH_OPEN=1`: new host lists left open, the title's resets
    /// that found one so and skipped the D3D12 reset, those closed after all.
    FreshOpen,
    FreshKept,
    FreshClosed,
    /// `VICTORY_BATCH_KEPT=1`: submissions that took the thread's last batch.
    BatchKept,
    /// `card_steps::does_of`: its nanoseconds, under either arm (`VICTORY_DOES_ROOM`).
    DoesNs,
    /// Card steps' constant slots: their nanoseconds (wall, under either arm),
    /// slots made holding the buffer, and not (`VICTORY_SLOT_LASTING=1`).
    SlotsNs,
    SlotsHeld,
    SlotsLasting,
    /// The lists' deferred steps (`run_deferred`), per frame: by kind, the
    /// flushes of pending refreshes title writes make, and the copies' and
    /// fills' time; `DefCopySame` with `VICTORY_COPY_SAME=2`.
    DefCopies,
    DefCopySame,
    DefFills,
    DefPlaced,
    DefRefreshes,
    DefRaw,
    DefWrites,
    DefTextures,
    DefTexturesDue,
    DefFlushes,
    DefFlushed,
    DefTimedNs,
    /// Refreshes made (`Batch::update`, on any thread): how many, their
    /// nanoseconds (summed over threads), and those that copied nothing.
    Updates,
    UpdateNs,
    UpdatesEmpty,
    /// Textures' refreshes (`Staging::refresh`): how many, those hashed whole,
    /// their bytes, and those whose hash was the one before.
    TexRefreshes,
    TexHashed,
    TexHashedBytes,
    TexHashedSame,
    /// Why the whole hashes were taken (the texture's memory unguarded; a
    /// write seen; hot; its turn; asked exactly), and `VICTORY_TEX_TRUST`:
    /// passed over (1); checked, and of those changed after all (2: must be 0).
    TexWhyUnguarded,
    TexWhyWritten,
    TexWhyHot,
    TexWhyTurn,
    TexWhyExact,
    TexTrustSkipped,
    TexTrustChecked,
    TexTrustMissed,
    /// The deferred stage of a submission, wall: refreshes in front, the
    /// lists' steps, the fills at the end; refreshes that copied nothing,
    /// their time (summed over threads); refreshes around shader writes, and
    /// of those the ones that copied nothing.
    DefFrontNs,
    DefStepsNs,
    DefFillNs,
    UpdateEmptyNs,
    UpdatesAround,
    UpdatesAroundEmpty,
    /// `VICTORY_GAPS_KNOWN`: looks around shader writes that found nothing
    /// new (1, passed over); 2: refreshes checked, those the look would have
    /// passed over, and of those the ones that copied something (must be 0).
    GapsSkipped,
    GapsChecked,
    GapsClaimed,
    GapsMissed,
    /// `VICTORY_TEX_TRUST`'s conditions at a turn or hot hash with no write
    /// seen: no hash taken before; another view of the pages known.
    TexTrustNoHash,
    TexTrustAliased,
    /// `VICTORY_FRONT_ASYNC`: the lane's wait for the refreshes in front once
    /// a step needs them, and the steps done beside them meanwhile.
    FrontWaitNs,
    FrontBeside,
    /// `shadow::wide`'s callers: jobs of another call they ran while waiting
    /// for theirs (none with `VICTORY_WIDE_OWN=1`).
    WideOthers,
    /// The steps done on the card (`card_steps::take_steps`): the parts' time
    /// (the steps looked at, the plan, what flights write, the ops, the list),
    /// ops, places, page probes (`mapped`); `VICTORY_FILL_TO_ONCE=2`: fills
    /// checked, and those whose destination differed (must be 0).
    StepDoesNs,
    StepPlanNs,
    StepWritersNs,
    StepOpsNs,
    StepListNs,
    StepOps,
    StepPlaces,
    StepProbes,
    FillToChecked,
    FillToDiffer,
    /// The lists' steps (`run_deferred`'s loop) by kind of step: refreshes,
    /// fills, textures, shader writes, the rest; `VICTORY_ADD_LAST`: refresh
    /// steps passed over without a lookup.
    StepsRefreshNs,
    StepsFillNs,
    StepsTextureNs,
    StepsWriteNs,
    StepsOtherNs,
    AddLastHits,
    /// `card_steps::plan`'s rounds (`VICTORY_PLAN_INDEX`: each looks at the
    /// copies and fills alone).
    PlanRounds,
    /// `VICTORY_PROBE_KEEP`: page probes answered by a page kept this frame (1),
    /// and kept pages that could not be read (2: must be 0).
    ProbeKept,
    ProbeKeptGone,
    /// Probes that found a page already found readable this frame by another
    /// submission (either arm, with the switch set), and pages found readable
    /// for the first time in a frame.
    ProbeRepeat,
    ProbeDistinct,
}

const N: usize = 84;

static COUNTS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

pub(crate) fn add(c: C, n: u64) {
    COUNTS[c as usize].fetch_add(n, Relaxed);
}

pub(crate) fn set(c: C, n: u64) {
    COUNTS[c as usize].store(n, Relaxed);
}

/// The counts since the last line, taken.
fn take() -> [u64; N] {
    std::array::from_fn(|i| COUNTS[i].swap(0, Relaxed))
}

/// Once a second, over `frames` frames.
pub(crate) fn line(frames: f64) {
    let c = take();
    if c.iter().all(|&n| n == 0) {
        return;
    }
    let f = frames.max(1.0);
    let per = |i: C| c[i as usize] as f64 / f;
    tracing::info!(
        "submit cuts per frame: card_dirty {:.3} ms; touched-list calls {:.1}, copies taken from it {:.1} (of {} in the card's memory), \
         missed {} (VICTORY_CARD_TOUCHED=2: must be 0); spans {:.3} ms, compared {}, differ {} of them {} in the stale check (VICTORY_SPANS_ONCE=2: must be 0)",
        per(C::CardDirtyNs) / 1e6,
        per(C::CardTouchedCalls),
        per(C::CardTouchedListed),
        c[C::CardCopies as usize],
        c[C::CardTouchedMissed as usize],
        per(C::SpansNs) / 1e6,
        c[C::SpansChecked as usize],
        c[C::SpansDiffer as usize],
        c[C::SpansDifferStale as usize],
    );
    if c[C::WideCalls as usize] > 0 {
        tracing::info!(
            "submit cuts per frame: wide calls {:.1}, helpers left asleep {:.1} (VICTORY_WIDE_WAKE=1)",
            per(C::WideCalls),
            per(C::WideWakesLeft),
        );
        tracing::info!("submit cuts per frame: wide callers ran {:.1} jobs of other calls while waiting (VICTORY_WIDE_OWN=1: none)", per(C::WideOthers));
    }
    if c[C::FreshOpen as usize] + c[C::FreshKept as usize] + c[C::FreshClosed as usize] > 0 {
        tracing::info!(
            "submit cuts per frame: host lists left open {:.1}, resets with nothing to undo {:.1}, closed after all {:.2} (VICTORY_FRESH_OPEN=1)",
            per(C::FreshOpen),
            per(C::FreshKept),
            per(C::FreshClosed),
        );
    }
    if c[C::BatchKept as usize] > 0 {
        tracing::info!("submit cuts per frame: batches kept {:.1} (VICTORY_BATCH_KEPT=1)", per(C::BatchKept));
    }
    if c[C::DoesNs as usize] > 0 {
        tracing::info!("submit cuts per frame: card steps' does_of {:.3} ms (VICTORY_DOES_ROOM)", per(C::DoesNs) / 1e6);
    }
    if c[C::SlotsNs as usize] > 0 {
        tracing::info!(
            "submit cuts per frame: card steps' slots {:.3} ms, {:.0} holding their buffer, {:.0} not (VICTORY_SLOT_LASTING=1)",
            per(C::SlotsNs) / 1e6,
            per(C::SlotsHeld),
            per(C::SlotsLasting),
        );
    }
    if c[C::DefRefreshes as usize] + c[C::DefFills as usize] > 0 {
        tracing::info!(
            "submit cuts per frame: deferred steps: copies {:.0} (same bytes already {:.0}, VICTORY_COPY_SAME=2), fills {:.0}, placed {:.0}, refreshes {:.0}, \
             ours {:.0}, shader writes {:.0}, textures {:.0} ({:.0} due); title writes flushed refreshes {:.1} times, {:.0} refreshes; timed {:.3} ms",
            per(C::DefCopies),
            per(C::DefCopySame),
            per(C::DefFills),
            per(C::DefPlaced),
            per(C::DefRefreshes),
            per(C::DefRaw),
            per(C::DefWrites),
            per(C::DefTextures),
            per(C::DefTexturesDue),
            per(C::DefFlushes),
            per(C::DefFlushed),
            per(C::DefTimedNs) / 1e6,
        );
    }
    if c[C::Updates as usize] > 0 {
        tracing::info!(
            "submit cuts per frame: refreshes made {:.0}, {:.0} of them copied nothing; {:.3} ms summed over threads",
            per(C::Updates),
            per(C::UpdatesEmpty),
            per(C::UpdateNs) / 1e6,
        );
        tracing::info!(
            "submit cuts per frame: deferred stage: in front {:.3} ms, steps {:.3} ms, fills {:.3} ms (wall); refreshes that copied nothing {:.3} ms summed; \
             around shader writes {:.0}, {:.0} of those copied nothing",
            per(C::DefFrontNs) / 1e6,
            per(C::DefStepsNs) / 1e6,
            per(C::DefFillNs) / 1e6,
            per(C::UpdateEmptyNs) / 1e6,
            per(C::UpdatesAround),
            per(C::UpdatesAroundEmpty),
        );
        tracing::info!(
            "submit cuts per frame: VICTORY_GAPS_KNOWN passed over {:.1}; checked {:.1}, would pass over {:.1}, copied after all {} (must be 0)",
            per(C::GapsSkipped),
            per(C::GapsChecked),
            per(C::GapsClaimed),
            c[C::GapsMissed as usize],
        );
    }
    if c[C::TexRefreshes as usize] > 0 {
        tracing::info!(
            "submit cuts per frame: texture refreshes {:.0}, hashed whole {:.1} ({:.1} MB), {:.1} of those unchanged",
            per(C::TexRefreshes),
            per(C::TexHashed),
            per(C::TexHashedBytes) / 1e6,
            per(C::TexHashedSame),
        );
        tracing::info!(
            "submit cuts per frame: whole texture hashes by why: unguarded {:.1}, written {:.1}, hot {:.1}, turn {:.1}, exact {:.1}; \
             VICTORY_TEX_TRUST passed over {:.1}, checked {:.1}, changed after all {} (must be 0)",
            per(C::TexWhyUnguarded),
            per(C::TexWhyWritten),
            per(C::TexWhyHot),
            per(C::TexWhyTurn),
            per(C::TexWhyExact),
            per(C::TexTrustSkipped),
            per(C::TexTrustChecked),
            c[C::TexTrustMissed as usize],
        );
        tracing::info!(
            "submit cuts per frame: VICTORY_TEX_TRUST kept from trusting by: no hash before {:.1}, another view of the pages {:.1}",
            per(C::TexTrustNoHash),
            per(C::TexTrustAliased),
        );
    }
    if c[C::FrontWaitNs as usize] + c[C::FrontBeside as usize] > 0 {
        tracing::info!(
            "submit cuts per frame: VICTORY_FRONT_ASYNC waited {:.3} ms for the refreshes in front, {:.0} steps done beside them",
            per(C::FrontWaitNs) / 1e6,
            per(C::FrontBeside),
        );
    }
    if c[C::StepOps as usize] > 0 {
        tracing::info!(
            "submit cuts per frame: steps on the card: looked at {:.3} ms, planned {:.3}, flights' writes {:.3}, ops {:.3}, the list {:.3}; \
             {:.0} ops, {:.0} places, {:.0} page probes; VICTORY_FILL_TO_ONCE=2 checked {:.0}, differ {} (must be 0)",
            per(C::StepDoesNs) / 1e6,
            per(C::StepPlanNs) / 1e6,
            per(C::StepWritersNs) / 1e6,
            per(C::StepOpsNs) / 1e6,
            per(C::StepListNs) / 1e6,
            per(C::StepOps),
            per(C::StepPlaces),
            per(C::StepProbes),
            per(C::FillToChecked),
            c[C::FillToDiffer as usize],
        );
    }
    if c[C::StepsRefreshNs as usize] + c[C::StepsFillNs as usize] > 0 {
        tracing::info!(
            "submit cuts per frame: the lists' steps by kind: refreshes {:.3} ms, fills {:.3}, textures {:.3}, shader writes {:.3}, the rest {:.3}; \
             VICTORY_ADD_LAST passed over {:.0} refresh steps",
            per(C::StepsRefreshNs) / 1e6,
            per(C::StepsFillNs) / 1e6,
            per(C::StepsTextureNs) / 1e6,
            per(C::StepsWriteNs) / 1e6,
            per(C::StepsOtherNs) / 1e6,
            per(C::AddLastHits),
        );
    }
    if c[C::PlanRounds as usize] > 0 {
        tracing::info!("submit cuts per frame: card steps' plan rounds {:.1} (VICTORY_PLAN_INDEX)", per(C::PlanRounds));
    }
    if c[C::ProbeKept as usize] + c[C::ProbeKeptGone as usize] > 0 || c[C::StepProbes as usize] > 0 {
        tracing::info!("submit cuts per frame: card steps' page probes answered by a page kept this frame {:.0}, kept pages not readable {} (VICTORY_PROBE_KEEP=2: must be 0); probes of a page another submission found readable this frame {:.0}, pages found readable for the first time in the frame {:.0}", per(C::ProbeKept), c[C::ProbeKeptGone as usize], per(C::ProbeRepeat), per(C::ProbeDistinct));
    }
}

/// Tests: the touched copies the list missed so far, not taken.
#[cfg(test)]
pub(crate) fn missed_for_tests() -> u64 {
    COUNTS[C::CardTouchedMissed as usize].load(Relaxed)
}
