use std::net::{IpAddr, Ipv4Addr};

use super::session::{
    SessionAuth, SharedApprovedDevices, SharedBannedDevices, SharedDeviceOverrides,
    SharedDeviceReporter, SharedDisconnectGrace, SharedLocalIps, SharedOtpLimiter, SharedSessions,
    SharedTurnConfig, SharedVirtualDisplay,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum H264Profile {
    #[default]
    Baseline,
    Main,
    High,
}

impl H264Profile {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "baseline" | "base" | "cb" => Some(Self::Baseline),
            "main" => Some(Self::Main),
            "high" => Some(Self::High),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EncoderVendor {
    #[default]
    Auto,
    Nvidia,
    Intel,
    Amd,
    Software,
}

impl EncoderVendor {
    /// The canonical spelling, which is also what `--encoder` accepts.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Nvidia => "nvidia",
            Self::Intel => "intel",
            Self::Amd => "amd",
            Self::Software => "software",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "nvidia" | "nvenc" => Some(Self::Nvidia),
            "intel" | "quicksync" | "qsv" | "onevpl" | "vpl" => Some(Self::Intel),
            "amd" | "amf" | "radeon" | "vce" | "vcn" => Some(Self::Amd),
            "software" | "sw" | "cpu" | "x264" => Some(Self::Software),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScalePercent(u32);

impl ScalePercent {
    pub const MIN: u32 = 10;
    pub const MAX: u32 = 100;

    pub fn new(percent: u32) -> Self {
        ScalePercent(percent.clamp(Self::MIN, Self::MAX))
    }

    pub fn percent(self) -> u32 {
        self.0
    }

    pub fn apply(self, native: u32) -> u32 {
        ((native as u64 * self.0 as u64 + 50) / 100) as u32
    }

    pub fn is_native(self) -> bool {
        self.0 >= Self::MAX
    }

    pub fn parse(s: &str) -> Option<Self> {
        s.trim()
            .trim_end_matches('%')
            .trim()
            .parse::<u32>()
            .ok()
            .map(ScalePercent::new)
    }
}

impl Default for ScalePercent {
    fn default() -> Self {
        ScalePercent(100)
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// What the axum servers bind. `IpAddr`, not `Ipv4Addr`: an IPv6-only network must still
    /// get a listener.
    pub bind_ip: IpAddr,
    pub lan_ip: Option<String>,
    pub local_ips: Option<SharedLocalIps>,
    pub port: u16,
    pub https_port: u16,
    pub monitor: u32,
    pub probe_capture: Option<String>,
    pub probe_dxgi: Option<String>,
    pub probe_encode: Option<String>,
    pub whep_selftest: bool,
    pub probe_live: Option<String>,
    pub synthetic_pattern: bool,
    pub probe_bitrate: bool,
    /// Which scripted pattern `--synthetic-pattern` produces.
    pub workload: crate::streamer::synthetic::Workload,
    /// Paint a large frame number and elapsed-millisecond clock over it, for the
    /// camera-based glass-to-glass method.
    pub counter: bool,
    /// How long a probe runs, in seconds: the self-test streams this long after RTP flows, and
    /// `--live` captures this long. 0 is a liveness check, not a measurement (a baseline run
    /// wants 30 or more).
    pub probe_secs: u64,
    /// Force DXGI Desktop Duplication instead of letting WGC try first: DXGI is otherwise only
    /// a fallback, so it could be measured only by breaking WGC.
    pub force_dxgi: bool,
    pub scale: ScalePercent,
    pub stun_urls: Vec<String>,
    pub turn_url: Option<String>,
    pub turn_username: Option<String>,
    pub turn_credential: Option<String>,
    pub turn_urls: Vec<String>,
    pub turn_secret: Option<String>,
    pub turn_ttl_secs: u64,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    pub fps: Option<u32>,
    pub h264_profile: H264Profile,
    pub max_fps: u32,
    pub max_bitrate_kbps: Option<u32>,
    /// Explicit constant-QP rate control (the `--qp` probe flag). This *replaces* bitrate
    /// control: congestion control cannot move a CONSTQP encoder, so it is a developer knob,
    /// never something the desktop UI sets.
    pub qp: Option<u8>,
    /// The per-device quality slider, expressed as a quality **ceiling**: the encoder may not
    /// spend bits to go below this QP. Rate control stays CBR so the loss-based controller
    /// keeps the top end.
    pub quality_qp: Option<u8>,
    pub intra_refresh: bool,
    /// Whether the pipeline may deliver fewer frames per second than `max_fps` asks for.
    /// `false` (the default): the stream runs at the rate the user chose, an unchanged frame is
    /// repeated at that cadence (not skipped), and no controller lowers it. Copied from
    /// `DeviceOverride::auto_frame_rate` at join, so the pipeline never touches the override map.
    pub auto_frame_rate: bool,
    pub encoder_vendor: EncoderVendor,
    /// The snapshot the standalone probe harness and `--software-encode` set. Prefer
    /// [`Config::software_encode_now`] everywhere that has a live host behind it.
    pub disable_gpu_encode: bool,
    /// The live "GPU video encoding" toggle, when there is an `AppState` behind this config.
    /// A shared handle so encoder selection reads it when it picks a backend: a Settings change
    /// then needs no streamer rebuild, which would disconnect every device.
    pub gpu_encode_toggle: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pub virtual_display: Option<SharedVirtualDisplay>,
    pub session_auth: Option<SessionAuth>,
    pub device_reporter: Option<SharedDeviceReporter>,
    pub device_overrides: Option<SharedDeviceOverrides>,
    pub sessions: Option<SharedSessions>,
    /// The per-device audio sink choice, keyed by device token. Per device rather than per join:
    /// two tabs of one browser share one set of speakers.
    pub audio_sinks: Option<crate::streamer::session::SharedAudioSinks>,
    pub disconnect_grace: Option<SharedDisconnectGrace>,
    pub user_turn: Option<SharedTurnConfig>,
    pub banned_devices: Option<SharedBannedDevices>,
    pub approved_devices: Option<SharedApprovedDevices>,
    pub otp_limiter: Option<SharedOtpLimiter>,
    pub audio_hub: Option<crate::streamer::audio::SharedAudioHub>,
}

pub const DEFAULT_STUN_URL: &str = "stun:stun.l.google.com:19302";

impl Default for Config {
    fn default() -> Self {
        Self {
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            lan_ip: None,
            local_ips: None,
            port: 8080,
            https_port: 8443,
            monitor: 1,
            probe_capture: None,
            probe_dxgi: None,
            probe_encode: None,
            whep_selftest: false,
            probe_live: None,
            synthetic_pattern: false,
            probe_bitrate: false,
            workload: crate::streamer::synthetic::Workload::default(),
            counter: false,
            probe_secs: 0,
            force_dxgi: false,
            scale: ScalePercent::default(),
            stun_urls: vec![DEFAULT_STUN_URL.to_string()],
            turn_url: None,
            turn_username: None,
            turn_credential: None,
            turn_urls: vec![],
            turn_secret: None,
            turn_ttl_secs: 600,
            tls_cert: None,
            tls_key: None,
            fps: None,
            h264_profile: H264Profile::Baseline,
            max_fps: 550,
            max_bitrate_kbps: None,
            qp: None,
            quality_qp: None,
            intra_refresh: false,
            auto_frame_rate: false,
            encoder_vendor: EncoderVendor::Auto,
            disable_gpu_encode: false,
            gpu_encode_toggle: None,
            virtual_display: None,
            session_auth: None,
            device_reporter: None,
            device_overrides: None,
            sessions: None,
            audio_sinks: None,
            disconnect_grace: None,
            user_turn: None,
            banned_devices: None,
            approved_devices: None,
            otp_limiter: None,
            audio_hub: None,
        }
    }
}

impl Config {
    /// Whether this session must encode in software, read live where a live value exists.
    ///
    /// The probe harness has no `AppState`, so it falls back to the snapshot `--software-encode`
    /// set. Read this at encoder-selection time, not at config-build time.
    pub fn software_encode_now(&self) -> bool {
        match self.gpu_encode_toggle.as_ref() {
            Some(flag) => flag.load(std::sync::atomic::Ordering::Relaxed),
            None => self.disable_gpu_encode,
        }
    }

    pub fn from_args() -> Self {
        let mut c = Config::default();
        let args: Vec<String> = std::env::args().collect();
        let mut i = 1;

        let val = |args: &[String], i: usize| -> Option<String> {
            args.get(i + 1).filter(|s| !s.starts_with("--")).cloned()
        };

        while i < args.len() {
            match args[i].as_str() {
                "--help" | "-h" => {
                    print_help();
                    std::process::exit(0);
                }
                "--port" => {
                    if let Some(v) = val(&args, i).and_then(|s| s.parse().ok()) {
                        c.port = v;
                    }
                    i += 2;
                }
                "--https-port" => {
                    if let Some(v) = val(&args, i).and_then(|s| s.parse().ok()) {
                        c.https_port = v;
                    }
                    i += 2;
                }
                "--monitor" => {
                    if let Some(v) = val(&args, i).and_then(|s| s.parse().ok()) {
                        c.monitor = v;
                    }
                    i += 2;
                }
                "--scale" => {
                    if let Some(s) = val(&args, i).and_then(|s| ScalePercent::parse(&s)) {
                        c.scale = s;
                    }
                    i += 2;
                }
                "--stun" => {
                    if let Some(s) = val(&args, i) {
                        c.stun_urls = s
                            .split(',')
                            .map(|u| u.trim().to_string())
                            .filter(|u| !u.is_empty())
                            .collect();
                    }
                    i += 2;
                }
                "--turn-url" => {
                    c.turn_url = val(&args, i);
                    i += 2;
                }
                "--turn-username" => {
                    c.turn_username = val(&args, i);
                    i += 2;
                }
                "--turn-credential" => {
                    c.turn_credential = val(&args, i);
                    i += 2;
                }
                "--turn-secret" => {
                    c.turn_secret = val(&args, i).filter(|s| !s.trim().is_empty());
                    i += 2;
                }
                "--turn-urls" => {
                    if let Some(s) = val(&args, i) {
                        c.turn_urls = s
                            .split(',')
                            .map(|u| u.trim().to_string())
                            .filter(|u| !u.is_empty())
                            .collect();
                    }
                    i += 2;
                }
                "--turn-ttl" => {
                    if let Some(v) = val(&args, i).and_then(|s| s.parse::<u64>().ok()) {
                        c.turn_ttl_secs = v.max(60);
                    }
                    i += 2;
                }
                "--tls-cert" => {
                    c.tls_cert = val(&args, i);
                    i += 2;
                }
                "--tls-key" => {
                    c.tls_key = val(&args, i);
                    i += 2;
                }
                "--fps" => {
                    if let Some(v) = val(&args, i).and_then(|s| s.parse::<u32>().ok()) {
                        c.fps = Some(v.clamp(15, 550));
                    }
                    i += 2;
                }
                "--max-fps" => {
                    if let Some(v) = val(&args, i).and_then(|s| s.parse::<u32>().ok()) {
                        c.max_fps = v.clamp(15, 550);
                    }
                    i += 2;
                }
                "--max-bitrate-kbps" => {
                    c.max_bitrate_kbps = val(&args, i).and_then(|s| s.parse::<u32>().ok());
                    i += 2;
                }
                "--h264-profile" => {
                    if let Some(p) = val(&args, i).and_then(|s| H264Profile::parse(&s)) {
                        c.h264_profile = p;
                    }
                    i += 2;
                }
                "--qp" => {
                    c.qp = val(&args, i)
                        .and_then(|s| s.parse::<u8>().ok())
                        .map(|q| q.clamp(1, 51));
                    i += 2;
                }
                "--intra-refresh" => {
                    if let Some(v) = val(&args, i) {
                        c.intra_refresh = matches!(
                            v.trim().to_ascii_lowercase().as_str(),
                            "on" | "1" | "true" | "yes"
                        );
                    }
                    i += 2;
                }
                "--encoder" => {
                    if let Some(v) = val(&args, i).and_then(|s| EncoderVendor::parse(&s)) {
                        c.encoder_vendor = v;
                    }
                    i += 2;
                }
                "--disable-gpu-encode" => match val(&args, i) {
                    Some(v) => {
                        c.disable_gpu_encode = matches!(
                            v.trim().to_ascii_lowercase().as_str(),
                            "on" | "1" | "true" | "yes"
                        );
                        i += 2;
                    }
                    None => {
                        c.disable_gpu_encode = true;
                        i += 1;
                    }
                },
                "--bind-ip" => {
                    if let Some(ip) = val(&args, i).and_then(|s| s.parse().ok()) {
                        c.bind_ip = ip;
                    }
                    i += 2;
                }
                "--lan-ip" => {
                    c.lan_ip = val(&args, i);
                    i += 2;
                }
                "--probe-capture" => {
                    let (path, step) = match val(&args, i) {
                        Some(p) => (p, 2),
                        None => ("capture_probe.png".to_string(), 1),
                    };
                    c.probe_capture = Some(path);
                    i += step;
                }
                "--probe-dxgi" => {
                    let (path, step) = match val(&args, i) {
                        Some(p) => (p, 2),
                        None => ("dxgi_probe.bmp".to_string(), 1),
                    };
                    c.probe_dxgi = Some(path);
                    i += step;
                }
                "--probe-encode" => {
                    let (path, step) = match val(&args, i) {
                        Some(p) => (p, 2),
                        None => ("out.h264".to_string(), 1),
                    };
                    c.probe_encode = Some(path);
                    i += step;
                }
                "--probe-live" => {
                    let (path, step) = match val(&args, i) {
                        Some(p) => (p, 2),
                        None => ("live.h264".to_string(), 1),
                    };
                    c.probe_live = Some(path);
                    i += step;
                }
                "--whep-selftest" => {
                    c.whep_selftest = true;
                    i += 1;
                }
                "--synthetic-pattern" => {
                    c.synthetic_pattern = true;
                    i += 1;
                }
                "--probe-bitrate" => {
                    c.probe_bitrate = true;
                    i += 1;
                }
                "--workload" => {
                    match val(&args, i)
                        .as_deref()
                        .and_then(crate::streamer::synthetic::Workload::parse)
                    {
                        Some(w) => {
                            c.workload = w;
                            c.synthetic_pattern = true;
                            i += 2;
                        }
                        None => {
                            teprintln!("--workload takes one of: mixed static scroll motion drag");
                            i += 2;
                        }
                    }
                }
                "--counter" => {
                    c.counter = true;
                    i += 1;
                }
                "--capture-backend" => {
                    match val(&args, i).as_deref() {
                        Some("dxgi") => c.force_dxgi = true,
                        Some("wgc") | Some("auto") => c.force_dxgi = false,
                        other => teprintln!(
                            "--capture-backend takes wgc | dxgi | auto (got {other:?}); \
                             leaving it auto"
                        ),
                    }
                    i += 2;
                }
                "--duration" => {
                    if let Some(v) = val(&args, i).and_then(|s| s.parse().ok()) {
                        c.probe_secs = v;
                    }
                    i += 2;
                }
                _ => i += 1,
            }
        }

        c
    }
}

pub fn print_help() {
    tprintln!(
        "ultra-low-latency WebRTC screen streamer\n\
\n\
USAGE: ScreenExtend probe [OPTIONS]   (see `ScreenExtend probe --help`)\n\
\n\
SERVER\n\
  --port <n>              HTTP port (default 8080)\n\
  --https-port <n>        HTTPS port (default 8443)\n\
  --bind-ip <ip>          address to bind/listen on (default 0.0.0.0 = all interfaces)\n\
  --lan-ip <ip>           LAN IP to advertise in the cert SAN + URL hint (default auto-detected)\n\
\n\
CAPTURE / ENCODE\n\
  --monitor <n>           0-based display index (default 1, falls back to 0)\n\
  --scale <10..100>       encode resolution as percent of native (default 100)\n\
  --fps <n>               frame-rate override, 15..550 (default = display refresh)\n\
  --max-fps <n>           cap auto-detected fps, 15..550 (default 550)\n\
  --max-bitrate-kbps <n>  override computed CBR target (default auto)\n\
  --h264-profile <p>      baseline | main | high (default baseline)\n\
  --qp <1..51>            constant-QP rate control instead of CBR: kills flicker on\n\
                          static/dark content (lower = higher quality; try 18-23)\n\
  --intra-refresh <on|off>  rolling intra refresh for passive loss recovery (default off;\n\
                          on = periodic refresh waves can be visible as bands repainting\n\
                          the image; off = steady image, recovers via PLI/FIR -> IDR)\n\
  --encoder <v>           encoder: auto | nvidia | intel | amd | software (default\n\
                          auto = pick by capture adapter; intel = Quick Sync /\n\
                          oneVPL; amd = AMF / VCN, needs the Radeon driver's\n\
                          amfrt64.dll; software = CPU-only libx264 fallback,\n\
                          needs libx264.dll)\n\
  --disable-gpu-encode    force the CPU-only software encoder, skip all hardware\n\
                          paths (discouraged; high CPU cost; for VMs / no-GPU boxes)\n\
  --capture-backend <c>   capture backend: wgc (default) | dxgi | auto. Windows only;\n\
                          dxgi is otherwise only reached by WGC failing first\n\
  --synthetic-pattern     synthetic pattern instead of live capture\n\
  --workload <w>          scripted synthetic workload, implies --synthetic-pattern:\n\
                          mixed (default) | static | scroll | motion | drag\n\
  --counter               overlay a large frame number + elapsed ms clock, for the\n\
                          camera glass-to-glass method\n\
\n\
ICE / TLS\n\
  --stun <a,b,..>         comma-separated STUN urls (default Google STUN)\n\
  --turn-url <url>        static TURN relay url\n\
  --turn-username <u>     static TURN username\n\
  --turn-credential <c>   static TURN credential\n\
  --turn-secret <s>       shared secret of a self-hosted TURN server;\n\
                          enables per-session ephemeral creds (env: SCREENEXTEND_TURN_SECRET)\n\
  --turn-urls <a,b,..>    TURN urls for the self-hosted relay\n\
                          (env: SCREENEXTEND_TURN_URLS; default turn.screenextend.app)\n\
  --turn-ttl <secs>       lifetime of minted TURN credentials (default 600, min 60)\n\
  --tls-cert <path>       PEM certificate (default: cached self-signed)\n\
  --tls-key <path>        PEM private key\n\
\n\
PROBES / SELF-TEST (no browser)\n\
  --probe-capture [path]  one frame -> PNG (default capture_probe.png)\n\
  --probe-dxgi [path]     one frame via DXGI duplication + cursor -> BMP (default dxgi_probe.bmp)\n\
  --probe-encode [path]   300 synthetic frames -> Annex-B (default out.h264)\n\
  --probe-live [path]     150 live frames -> Annex-B (default live.h264)\n\
  --probe-bitrate         exercise adaptive-bitrate reconfigure\n\
  --whep-selftest         in-process WHEP client, assert RTP flows\n\
  --duration <secs>       how long a probe runs: the self-test holds the session open this\n\
                          long after RTP is proven, and --probe-live captures for this long\n\
                          instead of stopping at 150 frames (default 0 = liveness only)\n\
\n\
  -h, --help              print this help and exit"
    );
}

#[cfg(test)]
mod gpu_toggle_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn the_probe_harness_falls_back_to_its_snapshot() {
        let mut c = Config::default();
        assert!(!c.software_encode_now());
        c.disable_gpu_encode = true;
        assert!(c.software_encode_now(), "--software-encode must still work");
    }

    #[test]
    fn a_live_host_reads_the_toggle_rather_than_the_snapshot() {
        let flag = Arc::new(AtomicBool::new(false));
        let c = Config {
            disable_gpu_encode: true, // the stale snapshot
            gpu_encode_toggle: Some(Arc::clone(&flag)),
            ..Config::default()
        };
        assert!(
            !c.software_encode_now(),
            "the handle wins: the snapshot is what went stale"
        );
        flag.store(true, Ordering::Relaxed);
        assert!(c.software_encode_now());
        flag.store(false, Ordering::Relaxed);
        assert!(!c.software_encode_now(), "and it can be turned back on");
    }
}

/// The "highest quality, no matter what" switch (`disableLinkGovernor`): with it on, nothing lowers
/// a stream's quality or frame rate for the link or the bitrate: the link governor and everything
/// it gates (paced resends, and on Windows the slow-link notice), the macOS QP ceiling, the
/// writer's pacing from the bitrate estimate and its lag cut, and adaptive-quality CBR (run at
/// constant QP while it is on). Live: every encode loop and writer reads it per frame, and
/// [`link_governor_generation`] tells a running governor that it moved.
static LINK_GOVERNOR_DISABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Bumped on every change of the switch, so an encode loop notices one at its next submit.
static LINK_GOVERNOR_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

type ToggleHook = Box<dyn Fn(bool) + Send + Sync>;

/// What has to happen outside the encode loops when the switch moves (adaptive-quality sessions
/// renegotiate in place). Installed once, by whoever owns the session map.
static TOGGLE_HOOK: std::sync::OnceLock<ToggleHook> = std::sync::OnceLock::new();

pub fn link_governor_disabled() -> bool {
    LINK_GOVERNOR_DISABLED.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn link_governor_generation() -> u64 {
    LINK_GOVERNOR_GENERATION.load(std::sync::atomic::Ordering::Relaxed)
}

/// The switch and its generation, read together by an encode loop. The generation is read first
/// and the setter moves it after the switch: a reader racing a change either sees the new
/// generation with the new switch, or the old generation, and then the next read catches up.
pub fn highest_quality_state() -> (bool, u64) {
    let generation = link_governor_generation();
    (link_governor_disabled(), generation)
}

/// Run `hook` whenever the switch changes. The first caller wins; the session map is host-wide.
pub fn on_link_governor_toggle(hook: impl Fn(bool) + Send + Sync + 'static) {
    let _ = TOGGLE_HOOK.set(Box::new(hook));
}

#[tauri::command]
#[specta::specta]
pub fn set_disable_link_governor(disabled: bool) {
    use std::sync::atomic::Ordering;
    let was = LINK_GOVERNOR_DISABLED.swap(disabled, Ordering::Relaxed);
    if was == disabled {
        return;
    }
    LINK_GOVERNOR_GENERATION.fetch_add(1, Ordering::Relaxed);
    tprintln!(
        "[stream] link/bitrate governor {} (applies to running streams now)",
        if disabled {
            "disabled: highest quality and frame rate"
        } else {
            "enabled"
        }
    );
    if let Some(hook) = TOGGLE_HOOK.get() {
        hook(disabled);
    }
}

#[tauri::command]
#[specta::specta]
pub fn get_disable_link_governor() -> bool {
    link_governor_disabled()
}
