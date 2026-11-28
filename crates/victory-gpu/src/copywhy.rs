//! Why the copies' refreshes take the bytes they take (`VICTORY_COPY_WHY=1`,
//! through `crate::flip::Pair`; counting only, off by default). It turns
//! `VICTORY_TAKE_COUNT` on with it (`crate::takes::on`), whose compare it
//! reads: of the re-taken pages one 64 KiB page in 16 (the same pages every
//! time: a hash of the page number) is compared with what the copy held.
//!
//! Every re-taken page goes to a group by the reason of its latest write note
//! (`crate::takes::WHYS`): the title's fault through this view, through
//! another view of the same physical page, a block left open after a fault,
//! the kernel's write watch for the title, our own writes and mappings, the
//! rest. Of compared pages: bytes in 4 KiB pieces that differ from the copy,
//! bytes that differ (exactly, byte by byte), pages with no differing piece.
//!
//! The faults themselves: when a write fault opens a guarded block
//! (`crate::watch`), the store that faulted is read where it is
//! (`crate::titlewrite::fault_class`, nothing done) and told by what it would
//! do: leave the bytes as they are, change them, a locked one or an exchange
//! (not asked), or not decoded (the title's copies, vector and string stores).
//! The block keeps that, the 16-byte place of the fault in its 64 KiB, and the
//! code address; a page taken for that fault (its own view's, or another
//! view's through `crate::takes`'s faulter table) is put to it. Only the store
//! that faulted is known: once the block is open, the title's next stores to
//! it are not seen.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

const PAGE: usize = 64 << 10;

/// The switch as in force now.
pub(crate) fn on() -> bool {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_COPY_WHY");
    ON.get() == Some("1")
}

/// [`on`] as last seen by the line's thread: the fault handler asks this one
/// (an atomic only).
static SEEN: AtomicBool = AtomicBool::new(false);

pub(crate) fn seen() -> bool {
    SEEN.load(Relaxed)
}

/// What the store that faulted would do.
pub(crate) const F_NONE: usize = 0;
pub(crate) const F_SAME: usize = 1;
pub(crate) const F_CHANGES: usize = 2;
pub(crate) const F_UNASKED: usize = 3;
pub(crate) const F_UNDECODED: usize = 4;
const STORES: [&str; 5] = [
    "no fault on record",
    "store leaving the bytes as they were",
    "store changing them",
    "locked or exchange",
    "not decoded (copy, vector, string)",
];

const SMALL: usize = 1 << 16;

fn small(block: usize) -> usize {
    ((block as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 48) as usize & (SMALL - 1)
}

/// Block -> its last opening fault: `[(block + 1) << 24 | place / 16 << 4 |
/// store, code address]` (a slot taken by another block forgets).
static FAULTED: [[AtomicU64; 2]; SMALL] = [const { [const { AtomicU64::new(0) }; 2] }; SMALL];

/// Faults that opened a block, by store, since the last line.
static FAULTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// Code addresses: `[address, faults, faults by a store leaving the bytes,
/// bytes taken for its faults, of them compared, in differing pieces]`.
const SITES: usize = 1 << 10;
static SITE: [[AtomicU64; 6]; SITES] = [const { [const { AtomicU64::new(0) }; 6] }; SITES];

fn site(rip: u64) -> Option<&'static [AtomicU64; 6]> {
    if rip == 0 {
        return None;
    }
    let s = &SITE[(rip.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 54) as usize & (SITES - 1)];
    let there = s[0]
        .compare_exchange(0, rip, Relaxed, Relaxed)
        .unwrap_or_else(|there| there);
    (there == 0 || there == rip).then_some(s)
}

/// A write fault at `at` by the store at `rip` (told as `store`, an `F_*`)
/// opened its block. Atomics only (the fault handler).
pub(crate) fn faulted(at: usize, rip: usize, store: usize) {
    let block = at / PAGE;
    let s = &FAULTED[small(block)];
    s[1].store(rip as u64, Relaxed);
    s[0].store(
        (block as u64 + 1) << 24 | ((at % PAGE) as u64 >> 4) << 4 | store as u64,
        Relaxed,
    );
    FAULTS[store.min(4)].fetch_add(1, Relaxed);
    if let Some(site) = site(rip as u64) {
        site[1].fetch_add(1, Relaxed);
        if store == F_SAME {
            site[2].fetch_add(1, Relaxed);
        }
    }
}

/// `block`'s last opening fault: the store, its place in the block, its code
/// address.
fn fault_of(block: usize) -> Option<(usize, usize, u64)> {
    let s = &FAULTED[small(block)];
    let key = s[0].load(Relaxed);
    let rip = s[1].load(Relaxed);
    (key >> 24 == block as u64 + 1).then_some((
        (key & 0xf) as usize,
        ((key >> 4) & 0xfff) as usize * 16,
        rip,
    ))
}

/// Groups of the page's latest note's reason.
const G_FAULT: usize = 0;
const G_ALIAS: usize = 1;
const G_REST: usize = 2;
const G_KERNEL: usize = 3;
const G_OURS: usize = 4;
const G_OTHER: usize = 5;
const GROUPS: [&str; 6] = [
    "fault through this view",
    "fault through another view (alias)",
    "block left open after a fault (rest)",
    "kernel watch, title",
    "ours (landings, our writes, mappings, file reads)",
    "other",
];

/// The group of reason `why` (`crate::takes::G_*` / `K_*`) and source `src`.
fn group(why: u8, src: u8) -> usize {
    use crate::takes as t;
    if matches!(src, t::S_WROTE | t::S_RAW | t::S_LANDED) {
        return G_OURS;
    }
    match why {
        t::G_FAULT => G_FAULT,
        t::G_ALIAS_FAULT => G_ALIAS,
        t::G_REST => G_REST,
        t::K_TITLE | t::K_MIXED => G_KERNEL,
        t::G_LANDING
        | t::G_OURS
        | t::K_LANDING
        | t::K_OURS
        | t::K_WROTE
        | t::G_ALIAS_LANDING
        | t::G_ALIAS_OURS
        | t::G_MAPPING
        | t::G_ALIAS_MAPPING
        | t::G_FILE
        | t::K_FILE => G_OURS,
        _ => G_OTHER,
    }
}

/// By group: bytes taken, of them of the big heap's copy, compared, in
/// differing 4 KiB pieces, differing bytes, of pages with no differing piece.
static BY_GROUP: [[AtomicU64; 6]; 6] = [const { [const { AtomicU64::new(0) }; 6] }; 6];
/// The two fault groups by the fault's store: compared bytes of pages with no
/// differing piece whose fault lay in the taken part, outside it; bytes in
/// differing pieces.
static BY_STORE: [[[AtomicU64; 3]; 5]; 2] =
    [const { [const { [const { AtomicU64::new(0) }; 3] }; 5] }; 2];

/// A copy re-took `[a, b)` of `page` (its own copy `heap` if the big heap's),
/// whose latest note had reason `why` from source `src`; `faulter` is the
/// block whose fault the note is of (this page's or another view's), if
/// known; `compared`: (bytes in differing 4 KiB pieces, differing bytes) if
/// this page was compared.
#[allow(clippy::too_many_arguments)]
pub(crate) fn taken(
    page: usize,
    (a, b): (usize, usize),
    heap: bool,
    why: u8,
    src: u8,
    faulter: Option<usize>,
    compared: Option<(usize, usize)>,
) {
    let n = (b - a) as u64;
    let g = group(why, src);
    let s = &BY_GROUP[g];
    s[0].fetch_add(n, Relaxed);
    if heap {
        s[1].fetch_add(n, Relaxed);
    }
    if let Some((pieces, bytes)) = compared {
        s[2].fetch_add(n, Relaxed);
        s[3].fetch_add(pieces as u64, Relaxed);
        s[4].fetch_add(bytes as u64, Relaxed);
        if pieces == 0 {
            s[5].fetch_add(n, Relaxed);
        }
    }
    if g != G_FAULT && g != G_ALIAS {
        return;
    }
    let fault = faulter.and_then(fault_of);
    let (store, place, _) = fault.unwrap_or((F_NONE, 0, 0));
    if let Some(site) = fault.and_then(|f| site(f.2)) {
        site[3].fetch_add(n, Relaxed);
        if let Some((pieces, _)) = compared {
            site[4].fetch_add(n, Relaxed);
            site[5].fetch_add(pieces as u64, Relaxed);
        }
    }
    if let Some((pieces, _)) = compared {
        let at = &BY_STORE[g][store.min(4)];
        if pieces != 0 {
            at[2].fetch_add(pieces as u64, Relaxed);
        } else if fault.is_some() && (a..b).contains(&(page * PAGE + place)) {
            at[0].fetch_add(n, Relaxed);
        } else {
            at[1].fetch_add(n, Relaxed);
        }
    }
}

/// The lines, once a second; `sample` is `crate::takes`' 1 page in N.
pub(crate) fn line(frames: f64, sample: u64) {
    let now = on();
    SEEN.store(now, Relaxed);
    let groups: Vec<[u64; 6]> = BY_GROUP
        .iter()
        .map(|g| g.each_ref().map(|a| a.swap(0, Relaxed)))
        .collect();
    let stores: Vec<Vec<[u64; 3]>> = BY_STORE
        .iter()
        .map(|g| {
            g.iter()
                .map(|s| s.each_ref().map(|a| a.swap(0, Relaxed)))
                .collect()
        })
        .collect();
    let faults = FAULTS.each_ref().map(|a| a.swap(0, Relaxed));
    let sites: Vec<[u64; 6]> = SITE
        .iter()
        .map(|s| {
            [
                s[0].load(Relaxed),
                s[1].swap(0, Relaxed),
                s[2].swap(0, Relaxed),
                s[3].swap(0, Relaxed),
                s[4].swap(0, Relaxed),
                s[5].swap(0, Relaxed),
            ]
        })
        .collect();
    if !now || groups.iter().all(|g| g[0] == 0) {
        return;
    }
    let mb = |n: u64| n as f64 / frames / (1 << 20) as f64;
    let sc = |n: u64| mb(n * sample);
    let per = |n: u64| n as f64 / frames;
    let total = groups
        .iter()
        .fold([0; 6], |t, g| std::array::from_fn(|i| t[i] + g[i]));
    let cut = |name: &str, g: &[u64; 6]| {
        format!(
            "{name} taken {:.2} (heap {:.2}) compared {:.2} differing {:.2} changed {:.3} unchanged pages {:.2} same pieces of changed pages {:.2}",
            mb(g[0]),
            mb(g[1]),
            sc(g[2]),
            sc(g[3]),
            sc(g[4]),
            sc(g[5]),
            sc(g[2].saturating_sub(g[5]).saturating_sub(g[3]))
        )
    };
    let named: Vec<String> = GROUPS.iter().zip(&groups).map(|(n, g)| cut(n, g)).collect();
    let ratio = if total[4] == 0 {
        0.0
    } else {
        total[0] as f64 / (total[4] * sample) as f64
    };
    let by_store = |g: usize| -> String {
        STORES
            .iter()
            .zip(&stores[g])
            .map(|(n, s)| {
                format!(
                    "{n} {:.2} in / {:.2} outside / differing {:.2}",
                    sc(s[0]),
                    sc(s[1]),
                    sc(s[2])
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    tracing::info!(
        "copy why per frame (VICTORY_COPY_WHY=1; MB a frame; taken exact, the rest of compared pages, 1 page in {sample} by a hash of \
         its number, scaled; differing = bytes of 4 KiB pieces that differ from the copy, changed = bytes that differ; unchanged pages = \
         compared pages with no differing piece; same pieces = compared less unchanged pages less differing): {}; total {}; bytes taken \
         per byte changed {:.0}",
        named.join("; "),
        cut("all", &total),
        ratio,
    );
    tracing::info!(
        "copy why faults per frame (VICTORY_COPY_WHY=1): faults that opened a block by the store that faulted: {}; MB of the fault \
         groups by that store (unchanged pages whose fault lay in the part taken / outside it or no fault on record, and bytes in \
         differing pieces; compared pages, scaled): this view: {}; another view: {}",
        STORES
            .iter()
            .zip(&faults)
            .skip(1)
            .map(|(n, f)| format!("{n} {:.1}", per(*f)))
            .collect::<Vec<_>>()
            .join(", "),
        by_store(G_FAULT),
        by_store(G_ALIAS),
    );
    let mut top: Vec<&[u64; 6]> = sites
        .iter()
        .filter(|s| s[0] != 0 && (s[1] != 0 || s[3] != 0))
        .collect();
    top.sort_unstable_by_key(|s| std::cmp::Reverse((s[3], s[1])));
    let top: Vec<String> = top
        .iter()
        .take(20)
        .map(|s| {
            let (image, offset) = crate::titlewrite::place(s[0] as usize).unwrap_or_default();
            format!(
                "{image}+{offset:x} faults {:.1} (leaving bytes {:.1}) taken {:.2} differing {:.2} of compared {:.2}",
                per(s[1]),
                per(s[2]),
                mb(s[3]),
                sc(s[5]),
                sc(s[4])
            )
        })
        .collect();
    tracing::info!(
        "copy why top faulting code per frame (VICTORY_COPY_WHY=1; by MB taken for its faults, this view's and other views'; code \
         slots 1024 by a hash, a slot taken by other code keeps the first; MB a frame, differing and compared scaled from 1 page in \
         {sample}): {}",
        if top.is_empty() {
            "none".to_owned()
        } else {
            top.join("; ")
        }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn faults_are_kept_by_block_with_their_place() {
        let at = 0x7456_0000usize * PAGE + 0x1234;
        faulted(at, 0x1400_0abc, F_SAME);
        assert_eq!(fault_of(at / PAGE), Some((F_SAME, 0x1230, 0x1400_0abc)));
        assert_eq!(fault_of(at / PAGE + 1), None);
        // The latest opening stands.
        faulted(at + 0x8000, 0x1400_0abd, F_UNDECODED);
        assert_eq!(
            fault_of(at / PAGE),
            Some((F_UNDECODED, 0x9230, 0x1400_0abd))
        );
    }

    #[test]
    fn pages_go_to_groups_by_their_note() {
        use crate::takes as t;
        assert_eq!(group(t::G_FAULT, t::S_GUARD), G_FAULT);
        assert_eq!(group(t::G_ALIAS_FAULT, t::S_GUARD), G_ALIAS);
        assert_eq!(group(t::G_REST, t::S_GUARD), G_REST);
        assert_eq!(group(t::K_TITLE, t::S_KERNEL), G_KERNEL);
        assert_eq!(group(t::K_LANDING, t::S_KERNEL), G_OURS);
        assert_eq!(group(0, t::S_LANDED), G_OURS);
        assert_eq!(group(t::G_COVER, t::S_GUARD), G_OTHER);
    }

    #[test]
    fn a_take_is_put_to_its_fault() {
        let block = 0x7567_0000usize;
        let rip = 0x1500_0123usize;
        faulted(block * PAGE + 0x100, rip, F_SAME);
        let before = BY_STORE[G_ALIAS][F_SAME][0].load(Relaxed);
        // Another view's page: the run holds the fault's place.
        taken(
            block + 9,
            ((block + 9) * PAGE, (block + 10) * PAGE),
            false,
            crate::takes::G_ALIAS_FAULT,
            crate::takes::S_GUARD,
            Some(block),
            Some((0, 0)),
        );
        assert_eq!(
            BY_STORE[G_ALIAS][F_SAME][0].load(Relaxed) - before,
            PAGE as u64
        );
        let outside = BY_STORE[G_ALIAS][F_SAME][1].load(Relaxed);
        taken(
            block + 9,
            ((block + 9) * PAGE + 0x1000, (block + 10) * PAGE),
            false,
            crate::takes::G_ALIAS_FAULT,
            crate::takes::S_GUARD,
            Some(block),
            Some((0, 0)),
        );
        assert_eq!(
            BY_STORE[G_ALIAS][F_SAME][1].load(Relaxed) - outside,
            (PAGE - 0x1000) as u64
        );
        assert!(site(rip as u64).is_some_and(|s| s[3].load(Relaxed) >= PAGE as u64));
    }
}
