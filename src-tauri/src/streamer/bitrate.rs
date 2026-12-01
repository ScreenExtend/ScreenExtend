use std::time::{Duration, Instant};

pub const DEFAULT_MIN_BITRATE_BPS: u32 = 1_000_000;

#[derive(Debug, Clone)]
pub struct BitrateController {
    min_bps: u32,
    max_bps: u32,
    alpha: f64,
    change_threshold: f64,
    cut_threshold: f64,
    min_interval: Duration,
    cut_min_interval: Duration,
    ewma: Option<f64>,
    last_emitted: Option<u32>,
    last_change_at: Option<Instant>,
}

impl BitrateController {
    pub fn new(min_bps: u32, max_bps: u32) -> Self {
        Self::with_params(min_bps, max_bps, 0.4, 0.10, Duration::from_millis(500))
            .with_cut_threshold(0.04)
            .with_cut_min_interval(Duration::from_millis(250))
    }

    pub fn with_params(
        min_bps: u32,
        max_bps: u32,
        alpha: f64,
        change_threshold: f64,
        min_interval: Duration,
    ) -> Self {
        assert!(min_bps <= max_bps, "min_bps must be <= max_bps");
        assert!(alpha > 0.0 && alpha <= 1.0, "alpha must be in (0, 1]");
        Self {
            min_bps,
            max_bps,
            alpha,
            change_threshold,
            cut_threshold: change_threshold,
            min_interval,
            cut_min_interval: Duration::ZERO,
            ewma: None,
            last_emitted: None,
            last_change_at: None,
        }
    }

    pub fn with_cut_threshold(mut self, cut_threshold: f64) -> Self {
        assert!(
            cut_threshold > 0.0 && cut_threshold <= 1.0,
            "cut_threshold must be in (0, 1]"
        );
        self.cut_threshold = cut_threshold;
        self
    }

    /// Floor on how often a downward move may be emitted. Without one a sustained signal
    /// ratchets the target down once per BWE poll (120 ms) and walks to the floor in a
    /// couple of seconds.
    pub fn with_cut_min_interval(mut self, interval: Duration) -> Self {
        self.cut_min_interval = interval;
        self
    }

    pub fn current_target(&self) -> Option<u32> {
        self.last_emitted
    }

    pub fn update(&mut self, raw_bps: u32, now: Instant) -> Option<u32> {
        let raw = raw_bps as f64;
        let smoothed = match self.ewma {
            Some(prev) => self.alpha * raw + (1.0 - self.alpha) * prev,
            None => raw,
        };
        self.ewma = Some(smoothed);

        let candidate =
            (smoothed.round() as i64).clamp(self.min_bps as i64, self.max_bps as i64) as u32;

        let Some(last) = self.last_emitted else {
            self.emit(candidate, now);
            return Some(candidate);
        };

        let is_cut = candidate < last;
        let threshold = if is_cut {
            self.cut_threshold
        } else {
            self.change_threshold
        };

        let rel_delta = (candidate as f64 - last as f64).abs() / (last.max(1) as f64);
        if rel_delta < threshold {
            return None;
        }

        let interval = if is_cut {
            self.cut_min_interval
        } else {
            self.min_interval
        };
        if let Some(t) = self.last_change_at {
            if now.duration_since(t) < interval {
                return None;
            }
        }

        self.emit(candidate, now);
        Some(candidate)
    }

    fn emit(&mut self, target: u32, now: Instant) {
        self.last_emitted = Some(target);
        self.last_change_at = Some(now);
    }
}

/// How far above the observed baseline RTT counts as queuing delay.
pub const RTT_DELAY_THRESHOLD_MS: f64 = 40.0;

/// Consecutive polls that must exceed the delay threshold before a clamp fires. At the
/// 120 ms BWE poll rate this is ~240 ms of sustained queueing, which one late RTCP report
/// cannot fake.
const RTT_CONGESTION_POLLS: u32 = 2;

/// Delay-based congestion detector. Absolute RTT is not a congestion signal (80 ms is an
/// ordinary cross-continent RTT), so this tracks a rolling minimum for the path and reports
/// only sustained excursions above it.
#[derive(Debug, Clone, Default)]
pub struct RttCongestionMonitor {
    baseline_ms: Option<f64>,
    over: u32,
}

impl RttCongestionMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn baseline_ms(&self) -> Option<f64> {
        self.baseline_ms
    }

    /// Feed one RTT sample in **milliseconds**. Returns true while the path looks congested.
    pub fn observe(&mut self, rtt_ms: f64) -> bool {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return false;
        }
        let baseline = match self.baseline_ms {
            Some(b) if rtt_ms < b => rtt_ms,
            // creep upward so a re-routed path re-baselines instead of staying pinned low
            Some(b) => b + (rtt_ms - b) * 0.002,
            None => rtt_ms,
        };
        self.baseline_ms = Some(baseline);

        if rtt_ms - baseline > RTT_DELAY_THRESHOLD_MS {
            self.over = self.over.saturating_add(1);
        } else {
            self.over = 0;
        }
        self.over >= RTT_CONGESTION_POLLS
    }
}

/// Loss below this is the ordinary background of a wireless link and carries no information.
pub const LOSS_FLOOR: f64 = 0.01;

/// Loss at or above this is severe: match GCC's `A_r * (1 - 0.5 * loss)` so the response is
/// comparable with every other implementation at the point where they all agree.
pub const LOSS_SEVERE: f64 = 0.10;

/// Slope of the gentle response between [`LOSS_FLOOR`] and [`LOSS_SEVERE`], chosen so the two
/// branches meet: at 10 % loss both give a factor of 0.95.
const LOSS_SLOPE: f64 = (0.5 * LOSS_SEVERE) / (LOSS_SEVERE - LOSS_FLOOR);

/// Loss-driven rate estimate. Continuous from 1 % loss upward and meets GCC's curve at
/// 10 %: with GCC's 2-10 % dead band the rate stays flat through 5 % loss, which is a
/// visibly broken picture.
///
/// `current_target_bps` is the estimator's own running value, not the emitted target: a cut
/// smaller than the controller's deadband must still compound across intervals.
/// `carried_bps` is the most the path was just seen to carry: the higher of the send rate and the
/// rate transport-wide feedback says arrived. The send rate alone is app-limited on a still screen
/// and held a collapsed estimate at its floor while the link delivered 13-81 Mbps.
pub fn estimate_from_loss(current_target_bps: u32, carried_bps: u32, fraction_lost: f64) -> u32 {
    let cur = current_target_bps as f64;
    let loss = fraction_lost.clamp(0.0, 1.0);

    if loss >= LOSS_SEVERE {
        (cur * (1.0 - 0.5 * loss)).max(1.0) as u32
    } else if loss > LOSS_FLOOR {
        (cur * (1.0 - LOSS_SLOPE * (loss - LOSS_FLOOR))).max(1.0) as u32
    } else {
        let probe = cur * 1.08;
        let ceil = (carried_bps as f64) * 1.5;
        probe.min(ceil.max(cur)) as u32
    }
}

/// The cut a lagging viewer makes. A broadcast lag is the host's own writer falling behind, so on
/// a stream whose bitrate the encoder ignores (constant QP) it says nothing about the link and
/// cuts nothing: the estimate there only paces the writer, and pacing it lower made the next lag.
/// Otherwise it is based on the most the path is known to carry, never on an app-limited send
/// rate alone, which fed itself down to the floor.
pub fn after_lag(
    estimate: u32,
    measured_send_bps: u32,
    delivered_bps: u32,
    min_bps: u32,
    inert: bool,
) -> u32 {
    if inert {
        return estimate;
    }
    let base = measured_send_bps
        .max(delivered_bps)
        .max((estimate as f64 * 0.85) as u32);
    estimate.min((base as f64 * 0.85) as u32).max(min_bps)
}

/// Growth per poll for an estimate the stream cannot fill (app-limited) on a clean path: 1 Mbps to
/// 20 Mbps in ~14 polls (under 2 s at 120 ms), where the 8 % probe capped at 1.5x the send rate
/// never got there at all.
pub const APP_LIMITED_GAIN: f64 = 1.25;

/// How far past the best rate the link was recently seen to deliver an app-limited estimate may
/// grow: as far as the old probe went past the send rate, and no further. Unbounded, a still
/// screen on a 2 Mbit/s cellular link walked the estimate to the maximum in two seconds and the
/// next scroll went out at ten times the link.
pub const APP_LIMITED_HEADROOM: f64 = 1.5;

/// The estimate on a clean path (loss under [`LOSS_FLOOR`], delay `Normal`): never under what the
/// link was just seen to deliver, and an estimate the stream does not fill walks back up at
/// [`APP_LIMITED_GAIN`] a poll, but only to [`APP_LIMITED_HEADROOM`] times the most the link has
/// been seen to carry lately (`best_delivered_bps`, the caller's window).
pub fn recover_clean(
    estimate: u32,
    delivered_bps: u32,
    measured_send_bps: u32,
    best_delivered_bps: u32,
    max_bps: u32,
) -> u32 {
    let lifted = estimate.max(delivered_bps.min(max_bps));
    let carried = measured_send_bps.max(delivered_bps);
    if (carried as f64) < 0.5 * lifted as f64 {
        let seen = best_delivered_bps.max(carried) as f64;
        let ceiling = (APP_LIMITED_HEADROOM * seen).min(max_bps as f64);
        (lifted as f64 * APP_LIMITED_GAIN)
            .min(ceiling)
            .max(lifted as f64) as u32
    } else {
        lifted
    }
}
