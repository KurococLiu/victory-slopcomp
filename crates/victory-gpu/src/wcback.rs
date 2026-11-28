//! What shaders write into big copies of write-combined title memory stays on
//! the card (`VICTORY_WC_NO_BACK`, read through `crate::flip::Pair`: `0` or
//! unset copied back as before, `1` left on the card, `2` copied back and
//! counted as `1` would have left it). Only copies of at least
//! `VICTORY_WC_NO_BACK_MIN_KB` (default 1024) KiB. Ported from foxhound
//! 50c15a1 (without its `WC_BAR`) and 2f81d0c.
//!
//! Why the work exists: the copy-back (hashes after sends, compares after the
//! lists, fetches of the pieces that differ, their merge into title memory)
//! keeps title memory the newest for the title's CPU. Memory the title asked
//! for write-combined (the console's 0x400 protection bit) is what its CPU
//! writes and the GPU reads; read back it is uncached on the console, and
//! results the CPU reads go to cacheable memory. foxhound found seven of the
//! eight largest compared ranges of a gameplay frame there, 360 of 730 MB.
//!
//! The risk, and why the check: the title's CPU reading what shaders wrote
//! there reads older bytes (with every such copy left, foxhound's cutscenes
//! went near black: small results read back; hence the 1 MiB floor). A page
//! the title writes goes up whole and takes back what shaders wrote in it.
//! With `2` every byte the landing puts into such copies' title memory is
//! counted: what `1` would leave older there for the title's CPU.
//!
//! Safe to change between submissions: a range is declared or not when it is
//! bound. Left out, what shaders wrote stays on the card; declared again, the
//! next compare flags what changed since the hashes were stored, and that
//! lands.

use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Title memory the title asked for write-combined, `[start, end)`.
static REGIONS: RwLock<Vec<(u64, u64)>> = RwLock::new(Vec::new());

/// The title asked for `[at, at + len)` write-combined.
pub fn title_memory_write_combined(at: usize, len: usize) {
    if len == 0 {
        return;
    }
    REGIONS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .push((at as u64, (at + len) as u64));
}

/// The title let go of `[at, at + len)` (`len` 0: of the allocation at `at`):
/// write-combined regions in it are forgotten.
pub(crate) fn freed(at: usize, len: usize) {
    let (at, end) = (at as u64, at.saturating_add(len) as u64);
    let mut all = REGIONS.write().unwrap_or_else(|e| e.into_inner());
    if all.is_empty() {
        return;
    }
    all.retain(|&(from, to)| {
        if len == 0 {
            from != at
        } else {
            to <= at || from >= end
        }
    });
}

/// Whether all of `[start, start + len)` lies in one write-combined region.
pub(crate) fn is_write_combined(start: u64, len: u64) -> bool {
    REGIONS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|&(from, to)| from <= start && start + len <= to)
}

/// 0 copied back, 1 left on the card, 2 copied back and counted.
pub(crate) fn mode() -> u8 {
    static MODE: crate::flip::Pair = crate::flip::Pair::new("VICTORY_WC_NO_BACK");
    match MODE.get() {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// The smallest copy this is for, in bytes.
pub(crate) fn min() -> u64 {
    static MIN: crate::flip::Pair = crate::flip::Pair::new("VICTORY_WC_NO_BACK_MIN_KB");
    MIN.get()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1024)
        * 1024
}

/// Since the last frame-rate line: bytes of declared shader writes left on
/// the card, their ranges; with the check, bytes landed in such copies'
/// title memory, and the pieces.
static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// A declared range of `len` bytes left on the card (or, with the check,
/// that would be).
pub(crate) fn left(len: u64) {
    STATS[0].fetch_add(len, Ordering::Relaxed);
    STATS[1].fetch_add(1, Ordering::Relaxed);
}

/// With the check: a landing put `bytes` into such a copy's title memory.
pub(crate) fn landed(bytes: u64) {
    if bytes > 0 {
        STATS[2].fetch_add(bytes, Ordering::Relaxed);
        STATS[3].fetch_add(1, Ordering::Relaxed);
    }
}

/// The line, once a second (with the landing's).
pub(crate) fn log(frames: f64) {
    let s: Vec<f64> = STATS
        .iter()
        .map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames)
        .collect();
    if s[1] == 0.0 && s[3] == 0.0 {
        return;
    }
    let mb = |v: f64| v / (1 << 20) as f64;
    tracing::info!(
        "write-combined copies of {} KiB and more per frame (VICTORY_WC_NO_BACK={}): {:.1} MB declared shader-written in {:.0} \
         ranges {}; check: {:.3} MB in {:.0} pieces put into their title memory (what =1 leaves older for the title's CPU)",
        min() / 1024,
        mode(),
        mb(s[0]),
        s[1],
        if mode() == 1 {
            "left on the card"
        } else {
            "that =1 would leave on the card"
        },
        mb(s[2]),
        s[3],
    );
}

#[cfg(test)]
mod tests {
    use super::{freed, is_write_combined, title_memory_write_combined};

    /// A copy counts as write-combined only inside one such region, and not
    /// after the region is let go (part of it or the whole allocation).
    #[test]
    fn write_combined_regions() {
        // Addresses of their own: other tests share the registry.
        let base = 0x7f00_0000_0000usize;
        title_memory_write_combined(base, 0x100_0000);
        assert!(is_write_combined(base as u64, 0x1000));
        assert!(is_write_combined(base as u64 + 0xff_f000, 0x1000));
        assert!(
            !is_write_combined(base as u64 + 0xff_f000, 0x2000),
            "past its end"
        );
        assert!(
            !is_write_combined(base as u64 - 0x1000, 0x2000),
            "before its start"
        );
        freed(base + 0x10_0000, 0x1000);
        assert!(
            !is_write_combined(base as u64, 0x1000),
            "part of it decommitted"
        );
        let other = base + 0x1000_0000;
        title_memory_write_combined(other, 0x10_0000);
        freed(other, 0);
        assert!(
            !is_write_combined(other as u64, 0x1000),
            "the allocation released"
        );
    }
}
