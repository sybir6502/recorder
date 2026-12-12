//! Packet loss concealment helpers: the receiver fills a gap by repeating the last period
//! of the signal before it, fading out if the gap is long, and crossfades back into the
//! real signal when it resumes. Allocation-free.

/// Repetition at full level, then a linear fade to silence, seconds.
pub const HOLD_S: f64 = 0.010;
pub const FADE_S: f64 = 0.020;
/// Crossfade from the concealment back into the real signal, seconds.
pub const XFADE_S: f64 = 0.0025;
/// Period search: correlation window and lag range, seconds (66-400 Hz fundamentals, or
/// several periods of higher ones).
pub const WINDOW_S: f64 = 0.005;
pub const MIN_LAG_S: f64 = 0.0025;
pub const MAX_LAG_S: f64 = 0.015;

/// The lag (in samples) at which the last `window` samples of `x` best match the samples
/// `lag` earlier, in `min_lag..=max_lag` (normalised cross-correlation; the shortest of
/// equally good lags). `x` must hold at least `window + max_lag` samples; only its end is
/// used. Returns `min_lag` for silence.
pub fn best_period(x: &[f32], window: usize, min_lag: usize, max_lag: usize) -> usize {
    let n = x.len();
    assert!(n >= window + max_lag && min_lag >= 1 && min_lag <= max_lag);
    let a = &x[n - window..];
    let ea: f64 = a.iter().map(|&v| v as f64 * v as f64).sum();
    // Energy of the window `lag` back, updated as the lag grows by one.
    let seg = |lag: usize| &x[n - window - lag..n - lag];
    let mut eb: f64 = seg(min_lag).iter().map(|&v| v as f64 * v as f64).sum();
    let (mut best, mut best_lag) = (f64::MIN, min_lag);
    for lag in min_lag..=max_lag {
        if lag > min_lag {
            let enter = x[n - window - lag] as f64;
            let leave = x[n - lag] as f64;
            eb += enter * enter - leave * leave;
        }
        let dot: f64 = a
            .iter()
            .zip(seg(lag))
            .map(|(&p, &q)| p as f64 * q as f64)
            .sum();
        let norm = (ea * eb.max(0.0)).sqrt();
        let c = if norm > 1e-12 { dot / norm } else { 0.0 };
        // A clearly better match only, so that multiples of the period do not win by noise.
        if c > best + 1e-6 {
            best = c;
            best_lag = lag;
        }
    }
    best_lag
}

/// Level of the concealment `d` frames into a gap.
pub fn gain(d: u64, hold: u64, fade: u64) -> f32 {
    if d < hold {
        1.0
    } else {
        (1.0 - (d - hold) as f32 / fade.max(1) as f32).max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(period: f64, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| (2.0 * std::f64::consts::PI * i as f64 / period).sin() as f32)
            .collect()
    }

    #[test]
    fn finds_the_period_or_its_first_multiple_in_range() {
        // 48 kHz: window 240, lags 120-720.
        assert_eq!(best_period(&sine(300.0, 2000), 240, 120, 720), 300);
        assert_eq!(best_period(&sine(160.0, 2000), 240, 120, 720), 160);
        // 100 frames is below the range: its first multiple in it.
        assert_eq!(best_period(&sine(100.0, 2000), 240, 120, 720), 200);
    }

    #[test]
    fn silence_gives_the_shortest_lag() {
        assert_eq!(best_period(&[0.0; 1000], 240, 120, 720), 120);
    }

    #[test]
    fn gain_holds_then_fades_to_zero() {
        assert_eq!(gain(0, 480, 960), 1.0);
        assert_eq!(gain(479, 480, 960), 1.0);
        assert!((gain(960, 480, 960) - 0.5).abs() < 1e-6);
        assert_eq!(gain(1440, 480, 960), 0.0);
        assert_eq!(gain(100_000, 480, 960), 0.0);
    }
}
