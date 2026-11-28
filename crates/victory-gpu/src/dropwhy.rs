//! `VICTORY_DROP_WHY=1` (through `crate::flip::Pair`, counting only): once a
//! second, the draws and dispatches not run on the host, per frame, by
//! reason, and the 8 pipelines that lost the most. The frame line's
//! "dropped <d> without a host pipeline ... and <i> indirect" says how many;
//! its reasons (`crate::pipeline::take_drops`) are only in diagnostics
//! builds, and are strings made on the hot path. Here a reason is a small
//! enum, classed at the drop from what the drop site knows and the state of
//! the pipeline's host pipeline (never waited for, never queued).
//!
//! What goes into the frame line's figures: `d` counts direct draws, mesh
//! dispatches and dispatches (`crate::draw::take_dropped`), `i` counts
//! `ExecuteIndirect` calls not run (`crate::list::take_indirect`). Some drops
//! are in neither (marked "in neither" here).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Why a draw or dispatch was not run on the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub(crate) enum Why {
    /// The list had no pipeline set.
    NoPipelineSet,
    /// Left out: a `CS_RaytracingResolve` program, without the structure
    /// builder (`VICTORY_RT_RESOLVE=1` keeps it).
    LeftOutRtResolve,
    /// Left out: `CS_ScreenProbes_ActivateRays`, without the builder.
    LeftOutActivateRays,
    /// Left out by `VICTORY_SKIP_PIPELINES`.
    SkipList,
    /// A stage of the ray-tracing structure builder, which is off.
    BuilderOff,
    /// One of the pipeline's shaders does not translate.
    Untranslated,
    /// Every shader translated, the host refused the pipeline.
    HostRefused,
    /// Queued or being made, past the frame's wait budget.
    NotMadeYet,
    /// Its host pipeline is of another kind than the command.
    WrongKind,
    /// A host pipeline is there; binding failed (descriptor tables, views,
    /// root arguments) or the index buffer is not in a title buffer.
    PrepareFailed,
    /// Rectangles that neither the pipeline nor the CPU expand.
    RectsLost,
    /// Mesh draws switched off (`VICTORY_MESH_TEST`).
    MeshOff,
    /// Indirect arguments or count outside the title's buffers.
    IndirectArgs,
    /// No host command signature for the record.
    NoHostSignature,
    /// A signature of more than one argument (root arguments changed).
    SignatureArguments,
    /// The arguments could not be clamped.
    NotBounded,
    /// A command signature that is not read (in neither figure).
    SignatureUnknown,
    /// A mesh dispatch whose group count is in GPU memory (in neither).
    MeshIndirectX,
    /// A dispatch with a graphics pipeline (in neither).
    DispatchGraphics,
}

const WHYS: usize = Why::DispatchGraphics as usize + 1;

impl Why {
    fn text(self) -> &'static str {
        match self {
            Why::NoPipelineSet => "no pipeline set",
            Why::LeftOutRtResolve => "left out: CS_RaytracingResolve without BVH",
            Why::LeftOutActivateRays => "left out: ray activation without BVH",
            Why::SkipList => "left out: VICTORY_SKIP_PIPELINES",
            Why::BuilderOff => "BVH builder stage, builder off",
            Why::Untranslated => "a shader does not translate",
            Why::HostRefused => "host refused the pipeline",
            Why::NotMadeYet => "not made yet (past the wait budget)",
            Why::WrongKind => "pipeline of another kind",
            Why::PrepareFailed => "prepare failed with a host pipeline (bind, index buffer)",
            Why::RectsLost => "rectangles not expanded",
            Why::MeshOff => "mesh draws off (VICTORY_MESH_TEST)",
            Why::IndirectArgs => "indirect arguments/count not in a title buffer",
            Why::NoHostSignature => "no host signature",
            Why::SignatureArguments => "signature of more than one argument",
            Why::NotBounded => "indirect arguments not clamped",
            Why::SignatureUnknown => "command signature not read",
            Why::MeshIndirectX => "indirect DispatchMeshX",
            Why::DispatchGraphics => "dispatch with a graphics pipeline",
        }
    }

    /// Whether the drop is in the frame line's figures at all.
    fn counted(self) -> bool {
        !matches!(
            self,
            Why::SignatureUnknown | Why::MeshIndirectX | Why::DispatchGraphics
        )
    }

    /// Whether the pipeline will never draw in this launch: nothing makes it
    /// later. (Prepare failures and budget waits can pass.)
    fn permanent(self) -> bool {
        !matches!(
            self,
            Why::NotMadeYet | Why::PrepareFailed | Why::IndirectArgs | Why::NotBounded
        )
    }
}

/// The command dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub(crate) enum Cmd {
    Draw,
    Indexed,
    Mesh,
    Dispatch,
    IndirectDraw,
    IndirectIndexed,
    IndirectDispatch,
    IndirectMesh,
    IndirectOther,
}

impl Cmd {
    /// An `ExecuteIndirect` record of PC kind `kind`.
    pub(crate) fn indirect(kind: u32) -> Cmd {
        match kind {
            0 => Cmd::IndirectDraw,
            1 => Cmd::IndirectIndexed,
            2 | 105 => Cmd::IndirectDispatch,
            10 => Cmd::IndirectMesh,
            _ => Cmd::IndirectOther,
        }
    }

    fn indirect_kind(self) -> bool {
        matches!(
            self,
            Cmd::IndirectDraw
                | Cmd::IndirectIndexed
                | Cmd::IndirectDispatch
                | Cmd::IndirectMesh
                | Cmd::IndirectOther
        )
    }

    fn text(self) -> &'static str {
        match self {
            Cmd::Draw => "draw",
            Cmd::Indexed => "indexed draw",
            Cmd::Mesh => "mesh dispatch",
            Cmd::Dispatch => "dispatch",
            Cmd::IndirectDraw => "indirect draw",
            Cmd::IndirectIndexed => "indirect indexed draw",
            Cmd::IndirectDispatch => "indirect dispatch",
            Cmd::IndirectMesh => "indirect mesh dispatch",
            Cmd::IndirectOther => "indirect (unread signature)",
        }
    }
}

/// Which figure of the frame line a drop is in: 0 `d`, 1 `i`, 2 neither.
fn figure(cmd: Cmd, why: Why) -> usize {
    if !why.counted() {
        2
    } else if cmd.indirect_kind() {
        1
    } else {
        0
    }
}

/// What the pipeline module knows of a pipeline's host pipeline.
pub(crate) enum Made {
    NoPipeline,
    LeftOut(&'static str),
    NotYet,
    Failed { untranslated: bool },
    Ready,
}

/// The reason for a drop: the site's own, else from the host pipeline's
/// state (one that is there failed in preparation).
fn class(hint: Option<Why>, made: impl FnOnce() -> Made) -> Why {
    if let Some(why) = hint {
        return why;
    }
    match made() {
        Made::NoPipeline => Why::NoPipelineSet,
        Made::LeftOut(text) if text.contains("ray-tracing hits") => Why::LeftOutRtResolve,
        Made::LeftOut(text) if text.contains("ray activation") => Why::LeftOutActivateRays,
        Made::LeftOut(_) => Why::SkipList,
        Made::NotYet => Why::NotMadeYet,
        Made::Failed { untranslated: true } => Why::Untranslated,
        Made::Failed {
            untranslated: false,
        } => Why::HostRefused,
        Made::Ready => Why::PrepareFailed,
    }
}

/// A program's name in its container (`CS_Name_0123abcd_Wrapped`), if the
/// container has one.
pub(crate) fn program_name(container: &[u8]) -> Option<&str> {
    const END: &[u8] = b"_Wrapped";
    let at = container.windows(END.len()).position(|w| w == END)?;
    let name_char = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let start = container[..at]
        .iter()
        .rposition(|b| !name_char(b))
        .map_or(0, |i| i + 1);
    let name = std::str::from_utf8(&container[start..at + END.len()]).ok()?;
    (name.len() > END.len()).then_some(name)
}

pub(crate) fn on() -> bool {
    static ON: crate::flip::Pair = crate::flip::Pair::new("VICTORY_DROP_WHY");
    ON.get() == Some("1")
}

/// Drops since the last line, per reason and figure.
static COUNTS: [[AtomicU64; 3]; WHYS] = [const { [const { AtomicU64::new(0) }; 3] }; WHYS];

struct Entry {
    /// Stages, hashes and names.
    what: String,
    /// Keeps the pipeline's record alive, so that its address (the key) is
    /// not another's while the entry is here.
    _alive: Option<Arc<dyn std::any::Any + Send + Sync>>,
    since_frame: u64,
    /// Since the last line, and in all.
    now: u64,
    all: u64,
}

type Key = (usize, Why, Cmd);
static PIPELINES: Mutex<Option<HashMap<Key, Entry>>> = Mutex::new(None);

/// A draw or dispatch of the title's pipeline `pipeline` (0: not known) was
/// not run; `hint` is the site's reason if it knows one.
#[cfg(windows)]
pub(crate) fn note(pipeline: usize, cmd: Cmd, hint: Option<Why>) {
    if !on() {
        return;
    }
    let this = pipeline as crate::object::This;
    let why = class(hint, || crate::pipeline::drop_state(this));
    COUNTS[why as usize][figure(cmd, why)].fetch_add(1, Ordering::Relaxed);
    let id = crate::pipeline::drop_id(this);
    let mut all = PIPELINES.lock().unwrap_or_else(|e| e.into_inner());
    let entry = all
        .get_or_insert_with(HashMap::new)
        .entry((id, why, cmd))
        .or_insert_with(|| {
            let (what, alive) = crate::pipeline::drop_describe(this);
            Entry {
                what,
                _alive: alive,
                since_frame: crate::frame::current(),
                now: 0,
                all: 0,
            }
        });
    entry.now += 1;
    entry.all += 1;
}

/// The reason table: (reason, per figure) with drops, most first.
fn table(counts: &[[u64; 3]; WHYS]) -> Vec<(Why, [u64; 3])> {
    const ALL: [Why; WHYS] = [
        Why::NoPipelineSet,
        Why::LeftOutRtResolve,
        Why::LeftOutActivateRays,
        Why::SkipList,
        Why::BuilderOff,
        Why::Untranslated,
        Why::HostRefused,
        Why::NotMadeYet,
        Why::WrongKind,
        Why::PrepareFailed,
        Why::RectsLost,
        Why::MeshOff,
        Why::IndirectArgs,
        Why::NoHostSignature,
        Why::SignatureArguments,
        Why::NotBounded,
        Why::SignatureUnknown,
        Why::MeshIndirectX,
        Why::DispatchGraphics,
    ];
    let mut rows: Vec<(Why, [u64; 3])> = ALL
        .iter()
        .map(|&w| (w, counts[w as usize]))
        .filter(|(_, c)| c.iter().any(|&n| n > 0))
        .collect();
    rows.sort_by_key(|(w, c)| (std::cmp::Reverse(c.iter().sum::<u64>()), *w as u8));
    rows
}

/// The `n` keys that dropped the most since the last line, most first.
fn top<K: Copy + Ord>(now: impl Iterator<Item = (K, u64)>, n: usize) -> Vec<(K, u64)> {
    let mut v: Vec<(K, u64)> = now.filter(|&(_, c)| c > 0).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v.truncate(n);
    v
}

/// The lines, once a second; `frames` the frames since the last.
pub(crate) fn line(frames: f64) {
    if !on() {
        return;
    }
    let frames = frames.max(1.0);
    let counts = COUNTS
        .each_ref()
        .map(|c| c.each_ref().map(|n| n.swap(0, Ordering::Relaxed)));
    let mut all = PIPELINES.lock().unwrap_or_else(|e| e.into_inner());
    let map = all.get_or_insert_with(HashMap::new);
    // Distinct pipelines per reason in this second.
    let mut distinct = [0u32; WHYS];
    for ((_, why, _), e) in map.iter() {
        if e.now > 0 {
            distinct[*why as usize] += 1;
        }
    }
    let rows: Vec<String> = table(&counts)
        .iter()
        .map(|(w, c)| {
            let mut parts = Vec::new();
            for (i, name) in ["d", "i", "in neither"].iter().enumerate() {
                if c[i] > 0 {
                    parts.push(format!("{name} {:.1}", c[i] as f64 / frames));
                }
            }
            format!(
                "{} [{}]: {} ({} pipelines)",
                w.text(),
                if w.permanent() {
                    "permanent"
                } else {
                    "may pass"
                },
                parts.join(", "),
                distinct[*w as usize]
            )
        })
        .collect();
    let totals: [u64; 3] = [0, 1, 2].map(|i| counts.iter().map(|c| c[i]).sum());
    tracing::info!(
        "drops by reason, draws and dispatches per frame (VICTORY_DROP_WHY=1; d: the frame line's dropped, i: its indirect): \
         d {:.1}, i {:.1}, in neither {:.1}; {}",
        totals[0] as f64 / frames,
        totals[1] as f64 / frames,
        totals[2] as f64 / frames,
        if rows.is_empty() {
            "none".to_owned()
        } else {
            rows.join("; ")
        }
    );
    let now_frame = crate::frame::current();
    let lines: Vec<String> = top(map.iter().map(|(key, e)| (key, e.now)), 8)
        .into_iter()
        .map(|(key, n)| {
            let e = &map[key];
            format!(
                "{:.1}/frame {} [{}] {} since frame {} ({} frames, {} in all): {}",
                n as f64 / frames,
                key.2.text(),
                key.1.text(),
                ["in d", "in i", "in neither"][figure(key.2, key.1)],
                e.since_frame,
                now_frame.saturating_sub(e.since_frame),
                e.all,
                e.what
            )
        })
        .collect();
    if !lines.is_empty() {
        tracing::info!(
            "drops by pipeline, the 8 most this second (VICTORY_DROP_WHY=1; draws or dispatches per frame): {}",
            lines.join(" | ")
        );
    }
    for e in map.values_mut() {
        e.now = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_site_reason_wins_over_the_pipeline_state() {
        assert_eq!(
            class(Some(Why::BuilderOff), || Made::Ready),
            Why::BuilderOff
        );
        assert_eq!(class(None, || Made::Ready), Why::PrepareFailed);
        assert_eq!(class(None, || Made::NoPipeline), Why::NoPipelineSet);
        assert_eq!(class(None, || Made::NotYet), Why::NotMadeYet);
        assert_eq!(
            class(None, || Made::Failed { untranslated: true }),
            Why::Untranslated
        );
        assert_eq!(
            class(None, || Made::Failed {
                untranslated: false
            }),
            Why::HostRefused
        );
    }

    #[test]
    fn left_out_pipelines_are_told_apart_by_their_text() {
        let of = |t: &'static str| class(None, || Made::LeftOut(t));
        assert_eq!(
            of("shades ray-tracing hits without BVH, left out"),
            Why::LeftOutRtResolve
        );
        assert_eq!(
            of("ray activation shader without BVH, left out"),
            Why::LeftOutActivateRays
        );
        assert_eq!(of("skipped by VICTORY_SKIP_PIPELINES"), Why::SkipList);
    }

    #[test]
    fn drops_go_to_the_figure_the_frame_line_counts_them_in() {
        assert_eq!(figure(Cmd::Dispatch, Why::BuilderOff), 0);
        assert_eq!(figure(Cmd::Indexed, Why::PrepareFailed), 0);
        assert_eq!(figure(Cmd::IndirectDispatch, Why::LeftOutRtResolve), 1);
        assert_eq!(figure(Cmd::indirect(105), Why::NotBounded), 1);
        assert_eq!(figure(Cmd::IndirectOther, Why::SignatureUnknown), 2);
        assert_eq!(figure(Cmd::Mesh, Why::MeshIndirectX), 2);
        assert_eq!(figure(Cmd::Dispatch, Why::DispatchGraphics), 2);
    }

    #[test]
    fn program_names_are_read_from_the_container() {
        assert_eq!(
            program_name(b"\x00\x01CS_RaytracingResolve_0a1b2c3d_Wrapped\x00more"),
            Some("CS_RaytracingResolve_0a1b2c3d_Wrapped")
        );
        assert_eq!(
            program_name(b"VS_Blit_0011aabb_Wrapped"),
            Some("VS_Blit_0011aabb_Wrapped")
        );
        assert_eq!(program_name(b"\x00_Wrapped"), None);
        assert_eq!(program_name(b"no name here"), None);
    }

    #[test]
    fn the_table_and_the_top_list_go_most_first() {
        let mut counts = [[0u64; 3]; WHYS];
        counts[Why::BuilderOff as usize] = [300, 0, 0];
        counts[Why::LeftOutRtResolve as usize] = [0, 900, 0];
        counts[Why::PrepareFailed as usize] = [20, 40, 0];
        let rows = table(&counts);
        assert_eq!(
            rows.iter().map(|r| r.0).collect::<Vec<_>>(),
            [Why::LeftOutRtResolve, Why::BuilderOff, Why::PrepareFailed]
        );
        let picked = top([(1u32, 5u64), (2, 0), (3, 9), (4, 5)].into_iter(), 2);
        assert_eq!(picked, [(3, 9), (1, 5)]);
    }
}
