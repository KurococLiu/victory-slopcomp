//! Bindless usage feedback (`VICTORY_BINDLESS_FEEDBACK=1`; off by default). Ported from
//! skornuta/victory-memory-stack 0009-0012.
//!
//! Shaders pick most of the title's textures by index from the view heap: nothing on the CPU
//! says whether a frame read one, so the slot eviction (`crate::resource::slot_evict`) could
//! take no texture such a slot shows. With the switch the translator
//! (`victory_shader::emit::feedback_slot`) has every texture a shader takes from the view heap
//! store 1 into dword `index` of a raw buffer whose view is at the feedback slot of every host
//! view heap (`crate::descriptor::host::HostHeap::new`: the slot below the null slot, which the
//! heap keeps out of its dynamic region with the switch on). Every
//! `VICTORY_BINDLESS_FEEDBACK_EVERY` frames (4) a list ahead of a submission copies the buffer
//! down and clears it; when the card has run it, each slot found read gets the frame of that
//! copy as the last frame a shader read it ([`seen_since`]).
//!
//! The slot eviction may then take a texture that only such slots show, once none of them was
//! read for `VICTORY_BINDLESS_IDLE_S` seconds (60) and the feedback has watched that whole time
//! ([`covers`]). Its slots are parked (`crate::descriptor::host::HostHeap::park`): the texture
//! queue does not make them again by itself; a slot found read here again is unparked and due
//! at once ([`pre_list`]).
//!
//! Launch-time only, all three switches: the translator is told once, before the first shader,
//! and a translated shader keeps what it was translated with (the shader cache keys on it,
//! `crate::shader_cache`); the heaps' layout (the slot taken out of the dynamic region) is made
//! with the first heap.
//!
//! The buffer rests in the common state between submissions: the copy list goes COMMON ->
//! COPY_SOURCE (copied down) -> COPY_DEST (zeros copied in) -> COMMON, and the title's shaders
//! after it take it from COMMON as a UAV.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS;
use windows::core::Interface;

/// Whether shaders note the textures they take from the view heap.
/// Launch-time only, never a `crate::flip::Pair`: it changes every translated shader that takes
/// a texture from the heap (and with it the shader cache's key and the pipeline library's file),
/// and the layout of every host view heap; a shader keeps what it was translated with.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BINDLESS_FEEDBACK").is_some_and(|v| v == "1"))
}

/// Frames between copies of the buffer (`VICTORY_BINDLESS_FEEDBACK_EVERY`, 4; 1 to 64).
/// Launch-time, with [`on`].
fn every() -> u64 {
    static N: OnceLock<u64> = OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_BINDLESS_FEEDBACK_EVERY").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(4).clamp(1, 64)
    })
}

/// How long none of a texture's slots may have been read before the eviction may take it
/// (`VICTORY_BINDLESS_IDLE_S`, 60 s; 5 to 600), in milliseconds. Launch-time, with [`on`].
pub(crate) fn idle_ms() -> u64 {
    static S: OnceLock<u64> = OnceLock::new();
    *S.get_or_init(|| std::env::var("VICTORY_BINDLESS_IDLE_S").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(60).clamp(5, 600))
        * 1000
}

/// Since the start: copies landed, slots found read in them (summed), slots unparked, slots of
/// textures let go unread that the queue came to and parked instead of making them, and slots
/// a shader was seen reading that were left parked because they lie in a cell of the hole a list
/// of ours holds.
pub(crate) static STATS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// Since the start ([`log`]): copies recorded; frames from a copy's recording to its reading,
/// summed over the copies read and at most; copies due but not recorded as no read-back
/// buffer was free (all three still on the card or not sent); nanoseconds the submitting
/// thread spent in [`pre_list`] (landing, recording, unparking), and at most in one call.
static LATE: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Per view heap slot: the frame (plus one) of the copy that last found it read; 0 never.
static LAST_SEEN: OnceLock<Vec<AtomicU32>> = OnceLock::new();

/// The frame of the first copy that landed: what the feedback has watched since (0: none).
static COVERED_FROM: AtomicU64 = AtomicU64::new(0);

/// Whether a shader read view heap slot `slot` after frame `cutoff`, as far as the copies
/// landed so far say.
pub(crate) fn seen_since(slot: u32, cutoff: u64) -> bool {
    LAST_SEEN
        .get()
        .and_then(|s| s.get(slot as usize))
        .is_some_and(|f| u64::from(f.load(Relaxed)) > cutoff + 1)
}

/// Whether the feedback has watched every frame since `cutoff`: a slot it never found read
/// since then was not read.
pub(crate) fn covers(cutoff: u64) -> bool {
    let from = COVERED_FROM.load(Relaxed);
    from != 0 && from <= cutoff
}

struct Back {
    buffer: ID3D12Resource,
    data: usize,
    /// The fence value of the submission that copied into it: 0 free, `u64::MAX` recorded
    /// and not sent yet.
    fence: u64,
    /// The frame the copy was recorded in.
    frame: u64,
}

struct State {
    buffer: ID3D12Resource,
    zeros: ID3D12Resource,
    slots: u32,
    backs: Vec<Back>,
    lists: Vec<(ID3D12CommandAllocator, ID3D12GraphicsCommandList, u64)>,
    last: u64,
}

// SAFETY: D3D12 objects (free-threaded) and persistent mappings, used under the lock.
unsafe impl Send for State {}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// The feedback buffer, made on the first ask (with `slots` dwords: the view heap's slots up
/// to and with its null slot); `None` without the switch or if it could not be made.
fn buffer(slots: u32) -> Option<ID3D12Resource> {
    if !on() {
        return None;
    }
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = guard.as_ref() {
        return Some(s.buffer.clone());
    }
    let host = crate::host::host()?;
    let bytes = u64::from(slots) * 4;
    let buffer = host.uav_buffer(bytes)?;
    crate::host::name(&buffer, || "bindless feedback".into());
    let (zeros, data) = host.upload_buffer(bytes)?;
    // SAFETY: the upload buffer's mapping, `bytes` long.
    unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    crate::host::name(&zeros, || "bindless feedback zeros".into());
    let mut backs = Vec::new();
    for _ in 0..3 {
        let (b, d) = host.shared_buffer(bytes)?;
        crate::host::name(&b, || "bindless feedback read-back".into());
        backs.push(Back { buffer: b, data: d as usize, fence: 0, frame: 0 });
    }
    let _ = LAST_SEEN.set((0..slots).map(|_| AtomicU32::new(0)).collect());
    tracing::info!(
        slots,
        every = every(),
        idle_s = idle_ms() / 1000,
        "VICTORY_BINDLESS_FEEDBACK=1: shaders note the textures they take from the view heap"
    );
    *guard = Some(State { buffer: buffer.clone(), zeros, slots, backs, lists: Vec::new(), last: 0 });
    Some(buffer)
}

/// For a view heap just made null (`HostHeap::new`): writes the feedback buffer's view into
/// slot `slot` at `at` (a raw UAV over all of it). Whether it did.
pub(crate) fn install(at: D3D12_CPU_DESCRIPTOR_HANDLE, slot: u32) -> bool {
    let Some(host) = crate::host::host() else {
        return false;
    };
    // One dword per slot up to and with the null slot (the one above this one).
    let slots = slot + 2;
    let Some(buffer) = buffer(slots) else {
        return false;
    };
    let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_UAV { NumElements: slots, Flags: D3D12_BUFFER_UAV_FLAG_RAW, ..Default::default() },
        },
    };
    // SAFETY: a slot of a live view heap; a live buffer of `slots` dwords.
    unsafe { host.device.CreateUnorderedAccessView(&buffer, None, Some(&desc), at) };
    true
}

/// At submission, once the waiting slots are made: lands the copies the card has run (and
/// unparks the parked slots found read), and every [`every`] frames the list that copies the
/// buffer down and clears it, to go first in the submission. The caller marks it sent with the
/// submission's fence value ([`sent`]).
pub(crate) fn pre_list() -> Option<ID3D12CommandList> {
    let began = std::time::Instant::now();
    let host = crate::host::host()?;
    // SAFETY: a plain query of the host's fence.
    let completed = crate::host::card_fence().map_or(0, |f| unsafe { f.GetCompletedValue() });
    let frame = crate::frame::current();
    let mut seen_now: Vec<u32> = Vec::new();
    let list = {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let state = guard.as_mut()?;
        land(state, completed, frame, &mut seen_now);
        record(host, state, frame, completed)
    };
    if !seen_now.is_empty() {
        let n = crate::descriptor::unpark_seen(&seen_now);
        STATS[2].fetch_add(n, Relaxed);
    }
    let ns = began.elapsed().as_nanos() as u64;
    LATE[4].fetch_add(ns, Relaxed);
    LATE[5].fetch_max(ns, Relaxed);
    list
}

/// Whether a read-back buffer whose copy went with the submission signalled with `fence` (0:
/// free, `u64::MAX`: recorded, not sent yet) may be read with the card's fence at `completed`:
/// only once the card signalled that submission, never one not sent (a removed device reads
/// `u64::MAX`).
fn landed(fence: u64, completed: u64) -> bool {
    fence != 0 && fence != u64::MAX && fence <= completed
}

/// The copies the card has run: each slot found read gets the copy's frame and goes into
/// `seen`.
fn land(state: &mut State, completed: u64, frame: u64, seen: &mut Vec<u32>) {
    let Some(last) = LAST_SEEN.get() else { return };
    for back in state.backs.iter_mut().filter(|b| landed(b.fence, completed)) {
        let late = frame.saturating_sub(back.frame);
        LATE[1].fetch_add(late, Relaxed);
        LATE[2].fetch_max(late, Relaxed);
        // SAFETY: the read-back buffer's mapping, `slots` dwords, written by a list that has run.
        let words = unsafe { std::slice::from_raw_parts(back.data as *const u32, state.slots as usize) };
        let stamp = (back.frame + 1).min(u64::from(u32::MAX)) as u32;
        let mut found = 0u64;
        for (slot, &word) in words.iter().enumerate() {
            if word != 0 {
                found += 1;
                if let Some(f) = last.get(slot) {
                    f.store(stamp, Relaxed);
                }
                seen.push(slot as u32);
            }
        }
        STATS[0].fetch_add(1, Relaxed);
        STATS[1].fetch_add(found, Relaxed);
        if COVERED_FROM.load(Relaxed) == 0 {
            COVERED_FROM.store(back.frame.max(1), Relaxed);
        }
        back.fence = 0;
    }
}

/// The copy list, if one is due and a read-back buffer is free.
fn record(host: &crate::host::Host, state: &mut State, frame: u64, completed: u64) -> Option<ID3D12CommandList> {
    if state.last != 0 && frame < state.last + every() {
        return None;
    }
    let Some(back) = state.backs.iter().position(|b| b.fence == 0) else {
        LATE[3].fetch_add(1, Relaxed);
        return None;
    };
    let at = match state.lists.iter().position(|l| l.2 <= completed) {
        Some(at) => at,
        None => {
            // SAFETY: plain object creation.
            let made: windows::core::Result<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)> = unsafe {
                (|| {
                    let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                    let list: ID3D12GraphicsCommandList =
                        host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                    list.Close()?;
                    Ok((allocator, list))
                })()
            };
            match made {
                Ok((a, l)) => {
                    state.lists.push((a, l, 0));
                    state.lists.len() - 1
                }
                Err(e) => {
                    tracing::warn!(error = %e, "bindless feedback: no list for the copy");
                    return None;
                }
            }
        }
    };
    let bytes = u64::from(state.slots) * 4;
    let (allocator, list, _) = &state.lists[at];
    let (b, rb, z) = (&state.buffer, &state.backs[back].buffer, &state.zeros);
    let t = crate::host::transition;
    let (common, source, dest) = (D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
    // SAFETY: the allocator's last list has run; live buffers of `bytes` bytes.
    let recorded = unsafe {
        (|| -> windows::core::Result<()> {
            allocator.Reset()?;
            list.Reset(allocator, None)?;
            list.ResourceBarrier(&[t(b, common, source)]);
            list.CopyBufferRegion(rb, 0, b, 0, bytes);
            list.ResourceBarrier(&[t(b, source, dest)]);
            list.CopyBufferRegion(b, 0, z, 0, bytes);
            list.ResourceBarrier(&[t(b, dest, common)]);
            list.Close()
        })()
    };
    if let Err(e) = recorded {
        tracing::warn!(error = %e, "bindless feedback: the copy could not be recorded");
        return None;
    }
    let out = list.cast().ok();
    state.backs[back].fence = u64::MAX;
    state.backs[back].frame = frame;
    state.lists[at].2 = u64::MAX;
    state.last = frame;
    LATE[0].fetch_add(1, Relaxed);
    out
}

/// For the memory line (`crate::resource::mem_line`, once a second): the copies' rotation.
pub(crate) fn log() {
    let l = |i: usize| LATE[i].load(Relaxed);
    let read = STATS[0].load(Relaxed);
    tracing::info!(
        "bindless feedback line (VICTORY_BINDLESS_FEEDBACK=1), since the start: copies recorded {}, read {}, frames from a copy to its reading {:.1} on average, {} at most; due but not recorded as no read-back buffer was free {}; the submitting thread in its landing, recording and unparking {:.1} ms in all, {} us at most in one call (it never waits for the card: it reads only copies whose submission's fence the card has passed)",
        l(0),
        read,
        l(1) as f64 / read.max(1) as f64,
        l(2),
        l(3),
        l(4) as f64 / 1e6,
        l(5) / 1000,
    );
}

/// The list [`pre_list`] gave goes in the submission signalled with fence value `fence`.
pub(crate) fn sent(fence: u64) {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(state) = guard.as_mut() {
        for b in state.backs.iter_mut().filter(|b| b.fence == u64::MAX) {
            b.fence = fence;
        }
        for l in state.lists.iter_mut().filter(|l| l.2 == u64::MAX) {
            l.2 = fence;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A slot read at frame 100 is seen since frame 99, not since frame 100; coverage starts at
    /// the first landed copy.
    #[test]
    fn seen_since_and_covers_go_by_the_copies_frames() {
        let _ = LAST_SEEN.set((0..8).map(|_| AtomicU32::new(0)).collect());
        let last = LAST_SEEN.get().unwrap();
        last[3].store(101, Relaxed);
        assert!(seen_since(3, 99));
        assert!(!seen_since(3, 100));
        assert!(!seen_since(4, 0), "never read");
        assert!(!seen_since(1_000_000, 0), "past the heap");
        assert!(!covers(500), "nothing landed yet");
        COVERED_FROM.store(200, Relaxed);
        assert!(covers(200) && covers(900));
        assert!(!covers(150), "not watched since 150");
        COVERED_FROM.store(0, Relaxed);
    }

    /// The rotation reads a read-back buffer only once the card passed the fence of the
    /// submission its copy went with: not a free one, not one recorded and not sent, not one
    /// still on the card (whatever the card's fence reads, a removed device's `u64::MAX` too).
    #[test]
    fn a_read_back_is_read_only_after_the_card_ran_its_copy() {
        assert!(!landed(0, 100), "free");
        assert!(!landed(u64::MAX, 100), "recorded, not sent");
        assert!(!landed(u64::MAX, u64::MAX), "not sent, the device removed");
        assert!(!landed(101, 100), "still on the card");
        assert!(landed(100, 100) && landed(100, 250), "the card passed it");
        assert!(landed(5, u64::MAX), "sent, the card's fence past it");
    }
}
