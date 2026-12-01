use std::time::{Duration, Instant};

use crate::streamer::bitrate::{
    after_lag, estimate_from_loss, recover_clean, BitrateController, RttCongestionMonitor,
    DEFAULT_MIN_BITRATE_BPS,
};

const MIN: u32 = 1_000_000;
const MAX: u32 = 40_000_000;

fn t0() -> Instant {
    Instant::now()
}

#[test]
fn first_sample_is_emitted_and_clamped() {
    let mut c = BitrateController::new(MIN, MAX);
    let now = t0();
    let out = c.update(80_000_000, now).expect("first sample emits");
    assert_eq!(out, MAX, "above-max sample clamps to max");
    assert_eq!(c.current_target(), Some(MAX));
}

#[test]
fn clamps_below_min() {
    let mut c = BitrateController::new(MIN, MAX);
    let out = c.update(100_000, t0()).expect("first emits");
    assert_eq!(out, MIN, "below-min sample clamps to min");
}

#[test]
fn small_changes_are_suppressed_by_hysteresis() {
    let mut c = BitrateController::with_params(MIN, MAX, 1.0, 0.10, Duration::ZERO);
    let now = t0();
    assert_eq!(c.update(10_000_000, now), Some(10_000_000));
    assert_eq!(c.update(10_500_000, now + Duration::from_secs(1)), None);
    assert_eq!(
        c.update(11_200_000, now + Duration::from_secs(2)),
        Some(11_200_000)
    );
}

#[test]
fn rate_limit_blocks_rapid_changes() {
    let mut c = BitrateController::with_params(MIN, MAX, 1.0, 0.10, Duration::from_millis(500));
    let now = t0();
    assert_eq!(c.update(10_000_000, now), Some(10_000_000));
    assert_eq!(c.update(20_000_000, now + Duration::from_millis(100)), None);
    assert_eq!(
        c.update(20_000_000, now + Duration::from_millis(600)),
        Some(20_000_000)
    );
}

#[test]
fn ewma_smooths_a_spike() {
    let mut c = BitrateController::with_params(MIN, MAX, 0.4, 0.10, Duration::ZERO);
    let now = t0();
    assert_eq!(c.update(10_000_000, now), Some(10_000_000));
    let out = c
        .update(30_000_000, now + Duration::from_secs(1))
        .expect("crosses threshold");
    assert_eq!(out, 18_000_000, "EWMA dampens the spike");
}

#[test]
fn converges_on_steady_input() {
    let mut c = BitrateController::with_params(MIN, MAX, 0.5, 0.10, Duration::ZERO);
    let now = t0();
    let mut last = c.update(5_000_000, now).unwrap();
    for i in 1..20 {
        if let Some(v) = c.update(5_000_000, now + Duration::from_millis(i * 100)) {
            last = v;
        }
    }
    assert_eq!(last, 5_000_000, "steady input converges to that value");
}

#[test]
fn estimate_backs_off_on_heavy_loss() {
    let est = estimate_from_loss(10_000_000, 9_500_000, 0.20);
    assert!(
        est < 10_000_000,
        "heavy loss must reduce estimate, got {est}"
    );
    assert_eq!(est, 9_000_000);
}

#[test]
fn estimate_probes_up_when_healthy() {
    let est = estimate_from_loss(10_000_000, 10_000_000, 0.0);
    assert!(
        est > 10_000_000,
        "healthy link should probe upward, got {est}"
    );
    assert_eq!(est, 10_800_000);
}

#[test]
fn estimate_probe_is_capped_by_delivered_rate() {
    let est = estimate_from_loss(10_000_000, 2_000_000, 0.0);
    assert_eq!(est, 10_000_000, "probe capped near delivered rate");
}

#[test]
fn estimate_reacts_across_the_old_dead_band() {
    // 2 % to 10 % loss must cut monotonically: a flat rate there is a visibly broken picture
    let mut last = u32::MAX;
    for pct in [2u32, 3, 5, 8, 9] {
        let est = estimate_from_loss(10_000_000, 10_000_000, pct as f64 / 100.0);
        assert!(
            est < 10_000_000,
            "{pct}% loss must cut the estimate, got {est}"
        );
        assert!(est < last, "the response must be monotone in loss");
        last = est;
    }
}

#[test]
fn the_loss_response_is_continuous_where_the_branches_meet() {
    // at 10 % the gentle ramp must meet GCC's `1 - 0.5 * loss`, or the rate steps there
    let below = estimate_from_loss(10_000_000, 10_000_000, 0.0999);
    let at = estimate_from_loss(10_000_000, 10_000_000, 0.10);
    assert!(
        (below as i64 - at as i64).abs() < 10_000,
        "discontinuity at the severe-loss boundary: {below} vs {at}"
    );
    assert_eq!(at, 9_500_000, "severe loss still matches GCC");
}

#[test]
fn ordinary_wireless_background_loss_still_probes_upward() {
    // under 1 % is the background of any wireless link, not congestion, or a healthy 5 GHz
    // session never reaches its ceiling
    let est = estimate_from_loss(10_000_000, 10_000_000, 0.005);
    assert!(est > 10_000_000, "0.5% loss must not stop the probe: {est}");
}

#[test]
fn a_sub_deadband_cut_compounds_instead_of_stalling() {
    // the estimator feeds on its own output, not the emitted target: 5 % loss is a ~2 % cut,
    // which the controller's 4 % cut deadband would swallow every interval
    let mut est = 10_000_000u32;
    for _ in 0..10 {
        est = estimate_from_loss(est, est, 0.05);
    }
    assert!(
        est < 8_500_000,
        "ten intervals of 5% loss must compound well past the deadband, got {est}"
    );
}

#[test]
fn cut_emits_when_symmetric_threshold_would_stall() {
    let mut c = BitrateController::new(MIN, MAX);
    let now = t0();
    let start = c.update(10_000_000, now).expect("first sample emits");
    assert_eq!(start, 10_000_000);
    let cut = c.update(8_500_000, now + Duration::from_millis(300));
    assert!(
        cut.is_some(),
        "cut must emit under the asymmetric threshold"
    );
    assert!(
        cut.unwrap() < start,
        "emitted value must be a reduction: {cut:?}"
    );
}

#[test]
fn upward_probe_still_hysteretic_under_asymmetric_cut() {
    let mut c = BitrateController::new(MIN, MAX);
    let now = t0();
    assert_eq!(c.update(10_000_000, now), Some(10_000_000));
    assert_eq!(c.update(10_300_000, now + Duration::from_secs(1)), None);
}

#[test]
fn upward_probe_still_rate_limited_under_asymmetric_cut() {
    let mut c = BitrateController::new(MIN, MAX);
    let now = t0();
    assert_eq!(c.update(10_000_000, now), Some(10_000_000));
    assert_eq!(c.update(40_000_000, now + Duration::from_millis(100)), None);
}

#[test]
fn end_to_end_degrade_then_recover() {
    let mut c = BitrateController::with_params(MIN, MAX, 0.5, 0.05, Duration::ZERO);
    let now = t0();
    let mut target = 10_000_000u32;
    c.update(target, now);

    for i in 1..8 {
        let est = estimate_from_loss(target, target, 0.30);
        if let Some(v) = c.update(est, now + Duration::from_millis(i * 100)) {
            target = v;
        }
    }
    assert!(
        target < 10_000_000,
        "target fell under sustained loss: {target}"
    );
    let low = target;

    for i in 8..40 {
        let est = estimate_from_loss(target, MAX, 0.0);
        if let Some(v) = c.update(est, now + Duration::from_millis(i * 100)) {
            target = v;
        }
    }
    assert!(
        target > low,
        "target recovered after loss cleared: {low} -> {target}"
    );
}

/// Replays `spawn_bitrate_driver`'s arithmetic without a peer connection: one RTT sample and
/// one loss sample per 120 ms poll, returning the final target.
fn drive(rtt_ms_series: &[f64], fraction_lost: f64, polls: usize) -> u32 {
    let mut controller = BitrateController::new(MIN, MAX);
    let mut monitor = RttCongestionMonitor::new();
    let mut target = MAX;
    let start = t0();
    for i in 0..polls {
        let rtt = rtt_ms_series[i % rtt_ms_series.len()];
        let mut estimate = estimate_from_loss(target, target, fraction_lost);
        if monitor.observe(rtt) {
            let clamped = (target as f64 * 0.85) as u32;
            if clamped < estimate {
                estimate = clamped;
            }
        }
        let now = start + Duration::from_millis(i as u64 * 120);
        if let Some(v) = controller.update(estimate, now) {
            target = v;
        }
    }
    target
}

#[test]
fn lan_rtt_never_cuts_the_target() {
    // 5 ms is a normal Wi-Fi LAN RTT; a unit slip (x1000) would walk the target to the 1 Mbps floor
    let target = drive(&[5.0], 0.0, 200);
    assert_eq!(
        target, MAX,
        "a 5 ms RTT must never clamp the bitrate; got {target}"
    );
}

#[test]
fn steady_wan_rtt_never_cuts_the_target() {
    // a steady 150 ms is an ordinary cross-continent RTT: only a rise over baseline is congestion
    let target = drive(&[150.0, 152.0, 148.0, 151.0], 0.0, 200);
    assert_eq!(target, MAX, "steady high RTT is not congestion");
}

#[test]
fn queueing_above_baseline_still_clamps() {
    let mut m = RttCongestionMonitor::new();
    for _ in 0..20 {
        assert!(!m.observe(20.0), "baseline samples are not congestion");
    }
    assert!(!m.observe(120.0), "one excursion is not yet sustained");
    assert!(m.observe(130.0), "a sustained excursion must clamp");
}

#[test]
fn rtt_monitor_ignores_absent_samples() {
    let mut m = RttCongestionMonitor::new();
    assert!(
        !m.observe(0.0),
        "no RTCP report yet must not read as congestion"
    );
    assert!(!m.observe(f64::NAN));
    assert_eq!(m.baseline_ms(), None);
}

#[test]
fn cuts_are_rate_limited() {
    let mut c = BitrateController::new(MIN, MAX);
    let now = t0();
    assert_eq!(c.update(10_000_000, now), Some(10_000_000));
    assert_eq!(
        c.update(5_000_000, now + Duration::from_millis(120)),
        None,
        "a cut one poll after the last change must be held off"
    );
    assert!(
        c.update(5_000_000, now + Duration::from_millis(300))
            .is_some(),
        "the cut lands once the interval has elapsed"
    );
}

/// The field log: a 20 Mbit/s constant-QP stream on strong Wi-Fi, the link delivering 13 Mbit/s
/// and more, the send rate over each 120 ms poll app-limited at 0.45 Mbit/s, nothing lost, delay
/// normal, and the writer lagging every few polls. The lag cut used to take 0.85 of the send rate
/// and the probe was capped at 1.5x it, so the estimate sat at the 1 Mbit/s floor and paced the
/// writer into the next lag.
#[test]
fn lag_events_on_an_app_limited_constant_qp_stream_never_cut_below_delivered() {
    const MAX: u32 = 20_000_000;
    let (send, delivered) = (450_000u32, 13_000_000u32);
    for inert in [true, false] {
        let mut est = MAX;
        let mut lowest = MAX;
        for poll in 0..200u32 {
            est = estimate_from_loss(est, send.max(delivered), 0.0);
            est = recover_clean(est, delivered, send, delivered, MAX);
            if poll % 3 == 0 {
                est = after_lag(est, send, delivered, DEFAULT_MIN_BITRATE_BPS, inert);
            }
            est = est.clamp(DEFAULT_MIN_BITRATE_BPS, MAX);
            lowest = lowest.min(est);
        }
        eprintln!("inert={inert}: lowest {lowest}, last {est}");
        if inert {
            assert_eq!(
                lowest, MAX,
                "constant QP: a lag is the writer, not the link"
            );
        } else {
            assert!(
                lowest as f64 >= 0.85 * delivered as f64,
                "never far under what the link delivers: {lowest}"
            );
        }
    }
}

#[test]
fn a_collapsed_estimate_recovers_on_a_clean_path_within_two_seconds() {
    const MAX: u32 = 20_000_000;
    // still screen now, nothing sent to speak of, but a scroll a few seconds ago showed the link
    // carrying 15 Mbit/s
    let mut est = DEFAULT_MIN_BITRATE_BPS;
    let mut polls = 0;
    while est < MAX {
        est = estimate_from_loss(est, 300_000, 0.0);
        est = recover_clean(est, 0, 300_000, 15_000_000, MAX);
        polls += 1;
        assert!(polls < 100, "stuck at {est}");
    }
    eprintln!(
        "1 -> 20 Mbit/s app-limited in {polls} polls ({} ms)",
        polls * 120
    );
    assert!(polls * 120 <= 2_000, "{polls} polls");
    // with the link seen delivering 13 Mbit/s it is there at once
    assert_eq!(
        recover_clean(1_000_000, 13_000_000, 450_000, 13_000_000, MAX),
        13_000_000
    );
}

/// A 2 Mbit/s cellular link with a still screen: ~200 kbit/s sent and delivered, nothing lost,
/// delay normal. Unbounded, the app-limited estimate reached 20 Mbit/s in about two seconds and
/// the next scroll went out at ten times the link; it may now climb only to 1.5x the most the link
/// was seen to carry.
#[test]
fn an_app_limited_estimate_on_a_slow_link_stays_near_what_it_carried() {
    const MAX: u32 = 20_000_000;
    let best = 2_000_000; // the scroll before, on this link
    let mut est = 2_000_000;
    for _ in 0..200 {
        est = estimate_from_loss(est, 200_000, 0.0);
        est = recover_clean(est, 200_000, 200_000, best, MAX);
    }
    eprintln!("cellular, still screen, 24 s: estimate {est}");
    assert!(est <= 3_000_000, "{est}");
    // with nothing delivered in the window at all, the old 1.5x of the send rate holds
    let mut est = 1_000_000;
    for _ in 0..200 {
        est = recover_clean(est, 0, 200_000, 0, MAX);
    }
    assert_eq!(est, 1_000_000, "never grown past what was carried");
}
