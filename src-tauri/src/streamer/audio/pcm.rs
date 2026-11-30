//! Any linear PCM layout to interleaved stereo f32: float32/64, signed or unsigned integers of
//! 1 to 4 bytes (24-bit packed or in a 32-bit container, high- or low-aligned), either byte
//! order, interleaved or one buffer per channel, any channel count. Platform-neutral so the
//! tests run everywhere; macOS maps an ASBD onto it.

pub const OUT_CHANNELS: usize = 2;

const M3DB: f32 = std::f32::consts::FRAC_1_SQRT_2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleKind {
    F32,
    F64,
    /// An integer of `valid_bits` in a `container`-byte word. `aligned_high`: the value sits in
    /// the top bits (low padding); otherwise in the low bits.
    Int {
        container: u8,
        valid_bits: u8,
        aligned_high: bool,
        signed: bool,
    },
}

impl SampleKind {
    pub const I8: Self = Self::int(1, 8, true);
    pub const U8: Self = Self::int(1, 8, false);
    pub const I16: Self = Self::int(2, 16, true);
    pub const I24: Self = Self::int(3, 24, true);
    pub const I32: Self = Self::int(4, 32, true);

    pub const fn int(container: u8, valid_bits: u8, signed: bool) -> Self {
        Self::Int {
            container,
            valid_bits,
            aligned_high: true,
            signed,
        }
    }

    pub fn bytes(self) -> usize {
        match self {
            Self::F32 => 4,
            Self::F64 => 8,
            Self::Int { container, .. } => container as usize,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFormatDesc {
    pub sample_rate: u32,
    pub channels: u16,
    pub kind: SampleKind,
    pub non_interleaved: bool,
    pub big_endian: bool,
    /// Bytes from one frame to the next in an interleaved buffer (`channels * bytes` when
    /// packed; an ASBD may pad frames). Unused for one buffer per channel.
    pub frame_stride: usize,
}

impl AudioFormatDesc {
    /// Packed, native little-endian.
    pub fn new(sample_rate: u32, channels: u16, kind: SampleKind, non_interleaved: bool) -> Self {
        Self {
            sample_rate,
            channels,
            kind,
            non_interleaved,
            big_endian: false,
            frame_stride: channels as usize * kind.bytes(),
        }
    }

    pub fn bytes_per_sample(&self) -> usize {
        self.kind.bytes()
    }

    /// Bytes per frame in one buffer: the frame stride interleaved, one sample per channel buffer.
    pub fn buffer_frame_bytes(&self) -> usize {
        if self.non_interleaved {
            self.bytes_per_sample()
        } else {
            self.frame_stride
        }
    }

    /// Already the encoder's layout apart from the rate: stereo little-endian float32,
    /// interleaved and packed. Copied, not decoded.
    pub fn is_fast_path(&self) -> bool {
        self.channels == 2
            && self.kind == SampleKind::F32
            && !self.non_interleaved
            && !self.big_endian
            && self.frame_stride == 8
    }
}

/// One sample at `off` as f32 in [-1, 1).
#[inline]
fn read_sample(desc: &AudioFormatDesc, b: &[u8], off: usize) -> f32 {
    let be = desc.big_endian;
    match desc.kind {
        SampleKind::F32 => {
            let w = [b[off], b[off + 1], b[off + 2], b[off + 3]];
            if be {
                f32::from_be_bytes(w)
            } else {
                f32::from_le_bytes(w)
            }
        }
        SampleKind::F64 => {
            let mut w = [0u8; 8];
            w.copy_from_slice(&b[off..off + 8]);
            (if be {
                f64::from_be_bytes(w)
            } else {
                f64::from_le_bytes(w)
            }) as f32
        }
        SampleKind::Int {
            container,
            valid_bits,
            aligned_high,
            signed,
        } => {
            let n = container as usize;
            let mut raw = 0u32;
            for i in 0..n {
                let byte = if be { b[off + i] } else { b[off + n - 1 - i] };
                raw = (raw << 8) | byte as u32;
            }
            // move the value's top bit to bit 31; low padding or high garbage falls away
            let top = if aligned_high {
                8 * n as u32
            } else {
                valid_bits.clamp(1, 32) as u32
            };
            let mut v = raw.wrapping_shl(32 - top);
            if top == 32 {
                v = raw;
            }
            if !signed {
                v ^= 0x8000_0000;
            }
            (v as i32) as f32 / 2_147_483_648.0
        }
    }
}

/// BS.775 downmix of `n` channels to (L, R), channel `c` read by `at(c)`. Layouts past 7.1
/// keep the first eight as 7.1 and fold the rest into both sides at -3 dB, averaged.
#[inline]
fn downmix(n: usize, at: impl Fn(usize) -> f32) -> (f32, f32) {
    match n {
        0 => (0.0, 0.0),
        1 => {
            let m = at(0);
            (m, m)
        }
        2 => (at(0), at(1)),
        // FL FR FC
        3 => {
            let c = at(2) * M3DB;
            (at(0) + c, at(1) + c)
        }
        // FL FR BL BR
        4 => (at(0) + at(2) * M3DB, at(1) + at(3) * M3DB),
        // 5.0: FL FR FC SL SR
        5 => {
            let c = at(2) * M3DB;
            (at(0) + c + at(3) * M3DB, at(1) + c + at(4) * M3DB)
        }
        // 5.1: FL FR FC LFE BL BR (LFE dropped)
        6 => {
            let c = at(2) * M3DB;
            (at(0) + c + at(4) * M3DB, at(1) + c + at(5) * M3DB)
        }
        // 6.1: FL FR FC LFE BC SL SR
        7 => {
            let c = at(2) * M3DB;
            let bc = at(4) * 0.5;
            (at(0) + c + bc + at(5) * M3DB, at(1) + c + bc + at(6) * M3DB)
        }
        // 7.1: FL FR FC LFE BL BR SL SR
        _ => {
            let c = at(2) * M3DB;
            let (mut l, mut r) = (
                at(0) + c + (at(4) + at(6)) * M3DB,
                at(1) + c + (at(5) + at(7)) * M3DB,
            );
            if n > 8 {
                let extra = (8..n).map(&at).sum::<f32>() * M3DB / (n - 8) as f32;
                l += extra;
                r += extra;
            }
            (l, r)
        }
    }
}

/// Interleaved source PCM to interleaved stereo f32. Converts `frames` frames, or as many as
/// `src` holds and `out` has room for; returns the f32 count written.
pub fn convert_interleaved(
    src: &[u8],
    frames: usize,
    desc: &AudioFormatDesc,
    out: &mut [f32],
) -> usize {
    let ch = desc.channels as usize;
    let bps = desc.bytes_per_sample();
    let stride = desc.frame_stride.max(ch * bps);
    let frames = frames
        .min(src.len().checked_div(stride).unwrap_or(0))
        .min(out.len() / OUT_CHANNELS);

    if desc.is_fast_path() {
        let n = frames * OUT_CHANNELS;
        for (o, w) in out[..n].iter_mut().zip(src.as_chunks::<4>().0) {
            *o = f32::from_le_bytes(*w).clamp(-1.0, 1.0);
        }
        return n;
    }
    convert_frames(src, frames, stride, desc, out)
}

/// The per-sample path of [`convert_interleaved`], also for frames already bounds-checked.
pub(crate) fn convert_frames(
    src: &[u8],
    frames: usize,
    stride: usize,
    desc: &AudioFormatDesc,
    out: &mut [f32],
) -> usize {
    let ch = desc.channels as usize;
    let bps = desc.bytes_per_sample();
    for f in 0..frames {
        let base = f * stride;
        let (l, r) = downmix(ch, |c| read_sample(desc, src, base + c * bps));
        out[2 * f] = l.clamp(-1.0, 1.0);
        out[2 * f + 1] = r.clamp(-1.0, 1.0);
    }
    frames * OUT_CHANNELS
}

/// One buffer per channel (`planes` of them, `plane(c)` the bytes of channel `c`) to
/// interleaved stereo f32. Stops at the shortest plane or `out`'s room; returns f32 written.
pub fn convert_planes<'a>(
    planes: usize,
    plane: impl Fn(usize) -> &'a [u8],
    frames: usize,
    desc: &AudioFormatDesc,
    out: &mut [f32],
) -> usize {
    let ch = planes.min(desc.channels.max(1) as usize);
    let bps = desc.bytes_per_sample();
    let mut frames = frames.min(out.len() / OUT_CHANNELS);
    for c in 0..ch {
        frames = frames.min(plane(c).len() / bps);
    }
    for f in 0..frames {
        let off = f * bps;
        let (l, r) = downmix(ch, |c| read_sample(desc, plane(c), off));
        out[2 * f] = l.clamp(-1.0, 1.0);
        out[2 * f + 1] = r.clamp(-1.0, 1.0);
    }
    frames * OUT_CHANNELS
}

/// [`convert_planes`] over a slice of planes.
pub fn convert_planar(
    planes: &[&[u8]],
    frames: usize,
    desc: &AudioFormatDesc,
    out: &mut [f32],
) -> usize {
    convert_planes(planes.len(), |c| planes[c], frames, desc, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le(desc: AudioFormatDesc) -> AudioFormatDesc {
        desc
    }

    fn be(mut desc: AudioFormatDesc) -> AudioFormatDesc {
        desc.big_endian = true;
        desc
    }

    /// Encodes `v` (in [-1, 1)) the way a device would for `kind`.
    fn encode(kind: SampleKind, big: bool, v: f64) -> Vec<u8> {
        let mut bytes = match kind {
            SampleKind::F32 => (v as f32).to_le_bytes().to_vec(),
            SampleKind::F64 => v.to_le_bytes().to_vec(),
            SampleKind::Int {
                container,
                valid_bits,
                aligned_high,
                signed,
            } => {
                let n = container as usize;
                let q = (v * (1i64 << (valid_bits - 1)) as f64).round() as i64;
                let q = q.clamp(-(1i64 << (valid_bits - 1)), (1i64 << (valid_bits - 1)) - 1);
                let mut u = if signed {
                    q
                } else {
                    q + (1i64 << (valid_bits - 1))
                } as u64
                    & ((1u64 << valid_bits) - 1);
                if aligned_high {
                    u <<= 8 * n as u32 - valid_bits as u32;
                } else if signed && q < 0 {
                    // sign-extend into the container's high bits, as a low-aligned writer does
                    u |= !((1u64 << valid_bits) - 1) & ((1u64 << (8 * n)) - 1);
                }
                (0..n).map(|i| (u >> (8 * i)) as u8).collect()
            }
        };
        if big {
            bytes.reverse();
        }
        bytes
    }

    fn kinds() -> Vec<(SampleKind, f64)> {
        vec![
            (SampleKind::F32, 1e-7),
            (SampleKind::F64, 1e-7),
            (SampleKind::I8, 1.0 / 128.0),
            (SampleKind::U8, 1.0 / 128.0),
            (SampleKind::I16, 1.0 / 32768.0),
            (SampleKind::int(2, 16, false), 1.0 / 32768.0),
            (SampleKind::I24, 1.0 / 8_388_608.0),
            (SampleKind::int(4, 24, true), 1.0 / 8_388_608.0),
            (
                SampleKind::Int {
                    container: 4,
                    valid_bits: 24,
                    aligned_high: false,
                    signed: true,
                },
                1.0 / 8_388_608.0,
            ),
            (
                SampleKind::Int {
                    container: 4,
                    valid_bits: 20,
                    aligned_high: false,
                    signed: true,
                },
                1.0 / 524_288.0,
            ),
            (SampleKind::I32, 1e-7),
        ]
    }

    #[test]
    fn every_sample_format_decodes_to_the_reference_in_both_byte_orders() {
        let values = [0.0, 0.5, -0.5, 0.999, -1.0, 0.123_456, -0.000_1];
        for (kind, tol) in kinds() {
            for big in [false, true] {
                for &v in &values {
                    let mut src = encode(kind, big, v);
                    src.extend(encode(kind, big, -v * 0.5));
                    let d = AudioFormatDesc::new(48_000, 2, kind, false);
                    let d = if big { be(d) } else { le(d) };
                    let mut out = [0.0f32; 2];
                    assert_eq!(convert_interleaved(&src, 1, &d, &mut out), 2);
                    assert!(
                        (out[0] as f64 - v).abs() <= tol * 1.01 + 1e-9,
                        "{kind:?} big={big} {v}: {}",
                        out[0]
                    );
                    assert!(
                        (out[1] as f64 + v * 0.5).abs() <= tol * 1.01 + 1e-9,
                        "{kind:?} big={big} {}: {}",
                        -v * 0.5,
                        out[1]
                    );
                }
            }
        }
    }

    #[test]
    fn planar_matches_interleaved() {
        for (kind, _) in kinds() {
            let vals = [0.25, -0.75, 0.5];
            let planes: Vec<Vec<u8>> = vals.iter().map(|&v| encode(kind, false, v)).collect();
            let inter: Vec<u8> = planes.concat();
            let mut a = [0.0f32; 2];
            let mut b = [0.0f32; 2];
            convert_interleaved(
                &inter,
                1,
                &AudioFormatDesc::new(48_000, 3, kind, false),
                &mut a,
            );
            let refs: Vec<&[u8]> = planes.iter().map(|p| p.as_slice()).collect();
            convert_planar(
                &refs,
                1,
                &AudioFormatDesc::new(48_000, 3, kind, true),
                &mut b,
            );
            assert_eq!(a, b, "{kind:?}");
        }
    }

    #[test]
    fn a_padded_frame_stride_is_honoured() {
        let mut d = AudioFormatDesc::new(48_000, 2, SampleKind::I16, false);
        d.frame_stride = 6;
        let src: Vec<u8> = [
            encode(SampleKind::I16, false, 0.5),
            encode(SampleKind::I16, false, -0.5),
            vec![0xAA, 0xBB],
        ]
        .concat()
        .repeat(2);
        let mut out = [0.0f32; 4];
        assert_eq!(convert_interleaved(&src, 2, &d, &mut out), 4);
        assert_eq!(out, [0.5, -0.5, 0.5, -0.5]);
    }

    #[test]
    fn every_channel_count_downmixes_without_losing_the_front_pair() {
        for ch in 1..=24usize {
            let mut vals = vec![0.0f64; ch];
            vals[0] = 0.4;
            if ch > 1 {
                vals[1] = -0.4;
            }
            let planes: Vec<Vec<u8>> = vals
                .iter()
                .map(|&v| encode(SampleKind::F32, false, v))
                .collect();
            let refs: Vec<&[u8]> = planes.iter().map(|p| p.as_slice()).collect();
            let mut out = [0.0f32; 2];
            let d = AudioFormatDesc::new(48_000, ch as u16, SampleKind::F32, true);
            assert_eq!(convert_planar(&refs, 1, &d, &mut out), 2, "{ch}");
            let want_r = if ch == 1 { 0.4 } else { -0.4 };
            assert!(
                (out[0] - 0.4).abs() < 1e-6 && (out[1] - want_r).abs() < 1e-6,
                "{ch}: {out:?}"
            );
            // a channel past the eighth still reaches the output
            if ch > 8 {
                let mut v2 = vec![0.0f64; ch];
                v2[ch - 1] = 0.5;
                let p2: Vec<Vec<u8>> = v2
                    .iter()
                    .map(|&v| encode(SampleKind::F32, false, v))
                    .collect();
                let r2: Vec<&[u8]> = p2.iter().map(|p| p.as_slice()).collect();
                convert_planar(&r2, 1, &d, &mut out);
                assert!(out[0] > 0.0 && out[1] > 0.0, "{ch}: {out:?}");
            }
        }
    }

    #[test]
    fn output_room_and_short_input_bound_the_conversion() {
        let d = AudioFormatDesc::new(48_000, 2, SampleKind::F32, false);
        let src = vec![0u8; 8 * 100];
        let mut out = [0.0f32; 20];
        assert_eq!(convert_interleaved(&src, 100, &d, &mut out), 20);
        let mut big = vec![0.0f32; 1000];
        assert_eq!(
            convert_interleaved(&src[..8 * 7 + 3], 100, &d, &mut big),
            14
        );
        let a = vec![0u8; 4 * 10];
        let b = vec![0u8; 4 * 6];
        let dp = AudioFormatDesc::new(48_000, 2, SampleKind::F32, true);
        assert_eq!(convert_planar(&[&a, &b], 10, &dp, &mut big), 12);
    }

    #[test]
    fn the_float_fast_path_clamps_and_ignores_the_rate() {
        let d = AudioFormatDesc::new(44_100, 2, SampleKind::F32, false);
        assert!(d.is_fast_path());
        let src: Vec<u8> = [1.5f32, -0.25]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let mut out = [0.0f32; 2];
        convert_interleaved(&src, 1, &d, &mut out);
        assert_eq!(out, [1.0, -0.25]);
        let mut slow = [0.0f32; 2];
        convert_frames(&src, 1, 8, &d, &mut slow);
        assert_eq!(out, slow);
        assert!(!be(d).is_fast_path());
    }
}
