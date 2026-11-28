# What has already been tried

This is a lookup table of the performance ideas already tried on this fork, so
that nobody repeats them. Search it for a switch name or for the idea in plain
words before proposing work. Most switches listed here are still in the code
and default to off; only the ones marked "kept on" are in the launch settings.

## How to read it

**Measuring setup.** RTX 5080, Ryzen 9 9950X3D, Series X profile, 2560x1440
render. One fixed scene, measured in a quiet part (~5,700 draws a frame) and a
heavy part (~12,000 draws). Switches were compared inside one launch by
alternating the two values every 5 seconds (ABBA, `VICTORY_FLIP`). "Noise" is
the spread of the difference between alternations; "beyond noise" marks a
difference larger than that. Times are ms per frame unless said otherwise. A
pair such as "30.1/30.4" is the two arms (first arm/second arm). Names such as
"preparing", "deferred", "translators", "wide", "card idle" are per-stage
timings printed in the log. Some measurements were made in a second scene
(called "second scene" below) or in a different cell of the test scene; they
say so. Numbers from different builds or scenes are not comparable. Rows from
before 2026-11-26 evening are on older builds and say "older build".

**Verdicts.** kept on (in the launch settings), kept (counter or instrument),
dropped flat (inside noise), dropped worse, never applies (the situation the
idea needs does not occur), parked (not finished, not ruled out), untested.
"Engaged?" says whether the switch's own counters showed it doing something.
Where a switch was ported from another project it is credited here:
`VICTORY_UP_QUEUE` from avatarmanz, the fault-handler idea from foxhound, the
Op-lite memory set (`PARTIAL_DELTA`, `MAP_LOCK_FINE`, `QUEUE_MARKS`,
`FILL_TITLE`), and most launch settings plus `VICTORY_CACHE_CORES` from the
upstream fork (Vice-Tay) and AnyXboxX. The measurements are ours, on our build.

Dates are 2026-11-24 to 2026-11-27. Several launches on 2026-11-26/27 are
given as "2026-11-26/27" where the exact day was not recorded.

## Closed lines of work

Do not reopen these without the condition in the last column.

| Line of work | Why closed | Measurement | What would reopen it |
|---|---|---|---|
| Narrowing UAV barriers | `VICTORY_UAV_NARROW=1` got what narrowing can give | Mode 1: GPU barrier time 3.61 -> 2.83 ms. `=3` (per-buffer) engaged on 2026-11-27: 3.71 -> 2.89, no more. Draws+dispatches 22.1 ms unchanged | The title's barrier counts change; the remaining ~2.8 ms is not UAV-narrowable |
| Making the ~450 protection calls a frame individually cheaper | The calls are single-block `VirtualProtect` calls (~4.5 ms over all threads); grouping finds nothing to join | `VICTORY_ALIAS_RUNS` joined 0-4 calls for 0-25 blocks a frame; `VICTORY_CLAIM_PARK` ~160 sleeps, lock wait ~1 ms either way; `VICTORY_LAND_OPEN_RUNS` saved 262 calls a frame with no CPU gain | Calls per frame drop (see "Guard blocks taken whole" below) |
| Leaving hot blocks open (`VICTORY_GUARD_HOT`, `VICTORY_GUARD_HOT_OURS`, `VICTORY_HOT_OPEN`) | A block left open means more pages to compare than the guards save | `VICTORY_GUARD_HOT=100` on 2026-11-27: taking 77.9-88.5 MB a frame vs 53, each take 23-26 ms vs 13, quiet frame ~32 vs ~30. `VICTORY_GUARD_HOT_OURS`: 229 landings a frame, 0 blocks guarded when they arrive | Never |
| Async compute / a second compute queue | The title does not use compute queues | 2026-11-27: 0.00 ms, 0 dispatches, 0 lists on the title's compute queues; ~12.5 ms of compute is inside graphics lists | The title's submission pattern changes; an overlap would be our own re-ordering (not examined) |
| Send-thread redesign / two-stage submission as a frame lever | Overlapping the preparing of submission N+1 with the sending of N raises throughput, not the latency of any one submission; the title waits on each submission's fence (~14 a frame) | `VICTORY_SUBMIT_STAGES=2`: preparing -2.5 (beyond noise), frame -0.5 quiet, flat heavy; `VICTORY_FRONT_ASYNC`, `VICTORY_STAGES_GATE`, `VICTORY_STAGES_EARLY` flat; ~82% of the title's fence wait is our submit lane plus landing; send thread busy 6.4 ms, idle 24.7 | The latency from hand-over to fence is cut |
| Resolution / DLSS / 1440p | Scene targets are already 2560x1440 at "4K"; the title's GPU time does not scale with pixels; the frame is the CPU chain | `VICTORY_NATIVE_1440P` quiet 31.0 vs 30.1-30.6; title lists 26.6-37.9 ms at 1440p; DLSS 38-42 vs 37-38; 1080p 61.3 vs 64.4 and 61.6 vs 59.7 (older build) | The GPU becomes the limit |
| Skipping or lazy copy-back as a frame lever | Copy-back merges are off the critical path | `VICTORY_BACK_SKIP_RATE`: frame -0.5 (noise 1.4) with 27.5 MB a frame skipped; `VICTORY_LAND_THREADS` 1\|4: copy-back -3.8 (beyond noise), frame +0.2. `VICTORY_WC_NO_BACK` stays because it frees CPU, not the path | Never as a latency lever |
| Placing or prioritising the title's threads (`VICTORY_TITLE_CORES`, `VICTORY_POOLS_BACK`, `VICTORY_SLEEP0`, `VICTORY_SLEEP_PRECISE`, `VICTORY_TITLE_LARGE_PAGES`, `VICTORY_HELPER_PRIORITY`, `VICTORY_WORKING_SET`) | The frame is our chain; the title's own code is ~10-12 ms and "its 10 ms" is a fence spin | `VICTORY_TITLE_CORES`: six reads, ending at +22.7 (quiet) and +49.6 (heavy), both beyond noise; title Sleep(0) flat; large pages break the picture; helper priority flat twice | Never |
| Fault handler and page-mapping calls | Not significant | 441 write faults a frame, 6.0 ms in the handler, lock waits 0.14 ms; mapping calls 0.1 a frame | Streaming scenes only |
| Small change-detection skips (`VICTORY_TEX_TRUST`, `VICTORY_GAPS_KNOWN`, `VICTORY_PROBE_KEEP`, `VICTORY_ADD_LAST`, `VICTORY_PLAN_INDEX`, `VICTORY_UP_HASH`) | All engaged (see Corrections) and all flat | `VICTORY_PROBE_KEEP` answered ~140 of ~740 probes a frame; `VICTORY_ADD_LAST` passed over 3,526 refresh steps a frame; frames flat | A different rule that skips the guards' ~450 calls |
| Task-order and landing gates (`VICTORY_GATE_STEPS`, `VICTORY_LAND_EARLY`, `VICTORY_FILL_GATE`, `VICTORY_FILL_LEARN`, `VICTORY_STAGES_GATE`, `VICTORY_READ_UNLANDED=3`) | Gates stall or chain the submit lane to the GPU | +7.9/-2.0, +2.9/+1.2; `VICTORY_FILL_LEARN` +55 (beyond noise); mode 3 +9.7 (beyond noise) | Never |
| In-place memory and the RDNA/PORT_* trees on NVIDIA | Card-bound over PCIe | `VICTORY_INPLACE=2` 270-330 vs 160 (diag build); RDNA tree 170-213 ms; another tree 143-164 ms (103-127 on the GPU) | AMD hardware |
| Offline shader translation coverage as a speed lever | It is picture and stability work, not speed | Validated counts only | Picture work |

## Everything tried

### Submit thread: copies (copy-back, uploads, landing)

| Idea in plain words | Switch | Verdict | Measured effect | Engaged? | Date |
|---|---|---|---|---|---|
| Skip uploads whose bytes are already on the card | `VICTORY_UP_SKIP=1` | kept on | Verify mode: 0 bytes and 0 pages differed in 583 lines; arm 1 left out 21.6 of 28.0 MB card-side and 18.2 of 22.5 MB window per frame. Flip (inflated because the verify arm reads back): quiet -2.3, heavy -5.3, both beyond noise; against the previous launch the real gain is ~0.6 quiet, heavy flat. Retest only if a stage gets bigger; the frame gain is small | yes (MB left out) | 2026-11-27 |
| Hash the upload once, skip when same | `VICTORY_UP_HASH` | dropped, flat | Stale 0 in 315/315 lines; quiet 31.9/32.1, heavy 44.1/44.9. `VICTORY_UP_SKIP` already covers it | yes | 2026-11-27 |
| Count identical uploads | `VICTORY_UP_SAME` (counter) | kept (counter) | Window uploads 21-25 MB a frame are 90-92% identical; card-side 29-34 MB are 65-68% identical; ~40 MB a frame redundant. Led to `VICTORY_UP_SKIP` | yes | 2026-11-26/27 |
| Fetch only the changed 4 KiB pages of a landing piece | `VICTORY_PAGE_FETCH=1` | kept on | Verify: 0 bytes lost; ~27-28 MB a frame of 77 left out. Five-pair flip: relay -7.6 and copying back -1.4 (both beyond noise), frame +1.3 (noise 2.5); ~55% of fetched pages brought nothing. Watch card time if the GPU becomes the limit | yes | 2026-11-26 |
| Skip writing a texture read-back whose texels equal title memory | `VICTORY_TEXBACK_SAME` | dropped, flat | Within noise in the five-pair flip; not in the launch settings; estimate 0..1 ms. Retest only if read-back bytes grow (~8 a frame of 0.25-0.5 MB) | unknown (no counter was read) | 2026-11-26 |
| Do not declare big write-combined copies' shader writes (no compare, fetch, merge) | `VICTORY_WC_NO_BACK=1` | kept on | Test-scene cell: frame 40.0 -> 34.7 (-5.3, beyond noise, noise 2.5), copying back -10.5 (beyond noise), process CPU 404 -> 312 (-92, beyond noise), relay -39 (beyond noise); draws equal. Verify mode 2: ~39 MB a frame in ~300 pieces left un-landed. Blocks of 15 s with no DLSS showed nothing odd by eye. A missing head seen once was DLSS, not this. Watch for stale data on screen (heads, hair) | yes | 2026-11-26 |
| Skip the copy-back compare for write-combined memory (older form) | `VICTORY_SKIP_WC_COMPARE=1` | dropped, worse (broken) | Draws 5,730/5,612 -> 4,013/3,976 (-29%); the flat frame was with less work. Replaced by `VICTORY_WC_NO_BACK` | yes | 2026-11-26 |
| Lazy copy-back ceiling (a deliberately wrong skip) | `VICTORY_BACK_SKIP`, `VICTORY_BACK_SKIP_RATE` | dropped, flat | 2026-11-24: -7 ms on the diag build (ceiling below the 10 ms bar). 2026-11-26: skipping 27.5 MB a frame of merges moved the frame -0.5 (noise 1.4); copy-back merges are not on the critical path | yes | 2026-11-24, 2026-11-26 |
| Probe whether the title reads back ranges | `VICTORY_BACK_READ_PROBE=64` | dropped (inconclusive) | Sampled 0.1-0.15 MB a frame; the probe also read 0% on a texture known to be read, so it cannot see the title's reads. Retest only with a probe that passes its own known-read check | unknown | 2026-11-26 |
| Skip echo | `VICTORY_NO_ECHO` | dropped, flat | Older build: 94.1 vs 93.7; copy-back 31.8 -> 28.0. Never ported to this stack | n/a | 2026-11-25 |
| Skip copy-back of ranges declared shader-written but rarely read | `VICTORY_NO_BACK_PROT` | parked | 2,440 MB declared shader-written; only 0.34 MB a frame was actually put into title memory; the skip is not clean as it stands. Needs a way to prove the skipped bytes are never read | yes (counter) | 2026-11-26/27 |
| Open guards of direct landing pieces once per run of pieces | `VICTORY_LAND_OPEN_RUNS` | dropped, flat | 262 calls a frame saved, no CPU gain beyond noise, frame +0.5 (noise 1.06) | yes (calls saved) | 2026-11-26 |
| More landing threads | `VICTORY_LAND_THREADS` 1\|4 (launch settings use 8) | dropped as a lever; 8 inherited | Older build: copy-back -3.8 (beyond noise) but frame +0.2 (copy-back is off the critical path) | yes | 2026-11-26 |
| Upload ahead | `VICTORY_UPLOAD_AHEAD` (launch settings use 1) | flat (inherited on) | Older build flip: flat | yes | 2026-11-26 |
| Join parts of submissions | `VICTORY_JOIN_PARTS=8` | kept on (inherited) | Older build: 1\|8 gave -4.4 (noise 0.5; preparing -5.8, flush -9.1, deferred +8.1) and -5.1, beyond noise. On 2026-11-25 joins of 4 and 2 were flat or worse (59.8 -> 62.5). Not flipped on this stack; see unverified entries. Retest if submissions per frame change a lot | yes | 2026-11-25, 2026-11-26 |
| Flush in chunks | `VICTORY_FLUSH_CHUNK_KB=1024` | dropped, worse | Flush +3.1..+3.6; the copy lock serialises the chunks | yes | 2026-11-26 |
| Flush together (one wake per job) | `VICTORY_FLUSH_TOGETHER` | kept (older stack) | Flush -1.0 beyond noise, frame -4.0 +-5.1. Not in the launch settings; unknown whether it is the code default | yes | 2026-11-25 |
| Batch the title's copies | `VICTORY_BATCH_COPIES` | dropped, flat | Flat in three launches on 2026-11-26; preparing -0.4 (noise 0.96) | yes | 2026-11-26 |
| Copy page mappings in the lane / run-length mappings | none (not built; `MAP_RUNS` not ported) | untested | `CopyPageMappings` 0.6-1.1 ms a frame on the chain; mapping calls 0.1 a frame in the test scene. Only worth it in a streaming scene | n/a | 2026-11-26 |
| Copies up on a COPY queue (relay fetch, Series S) | `VICTORY_RELAY_COPY=1`, `VICTORY_RELAY_COPY_QUEUE` | kept on (older build) | Series S +24% (6.62/6.18/6.73 vs 5.40/5.35 fps) | yes | 2026-11-24 |
| Copies up on a COPY queue (ported; see credits above) | `VICTORY_UP_QUEUE` | dropped, flat | First launch: heavy copy-back -1.2 and submit CPU -4.0 (both beyond noise), frame +10 (noise 11; the arms' draws differ by 1.1k). Second launch flat again. Retest when the card is idle enough to take the copies; judge hand-over to fence latency | yes | 2026-11-26/27 |
| Join steps that join copies | `VICTORY_STEPS_JOINED` | dropped, flat | 0 joinable copies in 45-642 a frame; quiet 31.8/31.8, heavy 48.8/48.7 | yes (0 joinable) | 2026-11-26/27 |
| Fill ahead / fill groups / merge notes | `VICTORY_FILL_GROUPS`, `VICTORY_MERGE_NOTES` | kept (older build) | Frame -2..-3, deferred -1.9. Not named in the launch settings; unknown if code default | yes | 2026-11-26 |
| Landing gates and early landing | `VICTORY_GATE_STEPS=1/2`, `VICTORY_LAND_EARLY`, `VICTORY_MERGE_FAST`, `VICTORY_LAND_ASIDE`, `VICTORY_LAND_POOL=3` | dropped, flat or worse | +7.9/-2.0; +2.9/+1.2; `VICTORY_LAND_POOL=3` queued merge jobs 24-36 ms vs 4-8; gates rarely split (0-1 a frame). Pairs were bimodal | yes | 2026-11-26 |
| Fill gate / fill learning / exact stale check | `VICTORY_FILL_GATE`, `VICTORY_FILL_LEARN`, `VICTORY_STALE_EXACT` | dropped, worse | `VICTORY_FILL_GATE` +2.2 (beyond noise); `VICTORY_FILL_LEARN` +55 (GPU 14 -> 71, beyond noise); `VICTORY_STALE_EXACT` ~0 | yes | 2026-11-26 |
| Small fills of title upload memory skip flight waits | `VICTORY_FILL_TITLE` | unverified | See unverified entries. Older build results disagree; commented out in the launch settings ("off until measured by a flip") | n/a | 2026-11-26 |
| Fill to once | `VICTORY_FILL_TO_ONCE` | dropped, flat | Verify differ 0 in 263 lines; quiet 30.1/30.4, heavy 53.6/53.0, preparing quiet +0.47 (beyond noise) | yes | 2026-11-27 |
| Reads of ranges with no landing in 600 frames skip the wait | `VICTORY_READ_UNLANDED=1` | kept on | Verify changed 0 in 133/133 and 132/132 lines; heavy 54.6 -> 53.8 (-0.79) and 55.5 -> 53.6 (-1.9), both beyond noise; quiet flat. Census: read waits ~0.25 a frame, ~1.1 ms. Per-read granularity is a separate idea | yes | 2026-11-26/27 |
| Same, but wait for fills where they are done | `VICTORY_READ_UNLANDED=3` | dropped, worse | Quiet 29.9 -> 39.6 (+9.7), heavy 47.4 -> 53.2 (+5.8), both beyond noise; on-GPU 0.7 -> 14.2 (beyond noise); 63 fills a frame waited 12.75 ms | yes | 2026-11-27 |
| Speculative refresh at list close | none (counters only, `SPEC_COUNT`) | parked | Taken 81-85 MB a frame; 51-54 MB (~63%) as at close, 29-33 MB written since close; 26-30 MB of those already taken (a re-take cost); close to take 13.8-14.5 ms; estimate 4-6 ms off the lane. Paused before building | yes (counter) | 2026-11-27 |
| Hot-set wait and in-flight read variants | `VICTORY_READ_HOLD`, `VICTORY_HOT_WAIT`, `VICTORY_READ_GUESS=2`, `VICTORY_MERGE_RUNS`, `VICTORY_CARD_FETCH_INFLIGHT` | dropped | Waits moved, not removed; `INFLIGHT=1` base ~130 ms with GPU 84 (harmful) | yes | 2026-11-24, 2026-11-26 |

### Submit thread: change detection (guards, write watch, "has it changed")

| Idea in plain words | Switch | Verdict | Measured effect | Engaged? | Date |
|---|---|---|---|---|---|
| card_dirty visits only the copies that were touched | `VICTORY_CARD_TOUCHED=1` | kept on | Missed 0; submit CPU 26.0 -> 24.4, card_before 6.6 -> 5.3, card_dirty 1.4 -> 0.2; stack check frame 46.6 -> 45.6 (-1.0, beyond noise) together with `VICTORY_VIEW_CACHE`; older-build flip -0.5, flat | yes | 2026-11-26 |
| One pass over the refresh steps for asking and for the stale check | `VICTORY_SPANS_ONCE=1` | kept on | Verify differ 0 (after a race-free fix; the first verify differed 1-8 a second of ~880); spans 1.3 -> 0.66; submit CPU -0.4 (within noise) | yes | 2026-11-26 |
| Pass over hashing whole textures that the guards saw no write to | `VICTORY_TEX_TRUST` | dropped, flat; see unverified entries | Test scene: 219 texture refreshes a frame, 19.1 hashed whole (13.9 MB), all unchanged. Two reads on 2026-11-26 said "passed over 0" because the whole hashes were of the "unguarded" and "turn" kinds, and heavy deferred +0.5, process +21.6 (beyond noise). The 2026-11-27 correction says it engaged and was flat; the counter itself is not confirmed. Only worth it after guarding that memory | contested | 2026-11-26 |
| Known holes (refresh a range touching pending shader writes) | `VICTORY_GAPS_KNOWN` | dropped, flat; see unverified entries | 2026-11-26 second-scene read: "checked 0, passed 0, inert"; the 2026-11-27 correction says it engaged and was flat. Retest only with counters read per arm | contested | 2026-11-26 |
| Remember the last range so refresh steps pass over | `VICTORY_ADD_LAST` | dropped, flat | Passed over 3,526 refresh steps a frame (corrected); flat. An older note says it never engaged because the range reset on non-refresh steps; that is contradicted. Resetting only on title writes or GPU writes might pass over more (never tried) | yes (corrected) | 2026-11-27 |
| Plan index for card steps | `VICTORY_PLAN_INDEX` | dropped, flat | Plan rounds 3.5-8.7 a frame; flat | not stated | 2026-11-27 |
| Keep page probes across submissions | `VICTORY_PROBE_KEEP` | dropped, flat | Answered by a kept page for ~140 of ~740 probes a frame (corrected; first read as 0); repeats across submissions 130-140, first-time pages ~600; verify 0 in 259. Fill sources move through title rings | yes | 2026-11-27 |
| Hot blocks left open (no re-guard) | `VICTORY_GUARD_HOT` 0\|100 | dropped, worse | First flip found hot 0.0 (see unverified entries). Second launch, `=100` in both arms, engaged (found hot 46-103, rests 81-904 a frame) and cost more: taking 77.9-88.5 MB a frame (vs 53), each take 23-26 ms (vs 13), quiet ~32 vs ~30. Do not retest | yes (second launch) | 2026-11-27 |
| Mark blocks our landings opened | `VICTORY_GUARD_HOT_OURS` | never applies | 229 landings a frame reach the guards, 0 blocks are guarded when they do. The scene would have to change | n/a | 2026-11-27 |
| Join runs of alias protects | `VICTORY_ALIAS_RUNS` | dropped, flat | Verify 0 wrong in 297; joined 0-4 calls for 0-25 blocks a frame (of ~265 alias protects): views map block by block | yes | 2026-11-27 |
| Park guard-claim spins | `VICTORY_CLAIM_PARK` | dropped, flat | Spins 12-13k -> ~9k a frame, ~160 sleeps; lock wait ~1 ms either way; quiet 30.6/30.7, heavy 52.6/52.6 | yes | 2026-11-27 |
| Port 6 guard (reader/writer lock, per-block claims) | `VICTORY_PORT_GUARD=1` | kept on | Test-scene flip: frame 34.8 -> 33.8 (-1.0, noise 1.76), preparing -1.6, deferred -1.2, wide +1.2 (all three beyond noise). An earlier flip with simulated key taps was worse (process CPU +30, frame +2; the taps raise noise). See unverified entries | yes | 2026-11-26 |
| Port 6 plan | `VICTORY_PORT_GUARD_PLAN` | dropped, flat | Frame 0.00, preparing -0.6 (noise 1.3), wide +0.8 (beyond noise) | yes | 2026-11-26 |
| Port 7 journal (round at title submit) | `VICTORY_PORT_JOURNAL=1` | kept on | Test scene: preparing -0.9 (beyond noise), frame -0.2 (noise 0.59); second scene 0.0 (noise 2.4) | yes | 2026-11-26 |
| Early asker (resets off the submit thread) | `VICTORY_ASK_EARLY` | dropped, flat | Not run by us; judged from the source project's own report that it was no cheaper overall | unknown | 2026-11-26 |
| Skip asking small quiet ranges | `VICTORY_ASK_QUIET=8` | dropped, worse | Own time 14.9-18.9 vs 10.6-12.1 | yes | 2026-11-25 |
| Guard once / guard open / hole frames | `VICTORY_GUARD_ONCE`, `VICTORY_GUARD_OPEN`, `VICTORY_GUARD_HOLES_FRAME=2` | kept (older stack) | `GUARD_ONCE` ask -0.9; `GUARD_OPEN` off +4.2 (beyond noise, so keep on); `GUARD_HOLES_FRAME` guard 10.4 -> 5.8, frame flat. Not named in the launch settings | yes | 2026-11-25, 2026-11-26 |
| Keep blocks open | `VICTORY_HOT_OPEN=4` | untested (unsettled) | The launch was wrecked by `VICTORY_FILL_LEARN` in the same run. One clean flip would be needed (but see the hot-blocks line of work) | n/a | 2026-11-26 |
| Heap scan watched / every N | `VICTORY_HEAP_SCAN_WATCHED=1`; `VICTORY_HEAP_SCAN_EVERY=16` | `WATCHED` kept (older build); `EVERY=16` dropped | `WATCHED`: heap pass 8.8 -> 7.3. `EVERY=16`: no heads in play | yes | 2026-11-25 |
| Record locks, slot locks, slot once, descriptor-slot lasting | `VICTORY_RECORD_LOCKS`, `VICTORY_SLOT_LOCKS`, `VICTORY_SLOT_ONCE=7`, `VICTORY_SLOT_LASTING=1` | `SLOT_LASTING` kept on; others older, no verdict | `SLOT_LASTING`: wide pool -2.2 (beyond noise), frame 0.0 (noise 0.09). `RECORD_LOCKS` has conflicting older notes; `SLOT_ONCE` has no number | yes | 2026-11-26 |
| Write-guard policies replayed offline from a recorded trace (see the table below) | none (offline replay) | untested as code; no policy is a clear win | Per-frame medians under five policies, below. Not implemented | n/a | 2026-11-27 |

Write-guard trace, replayed offline under other policies (per-frame medians):

| Policy | MB copied | MB compared | Write faults | Protect calls |
|---|---|---|---|---|
| Now (64 KiB guards) | 52.2 | not stated | 480 | 148 |
| 4 KiB guards | 9.7 | not stated | 2,736 | 712 |
| 16 KiB sub-blocks | 18.8 | not stated | 1,092 | 652 |
| Compare before copy | 9.7 | 52.2 | not stated | not stated |
| Predict from the last frame | 15.4 | 41.5 | not stated | not stated |

Fault and protect counts for the two finer policies (4 KiB, 16 KiB) are lower
bounds. 71% of block copies had no differing 4 KiB piece; 436 blocks gave half
of the copied bytes. Verdict: no policy is a clear win yet; nothing was
implemented.

### Submit thread: card steps

| Idea in plain words | Switch | Verdict | Measured effect | Engaged? | Date |
|---|---|---|---|---|---|
| Do flight-dependent fills and copies on the card (no settles) | `VICTORY_CARD_STEPS=2` | kept on (inherited) | `CARD_STEPS=0` was not measured as an A/B on this stack; not flipped here | yes | 2026-11-26 |
| Descriptor tables given back after the title is told | `VICTORY_TABLES_AFTER=1` | kept on (by stage) | Telling 1.3-1.4 -> 0.16 ms a signal; frame flat (quiet 29.9/30.3, heavy 44.7/44.4, noise 0.8/1.9); fence path total still 34-36 | yes | 2026-11-27 |
| Fresh host list left open at detach | `VICTORY_FRESH_OPEN=1` | kept on | 204 lists a frame left open, 1 closed after all; deferred -0.4 (beyond noise), frame -0.4 (noise 1.38). On a later build: -0.25 quiet (noise 0.25), submit CPU -0.6 (beyond noise); a first crash was fixed | yes | 2026-11-26, 2026-11-27 |
| Does-of reserves its two lists | `VICTORY_DOES_ROOM=1` | kept on | does_of 0.15 ms, relay -0.9 and wide -1.3 (both beyond noise) | yes | 2026-11-26 |
| Spare batch kept thread-local | `VICTORY_BATCH_KEPT=1` | kept on | Preparing -1.4 and translators -15.4 (both beyond noise), frame +0.1 (noise 1.55); second scene -0.2 (noise 2.0) | yes | 2026-11-26 |
| Wake only the helpers that are needed | `VICTORY_WIDE_WAKE` | dropped (no effect) | Helpers left asleep: 0 | yes (0) | 2026-11-26 |
| The caller of a wide job executes only its own jobs | `VICTORY_WIDE_OWN` | dropped, flat | Quiet 29.8/29.6, heavy 54.6/54.0 (noise 0.3/1.2); callers ran 0.0-0.2 jobs of other calls (the interference theory was wrong) | yes | 2026-11-27 |
| Set wakes | `VICTORY_SET_WAKES` | dropped, worse | Heavy translators +7.4 (beyond noise), frame +1.3 (noise 4.3) | yes | 2026-11-26/27 |
| Signal first | `VICTORY_SIGNAL_FIRST` 0\|2 | dropped, flat | Frame 0.00 (noise 0.00); copies are only 0.26 ms of the path | yes | 2026-11-26 |
| Heap sync begun earlier | `VICTORY_HEAP_SYNC_FIRST` | dropped, flat | 16.2 rounds a frame begun early; flat | yes | 2026-11-27 |
| Heap-sync round earlier (before the card-step slot writes) | none (not done) | untested | The order of host slot writes would change. `VICTORY_PORT_JOURNAL` covers the structural part | n/a | 2026-11-27 |
| Settle without the lock | `VICTORY_SETTLE_UNLOCKED` | untested | Built, not run: settles never held the submission lock (0.00 ms). Retest if settles show lock time | n/a | 2026-11-27 |
| Sampler pipelines made, not loaded | `VICTORY_SAMPLERS_MADE=1`, `VICTORY_SAMPLERS_PINNED=1` | kept on | Picture correctness (the over-processed look is gone); 1,181 loaded, 3 made | yes | 2026-11-26 |

### Submit thread: ask, landing, gate, two-stage line

| Idea in plain words | Switch | Verdict | Measured effect | Engaged? | Date |
|---|---|---|---|---|---|
| Two-stage submit (send thread) | `VICTORY_SUBMIT_STAGES=2` | kept on (by stage; frame flat) | 2026-11-27: preparing -2.5, submit CPU -4.2, card idle -0.7 (all beyond noise), quiet frame 31.0 -> 30.5 (noise 0.51), heavy flat (+0.6, noise 3.3). Predecessor on an older build, 2026-11-26: frame -0.2 (noise 2.0), flat. A later write-up says it cannot move the frame (latency per submission is unchanged) | yes (16.2 handed over a frame) | 2026-11-26, 2026-11-27 |
| Run the front refreshes beside the steps | `VICTORY_FRONT_ASYNC` | dropped, flat | Waited 5.8 ms with 134 steps beside; quiet +0.1 (noise 0.59), heavy -0.1 (noise 2.96) | yes | 2026-11-26/27 |
| Gate: union of the hand's writes, one blocked_by | `VICTORY_STAGES_GATE` | dropped, flat | Gate look 0.08 ms, lock waited 0; quiet 29.9/30.1, heavy 54.9/55.9 | yes | 2026-11-27 |
| Gate decided earlier | `VICTORY_STAGES_EARLY` 0\|2 | dropped, flat | Still blocked after 0 in 316 lines; quiet 29.8/30.1, heavy 52.5/52.8; gate share ~1.2 ms a frame | yes | 2026-11-27 |
| Submit in parallel with fills ahead | `VICTORY_SUBMIT_PAR` | never applied (older build) | "Fills sent ahead 0 of 0 submissions", refused by a gate under the older settings; frame +0.9 (noise 3.0). Not judged | no | 2026-11-26 |
| Title two frames ahead | `VICTORY_SUBMIT_FRAMES=2` | dropped, flat or worse | +0.4 (noise 2.0); +1.16 at medium draws (noise 1.31); card idle -1.6 | yes | 2026-11-26 |
| Async submit / async present | `VICTORY_ASYNC_SUBMIT` (+ present); `THIN=1` forces async on | dropped (older build); on via `THIN` | 2026-11-25: 76-81 vs 92-147 vs 80-86 on different builds, no A/B. `THIN=1` makes it a given | yes | 2026-11-25 |
| Splitting waits out of the lane (lock span, copies split, askings, taking split) | counters only | kept (counters) | Lock span 1.06-1.25 ms a frame = the gate's wait; guards 184-188 askings, 7.8-8.7 ms (~45 us each); each take 12.9-13.4 ms in ~1,040, 53 MB | yes | 2026-11-27 |
| Wait-for-landing wait (read before landing) | `VICTORY_READ_UNLANDED` (see copies) | see copies | The lane waited ~9 ms for copy-back landings before `VICTORY_READ_UNLANDED=1` | yes | 2026-11-26 |
| Lists' steps and flush onto the send thread | none (not built) | parked | 400-700 lines; four ordering risks are known; wait for the guard cut first; judge by per-submission latency | n/a | 2026-11-27 |

### GPU: barriers, compute, other

| Idea in plain words | Switch | Verdict | Measured effect | Engaged? | Date |
|---|---|---|---|---|---|
| Narrow UAV barriers (decode barrier groups, translate each narrowly) | `VICTORY_UAV_NARROW=1` | kept on | GPU barrier time 3.61 -> 2.83 (-0.8); a later launch -0.8/-0.9 ms; quiet 33.8 -> 33.3 (noise 1.66), heavy 68.0 -> 66.0 (noise 6.1); frame flat to better | yes (groups not read 0 after a replay fix; before it, 885-938 a frame were "all") | 2026-11-27 |
| Per-buffer UAV barriers | `VICTORY_UAV_NARROW=3` | dropped, flat | First launch never resolved a copy (472-481 calls left global: copies are card-side), quiet 33.3/33.1, heavy 60.4 -> 59.1 (-1.3, beyond noise). Second launch engaged (global 515 -> 69-77 a frame, 1,132-1,217 per-buffer plus ~1,100 texture UAV barriers): barrier time 3.71 -> 2.89, same as mode 1 (2.83-2.87), quiet 32.3 -> 31.9 (noise 0.8). Not worth it; mode 3 not checked by eye | yes (second launch) | 2026-11-27 |
| Join barriers | `VICTORY_JOIN_BARRIERS` | dropped, flat | Flat; the estimate was 0.5-2.5 ms | yes | 2026-11-26/27 |
| Hazard-based full waits | `VICTORY_BARRIER_HAZARD=0/1` | dropped, flat | 116.5 vs 115.6; full waits ~10,000 -> ~2,300 (CPU-bound at the time). Older build; retest only if GPU-bound | yes | 2026-11-24 |
| Remove all clamp waits (unsafe ceiling) | `VICTORY_BARRIER_TEST=indirect` | dropped, flat | 144 vs 139 (~3%) | yes | 2026-11-24 |
| Clamp waits off | `VICTORY_CLAMP_WAITS=0` | kept (tentative, older build) | Second scene 63.8 vs 65.5 and 61.7 vs 63.8; card -2.0..-2.9. Not named in the launch settings; the visual check was pending | yes | 2026-11-25 |
| Async compute router (second COMPUTE queue) | none (not built) | never applies | The title's compute queues: 0.00 ms, 0 dispatches, 0 lists; all ~12.5 ms of compute is inside graphics lists. 2026-11-24: compute 2.5-2.6 ms of 81.5 | yes (counter) | 2026-11-24, 2026-11-27 |
| Cheaper top compute shaders | none | untested | Top single dispatches `776d835d`, `34fb51b8`, `922e1d0e` 0.65-0.97 ms each; heavy scene: top five ~3.5 ms of 13.1 | n/a | 2026-11-27 |
| Skip the defrag compute | `VICTORY_SKIP_PIPELINES=02384a60fda6f2d0` (CS_DefragHeap, launch-time) | dropped, flat | Quiet 30.1 -> 30.6, heavy 54.8 -> 53.3; not clear in this scene. Retest in a scene where the pass is used | n/a | 2026-11-27 |
| Early depth (launch-time, changes shaders) | `VICTORY_EARLY_DEPTH=1` | untested (inconclusive) | Title lists 25.0-25.1 ms (cold) / 25.15 median, n 326 (warm) vs 26.6-27.3 (pass times on) and 24-28 (another launch): different arms of different launches; its count line did not print. Needs a launch-time A/B pair with the same counters. See unverified entries | unknown | 2026-11-27 |
| Skip 4 RT GI shaders | `VICTORY_SKIP_PIPELINES` (`cb6adcc6...`) | kept (older build) | Diag build 2.62 -> 3.21 fps; GPU 264 -> 198. The current launch settings leave `SKIP_PIPELINES` empty | yes | 2026-11-24 |
| Wave32 emits, LEGACY_MUL shortcuts, MESH_PRUNE, wave64 halving | various | dropped / untested | Wave64 halving flat (4.14 vs 4.07 fps); `LEGACY_MUL` estimate 0.2 ms, no GPU run; `MESH_PRUNE` estimate 0.2-0.6 ms, never run | no / unknown | 2026-11-24, 2026-11-25 |
| Group clamps, clamp group, lean clamps, indirect window | `VICTORY_CLAMP_BATCH`, `VICTORY_CLAMP_GROUP=32`, `VICTORY_CLAMP_LEAN=1`, `VICTORY_INDIRECT_WINDOW=1` | kept on | `CLAMP_BATCH`: frame -7.9/-6.3, card -7, waits 1,452 -> 295 (older build). `CLAMP_LEAN` + `INDIRECT_WINDOW`: 120.1 -> 95.8. This stack inherits them | yes | 2026-11-24, 2026-11-26 |
| Resolution: 720p, native 1080p, 1440p | `VICTORY_DISPLAY_MODE`, `VICTORY_RESOLUTION=1920x1080`, `VICTORY_NATIVE_1440P=1` | dropped, flat | 1080p 61.3 vs 64.4 and 61.6 vs 59.7 (older build); 1440p quiet 31.0 vs 30.1-30.6 at 4K; title lists 26.6-37.9 ms at 1440p, same as 4K. GPU time does not scale with pixels | yes | 2026-11-25, 2026-11-27 |
| DLSS | `VICTORY_DLSS=1` (Streamline) | dropped, flat | 1.00 upscaling a frame, 0 failed; 38-42 vs 37-38 ms; one run showed a glitchy picture (no head). Not a lever (CPU-bound) | yes | 2026-11-26 |
| Occlusion / predication | `local/occlusion` branch | dropped | ~40-79 queries a frame, maximum saving ~0.6-0.8 ms | yes | 2026-11-24 |
| Release-fast build (thin LTO, target-cpu=native) | build profile | dropped, flat | 61.2 vs 61.8; 64.3 vs 65.3 | n/a | 2026-11-26 |
| DRED off | `VICTORY_D3D12_DRED=0` | kept on | DRED light costs 2-4x GPU time (seen on another contributor's RTX 2070). Turn it on if a crash needs breadcrumbs | n/a | 2026-11-26 |
| Frame cap lifted to 60 | `VICTORY_FRAME_INTERVAL_MS=16.667` | kept on | A test-scene cell at the 30-fps cap showed 33.3 ms with 0.00 noise in every arm; uncapped quiet ~30 ms; one bright-sun glitch seen once | yes | 2026-11-26 |

### Title threads, placement, timers

| Idea in plain words | Switch | Verdict | Measured effect | Engaged? | Date |
|---|---|---|---|---|---|
| Our threads leave the title's cores | `VICTORY_TITLE_CORES=1` | dropped, worse (off in the launch settings) | Six reads with different signs: 2026-11-26 22:12 title CPU -14 (beyond noise), frame -0.1 (noise 0.39), kept then; 22:30 `=2` frame +1.0 (noise 0.10), preparing +1.7 (both beyond noise); 22:58 second scene +2.9 (noise 15.8), preparing +2.1 (beyond noise), off; 23:12 title -14.3, translators +4.4, wide +2.0 (all beyond noise), back on; 23:19 uncapped heavy preparing +2.8, deferred +1.4 (beyond noise), off; 2026-11-27 under two-stage submit: quiet 30.3 -> 53.0 (+22.7), heavy 55.1 -> 105 (+49.6), both beyond noise. Treat as off | yes | 2026-11-26, 2026-11-27 |
| Pin the pacer to a lone core | `VICTORY_TITLE_CORES=2`, `VICTORY_LANE_CORE=1` | dropped, worse (`=2`); untested (`LANE_CORE`) | `=2` frame +1.0 (beyond noise). `LANE_CORE` was never flipped by us | yes (`=2`) | 2026-11-26 |
| Off-chain pools at lower priority | `VICTORY_POOLS_BACK` | dropped, flat | Flat, deferred +0.2 (beyond noise); a later read translators -3.0 (beyond noise), frame -1.6 (noise 16.7); small | yes | 2026-11-26 |
| Helper priority | `VICTORY_HELPER_PRIORITY` | dropped, flat | First launch: quiet +0.31 (beyond noise), heavy -1.0 (noise 1.07), deferred -1.4 (beyond noise); second launch: quiet 31.1/31.2, heavy 52.8/51.9 (noise 5.9). Recheck only if heavy frames matter more | yes | 2026-11-27 |
| Title critical-path read | `VICTORY_TITLE_CRITICAL` (counter) | kept (finding) | Pacer fence wait 15.6-16.4 ms; ~82% on our lane plus landing, ~18% on the card, 0 before the title signalled; busiest title thread 11.7 ms; ceiling ~15 ms a frame from the title's side | yes | 2026-11-27 |
| Large pages for title heaps | `VICTORY_TITLE_LARGE_PAGES` | dropped, worse | `all`: hair gone, fps lower; types `0x22004` and `0x2404` are write-watched; only ~53 MB of `0x4` is left. Needs a per-allocation pick backed by data from outside the test scene | yes | 2026-11-26 |
| Precise short sleeps | `VICTORY_SLEEP_PRECISE` | dropped, flat | Sleep(1) 1.07 vs 1.8 ms but frame +0.3 quiet (noise 2.9), +0.5 at medium (noise 3.4) | yes | 2026-11-26 |
| Cheaper Sleep(0) | `VICTORY_SLEEP0` 0\|1\|2 | dropped, flat | Flat twice; title Sleep(0) is 24-48k calls a frame (~3-8 ms CPU across threads) | yes | 2026-11-26 |
| Minimum working set | `VICTORY_WORKING_SET` 0\|40 | dropped (unread) | Frame -3.0 (noise 10.5), process -51 (noise 135). Retest for a clean read in a driving run | yes | 2026-11-26 |
| Cache cores (pin to the largest-L3 CCD) | `VICTORY_CACHE_CORES` (default on) | untested | Inherited feature; never flipped here. One flip would settle it | n/a | 2026-11-26 |
| Fault handler unlocked | none (ported idea, not ported here; see credits above) | never applies | 441 write faults a frame, 6.0 ms in the handler, lock waits 0.14 ms. Lock waits would have to grow | yes (counter) | 2026-11-27 |
| Title pacing priorities | `VICTORY_TITLE_PRIORITIES=0` | kept on (inherited) | No test of ours | unknown | n/a |

### Translators and recording threads

| Idea in plain words | Switch | Verdict | Measured effect | Engaged? | Date |
|---|---|---|---|---|---|
| Per-thread view cache | `VICTORY_VIEW_CACHE=1` | kept on | Verify: 0 contradicted; translators 138 -> 127 (-10.8) and ours-other -3.7 (both beyond noise), frame +0.3 (noise 2.2); stack check with `CARD_TOUCHED` frame -1.0 (beyond noise); older-build flip +1.5, dropped | yes | 2026-11-26 |
| List keeps the listed views' resource once per recording | `VICTORY_LISTED_KEEP=1` | kept on | Translators -9.5 and -6.4 (beyond noise), frame -0.2; ~640k-1.05M slot keeps a second skipped | yes | 2026-11-26 |
| Reuse read-back buffers | `VICTORY_READ_BACK_POOL=1` | kept on | Frame -0.8 quiet (beyond noise), translators -2.6; ~310 buffers a second reused, 0 made | yes | 2026-11-26 |
| Keep views across recordings | `VICTORY_VIEW_REUSE` | dropped, worse | Translators +6.9 (beyond noise), frame flat; ~150k views a second copied, ~300k a second kept and never reused | yes | 2026-11-26 |
| Sets of listed views per thread | `VICTORY_LIST_SETS` | dropped, flat | Verify 0 different, but 0 returns to a kept recording (2,145 let go). Heavy frames only, if at all | yes (never hits) | 2026-11-26 |
| Table memo / named-only tables / bake delta | `VICTORY_TABLE_MEMO`, `VICTORY_TABLE_NAMED_ONLY`, `VICTORY_BAKE_DELTA` | parked | `MEMO` verify 0 mismatches (6.2k of 7.1k lookups memoised); flips inconclusive (too few cycles; frame -0.5?; `BAKE_DELTA` frame -0.2, preparing -2.3, noise 5.3). `NAMED_ONLY` verify 0/0/0 (20.5k slots skipped a frame), never flipped. All commented "off until measured" in the launch settings. Re-test `MEMO`/`BAKE_DELTA` on fast clocks; `NAMED_ONLY` needs a launch-time pair | yes (verify) | 2026-11-26 |
| Ported memory set | `VICTORY_PARTIAL_DELTA`, `VICTORY_MAP_LOCK_FINE`, `VICTORY_QUEUE_MARKS`, `VICTORY_FILL_TITLE` | parked; unverified | `QUEUE_MARKS` measured flat in all rows; `PARTIAL_DELTA` and `MAP_LOCK_FINE` were queued as launch-time pairs and no result is recorded. All commented out in the launch settings | unknown | 2026-11-26 |
| Pipeline workers 3 -> 12; thin threads | `VICTORY_PIPELINE_WORKERS=12`, `VICTORY_THIN_THREADS=12`, UNDER/LAND/MAP threads | kept on (inherited) | Start-up speed only; no flip | n/a | 2026-11-26 |
| Retire lock / release thread | `VICTORY_RELEASE_THREAD`, `VICTORY_RETIRE_LOCAL` | dropped, flat | -0.4 (noise 0.9), preparing at medium +0.7 (beyond noise); retire lock waits 18-34 -> 0-2 | yes | 2026-11-26 |

### Memory and textures

| Idea in plain words | Switch | Verdict | Measured effect | Engaged? | Date |
|---|---|---|---|---|---|
| Card-side buffers (compare on the card) | `VICTORY_CARD_BUFFERS_MIN_MB=1`, `VICTORY_CARD_BUFFERS_MB=1536`, `VICTORY_CARD_BUFFERS_MIN_KB=64`, `VICTORY_CARD_WINDOWS_MB=1024`, `VICTORY_CARD_RESERVE_BUDGETS=1` | kept on | Diag build 9.2 vs 6.55 fps (+38%); a launch set without them ran 71-85 ms with 30-52 on the GPU | yes | 2026-11-24, 2026-11-26 |
| Card-memory waits: pool blocks ahead made aside | `VICTORY_MAP_ASIDE=1` | kept on | Card-memory waits 47.9-50.5 s -> 9.1 s and 5.9 s over a whole run, longest 164 -> 39.9 and 19.8 ms; frame +0.9 (noise 5.3), -0.46 at medium; driving smooth | yes | 2026-11-26 |
| Memory resident at making (probe instead of MakeResident) | `VICTORY_RESIDENT_AT_ONCE` | dropped, flat | Flat in both arms, no device loss | yes | 2026-11-26/27 |
| Texture sweep off | `VICTORY_TEXTURE_SWEEP=0`, `VICTORY_SWEEP=0` | kept (tentative, older build) | Second scene 68.0 vs 76.1 and 64.1 vs 65.9; heap pass -5..-6; sweep on with `LEVELS_ON_DEMAND=0` was far worse (0.3-2 fps). Textures were once seen not loading right | yes | 2026-11-25, 2026-11-26 |
| Levels on demand | `VICTORY_LEVELS_ON_DEMAND=1`, `VICTORY_LEVELS_NEVER_BLACK` | kept (older build) | Queue ~4,000 -> 242 waiting; black-heads fix | yes | 2026-11-25, 2026-11-26 |
| In-place buffers | `VICTORY_INPLACE=2` | dropped, worse | 270-330 vs 160 on the diag build; device removed; RDNA tree 170-213 ms. Not on NVIDIA | yes | 2026-11-25, 2026-11-26 |
| Texture hashing, texback async, stream refresh | `VICTORY_TEXBACK_ASYNC`, `VICTORY_STREAM_REFRESH`, `VICTORY_STREAM_COPY`, `VICTORY_REFRESH_PAGES`, `VICTORY_NARROW_WRITES` | mixed (older build) | `TEXBACK_ASYNC` -0.4 (noise); `STREAM_REFRESH` -0.34 and -0.40 (beyond noise), keep; `STREAM_COPY` flat; `REFRESH_PAGES` +0.9 and +1.05 (beyond noise), worse; `NARROW_WRITES` -0.4 but verify not exact (62 of 123 lines differ, max 432), dropped. Older build only; no port to this stack is recorded | yes | 2026-11-26 |
| Texture waits / no wait | `VICTORY_TEXTURE_NO_WAIT=1` | kept on (inherited) | No test of ours | unknown | n/a |

### Descriptor slots

| Idea in plain words | Switch | Verdict | Measured effect | Engaged? | Date |
|---|---|---|---|---|---|
| Give back the descriptor slots of flights the card has already run | `VICTORY_SLOTS_EARLY=1` | dropped, did not help; stays off | Dropped tables rose from 0.65 to 4.6 a frame. Only ~1,600 slots are held by finished lists at a refusal | yes | 2026-11-27 |
| Per-list slot chunks | `VICTORY_SLOT_CHUNKS` | untested | Written, not measured | n/a | 2026-11-27 |

### Tooling (kept as instruments)

| Idea in plain words | Switch | Verdict | Measured effect | Engaged? | Date |
|---|---|---|---|---|---|
| GPU pass times and card split | `VICTORY_PASS_TIMES`, `VICTORY_CARD_SPLIT` | kept | First real reading: stamped 25.5-28.5 ms; draws+dispatches 21.7-23.9; barriers 3.4-4.1; compute 12.5-12.8 | yes | 2026-11-27 |
| Take counts by cause | `VICTORY_TAKE_COUNT` | kept (counter) | Taken 48.8 MB exact bytes a frame; ~20% of re-taken bytes are in 4 KiB pieces that differ. Guards 40.7 MB (differing 7.2 of 38.7), kernel watch 7.1 (1.2 of 9.1), landed beside 3.2 (0.4); whole 64 KiB notes 47.5 MB vs narrowed 3.8 MB. Flip noise: +0.8 (1.8), -0.4 (1.9) | yes | 2026-11-27 |
| Native counts, fence path, lane spans | `VICTORY_NATIVE_COUNTS`, `VICTORY_FENCE_PATH`, `VICTORY_ROUNDTRIP=8`, `VICTORY_BACK_KINDS=1` | kept | Fence path total 34.6 -> 25.7 -> 34-36 (varies by launch); title fence wait cell 17.5 -> 8.8 -> 15.7-20.8 | yes | 2026-11-26/27 |
| Re-guard census | counter | kept (counter) | Other views' blocks: 249-270 calls, 2.0-3.0 ms, 226-241 "already guarded"; corrected: those never reached a protection change | yes | 2026-11-27 |
| Simulated key taps during a flip | `-AntiIdle` (launcher option) | dropped for flips | Raises flip noise about tenfold; draws swing 4.4k-5.7k. Only for long or driving runs | yes | 2026-11-26 |

### Inherited launch settings with no measurement of ours

These came with the upstream fork's launch set and are on in the launch
settings. No flip of ours exists for them: `VICTORY_CARD_REHASH_RUNS`,
`VICTORY_JOIN_COPIES`, `VICTORY_SHOW_AFTER`, `VICTORY_INDIRECT_BATCH=2`,
`VICTORY_WAVE_WIDE_ONLY` (4 hashes), `VICTORY_AMBIENT=0.8` (a picture setting),
`VICTORY_UNDER_THREADS=8`, `VICTORY_MAP_THREADS=1`. (`VICTORY_TITLE_PRIORITIES`,
`VICTORY_TEXTURE_NO_WAIT`, `VICTORY_PIPELINE_WORKERS`, `VICTORY_THIN_THREADS`,
`VICTORY_LAND_THREADS` are in the tables above.) `VICTORY_BURY_ASIDE` was kept
from a test-scene launch on 2026-11-26 (title -3.5, process -6.4, both beyond
noise). `VICTORY_TITLE_CORES` is off.

## Large and not yet examined

Nobody has attacked these; they are large in the logs.

| What | Size in the logs | Note |
|---|---|---|
| GPU compute | ~13 ms of the title's ~25-34 ms GPU time; 1,862 dispatches over 577 pipelines a frame in the heavy scene; quiet ~2,050 over ~585; top five ~3.5 ms (`776d835d`, `34fb51b8`, `922e1d0e` 0.65-0.97 ms each), the rest ~5 us each | All inside graphics lists; per-shader translation efficiency not examined |
| Title GPU time vs draws | 25.5-28.5 ms for 7.2-8.6k draws on a 5080; draws+dispatches 2.8-3.0 ms per 1000 | Looks high; nothing splits it by pass or pipeline beyond compute |
| G-buffer and shadow passes | G-buffer 2560x1440 f27 x6 2.7-3.8 ms, x3 1.9; shadows 1024x4096 1.0-1.5 | Not examined |
| Settles in the heavy scene | ~38-56 ms per heavy frame on an older build; busy GPU wait ~19-20 ms at 12k draws; a heavy 60 ms frame had GPU stamped 33-34 ms and card idle ~22 | No current-stack breakdown of the heavy-frame settles |
| Guard blocks taken whole | 40.7 MB a frame of the 48.8 MB re-taken bytes come from guard-faulted 64 KiB blocks; ~81% of those are unchanged; whole-note pages 47.5 MB vs narrowed 3.8 MB | Design not started: 4 KiB guards on hot blocks, or a per-piece compare at take; weigh against more faults (see the write-guard replay above) |
| Speculative refresh at list close | ~60% of ~50 MB refresh bytes (~63% as at close); estimate 4-6 ms off the lane; re-take cost 26-30 MB | Paused before building |
| Work spread over threads (the front refreshes' own time) | Lane span median 5.1-6.0 ms; guards ~8 ms plus takes ~13 ms summed over threads | Only cuts in copy-back shrink it |
| The guards' ~45 us each | 184-188 askings a frame, 7.8-8.7 ms | Per-asking cost; no cut found |
| Lane per-submission critical path | In spans 28.6 ms (= the quiet frame); fence path lane 14.2-25.9, card behind 6.4-8.4, card own 3.0-3.3 | Judge by per-submission latency, not CPU sums |
| Lists' steps and flush onto the send thread | 400-700 lines; lists' steps 3.9 ms, "the rest" 1.5-5.1 ms in heavy frames | A split was built and not run; flushing only to overlap pending refreshes is one candidate |
| ~17k `make_twinned` (CreateShaderResourceView/UAV) a frame | Listed views are made again in every list (~500k a second kept by their list); `VICTORY_VIEW_REUSE` failed | Open |
| Translators' CPU | 91-183 ms a frame summed (stack check); ~700 ms process CPU on an older build; translators ~50% idle | Only the last list's path gives wall time |
| Title barriers | ~1,700-1,900 calls a frame (~780-800 transitions, ~930-950 UAV) | UAV work is done; transitions are untouched |
| Heap-pass and texture waits while driving | "Waiting for new card memory": 50 s in a slow run vs 3.5 s idle | `VICTORY_MAP_ASIDE` cut this; waits on own textures remain |
| ~320 refused-view GetWriteWatch calls a frame; ~2.6 ms GetWriteWatch | Kernel cost per written page reset | `VICTORY_PORT_GUARD` addresses part of it |
| Detect and skip the title's frame-pacing stalls | Pacer fence wait 15.6-16.4 ms (82% our lane) | Same as lane latency |
| Flip `VICTORY_FILL_TITLE` and the ported memory set on this stack | No flip on this stack is recorded | Cheap to flip |
| Texture alias GPU copies, ambient and ray-traced picture items | Picture work | Out of scope for fps |

## Unverified or contradictory entries

1. **`VICTORY_GAPS_KNOWN` and `VICTORY_TEX_TRUST` engagement.** Two reads on 2026-11-26 said "checked 0, passed 0, inert". The 2026-11-27 correction says they engaged and were flat. Which log lines the earlier reads used is not recorded, so both rows say "contested".
2. **`VICTORY_GUARD_HOT`, first launch against second.** The first flip (0|100) found hot 0.0 and rests longer 0.0 in every line; the second (`=100` in both arms) found hot 46-103 and rests 81-904. The correction names only `VICTORY_GUARD_HOT_OURS` as never applying. If the first read took the arm-0 line, its "never engaged" is the same misreading. The verdict (off, costs more) rests on the second launch.
3. **`VICTORY_ADD_LAST` and `VICTORY_PROBE_KEEP` reasons.** Older notes said "never engaged: the remembered range was reset on every non-refresh step" and "no page probed was probed again". Both are contradicted by the 2026-11-27 reads (3,526 passed over; ~140 of ~740 answered), so the suggested remedy rests on a wrong premise.
4. **`VICTORY_TITLE_CORES`.** Six reads with different signs (see the title-threads table). The launch settings carry both a "back on" comment and a commented-out "off" line. Treat as off.
5. **`VICTORY_PORT_GUARD`.** One flip with simulated key taps was worse (+2 frame, +30 process CPU; "too few cycles"); a clean test-scene flip was -1.0 (noise 1.76) and it is kept. The worse read was noisy; it cannot be re-verified.
6. **`VICTORY_WC_NO_BACK`.** Kept, turned back off after a missing head in a DLSS run, kept on again after a visual check. Final: on.
7. **`VICTORY_SUBMIT_STAGES`.** Flat on an older build; on this stack kept by stage (preparing -2.5, frame -0.5 quiet, flat heavy); a later write-up says the line cannot move the frame. "Kept on" is by stage only. Also, the lane-spans line of the first launch was mis-paired: paired correctly it was 28.5 (arm 1) vs 43.4 (arm 2).
8. **`VICTORY_UP_SKIP`.** The flip numbers (-2.3, -5.3) are inflated by the verify arm; the real gain is ~0.6 quiet, heavy flat.
9. **`VICTORY_READ_UNLANDED` verify.** One line changed 3 in the mode-3 launch; it did not recur in the next launch (132 of 132 changed 0). Not explained.
10. **`SPEC_COUNT`.** An early read ("47-48 MB not seen at any close, 50%") was a counter bug; the later read gives 0 not seen, ~63% as at close. Corrected rows use the later read. The "42 ms hash cost on translating threads" is counter-only.
11. **`VICTORY_JOIN_PARTS`.** Dropped on 2026-11-25 (flat or worse); -4.4 and -5.1 on an older build on 2026-11-26; set to 8 in the launch settings. No flip on this stack.
12. **Older notes with open conflicts**, not rechecked: `VICTORY_RECORD_LOCKS` (an older settings file says off, the stack says on), `VICTORY_CLAMP_CARD_BUDGET` (flat / -4.2 / -15.7), `VICTORY_INDIRECT_WINDOW`, `VICTORY_READ_GUESS`, `VICTORY_FOLD_BUFFERS`, `VICTORY_WIDE_BACK` (dropped on 2026-11-24, on in the stack and the launch settings now). Several "pending" older entries are older than the launches that settled them.
13. **`VICTORY_FILL_TITLE`.** Kept on an older build (2026-11-26, -6.1/-6.7/-5.6 together with `STALE_EXACT`), flat on another (-0.4), commented "off until measured" in the launch settings, and no flip on this stack.
14. **`VICTORY_EARLY_DEPTH`.** "Maybe -1 to -2 ms" rests on comparing medians from different launches (pass times on and off); no flip.
15. **`VICTORY_UAV_NARROW=3`, first launch.** A read saying "UAV_NARROW 2|1 left out nothing" came from a replay with a null-pointer fault; it was re-read after the fix.
16. **`VICTORY_TABLES_AFTER`.** The flip read the frame flat; the gain counts "by stage" (telling 1.3 -> 0.16 ms a signal).
17. One launch had no result for `VICTORY_ADD_LAST` (not in that build); another's `VICTORY_EARLY_DEPTH` count line did not print.

## Corrections

On 2026-11-27 four switches earlier recorded as "never engaged"
(`VICTORY_PROBE_KEEP`, `VICTORY_ADD_LAST`, `VICTORY_GAPS_KNOWN`,
`VICTORY_TEX_TRUST`) were found to have engaged and been flat. The earlier
reading had used the last log line of a run, which belonged to the other arm.
Only `VICTORY_GUARD_HOT_OURS` truly never applies. Counters are now read per
arm.

Also on 2026-11-27: early release of descriptor slots (`VICTORY_SLOTS_EARLY`)
engaged and did not help (dropped tables 0.65 -> 4.6 a frame; only ~1,600
slots are held by finished lists at a refusal), so it stays off.
