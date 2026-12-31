use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Instant;

pub const HOVER_IN: f32 = 0.12;
pub const HOVER_OUT: f32 = 0.16;
pub const TAB_RAIL: f32 = 0.30;
pub const OVERLAY: f32 = 0.16;
pub const STARTUP: f32 = 0.22;
pub const FOCUS: f32 = 0.16;
pub const SIGNAL_DRAW: f32 = 0.40;
pub const SIGNAL_HOLD: f32 = 2.0;
pub const SIGNAL_SETTLE: f32 = 0.30;
/// how long the grid size shows after a resize
pub const SIZE_READOUT: f32 = 1.0;
pub const RUNNING_PULSE: f32 = 1.2;
pub const BELL: f32 = 0.60;
/// the once-ever welcome: the badge settles in, winks, then dissolves while
/// the key hints stay until the first keystroke
pub const WELCOME_IN: f32 = 0.25;
pub const WELCOME_WINK_AT: f32 = 0.60;
pub const WELCOME_WINK: f32 = 0.16;
pub const WELCOME_DISSOLVE_AT: f32 = 1.50;
pub const WELCOME_DISSOLVE: f32 = 0.40;
pub const WELCOME_HINTS_AT: f32 = 0.35;
pub const WELCOME_OUT: f32 = 0.20;

static REDUCED: AtomicBool = AtomicBool::new(false);

/// the os asked for less motion: positional animation jumps to its end, fades stay
pub fn set_reduced(on: bool) {
    REDUCED.store(on, Ordering::Relaxed);
}

pub fn reduced() -> bool {
    REDUCED.load(Ordering::Relaxed)
}

static BLINK_MS: AtomicU32 = AtomicU32::new(1060);

/// the os caret blink cycle (on plus off) in ms; 0 means the user turned
/// blinking off
pub fn set_blink_cycle(ms: u32) {
    BLINK_MS.store(ms, Ordering::Relaxed);
}

// the platform's own default for how long a caret keeps blinking after the
// last keystroke: 5 s on windows, gtk's 10 s elsewhere
static BLINK_TIMEOUT_MS: AtomicU32 = AtomicU32::new(if cfg!(windows) { 5000 } else { 10_000 });

/// how long the caret keeps blinking after a keystroke or focus, in ms; 0
/// means it never settles
pub fn set_blink_timeout(ms: u32) {
    BLINK_TIMEOUT_MS.store(ms, Ordering::Relaxed);
}

/// seconds after a blink restart when the cursor settles on, or None when it
/// blinks forever. the last cycle runs on into its next lit phase, so a fade
/// in flight always finishes
pub fn blink_stop(period: f32) -> Option<f32> {
    stop(BLINK_TIMEOUT_MS.load(Ordering::Relaxed), period)
}

fn stop(timeout_ms: u32, period: f32) -> Option<f32> {
    (timeout_ms > 0).then(|| ((timeout_ms as f32 / 1000.0 / period).ceil().max(1.0) + 0.25) * period)
}

/// the blink period in seconds, or None when the cursor holds steady because
/// the os turned blinking off or asked for less motion
pub fn blink_period() -> Option<f32> {
    period(BLINK_MS.load(Ordering::Relaxed), reduced())
}

fn period(ms: u32, reduced: bool) -> Option<f32> {
    (ms > 0 && !reduced).then_some(ms as f32 / 1000.0)
}

/// linear 0..1 progress of a timer of `dur` seconds started at `since`
pub fn progress(since: Instant, dur: f32) -> f32 {
    (since.elapsed().as_secs_f32() / dur).clamp(0.0, 1.0)
}

/// the suite's ease, cubic-bezier(0.32, 0.72, 0, 1): a fast start that
/// glides into place
pub fn ease_out(t: f32) -> f32 {
    let (x1, y1, x2, y2) = (0.32, 0.72, 0.0, 1.0);
    let bez = |a: f32, b: f32, u: f32| 3.0 * a * u * (1.0 - u).powi(2) + 3.0 * b * u * u * (1.0 - u) + u.powi(3);
    let t = t.clamp(0.0, 1.0);
    // x(u) is monotonic for these control points, so bisection always converges
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..20 {
        let mid = (lo + hi) / 2.0;
        if bez(x1, x2, mid) < t { lo = mid } else { hi = mid }
    }
    bez(y1, y2, (lo + hi) / 2.0)
}

/// eased 0..1 for a fade, None once it has settled
pub fn fade(since: Option<Instant>, dur: f32) -> Option<f32> {
    let t = progress(since?, dur);
    (t < 1.0).then(|| ease_out(t))
}

/// critically damped spring from 0 to 1, settled within `TAB_RAIL`
pub fn spring(since: Instant) -> f32 {
    if reduced() {
        return 1.0;
    }
    let t = since.elapsed().as_secs_f32();
    if t >= TAB_RAIL {
        return 1.0;
    }
    let w = 2.0 * std::f32::consts::PI / 0.28;
    (1.0 - (1.0 + w * t) * (-w * t).exp()).min(1.0)
}

/// motion for a positional change: the full curve, or an instant jump when
/// reduced motion is on
pub fn travel(t: f32) -> f32 {
    if reduced() { 1.0 } else { ease_out(t) }
}

/// soft blink: full for most of the period, a quick eased dip through zero;
/// a steady 1.0 when `blink_period` says not to blink
pub fn cursor_blink(elapsed: f32) -> f32 {
    let Some(period) = blink_period() else {
        return 1.0;
    };
    let p = (elapsed % period) / period;
    let fade = |x: f32| x * x * (3.0 - 2.0 * x);
    match p {
        p if p < 0.50 => 1.0,
        p if p < 0.62 => 1.0 - fade((p - 0.50) / 0.12),
        p if p < 0.88 => 0.0,
        p => fade((p - 0.88) / 0.12),
    }
}

/// 0.4..0.9 breathing alpha for a running command's dot
pub fn breathe(elapsed: f32) -> f32 {
    if reduced() {
        return 0.7;
    }
    let p = (elapsed % RUNNING_PULSE) / RUNNING_PULSE;
    0.65 - 0.25 * (p * std::f32::consts::TAU).cos()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_settles_at_one() {
        let w = 2.0 * std::f32::consts::PI / 0.28;
        let at = |t: f32| 1.0 - (1.0 + w * t) * (-w * t).exp();
        assert!(at(0.0).abs() < 1e-6);
        assert!(at(TAB_RAIL) > 0.98);
        assert!((0..30).map(|i| at(i as f32 * 0.01)).collect::<Vec<_>>().windows(2).all(|p| p[1] >= p[0]));
    }

    #[test]
    fn os_blink_off_or_reduced_motion_holds_the_cursor_steady() {
        assert_eq!(period(1060, false), Some(1.06));
        assert_eq!(period(1200, false), Some(1.2));
        assert_eq!(period(0, false), None);
        assert_eq!(period(1060, true), None);
    }

    #[test]
    fn blink_settles_lit_after_the_timeout() {
        let at = stop(5000, 1.06).unwrap();
        assert!((at - 5.565).abs() < 1e-4, "{at}");
        assert!((stop(10_000, 1.2).unwrap() - 11.1).abs() < 1e-4);
        assert!((stop(1, 1.06).unwrap() - 1.325).abs() < 1e-4);
        assert_eq!(stop(0, 1.06), None);
        // settling lands mid lit phase, where the blink already shows full
        let p = (at % 1.06) / 1.06;
        assert!((0.0..0.5).contains(&p), "{p}");
    }

    #[test]
    fn cursor_blink_is_continuous_and_bounded() {
        let mut prev = cursor_blink(0.0);
        for i in 1..=212 {
            let v = cursor_blink(i as f32 * 0.005);
            assert!((0.0..=1.0).contains(&v));
            assert!((v - prev).abs() < 0.2, "jump at step {i}");
            prev = v;
        }
    }

    #[test]
    fn ease_out_runs_zero_to_one_without_overshoot() {
        assert!(ease_out(0.0).abs() < 1e-4);
        assert!((ease_out(1.0) - 1.0).abs() < 1e-4);
        assert!(ease_out(0.25) > 0.6, "front-loaded: {}", ease_out(0.25));
        let v: Vec<f32> = (0..=50).map(|i| ease_out(i as f32 / 50.0)).collect();
        assert!(v.windows(2).all(|p| p[1] >= p[0] && p[1] <= 1.0001));
    }

    #[test]
    fn breathe_stays_in_range() {
        for i in 0..120 {
            let a = breathe(i as f32 * 0.01);
            assert!((0.39..=0.91).contains(&a));
        }
    }
}
