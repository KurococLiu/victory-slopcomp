//! The case of `VICTORY_SAMPLERS_PINNED` on this machine's card, in child
//! processes of this test (`cargo test --release -p victory-gpu --lib
//! samplers_probe -- --ignored --nocapture --test-threads=1`; needs the
//! Windows SDK's `dxc.exe`, or `DXC=<path>`): a compute pipeline with two
//! static samplers (point and linear; the texture from the heap by index and
//! the root flags of our translated programs) is stored in a library by one
//! process and loaded by another that made ten other static samplers first,
//! without and with the pins. Each child prints what the two samplers read at
//! u = 0.375 of a two-texel texture [0, 1] (point 0, linear 0.25), and keeps
//! the driver's blob of its pipeline for the parent to compare.

use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

const SRC: &str = r#"
SamplerState pointy : register(s0);
SamplerState smooth : register(s1);
RWStructuredBuffer<float> outb : register(u0);
[numthreads(1, 1, 1)]
void probe() {
    Texture1D<float> tex = ResourceDescriptorHeap[0];
    outb[0] = tex.SampleLevel(pointy, 0.375, 0);
    outb[1] = tex.SampleLevel(smooth, 0.375, 0);
}
"#;

fn dxc(dir: &std::path::Path) -> Option<()> {
    let exe = std::env::var_os("DXC").map_or_else(
        || std::path::PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin\10.0.26100.0\x64\dxc.exe"),
        std::path::PathBuf::from,
    );
    let (hlsl, cso) = (dir.join("probe.hlsl"), dir.join("probe.cso"));
    std::fs::write(&hlsl, SRC).ok()?;
    let out = std::process::Command::new(exe)
        .args(["-T", "cs_6_6", "-E", "probe", "-Fo"])
        .arg(&cso)
        .arg(&hlsl)
        .output()
        .ok()?;
    if !out.status.success() {
        eprintln!("{}", String::from_utf8_lossy(&out.stderr));
        return None;
    }
    Some(())
}

fn sampler(filter: D3D12_FILTER, register: u32, bias: f32) -> D3D12_STATIC_SAMPLER_DESC {
    D3D12_STATIC_SAMPLER_DESC {
        Filter: filter,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MipLODBias: bias,
        MaxAnisotropy: 1,
        MaxLOD: 12.0,
        ShaderRegister: register,
        ..Default::default()
    }
}

fn serialize(
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    flags: D3D12_ROOT_SIGNATURE_FLAGS,
) -> Vec<u8> {
    let d = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: samplers.len() as u32,
                pStaticSamplers: samplers.as_ptr(),
                Flags: flags,
            },
        },
    };
    // SAFETY: live arrays; the blob is copied out.
    unsafe {
        let mut blob = None;
        D3D12SerializeVersionedRootSignature(&d, &mut blob, None).expect("root signature");
        let blob: windows::Win32::Graphics::Direct3D::ID3DBlob = blob.unwrap();
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()).to_vec()
    }
}

/// One child: `PROBE=store|load|fresh`, `PROBE_DIR`, `PROBE_SHIFT`, the
/// switch as `VICTORY_SAMPLERS_PINNED`.
#[allow(clippy::too_many_lines)]
fn child(role: &str, dir: &std::path::Path) {
    let shift: u32 = std::env::var("PROBE_SHIFT").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    super::super::library::use_pipeline_cache(dir.to_owned());
    let code = std::fs::read(dir.join("probe.cso")).expect("compiled by the parent");
    // SAFETY: plain D3D12 use of objects made here; the readback is read
    // after the fence says the copy ran.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let mut device: Option<ID3D12Device> = None;
        for i in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(i) else { break };
            let desc = adapter.GetDesc1().unwrap();
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).is_ok() {
                println!("adapter {}", String::from_utf16_lossy(&desc.Description).trim_end_matches('\0'));
                break;
            }
        }
        let device = device.expect("a device");
        // Other static samplers first, through our root signature making (as
        // ours made lazily in a run are).
        let mut kept = Vec::new();
        // `PROBE_RAW=1`: those made past our root signature making (static
        // samplers the pins never see, before the record is replayed).
        let raw = std::env::var_os("PROBE_RAW").is_some();
        for i in 0..shift {
            let bytes = serialize(
                &[],
                &[sampler(D3D12_FILTER_MIN_MAG_MIP_POINT, 0, if raw { 8.0 } else { 1.0 } + i as f32 / 8.0)],
                D3D12_ROOT_SIGNATURE_FLAG_NONE,
            );
            kept.push(if raw { device.CreateRootSignature(0, &bytes).unwrap() } else { super::create_root(&device, &bytes).unwrap() });
        }
        let samplers = [
            sampler(D3D12_FILTER_MIN_MAG_MIP_POINT, 0, 0.0),
            sampler(D3D12_FILTER_MIN_MAG_LINEAR_MIP_POINT, 1, 0.0),
        ];
        let params = [D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 { ShaderRegister: 0, RegisterSpace: 0, Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        }];
        let bytes = serialize(
            &params,
            &samplers,
            D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
        );
        // As `pipeline::host::root_signature` does.
        super::pin(&device, &samplers);
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &bytes).unwrap();
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
            ..Default::default()
        };
        let device1: ID3D12Device1 = device.cast().unwrap();
        let lib = dir.join("probe.lib");
        let mut library_bytes = Vec::new();
        let pso: ID3D12PipelineState = if role == "load" {
            library_bytes = std::fs::read(&lib).expect("stored first");
            let library: ID3D12PipelineLibrary =
                device1.CreatePipelineLibrary(&library_bytes).unwrap();
            let p = library.LoadComputePipeline(windows::core::w!("probe"), &desc).expect("in the library");
            std::mem::forget(library);
            p
        } else {
            let p: ID3D12PipelineState = device.CreateComputePipelineState(&desc).unwrap();
            if role == "store" {
                let library: ID3D12PipelineLibrary = device1.CreatePipelineLibrary(&[]).unwrap();
                library.StorePipeline(windows::core::w!("probe"), &p).unwrap();
                let mut out = vec![0u8; library.GetSerializedSize()];
                library.Serialize(&mut out).unwrap();
                std::fs::write(&lib, &out).unwrap();
            }
            p
        };
        let blob = {
            let b = pso.GetCachedBlob().unwrap();
            std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()).to_vec()
        };
        std::fs::write(dir.join(format!("{role}-{shift}.blob")), &blob).unwrap();
        let heap_props = |t| D3D12_HEAP_PROPERTIES { Type: t, ..Default::default() };
        let buffer = |t, bytes: u64, flags, state| -> ID3D12Resource {
            let mut b = None;
            device
                .CreateCommittedResource(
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
                )
                .unwrap();
            b.unwrap()
        };
        let mut tex = None;
        device
            .CreateCommittedResource(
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
            )
            .unwrap();
        let tex: ID3D12Resource = tex.unwrap();
        let upload = buffer(D3D12_HEAP_TYPE_UPLOAD, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
        let mut p = std::ptr::null_mut();
        upload.Map(0, None, Some(&mut p)).unwrap();
        std::ptr::copy_nonoverlapping([0.0f32, 1.0].as_ptr(), p.cast::<f32>(), 2);
        let out = buffer(
            D3D12_HEAP_TYPE_DEFAULT,
            256,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        );
        let back = buffer(D3D12_HEAP_TYPE_READBACK, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
        let heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let samplers_heap: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        device.CreateShaderResourceView(&tex, None, heap.GetCPUDescriptorHandleForHeapStart());
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .unwrap();
        let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, &pso).unwrap();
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
        list.SetComputeRootSignature(&root);
        list.SetComputeRootUnorderedAccessView(0, out.GetGPUVirtualAddress());
        list.Dispatch(1, 1, 1);
        list.ResourceBarrier(&[barrier(&out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        list.CopyResource(&back, &out);
        list.Close().unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        queue.Signal(&fence, 1).unwrap();
        while fence.GetCompletedValue() < 1 {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let mut p = std::ptr::null_mut();
        back.Map(0, None, Some(&mut p)).unwrap();
        let v = std::slice::from_raw_parts(p.cast::<f32>(), 2);
        use std::sync::atomic::Ordering::Relaxed;
        println!(
            "RESULT {role} shift {shift} raw {raw} pinned {}: point {} linear {} blob {} bytes; canaries right {} wrong {}, table differs {}",
            super::mode(),
            v[0],
            v[1],
            blob.len(),
            super::N[3].load(Relaxed),
            super::N[4].load(Relaxed),
            super::table_differs()
        );
        drop(library_bytes);
        drop(kept);
    }
}

#[test]
#[ignore = "needs the card and dxc.exe; run alone: -- --ignored --nocapture --test-threads=1"]
fn samplers_probe() {
    if let (Ok(role), Some(dir)) = (std::env::var("PROBE"), std::env::var_os("PROBE_DIR")) {
        child(&role, std::path::Path::new(&dir));
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let run_raw = |d: &std::path::Path, role: &str, shift: u32, pinned: bool, raw: bool| -> String {
        let mut c = std::process::Command::new(&exe);
        if raw {
            c.env("PROBE_RAW", "1");
        }
        let out = c
            .args(["pipeline::samplers::probe::samplers_probe", "--exact", "--ignored", "--nocapture", "--test-threads=1"])
            .env("PROBE", role)
            .env("PROBE_DIR", d)
            .env("PROBE_SHIFT", shift.to_string())
            .env("VICTORY_SAMPLERS_PINNED", if pinned { "1" } else { "0" })
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let line = text.lines().find(|l| l.starts_with("RESULT")).map_or_else(
            || format!("{role} shift {shift} pinned {pinned}: no result ({})", String::from_utf8_lossy(&out.stderr)),
            str::to_owned,
        );
        println!("{line}");
        line
    };
    let run = |d: &std::path::Path, role: &str, shift: u32, pinned: bool| run_raw(d, role, shift, pinned, false);
    let (plain, pinned) = (root.path().join("plain"), root.path().join("pinned"));
    for d in [&plain, &pinned] {
        std::fs::create_dir_all(d).unwrap();
        if dxc(d).is_none() {
            eprintln!("no dxc.exe: nothing tried");
            return;
        }
    }
    let right = |line: &str| line.contains("point 0 linear 0.25");
    let stored = run(&plain, "store", 0, false);
    let unpinned = run(&plain, "load", 10, false);
    let fresh = run(&plain, "fresh", 10, false);
    let stored_p = run(&pinned, "store", 0, true);
    let loaded_p = run(&pinned, "load", 10, true);
    let fresh_p = run(&pinned, "fresh", 10, true);
    // The driver's blobs: made in the same conditions twice, and in others.
    run(&plain, "fresh", 0, false);
    run(&pinned, "fresh", 0, true);
    // The canaries: a run that made static samplers the pins did not see,
    // before the record was replayed, must find its table differs.
    let raw = run_raw(&pinned, "fresh", 10, true, true);
    // Then the record starts over: the next run stores again, the one after
    // checks.
    run(&pinned, "fresh", 0, true);
    let clean = run(&pinned, "fresh", 0, true);
    let same = |d: &std::path::Path, a: &str, b: &str| {
        std::fs::read(d.join(a)).ok().zip(std::fs::read(d.join(b)).ok()).map(|(x, y)| x == y)
    };
    println!(
        "driver blobs: plain stored vs loaded same {:?}, vs made again alike {:?}, vs made after other samplers {:?};          pinned stored vs made again (record replayed, nothing after) {:?}, vs made after other samplers {:?}",
        same(&plain, "store-0.blob", "load-10.blob"),
        same(&plain, "store-0.blob", "fresh-0.blob"),
        same(&plain, "store-0.blob", "fresh-10.blob"),
        same(&pinned, "store-0.blob", "fresh-0.blob"),
        same(&pinned, "store-0.blob", "fresh-10.blob"),
    );
    println!("record: {}", std::fs::read_to_string(pinned.join("static-samplers.txt")).unwrap_or_default());
    println!("plain load after other samplers samples right: {} (foxhound's case: false on a 4070 SUPER)", right(&unpinned));
    assert!(right(&stored) && right(&fresh) && right(&stored_p) && right(&fresh_p), "made pipelines sample right");
    assert!(right(&loaded_p), "a pinned load samples right");
    assert!(raw.contains("table differs true"), "the canaries see a table in another order");
    assert!(clean.contains("wrong 0, table differs false") && !clean.contains("canaries right 0 "), "the canaries pass in a clean run");
}
