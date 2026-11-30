mod live;
mod ring;
mod routing;

mod gain {
    use crate::macos_utils::audio::legacy::playthrough::{drift_trim, ramp, setpoint_frames};
    use crate::macos_utils::audio::legacy::volume_proxy::compute_gain;

    /// The setpoint *is* the host's own monitoring latency, so the untroubled case must be small.
    #[test]
    fn the_monitor_setpoint_starts_at_a_few_output_periods() {
        // a 512-frame output IO cycle: three periods, 32 ms (a fixed 4096 would be 85 ms)
        assert_eq!(setpoint_frames(512, 0), 1536);
        // a very short cycle is floored so the drift loop still has something to work with
        assert_eq!(setpoint_frames(16, 0), 128);
        assert!(setpoint_frames(512, 0) < 4096);
    }

    #[test]
    fn only_a_measured_underrun_raises_the_setpoint() {
        let base = setpoint_frames(256, 0);
        assert_eq!(setpoint_frames(256, 64), base + 64);
        // and it can never climb past the ceiling, however many underruns are counted
        assert_eq!(setpoint_frames(256, 1_000_000), 4096);
        assert_eq!(setpoint_frames(4096, 1_000_000), 4096);
    }

    #[test]
    fn mute_forces_zero_gain_regardless_of_scalar() {
        assert_eq!(compute_gain(1.0, true), 0.0);
        assert_eq!(compute_gain(0.3, true), 0.0);
    }

    #[test]
    fn unmuted_gain_is_the_clamped_scalar() {
        assert_eq!(compute_gain(0.5, false), 0.5);
        assert_eq!(compute_gain(1.5, false), 1.0);
        assert_eq!(compute_gain(-0.2, false), 0.0);
    }

    #[test]
    fn ramp_moves_toward_target_without_overshoot() {
        let mut g = 0.0f32;
        let mut prev = -1.0f32;
        for _ in 0..2000 {
            g = ramp(g, 1.0);
            assert!(g >= prev, "gain must be monotonic up");
            assert!(g <= 1.0, "gain must not overshoot the target");
            prev = g;
        }
        assert!(g > 0.99, "gain should converge close to the target");
    }

    #[test]
    fn ramp_is_click_free_small_step() {
        // a single step must be a small fraction of the change (no instantaneous jump = no click)
        let g = ramp(0.0, 1.0);
        assert!(
            g > 0.0 && g < 0.1,
            "one ramp step should be gradual, got {g}"
        );
    }

    #[test]
    fn drift_trim_pulls_ring_toward_setpoint() {
        let setpoint = 4096usize;
        // too full → positive trim (consume faster to drain)
        let up = drift_trim(0.0, setpoint + 8000, setpoint);
        assert!(up > 0.0, "over-full ring should raise the trim, got {up}");
        // too empty → negative trim (consume slower to refill)
        let down = drift_trim(0.0, 0, setpoint);
        assert!(down < 0.0, "drained ring should lower the trim, got {down}");
        assert_eq!(drift_trim(0.0, setpoint, setpoint), 0.0);
    }

    /// A device that took the hardware volume already plays at that level; scaling the samples
    /// too would square it.
    #[test]
    fn hardware_volume_is_not_applied_twice() {
        use crate::macos_utils::audio::legacy::volume_proxy::monitor_gain;
        assert_eq!(monitor_gain(0.5, false, true), 1.0);
        assert_eq!(monitor_gain(0.5, false, false), 0.5);
        assert_eq!(monitor_gain(0.5, true, true), 0.0);
        assert_eq!(monitor_gain(0.5, true, false), 0.0);
    }

    #[test]
    fn drift_trim_is_bounded() {
        let mut t = 0.0;
        for _ in 0..1_000_000 {
            t = drift_trim(t, 60_000, 4096);
        }
        assert!(t <= 0.003 + 1e-9, "trim must stay bounded, got {t}");
    }
}

mod layout {
    use crate::macos_utils::audio::legacy::playthrough::{
        backlog_to_drop, fill_buffer, setpoint_frames, setpoint_src_frames, skip_backlog,
    };
    use crate::macos_utils::audio::ring;

    const STEREO: [f32; 6] = [1.0, -1.0, 2.0, -2.0, 3.0, -3.0];

    #[test]
    fn one_interleaved_stereo_buffer() {
        let mut out = [9.0f32; 6];
        fill_buffer(&mut out, 2, 0, 2, &STEREO);
        assert_eq!(out, STEREO);
    }

    /// Multi-Output devices, aggregates and USB interfaces hand over one stereo buffer per
    /// channel pair: the first carries L/R, every other is silence, not stale samples.
    #[test]
    fn one_stereo_buffer_per_pair() {
        let mut a = [9.0f32; 6];
        let mut b = [9.0f32; 6];
        fill_buffer(&mut a, 2, 0, 4, &STEREO);
        fill_buffer(&mut b, 2, 2, 4, &STEREO);
        assert_eq!(a, STEREO);
        assert_eq!(b, [0.0; 6]);
    }

    #[test]
    fn planar_buffers() {
        let mut l = [9.0f32; 3];
        let mut r = [9.0f32; 3];
        let mut c = [9.0f32; 3];
        fill_buffer(&mut l, 1, 0, 3, &STEREO);
        fill_buffer(&mut r, 1, 1, 3, &STEREO);
        fill_buffer(&mut c, 1, 2, 3, &STEREO);
        assert_eq!(l, [1.0, 2.0, 3.0]);
        assert_eq!(r, [-1.0, -2.0, -3.0]);
        assert_eq!(c, [0.0; 3]);
    }

    #[test]
    fn wide_interleaved_buffer_zeroes_the_extra_channels() {
        let mut out = [9.0f32; 12];
        fill_buffer(&mut out, 4, 0, 4, &STEREO);
        assert_eq!(
            out,
            [1.0, -1.0, 0.0, 0.0, 2.0, -2.0, 0.0, 0.0, 3.0, -3.0, 0.0, 0.0]
        );
    }

    #[test]
    fn a_mono_device_gets_the_mix() {
        let mut out = [9.0f32; 3];
        fill_buffer(&mut out, 1, 0, 1, &[1.0, 0.0, 0.5, 0.5, 0.0, 0.0]);
        assert_eq!(out, [0.5, 0.5, 0.0]);
    }

    #[test]
    fn frames_past_the_source_are_silence() {
        let mut out = [9.0f32; 8];
        fill_buffer(&mut out, 2, 0, 2, &STEREO);
        assert_eq!(&out[6..], &[0.0, 0.0]);
    }

    /// The backlog is counted at 48 kHz; the setpoint is in output frames.
    #[test]
    fn the_setpoint_is_converted_to_ring_frames() {
        assert_eq!(setpoint_src_frames(512, 0, 1.0), setpoint_frames(512, 0));
        // a 96 kHz output: 1536 output frames are 768 ring frames
        assert_eq!(setpoint_src_frames(512, 0, 0.5), 768);
        // 44.1 kHz
        assert_eq!(setpoint_src_frames(512, 0, 48_000.0 / 44_100.0), 1672);
    }

    #[test]
    fn backlog_drop_keeps_whole_frames() {
        assert_eq!(backlog_to_drop(100, 40), 60);
        assert_eq!(backlog_to_drop(101, 40), 60);
        assert_eq!(backlog_to_drop(30, 40), 0);
    }

    #[test]
    fn a_stale_backlog_is_skipped_down_to_the_target() {
        let (prod, cons) = ring::ring(1 << 16);
        let samples: Vec<f32> = (0..60_000).map(|i| i as f32).collect();
        prod.push(&samples);
        let dropped = skip_backlog(&cons, 2048);
        assert_eq!(dropped, 60_000 - 2048);
        assert_eq!(cons.available(), 2048);
        // what is left is the newest audio
        let mut first = [0.0f32; 1];
        cons.pop(&mut first);
        assert_eq!(first[0], (60_000 - 2048) as f32);
        // under the target nothing goes
        assert_eq!(skip_backlog(&cons, 4096), 0);
    }
}

mod shm {
    use std::time::Duration;

    use crate::macos_utils::audio::legacy::shm_reader::{
        recheck_due, segment_replaced, SegmentId, STALL_RECHECK,
    };

    fn id(inode: u64, write_pos: u64, read_pos: u64, generation: u64) -> SegmentId {
        SegmentId {
            inode,
            write_pos,
            read_pos,
            generation,
        }
    }

    #[test]
    fn the_inode_decides_when_both_have_one() {
        assert!(segment_replaced(id(5, 100, 100, 1), id(6, 100, 100, 1)));
        assert!(!segment_replaced(id(5, 100, 100, 1), id(5, 900, 0, 2)));
    }

    /// Without an inode: a stalled mapping and a fresh one of the same segment read the same
    /// counters; a recreated segment starts its own.
    #[test]
    fn without_an_inode_the_counters_decide() {
        assert!(!segment_replaced(
            id(0, 4096, 4096, 1),
            id(0, 4096, 4096, 1)
        ));
        assert!(segment_replaced(id(0, 4096, 4096, 3), id(0, 512, 0, 1)));
        assert!(segment_replaced(id(0, 4096, 4096, 1), id(0, 4096, 0, 1)));
    }

    #[test]
    fn a_recheck_needs_a_stall_or_a_nudge() {
        let half = STALL_RECHECK / 2;
        assert!(!recheck_due(half, STALL_RECHECK, false));
        assert!(
            !recheck_due(STALL_RECHECK, half, false),
            "not more often than the interval"
        );
        assert!(recheck_due(STALL_RECHECK, STALL_RECHECK, false));
        assert!(recheck_due(Duration::ZERO, Duration::ZERO, true));
    }
}
