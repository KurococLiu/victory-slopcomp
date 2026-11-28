//! Where the UAV barriers on the host lists come from, and a switch to leave
//! out the ones nothing needs (`VICTORY_UAV_NARROW`, a `crate::flip::Pair`
//! read at each barrier call; default 0).
//!
//! The title's barriers become host barriers in `list::barrier`,
//! `list::barrier_groups` and `list::sync`. Some become one UAV barrier on
//! every resource (a "global" one, which drains all shader work before it):
//! - a barrier of any kind on a buffer: buffers have host copies, not
//!   resources a barrier can name;
//! - every call with enhanced barrier groups, whatever is in them;
//! - every pipeline sync.
//!
//! Groups were never read before (batch 28: every one "not read"): with
//! `VICTORY_THIN=1` the title's list calls are written down and done later,
//! and the groups' contents were not written down (`list::thin` passed a
//! null pointer). Now they are copied with the call ([`pack_groups`]) and
//! read when it is done.
//!
//! With `1` a call with groups becomes what its barriers ask for: a global
//! barrier or a buffer barrier that orders something, one global UAV
//! barrier (buffers have host copies); a texture barrier that orders
//! something with unordered access before or after, a UAV barrier on that
//! texture (its colour twin's for a depth texture), unless something asks
//! for the global one; other texture barriers (render target, depth, copy
//! accesses) nothing: every host use of a title texture moves its host copy
//! to the state it needs first. Reads to reads: nothing.
//!
//! `3` does what `1` does, and a buffer barrier that orders something
//! becomes a UAV barrier on the host copy of the title buffer the range lies
//! in (`shadow::peek`, the copy views of it are made on), kept alive by the
//! list. For a copy in the card's memory that is its card side (`buffer`:
//! "shaders get a buffer in the card's own memory", `shadow::lookup`; the
//! CPU's side is only staging). The global one only where the range has no
//! copy, the copy is title memory in place (`crate::inplace`: a buffer
//! placed over heap memory other resources may alias), finer windows are on
//! (several copies may hold the range) or more than [`MOST_BUFFERS`] are
//! named; each counted by why. `2` counts what `3` would do.
//!
//! A global UAV barrier orders earlier writes before later work, and earlier
//! reads before later writes. A transition from a read-only state to a
//! read-only state, or a group whose barriers all go from read-only accesses
//! to read-only ones (or from no access), orders neither: with `1` those add
//! no global UAV barrier. A state or access of "common" (0: any) is kept.
//! `2` (check) leaves the translation as it is and counts what `1` would
//! leave out, and the groups it could not read (must be 0 before 1 is
//! trusted: the groups are read with the PC's layout).
//!
//! Counts (counting only, a `uav barriers per frame` line a second with
//! `VICTORY_PASS_TIMES` or the switch set).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Once, OnceLock};
use std::time::Duration;

static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_UAV_NARROW");

/// 0 as before, 1 narrow, 2 check, 3 narrow buffers too.
pub(crate) fn mode() -> u8 {
    match MODE.get() {
        Some("1") => 1,
        Some("2") => 2,
        Some("3") => 3,
        _ => 0,
    }
}

/// Buffers named by one call at most, before the global barrier is cheaper.
pub(crate) const MOST_BUFFERS: usize = 8;

fn counting() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::host::passtime::on() || MODE.either(|v| matches!(v, "1" | "2" | "3"));
        if on {
            static REPORT: Once = Once::new();
            REPORT.call_once(|| {
                let _ = std::thread::Builder::new().name("victory-uav-wide".into()).spawn(report);
            });
        }
        on
    })
}

/// Where a host UAV barrier came from, or what was left out.
#[derive(Clone, Copy)]
pub(crate) enum C {
    /// The title's UAV barrier on one texture.
    Named,
    /// The title's UAV barrier on every resource.
    TitleGlobal,
    /// Global, for a barrier on a buffer.
    Buffer,
    /// Global, for a call with barrier groups.
    Groups,
    /// Global, for a pipeline sync.
    Sync,
    /// Left out (1) or would be (2): a buffer transition from reads to reads.
    LeftBuffer,
    /// Left out (1) or would be (2): groups going from reads to reads.
    LeftGroups,
    /// Groups that could not be read (left as they were).
    Unread,
    /// With 1 (or as 1 would, with 2): calls with groups that become a
    /// global UAV barrier, that become UAV barriers on textures, and those
    /// barriers.
    GroupsGlobal,
    GroupsTextures,
    TextureBarriers,
    /// With 3 (or as 3 would, with 2): UAV barriers on buffers' host copies,
    /// and calls that stay global because a buffer's range has no single
    /// copy (none, one in the card's memory, finer windows, too many).
    BufferBarriers,
    Unresolved,
    /// Why a call was left global for a buffer: no copy, title memory in
    /// place, finer windows, too many buffers.
    NoCopy,
    InPlace,
    Fine,
    TooMany,
}
const N: usize = 17;
const NAMES: [&str; 5] = [
    "the title's on one texture",
    "the title's on every resource",
    "for barriers on buffers",
    "for barrier groups",
    "for pipeline syncs",
];
static COUNTS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

pub(crate) fn add(c: C) {
    if counting() {
        COUNTS[c as usize].fetch_add(1, Relaxed);
    }
}

/// D3D12 resource states that only read.
const READ_STATES: u32 = 0x1 | 0x2 | 0x20 | 0x40 | 0x80 | 0x200 | 0x800 | 0x2000 | 0x0100_0000;

fn read_only_state(state: u32) -> bool {
    state != 0 && state & !READ_STATES == 0
}

/// Whether a transition from `before` to `after` orders nothing: reads to
/// reads.
pub(crate) fn reads_to_reads(before: u32, after: u32) -> bool {
    read_only_state(before) && read_only_state(after)
}

/// D3D12 barrier accesses that only read (and "no access").
const READ_ACCESS: u32 = 0x1 | 0x2 | 0x4 | 0x40 | 0x80 | 0x200 | 0x800 | 0x2000 | 0x4000 | 0x10000;
const NO_ACCESS: u32 = 0x8000_0000;

fn read_only_access(access: u32) -> bool {
    access != 0 && access & !READ_ACCESS == 0
}

/// Whether a barrier from `before` to `after` access orders nothing: no
/// access before, or reads to reads (or to no access).
fn orders_nothing(before: u32, after: u32) -> bool {
    before == NO_ACCESS || (read_only_access(before) && (after == NO_ACCESS || read_only_access(after)))
}

/// Whether the barrier groups at `groups` (`count` of them, the PC's
/// `D3D12_BARRIER_GROUP` layout) order no earlier write: `None` if they
/// cannot be read as such.
///
/// # Safety
/// `groups` points at `count` groups, as the title passed them.
#[cfg(test)]
unsafe fn groups_read_only(count: u32, groups: *const u8) -> Option<bool> {
    // SAFETY: the caller's.
    let asks = unsafe { what_groups_ask(count, groups, false) }?;
    Some(matches!(asks, Asks::Nothing))
}

/// The size of one barrier of a group's kind (global, texture, buffer).
fn barrier_size(kind: u32) -> Option<usize> {
    match kind {
        0 => Some(16),
        1 => Some(64),
        2 => Some(40),
        _ => None,
    }
}

/// The groups' headers: kind, count, where their barriers are; `None` if
/// they cannot be read as the PC's.
///
/// # Safety
/// As [`groups_read_only`].
unsafe fn headers(count: u32, groups: *const u8) -> Option<Vec<(u32, u32, *const u8)>> {
    if groups.is_null() || count > 64 {
        return None;
    }
    (0..count as usize)
        .map(|g| {
            // SAFETY: the caller's: a group is a type, a count and a pointer.
            let (kind, n, at) = unsafe {
                let p = groups.add(g * 16);
                (p.cast::<u32>().read_unaligned(), p.add(4).cast::<u32>().read_unaligned(), p.add(8).cast::<*const u8>().read_unaligned())
            };
            barrier_size(kind)?;
            // (One group of 1,024 texture barriers was seen.)
            (n <= 4096 && (n == 0 || !at.is_null())).then_some((kind, n, at))
        })
        .collect()
}

/// What groups ask of the host.
#[derive(Debug, PartialEq)]
pub(crate) enum Asks {
    Nothing,
    /// UAV barriers on these title textures, and on these ranges of title
    /// buffers (resource, offset, bytes; `u64::MAX`: to the end).
    Textures(Vec<crate::object::This>, Vec<(crate::object::This, u64, u64)>),
    Global,
}

/// What the groups at `groups` ask for (see the module's text).
///
/// # Safety
/// As [`groups_read_only`].
pub(crate) unsafe fn what_groups_ask(count: u32, groups: *const u8, buffers: bool) -> Option<Asks> {
    const UAV: u32 = 0x10;
    // SAFETY: the caller's.
    let headers = unsafe { headers(count, groups) }?;
    let mut textures: Vec<crate::object::This> = Vec::new();
    let mut ranges: Vec<(crate::object::This, u64, u64)> = Vec::new();
    let mut global = false;
    for (kind, n, at) in headers {
        let size = barrier_size(kind)?;
        for b in 0..n as usize {
            // SAFETY: as above; access before at +8, after at +12, a
            // texture's resource at +24, a buffer's at +16 with its offset
            // and bytes behind it.
            let (before, after, resource, offset, bytes) = unsafe {
                let p = at.add(b * size);
                let (resource, offset, bytes) = match kind {
                    1 => (p.add(24).cast::<crate::object::This>().read_unaligned(), 0, 0),
                    2 => (
                        p.add(16).cast::<crate::object::This>().read_unaligned(),
                        p.add(24).cast::<u64>().read_unaligned(),
                        p.add(32).cast::<u64>().read_unaligned(),
                    ),
                    _ => (std::ptr::null(), 0, 0),
                };
                (p.add(8).cast::<u32>().read_unaligned(), p.add(12).cast::<u32>().read_unaligned(), resource, offset, bytes)
            };
            if orders_nothing(before, after) {
                continue;
            }
            match kind {
                1 if resource.is_null() => global = true,
                1 if before & UAV != 0 || after & UAV != 0 || before == 0 => {
                    if !textures.contains(&resource) {
                        textures.push(resource);
                    }
                }
                1 => {}
                2 if buffers && !resource.is_null() => {
                    if !ranges.contains(&(resource, offset, bytes)) {
                        ranges.push((resource, offset, bytes));
                    }
                }
                _ => global = true,
            }
        }
    }
    Some(if global {
        Asks::Global
    } else if textures.is_empty() && ranges.is_empty() {
        Asks::Nothing
    } else {
        Asks::Textures(textures, ranges)
    })
}

/// The groups at `groups` with their barriers, in one block to keep: the
/// headers, each pointing at its barriers by their offset in the block
/// ([`unpack_groups`] makes them pointers again). `None` if they cannot be
/// read as the PC's.
///
/// # Safety
/// As [`groups_read_only`].
pub(crate) unsafe fn pack_groups(count: u32, groups: *const u8) -> Option<Vec<u8>> {
    // SAFETY: the caller's.
    let headers = unsafe { headers(count, groups) }?;
    let mut block = vec![0u8; headers.len() * 16];
    for (g, &(kind, n, at)) in headers.iter().enumerate() {
        let size = barrier_size(kind)? * n as usize;
        let offset = block.len() as u64;
        block[g * 16..g * 16 + 4].copy_from_slice(&kind.to_le_bytes());
        block[g * 16 + 4..g * 16 + 8].copy_from_slice(&n.to_le_bytes());
        block[g * 16 + 8..g * 16 + 16].copy_from_slice(&offset.to_le_bytes());
        if size > 0 {
            // SAFETY: the caller's: `n` barriers of the kind's size.
            block.extend_from_slice(unsafe { std::slice::from_raw_parts(at, size) });
        }
    }
    Some(block)
}

/// [`pack_groups`]'s block, its offsets made pointers into it again.
pub(crate) fn unpack_groups(count: u32, block: &mut [u8]) {
    let base = block.as_ptr() as u64;
    for g in 0..(count as usize).min(block.len() / 16) {
        let at = g * 16 + 8;
        let offset = u64::from_le_bytes(block[at..at + 8].try_into().unwrap_or([0; 8]));
        block[at..at + 8].copy_from_slice(&(base + offset).to_le_bytes());
    }
}

/// The first few calls whose groups could not be read: their headers, as
/// the title passed them (to tell the console's layout from the PC's).
///
/// # Safety
/// `groups` points at `count` 16-byte headers or is null.
pub(crate) unsafe fn unread(count: u32, groups: *const u8) {
    static SEEN: AtomicU64 = AtomicU64::new(0);
    if groups.is_null() || SEEN.fetch_add(1, Relaxed) >= 4 {
        return;
    }
    let n = (count.min(4) * 16) as usize;
    // SAFETY: the caller's.
    let bytes = unsafe { std::slice::from_raw_parts(groups, n) };
    let hex: Vec<String> = bytes.chunks(4).map(|c| format!("{:08x}", u32::from_le_bytes(c.try_into().unwrap_or([0; 4])))).collect();
    tracing::info!(count, words = hex.join(" "), "uav barriers: barrier groups not read as the PC's (their first headers, in 32-bit words)");
}

/// Whether the groups are worth copying when written down: the switch is
/// set (either arm) or the counts are kept.
pub(crate) fn wanted() -> bool {
    counting()
}

fn report() {
    let mut frames = crate::queue::presented();
    let mut was = [0u64; N];
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let now = crate::queue::presented();
        let fr = now.saturating_sub(frames).max(1) as f64;
        frames = now;
        let d: Vec<f64> = COUNTS
            .iter()
            .zip(was.iter_mut())
            .map(|(c, w)| {
                let v = c.load(Relaxed);
                let d = v - *w;
                *w = v;
                d as f64 / fr
            })
            .collect();
        let mut text = String::new();
        for (k, name) in NAMES.iter().enumerate() {
            use std::fmt::Write;
            let _ = write!(text, "{}{name} {:.0}", if k == 0 { "" } else { ", " }, d[k]);
        }
        tracing::info!(
            "uav barriers per frame (VICTORY_UAV_NARROW {}; host UAV barriers by where they come from): {text}; left out (1) or \
             that would be (2): for buffers going from reads to reads {:.0}, for groups asking nothing {:.0}; calls with groups \
             that become (1) or would (2) a global UAV barrier {:.0}, UAV barriers on textures {:.0} ({:.0} barriers); groups \
             not read {:.0}; buffers (3, or as 3 would with 2): UAV barriers on their copies {:.0}, calls left global for a \
             buffer with no single copy {:.0} (no copy {:.0}, in place {:.0}, finer windows {:.0}, more than {} buffers {:.0})",
            mode(),
            d[C::LeftBuffer as usize],
            d[C::LeftGroups as usize],
            d[C::GroupsGlobal as usize],
            d[C::GroupsTextures as usize],
            d[C::TextureBarriers as usize],
            d[C::Unread as usize],
            d[C::BufferBarriers as usize],
            d[C::Unresolved as usize],
            d[C::NoCopy as usize],
            d[C::InPlace as usize],
            d[C::Fine as usize],
            MOST_BUFFERS,
            d[C::TooMany as usize],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_reads_to_reads_need_no_order() {
        assert!(reads_to_reads(0x80, 0x40));
        assert!(!reads_to_reads(0x80, 0x8), "a write after the reads");
        assert!(!reads_to_reads(0x8, 0x80), "a write before");
        assert!(!reads_to_reads(0, 0x80), "common");
        assert!(orders_nothing(NO_ACCESS, 0x10));
        assert!(orders_nothing(0x80, 0x200));
        assert!(orders_nothing(0x80, NO_ACCESS));
        assert!(!orders_nothing(0x80, 0x10));
        assert!(!orders_nothing(0, 0x80));
        assert!(!orders_nothing(0x10, 0x80));
    }

    #[test]
    fn groups_are_read_with_the_pcs_layout() {
        // A global barrier: sync before, after, access before, after.
        let global: [u32; 4] = [0, 0, 0x80, 0x200];
        let mut group = [0u8; 16];
        group[4..8].copy_from_slice(&1u32.to_le_bytes());
        group[8..16].copy_from_slice(&(global.as_ptr() as usize as u64).to_le_bytes());
        // SAFETY: one group of one global barrier.
        assert_eq!(unsafe { groups_read_only(1, group.as_ptr()) }, Some(true));
        let written: [u32; 4] = [0, 0, 0x80, 0x10];
        group[8..16].copy_from_slice(&(written.as_ptr() as usize as u64).to_le_bytes());
        // SAFETY: as above.
        assert_eq!(unsafe { groups_read_only(1, group.as_ptr()) }, Some(false));
        group[0..4].copy_from_slice(&7u32.to_le_bytes());
        // SAFETY: as above.
        assert_eq!(unsafe { groups_read_only(1, group.as_ptr()) }, None);
    }

    /// A texture barrier with unordered access asks for a UAV barrier on
    /// it; with a global one beside it, the global one; packed and unpacked,
    /// the same.
    #[test]
    fn groups_ask_for_what_their_barriers_order() {
        let texture = 0x1234_5670usize;
        let mut tex = [0u8; 64];
        tex[8..12].copy_from_slice(&0x10u32.to_le_bytes());
        tex[12..16].copy_from_slice(&0x80u32.to_le_bytes());
        tex[24..32].copy_from_slice(&(texture as u64).to_le_bytes());
        let read: [u32; 4] = [0, 0, 0x80, 0x200];
        let write: [u32; 4] = [0, 0, 0x10, 0x80];
        let group = |kind: u32, n: u32, at: usize| {
            let mut g = [0u8; 16];
            g[0..4].copy_from_slice(&kind.to_le_bytes());
            g[4..8].copy_from_slice(&n.to_le_bytes());
            g[8..16].copy_from_slice(&(at as u64).to_le_bytes());
            g
        };
        let one: Vec<u8> = group(1, 1, tex.as_ptr() as usize).to_vec();
        // SAFETY: one texture group.
        let asks = unsafe { what_groups_ask(1, one.as_ptr(), false) };
        assert_eq!(asks, Some(Asks::Textures(vec![texture as crate::object::This], Vec::new())));
        let mut two: Vec<u8> = one.clone();
        two.extend_from_slice(&group(0, 1, read.as_ptr() as usize));
        // SAFETY: a texture group and a global group of reads.
        assert_eq!(unsafe { what_groups_ask(2, two.as_ptr(), false) }, asks);
        let mut three = one.clone();
        three.extend_from_slice(&group(0, 1, write.as_ptr() as usize));
        // SAFETY: a texture group and a global group of a write.
        assert_eq!(unsafe { what_groups_ask(2, three.as_ptr(), false) }, Some(Asks::Global));
        // SAFETY: as above.
        let mut block = unsafe { pack_groups(2, three.as_ptr()) }.unwrap();
        unpack_groups(2, &mut block);
        // SAFETY: the block holds both groups and their barriers.
        assert_eq!(unsafe { what_groups_ask(2, block.as_ptr(), false) }, Some(Asks::Global));
        let mut block = unsafe { pack_groups(2, two.as_ptr()) }.unwrap();
        unpack_groups(2, &mut block);
        // SAFETY: as above.
        assert_eq!(unsafe { what_groups_ask(2, block.as_ptr(), false) }, asks);
        // A buffer barrier with a write before: global, or its range with 3.
        let buffer = 0x7654_3210usize;
        let mut buf = [0u8; 40];
        buf[8..12].copy_from_slice(&0x10u32.to_le_bytes());
        buf[12..16].copy_from_slice(&0x80u32.to_le_bytes());
        buf[16..24].copy_from_slice(&(buffer as u64).to_le_bytes());
        buf[24..32].copy_from_slice(&256u64.to_le_bytes());
        buf[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        let one = group(2, 1, buf.as_ptr() as usize);
        // SAFETY: one buffer group.
        assert_eq!(unsafe { what_groups_ask(1, one.as_ptr(), false) }, Some(Asks::Global));
        assert_eq!(
            // SAFETY: as above.
            unsafe { what_groups_ask(1, one.as_ptr(), true) },
            Some(Asks::Textures(Vec::new(), vec![(buffer as crate::object::This, 256, u64::MAX)]))
        );
    }
}
