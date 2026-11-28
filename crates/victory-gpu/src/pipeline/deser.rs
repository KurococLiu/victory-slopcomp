//! Device methods 0x1c8
//! (graphics) and 0x218 (compute) take a pipeline in its serialized form, made
//! offline: finished GPU code per hardware stage, the register state as a
//! packet, and metadata. We decode the description and count; console GPU code
//! is never run.
//!
//! Description layouts (x64):
//!
//! ```text
//! graphics, 0x108 B: +0x00 root signature (one of ours), +0x08 packet, +0x10 its
//!   size, +0x18 metadata, +0x20 its size, then seven stage records of 0x20 B
//!   {code, code size, metadata, metadata size} for the hardware stages
//!   PS +0x28, VS +0x48, GS +0x68, ES +0x88, HS +0xa8, LS +0xc8, FS +0xe8
//!   (FS: the fetch shader).
//! compute, 0x48 B: the same head, the CS record at +0x28.
//! ```
//!
//! - `VICTORY_DESER_LOG=1` (a `crate::flip::Pair`, counting only): once a second
//!   the calls, distinct descriptions, which stages are present, their code
//!   sizes, and how many stage codes are byte for byte the native code of a
//!   container the title also handed us through the plain creation path (by
//!   BLAKE3 of the code bytes, first 8 bytes; this is not the pipeline-key
//!   hash, which is over the whole container). The first four calls of each
//!   kind are logged field by field with the first bytes of every blob.
//! - `VICTORY_DESER_MAKE=1` (launch time: a pipeline handed out stays the
//!   title's for the rest of the run, so an arm flip could not take it back):
//!   a compute description whose CS code is a known container's native code
//!   gets that container's pipeline, made as `create_compute` makes it.
//!   Graphics descriptions keep failing: their state (blend, raster, render
//!   target formats, input layout) is in the packet, whose format we do not
//!   know, and our plain graphics path makes no host pipeline anyway.
//!
//! - `VICTORY_DESER_JOIN=1` (launch time: a diagnostic, and a container seen
//!   before the index started would never be found): joins stages to
//!   containers by the 16-byte shader hash console code starts with
//!   ([`lead_hash`]), against each container's `HASH` part and its programs'
//!   own leading hash; counts each call's stage mask and the compute wave
//!   widths (ours, and the title packet's dword 4 bit 0x100000).
//!
//! Containers are indexed by their programs' code from the first one on when
//! any of these variables is set at start (launch time: a container seen
//! before the index started would never be found).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use super::Shader;
use crate::object::{HRESULT, Iid, This};

/// One hardware stage of a serialized description.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StageBlob {
    pub(crate) code: u64,
    pub(crate) code_size: u64,
    pub(crate) meta: u64,
    pub(crate) meta_size: u64,
}

/// The head both descriptions share.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Head {
    pub(crate) root: u64,
    pub(crate) packet: u64,
    pub(crate) packet_size: u64,
    pub(crate) meta: u64,
    pub(crate) meta_size: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GraphicsDesc {
    pub(crate) head: Head,
    /// PS, VS, GS, ES, HS, LS, FS.
    pub(crate) stages: [StageBlob; 7],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ComputeDesc {
    pub(crate) head: Head,
    pub(crate) cs: StageBlob,
}

const _: () = assert!(size_of::<StageBlob>() == 0x20);
const _: () = assert!(size_of::<Head>() == 0x28);
const _: () = assert!(size_of::<GraphicsDesc>() == 0x108);
const _: () = assert!(size_of::<ComputeDesc>() == 0x48);

/// Stage names, by our index: the graphics records in order, then CS.
const STAGES: [&str; 8] = ["ps", "vs", "gs", "es", "hs", "ls", "fs", "cs"];
const CS: usize = 7;

/// Larger code than this is not read (counted as too big).
const MOST_CODE: u64 = 16 << 20;

impl GraphicsDesc {
    pub(crate) fn from_bytes(b: &[u8; 0x108]) -> Self {
        // SAFETY: plain integers, any bit pattern; the size is asserted.
        unsafe { b.as_ptr().cast::<Self>().read_unaligned() }
    }
}

impl ComputeDesc {
    pub(crate) fn from_bytes(b: &[u8; 0x48]) -> Self {
        // SAFETY: as above.
        unsafe { b.as_ptr().cast::<Self>().read_unaligned() }
    }
}

/// The stages a description has code for: our index and the record.
fn present(stages: &[(usize, StageBlob)]) -> impl Iterator<Item = &(usize, StageBlob)> {
    stages.iter().filter(|(_, s)| s.code != 0 && s.code_size != 0)
}

/// The first 8 bytes of BLAKE3, as `Shader::hash` prints them.
fn code_hash(code: &[u8]) -> u64 {
    let h = blake3::hash(code);
    u64::from_be_bytes(h.as_bytes()[..8].try_into().unwrap_or([0; 8]))
}

/// A code-size class: below 1, 4, 16, 64 KiB, and above.
fn size_class(len: u64) -> usize {
    match len {
        0..1024 => 0,
        1024..4096 => 1,
        4096..16384 => 2,
        16384..65536 => 3,
        _ => 4,
    }
}

fn log_on() -> bool {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_DESER_LOG");
    ON.get() == Some("1")
}

fn make_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_DESER_MAKE").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "serialized compute pipelines whose code a container holds are made from it (VICTORY_DESER_MAKE=1, launch time)"
            );
        }
        on
    })
}

/// Whether containers are indexed by their programs' code.
fn indexing() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| {
        ["VICTORY_DESER_LOG", "VICTORY_DESER_MAKE", "VICTORY_DESER_JOIN"]
            .iter()
            .any(|v| std::env::var_os(v).is_some())
    });
    *ON
}

#[derive(Default)]
struct State {
    /// Stage code hashes the title passed: the stages (bits) they came as.
    passed: HashMap<u64, u8>,
    /// Containers' native program code hashes: the container.
    programs: HashMap<u64, Arc<Shader>>,
    /// Containers' pixel programs by code length: the hash of the code with
    /// its export patch slots zeroed, and those slots.
    pixel: HashMap<usize, Vec<(u64, Vec<(usize, usize)>)>>,
    /// Passed hashes equal to a container program's.
    matched: HashSet<u64>,
    /// Passed pixel code equal to a container's outside its export slots.
    masked: HashSet<u64>,
    /// Distinct descriptions (packet bytes and stage hashes).
    descs: HashSet<u64>,
    /// Matched hashes by passed stage.
    matched_by: [u64; 8],
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Counters: calls graphics, compute (since start); calls in the window
/// graphics, compute; stage presence [8]; size classes [5]; unreadable;
/// too big; made; asked to make but no container held the code.
const CALLS: usize = 0;
const WINDOW: usize = 2;
const PRESENT: usize = 4;
const SIZES: usize = 12;
const UNREADABLE: usize = 17;
const TOO_BIG: usize = 18;
const MADE: usize = 19;
const UNMATCHED: usize = 20;
static N: [AtomicU64; 21] = [const { AtomicU64::new(0) }; 21];

/// Export patch slots of a pixel program, as byte ranges of its code.
fn patch_ranges(p: &victory_shader::NativeProgram) -> Vec<(usize, usize)> {
    match &p.io {
        victory_shader::native::StageIo::Ps { patches, .. } => patches
            .iter()
            .map(|x| (x.offset as usize * 4, x.offset as usize * 4 + x.code.len() * 4))
            .collect(),
        _ => Vec::new(),
    }
}

fn masked_hash(code: &[u8], ranges: &[(usize, usize)]) -> u64 {
    let mut c = code.to_vec();
    for &(a, b) in ranges {
        if let Some(r) = c.get_mut(a..b.min(code.len())) {
            r.fill(0);
        }
    }
    code_hash(&c)
}

/// A new container the title handed us through the plain creation path.
pub(super) fn container(shader: &Arc<Shader>) {
    if !indexing() {
        return;
    }
    let programs = shader.programs();
    if join_on() {
        join_container(shader, programs.as_deref().unwrap_or(&[]));
    }
    let Some(programs) = programs else {
        return;
    };
    let mut guard = state();
    let s: &mut State = &mut guard;
    for p in &programs {
        let h = code_hash(&p.code);
        s.programs.entry(h).or_insert_with(|| shader.clone());
        if let Some(&bits) = s.passed.get(&h)
            && s.matched.insert(h)
        {
            for (i, m) in s.matched_by.iter_mut().enumerate() {
                *m += u64::from(bits >> i & 1);
            }
        }
        if p.stage == victory_shader::HwStage::Ps {
            let ranges = patch_ranges(p);
            let m = masked_hash(&p.code, &ranges);
            s.pixel.entry(p.code.len()).or_default().push((m, ranges));
        }
    }
}

/// `n` bytes of title memory at `at`, if all of them can be read.
fn read(at: u64, n: u64) -> Option<Vec<u8>> {
    let mut b = vec![0u8; usize::try_from(n).ok()?];
    (at != 0 && crate::host::read_into(at as *const u8, &mut b)).then_some(b)
}

fn head_hex(at: u64, size: u64) -> String {
    match read(at, size.min(32)) {
        Some(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
        None if at == 0 => "-".into(),
        None => "unreadable".into(),
    }
}

/// Device methods 0x1c8 (`compute` false) and 0x218: decodes and counts with
/// `VICTORY_DESER_LOG=1`; with `VICTORY_DESER_MAKE=1` makes a compute
/// pipeline from a matching container (`Some(answer)`). `None`: the caller
/// fails the call as before.
pub(crate) fn called(compute: bool, desc: *const u8, iid: *const Iid, out: *mut This) -> Option<HRESULT> {
    let log = log_on();
    let make = compute && make_on();
    let join = join_on();
    if !log && !make && !join {
        return None;
    }
    let kind = usize::from(compute);
    let calls = N[CALLS + kind].fetch_add(1, Relaxed) + 1;
    N[WINDOW + kind].fetch_add(1, Relaxed);
    let (head, stages): (Head, Vec<(usize, StageBlob)>) = if compute {
        let mut b = [0u8; 0x48];
        if desc.is_null() || !crate::host::read_into(desc, &mut b) {
            N[UNREADABLE].fetch_add(1, Relaxed);
            return None;
        }
        let d = ComputeDesc::from_bytes(&b);
        (d.head, vec![(CS, d.cs)])
    } else {
        let mut b = [0u8; 0x108];
        if desc.is_null() || !crate::host::read_into(desc, &mut b) {
            N[UNREADABLE].fetch_add(1, Relaxed);
            return None;
        }
        let d = GraphicsDesc::from_bytes(&b);
        (d.head, d.stages.iter().copied().enumerate().collect())
    };
    if join {
        join_call(compute, &head, &stages);
    }
    if !log && !make {
        return None;
    }
    let mut hashes: Vec<(usize, u64, u64)> = Vec::new();
    for &(i, s) in present(&stages) {
        if log {
            N[PRESENT + i].fetch_add(1, Relaxed);
            N[SIZES + size_class(s.code_size)].fetch_add(1, Relaxed);
        }
        if s.code_size > MOST_CODE {
            N[TOO_BIG].fetch_add(1, Relaxed);
            continue;
        }
        let Some(code) = read(s.code, s.code_size) else {
            N[UNREADABLE].fetch_add(1, Relaxed);
            continue;
        };
        let h = code_hash(&code);
        hashes.push((i, h, s.code_size));
        if log {
            let mut guard = state();
            let st: &mut State = &mut guard;
            *st.passed.entry(h).or_default() |= 1 << i;
            if st.programs.contains_key(&h) {
                if st.matched.insert(h) {
                    st.matched_by[i] += 1;
                }
            } else if i == 0 && !st.masked.contains(&h) {
                let same = st
                    .pixel
                    .get(&code.len())
                    .is_some_and(|c| c.iter().any(|(m, r)| masked_hash(&code, r) == *m));
                if same {
                    st.masked.insert(h);
                }
            }
        }
    }
    if log {
        let packet = if head.packet_size <= 1 << 16 { read(head.packet, head.packet_size) } else { None };
        let mut key = blake3::Hasher::new();
        key.update(packet.as_deref().unwrap_or(&[]));
        for (i, h, _) in &hashes {
            key.update(&[*i as u8]);
            key.update(&h.to_le_bytes());
        }
        let key = u64::from_le_bytes(key.finalize().as_bytes()[..8].try_into().unwrap_or([0; 8]));
        state().descs.insert(key);
        if calls <= 4 {
            let what: Vec<String> = present(&stages)
                .map(|(i, s)| {
                    let h = hashes.iter().find(|x| x.0 == *i).map_or("-".to_owned(), |x| format!("{:016x}", x.1));
                    format!(
                        "{} code {:#x}+{:#x} hash {h} head {} meta {:#x}+{:#x} head {}",
                        STAGES[*i],
                        s.code,
                        s.code_size,
                        head_hex(s.code, s.code_size),
                        s.meta,
                        s.meta_size,
                        head_hex(s.meta, s.meta_size)
                    )
                })
                .collect();
            tracing::info!(
                kind = if compute { "compute" } else { "graphics" },
                calls,
                root = format_args!("{:#x}", head.root),
                packet = format_args!("{:#x}+{:#x}", head.packet, head.packet_size),
                packet_head = head_hex(head.packet, head.packet_size),
                meta = format_args!("{:#x}+{:#x}", head.meta, head.meta_size),
                meta_head = head_hex(head.meta, head.meta_size),
                "pipeline deserialize: {}",
                what.join("; ")
            );
        }
    }
    if make {
        let shader = hashes
            .iter()
            .find(|x| x.0 == CS)
            .and_then(|x| state().programs.get(&x.1).cloned());
        match shader {
            Some(shader) if shader.stage == "compute" => {
                N[MADE].fetch_add(1, Relaxed);
                return Some(super::hand_out(vec![shader], None, iid, out));
            }
            _ => {
                N[UNMATCHED].fetch_add(1, Relaxed);
            }
        }
    }
    None
}

/// The line, once a second (`crate::title_counters::line`).
pub(crate) fn line(secs: f64) {
    if join_on() {
        join_line();
    }
    if !log_on() && !make_on() {
        return;
    }
    let n = |i: usize| N[i].load(Relaxed);
    let window = [0, 1].map(|k| N[WINDOW + k].swap(0, Relaxed) as f64 / secs);
    let present: Vec<String> = (0..8).map(|i| format!("{} {}", STAGES[i], n(PRESENT + i))).collect();
    let sizes: Vec<String> = (0..5).map(|i| n(SIZES + i).to_string()).collect();
    let s = state();
    let by: Vec<String> = (0..8).map(|i| format!("{} {}", STAGES[i], s.matched_by[i])).collect();
    tracing::info!(
        "pipeline deserialize (VICTORY_DESER_LOG=1): calls graphics {} compute {} (per second {:.1} {:.1}); distinct descs {}; \
         stages present [{}]; code size classes <1k <4k <16k <64k more [{}]; distinct stage codes {}, equal to a container's \
         program code {} [{}], pixel equal outside export slots {}; container programs indexed {}; unreadable {} too big {}; \
         made {} not made (no container) {}",
        n(CALLS),
        n(CALLS + 1),
        window[0],
        window[1],
        s.descs.len(),
        present.join(" "),
        sizes.join(" "),
        s.passed.len(),
        s.matched.len(),
        by.join(" "),
        s.masked.len(),
        s.programs.len(),
        n(UNREADABLE),
        n(TOO_BIG),
        n(MADE),
        n(UNMATCHED)
    );
}

fn join_on() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VICTORY_DESER_JOIN").is_some_and(|v| v == "1"));
    *ON
}

/// The 16-byte shader hash console code starts with: two `v_nop` in VOP3 form
/// with a literal (src2 = 0xff), 12 bytes each, 8 payload bytes in each: the
/// low 16 bits of the first dword (vdst, abs, opsel, clamp), the low 8 bits of
/// src0 and of src1 (VGPR operands, 0x100 | byte), then the literal, in that
/// order (checked by eye against a vertex stage's metadata, 11-27 launch).
/// `None` if the code does not start so.
pub(crate) fn lead_hash(code: &[u8]) -> Option<[u8; 16]> {
    let d = |i: usize| Some(u32::from_le_bytes(code.get(4 * i..4 * i + 4)?.try_into().ok()?));
    let mut h = [0u8; 16];
    for n in 0..2 {
        let (a, b, lit) = (d(3 * n)?, d(3 * n + 1)?, d(3 * n + 2)?);
        if a & 0xffff_0000 != 0xd580_0000 || b & 0xfffe_0100 != 0x03fe_0100 {
            return None;
        }
        let p = &mut h[8 * n..8 * n + 8];
        p[..2].copy_from_slice(&(a as u16).to_le_bytes());
        p[2] = b as u8;
        p[3] = (b >> 9) as u8;
        p[4..].copy_from_slice(&lit.to_le_bytes());
    }
    Some(h)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A stage mask as names (`ps+gs`).
fn mask_name(m: u8) -> String {
    let s: Vec<&str> = (0..8).filter(|i| m >> i & 1 == 1).map(|i| STAGES[i]).collect();
    if s.is_empty() { "none".into() } else { s.join("+") }
}

/// A container, and its CS program's lanes (`Some(wave64)`).
type Held = (Arc<Shader>, Option<bool>);

#[derive(Default)]
struct Join {
    /// Stage hashes passed: calls per stage slot; for CS whether the
    /// packet said wave32.
    passed: HashMap<[u8; 16], ([u64; 8], Option<bool>)>,
    /// Containers by their `HASH` part's digest.
    by_part: HashMap<[u8; 16], Held>,
    /// Containers by their programs' leading hash.
    by_code: HashMap<[u8; 16], Held>,
    /// Compute containers and whether their CS runs 64 lanes.
    compute: Vec<(Arc<Shader>, bool)>,
    /// Containers indexed, with a `HASH` part, whose part equals one of
    /// their programs' leading hashes.
    containers: [u64; 3],
    /// Calls per stage mask, graphics and compute.
    masks: [HashMap<u8, u64>; 2],
    /// Stage records read, per slot: with no decodable hash; whose hash is
    /// also in their own metadata.
    no_hash: [u64; 8],
    in_meta: [u64; 8],
    /// Compute calls whose packet dword 4 has 0x100000 clear, set.
    packet_w32: [u64; 2],
    /// Examples shown: leading dwords, containers, matches, misses.
    shown: [u32; 4],
}

static JOIN: LazyLock<Mutex<Join>> = LazyLock::new(Default::default);

fn join() -> std::sync::MutexGuard<'static, Join> {
    JOIN.lock().unwrap_or_else(|e| e.into_inner())
}

fn join_container(shader: &Arc<Shader>, programs: &[victory_shader::NativeProgram]) {
    use victory_shader::{Container, FourCC, HwStage};
    // DxcShaderHash: u32 flags, then the 16-byte digest.
    let part: Option<[u8; 16]> = Container::parse(&shader.container)
        .ok()
        .and_then(|c| c.part(FourCC::HASH)?.data.get(4..20)?.try_into().ok());
    let cs = programs.iter().find(|p| p.stage == HwStage::Cs).map(|p| p.wave64);
    let leads: Vec<[u8; 16]> = programs.iter().filter_map(|p| lead_hash(&p.code)).collect();
    let mut j = join();
    j.containers[0] += 1;
    if let Some(h) = part {
        j.containers[1] += 1;
        j.containers[2] += u64::from(leads.contains(&h));
        j.by_part.entry(h).or_insert_with(|| (shader.clone(), cs));
    }
    for p in programs {
        if let Some(h) = lead_hash(&p.code) {
            let w = (p.stage == HwStage::Cs).then_some(p.wave64);
            j.by_code.entry(h).or_insert_with(|| (shader.clone(), w));
        }
    }
    if let Some(w64) = cs
        && shader.stage == "compute"
    {
        j.compute.push((shader.clone(), w64));
    }
    if j.shown[1] < 5 {
        j.shown[1] += 1;
        let leads: Vec<String> = leads.iter().map(|h| hex(h)).collect();
        tracing::info!(
            "pipeline deserialize join: container {} {} HASH part {} programs' leading hashes [{}]",
            shader.stage,
            shader.hash,
            part.map_or("none".into(), |h| hex(&h)),
            leads.join(" ")
        );
    }
}

/// Metadata larger than this is not searched for the hash.
const MOST_META: u64 = 1 << 16;

fn join_call(compute: bool, head: &Head, stages: &[(usize, StageBlob)]) {
    let mut mask = 0u8;
    let mut leads = Vec::new();
    for &(i, s) in present(stages) {
        mask |= 1 << i;
        let lead = read(s.code, s.code_size.min(24));
        let meta = if s.meta_size <= MOST_META { read(s.meta, s.meta_size) } else { None };
        leads.push((i, lead, meta));
    }
    // IsWave32: dword 4 of the packet, bit 0x100000.
    let wave32 = (compute && head.packet != 0 && head.packet_size >= 20)
        .then(|| read(head.packet + 16, 4))
        .flatten()
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) & 0x10_0000 != 0);
    let mut guard = join();
    let j: &mut Join = &mut guard;
    *j.masks[usize::from(compute)].entry(mask).or_default() += 1;
    if let Some(w) = wave32 {
        j.packet_w32[usize::from(w)] += 1;
    }
    for (i, lead, meta) in leads {
        let h = lead.as_deref().and_then(lead_hash);
        if j.shown[0] < 1
            && let Some(raw) = &lead
        {
            j.shown[0] += 1;
            let dwords: Vec<String> = raw
                .chunks_exact(4)
                .map(|c| format!("{:08x}", u32::from_le_bytes([c[0], c[1], c[2], c[3]])))
                .collect();
            tracing::info!(
                "pipeline deserialize join: first {} stage's leading dwords [{}] decode to {}",
                STAGES[i],
                dwords.join(" "),
                h.map_or("none".into(), |h| hex(&h))
            );
        }
        let Some(h) = h else {
            j.no_hash[i] += 1;
            continue;
        };
        let at = meta.as_deref().and_then(|m| m.windows(16).position(|w| w == h));
        j.in_meta[i] += u64::from(at.is_some());
        let e = j.passed.entry(h).or_default();
        e.0[i] += 1;
        if i == CS && wave32.is_some() {
            e.1 = wave32;
        }
        let hit = j
            .by_part
            .get(&h)
            .map(|x| ("HASH part", x))
            .or_else(|| j.by_code.get(&h).map(|x| ("program code", x)));
        let at = at.map_or("not in its metadata".into(), |a| format!("in its metadata at {a:#x}"));
        match hit {
            Some((via, (s, _))) if j.shown[2] < 5 => {
                j.shown[2] += 1;
                tracing::info!(
                    "pipeline deserialize join: match {} stage hash {} ({at}) = container {} {} by {via}",
                    STAGES[i],
                    hex(&h),
                    s.stage,
                    s.hash
                );
            }
            None if j.shown[3] < 5 => {
                j.shown[3] += 1;
                tracing::info!(
                    "pipeline deserialize join: miss {} stage hash {} ({at}): no container has it as HASH part or leading hash \
                     (so far)",
                    STAGES[i],
                    hex(&h)
                );
            }
            _ => {}
        }
    }
}

fn join_line() {
    let j = join();
    let (mut seen, mut part, mut code, mut either) = ([0u64; 8], [0u64; 8], [0u64; 8], [0u64; 8]);
    let (mut matched, mut translated, mut agree, mut disagree) = (0u64, 0u64, 0u64, 0u64);
    for (h, (calls, w32)) in &j.passed {
        let p = j.by_part.get(h);
        let c = j.by_code.get(h);
        for i in 0..8 {
            seen[i] += calls[i];
            part[i] += if p.is_some() { calls[i] } else { 0 };
            code[i] += if c.is_some() { calls[i] } else { 0 };
            either[i] += if p.or(c).is_some() { calls[i] } else { 0 };
        }
        if let Some((s, w64)) = p.or(c) {
            matched += 1;
            translated += u64::from(matches!(s.translated.get(), Some(Some(_))));
            if let (Some(w32), Some(w64)) = (w32, w64) {
                if *w32 != *w64 {
                    agree += 1;
                } else {
                    disagree += 1;
                }
            }
        }
    }
    let mut waves = [0u64; 4];
    for (s, w64) in &j.compute {
        let t = matches!(s.translated.get(), Some(Some(_)));
        waves[usize::from(*w64)] += 1;
        waves[2 + usize::from(*w64)] += u64::from(t);
    }
    let slots = |v: &[u64; 8]| -> String {
        let s: Vec<String> = (0..8).map(|i| format!("{} {}", STAGES[i], v[i])).collect();
        s.join(" ")
    };
    let sum = |v: &[u64; 8]| v.iter().sum::<u64>();
    let top = |m: &HashMap<u8, u64>| -> String {
        let mut v: Vec<(u8, u64)> = m.iter().map(|(k, n)| (*k, *n)).collect();
        v.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v.iter().take(10).map(|(k, n)| format!("{}:{n}", mask_name(*k))).collect::<Vec<_>>().join(" ")
    };
    tracing::info!(
        "pipeline deserialize join (VICTORY_DESER_JOIN=1): stage records with a hash {} [{}]; no decodable hash {} [{}]; \
         hash also in own metadata {}; matched a container {} [{}], by HASH part {} [{}], by program leading hash {} [{}]; \
         distinct stage hashes {}, matched {}, of them translated {}; containers indexed {} with HASH part {} equal to a \
         program's leading hash {}; masks 0x1c8 [{}] 0x218 [{}]; compute lanes: our compute containers w32 {} w64 {} \
         (translated w32 {} w64 {}), title packets dword4 0x100000 set {} clear {}, joined cs agree {} disagree {}",
        sum(&seen),
        slots(&seen),
        sum(&j.no_hash),
        slots(&j.no_hash),
        sum(&j.in_meta),
        sum(&either),
        slots(&either),
        sum(&part),
        slots(&part),
        sum(&code),
        slots(&code),
        j.passed.len(),
        matched,
        translated,
        j.containers[0],
        j.containers[1],
        j.containers[2],
        top(&j.masks[0]),
        top(&j.masks[1]),
        waves[0],
        waves[1],
        waves[2],
        waves[3],
        j.packet_w32[1],
        j.packet_w32[0],
        agree,
        disagree
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn descriptions_have_the_documented_offsets() {
        assert_eq!(offset_of!(Head, packet), 0x08);
        assert_eq!(offset_of!(Head, packet_size), 0x10);
        assert_eq!(offset_of!(Head, meta), 0x18);
        assert_eq!(offset_of!(Head, meta_size), 0x20);
        assert_eq!(offset_of!(GraphicsDesc, stages), 0x28);
        assert_eq!(offset_of!(ComputeDesc, cs), 0x28);
        assert_eq!(offset_of!(StageBlob, code_size), 0x08);
        assert_eq!(offset_of!(StageBlob, meta), 0x10);
        assert_eq!(offset_of!(StageBlob, meta_size), 0x18);
        // PS +0x28 .. FS +0xe8, 0x20 apart.
        for (k, at) in [0x28, 0x48, 0x68, 0x88, 0xa8, 0xc8, 0xe8].into_iter().enumerate() {
            assert_eq!(0x28 + k * size_of::<StageBlob>(), at, "{}", STAGES[k]);
        }
    }

    #[test]
    fn a_graphics_description_parses_from_its_bytes() {
        let mut b = [0u8; 0x108];
        let mut put = |at: usize, v: u64| b[at..at + 8].copy_from_slice(&v.to_le_bytes());
        put(0x00, 0x1111);
        put(0x08, 0x2000);
        put(0x10, 0x40);
        put(0x48, 0x3000); // VS code
        put(0x50, 0x200);
        put(0xe8, 0x4000); // FS code
        put(0xf0, 0x80);
        put(0xf8, 0x5000); // FS metadata
        put(0x100, 0x10);
        let d = GraphicsDesc::from_bytes(&b);
        assert_eq!(d.head.root, 0x1111);
        assert_eq!((d.head.packet, d.head.packet_size), (0x2000, 0x40));
        let stages: Vec<(usize, StageBlob)> = d.stages.iter().copied().enumerate().collect();
        let names: Vec<&str> = present(&stages).map(|(i, _)| STAGES[*i]).collect();
        assert_eq!(names, ["vs", "fs"]);
        assert_eq!(d.stages[6].meta_size, 0x10);
        let mut c = [0u8; 0x48];
        c[0x28..0x30].copy_from_slice(&0x6000u64.to_le_bytes());
        c[0x30..0x38].copy_from_slice(&0x100u64.to_le_bytes());
        let d = ComputeDesc::from_bytes(&c);
        assert_eq!((d.cs.code, d.cs.code_size), (0x6000, 0x100));
    }

    #[test]
    fn masked_comparison_ignores_only_the_export_slots() {
        let code: Vec<u8> = (0..64).collect();
        let mut other = code.clone();
        other[8..16].fill(0xee);
        let slots = [(8, 16)];
        assert_eq!(masked_hash(&code, &slots), masked_hash(&other, &slots));
        other[20] ^= 1;
        assert_ne!(masked_hash(&code, &slots), masked_hash(&other, &slots));
        assert_eq!(size_class(1023), 0);
        assert_eq!(size_class(1 << 16), 4);
    }

    /// A hash no-op as documented: VOP3 `v_nop` (encoding 0x35, opcode
    /// 0x180), src0/src1 VGPRs, src2 a literal; 8 payload bytes.
    fn nop(p: &[u8]) -> Vec<u8> {
        let a = 0xd580_0000 | u32::from(u16::from_le_bytes([p[0], p[1]]));
        let b = 0x03fe_0100 | u32::from(p[2]) | u32::from(p[3]) << 9;
        [a.to_le_bytes(), b.to_le_bytes(), [p[4], p[5], p[6], p[7]]].concat()
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn the_leading_hash_decodes_from_two_nops() {
        let hash: Vec<u8> = (0..16).map(|i| 0xf0 ^ (i * 17) as u8).collect();
        let mut code = [nop(&hash[..8]), nop(&hash[8..])].concat();
        code.extend_from_slice(&[0; 8]);
        assert_eq!(lead_hash(&code), Some(hash[..].try_into().unwrap()));
        // All-ones and all-zero payloads still decode (no payload bit is fixed).
        let edge = [[0xff; 8], [0; 8]].concat();
        assert_eq!(lead_hash(&[nop(&edge[..8]), nop(&edge[8..])].concat()).map(Vec::from), Some(edge));
        // A vertex stage of the 11-27 launch: its metadata's record 0x43
        // starts with ef2594ee061714eb52fe6bc9.
        let vs = unhex("ef2580d594ddff03061714eb52fe80d56b93ff03e845da6c");
        let h = lead_hash(&vs).unwrap();
        assert_eq!(hex(&h), "ef2594ee061714eb52fe6bc9e845da6c");
    }

    #[test]
    fn code_without_the_two_nops_has_no_hash() {
        let good = [nop(&[1; 8]), nop(&[2; 8])].concat();
        assert!(lead_hash(&good[..23]).is_none(), "too short");
        let mut other = good.clone();
        other[3] = 0xd4; // another VOP3 opcode
        assert!(lead_hash(&other).is_none());
        let mut no_literal = good.clone();
        no_literal[19] = 0x02; // second nop's top byte: src2 no longer 0xff
        assert!(lead_hash(&no_literal).is_none());
        let mut sgpr = good;
        sgpr[5] &= !1; // first nop: src0 not a VGPR
        assert!(lead_hash(&sgpr).is_none());
        assert_eq!(mask_name(0b101), "ps+gs");
        assert_eq!(mask_name(1 << CS), "cs");
        assert_eq!(mask_name(0), "none");
    }
}
