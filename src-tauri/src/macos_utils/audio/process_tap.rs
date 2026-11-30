use std::cell::UnsafeCell;
use std::ffi::{c_char, c_void, CStr, CString};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use objc2::runtime::{AnyClass, AnyObject};
use objc2::{msg_send, rc::Retained};
use objc2_core_audio::{
    kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceIsStackedKey,
    kAudioAggregateDeviceMainSubDeviceKey, kAudioAggregateDeviceNameKey,
    kAudioAggregateDeviceSubDeviceListKey, kAudioAggregateDeviceTapAutoStartKey,
    kAudioAggregateDeviceTapListKey, kAudioAggregateDeviceUIDKey, kAudioDevicePropertyDeviceUID,
    kAudioDevicePropertyNominalSampleRate, kAudioHardwarePropertyDefaultOutputDevice,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
    kAudioSubDeviceUIDKey, kAudioSubTapDriftCompensationKey, kAudioSubTapUIDKey,
    kAudioTapPropertyFormat, AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID,
    AudioDeviceIOProcID, AudioDeviceStart, AudioDeviceStop, AudioHardwareCreateAggregateDevice,
    AudioHardwareDestroyAggregateDevice, AudioObjectAddPropertyListener,
    AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectPropertyListenerProc, AudioObjectRemovePropertyListener,
};
use objc2_core_audio_types::{AudioBufferList, AudioStreamBasicDescription, AudioTimeStampFlags};
use objc2_core_foundation::CFString;

use super::format::{self, AudioFormatDesc};
use super::{AudioCaptureError, AudioFrameSink, AudioSource, ControlMsg};
use crate::streamer::audio::AudioDiagnostics;

const SILENCE_THRESHOLD: f32 = 1.0 / 32768.0;
/// Source frames converted per piece; an IOProc block larger than this is taken in pieces.
const SCRATCH_FRAMES: usize = 8192;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const CATAP_UNMUTED: isize = 0;

type FnCreateTap = unsafe extern "C-unwind" fn(*const AnyObject, *mut AudioObjectID) -> i32;
type FnDestroyTap = unsafe extern "C-unwind" fn(AudioObjectID) -> i32;

fn tap_fns() -> Option<(FnCreateTap, FnDestroyTap)> {
    // SAFETY: RTLD_DEFAULT lookup of two documented CoreAudio C fns
    unsafe {
        let c = libc::dlsym(
            libc::RTLD_DEFAULT,
            c"AudioHardwareCreateProcessTap".as_ptr(),
        );
        let d = libc::dlsym(
            libc::RTLD_DEFAULT,
            c"AudioHardwareDestroyProcessTap".as_ptr(),
        );
        if c.is_null() || d.is_null() {
            return None;
        }
        Some((
            std::mem::transmute::<*mut c_void, FnCreateTap>(c),
            std::mem::transmute::<*mut c_void, FnDestroyTap>(d),
        ))
    }
}

pub fn runtime_available() -> bool {
    tap_fns().is_some() && AnyClass::get(c"CATapDescription").is_some()
}

struct IoCtx {
    producer: Arc<super::ring::Producer>,
    desc: AudioFormatDesc,
    scratch: UnsafeCell<Box<[f32]>>,
    /// converts a tap that stayed off 48 kHz; a pass-through at 48 kHz
    to48k: UnsafeCell<crate::streamer::audio::resample::To48k>,
    nonsilent_samples: AtomicU64,
    diag: Arc<AudioDiagnostics>,
}

unsafe impl Send for IoCtx {}
unsafe impl Sync for IoCtx {}

/// Host-clock time of the block an IOProc is handed, or 0 when the HAL did not stamp it.
///
/// `mHostTime` is `mach_absolute_time` when the hardware read the block's first frame, which is
/// the instant A/V sync needs.
#[inline]
pub(super) fn block_host_ns(ts: NonNull<objc2_core_audio_types::AudioTimeStamp>) -> u64 {
    // SAFETY: the HAL passes a live AudioTimeStamp for the duration of the callback
    let ts = unsafe { ts.as_ref() };
    if !ts.mFlags.contains(AudioTimeStampFlags::HostTimeValid) {
        return 0;
    }
    crate::macos_utils::streamer::clock::mach_ticks_to_host_ns(ts.mHostTime)
}

extern "C-unwind" fn tap_ioproc(
    _in_device: AudioObjectID,
    _in_now: NonNull<objc2_core_audio_types::AudioTimeStamp>,
    in_input_data: NonNull<AudioBufferList>,
    in_input_time: NonNull<objc2_core_audio_types::AudioTimeStamp>,
    _out_output_data: NonNull<AudioBufferList>,
    _in_output_time: NonNull<objc2_core_audio_types::AudioTimeStamp>,
    client_data: *mut c_void,
) -> i32 {
    if client_data.is_null() {
        return 0;
    }
    // SAFETY: `client_data` is the `Box<IoCtx>` pointer registered
    let ctx = unsafe { &*(client_data as *const IoCtx) };
    let list = unsafe { in_input_data.as_ref() };
    let nbuf = list.mNumberBuffers as usize;
    if nbuf == 0 {
        return 0;
    }
    // SAFETY: `mBuffers` is a C flexible array of `mNumberBuffers` `AudioBuffer`s
    let bufs = unsafe { std::slice::from_raw_parts(list.mBuffers.as_ptr(), nbuf) };

    let desc = &ctx.desc;
    // SAFETY: only this thread touches the scratch and the converter
    let (scratch, to48k) = unsafe { (&mut *ctx.scratch.get(), &mut *ctx.to48k.get()) };
    let t0 = block_host_ns(in_input_time);
    let rate = desc.sample_rate.max(1) as u64;
    // SAFETY: the HAL's buffers are live for the callback
    unsafe {
        format::convert_buffer_list(bufs, desc, scratch, to48k, |frame, offset| {
            let nonsilent = frame.iter().filter(|x| x.abs() > SILENCE_THRESHOLD).count() as u64;
            if nonsilent > 0 {
                ctx.nonsilent_samples
                    .fetch_add(nonsilent, Ordering::Relaxed);
            }
            let at = if t0 == 0 {
                0
            } else {
                t0 + offset as u64 * 1_000_000_000 / rate
            };
            let dropped = ctx.producer.push_at(frame, at);
            if dropped > 0 {
                ctx.diag
                    .dropped_backpressure
                    .fetch_add(dropped as u64, Ordering::Relaxed);
            }
        });
    }
    0
}

struct TapResources {
    destroy_tap: FnDestroyTap,
    tap_id: AudioObjectID,
    aggregate_id: AudioObjectID,
    io_proc: AudioDeviceIOProcID,
    ctx: *mut IoCtx,
    started: bool,
    /// The output device whose rate change rebuilds the tap at the new rate.
    rate_listener: Option<(AudioObjectID, *mut ListenerCtx)>,
}

impl Drop for TapResources {
    fn drop(&mut self) {
        if let Some((dev, ctx)) = self.rate_listener.take() {
            let addr = rate_listener_address();
            let listener: AudioObjectPropertyListenerProc = Some(default_device_listener);
            // SAFETY: removing the listener registered with this address and clientData
            unsafe {
                let _ = AudioObjectRemovePropertyListener(
                    dev,
                    NonNull::from(&addr),
                    listener,
                    ctx as *mut c_void,
                );
                drop(Box::from_raw(ctx));
            }
        }
        unsafe {
            if self.aggregate_id != 0 {
                if self.started {
                    let _ = AudioDeviceStop(self.aggregate_id, self.io_proc);
                }
                if self.io_proc.is_some() {
                    let _ = AudioDeviceDestroyIOProcID(self.aggregate_id, self.io_proc);
                }
            }
            if !self.ctx.is_null() {
                // SAFETY: ctx came from Box::into_raw; the IOProc is destroyed above
                drop(Box::from_raw(self.ctx));
                self.ctx = ptr::null_mut();
            }
            if self.aggregate_id != 0 {
                let _ = AudioHardwareDestroyAggregateDevice(self.aggregate_id);
                self.aggregate_id = 0;
            }
            if self.tap_id != 0 {
                let _ = (self.destroy_tap)(self.tap_id);
                self.tap_id = 0;
            }
        }
    }
}

struct ListenerCtx {
    tx: crossbeam_channel::Sender<ControlMsg>,
}

extern "C-unwind" fn default_device_listener(
    _in_object: AudioObjectID,
    _n: u32,
    _addrs: NonNull<AudioObjectPropertyAddress>,
    client_data: *mut c_void,
) -> i32 {
    if client_data.is_null() {
        return 0;
    }
    let ctx = unsafe { &*(client_data as *const ListenerCtx) };
    let _ = ctx.tx.try_send(ControlMsg::Reacquire);
    0
}

fn rate_listener_address() -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyNominalSampleRate,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

fn default_device_listener_address() -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyDefaultOutputDevice,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    }
}

pub struct ProcessTapCapture {
    resources: Option<TapResources>,
    listener_ctx: *mut ListenerCtx,
    sink: Option<AudioFrameSink>,
}

unsafe impl Send for ProcessTapCapture {}

impl ProcessTapCapture {
    pub fn new() -> Self {
        Self {
            resources: None,
            listener_ctx: ptr::null_mut(),
            sink: None,
        }
    }

    fn build_and_start(&mut self, sink: &AudioFrameSink) -> Result<(), AudioCaptureError> {
        let (create_tap, destroy_tap) =
            tap_fns().ok_or_else(|| AudioCaptureError::Unsupported("Process Tap absent".into()))?;

        let tap_desc_cls = AnyClass::get(c"CATapDescription")
            .ok_or_else(|| AudioCaptureError::Unsupported("CATapDescription absent".into()))?;
        let ns_array_cls = AnyClass::get(c"NSArray").ok_or_else(err_runtime)?;
        let ns_uuid_cls = AnyClass::get(c"NSUUID").ok_or_else(err_runtime)?;

        // SAFETY: standard Obj-C construction via the runtime
        let (tap_desc, tap_uuid_string) = unsafe {
            let empty: *mut AnyObject = msg_send![ns_array_cls, array];
            let alloc: *mut AnyObject = msg_send![tap_desc_cls, alloc];
            let desc: *mut AnyObject =
                msg_send![alloc, initStereoGlobalTapButExcludeProcesses: empty];
            let desc = Retained::from_raw(desc).ok_or_else(err_setup)?;

            let uuid: *mut AnyObject = msg_send![ns_uuid_cls, UUID];
            let uuid = Retained::retain(uuid).ok_or_else(err_setup)?;
            let _: () = msg_send![&*desc, setUUID: &*uuid];
            let _: () = msg_send![&*desc, setMuteBehavior: CATAP_UNMUTED];
            let _: () = msg_send![&*desc, setPrivate: true];
            let name = ns_string("ScreenExtend System Audio");
            let _: () = msg_send![&*desc, setName: &*name];

            let uuid_str: *mut AnyObject = msg_send![&*uuid, UUIDString];
            (desc, nsstring_to_string(uuid_str))
        };

        let mut tap_id: AudioObjectID = 0;
        // SAFETY: `create_tap` is the resolved AudioHardwareCreateProcessTap
        let st = unsafe { create_tap(Retained::as_ptr(&tap_desc), &mut tap_id) };
        if st != 0 || tap_id == 0 {
            return Err(AudioCaptureError::Setup(format!(
                "AudioHardwareCreateProcessTap failed (OSStatus {st})"
            )));
        }
        let mut resources = TapResources {
            destroy_tap,
            tap_id,
            aggregate_id: 0,
            io_proc: None,
            ctx: ptr::null_mut(),
            started: false,
            rate_listener: None,
        };

        let asbd = read_tap_format(tap_id)?;
        let desc = format::parse_asbd(&asbd)
            .map_err(|e| AudioCaptureError::Setup(format!("tap ASBD parse: {e}")))?;

        // the output the user hears; the tap captures what plays on it, at its own rate, and the
        // converter takes any rate to 48 kHz, so the user's device is left as it is
        let output_dev = read_default_output_device()?;
        let output_uid = read_device_uid(output_dev)?;

        let aggregate_id = create_aggregate_device(&output_uid, &tap_uuid_string)?;
        resources.aggregate_id = aggregate_id;
        set_aggregate_buffer_size(aggregate_id, &sink.diagnostics);

        // the tap can settle on a different format once attached to the aggregate, so read again;
        // a failed re-read is logged, not swallowed, before falling back to the first answer
        let asbd = match read_tap_format(tap_id) {
            Ok(a) => a,
            Err(e) => {
                crate::teprintln!(
                    "audio: could not re-read the tap format after building the aggregate ({e}); \
                     continuing with the format read before it"
                );
                asbd
            }
        };
        let desc = match format::parse_asbd(&asbd) {
            Ok(d) => d,
            Err(e) => {
                crate::teprintln!(
                    "audio: post-aggregate tap ASBD unusable ({e}); continuing with the format \
                     read before it"
                );
                desc
            }
        };
        let scratch = vec![0.0f32; SCRATCH_FRAMES * format::OUT_CHANNELS].into_boxed_slice();
        let ctx = Box::into_raw(Box::new(IoCtx {
            producer: Arc::clone(&sink.producer),
            desc,
            scratch: UnsafeCell::new(scratch),
            // built here, never in the IOProc
            to48k: UnsafeCell::new(crate::streamer::audio::resample::To48k::with_rate(
                desc.sample_rate,
                SCRATCH_FRAMES,
            )),
            nonsilent_samples: AtomicU64::new(0),
            diag: Arc::clone(&sink.diagnostics),
        }));
        resources.ctx = ctx;

        let proc_fn: objc2_core_audio::AudioDeviceIOProc = Some(tap_ioproc);
        let mut io_proc: AudioDeviceIOProcID = None;
        let st = unsafe {
            AudioDeviceCreateIOProcID(
                aggregate_id,
                proc_fn,
                ctx as *mut c_void,
                NonNull::from(&mut io_proc),
            )
        };
        if st != 0 || io_proc.is_none() {
            return Err(AudioCaptureError::Setup(format!(
                "AudioDeviceCreateIOProcID failed (OSStatus {st})"
            )));
        }
        resources.io_proc = io_proc;

        // prime the mach-to-host clock offset (a `OnceLock`) here: the IOProc must never be the
        // thread that runs the one-time init
        let _ = crate::macos_utils::streamer::clock::mach_ticks_to_host_ns(
            crate::macos_utils::streamer::mach::mach_now(),
        );

        let st = unsafe { AudioDeviceStart(aggregate_id, io_proc) };
        if st != 0 {
            return Err(AudioCaptureError::Setup(format!(
                "AudioDeviceStart failed (OSStatus {st})"
            )));
        }
        resources.started = true;

        // another app changing the device's rate changes what the tap delivers; rebuild then
        if let Some(tx) = sink.control_tx.clone() {
            let ctx = Box::into_raw(Box::new(ListenerCtx { tx }));
            let addr = rate_listener_address();
            let listener: AudioObjectPropertyListenerProc = Some(default_device_listener);
            // SAFETY: `ctx` outlives the registration; TapResources removes it before freeing
            let st = unsafe {
                AudioObjectAddPropertyListener(
                    output_dev,
                    NonNull::from(&addr),
                    listener,
                    ctx as *mut c_void,
                )
            };
            if st == 0 {
                resources.rate_listener = Some((output_dev, ctx));
            } else {
                // SAFETY: not registered
                drop(unsafe { Box::from_raw(ctx) });
                crate::teprintln!("audio: output rate listener registration failed ({st})");
            }
        }

        sink.diagnostics
            .sample_rate
            .store(48_000, Ordering::Relaxed);
        sink.diagnostics
            .channels
            .store(format::OUT_CHANNELS as u32, Ordering::Relaxed);

        self.resources = Some(resources);
        crate::tprintln!(
            "audio: Process Tap started (source {}Hz x{}ch {:?}, downmixed to 48kHz stereo)",
            desc.sample_rate,
            desc.channels,
            desc.kind
        );
        Ok(())
    }

    fn register_device_listener(&mut self, tx: crossbeam_channel::Sender<ControlMsg>) {
        let ctx = Box::into_raw(Box::new(ListenerCtx { tx }));
        let addr = default_device_listener_address();
        let listener: AudioObjectPropertyListenerProc = Some(default_device_listener);
        let st = unsafe {
            AudioObjectAddPropertyListener(
                kAudioObjectSystemObject as AudioObjectID,
                NonNull::from(&addr),
                listener,
                ctx as *mut c_void,
            )
        };
        if st == 0 {
            self.listener_ctx = ctx;
        } else {
            // SAFETY: registration failed, reclaim the box
            drop(unsafe { Box::from_raw(ctx) });
            crate::teprintln!("audio: default-output-device listener registration failed ({st})");
        }
    }

    fn remove_device_listener(&mut self) {
        if self.listener_ctx.is_null() {
            return;
        }
        let addr = default_device_listener_address();
        let listener: AudioObjectPropertyListenerProc = Some(default_device_listener);
        // SAFETY: removing the listener we registered with the same address + clientData
        unsafe {
            let _ = AudioObjectRemovePropertyListener(
                kAudioObjectSystemObject as AudioObjectID,
                NonNull::from(&addr),
                listener,
                self.listener_ctx as *mut c_void,
            );
            drop(Box::from_raw(self.listener_ctx));
        }
        self.listener_ctx = ptr::null_mut();
    }
}

impl AudioSource for ProcessTapCapture {
    fn start(&mut self, sink: AudioFrameSink) -> Result<(), AudioCaptureError> {
        let control_tx = sink.control_tx.clone();
        self.sink = Some(sink.clone());
        self.build_and_start(&sink)?;
        if let Some(tx) = control_tx {
            self.register_device_listener(tx);
        }
        Ok(())
    }

    fn reacquire(&mut self) -> Result<(), AudioCaptureError> {
        crate::tprintln!("audio: default output device changed; re-acquiring Process Tap");
        drop(self.resources.take());
        if let Some(sink) = self.sink.clone() {
            self.build_and_start(&sink)?;
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.remove_device_listener();
        self.resources = None; // RAII teardown
        self.sink = None;
    }

    fn backend_name(&self) -> &'static str {
        "process_tap"
    }

    fn nonsilent_samples(&self) -> u64 {
        self.resources
            .as_ref()
            .map(|r| {
                // SAFETY: ctx is a live IoCtx for the session
                unsafe { &*r.ctx }.nonsilent_samples.load(Ordering::Relaxed)
            })
            .unwrap_or(0)
    }
}

impl Drop for ProcessTapCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn err_runtime() -> AudioCaptureError {
    AudioCaptureError::Unsupported("required Obj-C class not present".into())
}
fn err_setup() -> AudioCaptureError {
    AudioCaptureError::Setup("Obj-C construction returned nil".into())
}

fn ns_string(s: &str) -> Retained<AnyObject> {
    let cls = AnyClass::get(c"NSString").expect("NSString present");
    let c = CString::new(s).unwrap();
    // SAFETY: `+[NSString stringWithUTF8String:]` returns an autoreleased NSString
    unsafe {
        let s: *mut AnyObject = msg_send![cls, stringWithUTF8String: c.as_ptr()];
        Retained::retain(s).expect("stringWithUTF8String returned nil")
    }
}

fn nsstring_to_string(s: *mut AnyObject) -> String {
    if s.is_null() {
        return String::new();
    }
    // SAFETY: `s` is an NSString; `-UTF8String` returns a NUL-terminated C string valid for the call
    unsafe {
        let p: *const c_char = msg_send![&*s, UTF8String];
        if p.is_null() {
            String::new()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

unsafe fn get_property<T: Copy>(obj: AudioObjectID, selector: u32, out: &mut T) -> i32 {
    let addr = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut size = std::mem::size_of::<T>() as u32;
    // SAFETY: `out` points at a `T` of `size` bytes; no qualifier needed for these selectors
    unsafe {
        AudioObjectGetPropertyData(
            obj,
            NonNull::from(&addr),
            0,
            ptr::null(),
            NonNull::from(&mut size),
            NonNull::new(out as *mut T as *mut c_void).unwrap(),
        )
    }
}

fn read_default_output_device() -> Result<AudioObjectID, AudioCaptureError> {
    let mut dev: AudioObjectID = 0;
    // SAFETY: reading an AudioObjectID property off the system object
    let st = unsafe {
        get_property(
            kAudioObjectSystemObject as AudioObjectID,
            kAudioHardwarePropertyDefaultOutputDevice,
            &mut dev,
        )
    };
    if st != 0 || dev == 0 {
        return Err(AudioCaptureError::Setup(format!(
            "read default output device failed (OSStatus {st})"
        )));
    }
    Ok(dev)
}

fn read_device_uid(dev: AudioObjectID) -> Result<String, AudioCaptureError> {
    let mut cf: *const CFString = ptr::null();
    // SAFETY: kAudioDevicePropertyDeviceUID writes a (+1 retained) CFStringRef into `cf`
    let st = unsafe { get_property(dev, kAudioDevicePropertyDeviceUID, &mut cf) };
    if st != 0 || cf.is_null() {
        return Err(AudioCaptureError::Setup(format!(
            "read device UID failed (OSStatus {st})"
        )));
    }
    // SAFETY: own the returned +1 CFString and convert
    let s = unsafe {
        let owned = objc2_core_foundation::CFRetained::from_raw(NonNull::new_unchecked(
            cf as *mut CFString,
        ));
        owned.to_string()
    };
    Ok(s)
}

fn read_tap_format(
    tap_id: AudioObjectID,
) -> Result<AudioStreamBasicDescription, AudioCaptureError> {
    let mut asbd = AudioStreamBasicDescription {
        mSampleRate: 0.0,
        mFormatID: 0,
        mFormatFlags: 0,
        mBytesPerPacket: 0,
        mFramesPerPacket: 0,
        mBytesPerFrame: 0,
        mChannelsPerFrame: 0,
        mBitsPerChannel: 0,
        mReserved: 0,
    };
    // SAFETY: kAudioTapPropertyFormat writes an ASBD
    let st = unsafe { get_property(tap_id, kAudioTapPropertyFormat, &mut asbd) };
    if st != 0 {
        return Err(AudioCaptureError::Setup(format!(
            "read tap format failed (OSStatus {st})"
        )));
    }
    Ok(asbd)
}

/// Frames per IO cycle to ask the tap aggregate for.
///
/// An aggregate on a built-in output commonly defaults to 512 frames (10.67 ms at 48 kHz), and
/// that whole cycle is added to every sample before the ring sees it. Chromium treats 128 as
/// its floor; its 256 is a *render*-side under-run guard a capture IOProc does not need.
const TARGET_BUFFER_FRAMES: u32 = 128;

/// Ask the aggregate for a short IO cycle, and record what it granted.
///
/// Never fatal: an aggregate whose main sub-device is USB or Bluetooth may refuse, and whatever it
/// grants still works.
fn set_aggregate_buffer_size(aggregate_id: AudioObjectID, diagnostics: &AudioDiagnostics) {
    use super::legacy::hal;
    let before = hal::buffer_frame_size(aggregate_id);
    let Some((lo, hi)) = hal::buffer_frame_size_range(aggregate_id) else {
        crate::teprintln!("audio: tap aggregate reports no buffer-frame-size range; leaving it");
        if let Some(b) = before {
            diagnostics.period_frames.store(b, Ordering::Relaxed);
        }
        return;
    };
    let target = TARGET_BUFFER_FRAMES.clamp(lo, hi);
    let st = hal::set_buffer_frame_size(aggregate_id, target);
    let granted = hal::buffer_frame_size(aggregate_id).unwrap_or(target);
    diagnostics.period_frames.store(granted, Ordering::Relaxed);
    crate::tprintln!(
        "audio: tap aggregate IO cycle: was {} fr, range [{lo},{hi}], asked {target}, got {granted} \
         ({:.2} ms @ 48 kHz, OSStatus {st})",
        before.map(|b| b.to_string()).unwrap_or_else(|| "?".into()),
        granted as f64 / 48.0
    );
}

#[repr(C)]
struct CFCallbacks {
    _opaque: [u8; 0],
}
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: CFCallbacks;
    static kCFTypeDictionaryValueCallBacks: CFCallbacks;
    static kCFTypeArrayCallBacks: CFCallbacks;
    static kCFBooleanTrue: *const c_void;
    static kCFBooleanFalse: *const c_void;
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFArrayCreate(
        alloc: *const c_void,
        values: *const *const c_void,
        num_values: isize,
        callbacks: *const CFCallbacks,
    ) -> *const c_void;
    fn CFDictionaryCreate(
        alloc: *const c_void,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const CFCallbacks,
        value_callbacks: *const CFCallbacks,
    ) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

fn cfstr(s: &str) -> *const c_void {
    let c = CString::new(s).unwrap_or_default();
    unsafe { CFStringCreateWithCString(ptr::null(), c.as_ptr(), K_CF_STRING_ENCODING_UTF8) }
}

fn cfstr_cstr(c: &CStr) -> *const c_void {
    // SAFETY: `c` is a NUL-terminated ASCII key constant; creates a +1 CFString
    unsafe { CFStringCreateWithCString(ptr::null(), c.as_ptr(), K_CF_STRING_ENCODING_UTF8) }
}

fn create_aggregate_device(
    output_uid: &str,
    tap_uuid: &str,
) -> Result<AudioObjectID, AudioCaptureError> {
    // SAFETY: self-contained CF container construction
    unsafe {
        let aggregate_uid = uuid_string();

        // taps: [ { drift: true, uid: <tap_uuid> } ]
        let sub_tap_keys = [
            cfstr_cstr(kAudioSubTapUIDKey),
            cfstr_cstr(kAudioSubTapDriftCompensationKey),
        ];
        let sub_tap_vals = [cfstr(tap_uuid), kCFBooleanTrue];
        let sub_tap = CFDictionaryCreate(
            ptr::null(),
            sub_tap_keys.as_ptr(),
            sub_tap_vals.as_ptr(),
            2,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        let tap_list_vals = [sub_tap];
        let tap_list = CFArrayCreate(
            ptr::null(),
            tap_list_vals.as_ptr(),
            1,
            &kCFTypeArrayCallBacks,
        );

        // subdevices: [ { uid: <output_uid> } ]
        let sub_dev_keys = [cfstr_cstr(kAudioSubDeviceUIDKey)];
        let sub_dev_vals = [cfstr(output_uid)];
        let sub_dev = CFDictionaryCreate(
            ptr::null(),
            sub_dev_keys.as_ptr(),
            sub_dev_vals.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        let sub_dev_vals_arr = [sub_dev];
        let sub_dev_list = CFArrayCreate(
            ptr::null(),
            sub_dev_vals_arr.as_ptr(),
            1,
            &kCFTypeArrayCallBacks,
        );

        let keys = [
            cfstr_cstr(kAudioAggregateDeviceNameKey),
            cfstr_cstr(kAudioAggregateDeviceUIDKey),
            cfstr_cstr(kAudioAggregateDeviceMainSubDeviceKey),
            cfstr_cstr(kAudioAggregateDeviceIsPrivateKey),
            cfstr_cstr(kAudioAggregateDeviceIsStackedKey),
            cfstr_cstr(kAudioAggregateDeviceTapAutoStartKey),
            cfstr_cstr(kAudioAggregateDeviceSubDeviceListKey),
            cfstr_cstr(kAudioAggregateDeviceTapListKey),
        ];
        let vals = [
            cfstr("ScreenExtend System Audio"),
            cfstr(&aggregate_uid),
            cfstr(output_uid),
            kCFBooleanTrue,
            kCFBooleanFalse,
            kCFBooleanTrue,
            sub_dev_list,
            tap_list,
        ];
        let dict = CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            keys.len() as isize,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );

        for s in sub_tap_keys
            .iter()
            .chain(sub_dev_keys.iter())
            .chain(keys.iter())
        {
            CFRelease(*s);
        }
        CFRelease(sub_tap_vals[0]); // tap_uuid string
        CFRelease(sub_dev_vals[0]); // output_uid string (subdevice)
        CFRelease(vals[0]); // name string
        CFRelease(vals[1]); // aggregate uid string
        CFRelease(vals[2]); // output_uid string (main sub-device)
        CFRelease(sub_tap);
        CFRelease(tap_list);
        CFRelease(sub_dev);
        CFRelease(sub_dev_list);

        if dict.is_null() {
            return Err(AudioCaptureError::Setup(
                "aggregate device dictionary creation failed".into(),
            ));
        }

        let mut aggregate_id: AudioObjectID = 0;
        let dict_ref = &*(dict as *const objc2_core_foundation::CFDictionary);
        let st = AudioHardwareCreateAggregateDevice(dict_ref, NonNull::from(&mut aggregate_id));
        CFRelease(dict);
        if st != 0 || aggregate_id == 0 {
            return Err(AudioCaptureError::Setup(format!(
                "AudioHardwareCreateAggregateDevice failed (OSStatus {st})"
            )));
        }
        Ok(aggregate_id)
    }
}

fn uuid_string() -> String {
    let cls = AnyClass::get(c"NSUUID").expect("NSUUID present");
    // SAFETY: `+[NSUUID UUID]` then `-UUIDString`
    unsafe {
        let uuid: *mut AnyObject = msg_send![cls, UUID];
        let s: *mut AnyObject = msg_send![&*uuid, UUIDString];
        nsstring_to_string(s)
    }
}
