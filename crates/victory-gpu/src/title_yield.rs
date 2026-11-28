//! The title's `Sleep(0)` (`VICTORY_SLEEP0`, a `crate::flip::Pair` read at
//! every call). The title yields with `Sleep(0)` in its own wait loops (its
//! fence loop, gta6.exe sub_4fb0ad0, after each timed `mwaitx`): 24,000 to
//! 48,000 calls a frame (cf-sleep), each a system call. Arms:
//! - `0`: the system's `Sleep(0)`.
//! - `1`: `SwitchToThread()` (yields only to a thread ready on this
//!   processor; no system-wide look for one of equal priority).
//! - `2`: 64 `pause`s and back, no system call (the loop's `mwaitx` already
//!   waits; what `Sleep(0)` adds is the system call).
//!
//! `Sleep(n > 0)` and `INFINITE` stay the system's. The import is bound to
//! [`sleep`] at load when `VICTORY_SLEEP0` or `VICTORY_NATIVE_COUNTS=1` is set
//! (launch time: imports are bound once); unset, the title calls the
//! system's directly. A line every second: `Sleep(0)` calls per frame and
//! their cost, by arm, and the other sleeps' count.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::split::ticks;

static ARM: crate::flip::Pair = crate::flip::Pair::new("VICTORY_SLEEP0");

/// By arm: calls, ticks inside; then other sleeps' calls.
static COUNTS: [[AtomicU64; 2]; 3] = [const { [const { AtomicU64::new(0) }; 2] }; 3];
static OTHER: AtomicU64 = AtomicU64::new(0);

/// The title's import `name` from the host, or ours in its place.
pub fn import(name: &str, address: usize) -> usize {
    if name != "Sleep"
        || (std::env::var_os("VICTORY_SLEEP0").is_none()
            && std::env::var_os("VICTORY_NATIVE_COUNTS").is_none_or(|v| v != "1"))
    {
        return address;
    }
    start();
    sleep as *const () as usize
}

fn arm() -> usize {
    match ARM.get() {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// The title's `Sleep`: not alertable, as the system's.
unsafe extern "system" fn sleep(ms: u32) {
    use windows_sys::Win32::System::Threading::{Sleep, SwitchToThread};
    if ms != 0 {
        OTHER.fetch_add(1, Relaxed);
        // SAFETY: the title's wait as it asked for it.
        unsafe { Sleep(ms) };
        return;
    }
    let arm = arm();
    let at = ticks();
    match arm {
        // SAFETY: plain calls.
        1 => unsafe {
            SwitchToThread();
        },
        2 => {
            for _ in 0..64 {
                std::hint::spin_loop();
            }
        }
        // SAFETY: as asked.
        _ => unsafe { Sleep(0) },
    }
    COUNTS[arm][0].fetch_add(1, Relaxed);
    COUNTS[arm][1].fetch_add(ticks().wrapping_sub(at), Relaxed);
}

fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("victory-yields".into())
            .spawn(report);
    });
}

fn report() {
    let (mut frames, mut at, mut at_ticks) = (crate::queue::presented(), Instant::now(), ticks());
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let (now, now_at, now_ticks) = (crate::queue::presented(), Instant::now(), ticks());
        let n = now.saturating_sub(frames);
        let per_us = now_ticks.wrapping_sub(at_ticks) as f64 / ((now_at - at).as_secs_f64() * 1e6);
        (frames, at, at_ticks) = (now, now_at, now_ticks);
        let c: [[u64; 2]; 3] =
            std::array::from_fn(|a| std::array::from_fn(|i| COUNTS[a][i].swap(0, Relaxed)));
        let other = OTHER.swap(0, Relaxed);
        if n == 0 {
            continue;
        }
        let f = n as f64;
        use std::fmt::Write;
        let mut text = String::new();
        for (a, name) in ["system Sleep(0)", "SwitchToThread", "pause x64"]
            .iter()
            .enumerate()
        {
            if c[a][0] == 0 {
                continue;
            }
            let _ = write!(
                text,
                " | {name}: {:.0} calls, {:.2} ms, {:.2} us a call",
                c[a][0] as f64 / f,
                c[a][1] as f64 / per_us / 1e3 / f,
                c[a][1] as f64 / per_us / c[a][0] as f64
            );
        }
        tracing::info!(
            "title Sleep(0) per frame (VICTORY_SLEEP0: 0 system, 1 SwitchToThread, 2 pause x64){text} | other sleeps {:.1} calls",
            other as f64 / f
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_zero_is_counted_and_returns_at_once() {
        let before = COUNTS[0][0].load(Relaxed);
        let at = Instant::now();
        for _ in 0..100 {
            // SAFETY: our own function, as the title calls it.
            unsafe { sleep(0) };
        }
        assert!(at.elapsed() < Duration::from_millis(100));
        assert!(COUNTS[0][0].load(Relaxed) >= before + 100);
        // SAFETY: as above.
        unsafe { sleep(1) };
        assert!(OTHER.load(Relaxed) >= 1);
    }
}
