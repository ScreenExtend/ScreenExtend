pub mod branding;
pub mod hal;
pub mod installer;
pub mod playthrough;
pub mod probe;
pub mod routing;
pub mod shm_reader;
pub mod volume_keys;
pub mod volume_proxy;

#[cfg(test)]
mod test;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use objc2_core_audio::AudioObjectID;

use super::ring;
use super::{AudioCaptureError, AudioFrameSink, AudioSource};
use playthrough::{MonitorGain, Playthrough};
use routing::{
    DefaultChange, DeviceAges, HalDefaultDevicePort, Router, RoutingEvent, RoutingListeners,
};
use shm_reader::{CaptureTargets, Reader, Transport};
use volume_proxy::{VolumeEvent, VolumeListeners};

const MONITOR_RING_CAPACITY: usize = 1 << 16;

struct ControlHandle {
    stop_tx: crossbeam_channel::Sender<()>,
    join: Option<JoinHandle<()>>,
}

impl Drop for ControlHandle {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(());
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

pub struct LegacyVirtualDeviceSource {
    control: Option<ControlHandle>,
    nonsilent: Arc<AtomicU64>,
}

impl LegacyVirtualDeviceSource {
    pub fn new() -> Self {
        Self {
            control: None,
            nonsilent: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl Default for LegacyVirtualDeviceSource {
    fn default() -> Self {
        Self::new()
    }
}

/// Give the default output back on quit.
///
/// The control thread restores it on a clean stop, but quitting the app never stops capture.
/// `recover` treats our own pid as gone, so it does the job here too.
pub fn restore_on_exit() {
    if !routing::RoutingState::load(&routing::default_state_path()).changed {
        return;
    }
    routing::recover_on_launch();
    routing::release_watchdog_if_restored();
}

impl AudioSource for LegacyVirtualDeviceSource {
    fn start(&mut self, sink: AudioFrameSink) -> Result<(), AudioCaptureError> {
        let our_device = probe::device_present().ok_or_else(|| {
            AudioCaptureError::Unsupported("ScreenExtend Audio device not found".into())
        })?;

        if let Some((lo, hi)) = hal::buffer_frame_size_range(our_device) {
            let target = 128u32.clamp(lo, hi);
            let st = hal::set_buffer_frame_size(our_device, target);
            let got = hal::buffer_frame_size(our_device).unwrap_or(target);
            crate::tprintln!(
                "audio(legacy): buffer frame size range [{lo},{hi}] → requested {target}, got {got} \
                 ({:.2} ms @ 48 kHz), st={st}",
                got as f64 / 48.0
            );
            // feeds the `period=` field of the 2 s diagnostics summary
            sink.diagnostics.period_frames.store(got, Ordering::Relaxed);
        }

        let (mon_prod, mon_cons) = ring::ring(MONITOR_RING_CAPACITY);
        let mon_cons = Arc::new(mon_cons);

        let gain = MonitorGain::new();

        let mut router = Router::new(
            HalDefaultDevicePort,
            branding::DEVICE_UID.to_string(),
            routing::default_state_path(),
        );
        router
            .activate(routing::now_secs())
            .map_err(AudioCaptureError::Setup)?;

        routing::install_watchdog_agent();

        let targets = CaptureTargets {
            encoder: Arc::clone(&sink.producer),
            monitor: Arc::new(mon_prod),
            diagnostics: Arc::clone(&sink.diagnostics),
            control_tx: sink.control_tx.clone(),
            nonsilent: Arc::clone(&self.nonsilent),
        };
        let reader = shm_reader::start(our_device, targets.clone());
        let transport = reader.transport();

        sink.diagnostics
            .sample_rate
            .store(48_000, Ordering::Relaxed);
        sink.diagnostics.channels.store(2, Ordering::Relaxed);

        let target =
            routing::preferred_playthrough_device(branding::DEVICE_UID, router.saved_uid())
                .unwrap_or(0);
        // the driver loads at full volume; start from what the real device is set to
        volume_proxy::seed_from_real(our_device, target);
        let playthrough = Playthrough::start(target, Arc::clone(&mon_cons), Arc::clone(&gain));
        if playthrough.is_none() {
            crate::teprintln!(
                "audio(legacy): no usable output device for playthrough. Capture continues, but \
                 local monitoring is silent until a device appears"
            );
        }

        volume_proxy::apply(our_device, target, &gain);

        let (routing_tx, routing_rx) = crossbeam_channel::bounded::<RoutingEvent>(16);
        let (volume_tx, volume_rx) = crossbeam_channel::bounded::<VolumeEvent>(16);
        let routing_listeners = RoutingListeners::register(routing_tx.clone());
        let volume_listeners = VolumeListeners::register(our_device, volume_tx.clone());
        let format_listener = routing::FormatListener::register(target, routing_tx.clone());

        let mut device_ages = DeviceAges::new();
        routing::note_devices(
            &mut device_ages,
            &routing::output_uids(branding::DEVICE_UID),
            None,
        );

        let (stop_tx, stop_rx) = crossbeam_channel::bounded::<()>(1);

        // bound before the control thread exists, so its unbind on a switch-away cannot lose
        // the race to this
        volume_keys::bind_device(our_device);

        let runtime = ControlRuntime {
            router,
            reader,
            targets,
            playthrough,
            playthrough_target: target,
            our_device,
            our_device_changed_at: None,
            device_ages,
            gain,
            mon_cons,
            _routing_listeners: routing_listeners,
            volume_listeners,
            format_listener,
            routing_tx,
            routing_rx,
            volume_tx,
            volume_rx,
            stop_rx,
        };

        let join = match std::thread::Builder::new()
            .name("se-audio-legacy-ctl".into())
            .spawn(move || runtime.run())
        {
            Ok(j) => j,
            Err(e) => {
                // the runtime went down with the closure, and its Router's Drop restored the
                // default output
                volume_keys::unbind();
                routing::release_watchdog_if_restored();
                return Err(AudioCaptureError::Setup(format!(
                    "control thread spawn failed: {e}"
                )));
            }
        };

        let key_mechanism = if volume_keys::is_active() {
            "event_tap_fallback"
        } else {
            "device_volume_control"
        };

        crate::tprintln!(
            "audio(legacy): virtual device active (transport={}, playthrough_dev={target}, \
             volume_keys={key_mechanism})",
            transport.as_str()
        );

        self.control = Some(ControlHandle {
            stop_tx,
            join: Some(join),
        });
        Ok(())
    }

    fn stop(&mut self) {
        self.control = None;
        volume_keys::unbind();
    }

    fn backend_name(&self) -> &'static str {
        "virtual_device"
    }

    fn reacquire(&mut self) -> Result<(), AudioCaptureError> {
        Ok(())
    }

    fn nonsilent_samples(&self) -> u64 {
        self.nonsilent.load(Ordering::Relaxed)
    }
}

struct ControlRuntime {
    router: Router<HalDefaultDevicePort>,
    reader: Reader,
    targets: CaptureTargets,
    playthrough: Option<Playthrough>,
    playthrough_target: AudioObjectID,
    our_device: AudioObjectID,
    /// when our device last came back under a new id (a `coreaudiod` restart)
    our_device_changed_at: Option<Instant>,
    device_ages: DeviceAges,
    gain: Arc<MonitorGain>,
    mon_cons: Arc<ring::Consumer>,
    _routing_listeners: RoutingListeners,
    volume_listeners: VolumeListeners,
    format_listener: Option<routing::FormatListener>,
    routing_tx: crossbeam_channel::Sender<RoutingEvent>,
    routing_rx: crossbeam_channel::Receiver<RoutingEvent>,
    volume_tx: crossbeam_channel::Sender<VolumeEvent>,
    volume_rx: crossbeam_channel::Receiver<VolumeEvent>,
    stop_rx: crossbeam_channel::Receiver<()>,
}

/// How often the control thread reports playthrough underruns.
///
/// The IOProc can only bump two atomics; saying anything about them is this thread's job.
const UNDERRUN_REPORT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

impl ControlRuntime {
    fn run(mut self) {
        let mut reported_underruns = 0u32;
        loop {
            crossbeam_channel::select! {
                recv(self.stop_rx) -> _ => break,
                recv(self.routing_rx) -> msg => {
                    if let Ok(event) = msg {
                        self.on_routing(event);
                    }
                }
                recv(self.volume_rx) -> msg => {
                    if msg.is_ok() {
                        volume_proxy::apply(self.our_device, self.playthrough_target, &self.gain);
                    }
                }
                default(UNDERRUN_REPORT_INTERVAL) => {
                    self.report_underruns(&mut reported_underruns);
                }
            }
        }
        let restored = self.router.restore();
        // a clean stop leaves nothing for the post-crash agent to recover, so it goes with us
        routing::release_watchdog_if_restored();
        if restored {
            crate::tprintln!("audio(legacy): stopped; default output restored");
        } else {
            crate::teprintln!("audio(legacy): stopped; default output could not be restored");
        }
    }

    /// Says when the monitor ring has run dry and what the drift loop paid for it. The setpoint
    /// starts at three output IO periods and is raised only by a measured underrun, so a `bump`
    /// that keeps climbing means the floor is too low for this machine.
    fn report_underruns(&self, reported: &mut u32) {
        let Some(p) = self.playthrough.as_ref() else {
            return;
        };
        let (underruns, bump) = p.underruns();
        if underruns == *reported {
            return;
        }
        crate::tprintln!(
            "audio(legacy): playthrough underruns {underruns} (+{}), setpoint raised by {bump} \
             frames ({:.1} ms)",
            underruns - *reported,
            bump as f64 / 48.0
        );
        *reported = underruns;
    }

    fn on_routing(&mut self, event: RoutingEvent) {
        match event {
            RoutingEvent::DefaultOutput => self.on_default_output(),
            RoutingEvent::DeviceList => {
                probe::invalidate(); // the driver device may have just appeared or gone
                self.reader.nudge();
                self.refresh_device_ages(Instant::now());
                self.refresh_our_device();
                self.repoint_playthrough();
            }
            RoutingEvent::PlaythroughFormat => {
                if self.router.is_active() && self.playthrough_target != 0 {
                    crate::tprintln!(
                        "audio(legacy): playthrough device {} changed format; re-syncing",
                        self.playthrough_target
                    );
                    self.set_playthrough(self.playthrough_target, false);
                }
            }
        }
    }

    fn on_default_output(&mut self) {
        // the list notification can trail the default change: look now rather than wait for it,
        // including for our own device coming back under a new id
        probe::invalidate();
        self.refresh_our_device();
        let now = Instant::now();
        self.refresh_device_ages(now);
        let ages = &self.device_ages;
        // after a coreaudiod restart macOS may pick a default before our device is back
        let we_just_came_back = self
            .our_device_changed_at
            .is_some_and(|t| now.saturating_duration_since(t) <= routing::ADOPT_WINDOW);
        let change = self.router.on_default_changed(
            |uid| we_just_came_back || routing::newly_connected(ages, uid, now),
            routing::now_secs(),
        );
        match change {
            DefaultChange::Ignore => {}
            DefaultChange::Adopted { new_uid } => {
                crate::tprintln!(
                    "audio(legacy): macOS switched output to newly connected {new_uid}; playing \
                     through it and keeping ScreenExtend Audio as the default"
                );
                let dev = hal::device_by_uid(&new_uid).unwrap_or(0);
                if dev != self.playthrough_target || self.playthrough.is_none() {
                    self.set_playthrough(dev, true);
                }
            }
            DefaultChange::UserSwitchedAway { new_uid } => {
                crate::tprintln!(
                    "audio(legacy): default output switched to {new_uid}; system audio capture \
                     stops for this session"
                );
                self.playthrough = None;
                self.playthrough_target = 0;
                self.format_listener = None;
                volume_keys::unbind();
            }
        }
    }

    fn refresh_device_ages(&mut self, now: Instant) {
        routing::note_devices(
            &mut self.device_ages,
            &routing::output_uids(branding::DEVICE_UID),
            Some(now),
        );
    }

    /// Device ids are not stable across a `coreaudiod` restart: when ours comes back under a new
    /// one, everything holding the old id is re-pointed.
    fn refresh_our_device(&mut self) {
        let Some(dev) = probe::device_present() else {
            return;
        };
        if dev == self.our_device {
            return;
        }
        crate::tprintln!(
            "audio(legacy): ScreenExtend Audio is now device {dev} (was {}); re-binding",
            self.our_device
        );
        self.our_device = dev;
        self.our_device_changed_at = Some(Instant::now());
        self.volume_listeners = VolumeListeners::register(dev, self.volume_tx.clone());
        if self.reader.transport() == Transport::HalInput {
            self.reader.shutdown();
            self.reader = shm_reader::start(dev, self.targets.clone());
        }
        if self.router.is_active() {
            volume_keys::bind_device(dev);
            // the old IOProc is on a dead object even if the output's id happens to match
            let preferred = routing::preferred_playthrough_device(
                branding::DEVICE_UID,
                self.router.saved_uid(),
            )
            .unwrap_or(0);
            // the reloaded driver is back at full volume
            self.set_playthrough(preferred, true);
        }
    }

    fn repoint_playthrough(&mut self) {
        if !self.router.is_active() {
            return;
        }
        let preferred =
            routing::preferred_playthrough_device(branding::DEVICE_UID, self.router.saved_uid())
                .unwrap_or(0);
        if preferred == self.playthrough_target && self.playthrough.is_some() {
            return;
        }
        let seed = preferred != self.playthrough_target;
        self.set_playthrough(preferred, seed);
    }

    /// `seed`: take the virtual device's volume from this device first. Only on a change of
    /// device; a format re-sync must not reset what the user set.
    fn set_playthrough(&mut self, device: AudioObjectID, seed: bool) {
        self.playthrough = None; // drop stops the old IOProc first (RAII)
        self.format_listener = None; // and its format listener
        self.playthrough_target = device;
        if device != 0 {
            if seed {
                volume_proxy::seed_from_real(self.our_device, device);
            }
            self.playthrough =
                Playthrough::start(device, Arc::clone(&self.mon_cons), Arc::clone(&self.gain));
            self.format_listener =
                routing::FormatListener::register(device, self.routing_tx.clone());
            volume_proxy::apply(self.our_device, device, &self.gain);
            crate::tprintln!("audio(legacy): playthrough → device {device}");
        }
    }
}
