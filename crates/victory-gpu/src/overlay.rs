//! (Neptune) A performance overlay: a small rounded, translucent panel (per-pixel alpha through
//! `UpdateLayeredWindow`) in a click-through, topmost tool window at the game window's client-area
//! top-left, on a thread of its own, refreshed twice a second. F10 shows and hides it while one of
//! this process's windows is in front. Not for exclusive fullscreen (the swap chain is windowed,
//! flip model, so a topmost window above it is composed as usual).
//!
//! Ported from the Neptune forks (neptunevi/main b900c6467, the same file in curry/main and
//! dudegio/main; GPL-3.0-or-later): their window, thread and text drawing. Here: off by default,
//! `VICTORY_OVERLAY=1` turns it on (read once, when the swap chain is made: it starts a thread and
//! a window); no F12 screenshot; the rows are this tree's stage figures instead of machine load.
//!
//! What it costs the frame path: nothing is measured for it. The figures are the ones the
//! one-second meter and the per-second lines compute already, stored here as they are computed
//! ([`set_frame`], [`put`]); the window's thread reads them. On the presenting thread that is
//! the meter's three numbers once a second and the worst gap between two presents, from the
//! clock reading the meter makes for every frame anyway.
//!
//! (Whiplash) Under the rows, a graph of the last [`GRAPH`] frame times: a line joining each
//! frame to the one before, a dotted line at their median, frames over twice the median in red
//! with a mark at the top, and the worst of them in ms; rows for the 1% low of the last ~10 s
//! and, with frame generation, the frames shown per second. The drawing ideas (one column a
//! frame joined to the one before, dotted guides, colour by how slow) are from Trex/Whiplash
//! 4146b70 (Trexies, GPL-3.0-or-later, its F2 panel's frame-time graph); the scale, median line,
//! marks and the ring that feeds it are this tree's. On the presenting thread it costs one
//! atomic store a frame ([`frame_gap`]), the gap taken from the meter's clock reading.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Once;

use windows::Win32::Graphics::Dxgi::{
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3,
};
use windows_sys::Win32::Foundation::{HWND, POINT, RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::pixels::Bitmap;

/// Frames per second and ms per frame, times 100, from the present path's one-second meter.
static FPS_X100: AtomicU64 = AtomicU64::new(0);
static MS_X100: AtomicU64 = AtomicU64::new(0);
static VISIBLE: AtomicBool = AtomicBool::new(true);

const VK_F10: i32 = 0x79;
const REFRESH: usize = 1;
const KEYS: usize = 2;

/// What the panel shows.
#[derive(Clone, Default)]
pub(crate) struct Stats {
    fps: f64,
    ms: f64,
    draws: f64,
    /// [`put`]'s figures (NaN: not known).
    figures: [f64; FIGURES],
    /// This process's working set, in GB.
    ram: f64,
    /// Video memory used and budget, in GB.
    vram: Option<(f64, f64)>,
    /// Frames frame generation showed per second (NaN: it is off).
    shown: f64,
    /// The recent frame times.
    times: Option<Times>,
}

/// Frame gaps kept: about ten seconds at up to 100 frames a second.
const RING: usize = 1024;
/// Each frame's gap in µs (low half) under its number from 1 (high half; 0: empty), so one
/// store writes both and the reader orders them.
static GAP_RING: [AtomicU64; RING] = [const { AtomicU64::new(0) }; RING];

/// The presenting thread, once a frame: the `n`-th frame (from 1) was presented `us` after the
/// one before it. One atomic store.
pub(crate) fn frame_gap(n: u32, us: u32) {
    GAP_RING[n as usize % RING].store(u64::from(n) << 32 | u64::from(us), Ordering::Relaxed);
}

/// The ring's frame gaps in µs, oldest first.
fn gaps() -> Vec<u32> {
    ordered(GAP_RING.iter().map(|g| g.load(Ordering::Relaxed)).collect())
}

fn ordered(mut held: Vec<u64>) -> Vec<u32> {
    held.retain(|v| v >> 32 != 0);
    held.sort_unstable_by_key(|v| v >> 32);
    held.into_iter().map(|v| v as u32).collect()
}

/// Frames in the graph.
const GRAPH: usize = 240;
/// The 1% low is of the frames of the last this many seconds.
const LOW_SECONDS: f64 = 10.0;

/// What the graph and its rows show, in ms.
#[derive(Clone, Default, Debug, PartialEq)]
struct Times {
    /// The last [`GRAPH`] frame times, oldest first.
    recent: Vec<f32>,
    median: f32,
    worst: f32,
    /// Frames per second at the 99th percentile frame time of the last [`LOW_SECONDS`].
    low: f32,
}

/// The value at quantile `q` (0..=1) of `sorted` (nearest rank).
fn quantile(sorted: &[f32], q: f64) -> f32 {
    let rank = ((q * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
    sorted[rank - 1]
}

/// The figures for gaps `us` (oldest first); none for fewer than 2 frames.
fn times(us: &[u32]) -> Option<Times> {
    if us.len() < 2 {
        return None;
    }
    let ms = |g: &u32| *g as f32 / 1000.0;
    let recent: Vec<f32> = us[us.len().saturating_sub(GRAPH)..].iter().map(ms).collect();
    let mut sorted = recent.clone();
    sorted.sort_unstable_by(f32::total_cmp);
    // The newest frames back to ten seconds.
    let mut total = 0.0;
    let mut last: Vec<f32> = us
        .iter()
        .rev()
        .take_while(|g| {
            let more = total < LOW_SECONDS * 1e6;
            total += f64::from(**g);
            more
        })
        .map(ms)
        .collect();
    last.sort_unstable_by(f32::total_cmp);
    Some(Times {
        median: quantile(&sorted, 0.5),
        worst: sorted[sorted.len() - 1],
        low: 1000.0 / quantile(&last, 0.99).max(1e-3),
        recent,
    })
}

/// The graph's scale: the top is three times the median, so twice the median is in view.
fn graph_top(median: f32) -> f32 {
    (3.0 * median).max(1.0)
}

/// The graph's row (0 = top) for a frame time, in a graph `h` rows high.
fn graph_row(ms: f32, top: f32, h: usize) -> usize {
    let v = (ms / top).clamp(0.0, 1.0);
    (h - 1) - (v * (h - 1) as f32).round() as usize
}

/// Each frame's column: the rows the line covers (top, bottom; joined to the frame before) and
/// whether it is over twice the median.
fn graph_columns(t: &Times, h: usize) -> Vec<(usize, usize, bool)> {
    let top = graph_top(t.median);
    let mut before = None;
    t.recent
        .iter()
        .map(|&ms| {
            let row = graph_row(ms, top, h);
            let was = before.replace(row).unwrap_or(row);
            (row.min(was), row.max(was), ms > 2.0 * t.median)
        })
        .collect()
}

/// Draws per frame, times 100.
static DRAWS_X100: AtomicU64 = AtomicU64::new(0);

/// Called once a second by the present path's meter: its frame rate, ms per frame and draws per
/// frame, and the longest time between two presents in that second.
pub(crate) fn set_frame(fps: f64, ms: f64, draws: f64, worst_ms: f64) {
    FPS_X100.store((fps * 100.0) as u64, Ordering::Relaxed);
    MS_X100.store((ms * 100.0) as u64, Ordering::Relaxed);
    DRAWS_X100.store((draws * 100.0) as u64, Ordering::Relaxed);
    put(WORST, worst_ms);
}

/// The figures besides the meter's, each stored where a per-second line computes it (ms per
/// frame unless named otherwise).
pub(crate) const WORST: usize = 0;
pub(crate) const PREPARING: usize = 1;
pub(crate) const COPIES: usize = 2;
/// MB per frame.
pub(crate) const COPIES_MB: usize = 3;
pub(crate) const ON_GPU: usize = 4;
pub(crate) const COPY_BACK: usize = 5;
/// The submitting thread: ask + deferred + card_before + exec of the perf breakdown line.
pub(crate) const SUBMIT: usize = 6;
/// The translating threads' processor time, summed (the threads line's `translate` group).
pub(crate) const TRANSLATE: usize = 7;
/// The title's own fence waits (`VICTORY_NATIVE_COUNTS=1` only).
pub(crate) const FENCE: usize = 8;
/// Waits for new card memory to be mapped, and the longest of them in the last second.
pub(crate) const CARD_WAIT: usize = 9;
pub(crate) const CARD_WAIT_MOST: usize = 10;
const FIGURES: usize = 11;
static FIGURE_BITS: [AtomicU64; FIGURES] = [const { AtomicU64::new(0x7ff8_0000_0000_0000) }; FIGURES];

/// Stores figure `which` (one of the constants above).
pub(crate) fn put(which: usize, value: f64) {
    if let Some(f) = FIGURE_BITS.get(which) {
        f.store(value.to_bits(), Ordering::Relaxed);
    }
}

fn figures() -> [f64; FIGURES] {
    std::array::from_fn(|i| f64::from_bits(FIGURE_BITS[i].load(Ordering::Relaxed)))
}

fn frame_figures() -> (f64, f64, f64) {
    (
        FPS_X100.load(Ordering::Relaxed) as f64 / 100.0,
        MS_X100.load(Ordering::Relaxed) as f64 / 100.0,
        DRAWS_X100.load(Ordering::Relaxed) as f64 / 100.0,
    )
}

/// Starts the overlay thread for the game window `hwnd` (the first call only).
pub(crate) fn start(hwnd: windows::Win32::Foundation::HWND, adapter: Option<IDXGIAdapter3>) {
    static ONCE: Once = Once::new();
    if !std::env::var_os("VICTORY_OVERLAY").is_some_and(|v| v == "1") {
        return;
    }
    let game = hwnd.0 as usize;
    ONCE.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("victory-overlay".into())
            .spawn(move || run(game as HWND, adapter));
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "overlay thread not started");
        }
    });
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

const GB: f64 = 1024.0 * 1024.0 * 1024.0;

fn sample(adapter: Option<&IDXGIAdapter3>) -> Stats {
    // SAFETY: a plain struct filled by the call.
    let working = unsafe {
        let mut pm = std::mem::zeroed::<PROCESS_MEMORY_COUNTERS_EX>();
        pm.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        GetProcessMemoryInfo(GetCurrentProcess(), std::ptr::from_mut(&mut pm).cast(), pm.cb);
        pm.WorkingSetSize as f64
    };
    let mut vram = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
    // SAFETY: a plain query filling our struct.
    let vram = match adapter.map(|a| unsafe { a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut vram) }) {
        Some(Ok(())) => Some((vram.CurrentUsage as f64 / GB, vram.Budget as f64 / GB)),
        _ => None,
    };
    let (fps, ms, draws) = frame_figures();
    let shown = crate::streamline::shown_per_second();
    Stats { fps, ms, draws, figures: figures(), ram: working / GB, vram, shown, times: times(&gaps()) }
}

/// DLSS as asked for at the start (`crate::streamline`), in a few words.
fn dlss() -> String {
    match crate::streamline::Asked::from_env() {
        Ok(a) if a.dlss && crate::streamline::upscaling() => {
            let mode = format!("{:?}", a.mode).to_lowercase();
            if a.framegen { format!("on, {mode}, frame gen") } else { format!("on, {mode}") }
        }
        Ok(a) if a.framegen && crate::streamline::serving() => "frame gen only".into(),
        Ok(a) if a.any() => "asked, not loaded".into(),
        _ => "off".into(),
    }
}

/// Whether a window of this process is in front.
fn ours_in_front() -> bool {
    let mut pid = 0u32;
    // SAFETY: plain queries.
    unsafe {
        let front = GetForegroundWindow();
        GetWindowThreadProcessId(front, &mut pid);
        !front.is_null() && pid == GetCurrentProcessId()
    }
}

/// The panel's gap to the window corner, and its scale, for a frame `h` pixels tall (the design is
/// made for 1080).
pub(crate) fn scale(h: usize) -> f32 {
    (h as f32 / 1080.0).clamp(0.75, 4.0)
}

pub(crate) fn margin(h: usize) -> usize {
    (8.0 * scale(h)).round() as usize
}

const FACE: &str = "Segoe UI";
const BG: [u8; 3] = [12, 13, 16];
const DIM: [u8; 3] = [140, 146, 158];
const WHITE: [u8; 3] = [240, 242, 246];
/// Font slots: big number, semibold value, regular row, small line.
const BIG: usize = 0;
const VALUE: usize = 1;
const ROW: usize = 2;
const SMALL: usize = 3;

/// GDI as a glyph rasteriser only: each run is drawn white on black into a scratch DIB, and its
/// grey level becomes the coverage the pure canvas blends in the run's colour.
struct Gdi {
    dc: HDC,
    fonts: [HFONT; 4],
    /// Ascent of each font, in pixels.
    ascent: [i32; 4],
}

impl Gdi {
    fn new(s: f32) -> Option<Gdi> {
        let face = wide(FACE);
        let make = |px: f32, weight: i32| {
            // SAFETY: a plain font creation.
            unsafe { CreateFontW(-(px * s).round() as i32, 0, 0, 0, weight, 0, 0, 0, 1, 0, 0, ANTIALIASED_QUALITY as u32, 0, face.as_ptr()) }
        };
        // SAFETY: a memory DC compatible with the screen.
        let dc = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
        let fonts = [make(34.0, 600), make(15.0, 600), make(14.0, 400), make(12.5, 400)];
        let mut g = Gdi { dc, fonts, ascent: [0; 4] };
        if dc.is_null() || fonts.iter().any(|f| f.is_null()) {
            return None; // Drop frees what exists.
        }
        for i in 0..4 {
            // SAFETY: live DC and font; a plain struct filled by the call.
            unsafe {
                SelectObject(dc, g.fonts[i]);
                let mut tm = std::mem::zeroed::<TEXTMETRICW>();
                GetTextMetricsW(dc, &mut tm);
                g.ascent[i] = tm.tmAscent;
            }
        }
        Some(g)
    }

    fn measure(&self, font: usize, text: &str) -> (i32, i32) {
        let t: Vec<u16> = text.encode_utf16().collect();
        let mut size = SIZE { cx: 0, cy: 0 };
        // SAFETY: live DC and font, a slice and its length.
        unsafe {
            SelectObject(self.dc, self.fonts[font]);
            GetTextExtentPoint32W(self.dc, t.as_ptr(), t.len() as i32, &mut size);
        }
        (size.cx, size.cy)
    }

    /// Draws `text` with its top-left at (x, y) in `rgb`.
    fn draw(&self, canvas: &mut Bitmap, font: usize, text: &str, x: i32, y: i32, rgb: [u8; 3]) {
        let t: Vec<u16> = text.encode_utf16().collect();
        let (w, h) = self.measure(font, text);
        let (w, h) = (w + 2, h);
        if w <= 2 || h <= 0 {
            return;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD { rgbBlue: 0, rgbGreen: 0, rgbRed: 0, rgbReserved: 0 }],
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: a DIB section of w x h x 4 bytes (zeroed: black) selected for the text, read after
        // GdiFlush, and freed here.
        unsafe {
            let dib = CreateDIBSection(self.dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if dib.is_null() || bits.is_null() {
                return;
            }
            let old = SelectObject(self.dc, dib);
            SelectObject(self.dc, self.fonts[font]);
            SetBkMode(self.dc, TRANSPARENT as i32);
            SetTextColor(self.dc, 0x00ff_ffff);
            TextOutW(self.dc, 0, 0, t.as_ptr(), t.len() as i32);
            GdiFlush();
            let grey = std::slice::from_raw_parts(bits.cast::<u8>(), (w * h) as usize * 4);
            for row in 0..h {
                for col in 0..w {
                    let (px, py) = (x + col, y + row);
                    if px >= 0 && py >= 0 {
                        // Green channel: grey-scale anti-aliasing leaves all three equal.
                        canvas.over(px as usize, py as usize, rgb, u32::from(grey[((row * w + col) * 4 + 1) as usize]));
                    }
                }
            }
            SelectObject(self.dc, old);
            DeleteObject(dib);
        }
    }
}

impl Drop for Gdi {
    fn drop(&mut self) {
        // SAFETY: objects this value made.
        unsafe {
            for f in self.fonts {
                if !f.is_null() {
                    DeleteObject(f);
                }
            }
            if !self.dc.is_null() {
                DeleteDC(self.dc);
            }
        }
    }
}

fn fps_colour(fps: f64) -> [u8; 3] {
    if fps >= 55.0 {
        [96, 220, 130]
    } else if fps >= 30.0 {
        [250, 204, 70]
    } else {
        [255, 98, 88]
    }
}

/// Draws the panel for a frame `frame_h` pixels tall: a premultiplied RGBA bitmap, sized to its
/// content. The overlay window and the screenshot both call this, so they look alike.
pub(crate) fn render(stats: &Stats, dlss: &str, frame_h: usize) -> Option<Bitmap> {
    let s = scale(frame_h);
    let px = |v: f32| (v * s).round() as i32;
    let g = Gdi::new(s)?;
    let (pad, gap) = (px(12.0), px(10.0));
    let f = &stats.figures;
    let ms = |v: f64| if v.is_finite() { format!("{v:.1} ms") } else { "-".into() };
    let t = stats.times.as_ref();
    let mut rows: Vec<(&str, String)> = vec![
        ("Worst frame", ms(f[WORST])),
        ("1% low (10 s)", t.map_or("-".into(), |t| format!("{:.1} fps", t.low))),
    ];
    if stats.shown.is_finite() {
        rows.push(("Shown (frame gen)", format!("{:.0} fps", stats.shown)));
    }
    rows.extend([
        ("Draws", format!("{:.0}", stats.draws)),
        ("Preparing", ms(f[PREPARING])),
        ("  copies", if f[COPIES].is_finite() { format!("{}  {:.1} MB", ms(f[COPIES]), f[COPIES_MB]) } else { "-".into() }),
        ("Submit thread", ms(f[SUBMIT])),
        ("On the GPU", ms(f[ON_GPU])),
        ("Copy-back", ms(f[COPY_BACK])),
        ("Translators", if f[TRANSLATE].is_finite() { format!("{} cpu", ms(f[TRANSLATE])) } else { "-".into() }),
        ("Fence wait", ms(f[FENCE])),
        ("Card memory", if f[CARD_WAIT].is_finite() { format!("{}  max {}", ms(f[CARD_WAIT]), ms(f[CARD_WAIT_MOST])) } else { "-".into() }),
        ("VRAM", stats.vram.map_or("-".into(), |(u, b)| format!("{u:.1} / {b:.1} GB"))),
        ("RAM", format!("{:.1} GB", stats.ram)),
        ("DLSS", dlss.to_string()),
    ]);
    let graph_text = t.map(|t| format!("Frame time  median {:.1}  worst {:.1} ms", t.median, t.worst));
    let fps_text = format!("{:.0}", stats.fps);
    let ms_text = format!("{:.1} ms", stats.ms);
    // Width: the widest line, with at least a comfortable minimum.
    let top = g.measure(BIG, &fps_text).0 + px(6.0) + g.measure(SMALL, "FPS").0 + gap * 2 + g.measure(VALUE, &ms_text).0;
    let body = rows.iter().map(|(l, v)| g.measure(ROW, l).0 + gap * 2 + g.measure(ROW, v).0);
    let caption = graph_text.as_deref().map_or(0, |c| g.measure(SMALL, c).0);
    let inner = body.chain([top, caption]).max().unwrap_or(0).max(px(190.0));
    let (w, row_h) = (inner + 2 * pad, g.measure(ROW, "Ag").1 + px(3.0));
    let big_h = g.measure(BIG, "0").1;
    let sep = px(9.0);
    let (caption_h, graph_h) = (g.measure(SMALL, "Ag").1 + px(2.0), px(48.0));
    let graph_block = if t.is_some() { sep + caption_h + graph_h } else { 0 };
    let h = pad + big_h + sep + rows.len() as i32 * row_h + graph_block + pad - px(1.0);
    let mut bm = Bitmap::new(w as usize, h as usize);
    bm.fill_round((0, 0, w as usize, h as usize), 10.0 * s, BG, 218);

    let right = |font, text: &str| w - pad - g.measure(font, text).0;
    let mut y = pad;
    // The big number with FPS beside it on the same baseline; the frame time at the right edge.
    g.draw(&mut bm, BIG, &fps_text, pad, y, fps_colour(stats.fps));
    let nx = pad + g.measure(BIG, &fps_text).0 + px(6.0);
    g.draw(&mut bm, SMALL, "FPS", nx, y + g.ascent[BIG] - g.ascent[SMALL], DIM);
    g.draw(&mut bm, VALUE, &ms_text, right(VALUE, &ms_text), y + g.ascent[BIG] - g.ascent[VALUE], WHITE);
    y += big_h + sep / 2;
    for x in pad..w - pad {
        bm.over(x as usize, y as usize, [255, 255, 255], 24);
    }
    y += sep - sep / 2;
    for (label, value) in &rows {
        g.draw(&mut bm, ROW, label, pad, y, DIM);
        g.draw(&mut bm, ROW, value, right(ROW, value), y, WHITE);
        y += row_h;
    }
    if let (Some(t), Some(text)) = (t, &graph_text) {
        y += sep;
        g.draw(&mut bm, SMALL, text, pad, y, DIM);
        y += caption_h;
        draw_graph(&mut bm, t, (pad as usize, y as usize, inner.max(1) as usize, graph_h.max(2) as usize));
    }
    Some(bm)
}

/// The frame-time graph in the box (x, y, w, h): a faint ground, a dotted line at the median,
/// one column a frame (newest at the right, joined to the frame before), red with a mark at the
/// top over twice the median.
fn draw_graph(bm: &mut Bitmap, t: &Times, (x0, y0, w, h): (usize, usize, usize, usize)) {
    const LINE: [u8; 3] = [96, 220, 130];
    const SLOW: [u8; 3] = [255, 98, 88];
    for y in 0..h {
        for x in 0..w {
            bm.over(x0 + x, y0 + y, [255, 255, 255], 10);
        }
    }
    let median = graph_row(t.median, graph_top(t.median), h);
    for x in (0..w).step_by(3) {
        bm.over(x0 + x, y0 + median, WHITE, 110);
    }
    let columns = graph_columns(t, h);
    // Columns of the graph's frames, newest at the right edge.
    let first = GRAPH.saturating_sub(columns.len());
    for (i, &(top, bottom, slow)) in columns.iter().enumerate() {
        let (a, b) = ((first + i) * w / GRAPH, ((first + i + 1) * w / GRAPH).max((first + i) * w / GRAPH + 1));
        let colour = if slow { SLOW } else { LINE };
        for x in a..b.min(w) {
            for y in top..=bottom {
                bm.over(x0 + x, y0 + y, colour, 235);
            }
            if slow {
                // The mark: a red tick at the top edge.
                for y in 0..h.min(3) {
                    bm.over(x0 + x, y0 + y, SLOW, 255);
                }
            }
        }
    }
}

/// Sets the layered window's picture and position in one go.
///
/// # Safety
/// `window` is a live layered window of this thread.
unsafe fn present(window: HWND, bm: &Bitmap, at: POINT) {
    // SAFETY: a 32-bit top-down DIB the size of the bitmap, filled with its premultiplied pixels
    // as BGRA, handed to UpdateLayeredWindow, then freed.
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let dc = CreateCompatibleDC(screen);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: bm.w as i32,
                biHeight: -(bm.h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD { rgbBlue: 0, rgbGreen: 0, rgbRed: 0, rgbReserved: 0 }],
        };
        let mut bits = std::ptr::null_mut();
        let dib = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if !dib.is_null() && !bits.is_null() {
            let dst = std::slice::from_raw_parts_mut(bits.cast::<u8>(), bm.px.len());
            for (d, s) in dst.chunks_exact_mut(4).zip(bm.px.chunks_exact(4)) {
                d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
            }
            let old = SelectObject(dc, dib);
            let size = SIZE { cx: bm.w as i32, cy: bm.h as i32 };
            let from = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
            UpdateLayeredWindow(window, screen, &at, &size, dc, &from, 0, &blend, ULW_ALPHA);
            SelectObject(dc, old);
            DeleteObject(dib);
        }
        DeleteDC(dc);
        ReleaseDC(std::ptr::null_mut(), screen);
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    // SAFETY: the standard handlers; the picture is set by `present`, not by painting.
    unsafe {
        match msg {
            WM_NCHITTEST => HTTRANSPARENT as isize,
            WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

fn run(game: HWND, adapter: Option<IDXGIAdapter3>) {
    let dlss = dlss();
    let class = wide("NeptuneOverlay");
    // SAFETY: window class and window made and used on this thread only.
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class.as_ptr(),
        };
        RegisterClassW(&wc);
        let window = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            0,
            0,
            10,
            10,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if window.is_null() {
            tracing::warn!("overlay window not created");
            return;
        }
        tracing::info!(dlss = %dlss, "overlay on (VICTORY_OVERLAY=1)");
        let mut f10 = false;
        SetTimer(window, REFRESH, 500, None);
        SetTimer(window, KEYS, 40, None);
        let refresh = || {
            let stats = sample(adapter.as_ref());
            let mut client = std::mem::zeroed::<RECT>();
            let mut origin = POINT { x: 0, y: 0 };
            let show = VISIBLE.load(Ordering::Relaxed)
                && IsWindow(game) != 0
                && IsIconic(game) == 0
                && IsWindowVisible(game) != 0
                && ours_in_front()
                && GetClientRect(game, &mut client) != 0
                && ClientToScreen(game, &mut origin) != 0;
            let Some(bm) = show.then(|| render(&stats, &dlss, client.bottom.max(1) as usize)).flatten() else {
                ShowWindow(window, SW_HIDE);
                return;
            };
            let m = margin(client.bottom.max(1) as usize) as i32;
            let at = POINT { x: origin.x + m, y: origin.y + m };
            present(window, &bm, at);
            SetWindowPos(window, HWND_TOPMOST, at.x, at.y, bm.w as i32, bm.h as i32, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        };
        refresh();
        let mut msg = std::mem::zeroed::<MSG>();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if msg.message == WM_TIMER && msg.hwnd == window {
                if msg.wParam == REFRESH {
                    refresh();
                } else {
                    // Edge-triggered: acts on the press, not the hold.
                    let down = |vk| GetAsyncKeyState(vk) < 0;
                    let d10 = down(VK_F10);
                    if ours_in_front() && d10 && !f10 {
                        VISIBLE.fetch_xor(true, Ordering::Relaxed);
                        refresh();
                    }
                    f10 = d10;
                }
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ring_is_read_in_order() {
        let at = |n: u64, us: u64| n << 32 | us;
        // Slots out of order, an empty one, and one overwritten by a newer frame.
        assert_eq!(ordered(vec![at(1027, 7), 0, at(1025, 5), at(1026, 6)]), [5, 6, 7]);
        assert_eq!(ordered(vec![0, 0]), Vec::<u32>::new());
    }

    #[test]
    fn quantiles_by_nearest_rank() {
        let v: Vec<f32> = (1..=100).map(|i| i as f32).collect();
        assert_eq!(quantile(&v, 0.5), 50.0);
        assert_eq!(quantile(&v, 0.99), 99.0);
        assert_eq!(quantile(&v, 1.0), 100.0);
        assert_eq!(quantile(&[3.0], 0.99), 3.0);
    }

    #[test]
    fn frame_time_figures() {
        assert_eq!(times(&[10_000]), None);
        // 300 frames of 10 ms and one of 50 ms: the graph keeps the last 240.
        let mut us = vec![10_000u32; 300];
        us.push(50_000);
        let t = times(&us).unwrap();
        assert_eq!(t.recent.len(), GRAPH);
        assert_eq!(t.median, 10.0);
        assert_eq!(t.worst, 50.0);
        // 301 frames in 3.05 s: all of them; the 99th percentile is 10 ms.
        assert_eq!(t.low, 100.0);
        // Four slow frames of 100 in the last seconds: the 1% low is theirs.
        let mut us = vec![10_000u32; 96];
        us.extend([100_000; 4]);
        assert_eq!(times(&us).unwrap().low, 10.0);
        // Only the last ten seconds count: a slow frame before them does not.
        let mut us = vec![500_000u32];
        us.extend(vec![10_000; 1001]);
        assert_eq!(times(&us).unwrap().low, 100.0);
    }

    #[test]
    fn the_graph_is_a_joined_line() {
        let t = Times { recent: vec![10.0, 10.0, 30.0, 10.0], median: 10.0, worst: 30.0, low: 33.0 };
        let h = 31;
        let cols = graph_columns(&t, h);
        let row = |ms| graph_row(ms, graph_top(10.0), h);
        assert_eq!(row(0.0), h - 1);
        assert_eq!(row(30.0), 0);
        assert_eq!(row(90.0), 0);
        assert_eq!(cols[0], (row(10.0), row(10.0), false));
        // The slow frame: joined down to the one before it, and marked.
        assert_eq!(cols[2], (0, row(10.0), true));
        assert_eq!(cols[3], (0, row(10.0), false));
    }
}
