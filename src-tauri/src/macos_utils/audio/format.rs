use anyhow::{bail, Result};
use objc2_core_audio_types::{
    kAudioFormatFlagIsAlignedHigh, kAudioFormatFlagIsBigEndian, kAudioFormatFlagIsFloat,
    kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsPacked, kAudioFormatFlagIsSignedInteger,
    kAudioFormatLinearPCM, AudioStreamBasicDescription,
};

pub use crate::streamer::audio::pcm::{
    convert_interleaved, convert_planar, convert_planes, AudioFormatDesc, SampleKind, OUT_CHANNELS,
};

/// Any linear PCM ASBD: float 32/64, integers of 1 to 4 bytes (signed or not, packed or in a
/// wider word, high- or low-aligned), either byte order, interleaved or not, any channel count.
pub fn parse_asbd(asbd: &AudioStreamBasicDescription) -> Result<AudioFormatDesc> {
    if asbd.mFormatID != kAudioFormatLinearPCM {
        let id = asbd.mFormatID.to_be_bytes();
        bail!(
            "not linear PCM (format '{}')",
            String::from_utf8_lossy(&id).escape_default()
        );
    }
    let flags = asbd.mFormatFlags;
    let bits = asbd.mBitsPerChannel;
    let channels = asbd.mChannelsPerFrame;
    if channels == 0 || channels > u16::MAX as u32 {
        bail!("ASBD reports {channels} channels");
    }
    if !asbd.mSampleRate.is_finite() || asbd.mSampleRate < 1.0 {
        bail!("ASBD sample rate {}", asbd.mSampleRate);
    }
    let non_interleaved = flags & kAudioFormatFlagIsNonInterleaved != 0;
    // a non-interleaved ASBD describes one channel's buffer
    let per_buffer = if non_interleaved { 1 } else { channels };
    let frame_bytes = asbd.mBytesPerFrame;
    let container = if frame_bytes > 0 && frame_bytes.is_multiple_of(per_buffer) {
        frame_bytes / per_buffer
    } else {
        bits.div_ceil(8)
    };

    let kind = if flags & kAudioFormatFlagIsFloat != 0 {
        match (bits, container) {
            (32, 4) => SampleKind::F32,
            (64, 8) => SampleKind::F64,
            _ => bail!("float ASBD with {bits} bits in {container} bytes"),
        }
    } else {
        if !(1..=32).contains(&bits) || !(1..=4).contains(&container) || bits > 8 * container {
            bail!("integer ASBD with {bits} bits in {container} bytes");
        }
        let packed = flags & kAudioFormatFlagIsPacked != 0 || bits == 8 * container;
        SampleKind::Int {
            container: container as u8,
            valid_bits: bits as u8,
            aligned_high: packed || flags & kAudioFormatFlagIsAlignedHigh != 0,
            signed: flags & kAudioFormatFlagIsSignedInteger != 0,
        }
    };

    let mut desc = AudioFormatDesc::new(
        asbd.mSampleRate.round() as u32,
        channels as u16,
        kind,
        non_interleaved,
    );
    desc.big_endian = flags & kAudioFormatFlagIsBigEndian != 0;
    if !non_interleaved && frame_bytes as usize > desc.frame_stride {
        desc.frame_stride = frame_bytes as usize;
    }
    Ok(desc)
}

/// One buffer list of `desc` to 48 kHz interleaved stereo, in pieces that fit `scratch`. Each
/// piece goes to `emit(samples, first_source_frame)`; the frame offset lets a caller stamp it.
/// Any channel count, either layout; a short or null buffer ends the list there.
///
/// # Safety
/// Every non-null `mData` in `bufs` points at `mDataByteSize` readable bytes for the call.
pub unsafe fn convert_buffer_list(
    bufs: &[objc2_core_audio_types::AudioBuffer],
    desc: &AudioFormatDesc,
    scratch: &mut [f32],
    to48k: &mut crate::streamer::audio::resample::To48k,
    mut emit: impl FnMut(&[f32], usize),
) {
    let bytes = |i: usize| -> &[u8] {
        let b = &bufs[i];
        if b.mData.is_null() {
            &[]
        } else {
            // SAFETY: the caller's contract
            unsafe { std::slice::from_raw_parts(b.mData as *const u8, b.mDataByteSize as usize) }
        }
    };
    // one buffer per channel when the format says so (or the list has several buffers)
    let planar = desc.non_interleaved || bufs.len() > 1;
    let chunk = scratch.len() / OUT_CHANNELS;
    let unit = if planar {
        desc.bytes_per_sample()
    } else {
        desc.frame_stride
            .max(desc.channels as usize * desc.bytes_per_sample())
    };
    if chunk == 0 || unit == 0 || bufs.is_empty() {
        return;
    }
    let planes = if planar {
        bufs.len().min(desc.channels.max(1) as usize)
    } else {
        1
    };
    let total = (0..planes)
        .map(|i| bytes(i).len() / unit)
        .min()
        .unwrap_or(0);
    let mut done = 0;
    while done < total {
        let n = (total - done).min(chunk);
        let written = if planar {
            convert_planes(planes, |c| &bytes(c)[done * unit..], n, desc, scratch)
        } else {
            convert_interleaved(&bytes(0)[done * unit..], n, desc, scratch)
        };
        if written == 0 {
            return;
        }
        emit(to48k.convert(desc.sample_rate, &scratch[..written]), done);
        done += n;
    }
}
