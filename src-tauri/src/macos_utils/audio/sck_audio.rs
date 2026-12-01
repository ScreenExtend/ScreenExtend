use std::cell::UnsafeCell;
use std::ffi::{c_void, CStr};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchRetained, GlobalQueueIdentifier};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
use objc2::{msg_send, sel};
use objc2_core_audio_types::AudioBufferList;
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
    CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMSampleBuffer, CMTime,
    CMTimeFlags,
};
use objc2_foundation::NSString;

use super::format::{self, AudioFormatDesc};
use super::{AudioCaptureError, AudioFrameSink, AudioSource, ControlMsg};
use crate::macos_utils::streamer::mach;
use crate::streamer::audio::AudioDiagnostics;

const SC_OUTPUT_TYPE_AUDIO: isize = 1;
const SILENCE_THRESHOLD: f32 = 1.0 / 32768.0;

const DELEGATE_CLASS_NAME: &CStr = c"ScreenExtendSckAudioOutput";
const CTX_IVAR_NAME: &CStr = c"ctx";
/// The delegate's own state for `stream:didStopWithError:`, which SCK calls on a queue of its
/// own, not the sample-handler queue `teardown` drains: an `Arc<StopState>` released only in the
/// delegate's `dealloc`, so a late callback never reads what `teardown` freed.
const STOP_IVAR_NAME: &CStr = c"stop";

struct StopState {
    stopped: AtomicBool,
    control_tx: Option<crossbeam_channel::Sender<ControlMsg>>,
}

type Converter = crate::streamer::audio::resample::To48k;

struct OutputCtx {
    producer: Arc<super::ring::Producer>,
    abl_scratch: UnsafeCell<Box<[u8]>>,
    f32_scratch: UnsafeCell<Box<[f32]>>,
    /// converts blocks SCK delivers off 48 kHz (built for 44.1 kHz up front); 48 kHz passes
    to48k: UnsafeCell<Converter>,
    nonsilent_samples: AtomicU64,
    diag: Arc<AudioDiagnostics>,
    /// the first rate off 48 kHz SCK delivered (0: none yet), logged by the control side
    off_rate: AtomicU32,
    /// A rate the converter is not built for: the delivery queue never allocates, so it drops
    /// those blocks and asks; the worker builds a converter into `fresh`, the queue swaps it in
    /// and leaves the old one in `retired` for the worker to free.
    wanted_rate: AtomicU32,
    built_rate: AtomicU32,
    fresh: AtomicPtr<Converter>,
    retired: AtomicPtr<Converter>,
}

impl Drop for OutputCtx {
    fn drop(&mut self) {
        for slot in [&self.fresh, &self.retired] {
            let p = slot.swap(ptr::null_mut(), Ordering::Acquire);
            if !p.is_null() {
                // SAFETY: both slots only ever hold `Box::into_raw` converters
                drop(unsafe { Box::from_raw(p) });
            }
        }
    }
}

/// How long to wait on each of SCK's async-to-sync bridges.
///
/// SCK has no non-blocking variant, and each wait holds up every other session's audio subscribe
/// and unsubscribe. A display list or stream start that has not arrived in 1.5 s will not succeed.
const SCK_CALL_TIMEOUT: Duration = Duration::from_millis(1500);
/// The display list is retried this long: right after a wake, a display change or a fresh grant
/// it can come back empty or late (the video path allows 5 s too).
const CONTENT_DEADLINE: Duration = Duration::from_secs(5);
const CONTENT_RETRY: Duration = Duration::from_millis(250);
const CONTENT_ATTEMPTS: u32 = 4;
/// Source frames converted per piece.
const SCRATCH_FRAMES: usize = 8192;

pub struct SckAudioCapture {
    stream: Option<Retained<AnyObject>>,
    delegate: Option<Retained<AnyObject>>,
    _content_filter: Option<Retained<AnyObject>>,
    _config: Option<Retained<AnyObject>>,
    _queue: Option<DispatchRetained<DispatchQueue>>,
    ctx: *mut OutputCtx,
    nonsilent_probe: *const AtomicU64,
    sink: Option<AudioFrameSink>,
    off_rate_logged: u32,
}

// SAFETY: the retained objc2/dispatch objects are thread-safe to create/release
unsafe impl Send for SckAudioCapture {}

impl SckAudioCapture {
    pub fn new() -> Self {
        Self {
            stream: None,
            delegate: None,
            _content_filter: None,
            _config: None,
            _queue: None,
            ctx: ptr::null_mut(),
            nonsilent_probe: ptr::null(),
            sink: None,
            off_rate_logged: 0,
        }
    }

    /// SCK itself arrived in 12.3, its audio in 13.0: a Monterey stream configuration has no
    /// `setCapturesAudio:` and sending it aborts the process.
    pub fn runtime_available() -> bool {
        let Some(config) = AnyClass::get(c"SCStreamConfiguration") else {
            return false;
        };
        AnyClass::get(c"SCStream").is_some()
            && AnyClass::get(c"SCShareableContent").is_some()
            && AnyClass::get(c"SCContentFilter").is_some()
            && [
                sel!(setCapturesAudio:),
                sel!(setSampleRate:),
                sel!(setChannelCount:),
                sel!(setExcludesCurrentProcessAudio:),
            ]
            .into_iter()
            .all(|s| config.responds_to(s))
    }

    fn build_and_start(&mut self, sink: &AudioFrameSink) -> Result<(), AudioCaptureError> {
        let cls_content = runtime_class(c"SCShareableContent")?;
        let cls_filter = runtime_class(c"SCContentFilter")?;
        let cls_config = runtime_class(c"SCStreamConfiguration")?;
        let cls_stream = runtime_class(c"SCStream")?;

        // `getShareableContent` raises the Screen Recording alert on macOS 15+ while unauthorized,
        // and this runs unprompted at audio start. Refuse only on a definite denial: an unknown
        // read (granted while running, no other window to confirm it) must not silence the session
        let Some(permit) = crate::macos_utils::permissions::capture_start_permit() else {
            return Err(AudioCaptureError::Setup(
                "Screen Recording is definitely denied for this process (the live window list \
                 shows other apps' windows with their titles stripped), so ScreenCaptureKit \
                 audio is not started"
                    .into(),
            ));
        };
        let display = resolve_display(cls_content, permit)?;

        let arr_cls = runtime_class(c"NSArray")?;
        // SAFETY: standard runtime construction, mirroring the video sck.rs
        let filter = unsafe {
            let empty: *mut AnyObject = msg_send![arr_cls, array];
            let alloc: *mut AnyObject = msg_send![cls_filter, alloc];
            let f: *mut AnyObject =
                msg_send![alloc, initWithDisplay: &*display, excludingWindows: empty];
            retain_new(f).ok_or_else(err_setup)?
        };

        let config = unsafe {
            let alloc: *mut AnyObject = msg_send![cls_config, alloc];
            let c: *mut AnyObject = msg_send![alloc, init];
            retain_new(c).ok_or_else(err_setup)?
        };
        // SAFETY: public SCStreamConfiguration property setters with documented arg types
        unsafe {
            let _: () = msg_send![&*config, setCapturesAudio: true];
            let _: () = msg_send![&*config, setSampleRate: 48_000isize];
            let _: () = msg_send![&*config, setChannelCount: 2isize];
            let _: () = msg_send![&*config, setExcludesCurrentProcessAudio: true];
            let _: () = msg_send![&*config, setWidth: 2isize];
            let _: () = msg_send![&*config, setHeight: 2isize];
            let interval = CMTime {
                value: 1,
                timescale: 1,
                flags: CMTimeFlags::Valid,
                epoch: 0,
            };
            let _: () = msg_send![&*config, setMinimumFrameInterval: interval];
            // SCK has no audio-only mode, so audio rides a real screen stream (hence Screen
            // Recording and the menu-bar indicator). Keep that stream cheap: 2x2 at 1 fps, no
            // cursor, the shallowest queue SCK accepts, and no screen output registered
            let _: () = msg_send![&*config, setShowsCursor: false];
            let _: () = msg_send![&*config, setQueueDepth: 3isize];
        }

        let abl_scratch = vec![0u8; 4096].into_boxed_slice();
        let f32_scratch = vec![0.0f32; SCRATCH_FRAMES * format::OUT_CHANNELS].into_boxed_slice();
        let ctx = Box::into_raw(Box::new(OutputCtx {
            producer: Arc::clone(&sink.producer),
            abl_scratch: UnsafeCell::new(abl_scratch),
            f32_scratch: UnsafeCell::new(f32_scratch),
            // 44.1 kHz is the rate SCK falls back to; any other is built by the worker
            to48k: UnsafeCell::new(Converter::with_rate(44_100, SCRATCH_FRAMES)),
            nonsilent_samples: AtomicU64::new(0),
            off_rate: AtomicU32::new(0),
            wanted_rate: AtomicU32::new(0),
            built_rate: AtomicU32::new(44_100),
            fresh: AtomicPtr::new(ptr::null_mut()),
            retired: AtomicPtr::new(ptr::null_mut()),
            diag: Arc::clone(&sink.diagnostics),
        }));
        // owned from here on, so every failure below goes through `teardown`
        self.ctx = ctx;
        self.nonsilent_probe = unsafe { &(*ctx).nonsilent_samples as *const AtomicU64 };

        let delegate = unsafe {
            let d: *mut AnyObject = msg_send![delegate_class(), new];
            let d = retain_new(d).ok_or_else(err_setup)?;
            set_ctx_ivar(&d, ctx);
            let stop = Arc::new(StopState {
                stopped: AtomicBool::new(false),
                control_tx: sink.control_tx.clone(),
            });
            ivar_slot(&d, STOP_IVAR_NAME)
                .store(Arc::into_raw(stop) as *mut c_void, Ordering::Release);
            d
        };
        self.delegate = Some(delegate.clone());

        // the delegate doubles as SCStreamDelegate for invalidation
        let stream = unsafe {
            let alloc: *mut AnyObject = msg_send![cls_stream, alloc];
            let s: *mut AnyObject = msg_send![alloc, initWithFilter: &*filter, configuration: &*config, delegate: &*delegate];
            retain_new(s).ok_or_else(err_setup)?
        };
        self.stream = Some(stream.clone());
        self._content_filter = Some(filter);
        self._config = Some(config);

        // UserInteractive serial delivery queue, same as the video path
        let ui_target = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
            DispatchQoS::UserInteractive,
        ));
        let queue =
            DispatchQueue::new_with_target("com.screenextend.sck.audio", None, Some(&ui_target));
        self._queue = Some(queue.clone());

        let mut add_err: *mut AnyObject = ptr::null_mut();
        let added: bool = unsafe {
            let r: Bool = msg_send![
                &*stream,
                addStreamOutput: &*delegate,
                type: SC_OUTPUT_TYPE_AUDIO,
                sampleHandlerQueue: &*queue,
                error: &mut add_err,
            ];
            r.as_bool()
        };
        if !added {
            self.teardown();
            return Err(AudioCaptureError::Setup(
                "addStreamOutput(audio) failed".into(),
            ));
        }

        // startCapture bridged async --> sync
        let (tx, rx) = mpsc::channel::<Option<(Option<String>, i64, String)>>();
        let handler = RcBlock::new(move |error: *mut AnyObject| {
            let _ = tx.send(
                (!error.is_null()).then(|| crate::macos_utils::streamer::sck::nserror_parts(error)),
            );
        });
        unsafe {
            let _: () =
                msg_send![&*stream, startCaptureWithCompletionHandler: RcBlock::as_ptr(&handler)];
        }
        // a start that fails or answers late may still be running: stop it, blank the ivar and
        // drain the queue before the ctx is freed
        match rx.recv_timeout(SCK_CALL_TIMEOUT) {
            Ok(None) => {}
            Ok(Some((domain, code, detail))) => {
                self.teardown();
                return Err(AudioCaptureError::StartRefused(
                    crate::streamer::capture_stop::StopSignal::start_refused(
                        domain.as_deref(),
                        code,
                    ),
                    format!("SCK startCapture failed: {detail}"),
                ));
            }
            Err(_) => {
                self.teardown();
                return Err(AudioCaptureError::Setup(
                    "SCK startCapture timed out".into(),
                ));
            }
        }

        sink.diagnostics
            .sample_rate
            .store(48_000, Ordering::Relaxed);
        sink.diagnostics
            .channels
            .store(format::OUT_CHANNELS as u32, Ordering::Relaxed);

        crate::tprintln!("audio: ScreenCaptureKit audio started (48kHz stereo + 2x2 dummy video)");
        Ok(())
    }
}

impl AudioSource for SckAudioCapture {
    fn start(&mut self, sink: AudioFrameSink) -> Result<(), AudioCaptureError> {
        self.sink = Some(sink.clone());
        self.build_and_start(&sink)
    }

    /// SCK stopped the stream (a display went away, the system revoked capture): build a new
    /// one. A failure leaves nothing running and is returned.
    fn reacquire(&mut self) -> Result<(), AudioCaptureError> {
        self.log_off_rate();
        crate::tprintln!("audio: rebuilding the ScreenCaptureKit audio stream");
        self.teardown();
        match self.sink.clone() {
            Some(sink) => self.build_and_start(&sink),
            None => Ok(()),
        }
    }

    fn stop(&mut self) {
        self.log_off_rate();
        self.teardown();
        self.sink = None;
    }

    fn backend_name(&self) -> &'static str {
        "screencapturekit"
    }

    fn maintain(&mut self) {
        if self.ctx.is_null() {
            return;
        }
        // SAFETY: ctx is live until teardown, which runs on this same thread
        let ctx = unsafe { &*self.ctx };
        let old = ctx.retired.swap(ptr::null_mut(), Ordering::Acquire);
        if !old.is_null() {
            // SAFETY: the queue handed this converter back and no longer touches it
            drop(unsafe { Box::from_raw(old) });
        }
        let want = ctx.wanted_rate.load(Ordering::Relaxed);
        if want != 0 && want != ctx.built_rate.load(Ordering::Relaxed) {
            let built = Box::into_raw(Box::new(Converter::with_rate(want, SCRATCH_FRAMES)));
            ctx.built_rate.store(want, Ordering::Relaxed);
            let prev = ctx.fresh.swap(built, Ordering::AcqRel);
            if !prev.is_null() {
                // SAFETY: never taken by the queue (it swaps `fresh` to null when it does)
                drop(unsafe { Box::from_raw(prev) });
            }
        }
        self.log_off_rate();
    }

    fn nonsilent_samples(&self) -> u64 {
        if self.nonsilent_probe.is_null() {
            0
        } else {
            // SAFETY: the counter lives in the boxed ctx, alive until stop() nulls this pointer
            unsafe { &*self.nonsilent_probe }.load(Ordering::Relaxed)
        }
    }
}

impl SckAudioCapture {
    /// The once-only note that SCK ignored the requested rate, read off the delivery queue.
    fn log_off_rate(&mut self) {
        if self.ctx.is_null() || self.off_rate_logged != 0 {
            return;
        }
        // SAFETY: ctx is live until teardown frees it
        let rate = unsafe { &*self.ctx }.off_rate.load(Ordering::Relaxed);
        if rate != 0 {
            self.off_rate_logged = rate;
            crate::tprintln!(
                "audio: ScreenCaptureKit delivered {rate} Hz, not the 48000 it was asked for; \
                 converted to 48000 Hz"
            );
        }
    }

    fn teardown(&mut self) {
        // order matters: releasing the stream, delegate and queue does not drain blocks already
        // enqueued, and `stopCaptureWithCompletionHandler:` is not documented as a barrier against
        // an in-flight `stream:didOutputSampleBuffer:ofType:` (unlike the Process Tap's
        // `AudioDeviceDestroyIOProcID`, documented not to return while the IOProc runs), so the
        // barrier is built by hand

        // blank the ctx ivar first: a callback that starts after this sees null and returns, and
        // one already past that read is covered by the queue drain below
        if let Some(delegate) = &self.delegate {
            // SAFETY: `delegate` is an instance of `delegate_class`, which declares the ivar
            unsafe { set_ctx_ivar(delegate, ptr::null_mut()) };
        }

        let already_stopped = self.delegate.as_deref().is_some_and(stream_already_stopped);
        // a stream SCK already ended may never answer a stop
        if let Some(stream) = self.stream.as_ref().filter(|_| !already_stopped) {
            let (tx, rx) = mpsc::channel::<()>();
            let handler = RcBlock::new(move |_error: *mut AnyObject| {
                let _ = tx.send(());
            });
            // SAFETY: stopping a running stream; safe from any thread
            unsafe {
                let _: () = msg_send![
                    &**stream,
                    stopCaptureWithCompletionHandler: RcBlock::as_ptr(&handler)
                ];
            }
            if rx.recv_timeout(SCK_CALL_TIMEOUT).is_err() {
                crate::teprintln!(
                    "audio: SCK stopCapture did not complete within {SCK_CALL_TIMEOUT:?}"
                );
            }
        }

        // the delivery queue is serial, so a sync block cannot run until every handler queued
        // ahead of it has returned: the guarantee the ctx box needs before it is freed
        if let Some(queue) = &self._queue {
            queue.exec_sync(|| {});
        }

        self.stream = None;
        self.delegate = None;
        self._content_filter = None;
        self._config = None;
        self._queue = None;
        self.nonsilent_probe = ptr::null();
        if !self.ctx.is_null() {
            // SAFETY: the ivar is null, the stream is stopped, and the serial delivery queue has
            // been drained to a barrier, so no handler can still be holding this pointer.
            drop(unsafe { Box::from_raw(self.ctx) });
            self.ctx = ptr::null_mut();
        }
    }
}

impl Drop for SckAudioCapture {
    fn drop(&mut self) {
        if self.stream.is_some() || !self.ctx.is_null() {
            self.teardown();
        }
    }
}

fn delegate_class() -> &'static AnyClass {
    use std::sync::OnceLock;
    static CLS: OnceLock<usize> = OnceLock::new();
    let ptr = *CLS.get_or_init(|| {
        if let Some(existing) = AnyClass::get(DELEGATE_CLASS_NAME) {
            return existing as *const AnyClass as usize;
        }
        let superclass = AnyClass::get(c"NSObject").expect("NSObject present");
        let mut builder = ClassBuilder::new(DELEGATE_CLASS_NAME, superclass)
            .expect("ClassBuilder for SCK audio delegate");
        builder.add_ivar::<*mut c_void>(CTX_IVAR_NAME);
        builder.add_ivar::<*mut c_void>(STOP_IVAR_NAME);
        unsafe {
            builder.add_method(
                sel!(dealloc),
                delegate_dealloc as unsafe extern "C-unwind" fn(*mut AnyObject, Sel),
            );
        }
        unsafe {
            builder.add_method(
                sel!(stream:didOutputSampleBuffer:ofType:),
                did_output_audio
                    as extern "C-unwind" fn(
                        *mut AnyObject,
                        Sel,
                        *mut AnyObject,
                        *mut AnyObject,
                        isize,
                    ),
            );
        }
        unsafe {
            builder.add_method(
                sel!(stream:didStopWithError:),
                did_stop
                    as extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, *mut AnyObject),
            );
            builder.add_method(
                sel!(userDidStopStream:),
                user_did_stop as extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject),
            );
        }
        for name in [c"SCStreamOutput", c"SCStreamDelegate"] {
            if let Some(proto) = objc2::runtime::AnyProtocol::get(name) {
                builder.add_protocol(proto);
            }
        }
        builder.register() as *const AnyClass as usize
    });
    // SAFETY: the stored usize is a `&'static AnyClass`
    unsafe { &*(ptr as *const AnyClass) }
}

/// SCK ended the stream on its own, for whatever reason (on 26.7.1 the menu-bar Stop on the
/// audio entry gives -3817). The capture thread rebuilds it, since audio belongs to no device.
/// Reads only the delegate's own `StopState`: SCK calls this off the sample-handler queue.
extern "C-unwind" fn did_stop(
    this: *mut AnyObject,
    _cmd: Sel,
    _stream: *mut AnyObject,
    error: *mut AnyObject,
) {
    let (domain, code, detail) = crate::macos_utils::streamer::sck::nserror_parts(error);
    note_stop(
        this,
        crate::streamer::capture_stop::StopSignal::sck(domain.as_deref(), code),
        &detail,
    );
}

/// The system sharing UI's stop (see the video delegate's `user_did_stop`).
extern "C-unwind" fn user_did_stop(this: *mut AnyObject, _cmd: Sel, _stream: *mut AnyObject) {
    note_stop(
        this,
        crate::streamer::capture_stop::StopSignal::SckUserDidStop,
        "userDidStopStream",
    );
}

fn note_stop(
    this: *mut AnyObject,
    signal: crate::streamer::capture_stop::StopSignal,
    detail: &str,
) {
    let Some(this) = NonNull::new(this) else {
        return;
    };
    // SAFETY: `this` is a live instance of our delegate class for the call, and SCK holds it
    // for the call, so its `dealloc` cannot run underneath
    let stop = unsafe { ivar_slot(this.as_ref(), STOP_IVAR_NAME) }.load(Ordering::Acquire);
    if stop.is_null() {
        return;
    }
    // SAFETY: set from `Arc::into_raw` at creation, released only in `dealloc`
    let stop = unsafe { &*(stop as *const StopState) };
    if stop.stopped.swap(true, Ordering::AcqRel) {
        return;
    }
    crate::tprintln!("audio: ScreenCaptureKit stopped the audio stream unasked ({detail})");
    if let Some(tx) = &stop.control_tx {
        let _ = tx.try_send(ControlMsg::Stopped(signal));
    }
}

/// Whether SCK has already ended this delegate's stream, so there is nothing left to stop.
fn stream_already_stopped(delegate: &AnyObject) -> bool {
    // SAFETY: the caller passes our delegate
    let p = unsafe { ivar_slot(delegate, STOP_IVAR_NAME) }.load(Ordering::Acquire);
    // SAFETY: set from `Arc::into_raw`, released only in `dealloc`, and the caller holds the
    // delegate
    !p.is_null()
        && unsafe { &*(p as *const StopState) }
            .stopped
            .load(Ordering::Acquire)
}

/// Releases the delegate's `StopState`, then lets NSObject finish.
unsafe extern "C-unwind" fn delegate_dealloc(this: *mut AnyObject, _cmd: Sel) {
    // SAFETY: called once, by the runtime, on a live instance of our class
    unsafe {
        let p = ivar_slot(&*this, STOP_IVAR_NAME).swap(ptr::null_mut(), Ordering::AcqRel);
        if !p.is_null() {
            drop(Arc::from_raw(p as *const StopState));
        }
        let superclass = AnyClass::get(c"NSObject").expect("NSObject present");
        let _: () = msg_send![super(&*this, superclass), dealloc];
    }
}

extern "C-unwind" fn did_output_audio(
    this: *mut AnyObject,
    _cmd: Sel,
    _stream: *mut AnyObject,
    sample: *mut AnyObject,
    of_type: isize,
) {
    if of_type != SC_OUTPUT_TYPE_AUDIO {
        return; // ignore the dummy video / any other output
    }
    let (Some(this), Some(sample)) = (NonNull::new(this), NonNull::new(sample)) else {
        return;
    };
    // SAFETY: `this` is a live instance of our delegate class for the call
    let ctx_ptr = unsafe { get_ctx_ivar(this.as_ref()) };
    if ctx_ptr.is_null() {
        return;
    }
    // SAFETY: ctx lives until stop() frees it, after the stream is released and its queue drained
    let ctx = unsafe { &*ctx_ptr };
    // SAFETY: the SCK sample buffer is a CMSampleBuffer, valid for the callback's duration
    let sample = unsafe { sample.cast::<CMSampleBuffer>().as_ref() };

    handle_audio_sample(sample, ctx);
}

#[allow(deprecated)]
fn handle_audio_sample(sample: &CMSampleBuffer, ctx: &OutputCtx) {
    // SAFETY: `sample` is a valid CMSampleBuffer; the getter returns a retained format description
    let Some(fmt) = (unsafe { objc2_core_media::CMSampleBufferGetFormatDescription(sample) })
    else {
        return;
    };
    // SAFETY: returns a read-only pointer to the ASBD owned by `fmt`, valid while `fmt` is alive
    let asbd_ptr = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&fmt) };
    if asbd_ptr.is_null() {
        return;
    }
    let asbd = unsafe { *asbd_ptr };
    let Ok(desc): Result<AudioFormatDesc, _> = format::parse_asbd(&asbd) else {
        return;
    };

    // `setSampleRate: 48000` is only a request; another rate is converted. Noted for the
    // control side to log, no allocation here.
    if desc.sample_rate != 48_000 {
        let _ = ctx.off_rate.compare_exchange(
            0,
            desc.sample_rate,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    // SAFETY: single-thread access to the scratch cells on the SCK delivery queue
    let abl_bytes: &mut [u8] = unsafe { &mut *ctx.abl_scratch.get() };
    let abl = abl_bytes.as_mut_ptr() as *mut AudioBufferList;
    let mut block_buf: *mut CMBlockBuffer = ptr::null_mut();
    // SAFETY: floor-present CoreMedia call; `abl` has `abl_bytes.len()` writable bytes
    let st = unsafe {
        objc2_core_media::CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sample,
            ptr::null_mut(),
            abl,
            abl_bytes.len(),
            None,
            None,
            kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
            &mut block_buf,
        )
    };
    let _block_owner = NonNull::new(block_buf).map(|p| {
        // SAFETY: +1 CMBlockBuffer from the call above
        unsafe { CFRetained::from_raw(p) }
    });
    if st != 0 {
        return;
    }

    // SAFETY: `abl` was filled by the call; read its buffers
    let list = unsafe { &*abl };
    let nbuf = list.mNumberBuffers as usize;
    if nbuf == 0 {
        return;
    }
    // SAFETY: `mBuffers` is a flexible array of `mNumberBuffers` AudioBuffers
    let bufs = unsafe { std::slice::from_raw_parts(list.mBuffers.as_ptr(), nbuf) };

    // SAFETY: single-thread access on the delivery queue
    let (out, to48k) = unsafe { (&mut *ctx.f32_scratch.get(), &mut *ctx.to48k.get()) };
    if desc.sample_rate != 48_000 && to48k.rate() != desc.sample_rate {
        // take a converter the worker built, handing the old one back; never allocate here
        if ctx.retired.load(Ordering::Acquire).is_null() {
            let p = ctx.fresh.swap(ptr::null_mut(), Ordering::AcqRel);
            if !p.is_null() {
                // SAFETY: `p` came from `Box::into_raw` and is ours until stored in `retired`
                std::mem::swap(to48k, unsafe { &mut *p });
                ctx.retired.store(p, Ordering::Release);
            }
        }
        if to48k.rate() != desc.sample_rate {
            ctx.wanted_rate.store(desc.sample_rate, Ordering::Relaxed);
            return;
        }
    }
    let t0 = sample_host_ns(sample);
    let rate = desc.sample_rate.max(1) as u64;
    // SAFETY: the block buffer retained above keeps every `mData` alive for this call
    unsafe {
        format::convert_buffer_list(bufs, &desc, out, to48k, |frame, offset| {
            let nonsilent = frame.iter().filter(|x| x.abs() > SILENCE_THRESHOLD).count() as u64;
            if nonsilent > 0 {
                ctx.nonsilent_samples
                    .fetch_add(nonsilent, Ordering::Relaxed);
            }
            let dropped = ctx
                .producer
                .push_at(frame, t0 + offset as u64 * 1_000_000_000 / rate);
            if dropped > 0 {
                ctx.diag
                    .dropped_backpressure
                    .fetch_add(dropped as u64, Ordering::Relaxed);
            }
        });
    }
}

/// Host-clock time of an SCK audio chunk, from its presentation timestamp.
///
/// SCK stamps sample buffers on the host time base, so the stamp's age against
/// `mach_absolute_time` is the delivery latency, and subtracting it from the shared clock gives
/// the capture instant. A stamp in the future or over a second old means another epoch: delivery
/// time is used instead.
fn sample_host_ns(sample: &CMSampleBuffer) -> u64 {
    let now = crate::streamer::audio::host_now_ns();
    // SAFETY: floor-present CoreMedia accessor on a sample buffer live for this call
    let pts = unsafe { sample.presentation_time_stamp() };
    if !pts.flags.contains(CMTimeFlags::Valid) || pts.timescale <= 0 || pts.value <= 0 {
        return now;
    }
    let pts_ns = (pts.value as i128 * 1_000_000_000i128) / pts.timescale as i128;
    let mach_ns = mach::mach_delta_ns(0, mach::mach_now()) as i128;
    let age = mach_ns - pts_ns;
    if !(0..=1_000_000_000).contains(&age) {
        return now;
    }
    now.saturating_sub(age as u64)
}

fn runtime_class(name: &CStr) -> Result<&'static AnyClass, AudioCaptureError> {
    AnyClass::get(name).ok_or_else(|| {
        AudioCaptureError::Unsupported(format!(
            "{} not present (needs macOS 13.0+)",
            name.to_string_lossy()
        ))
    })
}

unsafe fn retain_new(obj: *mut AnyObject) -> Option<Retained<AnyObject>> {
    let ptr = NonNull::new(obj)?;
    unsafe { Retained::from_raw(ptr.as_ptr()) }
}

fn err_setup() -> AudioCaptureError {
    AudioCaptureError::Setup("SCK Obj-C construction returned nil".into())
}

/// A pointer ivar of our delegate class, read and written atomically: the sample-handler queue,
/// SCK's own queue and the capture thread all touch these.
unsafe fn ivar_slot<'a>(delegate: &'a AnyObject, name: &CStr) -> &'a AtomicPtr<c_void> {
    let ivar = delegate
        .class()
        .instance_variable(name)
        .expect("SCK audio delegate ivar");
    // SAFETY: declared as `*mut c_void` on this class; `AtomicPtr` has the same layout
    unsafe { &*(ivar.load_ptr::<*mut c_void>(delegate) as *const AtomicPtr<c_void>) }
}

unsafe fn set_ctx_ivar(delegate: &AnyObject, ctx: *mut OutputCtx) {
    // SAFETY: the caller passes our delegate
    unsafe { ivar_slot(delegate, CTX_IVAR_NAME) }.store(ctx.cast(), Ordering::Release);
}

unsafe fn get_ctx_ivar(delegate: &AnyObject) -> *mut OutputCtx {
    if delegate.class().instance_variable(CTX_IVAR_NAME).is_none() {
        return ptr::null_mut();
    }
    // SAFETY: the caller passes our delegate
    unsafe { ivar_slot(delegate, CTX_IVAR_NAME) }
        .load(Ordering::Acquire)
        .cast()
}

/// `SCShareableContent` is a prompting API while unauthorized, hence the permit.
///
/// Audio rides any display, so it takes the one least likely to vanish: the main display
/// unless this process created it, else the first display not ours, else any. An empty list
/// or a late answer is retried (right after a wake or a display change both happen).
fn resolve_display(
    cls_content: &AnyClass,
    permit: crate::macos_utils::permissions::PromptPermit,
) -> Result<Retained<AnyObject>, AudioCaptureError> {
    let deadline = std::time::Instant::now() + CONTENT_DEADLINE;
    let mut last = AudioCaptureError::Setup("SCShareableContent was not asked".into());
    for attempt in 0..CONTENT_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(CONTENT_RETRY);
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match fetch_display(cls_content, &permit, left) {
            Ok(d) => return Ok(d),
            Err(e) => {
                crate::teprintln!(
                    "audio: ScreenCaptureKit display list, attempt {} of {CONTENT_ATTEMPTS}: {e}",
                    attempt + 1
                );
                last = e;
            }
        }
    }
    Err(last)
}

fn fetch_display(
    cls_content: &AnyClass,
    _permit: &crate::macos_utils::permissions::PromptPermit,
    timeout: Duration,
) -> Result<Retained<AnyObject>, AudioCaptureError> {
    let ours = crate::macos_utils::virtual_display::our_display_ids();
    // SAFETY: floor-present CoreGraphics call
    let main = unsafe { objc2_core_graphics::CGMainDisplayID() };
    let (tx, rx) = mpsc::channel::<Result<Option<usize>, String>>();
    let handler = RcBlock::new(move |content: *mut AnyObject, error: *mut AnyObject| {
        if !error.is_null() {
            // SAFETY: a valid NSError for the block's duration
            let code: isize = unsafe { msg_send![&*error, code] };
            let _ = tx.send(Err(format!("{} (code {code})", nserror_description(error))));
            return;
        }
        if content.is_null() {
            let _ = tx.send(Err("no content and no error".into()));
            return;
        }
        // SAFETY: `content` is a valid (+0) SCShareableContent for the block's duration
        let found = unsafe { pick_display(&*content, main, &ours) };
        // a reply after the wait gave up has no receiver: release the display it retained
        if let Err(std::sync::mpsc::SendError(Ok(Some(raw)))) =
            tx.send(Ok(found.map(|d| Retained::into_raw(d) as usize)))
        {
            // SAFETY: the +1 from `Retained::into_raw` above
            drop(unsafe { Retained::from_raw(raw as *mut AnyObject) });
        }
    });
    // SAFETY: standard class method; the block is copied by SCK and invoked once
    unsafe {
        let _: () = msg_send![
            cls_content,
            getShareableContentWithCompletionHandler: RcBlock::as_ptr(&handler),
        ];
    }
    match rx.recv_timeout(timeout) {
        Ok(Ok(Some(raw))) => {
            let ptr = NonNull::new(raw as *mut AnyObject).ok_or(AudioCaptureError::Setup(
                "no display available for SCK audio".into(),
            ))?;
            // SAFETY: re-wrap the +1 retain leaked across the channel
            Ok(unsafe { Retained::from_raw(ptr.as_ptr()).unwrap() })
        }
        Ok(Ok(None)) => Err(AudioCaptureError::Setup(
            "SCShareableContent listed no displays".into(),
        )),
        Ok(Err(e)) => Err(AudioCaptureError::Setup(format!(
            "SCShareableContent failed: {e}"
        ))),
        Err(_) => Err(AudioCaptureError::Setup(format!(
            "SCShareableContent did not answer within {} ms",
            timeout.as_millis()
        ))),
    }
}

/// The main display unless it is one of ours, else the first not ours, else the first.
unsafe fn pick_display(
    content: &AnyObject,
    main: u32,
    ours: &std::collections::HashSet<u32>,
) -> Option<Retained<AnyObject>> {
    let displays: Retained<AnyObject> = unsafe { msg_send![content, displays] };
    let count: usize = unsafe { msg_send![&*displays, count] };
    let mut ids = Vec::with_capacity(count);
    for i in 0..count {
        let d: *mut AnyObject = unsafe { msg_send![&*displays, objectAtIndex: i] };
        if d.is_null() {
            continue;
        }
        let id: u32 = unsafe { msg_send![&*d, displayID] };
        ids.push((i, id));
    }
    let pick = display_choice(
        &ids.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
        main,
        ours,
    )?;
    let d: *mut AnyObject = unsafe { msg_send![&*displays, objectAtIndex: ids[pick].0] };
    NonNull::new(d).map(|_| unsafe { Retained::retain(d).unwrap() })
}

/// Index into `ids` of the display to capture audio on.
pub(crate) fn display_choice(
    ids: &[u32],
    main: u32,
    ours: &std::collections::HashSet<u32>,
) -> Option<usize> {
    if ids.is_empty() {
        return None;
    }
    ids.iter()
        .position(|&id| id == main && !ours.contains(&id))
        .or_else(|| ids.iter().position(|id| !ours.contains(id)))
        .or(Some(0))
}

fn nserror_description(error: *mut AnyObject) -> String {
    if error.is_null() {
        return "unknown error".to_string();
    }
    // SAFETY: `error` is a valid NSError for the call
    let desc: *mut NSString = unsafe { msg_send![&*error, localizedDescription] };
    if desc.is_null() {
        "unknown error".to_string()
    } else {
        unsafe { &*desc }.to_string()
    }
}
