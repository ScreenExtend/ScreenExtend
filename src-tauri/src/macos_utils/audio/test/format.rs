use objc2_core_audio_types::{
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsPacked,
    kAudioFormatLinearPCM, AudioStreamBasicDescription,
};

use crate::macos_utils::audio::format::{
    convert_interleaved, convert_planar, parse_asbd, AudioFormatDesc, SampleKind,
};

const M3DB: f32 = std::f32::consts::FRAC_1_SQRT_2;

fn asbd(
    rate: f64,
    channels: u32,
    flags: u32,
    bits: u32,
    interleaved_bytes_per_frame: u32,
) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        mSampleRate: rate,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: flags,
        mBytesPerPacket: interleaved_bytes_per_frame,
        mFramesPerPacket: 1,
        mBytesPerFrame: interleaved_bytes_per_frame,
        mChannelsPerFrame: channels,
        mBitsPerChannel: bits,
        mReserved: 0,
    }
}

fn f32_bytes(vals: &[f32]) -> Vec<u8> {
    vals.iter().flat_map(|v| v.to_le_bytes()).collect()
}

#[test]
fn parses_sck_planar_float_stereo() {
    let a = asbd(
        48000.0,
        2,
        kAudioFormatFlagIsFloat | kAudioFormatFlagIsNonInterleaved,
        32,
        4,
    );
    let d = parse_asbd(&a).unwrap();
    assert_eq!(d.sample_rate, 48000);
    assert_eq!(d.channels, 2);
    assert_eq!(d.kind, SampleKind::F32);
    assert!(d.non_interleaved);
    assert!(!d.is_fast_path()); // planar is not the interleaved fast path
}

#[test]
fn parses_interleaved_float_stereo_fast_path() {
    let a = asbd(
        48000.0,
        2,
        kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
        32,
        8,
    );
    let d = parse_asbd(&a).unwrap();
    assert!(d.is_fast_path());
}

#[test]
fn interleaved_stereo_f32_passthrough() {
    let d = AudioFormatDesc::new(48000, 2, SampleKind::F32, false);
    let src = f32_bytes(&[0.25, -0.5, 0.75, -1.0]);
    let mut out = [0.0f32; 4];
    let n = convert_interleaved(&src, 2, &d, &mut out);
    assert_eq!(n, 4);
    assert_eq!(out, [0.25, -0.5, 0.75, -1.0]);
}

#[test]
fn interleaved_mono_duplicates_to_stereo() {
    let d = AudioFormatDesc::new(48000, 1, SampleKind::F32, false);
    let src = f32_bytes(&[0.3, -0.6]);
    let mut out = [0.0f32; 4];
    let n = convert_interleaved(&src, 2, &d, &mut out);
    assert_eq!(n, 4);
    assert_eq!(out, [0.3, 0.3, -0.6, -0.6]);
}

#[test]
fn i16_scales_by_32768_not_32767() {
    let d = AudioFormatDesc::new(48000, 2, SampleKind::I16, false);
    let mut src = Vec::new();
    src.extend_from_slice(&i16::MIN.to_le_bytes()); // L = -1.0
    src.extend_from_slice(&i16::MAX.to_le_bytes()); // R ~ 0.99997
    let mut out = [0.0f32; 2];
    let n = convert_interleaved(&src, 1, &d, &mut out);
    assert_eq!(n, 2);
    assert!((out[0] - -1.0).abs() < 1e-6);
    assert!((out[1] - (32767.0 / 32768.0)).abs() < 1e-6);
}

#[test]
fn downmix_5_1_uses_bs775_coefficients() {
    // 5.1 order: FL, FR, FC, LFE, BL, BR; LFE dropped, FC/BL/BR at -3 dB
    let d = AudioFormatDesc::new(48000, 6, SampleKind::F32, false);
    let (fl, fr, fc, lfe, bl, br) = (0.1f32, 0.2, 0.4, 0.9, 0.05, 0.06);
    let src = f32_bytes(&[fl, fr, fc, lfe, bl, br]);
    let mut out = [0.0f32; 2];
    convert_interleaved(&src, 1, &d, &mut out);
    let want_l = (fl + fc * M3DB + bl * M3DB).clamp(-1.0, 1.0);
    let want_r = (fr + fc * M3DB + br * M3DB).clamp(-1.0, 1.0);
    assert!((out[0] - want_l).abs() < 1e-6, "L {} vs {}", out[0], want_l);
    assert!((out[1] - want_r).abs() < 1e-6, "R {} vs {}", out[1], want_r);
}

#[test]
fn clamps_out_of_range_sums() {
    // quad where the back channels push the sum past 1.0: must clamp, not wrap
    let d = AudioFormatDesc::new(48000, 4, SampleKind::F32, false);
    let src = f32_bytes(&[0.9, 0.9, 0.9, 0.9]);
    let mut out = [0.0f32; 2];
    convert_interleaved(&src, 1, &d, &mut out);
    assert_eq!(out[0], 1.0);
    assert_eq!(out[1], 1.0);
}

#[test]
fn planar_stereo_f32_interleaves() {
    // two separate channel planes (the SCK layout)
    let d = AudioFormatDesc::new(48000, 2, SampleKind::F32, true);
    let left = f32_bytes(&[0.1, 0.2, 0.3]);
    let right = f32_bytes(&[-0.1, -0.2, -0.3]);
    let planes: [&[u8]; 2] = [&left, &right];
    let mut out = [0.0f32; 6];
    let n = convert_planar(&planes, 3, &d, &mut out);
    assert_eq!(n, 6);
    assert_eq!(out, [0.1, -0.1, 0.2, -0.2, 0.3, -0.3]);
}

#[test]
fn parse_rejects_compressed_audio_and_reads_unsigned_pcm() {
    let mut a = asbd(48000.0, 2, kAudioFormatFlagIsFloat, 32, 8);
    a.mFormatID = u32::from_be_bytes(*b"aac ");
    assert!(parse_asbd(&a).is_err());
    // no float flag, no signed flag: unsigned integers
    let d = parse_asbd(&asbd(48000.0, 2, kAudioFormatFlagIsPacked, 8, 2)).unwrap();
    assert_eq!(d.kind, SampleKind::U8);
}

#[test]
fn parses_every_integer_layout_coreaudio_describes() {
    use objc2_core_audio_types::{
        kAudioFormatFlagIsAlignedHigh, kAudioFormatFlagIsBigEndian, kAudioFormatFlagIsSignedInteger,
    };
    let s = kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked;
    let d = parse_asbd(&asbd(44100.0, 2, s, 24, 6)).unwrap();
    assert_eq!(d.kind, SampleKind::I24);
    assert_eq!(d.frame_stride, 6);
    // 24 bits in a 32-bit word, low-aligned (no AlignedHigh flag, not packed)
    let d = parse_asbd(&asbd(48000.0, 2, kAudioFormatFlagIsSignedInteger, 24, 8)).unwrap();
    assert_eq!(
        d.kind,
        SampleKind::Int {
            container: 4,
            valid_bits: 24,
            aligned_high: false,
            signed: true
        }
    );
    let d = parse_asbd(&asbd(
        48000.0,
        2,
        kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsAlignedHigh,
        24,
        8,
    ))
    .unwrap();
    assert_eq!(
        d.kind,
        SampleKind::Int {
            container: 4,
            valid_bits: 24,
            aligned_high: true,
            signed: true
        }
    );
    let d = parse_asbd(&asbd(96000.0, 1, s | kAudioFormatFlagIsBigEndian, 16, 2)).unwrap();
    assert!(d.big_endian);
    let d = parse_asbd(&asbd(
        44100.0,
        2,
        kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
        64,
        16,
    ))
    .unwrap();
    assert_eq!(d.kind, SampleKind::F64);
    // planar: mBytesPerFrame is one channel's sample
    let d = parse_asbd(&asbd(
        48000.0,
        12,
        kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsNonInterleaved,
        32,
        4,
    ))
    .unwrap();
    assert_eq!(
        (d.kind, d.channels, d.non_interleaved),
        (SampleKind::I32, 12, true)
    );
    // a fractional nominal rate rounds
    let d = parse_asbd(&asbd(44099.6, 2, kAudioFormatFlagIsFloat, 32, 8)).unwrap();
    assert_eq!(d.sample_rate, 44100);
}

/// The fast path is a `copy_nonoverlapping` plus a clamp pass, so it has to agree with the
/// per-sample general path.
#[test]
fn the_fast_path_agrees_with_the_general_one() {
    let fast = AudioFormatDesc::new(48000, 2, SampleKind::F32, false);
    assert!(fast.is_fast_path());

    let vals: Vec<f32> = (0..64)
        .map(|i| (i as f32 - 32.0) / 16.0) // spans well past +-1 in both directions
        .collect();
    let src = f32_bytes(&vals);

    let mut a = vec![0.0f32; vals.len()];
    let mut b = vec![0.0f32; vals.len()];
    let n_fast = convert_interleaved(&src, vals.len() / 2, &fast, &mut a);
    let n_slow =
        crate::streamer::audio::pcm::convert_frames(&src, vals.len() / 2, 8, &fast, &mut b);
    assert_eq!(n_fast, n_slow);
    assert_eq!(a, b);
    // and it still clamps, which is the one thing a bare memcpy would drop
    assert!(a.iter().all(|v| (-1.0..=1.0).contains(v)));
    assert_eq!(a[0], -1.0);
    assert_eq!(*a.last().unwrap(), 1.0);
}

/// A short source must not be read past, and a short destination must not be written past.
#[test]
fn the_fast_path_stops_at_whichever_buffer_runs_out_first() {
    let d = AudioFormatDesc::new(48000, 2, SampleKind::F32, false);
    let src = f32_bytes(&[0.1, 0.2, 0.3, 0.4]);

    let mut small = [0.0f32; 2];
    assert_eq!(convert_interleaved(&src, 2, &d, &mut small), 2);
    assert_eq!(small, [0.1, 0.2]);

    let mut roomy = [9.0f32; 8];
    assert_eq!(convert_interleaved(&src[..8], 2, &d, &mut roomy), 2);
    assert_eq!(&roomy[..2], &[0.1, 0.2]);
    assert_eq!(roomy[2], 9.0, "nothing past the source may be touched");
}
