use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_core_audio::{
    kAudioDevicePropertyMute, kAudioDevicePropertyVolumeScalar, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeOutput, AudioObjectAddPropertyListener, AudioObjectID,
    AudioObjectPropertyAddress, AudioObjectPropertyListenerProc, AudioObjectRemovePropertyListener,
};

use super::hal;
use super::playthrough::MonitorGain;

#[inline]
pub fn compute_gain(scalar: f32, muted: bool) -> f32 {
    if muted {
        0.0
    } else {
        scalar.clamp(0.0, 1.0)
    }
}

/// Software gain for the monitor once the real device has been asked to follow. A device that
/// took the hardware volume already plays at that level, and scaling the samples as well would
/// apply it twice (50% sounding like 25%).
#[inline]
pub fn monitor_gain(scalar: f32, muted: bool, hw_volume_ok: bool) -> f32 {
    if hw_volume_ok {
        compute_gain(1.0, muted)
    } else {
        compute_gain(scalar, muted)
    }
}

pub fn apply(our_device: AudioObjectID, real_device: AudioObjectID, gain: &MonitorGain) {
    let scalar = hal::output_volume_scalar(our_device).unwrap_or(1.0);
    let muted = hal::output_mute(our_device).unwrap_or(false);

    if real_device == 0 {
        gain.set(compute_gain(scalar, muted));
        return;
    }
    // A device that rejects volume or mute control makes the volume keys look dead: report
    // each refusal once per device, not per property notification (one per keystroke).
    let vol = hal::set_output_volume_scalar(real_device, scalar);
    let mute = hal::set_output_mute(real_device, muted);
    if vol != 0 || mute != 0 {
        warn_once(real_device, vol, mute);
    }
    gain.set(monitor_gain(scalar, muted, vol == 0));
}

/// Start the virtual device's volume and mute from the real device's.
///
/// The driver comes up at full volume, unmuted, and [`apply`] mirrors virtual onto real: without
/// this the first session after boot (or after switching devices) would blast the real output.
/// A device with no readable volume keeps whatever the virtual device has.
pub fn seed_from_real(our_device: AudioObjectID, real_device: AudioObjectID) {
    if real_device == 0 || our_device == 0 {
        return;
    }
    if let Some(v) = hal::output_volume_scalar(real_device) {
        let _ = hal::set_output_volume_scalar(our_device, v);
    }
    if let Some(m) = hal::output_mute(real_device) {
        let _ = hal::set_output_mute(our_device, m);
    }
}

/// The device whose refusal has already been reported; `apply` runs per keystroke.
static WARNED_DEVICE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn warn_once(device: AudioObjectID, vol_status: i32, mute_status: i32) {
    if WARNED_DEVICE.swap(device, std::sync::atomic::Ordering::Relaxed) == device {
        return;
    }
    crate::teprintln!(
        "audio(legacy): output device {device} refused volume/mute mirroring (OSStatus \
         volume={vol_status} mute={mute_status}); the host's own volume keys will not move it \
         while ScreenExtend Audio is the default output"
    );
}

#[derive(Debug, Clone, Copy)]
pub enum VolumeEvent {
    Changed,
}

struct ListenerCtx {
    tx: crossbeam_channel::Sender<VolumeEvent>,
}

extern "C-unwind" fn volume_listener(
    _obj: AudioObjectID,
    _n: u32,
    _addrs: NonNull<AudioObjectPropertyAddress>,
    client_data: *mut c_void,
) -> i32 {
    if client_data.is_null() {
        return 0;
    }
    let ctx = unsafe { &*(client_data as *const ListenerCtx) };
    let _ = ctx.tx.try_send(VolumeEvent::Changed);
    0
}

fn output_addr(selector: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: kAudioObjectPropertyElementMain,
    }
}

pub struct VolumeListeners {
    device: AudioObjectID,
    entries: Vec<(AudioObjectPropertyAddress, *mut ListenerCtx)>,
}

unsafe impl Send for VolumeListeners {}

impl VolumeListeners {
    pub fn register(
        device: AudioObjectID,
        tx: crossbeam_channel::Sender<VolumeEvent>,
    ) -> VolumeListeners {
        let mut entries = Vec::new();
        for selector in [kAudioDevicePropertyVolumeScalar, kAudioDevicePropertyMute] {
            let addr = output_addr(selector);
            let ctx = Box::into_raw(Box::new(ListenerCtx { tx: tx.clone() }));
            let listener: AudioObjectPropertyListenerProc = Some(volume_listener);
            let st = unsafe {
                AudioObjectAddPropertyListener(
                    device,
                    NonNull::from(&addr),
                    listener,
                    ctx as *mut c_void,
                )
            };
            if st == 0 {
                entries.push((addr, ctx));
            } else {
                drop(unsafe { Box::from_raw(ctx) });
                crate::teprintln!("audio(legacy): volume listener register failed ({st})");
            }
        }
        VolumeListeners { device, entries }
    }
}

impl Drop for VolumeListeners {
    fn drop(&mut self) {
        let listener: AudioObjectPropertyListenerProc = Some(volume_listener);
        for (addr, ctx) in self.entries.drain(..) {
            unsafe {
                let _ = AudioObjectRemovePropertyListener(
                    self.device,
                    NonNull::from(&addr),
                    listener,
                    ctx as *mut c_void,
                );
                drop(Box::from_raw(ctx));
            }
        }
    }
}
