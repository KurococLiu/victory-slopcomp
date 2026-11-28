# SlopComp / victory-vt

A fork of [TaynanGT/Vice-Tay](https://github.com/TaynanGT/Vice-Tay), with
the work from `local/vt-stack2` and its active vt-base launch settings.
Upstream history and contributor credits are preserved.

## Build and launch

Use Windows x64, Rust and the MSVC build tools described in the upstream
[README](README.md). Keep your own game files outside this checkout.

```powershell
Copy-Item victory.example.toml victory.toml
# Edit victory.toml to point to your own files outside the repository.
cargo build --release --locked -p victory
.\scripts\play-vt-stack2.ps1 -Exe 'D:\MyGame\game.exe'
```

The launcher defaults to Series X and the release build. Use `-Console series-s`
for Series S, or `-Build diag` after building the diagnostics profile. Inspect
the settings without launching with `-DryRun`; override individual values with
`-More @{VICTORY_OUTPUT='1920x1080'}`. This is a snapshot of the active settings
in `gaps/run-settings-vtbase.txt` on 2026-11-27, including the 16.667 ms frame
interval. Commented-out experiments and research notes are not copied.
These settings were tuned locally and are not a performance guarantee on other PCs.

## Help wanted: descriptor-slot shortage on NVIDIA in heavy scenes

Measured on an RTX 5080 and Ryzen 9 9950X3D, Series X profile, 2560x1440 render:
about 30 fps in ordinary scenes (~5,700 draws a frame), about 17 fps in heavy
ones (~12,000 draws).

| Per frame | Ordinary | Heavy |
|---|---|---|
| Frame | 33.7 ms | 59-64 ms |
| Submit thread, real work | 27.5 ms | 29.8 ms |
| GPU, real work | 25.7 ms | 33.3 ms |
| Settles (wait for every flight to land) | 0.1 | 2.8-3.9 |
| Time waiting in them (added over threads) | 1.7 ms | 24-28 ms |
| Card idle | 3.6 ms | 22 ms |

The frame grows by about 26 ms while the submit thread's work grows by 2 ms
and the GPU's by 8 ms: most of the extra time is waiting, not work. The
settle wait is a sum over the threads that wait (it is a wait for landings,
which includes card time), so read it as a sign of where the time goes, not
as an exact share of the frame.

**Cause.** NVIDIA caps the shader-visible view heap at 1,000,000. The title's
own slots run to about 720,000, which leaves `DYNAMIC = 1 << 18` (262,144)
slots for per-draw tables (`crates/victory-gpu/src/descriptor/host.rs`:
`dynamic_slots`, `HostHeap::dynamic`). The heavy scene asks for ~32,000 tables
and ~149,000 slots a frame. With about 1.5 frames of lists the card has not
run yet, ~229,000 are held. At a refusal ~33,000 slots are free but in pieces
(a first-fit bitmap). Each refusal goes through `dynamic_or_settle`
(`crates/victory-gpu/src/draw.rs`), which settles every flight in the air and
is counted as "a blocking fence wait". A table refused twice drops its draw.
The log's `dynamic descriptor slots per frame` line shows all of this.

**Did not help.** Giving back the slots of flights the card has already run
(`VICTORY_SLOTS_EARLY=1`): only ~1,600 slots are held by finished lists at a
refusal.

**Where help would matter most.**

1. Taking fewer dynamic slots a frame: trimming a table's unread leading
   slots, or sharing identical tables across the lists of one frame.
2. Whether the title's live slots are far fewer than its highest index.
   Table reads are relative to a base the runtime passes; bindless reads use
   the title's absolute indices with no indirection
   (`crates/victory-shader/src/emit/lower.rs`, `heap_index`).
3. Anyone with an NVIDIA card who sees the same refusals in that log line.

Smaller open items: ~49 MB a frame of title memory is copied again although
~80% of it is unchanged (64 KiB blocks opened by a write guard are taken
whole); ~13 ms a frame of GPU time is ~1,900 small compute dispatches with
~1,100 UAV barriers between them.

## What has already been tried

About 130 ideas, most as switches that are still in the code and off by
default. **Read [docs/tried.md](docs/tried.md) before proposing work**: it
lists each one with its switch, whether it engaged, the measured effect and
its noise, and what would have to be different for a retest to be worth it.

Lines of work that are closed, with the measurement that closed each:

- **Narrowing UAV barriers.** `VICTORY_UAV_NARROW=1` is kept (GPU barrier time
  3.6 -> 2.8 ms). Per-buffer barriers (`=3`) engaged and gained nothing more.
- **Making the ~450 memory-protection calls a frame cheaper one by one.**
  They are single-block calls with nothing to join; joining and parking
  variants were flat.
- **Leaving hot guarded blocks open.** More to compare than the guards save
  (77.9-88.5 MB a frame taken against 53).
- **Async compute.** The title submits nothing on compute queues; its ~13 ms
  of compute is inside its graphics lists.
- **Overlapping or two-stage submission as a frame lever.** It raises
  throughput, not the latency of one submission, and the title waits on each
  submission's fence. Kept for its stage; the frame was flat.
- **Resolution and upscaling.** The frame is CPU-bound; 1440p, 1080p and DLSS
  were flat.
- **Skipping or deferring copy-back.** It is off the critical path.
- **Placing or prioritising the title's threads.** The title's own work is
  10-12 ms; pinning ended much worse, priorities and sleeps were flat.
- **Small change-detection skips** (`VICTORY_PROBE_KEEP`, `VICTORY_ADD_LAST`,
  `VICTORY_GAPS_KNOWN`, `VICTORY_TEX_TRUST`): all engaged, all flat.
- **Landing gates and task-order gates.** They chain the submit thread to the
  GPU; flat to much worse.
- **Releasing descriptor slots early** (`VICTORY_SLOTS_EARLY`): see above.

How results were judged: two values of a switch alternate every 5 seconds
inside one launch (`VICTORY_FLIP`), and each is read per arm in the ordinary
and the heavy part of one fixed scene. A result inside the alternation noise
counts as flat. Counters are read per arm, never from the last log line.

## Repository contents and licence

No game executables, archives, textures, audio, video, caches, or local game
configuration are included. Keep those outside Git. Run `cargo xtask policy`
before committing; `cargo xtask install-hooks` enables the upstream pre-commit check.

The existing [GPL-3.0-or-later licence](LICENSE) and upstream credits remain.
Vice-Tay's existing exception for `crates/victory-formats/src/bcpack-tables.bin`
is retained: these BCPack decoding constants are not covered by the repository
licence. See the upstream [asset policy](docs/asset-policy.md) for details.
