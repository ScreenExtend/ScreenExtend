//! Rate conversion to the 48 kHz the Opus encoder runs at.
//!
//! Capture that cannot get 48 kHz from the system (a Windows endpoint refusing
//! `AUTOCONVERTPCM`, a macOS output device that stays at 44.1 kHz, ScreenCaptureKit ignoring
//! `setSampleRate:`) runs at the device's own rate, while the encoder and every timestamp
//! downstream assume 48 kHz (unconverted, 44.1 kHz plays 8.8 % fast).
//!
//! A polyphase windowed-sinc (Kaiser) filter at the exact rational ratio. Resampling is not
//! mathematically lossless; the design target is error below 24-bit noise in the audio band:
//! flat to 20 kHz (or 0.4535 x the lower rate), 120 dB stopband, measured SNR above 110 dB.
//! 48 kHz in is passed through bit-exact.

/// Stopband attenuation the filter is designed for, in dB.
const ATTENUATION_DB: f64 = 120.0;
/// Above this many phases the table holds `INTERP_PHASES` rows and interpolates between them
/// (an odd rate like 44056 Hz reduces to 6000:5507).
const MAX_EXACT_PHASES: u64 = 4096;
const INTERP_PHASES: u64 = 4096;
/// Input frames the history holds beyond the filter span; a longer block is taken in pieces.
const CHUNK_FRAMES: usize = 1024;

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// Zeroth-order modified Bessel function of the first kind, by its power series.
fn bessel_i0(x: f64) -> f64 {
    let q = x * x / 4.0;
    let (mut sum, mut term, mut k) = (1.0f64, 1.0f64, 1.0f64);
    loop {
        term *= q / (k * k);
        sum += term;
        if term < sum * 1e-17 {
            return sum;
        }
        k += 1.0;
    }
}

fn sinc(x: f64) -> f64 {
    if x.abs() < 1e-12 {
        1.0
    } else {
        let px = std::f64::consts::PI * x;
        px.sin() / px
    }
}

/// Both channels' dot products against one coefficient row: `(c . l, c . r)`. All three
/// slices have the same length, a multiple of 8.
type Kernel = unsafe fn(&[f32], &[f32], &[f32]) -> (f32, f32);

/// Eight running sums per channel, a shape LLVM vectorises without fast-math (SSE2 on x86_64).
fn dot2_portable(c: &[f32], l: &[f32], r: &[f32]) -> (f32, f32) {
    let (mut al, mut ar) = ([0.0f32; 8], [0.0f32; 8]);
    let (c, l, r) = (
        c.as_chunks::<8>().0,
        l.as_chunks::<8>().0,
        r.as_chunks::<8>().0,
    );
    for ((c, l), r) in c.iter().zip(l).zip(r) {
        for i in 0..8 {
            al[i] += c[i] * l[i];
            ar[i] += c[i] * r[i];
        }
    }
    let h = |a: [f32; 8]| (a[0] + a[4]) + (a[1] + a[5]) + ((a[2] + a[6]) + (a[3] + a[7]));
    (h(al), h(ar))
}

/// AVX2 + FMA: 8 lanes, each coefficient load feeds both channels, two accumulators per
/// channel to cover the FMA latency.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot2_avx2(c: &[f32], l: &[f32], r: &[f32]) -> (f32, f32) {
    use std::arch::x86_64::*;
    let n = c.len();
    let (pc, pl, pr) = (c.as_ptr(), l.as_ptr(), r.as_ptr());
    let (mut l0, mut l1, mut r0, mut r1) = (
        _mm256_setzero_ps(),
        _mm256_setzero_ps(),
        _mm256_setzero_ps(),
        _mm256_setzero_ps(),
    );
    let mut i = 0;
    // SAFETY: every load reads 8 floats at `i < n` with `n` a multiple of 8
    unsafe {
        while i + 16 <= n {
            let (ca, cb) = (_mm256_loadu_ps(pc.add(i)), _mm256_loadu_ps(pc.add(i + 8)));
            l0 = _mm256_fmadd_ps(ca, _mm256_loadu_ps(pl.add(i)), l0);
            r0 = _mm256_fmadd_ps(ca, _mm256_loadu_ps(pr.add(i)), r0);
            l1 = _mm256_fmadd_ps(cb, _mm256_loadu_ps(pl.add(i + 8)), l1);
            r1 = _mm256_fmadd_ps(cb, _mm256_loadu_ps(pr.add(i + 8)), r1);
            i += 16;
        }
        if i < n {
            let ca = _mm256_loadu_ps(pc.add(i));
            l0 = _mm256_fmadd_ps(ca, _mm256_loadu_ps(pl.add(i)), l0);
            r0 = _mm256_fmadd_ps(ca, _mm256_loadu_ps(pr.add(i)), r0);
        }
        let sum = |v: __m256| {
            let q = _mm_add_ps(_mm256_castps256_ps128(v), _mm256_extractf128_ps(v, 1));
            let d = _mm_add_ps(q, _mm_movehl_ps(q, q));
            _mm_cvtss_f32(_mm_add_ss(d, _mm_shuffle_ps(d, d, 1)))
        };
        (sum(_mm256_add_ps(l0, l1)), sum(_mm256_add_ps(r0, r1)))
    }
}

/// NEON (baseline on aarch64): 4 lanes, fused multiply-add, two accumulators per channel.
#[cfg(target_arch = "aarch64")]
unsafe fn dot2_neon(c: &[f32], l: &[f32], r: &[f32]) -> (f32, f32) {
    use std::arch::aarch64::*;
    let n = c.len();
    let (pc, pl, pr) = (c.as_ptr(), l.as_ptr(), r.as_ptr());
    // SAFETY: every load reads 4 floats at `i < n` with `n` a multiple of 8
    unsafe {
        let (mut l0, mut l1, mut r0, mut r1) = (
            vdupq_n_f32(0.0),
            vdupq_n_f32(0.0),
            vdupq_n_f32(0.0),
            vdupq_n_f32(0.0),
        );
        let mut i = 0;
        while i < n {
            let (ca, cb) = (vld1q_f32(pc.add(i)), vld1q_f32(pc.add(i + 4)));
            l0 = vfmaq_f32(l0, ca, vld1q_f32(pl.add(i)));
            r0 = vfmaq_f32(r0, ca, vld1q_f32(pr.add(i)));
            l1 = vfmaq_f32(l1, cb, vld1q_f32(pl.add(i + 4)));
            r1 = vfmaq_f32(r1, cb, vld1q_f32(pr.add(i + 4)));
            i += 8;
        }
        (vaddvq_f32(vaddq_f32(l0, l1)), vaddvq_f32(vaddq_f32(r0, r1)))
    }
}

/// The fastest kernel this CPU runs, picked once per converter.
fn pick_kernel() -> Kernel {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
        return dot2_avx2;
    }
    #[cfg(target_arch = "aarch64")]
    {
        return dot2_neon;
    }
    #[allow(unreachable_code)]
    dot2_portable
}

/// A streaming rate converter for interleaved stereo.
///
/// Output frame `n` is the band-limited input at `n * src / dst - taps / 2` input frames: a fixed
/// delay of half the filter (about 1 ms at 44.1 kHz), and `ceil(frames_in * dst / src)` frames
/// out from the start, so a long run never drifts from the exact ratio. No allocation after
/// construction.
#[derive(Debug, Clone)]
pub struct StereoResampler {
    /// `dst / g` and `src / g`: output frame `n` sits at input `n * down / up`.
    up: u64,
    down: u64,
    /// Filter length, a multiple of 8; 0 for a pass-through.
    taps: usize,
    /// One row of `taps` coefficients per phase (`interp`: `INTERP_PHASES + 1` rows).
    rows: Box<[f32]>,
    interp: bool,
    kernel: Kernel,
    hl: Vec<f32>,
    hr: Vec<f32>,
    /// Absolute history index of `hl[0]`.
    base: u64,
    /// Window start and phase of the next output frame.
    s: u64,
    p: u64,
}

impl StereoResampler {
    pub fn new(src_rate: u32, dst_rate: u32) -> Self {
        let (src, dst) = (src_rate.max(1) as u64, dst_rate.max(1) as u64);
        if src == dst {
            return Self {
                up: 1,
                down: 1,
                taps: 0,
                rows: Box::new([]),
                interp: false,
                kernel: dot2_portable,
                hl: Vec::new(),
                hr: Vec::new(),
                base: 0,
                s: 0,
                p: 0,
            };
        }
        let g = gcd(src, dst);
        let (up, down) = (dst / g, src / g);

        // flat to 20 kHz where the lower rate allows; the transition ends at the mirror image
        // of the passband edge, so aliases and images land above it, never inside it
        let low = src.min(dst) as f64;
        let pass = (low * 0.4535).min(20_000.0);
        let width = (low - 2.0 * pass).max(low * 0.02);
        let cutoff = low / 2.0 / src as f64;
        let dw = 2.0 * std::f64::consts::PI * width / src as f64;
        let n = ((ATTENUATION_DB - 7.95) / (2.285 * dw)).ceil() as usize + 1;
        let taps = n.div_ceil(8).max(1) * 8;
        let beta = 0.1102 * (ATTENUATION_DB - 8.7);
        let half = taps as f64 / 2.0;
        let i0b = bessel_i0(beta);

        let interp = up > MAX_EXACT_PHASES;
        let nrows = if interp {
            INTERP_PHASES as usize + 1
        } else {
            up as usize
        };
        let mut rows = vec![0.0f32; nrows * taps].into_boxed_slice();
        let mut row = vec![0.0f64; taps];
        for (r, dst_row) in rows.chunks_exact_mut(taps).enumerate() {
            let frac = if interp {
                r as f64 / INTERP_PHASES as f64
            } else {
                r as f64 / up as f64
            };
            let mut sum = 0.0;
            for (k, c) in row.iter_mut().enumerate() {
                let t = k as f64 - half + 1.0 - frac;
                let x = t / half;
                *c = if x.abs() >= 1.0 {
                    0.0
                } else {
                    let w = bessel_i0(beta * (1.0 - x * x).sqrt()) / i0b;
                    2.0 * cutoff * sinc(2.0 * cutoff * t) * w
                };
                sum += *c;
            }
            // every phase passes DC at exactly unity
            for (d, c) in dst_row.iter_mut().zip(row.iter()) {
                *d = (c / sum) as f32;
            }
        }

        let mut rs = Self {
            up,
            down,
            taps,
            rows,
            interp,
            kernel: pick_kernel(),
            hl: Vec::with_capacity(taps + CHUNK_FRAMES),
            hr: Vec::with_capacity(taps + CHUNK_FRAMES),
            base: 0,
            s: 0,
            p: 0,
        };
        rs.reset();
        rs
    }

    /// Whether this converter copies its input unchanged.
    pub fn is_pass_through(&self) -> bool {
        self.taps == 0
    }

    /// The filter's delay in input frames.
    pub fn delay_frames(&self) -> usize {
        self.taps / 2
    }

    /// Output frames `frames` more input frames will produce, at most.
    pub fn max_output_frames(&self, frames: usize) -> usize {
        (frames as u64 * self.up).div_ceil(self.down) as usize + 1
    }

    /// Feed one source frame; push every output frame it completes.
    #[inline]
    pub fn push(&mut self, l: f32, r: f32, out: &mut Vec<f32>) {
        self.push_block(&[l, r], out);
    }

    /// Feed interleaved stereo; push every output frame it completes.
    pub fn push_block(&mut self, block: &[f32], out: &mut Vec<f32>) {
        if self.is_pass_through() {
            out.extend_from_slice(block);
            return;
        }
        let mut frames = block.as_chunks::<2>().0.iter();
        loop {
            let room = self.hl.capacity() - self.hl.len();
            if room == 0 {
                self.compact();
                continue;
            }
            let mut took = 0;
            for f in frames.by_ref().take(room) {
                self.hl.push(f[0]);
                self.hr.push(f[1]);
                took += 1;
            }
            if took == 0 {
                return;
            }
            self.emit(out);
        }
    }

    /// Feed `frames` frames of digital silence.
    pub fn push_silence(&mut self, frames: usize, out: &mut Vec<f32>) {
        if self.is_pass_through() {
            out.resize(out.len() + frames * 2, 0.0);
            return;
        }
        let mut left = frames;
        while left > 0 {
            let room = self.hl.capacity() - self.hl.len();
            if room == 0 {
                self.compact();
                continue;
            }
            let n = room.min(left);
            self.hl.resize(self.hl.len() + n, 0.0);
            self.hr.resize(self.hr.len() + n, 0.0);
            left -= n;
            self.emit(out);
        }
    }

    /// Forget the history, so a gap in the source is not bridged by the filter.
    pub fn reset(&mut self) {
        if self.is_pass_through() {
            return;
        }
        self.hl.clear();
        self.hr.clear();
        // the window of output 0 reaches `taps - 1` frames before the first input
        self.hl.resize(self.taps - 1, 0.0);
        self.hr.resize(self.taps - 1, 0.0);
        self.base = 0;
        self.s = 0;
        self.p = 0;
    }

    /// Drop the history no future output frame reads. Moves fewer than `taps` frames.
    fn compact(&mut self) {
        let drop = (self.s - self.base) as usize;
        self.hl.drain(..drop);
        self.hr.drain(..drop);
        self.base = self.s;
    }

    fn emit(&mut self, out: &mut Vec<f32>) {
        let taps = self.taps;
        let end = self.base + self.hl.len() as u64;
        while self.s + taps as u64 <= end {
            let at = (self.s - self.base) as usize;
            let (xl, xr) = (&self.hl[at..at + taps], &self.hr[at..at + taps]);
            let (l, r) = if self.interp {
                let x = self.p as f64 * INTERP_PHASES as f64 / self.up as f64;
                let q = x as usize;
                let t = (x - q as f64) as f32;
                let a = &self.rows[q * taps..(q + 1) * taps];
                let b = &self.rows[(q + 1) * taps..(q + 2) * taps];
                // SAFETY: the kernel was picked for this CPU; rows and windows are `taps` long
                let ((la, ra), (lb, rb)) =
                    unsafe { ((self.kernel)(a, xl, xr), (self.kernel)(b, xl, xr)) };
                (la + (lb - la) * t, ra + (rb - ra) * t)
            } else {
                let c = &self.rows[self.p as usize * taps..(self.p as usize + 1) * taps];
                // SAFETY: as above
                unsafe { (self.kernel)(c, xl, xr) }
            };
            out.push(l);
            out.push(r);
            self.p += self.down;
            self.s += self.p / self.up;
            self.p %= self.up;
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
    /// `max_frames`: the largest block a callback hands over. The filter for a rate is built on
    /// its first block; [`To48k::with_rate`] builds it now.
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
        let need = rs.max_output_frames(self.max_frames) * 2;
        if self.out.capacity() < need {
            self.out = Vec::with_capacity(need);
        }
        self.rs = Some(rs);
    }

    /// `block` (interleaved stereo at `rate`) at 48 kHz. A new rate starts a new filter.
    pub fn convert<'a>(&'a mut self, rate: u32, block: &'a [f32]) -> &'a [f32] {
        // 48 kHz passes without disturbing a filter built for another rate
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

    /// The rate the filter is built for (48000: none).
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

    fn run(rate: u32, input: &[f32], block_frames: usize) -> (Vec<f32>, usize) {
        let mut rs = StereoResampler::new(rate, 48_000);
        let delay = rs.delay_frames();
        let mut out = Vec::new();
        for b in input.chunks(block_frames * 2) {
            rs.push_block(b, &mut out);
        }
        (out, delay)
    }

    /// Least-squares fit of `a sin + b cos` at `hz` to the left channel, skipping the edges.
    /// Returns (amplitude, phase, residual RMS).
    fn fit(out: &[f32], hz: f64, skip: usize) -> (f64, f64, f64) {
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
        let rms = (e / range.len() as f64).sqrt();
        ((a * a + b * b).sqrt(), b.atan2(a), rms)
    }

    fn snr_db(rate: u32, hz: f64) -> f64 {
        let input = tone(rate, hz, rate as usize, 0.5);
        let (out, _) = run(rate, &input, 480);
        let (amp, _, rms) = fit(&out, hz, 2000);
        20.0 * ((amp / 2f64.sqrt()) / rms).log10()
    }

    #[test]
    fn every_kernel_matches_the_portable_one() {
        let n = 96;
        let c: Vec<f32> = (0..n)
            .map(|i| ((i * 7) % 13) as f32 * 0.01 - 0.06)
            .collect();
        let l: Vec<f32> = (0..n).map(|i| (i as f32 * 0.31).sin()).collect();
        let r: Vec<f32> = (0..n).map(|i| (i as f32 * 0.17).cos()).collect();
        let want = super::dot2_portable(&c, &l, &r);
        // SAFETY: the picked kernel runs on this CPU
        let got = unsafe { super::pick_kernel()(&c, &l, &r) };
        assert!(
            (want.0 - got.0).abs() < 1e-5 && (want.1 - got.1).abs() < 1e-5,
            "{want:?} {got:?}"
        );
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

    #[test]
    fn frame_counts_follow_the_exact_ratio_over_a_long_run() {
        for rate in [
            8_000u32, 11_025, 16_000, 22_050, 32_000, 44_100, 44_056, 88_200, 96_000, 176_400,
            192_000, 384_000,
        ] {
            let mut rs = StereoResampler::new(rate, 48_000);
            let mut out = Vec::new();
            let mut fed = 0u64;
            // uneven wakes, as a device delivers them
            let blocks = [441usize, 512, 1, 4096, 333, 2048, 7];
            let mut i = 0;
            while fed < rate as u64 * 3 {
                let n = blocks[i % blocks.len()];
                rs.push_silence(n, &mut out);
                fed += n as u64;
                i += 1;
                let want = (fed * 48_000).div_ceil(rate as u64);
                assert_eq!(out.len() as u64 / 2, want, "{rate} Hz after {fed} frames");
            }
        }
    }

    #[test]
    fn output_does_not_depend_on_how_the_input_is_split() {
        for rate in [44_100u32, 96_000, 44_056, 8_000] {
            let input = tone(rate, 997.0, rate as usize / 4, 0.7);
            let (whole, _) = run(rate, &input, input.len());
            let (single, _) = run(rate, &input, 1);
            let (odd, _) = run(rate, &input, 333);
            assert_eq!(whole, single, "{rate}");
            assert_eq!(whole, odd, "{rate}");
        }
    }

    #[test]
    fn a_1khz_tone_at_44k1_comes_out_cleaner_than_110_db() {
        let snr = snr_db(44_100, 1000.0);
        assert!(snr >= 110.0, "{snr:.1} dB");
    }

    #[test]
    fn tones_across_the_band_and_rates_stay_above_105_db() {
        let cases = [
            (44_100u32, 100.0),
            (44_100, 10_000.0),
            (44_100, 15_000.0),
            (44_100, 19_000.0),
            (88_200, 1_000.0),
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
            let snr = snr_db(rate, hz);
            assert!(snr >= 105.0, "{rate} Hz source, {hz} Hz tone: {snr:.1} dB");
        }
    }

    #[test]
    fn the_passband_is_flat_to_20khz_within_a_hundredth_of_a_db() {
        for rate in [44_100u32, 96_000, 192_000, 88_200] {
            for hz in [20.0, 1_000.0, 10_000.0, 16_000.0, 19_000.0, 20_000.0] {
                let input = tone(rate, hz, rate as usize / 2, 0.5);
                let (out, _) = run(rate, &input, 1024);
                let (amp, _, _) = fit(&out, hz, 2000);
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
            let (out, _) = run(rate, &input, 1024);
            let l: Vec<f64> = out.as_chunks::<2>().0.iter().map(|f| f[0] as f64).collect();
            let body = &l[2000..l.len() - 2000];
            let rms = (body.iter().map(|x| x * x).sum::<f64>() / body.len() as f64).sqrt();
            let db = 20.0 * (rms / (0.5 / 2f64.sqrt())).log10();
            assert!(db <= -100.0, "{rate} Hz source, {hz} Hz: {db:.1} dB");
        }
    }

    #[test]
    fn the_delay_is_half_the_filter() {
        let rate = 44_100;
        let hz = 1000.0;
        let input = tone(rate, hz, rate as usize / 2, 0.5);
        let (out, delay) = run(rate, &input, 512);
        let (_, phase, _) = fit(&out, hz, 2000);
        // out[n] = sin(w (n / 48000 - delay / 44100)) => phase = -w * delay / 44100
        let want = -2.0 * PI * hz * delay as f64 / rate as f64;
        let d = (phase - want).rem_euclid(2.0 * PI);
        assert!(d.min(2.0 * PI - d) < 1e-4, "{phase} vs {want}");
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
    fn a_rate_change_starts_a_new_filter() {
        let mut c = To48k::new(1024);
        let a = vec![0.25f32; 441 * 2];
        let n = c.convert(44_100, &a).len();
        assert_eq!(n / 2, 480);
        let b = vec![0.25f32; 480 * 2];
        assert_eq!(c.convert(48_000, &b).len(), 960);
        // 48 kHz in between leaves the 44.1 kHz filter in place
        assert_eq!(c.rate(), 44_100);
        let d = vec![0.25f32; 960 * 2];
        assert_eq!(c.convert(96_000, &d).len() / 2, 480);
    }

    /// Cost per second of 44.1 kHz stereo. Unoptimised in `cargo test`; the bound only catches
    /// a gross regression, the release number is far lower.
    #[test]
    fn conversion_cost_per_second_of_audio() {
        let rate = 44_100u32;
        let input = tone(rate, 1000.0, rate as usize * 2, 0.5);
        let mut c = To48k::with_rate(rate, 512);
        let t = std::time::Instant::now();
        for b in input.chunks(512 * 2) {
            std::hint::black_box(c.convert(rate, b));
        }
        let per_sec = t.elapsed().as_secs_f64() / 2.0;
        eprintln!("44.1k -> 48k: {:.3} ms per second of audio", per_sec * 1e3);
        assert!(per_sec < 0.5, "{per_sec:.3} s per second of audio");
    }
}
