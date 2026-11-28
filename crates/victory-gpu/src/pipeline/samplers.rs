//! `VICTORY_SAMPLERS_PINNED=1|verify` (default off): pipelines with static
//! samplers loaded from the pipeline library sample through their own
//! samplers.
//!
//! Why they did not (`library::with_static_samplers`, foxhound 7fa0e95, the
//! deck's "deep-fried" picture): the NVIDIA driver keeps every distinct static
//! sampler of the process in one table, in the order root signatures bring
//! them, and compiles a pipeline's places in that table into its code
//! (measured on the RTX 5080, `probe`: a pipeline with a point and a linear
//! static sampler, stored, then loaded in a process that made ten other static
//! samplers first, read both through point samplers; made in that process, or
//! loaded with the pins below, it read 0 and 0.25 as it should). The
//! library keys a pipeline on its root signature's bytes (which hold the
//! samplers' descriptions), not on the places they got: loaded in a run that
//! met static samplers in another order (title pipelines are made by eight
//! workers in no set order, ours lazily), it reads other samplers.
//!
//! Here the order is made the same in every run: every set of static samplers
//! a root signature of this process ever had is recorded, in the order first
//! met, in `static-samplers.txt` beside the library; at the first root
//! signature with static samplers of a run, a root signature is made for each
//! recorded set, in that order, and kept for the run (a sampler's place stays
//! taken). A set met for the first time is recorded and pinned the same way,
//! under one lock, just before its own root signature. So the table holds the
//! same samplers at the same places in every run that reads that record; the
//! sets a run adds come after the recorded ones in the run that adds them and
//! in every later one. Library entries of such pipelines are named with the
//! record's generation (a fresh record starts another: entries stored against
//! another table are never looked up).
//!
//! Launch-time (read once): the record is replayed before the first root
//! signature with static samplers; a switch flipped later would meet a table
//! in another order.
//!
//! Every root signature of ours goes through [`create_root`] (made from HLSL
//! blobs or [`super::host`]'s descriptions alike), so ours made lazily (the
//! indirect clamps, the tile copies) are recorded too.
//!
//! Checked in every run ([`canaries`]): canary pipelines (a point and a
//! linear static sampler of their own, read in a dispatch) are recorded and
//! pinned like any set and kept in a library of their own
//! (`static-sampler-canaries.bin`), one more at the end of the record each run
//! (up to 8; `verify`: up to 64, a canary for every run's place in the
//! table). Each canary stored by an earlier run is loaded and dispatched at the
//! first root signature with static samplers: one that reads other samplers
//! means this run's table differs from the storing runs' (something made
//! static samplers ours did not see first), and then no pipeline with static
//! samplers is loaded or stored this run, and the record starts over for the
//! next. (Comparing the driver's blobs of a loaded and a new pipeline cannot
//! tell: they differ between two compiles of the same pipeline in the same
//! conditions, `probe`.)

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

/// The switch: 0 off, 1 on, 2 verify.
pub(crate) fn mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_SAMPLERS_PINNED").as_deref().map(str::trim) {
        Ok("1") => 1,
        Ok("verify") => 2,
        _ => 0,
    })
}

/// A static sampler's description as words (all of it: the driver's
/// sharing rule is not known, so a set is replayed exactly as met).
type Words = [u32; 13];

fn words(s: &D3D12_STATIC_SAMPLER_DESC) -> Words {
    [
        s.Filter.0 as u32,
        s.AddressU.0 as u32,
        s.AddressV.0 as u32,
        s.AddressW.0 as u32,
        s.MipLODBias.to_bits(),
        s.MaxAnisotropy,
        s.ComparisonFunc.0 as u32,
        s.BorderColor.0 as u32,
        s.MinLOD.to_bits(),
        s.MaxLOD.to_bits(),
        s.ShaderRegister,
        s.RegisterSpace,
        s.ShaderVisibility.0 as u32,
    ]
}

fn desc(w: &Words) -> D3D12_STATIC_SAMPLER_DESC {
    D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER(w[0] as i32),
        AddressU: D3D12_TEXTURE_ADDRESS_MODE(w[1] as i32),
        AddressV: D3D12_TEXTURE_ADDRESS_MODE(w[2] as i32),
        AddressW: D3D12_TEXTURE_ADDRESS_MODE(w[3] as i32),
        MipLODBias: f32::from_bits(w[4]),
        MaxAnisotropy: w[5],
        ComparisonFunc: D3D12_COMPARISON_FUNC(w[6] as i32),
        BorderColor: D3D12_STATIC_BORDER_COLOR(w[7] as i32),
        MinLOD: f32::from_bits(w[8]),
        MaxLOD: f32::from_bits(w[9]),
        ShaderRegister: w[10],
        RegisterSpace: w[11],
        ShaderVisibility: D3D12_SHADER_VISIBILITY(w[12] as i32),
    }
}

/// Distinct static samplers the table can hold (the 4070 SUPER's 2,032rd
/// removed the device, foxhound's probe): past this many, sets are no
/// longer pinned (their pipelines are made every run, as `SAMPLERS_MADE`).
const MOST: usize = 1800;

struct Pins {
    /// Where the record is kept (`None`: no folder, nothing pinned).
    file: Option<std::path::PathBuf>,
    /// The record's generation (in library names).
    generation: u64,
    /// The sets, in order, and the root signatures that hold their places.
    sets: Vec<Vec<Words>>,
    known: std::collections::HashSet<Vec<Words>>,
    held: Vec<ID3D12RootSignature>,
    /// Distinct samplers pinned (bounded by [`MOST`]).
    distinct: std::collections::HashSet<Words>,
    full: bool,
}

// SAFETY: the root signatures are free-threaded COM objects, only held.
unsafe impl Send for Pins {}

static PINS: Mutex<Option<Pins>> = Mutex::new(None);

/// Since the start: sets replayed, sets added, sets not pinned (table full);
/// canaries loaded that read their own samplers, and that read others.
pub(crate) static N: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// This run's table is not the storing runs' ([`canaries`]).
static TABLE_DIFFERS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this run's table of static samplers was found to differ from the
/// one the library's pipelines were stored against: none is loaded then.
pub(crate) fn table_differs() -> bool {
    TABLE_DIFFERS.load(Relaxed)
}

fn record_file(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("static-samplers.txt")
}

/// The record: `generation <hex>` then a line a set, samplers by `;`,
/// words by `,` (hex).
fn read(file: &std::path::Path) -> Option<(u64, Vec<Vec<Words>>)> {
    let text = std::fs::read_to_string(file).ok()?;
    let mut lines = text.lines();
    let generation = u64::from_str_radix(lines.next()?.strip_prefix("generation ")?.trim(), 16).ok()?;
    let mut sets = Vec::new();
    for line in lines.filter(|l| !l.trim().is_empty()) {
        let mut set = Vec::new();
        for sampler in line.trim().split(';') {
            let w: Vec<u32> = sampler.split(',').filter_map(|v| u32::from_str_radix(v, 16).ok()).collect();
            let w: Words = w.try_into().ok()?;
            set.push(w);
        }
        sets.push(set);
    }
    Some((generation, sets))
}

fn line(set: &[Words]) -> String {
    set.iter()
        .map(|w| w.iter().map(|v| format!("{v:x}")).collect::<Vec<_>>().join(","))
        .collect::<Vec<_>>()
        .join(";")
}

/// A root signature holding `set` alone, kept for the run.
fn hold(device: &ID3D12Device, set: &[Words]) -> Option<ID3D12RootSignature> {
    let samplers: Vec<D3D12_STATIC_SAMPLER_DESC> = set.iter().map(desc).collect();
    let d = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumStaticSamplers: samplers.len() as u32,
                pStaticSamplers: samplers.as_ptr(),
                ..Default::default()
            },
        },
    };
    // SAFETY: the description points at a live array; the blob is read
    // before it is let go.
    unsafe {
        let mut blob: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
        D3D12SerializeVersionedRootSignature(&d, &mut blob, None).ok()?;
        let blob = blob?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes).ok()
    }
}

/// The pins, made (and the record replayed) on the first call.
fn pins(device: &ID3D12Device) -> std::sync::MutexGuard<'static, Option<Pins>> {
    let mut p = PINS.lock().unwrap_or_else(|e| e.into_inner());
    if p.is_none() {
        let file = super::library::folder().map(|d| record_file(&d));
        let (generation, sets) = file.as_deref().and_then(read).unwrap_or_else(|| {
            let generation = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(1, |d| d.as_nanos() as u64)
                | 1;
            (generation, Vec::new())
        });
        let mut pins = Pins {
            file,
            generation,
            sets: Vec::new(),
            known: Default::default(),
            held: Vec::new(),
            distinct: Default::default(),
            full: false,
        };
        if let Some(file) = &pins.file
            && !file.exists()
        {
            let _ = std::fs::write(file, format!("generation {generation:x}\n"));
        }
        for set in sets {
            if let Some(root) = hold(device, &set) {
                pins.held.push(root);
                pins.distinct.extend(set.iter().copied());
                pins.known.insert(set.clone());
                pins.sets.push(set);
                N[0].fetch_add(1, Relaxed);
            } else {
                // A set the device refuses now: the places after it would
                // differ from the storing run's. Start over.
                tracing::warn!("static samplers (VICTORY_SAMPLERS_PINNED): a recorded set was refused; the record starts over");
                pins.held.clear();
                pins.sets.clear();
                pins.known.clear();
                pins.distinct.clear();
                pins.generation ^= 0x9e37_79b9_7f4a_7c15;
                if let Some(file) = &pins.file {
                    let _ = std::fs::write(file, format!("generation {:x}\n", pins.generation));
                }
                break;
            }
        }
        tracing::info!(
            sets = pins.sets.len(),
            samplers = pins.distinct.len(),
            generation = format_args!("{:x}", pins.generation),
            "static samplers (VICTORY_SAMPLERS_PINNED): the record's sets made first, in order"
        );
        *p = Some(pins);
    }
    p
}

thread_local! {
    /// This thread runs [`canaries`] (its own pins go straight through).
    static IN_CANARIES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The root signature this thread made last had its static samplers
    /// pinned ([`pinned_here`]).
    static PINNED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Pins `samplers` (a root signature's, about to be made) if the switch is
/// on; whether they are pinned (also told by [`pinned_here`]).
pub(crate) fn pin(device: &ID3D12Device, samplers: &[D3D12_STATIC_SAMPLER_DESC]) -> bool {
    if mode() == 0 || samplers.is_empty() {
        PINNED.set(false);
        return false;
    }
    let set: Vec<Words> = samplers.iter().map(words).collect();
    let mut guard = pins(device);
    // Once, after the replay and before the first set of the run is pinned:
    // the canaries, outside the lock (they pin sets of their own).
    static CHECKED: std::sync::Once = std::sync::Once::new();
    if !CHECKED.is_completed() && !IN_CANARIES.get() {
        drop(guard);
        CHECKED.call_once(|| {
            IN_CANARIES.set(true);
            canaries(device);
            IN_CANARIES.set(false);
        });
        guard = pins(device);
    }
    let Some(p) = guard.as_mut() else { return false };
    let pinned = if p.known.contains(&set) {
        true
    } else if p.full || p.file.is_none() || p.distinct.len() + set.len() > MOST {
        p.full = true;
        N[2].fetch_add(1, Relaxed);
        false
    } else if let Some(root) = hold(device, &set) {
        if let Some(file) = &p.file {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(file) {
                let _ = writeln!(f, "{}", line(&set));
            }
        }
        p.held.push(root);
        p.distinct.extend(set.iter().copied());
        p.known.insert(set.clone());
        p.sets.push(set);
        N[1].fetch_add(1, Relaxed);
        true
    } else {
        false
    };
    // (The order of the record is the order of the pins, all made under the
    // lock; the root signature made next finds its samplers in the table.)
    drop(guard);
    PINNED.set(pinned);
    pinned
}

/// Whether the last root signature this thread made ([`pin`]) had its
/// static samplers pinned.
pub(crate) fn pinned_here() -> bool {
    PINNED.get()
}

/// The record's generation (0: not pinning).
pub(crate) fn generation() -> u64 {
    PINS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |p| p.generation)
}

/// `CreateRootSignature` of serialized `bytes`, its static samplers pinned
/// first ([`pin`]).
pub(crate) fn create_root(device: &ID3D12Device, bytes: &[u8]) -> windows::core::Result<ID3D12RootSignature> {
    if mode() != 0 {
        let samplers = samplers_of(bytes);
        pin(device, &samplers);
    }
    // SAFETY: serialized root signature bytes, read during the call.
    unsafe { device.CreateRootSignature(0, bytes) }
}

/// The static samplers a serialized root signature declares.
fn samplers_of(bytes: &[u8]) -> Vec<D3D12_STATIC_SAMPLER_DESC> {
    // SAFETY: the deserializer reads `bytes` during the call and owns what it
    // returns; the description is copied out before it is let go.
    unsafe {
        let mut raw = std::ptr::null_mut();
        if D3D12CreateVersionedRootSignatureDeserializer(
            bytes.as_ptr().cast(),
            bytes.len(),
            &<ID3D12VersionedRootSignatureDeserializer as windows::core::Interface>::IID,
            &mut raw,
        )
        .is_err()
            || raw.is_null()
        {
            return Vec::new();
        }
        let d = <ID3D12VersionedRootSignatureDeserializer as windows::core::Interface>::from_raw(raw);
        let Ok(desc) = d.GetRootSignatureDescAtVersion(D3D_ROOT_SIGNATURE_VERSION_1_1) else {
            return Vec::new();
        };
        let r = &(*desc).Anonymous.Desc_1_1;
        if r.NumStaticSamplers == 0 || r.pStaticSamplers.is_null() {
            return Vec::new();
        }
        std::slice::from_raw_parts(r.pStaticSamplers, r.NumStaticSamplers as usize).to_vec()
    }
}

/// For the 5-s lines, when the switch is on.
pub(crate) fn line_5s() {
    if mode() == 0 {
        return;
    }
    let n: [u64; 5] = std::array::from_fn(|i| N[i].load(Relaxed));
    static SAID: AtomicU64 = AtomicU64::new(u64::MAX);
    let sum = n.iter().fold(0u64, |a, &v| a.rotate_left(11) ^ v);
    if SAID.swap(sum, Relaxed) == sum {
        return;
    }
    tracing::info!(
        "static samplers pinned (VICTORY_SAMPLERS_PINNED={}) since the start: {} recorded sets made first, {} sets added, {} not pinned \
         (table full: their pipelines made every run); canaries stored by earlier runs that read their own samplers {}, \
         that read others {} (must be 0: then no pipeline with static samplers is loaded this run)",
        if mode() == 2 { "verify" } else { "1" },
        n[0],
        n[1],
        n[2],
        n[3],
        n[4]
    );
}

/// The canary's program: what a point and a linear static sampler read at
/// u = 0.375 of the two-texel texture [0, 1] (0 and 0.25).
const CANARY: &str = r#"
Texture1D<float> tex : register(t0);
SamplerState pointy : register(s0);
SamplerState smooth : register(s1);
RWStructuredBuffer<float> outb : register(u0);
[numthreads(1, 1, 1)]
void main() {
    outb[0] = tex.SampleLevel(pointy, 0.375, 0);
    outb[1] = tex.SampleLevel(smooth, 0.375, 0);
}
"#;

/// Canary `k`'s samplers: point and linear, told apart from every other set
/// by their highest level (`1000 + k`, no texture has that many).
fn canary_set(k: u32) -> [D3D12_STATIC_SAMPLER_DESC; 2] {
    let s = |filter, register| D3D12_STATIC_SAMPLER_DESC {
        Filter: filter,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxAnisotropy: 1,
        MaxLOD: 1000.0 + k as f32,
        ShaderRegister: register,
        ..Default::default()
    };
    [s(D3D12_FILTER_MIN_MAG_MIP_POINT, 0), s(D3D12_FILTER_MIN_MAG_LINEAR_MIP_POINT, 1)]
}

/// Whether `set` is canary `k`'s.
fn canary_of(set: &[Words]) -> Option<u32> {
    let k = f32::from_bits(set.first()?[9]);
    (set.len() == 2 && k >= 1000.0 && set == canary_set(k as u32 - 1000).iter().map(words).collect::<Vec<_>>())
        .then_some(k as u32 - 1000)
}

/// The canaries of this run (see the module's text): those stored by earlier
/// runs loaded and dispatched, one more made and stored.
fn canaries(device: &ID3D12Device) {
    let Some(dir) = super::library::folder() else { return };
    let file = dir.join("static-sampler-canaries.bin");
    let (known, generation) = {
        let g = PINS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(p) = g.as_ref() else { return };
        let known: Vec<u32> = p.sets.iter().filter_map(|s| canary_of(s)).collect();
        (known, p.generation)
    };
    let most = if mode() == 2 { 64 } else { 8 };
    let (right, wrong) = match canary_run(device, &file, &known, generation, (known.len() < most).then(|| next_canary(&known))) {
        Ok(counts) => counts,
        Err(e) => {
            tracing::warn!(error = %e, "static samplers (VICTORY_SAMPLERS_PINNED): the canaries could not be run");
            return;
        }
    };
    N[3].fetch_add(right, Relaxed);
    N[4].fetch_add(wrong, Relaxed);
    if wrong > 0 {
        TABLE_DIFFERS.store(true, Relaxed);
        // The next run starts a record (and library names) of its own.
        if let Some(record) = PINS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|p| p.file.clone()) {
            let fresh = generation.rotate_left(17) ^ 0x5851_f42d_4c95_7f2d;
            let _ = std::fs::write(record, format!("generation {fresh:x}\n"));
        }
        let _ = std::fs::remove_file(&file);
        tracing::warn!(
            right,
            wrong,
            "static samplers (VICTORY_SAMPLERS_PINNED): canaries read other samplers than their own: this run's table differs \
             from the storing runs'; no pipeline with static samplers is loaded or stored this run, the record starts over"
        );
    } else {
        tracing::info!(right, "static samplers (VICTORY_SAMPLERS_PINNED): canaries stored by earlier runs read their own samplers");
    }
}

fn next_canary(known: &[u32]) -> u32 {
    known.iter().max().map_or(0, |k| k + 1)
}

/// Loads and dispatches canaries `known` from the library in `file` (its
/// entries named with `generation`), and makes, dispatches and stores canary
/// `new`; the loaded ones that read their own samplers, and the others.
#[allow(clippy::too_many_lines)]
fn canary_run(
    device: &ID3D12Device,
    file: &std::path::Path,
    known: &[u32],
    generation: u64,
    new: Option<u32>,
) -> windows::core::Result<(u64, u64)> {
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::core::{HSTRING, Interface, PCSTR, PCWSTR};
    // SAFETY: plain D3D12 use of objects made here, released before it
    // returns; the readback is read after the fence says the copy ran; the
    // library's bytes outlive it.
    unsafe {
        let mut code = None;
        D3DCompile(
            CANARY.as_ptr().cast(),
            CANARY.len(),
            PCSTR(c"canary".as_ptr().cast()),
            None,
            None,
            PCSTR(c"main".as_ptr().cast()),
            PCSTR(c"cs_5_1".as_ptr().cast()),
            0,
            0,
            &mut code,
            None,
        )?;
        let code: windows::Win32::Graphics::Direct3D::ID3DBlob = code.ok_or_else(windows::core::Error::empty)?;
        let code = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()).to_vec();
        let bytes = std::fs::read(file).unwrap_or_default();
        let device1: ID3D12Device1 = device.cast()?;
        let library: ID3D12PipelineLibrary = match device1.CreatePipelineLibrary(&bytes) {
            Ok(l) => l,
            Err(_) => device1.CreatePipelineLibrary(&[])?,
        };
        let range = D3D12_DESCRIPTOR_RANGE1 {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            ..Default::default()
        };
        let params = [
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 { NumDescriptorRanges: 1, pDescriptorRanges: &range },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR1 { ShaderRegister: 0, RegisterSpace: 0, Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        // The same flags as the translated programs' root signatures.
        let root_of = |samplers: &[D3D12_STATIC_SAMPLER_DESC]| -> windows::core::Result<ID3D12RootSignature> {
            let d = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
                Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
                Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                    Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                        NumParameters: params.len() as u32,
                        pParameters: params.as_ptr(),
                        NumStaticSamplers: samplers.len() as u32,
                        pStaticSamplers: samplers.as_ptr(),
                        Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                            | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
                    },
                },
            };
            let mut blob = None;
            D3D12SerializeVersionedRootSignature(&d, &mut blob, None)?;
            let blob: windows::Win32::Graphics::Direct3D::ID3DBlob = blob.ok_or_else(windows::core::Error::empty)?;
            let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
            pin(device, samplers);
            device.CreateRootSignature(0, bytes)
        };
        let heap_props = |t| D3D12_HEAP_PROPERTIES { Type: t, ..Default::default() };
        let buffer = |t, bytes: u64, flags, state| -> windows::core::Result<ID3D12Resource> {
            let mut b = None;
            device.CreateCommittedResource(
                &heap_props(t),
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: bytes,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: flags,
                    ..Default::default()
                },
                state,
                None,
                &mut b,
            )?;
            b.ok_or_else(windows::core::Error::empty)
        };
        let mut tex = None;
        device.CreateCommittedResource(
            &heap_props(D3D12_HEAP_TYPE_DEFAULT),
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE1D,
                Width: 2,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R32_FLOAT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            },
            D3D12_RESOURCE_STATE_COPY_DEST,
            None,
            &mut tex,
        )?;
        let tex: ID3D12Resource = tex.ok_or_else(windows::core::Error::empty)?;
        let upload = buffer(D3D12_HEAP_TYPE_UPLOAD, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ)?;
        let mut p = std::ptr::null_mut();
        upload.Map(0, None, Some(&mut p))?;
        std::ptr::copy_nonoverlapping([0.0f32, 1.0].as_ptr(), p.cast::<f32>(), 2);
        let count = known.len() + usize::from(new.is_some());
        let out = buffer(
            D3D12_HEAP_TYPE_DEFAULT,
            (count.max(1) * 256) as u64,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )?;
        let back = buffer(D3D12_HEAP_TYPE_READBACK, (count.max(1) * 256) as u64, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let heap: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: 1,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        })?;
        let samplers_heap: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
            NumDescriptors: 1,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        })?;
        device.CreateShaderResourceView(&tex, None, heap.GetCPUDescriptorHandleForHeapStart());
        let queue: ID3D12CommandQueue =
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })?;
        let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
        let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None)?;
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_R32_FLOAT, Width: 2, Height: 1, Depth: 1, RowPitch: 256 },
        };
        list.CopyTextureRegion(
            &D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&tex),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            },
            0,
            0,
            0,
            &D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&upload),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
            },
            None,
        );
        let barrier = |r: &ID3D12Resource, before, after| D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    pResource: std::mem::transmute_copy(r),
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        };
        list.ResourceBarrier(&[barrier(&tex, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
        list.SetDescriptorHeaps(&[Some(heap.clone()), Some(samplers_heap.clone())]);
        // Each canary: loaded (or, the new one, made and stored), dispatched
        // into its own 256 bytes of the output.
        let mut kept = Vec::new();
        let mut loaded = Vec::new();
        for (i, (k, stored)) in known.iter().map(|&k| (k, true)).chain(new.map(|k| (k, false))).enumerate() {
            let root = root_of(&canary_set(k))?;
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            };
            let name = HSTRING::from(format!("canary-{k}-p{generation:x}"));
            let pso: ID3D12PipelineState = match stored.then(|| library.LoadComputePipeline(PCWSTR(name.as_ptr()), &desc)) {
                Some(Ok(pso)) => {
                    loaded.push(i);
                    pso
                }
                _ => {
                    let pso: ID3D12PipelineState = device.CreateComputePipelineState(&desc)?;
                    let _ = library.StorePipeline(PCWSTR(name.as_ptr()), &pso);
                    pso
                }
            };
            list.SetPipelineState(&pso);
            list.SetComputeRootSignature(&root);
            list.SetComputeRootDescriptorTable(0, heap.GetGPUDescriptorHandleForHeapStart());
            list.SetComputeRootUnorderedAccessView(1, out.GetGPUVirtualAddress() + (i * 256) as u64);
            list.Dispatch(1, 1, 1);
            kept.push((root, pso));
        }
        list.ResourceBarrier(&[barrier(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        list.CopyResource(&back, &out);
        list.Close()?;
        queue.ExecuteCommandLists(&[Some(list.cast()?)]);
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        queue.Signal(&fence, 1)?;
        let began = std::time::Instant::now();
        while fence.GetCompletedValue() < 1 {
            if began.elapsed() > std::time::Duration::from_secs(5) {
                return Err(windows::core::Error::empty());
            }
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        let mut p = std::ptr::null_mut();
        back.Map(0, None, Some(&mut p))?;
        let (mut right, mut wrong) = (0, 0);
        for i in 0..count {
            let v = std::slice::from_raw_parts(p.cast::<u8>().add(i * 256).cast::<f32>(), 2);
            let ok = v[0] == 0.0 && (v[1] - 0.25).abs() < 1e-3;
            if loaded.contains(&i) {
                if ok {
                    right += 1;
                } else {
                    wrong += 1;
                }
            } else if !ok {
                // A canary made in this run reads wrong: the canary itself is
                // broken, not the table.
                tracing::warn!(point = v[0], linear = v[1], "static samplers (VICTORY_SAMPLERS_PINNED): a canary made in this run read wrong");
            }
        }
        if new.is_some() || !bytes.is_empty() {
            let mut out = vec![0u8; library.GetSerializedSize()];
            if library.Serialize(&mut out).is_ok() {
                let tmp = file.with_extension("tmp");
                if std::fs::write(&tmp, &out).is_ok() {
                    let _ = std::fs::rename(&tmp, file);
                }
            }
        }
        drop(kept);
        Ok((right, wrong))
    }
}

#[cfg(test)]
mod probe;
