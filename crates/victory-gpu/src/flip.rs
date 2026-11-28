//! Arms compared in one launch: every second of frames is one window, logged as
//! `flip <bits> <skip> ...`. A switch takes part when its value is a pair,
//! `VICTORY_X="250|20"`: the first value under its factor's arm 0, the second under arm 1
//! ([`Pair`]). `VICTORY_X="250|20@k"` (k 0 to 6) puts it on factor k; without `@k` it is on
//! factor 0.
//!
//! Seven factors in a resolution-III design on three base clocks: clock j (0 to 2) changes
//! every `VICTORY_FLIP * 2^j` windows in the order ABBA; factor k's arm is the parity of the
//! clocks picked by mask k (1, 2, 4, 3, 5, 6, 7: factors 0-2 are the clocks themselves, as the
//! full four-factor design had them; factors 3-6 their sums). Over `16 * VICTORY_FLIP` windows
//! each factor has as many windows at either arm, and each two factors every combination alike,
//! so every main effect is read clear of the others' main effects (two-factor interactions alias
//! onto them: a resolution-III design). `<bits>` is a decimal number whose bit k is factor k's
//! arm (bit 0 always shown, other bits only for factors a pair uses); with factor 0 alone it is
//! 0 or 1, as before. A window right after any factor in use changed is marked (`skip` 1), and
//! so is the first. Parse with `flip (\d+) (\d) ms`. Off without `VICTORY_FLIP`.
// shortcut: an arm changes between two presented frames, with work of the old arm still in
// flight; what a switch leaves behind (a queue, a cache) reaches the other arm's first windows.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// Factors a pair can be on.
const FACTORS: u32 = 7;
/// Base clocks.
const CLOCKS: u32 = 3;
/// Factor k's arm: the parity of the clocks in `MASKS[k]`.
const MASKS: [u32; FACTORS as usize] = [1, 2, 4, 3, 5, 6, 7];

/// Windows seen, and the arm of each factor in force (bit k: factor k).
static WINDOWS: AtomicU32 = AtomicU32::new(0);
static ARM: AtomicU32 = AtomicU32::new(0);
/// Factors some pair is on (bit k), besides factor 0 which is always shown.
static USED: AtomicU32 = AtomicU32::new(1);

/// Windows per block of factor 0; 0: no comparison.
fn every() -> u32 {
    static EVERY: OnceLock<u32> = OnceLock::new();
    *EVERY.get_or_init(|| {
        std::env::var("VICTORY_FLIP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    })
}

/// The arms of window `window`: clock j in blocks of `every * 2^j`, ABBA;
/// factor k the parity of the clocks of `MASKS[k]`.
fn arm(window: u32, every: u32) -> u32 {
    let clocks = (0..CLOCKS).fold(0, |bits, j| {
        let block = window / (every << j);
        bits | (u32::from(matches!(block % 4, 1 | 2)) << j)
    });
    (0..FACTORS).fold(0, |bits, k| bits | ((clocks & MASKS[k as usize]).count_ones() & 1) << k)
}

/// The end of a window; `line` gives its numbers.
pub(crate) fn window(line: impl FnOnce() -> String) {
    let every = every();
    if every == 0 {
        return;
    }
    let n = WINDOWS.fetch_add(1, Relaxed);
    let used = USED.load(Relaxed);
    let skip = n == 0 || (arm(n, every) ^ arm(n - 1, every)) & used != 0;
    tracing::info!(
        "flip {} {} {}",
        arm(n, every) & used,
        u32::from(skip),
        line()
    );
    ARM.store(arm(n + 1, every), Relaxed);
}

/// A pair's two values and its factor, from `a|b` or `a|b@k`; one value
/// stands for both arms.
fn parse(v: &str) -> ([String; 2], u32) {
    let Some((a, b)) = v.split_once('|') else {
        return ([v.to_owned(), v.to_owned()], 0);
    };
    let (b, factor) = match b.rsplit_once('@') {
        Some((b, k)) if k.parse::<u32>().is_ok_and(|k| k < FACTORS) => (b, k.parse().unwrap_or(0)),
        _ => (b, 0),
    };
    ([a.to_owned(), b.to_owned()], factor)
}

/// An environment variable that may hold a pair of values.
pub(crate) struct Pair {
    name: &'static str,
    values: OnceLock<Option<([String; 2], u32)>>,
}

impl Pair {
    pub(crate) const fn new(name: &'static str) -> Self {
        Pair {
            name,
            values: OnceLock::new(),
        }
    }

    fn values(&self) -> Option<&([String; 2], u32)> {
        self.values
            .get_or_init(|| {
                let v = std::env::var(self.name).ok()?;
                let (values, factor) = parse(&v);
                if v.contains('|') && every() != 0 {
                    USED.fetch_or(1 << factor, Relaxed);
                    tracing::info!(
                        "flip pair {}: {:?} under arm 0, {:?} under arm 1, factor {factor}",
                        self.name,
                        values[0],
                        values[1]
                    );
                }
                Some((values, factor))
            })
            .as_ref()
    }

    /// The value now in force.
    pub(crate) fn get(&self) -> Option<&str> {
        self.values()
            .map(|(v, factor)| v[(ARM.load(Relaxed) >> factor) as usize & 1].as_str())
    }

    /// Whether the value of either arm passes `test`: for what must be set
    /// up at the start if an arm will want it.
    pub(crate) fn either(&self, test: impl Fn(&str) -> bool) -> bool {
        self.values()
            .is_some_and(|(v, _)| v.iter().any(|s| test(s)))
    }
}

#[cfg(test)]
mod tests {
    use super::{CLOCKS, FACTORS, arm, parse};

    #[test]
    fn arms_run_abba() {
        let arms: Vec<u32> = (0..10).map(|w| arm(w, 2) & 1).collect();
        assert_eq!(arms, [0, 0, 1, 1, 1, 1, 0, 0, 0, 0]);
    }

    /// Over one whole cycle (`4 * every * 2^(CLOCKS-1)` windows): each factor
    /// has half the windows at either arm, and each two factors every
    /// combination of arms in a quarter of them.
    #[test]
    fn factors_and_pairs_are_balanced() {
        for every in [1, 2, 5] {
            let cycle = 4 * every << (CLOCKS - 1);
            let arms: Vec<u32> = (0..cycle).map(|w| arm(w, every)).collect();
            for k in 0..FACTORS {
                let on = arms.iter().filter(|&&a| a >> k & 1 == 1).count() as u32;
                assert_eq!(on * 2, cycle, "every {every}, factor {k}");
                for l in k + 1..FACTORS {
                    for combo in 0..4 {
                        let n = arms.iter().filter(|&&a| (a >> k & 1) | (a >> l & 1) << 1 == combo).count() as u32;
                        assert_eq!(n * 4, cycle, "every {every}, factors {k} and {l}, arms {combo:02b}");
                    }
                }
            }
        }
    }

    /// Factors 0-2 are the base clocks: arms as the full design gave them.
    #[test]
    fn the_first_three_are_the_clocks() {
        for every in [1, 3] {
            for w in 0..64 {
                for k in 0..CLOCKS {
                    let block = w / (every << k);
                    assert_eq!(arm(w, every) >> k & 1, u32::from(matches!(block % 4, 1 | 2)));
                }
            }
        }
    }

    #[test]
    fn a_pair_names_its_factor() {
        assert_eq!(parse("250|20"), (["250".into(), "20".into()], 0));
        assert_eq!(parse("0|1@2"), (["0".into(), "1".into()], 2));
        assert_eq!(parse("0|1@6"), (["0".into(), "1".into()], 6));
        assert_eq!(parse("|indirect@3"), (["".into(), "indirect".into()], 3));
        assert_eq!(parse("0|1@7"), (["0".into(), "1@7".into()], 0));
        assert_eq!(parse("1"), (["1".into(), "1".into()], 0));
    }
}
