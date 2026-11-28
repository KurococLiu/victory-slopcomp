//! The title's GPU time by pipeline and by pass (`VICTORY_PASS_TIMES`, read
//! once at launch: the stamps are recorded into the lists as they are
//! recorded; counting only, two lines a second).
//!
//! `1`: a timestamp goes into a host list before each draw or dispatch whose
//! pipeline or render targets differ from the one before it in that list,
//! one before the work of ours added when the list is closed (twin copies to
//! depth, texture copies back, indirect and batched work) and one at the end.
//! A stretch's time, from its stamp to the next, goes to its pipeline and its
//! pass (the render targets; compute work is a pass of its own). The title's
//! barriers (those that go through `rec::Rec`, as the title's ResourceBarrier
//! calls and its texture aliasing do) get a stamp of their own before each
//! call that records them: their stretch, until the next draw, is
//! "barriers" (by the kinds in it: transitions, UAV, aliasing). Barriers of
//! ours recorded straight into the list, and copies and clears between
//! draws, fall in the stretch they follow.
//! `pass`: stamps only where the render targets change (fewer stamps: a
//! check of what the finer stamps cost the card).
//!
//! The stamps of a list are read when the list has run (its landing) and
//! forgotten when it is reset.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, Once, OnceLock};
use std::time::Duration;

use super::*;

/// Timestamps in the ring, and the chunks lists take them in.
const RING: u32 = 1 << 18;
const CHUNK: u32 = 128;

/// 0 off, 1 pipelines and passes, 2 passes only.
fn mode() -> u8 {
    #[cfg(test)]
    if tests::FORCED.load(Relaxed) {
        return 1;
    }
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_PASS_TIMES").as_deref() {
        Ok("1") => 1,
        Ok("pass") => 2,
        _ => 0,
    })
}

pub(crate) fn on() -> bool {
    mode() != 0
}

struct Ring {
    heap: ID3D12QueryHeap,
    buffer: ID3D12Resource,
    back: usize,
    frequency: u64,
}

// SAFETY: free-threaded objects, and a mapping only read.
unsafe impl Send for Ring {}
// SAFETY: as above.
unsafe impl Sync for Ring {}

static RING_MADE: OnceLock<Option<Ring>> = OnceLock::new();
static NEXT_CHUNK: AtomicU64 = AtomicU64::new(0);

fn ring() -> Option<&'static Ring> {
    RING_MADE
        .get_or_init(|| {
            let host = host()?;
            match host.make_pass_ring() {
                Ok(r) => {
                    static REPORT: Once = Once::new();
                    REPORT.call_once(|| {
                        let _ = std::thread::Builder::new().name("victory-pass-times".into()).spawn(report);
                    });
                    Some(r)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "VICTORY_PASS_TIMES: no timestamps");
                    None
                }
            }
        })
        .as_ref()
}

/// What a stretch is: (pipeline name, pass) by id.
static LABELS: Mutex<(Vec<(String, String)>, Option<HashMap<(usize, u64), usize>>)> = Mutex::new((Vec::new(), None));
/// The label of the work of ours at a list's end.
const OURS: usize = usize::MAX;
/// The pipeline of a label of barriers.
const BARRIERS: usize = usize::MAX - 1;

/// A list's stamps since it was reset.
#[derive(Default)]
struct List {
    /// The pipeline and pass of the last stretch.
    key: Option<(usize, u64)>,
    /// Stamps: index in the ring, label, draws in the stretch it begins.
    stamps: Vec<(u32, usize, u32)>,
    /// Chunks taken: first index, used.
    chunks: Vec<(u32, u32)>,
}

static LISTS: Mutex<Option<HashMap<usize, List>>> = Mutex::new(None);

/// The kind of the title's queue a list was submitted on, where not its
/// graphics queue (by the list's id).
static QUEUES: Mutex<Option<HashMap<usize, u32>>> = Mutex::new(None);

/// The title submits `list` on a queue of `kind` (0 graphics, 2 compute).
pub(crate) fn submitted_on(list: &HostList, kind: u32) {
    if !on() || kind == 0 {
        return;
    }
    QUEUES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(id(list), kind);
}

/// A list by its D3D12 list, which barriers know too. Not by the host
/// list's address: a submission moves the host list (`list::detach` takes it
/// out of the title's list) between its recording and its landing.
fn id(list: &HostList) -> usize {
    windows::core::Interface::as_raw(list.list.raw()) as usize
}

/// Records a timestamp in `list` that begins a stretch labelled `label`.
fn stamp(list: &ID3D12GraphicsCommandList, entry: &mut List, label: usize) {
    let Some(ring) = ring() else {
        return;
    };
    let at = match entry.chunks.last_mut() {
        Some((first, used)) if *used < CHUNK => {
            *used += 1;
            *first + *used - 1
        }
        _ => {
            let first = ((NEXT_CHUNK.fetch_add(1, Relaxed) * u64::from(CHUNK)) % u64::from(RING)) as u32;
            entry.chunks.push((first, 1));
            first
        }
    };
    // SAFETY: an open list and our query heap.
    unsafe { list.EndQuery(&ring.heap, D3D12_QUERY_TYPE_TIMESTAMP, at) };
    entry.stamps.push((at, label, 0));
}

fn label_of(key: (usize, u64), names: impl FnOnce() -> (String, String)) -> usize {
    let mut labels = LABELS.lock().unwrap_or_else(|e| e.into_inner());
    let (all, ids) = &mut *labels;
    *ids.get_or_insert_with(HashMap::new).entry(key).or_insert_with(|| {
        all.push(names());
        all.len() - 1
    })
}

/// A draw or dispatch with `pipeline` into the pass `pass` (0 for compute)
/// is about to be recorded into `list`. `names` gives the pipeline's name
/// and the pass's, the first time.
pub(crate) fn work(list: &HostList, pipeline: usize, pass: u64, names: impl FnOnce() -> (String, String)) {
    if !on() {
        return;
    }
    let key = if mode() == 2 { (0, pass) } else { (pipeline, pass) };
    let mut lists = LISTS.lock().unwrap_or_else(|e| e.into_inner());
    let entry = lists.get_or_insert_with(HashMap::new).entry(id(list)).or_default();
    if entry.key != Some(key) {
        entry.key = Some(key);
        let label = label_of(key, names);
        stamp(list.list.raw(), entry, label);
    }
    if let Some(last) = entry.stamps.last_mut() {
        last.2 += 1;
    }
}

/// Barrier calls, transitions, UAV barriers, aliasing barriers recorded
/// through `rec::Rec` since the last line.
static BARRIER_COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// `barriers` are about to be recorded into `raw`, the list of the recorder
/// at `rec`: a stamp begins a stretch of barriers, unless the stretch before
/// is one.
pub(crate) fn barriers(rec: usize, raw: &ID3D12GraphicsCommandList, barriers: &[D3D12_RESOURCE_BARRIER]) {
    if !on() || barriers.is_empty() {
        return;
    }
    let mut mask = 0u64;
    for b in barriers {
        let k = match b.Type {
            D3D12_RESOURCE_BARRIER_TYPE_TRANSITION => 1,
            D3D12_RESOURCE_BARRIER_TYPE_UAV => 2,
            _ => 3,
        };
        mask |= 1 << k;
        BARRIER_COUNTS[k].fetch_add(1, Relaxed);
    }
    BARRIER_COUNTS[0].fetch_add(1, Relaxed);
    let mut lists = LISTS.lock().unwrap_or_else(|e| e.into_inner());
    let entry = lists.get_or_insert_with(HashMap::new).entry(rec).or_default();
    if entry.key.is_some_and(|k| k.0 == BARRIERS) {
        return;
    }
    let key = (BARRIERS, mask);
    entry.key = Some(key);
    let label = label_of(key, || {
        let kinds: Vec<&str> = [(1, "transitions"), (2, "UAV"), (3, "aliasing")]
            .iter()
            .filter(|(k, _)| mask & (1 << k) != 0)
            .map(|(_, n)| *n)
            .collect();
        ("barriers".into(), format!("barriers ({})", kinds.join(", ")))
    });
    stamp(raw, entry, label);
}

/// The list is being closed: a stamp before the work of ours added now, and
/// [`closed`] after it.
pub(crate) fn closing(list: &HostList) {
    if !on() {
        return;
    }
    let mut lists = LISTS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = lists.as_mut().and_then(|l| l.get_mut(&id(list))) else {
        return;
    };
    entry.key = None;
    stamp(list.list.raw(), entry, OURS);
}

/// The last stamp, and the stamps' way into memory the PC reads.
pub(crate) fn closed(list: &HostList) {
    if !on() {
        return;
    }
    let Some(ring) = ring() else {
        return;
    };
    // What barriers are held go in first (with their stamp).
    let _ = &*list.list;
    let mut lists = LISTS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = lists.as_mut().and_then(|l| l.get_mut(&id(list))) else {
        return;
    };
    stamp(list.list.raw(), entry, OURS);
    for &(first, used) in &entry.chunks {
        // SAFETY: an open list, our heap and buffer.
        unsafe {
            list.list.raw().ResolveQueryData(&ring.heap, D3D12_QUERY_TYPE_TIMESTAMP, first, used, &ring.buffer, u64::from(first) * 8)
        };
    }
}

/// Sums since the last line: by label, ticks, draws and stretches; ticks
/// of all; ticks of ours at the lists' ends; lists read.
#[derive(Default)]
struct Sums {
    by: HashMap<usize, (u64, u64, u64)>,
    all: u64,
    ours: u64,
    lists: u64,
    /// Of lists from the title's compute queues: ticks, draws and
    /// dispatches, lists.
    compute_queue: (u64, u64, u64),
}

static SUMS: Mutex<Option<Sums>> = Mutex::new(None);

/// The list has run: its stamps are read.
pub(crate) fn landed(list: &HostList) {
    if !on() {
        return;
    }
    let Some(entry) = LISTS.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|l| l.remove(&id(list))) else {
        return;
    };
    let Some(ring) = ring() else {
        return;
    };
    // SAFETY: the mapping holds `RING` tick counts; the list has run.
    let back = unsafe { std::slice::from_raw_parts(ring.back as *const u64, RING as usize) };
    let queue = QUEUES.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|q| q.remove(&id(list)));
    let mut sums = SUMS.lock().unwrap_or_else(|e| e.into_inner());
    let sums = sums.get_or_insert_with(Sums::default);
    sums.lists += 1;
    if queue == Some(2) {
        sums.compute_queue.2 += 1;
    }
    for pair in entry.stamps.windows(2) {
        let ((at, label, draws), (next, ..)) = (pair[0], pair[1]);
        let t = back[next as usize].saturating_sub(back[at as usize]);
        sums.all += t;
        if label == OURS {
            sums.ours += t;
            continue;
        }
        let e = sums.by.entry(label).or_default();
        *e = (e.0 + t, e.1 + u64::from(draws), e.2 + 1);
        if queue == Some(2) {
            sums.compute_queue.0 += t;
            sums.compute_queue.1 += u64::from(draws);
        }
    }
}

/// The list is reset: what it stamped is forgotten.
pub(crate) fn reset(list: &HostList) {
    if !on() {
        return;
    }
    if let Some(l) = LISTS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        l.remove(&id(list));
    }
}

fn report() {
    let mut frames = crate::queue::presented();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let now = crate::queue::presented();
        let fr = now.saturating_sub(frames).max(1) as f64;
        frames = now;
        let Some(Some(ring)) = RING_MADE.get() else {
            continue;
        };
        let s = SUMS.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
        let ms = |t: u64| t as f64 * 1e3 / ring.frequency.max(1) as f64 / fr;
        let labels = LABELS.lock().unwrap_or_else(|e| e.into_inner()).0.clone();
        let short = |s: &str| s.chars().take(72).collect::<String>();
        // By pipeline, and by pass.
        let mut pipes: HashMap<&str, (u64, u64)> = HashMap::new();
        let mut passes: HashMap<&str, (u64, u64, HashMap<&str, u64>)> = HashMap::new();
        let (mut draws, mut stretches) = (0u64, 0u64);
        for (&label, &(t, d, n)) in &s.by {
            let Some((pipe, pass)) = labels.get(label) else {
                continue;
            };
            draws += d;
            stretches += n;
            let p = pipes.entry(pipe.as_str()).or_default();
            *p = (p.0 + t, p.1 + d);
            let q = passes.entry(pass.as_str()).or_default();
            q.0 += t;
            q.1 += d;
            *q.2.entry(pipe.as_str()).or_default() += t;
        }
        let mut pipes: Vec<_> = pipes.into_iter().collect();
        pipes.sort_by(|a, b| b.1.0.cmp(&a.1.0));
        let mut passes: Vec<_> = passes.into_iter().collect();
        passes.sort_by(|a, b| b.1.0.cmp(&a.1.0));
        use std::fmt::Write;
        let barrier_ticks: u64 = pipes.iter().filter(|p| p.0 == "barriers").map(|p| p.1.0).sum();
        let barrier_calls: Vec<f64> = BARRIER_COUNTS.iter().map(|a| a.swap(0, Relaxed) as f64 / fr).collect();
        let work_draws = draws.max(1);
        let mut top = String::new();
        if mode() == 1 {
            for (name, (t, d)) in pipes.iter().take(20) {
                let _ = write!(top, "; {} {:.2} ({:.0} draws)", short(name), ms(*t), *d as f64 / fr);
            }
        }
        tracing::info!(
            "pass times per frame (VICTORY_PASS_TIMES={}; the title's lists by timestamps where the pipeline or the targets \
             change, ms on the card): stamped {:.2}, of it ours at the lists' ends {:.2}, the title's barriers {:.2} ({:.0} calls, \
             {:.0} transitions, {:.0} UAV, {:.0} aliasing), draws and dispatches {:.2} ({:.2} ms per 1000); {:.0} stretches, \
             {:.0} draws and dispatches, {} pipelines, {} passes, {:.1} lists; of it in lists of the title's compute queues \
             {:.2} ({:.0} dispatches, {:.1} lists); by pipeline{top}",
            if mode() == 1 { "1" } else { "pass" },
            ms(s.all),
            ms(s.ours),
            ms(barrier_ticks),
            barrier_calls[0],
            barrier_calls[1],
            barrier_calls[2],
            barrier_calls[3],
            ms(s.all.saturating_sub(s.ours + barrier_ticks)),
            ms(s.all.saturating_sub(s.ours + barrier_ticks)) * 1000.0 / (work_draws as f64 / fr),
            stretches as f64 / fr,
            draws as f64 / fr,
            pipes.len(),
            passes.len(),
            s.lists as f64 / fr,
            ms(s.compute_queue.0),
            s.compute_queue.1 as f64 / fr,
            s.compute_queue.2 as f64 / fr,
        );
        let mut text = String::new();
        for (pass, (t, d, by)) in passes.iter().take(16) {
            let mut most: Vec<_> = by.iter().collect();
            most.sort_by(|a, b| b.1.cmp(a.1));
            let first = most.first().map_or(String::new(), |(p, t)| format!(", most {} {:.2}", short(p), ms(**t)));
            let _ = write!(text, "; {pass} {:.2} ({:.0} draws, {} pipelines{first})", ms(*t), *d as f64 / fr, by.len());
        }
        tracing::info!("pass times by pass per frame (VICTORY_PASS_TIMES; render targets, ms on the card){text}");
    }
}

impl Host {
    fn make_pass_ring(&self) -> windows::core::Result<Ring> {
        let Some((buffer, back)) = self.shared_buffer(8 * u64::from(RING)) else {
            return Err(windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY));
        };
        // SAFETY: plain object creation; a fresh mapping of that size.
        unsafe {
            std::ptr::write_bytes(back, 0, 8 * RING as usize);
            let mut heap: Option<ID3D12QueryHeap> = None;
            self.device.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: RING, NodeMask: 0 },
                &mut heap,
            )?;
            let heap = heap.ok_or_else(windows::core::Error::empty)?;
            let frequency = self.queue.GetTimestampFrequency()?;
            Ok(Ring { heap, buffer, back: back as usize, frequency })
        }
    }
}

/// A pass's name: its first render target's size and format, how many there
/// are, and whether it has depth.
pub(crate) fn pass_name(targets: &[usize], depth: usize) -> String {
    let describe = |r: usize| {
        crate::resource::host_resource(r as crate::object::This).map(|t| {
            // SAFETY: a plain query of a live resource.
            let d = unsafe { t.GetDesc() };
            format!("{}x{} f{}", d.Width, d.Height, d.Format.0)
        })
    };
    let first = targets.first().and_then(|&t| describe(t)).or_else(|| describe(depth).map(|d| format!("depth only {d}")));
    format!(
        "{}{}{}",
        first.unwrap_or_else(|| "no targets".into()),
        if targets.len() > 1 { format!(" x{}", targets.len()) } else { String::new() },
        if depth != 0 && !targets.is_empty() { " +depth" } else { "" }
    )
}

/// A pass's key: its targets.
pub(crate) fn pass_key(targets: &[usize], depth: usize) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ depth as u64;
    for &t in targets {
        h = (h ^ t as u64).wrapping_mul(0x0100_0000_01b3).rotate_left(23);
    }
    h | 1
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) static FORCED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// A list stamped as it is recorded, then moved (as a submission moves
    /// it), run, and landed: its stretches are read.
    #[test]
    fn a_moved_list_is_read_when_it_lands() {
        let Some(host) = host() else {
            return;
        };
        FORCED.store(true, Relaxed);
        let Ok(list) = host.new_list() else {
            FORCED.store(false, Relaxed);
            return;
        };
        let names = || ("a pipeline".to_string(), "a pass".to_string());
        work(&list, 1, 3, names);
        work(&list, 1, 3, names);
        work(&list, 2, 3, || ("another".to_string(), "a pass".to_string()));
        list.close();
        let moved = Box::new(list);
        {
            let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
            super::super::stages::idle_wait(super::super::stages::Why::Serial);
            *submitted += 1;
            // SAFETY: a closed list; the fence and event are the host's,
            // under its lock.
            unsafe {
                let run: ID3D12CommandList = moved.list.raw().cast().unwrap();
                host.queue.ExecuteCommandLists(&[Some(run)]);
                host.queue.Signal(&host.fence, *submitted).unwrap();
                host.fence.SetEventOnCompletion(*submitted, host.event).unwrap();
                WaitForSingleObject(host.event, INFINITE);
            }
        }
        let before = SUMS.lock().unwrap().as_ref().map_or(0, |s| s.lists);
        landed(&moved);
        let sums = SUMS.lock().unwrap().take().unwrap_or_default();
        FORCED.store(false, Relaxed);
        assert_eq!(sums.lists, before + 1, "the list's stamps were found");
        // Two stretches of draws (3 draws in all) and ours at the end.
        let draws: u64 = sums.by.values().map(|v| v.1).sum();
        let stretches: u64 = sums.by.values().map(|v| v.2).sum();
        assert_eq!((draws, stretches), (3, 2));
        assert!(LISTS.lock().unwrap().as_ref().is_none_or(|l| !l.contains_key(&id(&moved))), "forgotten");
    }

    #[test]
    fn a_pass_key_is_its_targets_and_never_compute() {
        use super::pass_key;
        assert_eq!(pass_key(&[1, 2], 3), pass_key(&[1, 2], 3));
        assert_ne!(pass_key(&[1, 2], 3), pass_key(&[2, 1], 3));
        assert_ne!(pass_key(&[1, 2], 3), pass_key(&[1, 2], 0));
        assert_ne!(pass_key(&[], 0), 0);
    }
}
