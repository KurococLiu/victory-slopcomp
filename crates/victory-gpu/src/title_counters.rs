//! Switches and counters of the title's memory questions, GPU access classes,
//! page-mapping flags and serialized pipelines. Counting costs one
//! `crate::flip::Pair` read per site while off; the lines come once a second
//! from the frame meter's thread ([`line`]), and only for switches that are on.
//!
//! - `VICTORY_MEM_ASKS=1`: the title's memory-budget questions per second, by
//!   call (`victory-hle` `xmem`).
//! - `VICTORY_WS_TRUE=1`: the working-set answer as the console gives it (read
//!   at every call; `victory-hle` `xmem`).
//! - `VICTORY_DESER_LOG=1`: the serialized-pipeline calls (`pipeline::deser`).
//! - `VICTORY_DESER_JOIN=1` (launch time): those calls' stages joined to our
//!   containers by shader hash, stage masks, compute lane widths (`pipeline::deser`).
//! - `VICTORY_ACCESS_COUNT=1`: bytes of the copy to the card (`Shadow::update`)
//!   and of the copy-back (`Shadow::land_card`, `land_back`, `copy_back_with`)
//!   per frame, by the GPU access class the title gave the memory at
//!   allocation (the protection `crate::backkind` keeps per region).
//! - `VICTORY_MAP_FLAGS=1`: page-mapping copies (`queue.rs`) by their flags.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

/// Whether `VICTORY_MEM_ASKS` is `1` now.
pub fn mem_asks_on() -> bool {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_MEM_ASKS");
    ON.get() == Some("1")
}

/// Whether `VICTORY_WS_TRUE` is `1` now.
pub fn ws_true() -> bool {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_WS_TRUE");
    ON.get() == Some("1")
}

pub(crate) fn access_on() -> bool {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_ACCESS_COUNT");
    ON.get() == Some("1")
}

/// The GPU access classes of title memory, as the title's protection names
/// them at allocation (bits above the host's 0x1ff).
pub(crate) const CLASSES: [&str; 6] = ["noregion", "cpuonly", "noaccess", "gpuro", "gpurw", "exec"];

/// The class of memory asked for with protection `prot` (`None`: no region
/// we know of holds the range).
pub(crate) fn access_class(prot: Option<u32>) -> usize {
    const NOACCESS: u32 = 0x800;
    const READONLY: u32 = 0x1000;
    const READWRITE: u32 = 0x2000;
    const EXECUTE_ANY: u32 = 0x4000 | 0x8000 | 0x10000;
    let Some(p) = prot else { return 0 };
    if p & EXECUTE_ANY != 0 {
        5
    } else if p & READWRITE != 0 {
        4
    } else if p & READONLY != 0 {
        3
    } else if p & NOACCESS != 0 {
        2
    } else {
        1
    }
}

/// Bytes per class: copied to the card, looked at for the copy-back, put
/// into title memory by it.
static ACCESS: [[AtomicU64; 6]; 3] = [const { [const { AtomicU64::new(0) }; 6] }; 3];

/// With `VICTORY_ACCESS_COUNT=1`: `bytes` of title memory of protection
/// `prot` were copied to the card.
pub(crate) fn access_up(prot: Option<u32>, bytes: u64) {
    if bytes > 0 {
        ACCESS[0][access_class(prot)].fetch_add(bytes, Relaxed);
    }
}

/// With `VICTORY_ACCESS_COUNT=1`: of a copy of protection `prot`, `fetched`
/// bytes were looked at for the copy-back and `put` of them went into title
/// memory.
pub(crate) fn access_back(prot: Option<u32>, fetched: u64, put: u64) {
    let c = access_class(prot);
    ACCESS[1][c].fetch_add(fetched, Relaxed);
    ACCESS[2][c].fetch_add(put, Relaxed);
}

pub(crate) fn map_flags_on() -> bool {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_MAP_FLAGS");
    ON.get() == Some("1")
}

/// Page-mapping copies by flags value 0-3, then any other: calls, pages (in
/// the call's own page size), bytes.
static MAPS: [[AtomicU64; 3]; 5] = [const { [const { AtomicU64::new(0) }; 3] }; 5];

/// With `VICTORY_MAP_FLAGS=1`: a page-mapping copy with `flags` mapped
/// `pages` pages, `bytes` in all.
pub(crate) fn map_call(flags: u32, pages: u64, bytes: u64) {
    let m = &MAPS[(flags as usize).min(4)];
    m[0].fetch_add(1, Relaxed);
    m[1].fetch_add(pages, Relaxed);
    m[2].fetch_add(bytes, Relaxed);
}

/// A memory-budget call of the title's.
#[derive(Clone, Copy, Debug)]
pub enum Ask {
    /// `XMemGetWorkingSetStatistics`, with its first argument.
    WorkingSet(u32),
    GlobalMemoryStatus,
    ToolsMemory,
}

/// Per second: working set with the title flag, working set with another,
/// `GlobalMemoryStatusEx`, `XMemIsToolsMemAvailable`; then the same since start.
static ASKS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
/// The working-set flag values seen, and how often.
static ASK_FLAGS: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());

/// The title asked `ask` (with `VICTORY_MEM_ASKS=1`).
pub fn mem_ask(ask: Ask) {
    const TITLE: u32 = 0x2000_0001;
    let i = match ask {
        Ask::WorkingSet(TITLE) => 0,
        Ask::WorkingSet(_) => 1,
        Ask::GlobalMemoryStatus => 2,
        Ask::ToolsMemory => 3,
    };
    ASKS[i].fetch_add(1, Relaxed);
    ASKS[4 + i].fetch_add(1, Relaxed);
    if let Ask::WorkingSet(flags) = ask {
        let mut seen = ASK_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        match seen.iter_mut().find(|e| e.0 == flags) {
            Some(e) => e.1 += 1,
            None => seen.push((flags, 1)),
        }
    }
}

/// The lines, once a second (the frame meter's thread); `frames` since the last.
pub(crate) fn line(frames: f64) {
    static LAST: OnceLock<Mutex<std::time::Instant>> = OnceLock::new();
    let secs = {
        let mut last = LAST
            .get_or_init(|| Mutex::new(std::time::Instant::now()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let s = last.elapsed().as_secs_f64().max(1e-3);
        *last = std::time::Instant::now();
        s
    };
    let frames = frames.max(1.0);
    let mb = |b: u64| b as f64 / (1 << 20) as f64;
    if access_on() {
        let part = |k: usize| -> String {
            ACCESS[k]
                .iter()
                .map(|a| format!("{:.2}", mb(a.swap(0, Relaxed)) / frames))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let (up, fetched, put) = (part(0), part(1), part(2));
        tracing::info!(
            "access per frame (VICTORY_ACCESS_COUNT=1), MB by class [{}]: up {up} | back looked {fetched} | back put {put}",
            CLASSES.join(" ")
        );
    }
    if mem_asks_on() {
        let r: Vec<f64> = (0..4).map(|i| ASKS[i].swap(0, Relaxed) as f64 / secs).collect();
        let t: Vec<u64> = (4..8).map(|i| ASKS[i].load(Relaxed)).collect();
        let flags: Vec<String> = ASK_FLAGS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(f, n)| format!("{f:#x}:{n}"))
            .collect();
        tracing::info!(
            "mem asks per second (VICTORY_MEM_ASKS=1): ws_title {:.1} ws_other {:.1} globalmemorystatusex {:.1} \
             toolsmem {:.1}; since start {} {} {} {}; working-set flags seen [{}]",
            r[0],
            r[1],
            r[2],
            r[3],
            t[0],
            t[1],
            t[2],
            t[3],
            flags.join(" ")
        );
    }
    if map_flags_on() {
        let part: Vec<String> = MAPS
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let [c, p, b] = [0, 1, 2].map(|k| m[k].swap(0, Relaxed));
                format!(
                    "{} {:.1} calls {:.1} pages {:.2} MB",
                    if i < 4 { format!("flags{i}") } else { "flagsother".to_owned() },
                    c as f64 / secs,
                    p as f64 / secs,
                    mb(b) / secs
                )
            })
            .collect();
        tracing::info!("page-mapping copies per second (VICTORY_MAP_FLAGS=1): {}", part.join(" | "));
    }
    crate::pipeline::deser::line(secs);
}

#[cfg(test)]
mod tests {
    use super::access_class;

    #[test]
    fn classes_follow_the_gpu_bits() {
        assert_eq!(access_class(None), 0);
        assert_eq!(access_class(Some(0x4)), 1);
        assert_eq!(access_class(Some(0x804)), 2);
        assert_eq!(access_class(Some(0x1004)), 3);
        assert_eq!(access_class(Some(0x22004)), 4);
        assert_eq!(access_class(Some(0x10000 | 0x40000 | 0x2000 | 0x404)), 5);
    }
}
