//! Where the card's time goes, by whose work it is (`VICTORY_CARD_SPLIT=1`,
//! read once; counting only, a `card split per frame` line a second).
//!
//! Every flight is stamped: a list of ours made ahead, a timestamp and its
//! way into memory the PC reads, goes in front of each stretch of lists of
//! one kind and behind the last. A stretch's time on the card is from the
//! stamp before it to the one after (a timestamp is written once the work
//! ahead of it is done): the title's lists, the preludes (refreshes of the
//! copies in the card's memory a run's commands read), the steps done on the
//! card (`card_steps`), the compare of copies in the card's memory behind the
//! lists. And between flights: from the last stamp of one to the first of
//! the next (the card idle, or other work on the queue: fetches, wakes).
//!
//! The stamps are retired, and their slots used again, as the host fence
//! passes the flights, by the thread that sends.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, Once, OnceLock};
use std::time::Duration;

use windows::core::Interface;

use super::*;

pub(super) const PRELUDE: u8 = 0;
pub(super) const TITLE: u8 = 1;
pub(super) const STEPS: u8 = 2;
pub(super) const COMPARE: u8 = 3;
const KINDS: usize = 4;
const NAMES: [&str; KINDS] = [
    "preludes (refreshes of copies in the card's memory)",
    "the title's lists",
    "steps done on the card",
    "compares of copies in the card's memory",
];

/// Stamp lists, used in turn.
const SLOTS: usize = 8192;

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_SPLIT").is_some_and(|v| v == "1"))
}

struct Ring {
    lists: Vec<ID3D12CommandList>,
    /// The mapping of what they write, a tick count each.
    back: usize,
    frequency: u64,
    _kept: (ID3D12CommandAllocator, ID3D12QueryHeap, ID3D12Resource),
}

// SAFETY: free-threaded objects, and a mapping only read.
unsafe impl Send for Ring {}
// SAFETY: as above.
unsafe impl Sync for Ring {}

static RING: OnceLock<Option<Ring>> = OnceLock::new();

/// A stamped flight: the host fence value behind it, its first slot (a
/// running number), the kinds of its stretches (one stamp more than them).
struct Rec {
    fence: u64,
    first: u64,
    kinds: Vec<u8>,
}

struct State {
    /// Slots taken so far and given back (running numbers).
    head: u64,
    tail: u64,
    recs: VecDeque<Rec>,
    /// The last stamp of the flight retired last, for the time between.
    last_end: u64,
}

static STATE: Mutex<State> = Mutex::new(State { head: 0, tail: 0, recs: VecDeque::new(), last_end: 0 });

/// Ticks of the card by kind, between flights, flights stamped, flights not
/// stamped (no room).
static SUMS: [AtomicU64; KINDS + 3] = [const { AtomicU64::new(0) }; KINDS + 3];
const BETWEEN: usize = KINDS;
const STAMPED: usize = KINDS + 1;
const UNSTAMPED: usize = KINDS + 2;

fn ring(host: &Host) -> Option<&'static Ring> {
    RING.get_or_init(|| match host.make_split_stamps() {
        Ok(ring) => {
            static REPORT: Once = Once::new();
            REPORT.call_once(|| {
                let _ = std::thread::Builder::new().name("victory-card-split".into()).spawn(report);
            });
            Some(ring)
        }
        Err(e) => {
            tracing::warn!(error = %e, "VICTORY_CARD_SPLIT: no stamps");
            None
        }
    })
    .as_ref()
}

/// Puts stamps among `lists` (of the kinds `kinds`, one each) before they go
/// to the queue, behind which the host fence will reach `fence`; `firsts`
/// (places in `lists` where calls of their own begin) are moved with them.
pub(super) fn stamp(host: &Host, lists: &mut Vec<Option<ID3D12CommandList>>, kinds: &[u8], firsts: &mut [usize], fence: u64) {
    if !on() || lists.is_empty() || kinds.len() != lists.len() {
        return;
    }
    let Some(ring) = ring(host) else {
        return;
    };
    let starts = starts(kinds);
    let n = starts.len() as u64 + 1;
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    retire(host, ring, &mut state);
    if state.head - state.tail + n > SLOTS as u64 {
        SUMS[UNSTAMPED].fetch_add(1, Relaxed);
        return;
    }
    let first = state.head;
    state.head += n;
    let slot = |k: u64| Some(ring.lists[((first + k) % SLOTS as u64) as usize].clone());
    let mut out = Vec::with_capacity(lists.len() + n as usize);
    let mut k = 0;
    for (i, list) in lists.drain(..).enumerate() {
        if starts.get(k as usize) == Some(&i) {
            out.push(slot(k));
            k += 1;
        }
        out.push(list);
    }
    out.push(slot(k));
    *lists = out;
    moved(firsts, &starts);
    state.recs.push_back(Rec { fence, first, kinds: starts.iter().map(|&s| kinds[s]).collect() });
}

/// Where stretches of one kind begin.
fn starts(kinds: &[u8]) -> Vec<usize> {
    (0..kinds.len()).filter(|&i| i == 0 || kinds[i] != kinds[i - 1]).collect()
}

/// A call that began at an old place begins at its stretch's stamp, if one
/// goes in front of it there, and after the stamps before it.
fn moved(firsts: &mut [usize], starts: &[usize]) {
    for f in firsts.iter_mut() {
        *f += starts.iter().filter(|&&s| s < *f).count();
    }
}

/// Reads the stamps of the flights the card has run and gives their slots
/// back.
fn retire(host: &Host, ring: &Ring, state: &mut State) {
    // SAFETY: a plain query.
    let done = unsafe { host.fence.GetCompletedValue() };
    // SAFETY: the mapping holds `SLOTS` tick counts.
    let back = unsafe { std::slice::from_raw_parts(ring.back as *const u64, SLOTS) };
    while state.recs.front().is_some_and(|r| r.fence <= done) {
        let Some(r) = state.recs.pop_front() else {
            break;
        };
        let at = |k: usize| back[((r.first + k as u64) % SLOTS as u64) as usize];
        let n = r.kinds.len();
        for (k, &kind) in r.kinds.iter().enumerate() {
            SUMS[kind as usize].fetch_add(at(k + 1).saturating_sub(at(k)), Relaxed);
        }
        if state.last_end != 0 {
            SUMS[BETWEEN].fetch_add(at(0).saturating_sub(state.last_end), Relaxed);
        }
        state.last_end = at(n);
        SUMS[STAMPED].fetch_add(1, Relaxed);
        state.tail = r.first + n as u64 + 1;
    }
}

fn report() {
    let mut frames = crate::queue::presented();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let now = crate::queue::presented();
        let fr = now.saturating_sub(frames).max(1) as f64;
        frames = now;
        let Some(Some(ring)) = RING.get() else {
            continue;
        };
        let ms = |t: u64| t as f64 * 1e3 / ring.frequency.max(1) as f64 / fr;
        let s: Vec<u64> = SUMS.iter().map(|a| a.swap(0, Relaxed)).collect();
        let ours: u64 = [PRELUDE, STEPS, COMPARE].iter().map(|&k| s[k as usize]).sum();
        let mut text = String::new();
        for (k, name) in NAMES.iter().enumerate() {
            use std::fmt::Write;
            let _ = write!(text, "; {name} {:.2}", ms(s[k]));
        }
        tracing::info!(
            "card split per frame (VICTORY_CARD_SPLIT; the host queue by stamps around each stretch of lists, ms): ours {:.2}, \
             the title's {:.2}{text}; between flights (idle, or other work on the queue) {:.2}; flights stamped {:.1}, not \
             (no room) {}",
            ms(ours),
            ms(s[TITLE as usize]),
            ms(s[BETWEEN]),
            s[STAMPED] as f64 / fr,
            s[UNSTAMPED],
        );
    }
}

impl Host {
    fn make_split_stamps(&self) -> windows::core::Result<Ring> {
        let Some((buffer, back)) = self.shared_buffer(8 * SLOTS as u64) else {
            return Err(windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY));
        };
        // SAFETY: plain object creation; a fresh mapping of that size.
        unsafe {
            std::ptr::write_bytes(back, 0, 8 * SLOTS);
            let mut heap: Option<ID3D12QueryHeap> = None;
            self.device.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: SLOTS as u32, NodeMask: 0 },
                &mut heap,
            )?;
            let heap = heap.ok_or_else(windows::core::Error::empty)?;
            let allocator: ID3D12CommandAllocator = self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let mut lists = Vec::with_capacity(SLOTS);
            for at in 0..SLOTS as u32 {
                let list: ID3D12GraphicsCommandList =
                    self.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                list.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, at);
                list.ResolveQueryData(&heap, D3D12_QUERY_TYPE_TIMESTAMP, at, 1, &buffer, u64::from(at) * 8);
                list.Close()?;
                lists.push(list.cast()?);
            }
            let frequency = self.queue.GetTimestampFrequency()?;
            Ok(Ring { lists, back: back as usize, frequency, _kept: (allocator, heap, buffer) })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_go_in_front_of_each_stretch_and_calls_keep_their_lists() {
        // prelude, title, title, prelude, title, compare
        let kinds = [PRELUDE, TITLE, TITLE, PRELUDE, TITLE, COMPARE];
        let s = starts(&kinds);
        assert_eq!(s, [0, 1, 3, 4, 5]);
        // Calls begin at lists 0 and 3: after the stamping, at the stamps
        // in front of them (lists 0 and 5 of the new order: S P S T T S P ...).
        let mut firsts = [0, 3];
        moved(&mut firsts, &s);
        assert_eq!(firsts, [0, 5]);
        assert!(starts(&[]).is_empty());
    }
}
