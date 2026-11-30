//! Rate conversion to the 48 kHz the Opus encoder runs at.
//!
//! Capture that cannot get 48 kHz from the system (a Windows endpoint refusing
//! `AUTOCONVERTPCM`, a macOS output device that stays at 44.1 kHz, ScreenCaptureKit ignoring
//! `setSampleRate:`) runs at the device's own rate, while the encoder and every timestamp
//! downstream assume 48 kHz (unconverted, 44.1 kHz plays 8.8 % fast).
//!
//! libsamplerate's best sinc converter (`vendor/libsamplerate`, linked statically). Measured on an
//! M1 for 44.1 -> 48 kHz: THD+N -149 dB at 1 kHz and -139.5 dB at 20 kHz, flat to 20 kHz, about
//! 1 ms of delay. It withholds its filter delay instead of emitting leading silence, so output
//! starts a few ms of frames short and then follows the ratio. 48 kHz in is passed through
//! bit-exact without touching it.

use std::ffi::{c_char, c_int, c_long};
use std::ptr::NonNull;

#[repr(C)]
struct SrcState {
    _opaque: [u8; 0],
}

/// `SRC_DATA` from samplerate.h.
#[repr(C)]
struct SrcData {
    data_in: *const f32,
    data_out: *mut f32,
    input_frames: c_long,
    output_frames: c_long,
    input_frames_used: c_long,
    output_frames_gen: c_long,
    end_of_input: c_int,
    src_ratio: f64,
}

const SRC_SINC_BEST_QUALITY: c_int = 0;

unsafe extern "C" {
    fn src_new(converter_type: c_int, channels: c_int, error: *mut c_int) -> *mut SrcState;
    fn src_delete(state: *mut SrcState) -> *mut SrcState;
    fn src_process(state: *mut SrcState, data: *mut SrcData) -> c_int;
    fn src_reset(state: *mut SrcState) -> c_int;
    fn src_strerror(error: c_int) -> *const c_char;
}

fn strerror(e: c_int) -> String {
    // SAFETY: returns a static string, or null for an unknown code
    let p = unsafe { src_strerror(e) };
    if p.is_null() {
        format!("libsamplerate error {e}")
    } else {
        // SAFETY: NUL-terminated static string
        unsafe { std::ffi::CStr::from_ptr(p) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Input frames handed to libsamplerate per call; longer blocks go in pieces. Bounds the output
/// one call can produce, which is what a caller's buffer is sized for.
const CALL_FRAMES: usize = 4096;
/// Frames `push` collects before converting them without waiting for `flush`.
const PENDING_FRAMES: usize = 4096;
/// Output frames a call can produce beyond `in * ratio`: what the filter held back from earlier
/// calls. Generous; libsamplerate's best filter holds a few hundred.
const HELD_FRAMES: usize = 2048;

/// A streaming rate converter for interleaved stereo. Construction allocates; converting does
/// not, given an output vector with room (see [`StereoResampler::max_output_frames`]).
pub struct StereoResampler {
    /// `None`: same rate in and out, copied unchanged.
    state: Option<NonNull<SrcState>>,
    ratio: f64,
    /// Frames from [`StereoResampler::push`] not converted yet.
    pending: Vec<f32>,
    /// The last libsamplerate error, kept for the owner to report off the real-time thread.
    last_error: c_int,
}

// SAFETY: the state is a private heap object, used only through `&mut self`
unsafe impl Send for StereoResampler {}

impl std::fmt::Debug for StereoResampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StereoResampler")
            .field("ratio", &self.ratio)
            .field("pass_through", &self.state.is_none())
            .finish()
    }
}

impl Drop for StereoResampler {
    fn drop(&mut self) {
        if let Some(s) = self.state.take() {
            // SAFETY: created by src_new, freed once
            unsafe { src_delete(s.as_ptr()) };
        }
    }
}

impl StereoResampler {
    /// Panics only if libsamplerate cannot allocate its filter.
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        let (src, dst) = (src_rate.max(1), dst_rate.max(1));
        let ratio = dst as f64 / src as f64;
        let state = (src != dst).then(|| {
            let mut err: c_int = 0;
            // SAFETY: plain constructor; the result is checked
            let p = unsafe { src_new(SRC_SINC_BEST_QUALITY, 2, &mut err) };
            NonNull::new(p).unwrap_or_else(|| panic!("libsamplerate: {}", strerror(err)))
        });
        Self {
            state,
            ratio,
            pending: Vec::with_capacity(PENDING_FRAMES * 2),
            last_error: 0,
        }
    }

    /// Output frames one call with `frames` input frames can produce, at most.
    pub fn max_output_frames(&self, frames: usize) -> usize {
        (frames.min(CALL_FRAMES) as f64 * self.ratio).ceil() as usize + HELD_FRAMES
    }

    /// The last conversion error, cleared by reading it.
    pub fn take_error(&mut self) -> Option<String> {
        let e = std::mem::take(&mut self.last_error);
        (e != 0).then(|| strerror(e))
    }

    /// Queue one frame; converted by [`StereoResampler::flush`], or once enough are queued.
    #[inline]
    pub fn push(&mut self, l: f32, r: f32, out: &mut Vec<f32>) {
        self.pending.push(l);
        self.pending.push(r);
        if self.pending.len() >= PENDING_FRAMES * 2 {
            self.flush(out);
        }
    }

    /// Convert every frame [`StereoResampler::push`] queued.
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        if self.pending.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending);
        self.push_block(&pending, out);
        self.pending = pending;
        self.pending.clear();
    }

    /// Convert interleaved stereo, appending every output frame it completes to `out`.
    pub fn push_block(&mut self, block: &[f32], out: &mut Vec<f32>) {
        let Some(state) = self.state else {
            out.extend_from_slice(block);
            return;
        };
        let mut rest = &block[..block.len() / 2 * 2];
        while !rest.is_empty() {
            let n = (rest.len() / 2).min(CALL_FRAMES);
            let room = self.max_output_frames(n);
            out.reserve(room * 2);
            let len = out.len();
            let mut d = SrcData {
                data_in: rest.as_ptr(),
                // SAFETY: `reserve` guaranteed `room` frames of spare capacity
                data_out: unsafe { out.as_mut_ptr().add(len) },
                input_frames: n as c_long,
                output_frames: room as c_long,
                input_frames_used: 0,
                output_frames_gen: 0,
                end_of_input: 0,
                src_ratio: self.ratio,
            };
            // SAFETY: valid state; input and output ranges as described, not overlapping
            let e = unsafe { src_process(state.as_ptr(), &mut d) };
            if e != 0 {
                self.last_error = e;
                return;
            }
            // SAFETY: libsamplerate wrote `output_frames_gen` frames there
            unsafe { out.set_len(len + d.output_frames_gen as usize * 2) };
            let used = d.input_frames_used as usize;
            if used == 0 && d.output_frames_gen == 0 {
                return;
            }
            rest = &rest[used * 2..];
        }
    }

    /// Feed `frames` frames of digital silence.
    pub fn push_silence(&mut self, frames: usize, out: &mut Vec<f32>) {
        if self.state.is_none() {
            out.resize(out.len() + frames * 2, 0.0);
            return;
        }
        static ZEROS: [f32; 1024 * 2] = [0.0; 1024 * 2];
        let mut left = frames;
        while left > 0 {
            let n = left.min(1024);
            self.push_block(&ZEROS[..n * 2], out);
            left -= n;
        }
    }

    /// Forget the history, so a gap in the source is not bridged by the filter.
    pub fn reset(&mut self) {
        self.pending.clear();
        if let Some(s) = self.state {
            // SAFETY: valid state; clears the filter buffer, no allocation
            unsafe { src_reset(s.as_ptr()) };
        }
    }
}

/// The capture rate to 48 kHz for interleaved stereo blocks, with its output buffer reserved
/// up front so a real-time callback never allocates. 48 kHz blocks pass through untouched.
pub struct To48k {
    rate: u32,
    rs: Option<StereoResampler>,
    max_frames: usize,
    out: Vec<f32>,
}

impl To48k {
    /// `max_frames`: the largest block a callback hands over. The converter for a rate is built
    /// on its first block; [`To48k::with_rate`] builds it now.
    pub fn new(max_frames: usize) -> Self {
        Self {
            rate: 48_000,
            rs: None,
            max_frames,
            out: Vec::new(),
        }
    }

    /// Built for `rate` before the first block, so the real-time path never allocates.
    pub fn with_rate(rate: u32, max_frames: usize) -> Self {
        let mut c = Self::new(max_frames);
        c.prepare(rate);
        c
    }

    fn prepare(&mut self, rate: u32) {
        self.rate = rate;
        if rate == 48_000 || rate == 0 {
            self.rs = None;
            return;
        }
        let rs = StereoResampler::new(rate, 48_000);
        // a block longer than one call goes in pieces, each bounded the same way
        let calls = self.max_frames.div_ceil(CALL_FRAMES).max(1);
        let need = rs.max_output_frames(self.max_frames) * 2 * calls;
        if self.out.capacity() < need {
            self.out = Vec::with_capacity(need);
        }
        self.rs = Some(rs);
    }

    /// `block` (interleaved stereo at `rate`) at 48 kHz. A new rate starts a new converter.
    pub fn convert<'a>(&'a mut self, rate: u32, block: &'a [f32]) -> &'a [f32] {
        // 48 kHz passes without disturbing a converter built for another rate
        if rate == 48_000 || rate == 0 {
            return block;
        }
        if rate != self.rate {
            self.prepare(rate);
        }
        let Some(rs) = self.rs.as_mut() else {
            return block;
        };
        self.out.clear();
        rs.push_block(block, &mut self.out);
        &self.out
    }

    /// The rate the converter is built for (48000: none).
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// Forget the history (a gap in the source).
    pub fn reset(&mut self) {
        if let Some(rs) = self.rs.as_mut() {
            rs.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{StereoResampler, To48k};
    use std::f64::consts::PI;

    fn tone(rate: u32, hz: f64, frames: usize, amp: f64) -> Vec<f32> {
        (0..frames)
            .flat_map(|n| {
                let v = (amp * (2.0 * PI * hz * n as f64 / rate as f64).sin()) as f32;
                [v, v]
            })
            .collect()
    }

    fn run(rate: u32, input: &[f32], block_frames: usize) -> Vec<f32> {
        let mut rs = StereoResampler::new(rate, 48_000);
        let mut out = Vec::new();
        for b in input.chunks(block_frames * 2) {
            rs.push_block(b, &mut out);
        }
        assert!(rs.take_error().is_none());
        out
    }

    /// Least-squares fit of `a sin + b cos + c` at `hz` to the left channel, skipping the edges.
    /// Returns (amplitude, residual RMS).
    fn fit(out: &[f32], hz: f64, skip: usize) -> (f64, f64) {
        let l: Vec<f64> = out.as_chunks::<2>().0.iter().map(|f| f[0] as f64).collect();
        let range = skip..l.len() - skip;
        let (mut ss, mut cc, mut sc, mut ys, mut yc) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for n in range.clone() {
            let w = 2.0 * PI * hz * n as f64 / 48_000.0;
            let (s, c) = (w.sin(), w.cos());
            ss += s * s;
            cc += c * c;
            sc += s * c;
            ys += l[n] * s;
            yc += l[n] * c;
        }
        let det = ss * cc - sc * sc;
        let a = (ys * cc - yc * sc) / det;
        let b = (yc * ss - ys * sc) / det;
        let mut e = 0.0;
        for n in range.clone() {
            let w = 2.0 * PI * hz * n as f64 / 48_000.0;
            let d = l[n] - (a * w.sin() + b * w.cos());
            e += d * d;
        }
        ((a * a + b * b).sqrt(), (e / range.len() as f64).sqrt())
    }

    fn thd_n_db(rate: u32, hz: f64) -> f64 {
        let input = tone(rate, hz, rate as usize, 0.5);
        let out = run(rate, &input, 441);
        let (amp, rms) = fit(&out, hz, 4000);
        20.0 * (rms / (amp / 2f64.sqrt())).log10()
    }

    #[test]
    fn a_48k_block_passes_through_bit_exact() {
        let mut c = To48k::new(512);
        let b: Vec<f32> = (0..128).map(|i| (i as f32 * 0.37).sin()).collect();
        let out = c.convert(48_000, &b);
        assert_eq!(out.as_ptr(), b.as_ptr());
        let mut rs = StereoResampler::new(48_000, 48_000);
        let mut o = Vec::new();
        rs.push_block(&b, &mut o);
        assert_eq!(o, b);
    }

    /// After the start, where the filter holds a fixed number of frames back, output follows the
    /// exact ratio with no drift however the input is split.
    #[test]
    fn frame_counts_follow_the_ratio_after_the_held_back_start() {
        for rate in [
            8_000u32, 11_025, 16_000, 22_050, 32_000, 44_100, 44_056, 88_200, 96_000, 176_400,
            192_000, 384_000,
        ] {
            let mut rs = StereoResampler::new(rate, 48_000);
            let mut out = Vec::new();
            let mut fed = 0u64;
            let blocks = [441usize, 512, 1, 4096, 333, 2048, 7, 9000];
            let mut held = None;
            let mut i = 0;
            while fed < rate as u64 * 3 {
                let n = blocks[i % blocks.len()];
                rs.push_silence(n, &mut out);
                fed += n as u64;
                i += 1;
                let want = (fed as f64 * 48_000.0 / rate as f64) as i64;
                let short = want - out.len() as i64 / 2;
                if fed > rate as u64 / 2 {
                    let h = *held.get_or_insert(short);
                    assert!(
                        (short - h).abs() <= 1,
                        "{rate} Hz after {fed}: {short} vs {h}"
                    );
                    // half the filter, in output frames: most at the lowest rate (863 at 8 kHz)
                    assert!((0..=1000).contains(&h), "{rate} Hz holds {h} frames");
                }
            }
            assert!(rs.take_error().is_none(), "{rate}");
        }
    }

    #[test]
    fn output_does_not_depend_on_how_the_input_is_split() {
        for rate in [44_100u32, 96_000, 8_000] {
            let input = tone(rate, 997.0, rate as usize / 4, 0.7);
            let whole = run(rate, &input, input.len());
            let small = run(rate, &input, 7);
            let odd = run(rate, &input, 441);
            let n = whole.len().min(small.len()).min(odd.len());
            assert!(n > rate as usize / 5, "{rate}");
            for (a, b) in whole[..n].iter().zip(&small[..n]) {
                assert!((a - b).abs() <= 1e-6, "{rate}: {a} vs {b}");
            }
            for (a, b) in whole[..n].iter().zip(&odd[..n]) {
                assert!((a - b).abs() <= 1e-6, "{rate}: {a} vs {b}");
            }
        }
    }

    #[test]
    fn push_then_flush_matches_push_block() {
        let rate = 44_100;
        let input = tone(rate, 1000.0, 20_000, 0.5);
        let whole = run(rate, &input, 441);
        let mut rs = StereoResampler::new(rate, 48_000);
        let mut out = Vec::new();
        for b in input.chunks(441 * 2) {
            for f in b.chunks(2) {
                rs.push(f[0], f[1], &mut out);
            }
            rs.flush(&mut out);
        }
        assert_eq!(out.len(), whole.len());
        for (a, b) in out.iter().zip(&whole) {
            assert!((a - b).abs() <= 1e-6);
        }
    }

    /// libsamplerate's best converter at the levels it measured on the bench (44.1 kHz:
    /// -149 dB at 1 kHz, -139.5 dB at 20 kHz), with a little room.
    #[test]
    fn a_44k1_source_stays_below_minus_135_db_across_the_band() {
        for hz in [1_000.0, 10_000.0, 19_000.0, 20_000.0] {
            let db = thd_n_db(44_100, hz);
            eprintln!("44.1k source, {hz} Hz: {db:.1} dB");
            assert!(db <= -135.0, "{hz} Hz: {db:.1} dB");
        }
        let db = thd_n_db(44_100, 1_000.0);
        assert!(db <= -145.0, "1 kHz: {db:.1} dB");
    }

    #[test]
    fn other_source_rates_stay_below_minus_120_db() {
        let cases = [
            (88_200u32, 1_000.0),
            (88_200, 19_000.0),
            (96_000, 1_000.0),
            (96_000, 19_000.0),
            (192_000, 5_000.0),
            (22_050, 1_000.0),
            (22_050, 9_000.0),
            (16_000, 3_000.0),
            (8_000, 1_000.0),
            (44_056, 1_000.0),
            (44_056, 15_000.0),
        ];
        for (rate, hz) in cases {
            let db = thd_n_db(rate, hz);
            assert!(db <= -120.0, "{rate} Hz source, {hz} Hz tone: {db:.1} dB");
        }
    }

    #[test]
    fn the_passband_is_flat_to_20khz_within_a_hundredth_of_a_db() {
        for rate in [44_100u32, 96_000, 192_000, 88_200] {
            for hz in [20.0, 1_000.0, 10_000.0, 16_000.0, 19_000.0, 20_000.0] {
                let input = tone(rate, hz, rate as usize / 2, 0.5);
                let out = run(rate, &input, 1024);
                let (amp, _) = fit(&out, hz, 4000);
                let db = 20.0 * (amp / 0.5).log10();
                assert!(db.abs() <= 0.01, "{rate} Hz source, {hz} Hz: {db:.4} dB");
            }
        }
    }

    #[test]
    fn content_above_the_output_band_is_rejected_by_100_db() {
        // a 96 kHz source tone at 30 kHz would alias to 18 kHz; 40 kHz at 192 kHz to 8 kHz
        for (rate, hz) in [
            (96_000u32, 30_000.0),
            (192_000, 40_000.0),
            (96_000, 47_000.0),
        ] {
            let input = tone(rate, hz, rate as usize / 2, 0.5);
            let out = run(rate, &input, 1024);
            let l: Vec<f64> = out.as_chunks::<2>().0.iter().map(|f| f[0] as f64).collect();
            let body = &l[4000..l.len() - 4000];
            let rms = (body.iter().map(|x| x * x).sum::<f64>() / body.len() as f64).sqrt();
            let db = 20.0 * (rms / (0.5 / 2f64.sqrt())).log10();
            assert!(db <= -100.0, "{rate} Hz source, {hz} Hz: {db:.1} dB");
        }
    }

    #[test]
    fn convert_never_grows_its_buffer_for_a_block_it_was_sized_for() {
        for rate in [8_000u32, 44_100, 44_056, 384_000] {
            let mut c = To48k::with_rate(rate, 8192);
            let cap = c.out.capacity();
            let block = vec![0.1f32; 8192 * 2];
            for _ in 0..20 {
                c.convert(rate, &block);
            }
            assert_eq!(c.out.capacity(), cap, "{rate}");
        }
    }

    #[test]
    fn a_rate_change_starts_a_new_converter() {
        let mut c = To48k::new(1024);
        let a = vec![0.25f32; 441 * 2];
        let mut n = 0;
        for _ in 0..20 {
            n += c.convert(44_100, &a).len() / 2;
        }
        // the start is held back, then 480 per 441
        assert!((9_000..9_600).contains(&n), "{n}");
        let b = vec![0.25f32; 480 * 2];
        assert_eq!(c.convert(48_000, &b).len(), 960);
        // 48 kHz in between leaves the 44.1 kHz converter in place
        assert_eq!(c.rate(), 44_100);
        let d = vec![0.25f32; 960 * 2];
        c.convert(96_000, &d);
        assert_eq!(c.rate(), 96_000);
    }

    /// Cost per second of 44.1 kHz stereo in 441-frame blocks. The C is always built optimised,
    /// so this holds in `cargo test` too; the bound only catches a gross regression.
    #[test]
    fn conversion_cost_per_second_of_audio() {
        let rate = 44_100u32;
        let input = tone(rate, 1000.0, rate as usize * 2, 0.5);
        let mut c = To48k::with_rate(rate, 441);
        let t = std::time::Instant::now();
        for b in input.chunks(441 * 2) {
            std::hint::black_box(c.convert(rate, b));
        }
        let per_sec = t.elapsed().as_secs_f64() / 2.0;
        eprintln!(
            "44.1k -> 48k: {:.1} ms per second of audio ({:.0} us per 10 ms block)",
            per_sec * 1e3,
            per_sec * 1e4
        );
        assert!(per_sec < 0.5, "{per_sec:.3} s per second of audio");
    }
}
