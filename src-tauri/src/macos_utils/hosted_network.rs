use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::Sel;
use objc2::{msg_send, sel};
use objc2_core_wlan::{CWChannel, CWChannelBand, CWInterface, CWInterfaceMode, CWWiFiClient};
use objc2_foundation::{NSData, NSError, NSString};
use tauri::{AppHandle, Manager};
use tauri_specta::Event;

use crate::macos_utils::AppState;
use crate::streamer::lock::LockExt;

/// `securityType:` values for the private HostAP SPI.
///
/// Only 2 (open) and 16 (WEP) are confirmed, from a sweep of [-127, 127]. The other candidates
/// are guesses, most preferred first: the first that returns YES and brings the radio up is
/// remembered for the process. `SCREENEXTEND_HOSTAP_SECURITY=<n>` overrides the whole ladder.
const SECURITY_OPEN: u64 = 2;
const SECURITY_WEP: u64 = 16;
const SECURED_CANDIDATES: &[u64] = &[1024, 512, 256, 128, 64, 32, SECURITY_WEP];

/// `CWIBSSModeSecurity`: the deprecated public IBSS API offers open, WEP-40 and WEP-104 and
/// nothing else.
const IBSS_SECURITY_NONE: u64 = 0;
const IBSS_SECURITY_WEP104: u64 = 2;

/// 5 GHz first, because a 1080p60 stream does not fit comfortably in a crowded HT20 2.4 GHz
/// channel. 44 and 149 are omitted deliberately: with 6 they are AWDL's three social channels,
/// where every nearby Apple device parks its radio for AirDrop/Handoff discovery.
const PREFERRED_5GHZ_CHANNELS: [isize; 6] = [36, 40, 48, 153, 157, 161];
/// 2.4 GHz fallback. 11 rather than 6 for the same reason.
const PREFERRED_CHANNEL: isize = 11;

/// WPA-class passphrases are 8-63 characters; WEP-104 wants 13 ASCII. Accept the WPA floor and
/// let the SPI reject what it cannot use.
const MIN_PASSWORD_LEN: usize = 8;

const MODE_SETTLE_TIMEOUT: Duration = Duration::from_millis(2500);
const DHCP_SETTLE_TIMEOUT: Duration = Duration::from_millis(6000);
/// How long to give the OS to put an IPv4 on the AP interface by itself before asking for
/// administrator rights to serve DHCP. macOS 26 never does; this only spares a prompt on a Mac
/// that does, or one whose interface already holds an address from a setup that is still up.
const OS_DHCP_GRACE: Duration = Duration::from_millis(1500);
/// How long the `apN` interface may take to read active after `interfaceMode()` says HostAP.
const AP_INTERFACE_TIMEOUT: Duration = Duration::from_millis(3000);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const WATCH_INTERVAL: Duration = Duration::from_secs(5);
/// How long an AP may stay up with nothing associated before saying so. Long enough for a person
/// to pick the network on a phone, type the passphrase and be handed a lease.
const ASSOCIATION_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HostedNetworkBackend {
    /// The private CoreWLAN `startHostAPModeWithSSID:securityType:channel:password:error:`.
    HostApSpi,
    /// The deprecated public `startIBSSModeWithSSID:security:channel:password:error:`.
    /// 2.4 GHz, 802.11g rates, open or WEP only.
    Ibss,
    /// Neither exists on this Mac: the user has to bring their own router.
    Unsupported,
}

impl HostedNetworkBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            HostedNetworkBackend::HostApSpi => "HostAP",
            HostedNetworkBackend::Ibss => "IBSS",
            HostedNetworkBackend::Unsupported => "Unsupported",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct HostedNetworkStatus {
    pub backend: Option<&'static str>,
    pub ssid: String,
    pub channel: Option<isize>,
    pub band: Option<&'static str>,
    pub security: Option<String>,
    /// Whether the AP that came up carries encryption at all. The HostAP SPI can refuse
    /// every secured `securityType`, and the fallback then brings up an open network.
    pub secured: bool,
    /// The platform accepted the start request.
    pub advertised: bool,
    /// The host holds a routable IPv4 on the AP interface, i.e. `bootpd` is serving.
    pub host_ipv4: Option<Ipv4Addr>,
    /// A client that associated, took a DHCP lease and reached the streamer: the only field
    /// that tells an AP that works from one that merely exists.
    pub associated_peer: Option<Ipv4Addr>,
}

fn status() -> &'static Mutex<HostedNetworkStatus> {
    static STATUS: OnceLock<Mutex<HostedNetworkStatus>> = OnceLock::new();
    STATUS.get_or_init(|| Mutex::new(HostedNetworkStatus::default()))
}

pub fn hosted_network_status() -> HostedNetworkStatus {
    status().lock_recover().clone()
}

/// Bumped on every start and stop; the liveness watcher exits when its generation is stale.
static WATCH_GENERATION: AtomicU64 = AtomicU64::new(0);

/// The `securityType:` value that last brought a secured AP up on this machine, so the guessing
/// ladder is walked at most once per process.
static KNOWN_SECURED_TYPE: OnceLock<u64> = OnceLock::new();

fn sel_start_host_ap() -> Sel {
    sel!(startHostAPModeWithSSID:securityType:channel:password:error:)
}

fn sel_stop_host_ap() -> Sel {
    sel!(stopHostAPMode)
}

fn sel_start_ibss() -> Sel {
    sel!(startIBSSModeWithSSID:security:channel:password:error:)
}

fn sel_stop_ibss() -> Sel {
    sel!(stopIBSSMode)
}

fn responds(interface: &CWInterface, selector: Sel) -> bool {
    unsafe { msg_send![interface, respondsToSelector: selector] }
}

fn wifi_interface() -> Option<Retained<CWInterface>> {
    unsafe { CWWiFiClient::sharedWiFiClient().interface() }
}

fn interface_bsd_name(interface: &CWInterface) -> Option<String> {
    unsafe { interface.interfaceName() }.map(|n| n.to_string())
}

/// Run a command body on the blocking pool. A synchronous Tauri command runs on the main thread,
/// where a CoreWLAN round trip to `airportd`, and above all the start ladder's waits for the
/// radio (up to 2.5 s per attempt, many attempts), froze the whole window. `fallback` is what the
/// UI gets if the body panicked.
async fn on_blocking_pool<T: Send + 'static>(
    what: &'static str,
    fallback: T,
    body: impl FnOnce() -> T + Send + 'static,
) -> T {
    match tauri::async_runtime::spawn_blocking(body).await {
        Ok(value) => value,
        Err(e) => {
            teprintln!("[hosted-network] {what} failed on its worker thread: {e}");
            fallback
        }
    }
}

/// Serialises start and stop. Off the main thread nothing else does: the UI's stop-then-start, a
/// second click, or the window closing mid-start would otherwise drive the radio from two
/// threads at once. Status reads never take it, so a poll is not held behind a 30 s start.
fn operation() -> std::sync::MutexGuard<'static, ()> {
    static OPERATION: Mutex<()> = Mutex::new(());
    OPERATION.lock_recover()
}

#[tauri::command]
#[specta::specta]
pub async fn is_wifi_on() -> bool {
    on_blocking_pool("is_wifi_on", false, || match wifi_interface() {
        Some(interface) => unsafe { interface.powerOn() },
        None => false,
    })
    .await
}

#[tauri::command]
#[specta::specta]
pub async fn turn_on_wifi() -> bool {
    on_blocking_pool("turn_on_wifi", false, turn_on_wifi_blocking).await
}

pub fn turn_on_wifi_blocking() -> bool {
    let Some(interface) = wifi_interface() else {
        return false;
    };
    unsafe { interface.setPower_error(true) }.is_ok()
}

/// Which mechanism this Mac can use to create a network, decided by asking the live `CWInterface`
/// whether it implements the selector, never by an OS version. A `msg_send!` to an unimplemented
/// selector raises an Obj-C exception through a non-unwinding Rust frame and aborts the process.
pub fn probe_hosted_network_backend() -> HostedNetworkBackend {
    static CACHED: OnceLock<HostedNetworkBackend> = OnceLock::new();
    if let Some(cached) = CACHED.get() {
        return *cached;
    }
    // no interface yet (radio hard-off, no Wi-Fi hardware) is not a verdict: do not cache it
    let Some(interface) = wifi_interface() else {
        return HostedNetworkBackend::Unsupported;
    };
    let host_ap = responds(&interface, sel_start_host_ap());
    let ibss = responds(&interface, sel_start_ibss());
    let backend = if host_ap {
        HostedNetworkBackend::HostApSpi
    } else if ibss {
        HostedNetworkBackend::Ibss
    } else {
        HostedNetworkBackend::Unsupported
    };
    let backend = *CACHED.get_or_init(|| backend);
    tprintln!(
        "[hosted-network] backend probe: {} (startHostAPMode… {}, startIBSSMode… {})",
        backend.as_str(),
        if host_ap { "present" } else { "absent" },
        if ibss { "present" } else { "absent" }
    );
    backend
}

fn channel_band(channel: &CWChannel) -> &'static str {
    match unsafe { channel.channelBand() } {
        CWChannelBand::Band5GHz => "5 GHz",
        CWChannelBand::Band2GHz => "2.4 GHz",
        _ => "unknown band",
    }
}

fn channel_override() -> Option<isize> {
    crate::envcfg::var("SCREENEXTEND_HOSTAP_CHANNEL")
        .ok()?
        .trim()
        .parse::<isize>()
        .ok()
}

fn channel_numbered(interface: &CWInterface, number: isize) -> Option<Retained<CWChannel>> {
    let channels = unsafe { interface.supportedWLANChannels() }?;
    channels
        .iter()
        .find(|c| unsafe { c.channelNumber() } == number)
}

fn pick_channel(interface: &CWInterface) -> Option<Retained<CWChannel>> {
    if let Some(forced) = channel_override() {
        match channel_numbered(interface, forced) {
            Some(channel) => {
                tprintln!(
                    "[hosted-network] using channel {forced} from SCREENEXTEND_HOSTAP_CHANNEL"
                );
                return Some(channel);
            }
            None => teprintln!(
                "[hosted-network] SCREENEXTEND_HOSTAP_CHANNEL={forced} is not supported by this \
                 interface; falling back to the preferred list"
            ),
        }
    }

    let channels = unsafe { interface.supportedWLANChannels() }?;

    for wanted in PREFERRED_5GHZ_CHANNELS {
        for channel in channels.iter() {
            let is_5ghz = unsafe { channel.channelBand() } == CWChannelBand::Band5GHz;
            if is_5ghz && unsafe { channel.channelNumber() } == wanted {
                return Some(channel);
            }
        }
    }

    let mut fallback: Option<Retained<CWChannel>> = None;
    for channel in channels.iter() {
        if unsafe { channel.channelNumber() } == PREFERRED_CHANNEL {
            return Some(channel);
        }
        fallback.get_or_insert(channel);
    }

    fallback
}

fn security_override() -> Option<u64> {
    crate::envcfg::var("SCREENEXTEND_HOSTAP_SECURITY")
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

fn open_fallback_allowed() -> bool {
    !matches!(
        crate::envcfg::var("SCREENEXTEND_HOSTAP_ALLOW_OPEN").as_deref(),
        Ok("0") | Ok("false") | Ok("no")
    )
}

fn send_start_host_ap(
    interface: &CWInterface,
    channel: &CWChannel,
    ssid: &str,
    security_type: u64,
    password: Option<&str>,
) -> bool {
    if !responds(interface, sel_start_host_ap()) {
        teprintln!("[hosted-network] startHostAPMode… is not implemented on this Mac");
        return false;
    }

    let ssid_data = NSData::with_bytes(ssid.as_bytes());
    let password_obj = password.map(NSString::from_str);
    let password_ptr: *const NSString = match &password_obj {
        Some(pw) => Retained::as_ptr(pw),
        None => std::ptr::null(),
    };

    let mut error: *mut NSError = std::ptr::null_mut();
    let success: bool = unsafe {
        msg_send![
            interface,
            startHostAPModeWithSSID: &*ssid_data,
            securityType: security_type,
            channel: channel,
            password: password_ptr,
            error: &mut error,
        ]
    };

    if !success {
        let detail = unsafe { error.as_ref() }
            .map(|e| e.localizedDescription().to_string())
            .unwrap_or_else(|| "unknown error".to_string());
        tprintln!("[hosted-network] securityType {security_type} rejected: {detail}");
    }
    success
}

fn send_start_ibss(
    interface: &CWInterface,
    channel_number: u64,
    ssid: &str,
    security: u64,
    password: Option<&str>,
) -> bool {
    if !responds(interface, sel_start_ibss()) {
        return false;
    }

    let ssid_data = NSData::with_bytes(ssid.as_bytes());
    let password_obj = password.map(NSString::from_str);
    let password_ptr: *const NSString = match &password_obj {
        Some(pw) => Retained::as_ptr(pw),
        None => std::ptr::null(),
    };

    let mut error: *mut NSError = std::ptr::null_mut();
    let success: bool = unsafe {
        msg_send![
            interface,
            startIBSSModeWithSSID: &*ssid_data,
            security: security,
            channel: channel_number,
            password: password_ptr,
            error: &mut error,
        ]
    };

    if !success {
        let detail = unsafe { error.as_ref() }
            .map(|e| e.localizedDescription().to_string())
            .unwrap_or_else(|| "unknown error".to_string());
        tprintln!("[hosted-network] IBSS start rejected: {detail}");
    }
    success
}

fn stop_host_ap_mode() {
    WATCH_GENERATION.fetch_add(1, Ordering::Relaxed);
    // no prompt: the root watchdog sees its marker go and takes the address and bootpd down
    crate::macos_utils::hosted_dhcp::release();
    if let Some(interface) = wifi_interface() {
        if responds(&interface, sel_stop_host_ap()) {
            unsafe {
                let _: () = msg_send![&*interface, stopHostAPMode];
            }
        }
        if responds(&interface, sel_stop_ibss()) {
            unsafe {
                let _: () = msg_send![&*interface, stopIBSSMode];
            }
        }
    }
    *status().lock_recover() = HostedNetworkStatus::default();
}

fn interface_mode_is_host_ap(interface: &CWInterface) -> bool {
    let mode = unsafe { interface.interfaceMode() };
    mode == CWInterfaceMode::HostAP || mode == CWInterfaceMode::IBSS
}

/// A start that returned YES says nothing about the radio: wait for the interface to enter AP
/// mode. This runs on `start_hosted_network`'s blocking-pool thread, never the main thread.
fn wait_for_ap_mode(interface: &CWInterface) -> bool {
    let deadline = Instant::now() + MODE_SETTLE_TIMEOUT;
    loop {
        if interface_mode_is_host_ap(interface) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// AP mode with no address on the interface means nothing is serving DHCP: clients see the
/// network and fail to join. It settles a second or two after the start, so it is watched
/// rather than waited on.
///
/// `previous` is the address the interface held *before* the start and must be rejected: on
/// 10.15.8 `getifaddrs` still reported the station address two seconds after
/// `startHostAPModeWithSSID:` returned YES and `interfaceMode()` read HostAP.
fn wait_for_ipv4(name: &str, previous: Option<Ipv4Addr>, timeout: Duration) -> Option<Ipv4Addr> {
    let deadline = Instant::now() + timeout;
    loop {
        match crate::macos_utils::networking::interface_ipv4(name) {
            Some(ip) if Some(ip) != previous => return Some(ip),
            _ => {}
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// The BSD interface the AP is actually served on: macOS 26 brings HostAP up on its own `apN`
/// interface beside the station's `en0`; 10.15 takes over the CoreWLAN interface itself. Waits
/// briefly for an `apN` to read active, then falls back to `station`.
fn resolve_ap_interface(station: Option<&str>) -> Option<String> {
    use crate::macos_utils::networking::{active_ap_interface, any_ap_interface};
    let deadline = Instant::now() + AP_INTERFACE_TIMEOUT;
    loop {
        if let Some(ap) = active_ap_interface() {
            tprintln!("[hosted-network] the AP is served on {ap}");
            return Some(ap);
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    // an `apN` that exists but never read active: still the AP's interface on a Mac that has one
    if let Some(ap) = any_ap_interface() {
        tprintln!("[hosted-network] {ap} never read active; treating it as the AP interface");
        return Some(ap);
    }
    if let Some(name) = station {
        tprintln!("[hosted-network] this Mac has no apN interface; the AP is served on {name}");
    }
    station.map(str::to_string)
}

/// Ask for administrator rights and serve DHCP on `iface`. `Some(())` when it is serving and the
/// caller should look for the address; `None` when it is not, already logged. A stop that lands
/// while the prompt is up wins: its marker removal tears the new setup straight back down.
fn serve_dhcp(app: &AppHandle, generation: u64, ssid: &str, iface: &str) -> Option<()> {
    use crate::macos_utils::hosted_dhcp::{self, DhcpOutcome};
    if WATCH_GENERATION.load(Ordering::Relaxed) != generation {
        return None;
    }
    let outcome = hosted_dhcp::serve(app, iface);
    if WATCH_GENERATION.load(Ordering::Relaxed) != generation {
        hosted_dhcp::release();
        return None;
    }
    match outcome {
        DhcpOutcome::Serving { host } => {
            tprintln!("[hosted-network] '{ssid}' now serves DHCP on {iface}; host address {host}");
            Some(())
        }
        DhcpOutcome::Cancelled => {
            teprintln!(
                "[hosted-network] the administrator prompt was cancelled, so nothing serves DHCP \
                 on '{ssid}'; the network stays up, but clients will associate and fail to get an \
                 address. Stop and start the hosted network to be asked again"
            );
            None
        }
        DhcpOutcome::Skipped(why) => {
            teprintln!("[hosted-network] not serving DHCP on '{ssid}': {why}");
            None
        }
        DhcpOutcome::Failed(stderr) => {
            teprintln!(
                "[hosted-network] serving DHCP on {iface} failed: {stderr}. If Internet Sharing \
                 is on, it owns the DHCP port; turn it off and restart the hosted network"
            );
            None
        }
    }
}

/// Finish the verification the command thread could not afford to wait for, then keep watching.
///
/// First reports whether the host got a routable IPv4 on the AP interface, then notices an AP
/// that goes away on its own (a radio reset, a Wi-Fi mode change from the menu bar, the OS
/// reclaiming the interface), which would otherwise leave the dashboard green on a dead AP.
fn watch_liveness(
    app: AppHandle,
    generation: u64,
    ssid: String,
    iface: Option<String>,
    previous_ipv4: Option<Ipv4Addr>,
) {
    std::thread::spawn(move || {
        let ap_iface = resolve_ap_interface(iface.as_deref());
        let host_ipv4 = ap_iface.as_deref().and_then(|name| {
            // a Mac that serves its own leases (or one already set up) says so within a moment;
            // anything slower is nobody, so ask for DHCP now rather than after the full settle
            wait_for_ipv4(name, previous_ipv4, OS_DHCP_GRACE)
                .filter(|ip| !crate::macos_utils::hosted_dhcp::is_our_host_address(*ip))
                .or_else(|| {
                    serve_dhcp(&app, generation, &ssid, name)?;
                    wait_for_ipv4(name, previous_ipv4, DHCP_SETTLE_TIMEOUT)
                })
        });
        if WATCH_GENERATION.load(Ordering::Relaxed) != generation {
            return;
        }
        {
            let mut guard = status().lock_recover();
            guard.host_ipv4 = host_ipv4;
            match (host_ipv4, guard.channel, guard.band, guard.security.clone()) {
                (Some(ip), Some(channel), Some(band), Some(security)) => tprintln!(
                    "[hosted-network] '{ssid}' verified: channel {channel} ({band}), {security}, \
                     host address {ip}"
                ),
                (None, ..) => teprintln!(
                    "[hosted-network] '{ssid}' is advertised but the interface never got an IPv4 \
                     address; clients will see the network and fail to join because nothing is \
                     handing out DHCP leases"
                ),
                _ => {}
            }
        }

        let since = Instant::now();
        let mut announced_association = false;
        let mut announced_silence = false;

        loop {
            std::thread::sleep(WATCH_INTERVAL);
            if WATCH_GENERATION.load(Ordering::Relaxed) != generation {
                return;
            }

            // "started" does not mean "a client can join": look for one
            if let (Some(host), false) = (host_ipv4, announced_association) {
                if let Some(peer) = associated_peer(&app, host) {
                    status().lock_recover().associated_peer = Some(peer);
                    tprintln!(
                        "[hosted-network] '{ssid}' carried a client: {peer} associated, took a                          lease and joined"
                    );
                    announced_association = true;
                }
            }
            if !announced_association
                && !announced_silence
                && since.elapsed() >= ASSOCIATION_TIMEOUT
            {
                announced_silence = true;
                match host_ipv4 {
                    Some(host) => teprintln!(
                        "[hosted-network] '{ssid}' has been up for {}s on {host} with nothing                          associated. The usual causes, in order: the client refused the security                          type this Mac accepted; the client's radio does not support the band or                          channel in use; or the passphrase was mistyped. Check what the network                          looks like from the client before assuming the host is at fault",
                        ASSOCIATION_TIMEOUT.as_secs()
                    ),
                    None => teprintln!(
                        "[hosted-network] '{ssid}' has been up for {}s with no address on the                          interface and nothing associated; nothing is serving DHCP, so a client                          that does associate still cannot join",
                        ASSOCIATION_TIMEOUT.as_secs()
                    ),
                }
            }

            let still_up = wifi_interface()
                .map(|i| interface_mode_is_host_ap(&i))
                .unwrap_or(false);
            if still_up {
                continue;
            }
            if WATCH_GENERATION.load(Ordering::Relaxed) != generation {
                return;
            }
            teprintln!(
                "[hosted-network] '{ssid}' is no longer in AP mode: the OS or the radio dropped it"
            );
            crate::macos_utils::hosted_dhcp::release();
            *status().lock_recover() = HostedNetworkStatus::default();
            if let Some(state) = app.try_state::<AppState>() {
                *state.hosted_network_running.lock_recover() = false;
                *state.stop_hosted_network.lock_recover() = None;
            }
            return;
        }
    });
}

/// A client of this host's AP, as opposed to one that came in over the wired LAN.
///
/// The hosted network hands out a /24 around the host's own address, so a session whose client
/// IP shares that /24 came in over the AP.
fn associated_peer(app: &AppHandle, host: Ipv4Addr) -> Option<Ipv4Addr> {
    let state = app.try_state::<AppState>()?;
    let sessions = state.sessions.clone();
    crate::streamer::session::client_ips(&sessions)
        .into_iter()
        .filter_map(|ip| ip.parse::<Ipv4Addr>().ok())
        .find(|peer| peer.octets()[..3] == host.octets()[..3] && *peer != host)
}

struct Attempt {
    security: u64,
    label: String,
    password: Option<String>,
}

fn secured_attempts(password: &str) -> Vec<Attempt> {
    if let Some(forced) = security_override() {
        return vec![Attempt {
            security: forced,
            label: format!("securityType {forced} (SCREENEXTEND_HOSTAP_SECURITY)"),
            password: Some(password.to_string()),
        }];
    }
    if let Some(&known) = KNOWN_SECURED_TYPE.get() {
        return vec![Attempt {
            security: known,
            label: format!("securityType {known} (previously accepted)"),
            password: Some(password.to_string()),
        }];
    }
    SECURED_CANDIDATES
        .iter()
        .map(|&security| Attempt {
            security,
            label: if security == SECURITY_WEP {
                "securityType 16 (WEP: crackable, and modern phones warn about it)".to_string()
            } else {
                format!("securityType {security} (unconfirmed)")
            },
            password: Some(password.to_string()),
        })
        .collect()
}

struct StartOutcome {
    channel: isize,
    band: &'static str,
    security: String,
    secured: bool,
}

/// Try one (channel, security) pair and only report success once the radio agrees.
fn try_attempt(
    interface: &CWInterface,
    channel: &CWChannel,
    ssid: &str,
    attempt: &Attempt,
) -> bool {
    let number = unsafe { channel.channelNumber() };
    tprintln!(
        "[hosted-network] trying '{ssid}' on channel {number} ({}) with {}",
        channel_band(channel),
        attempt.label
    );
    if !send_start_host_ap(
        interface,
        channel,
        ssid,
        attempt.security,
        attempt.password.as_deref(),
    ) {
        return false;
    }
    if !wait_for_ap_mode(interface) {
        teprintln!(
            "[hosted-network] {} returned YES but the interface never entered AP mode; \
             stopping and moving on",
            attempt.label
        );
        stop_host_ap_mode();
        return false;
    }
    true
}

fn try_ibss(interface: &CWInterface, ssid: &str, password: Option<&str>) -> Option<u64> {
    let (security, pw) = match password {
        Some(pw) => (IBSS_SECURITY_WEP104, Some(pw)),
        None => (IBSS_SECURITY_NONE, None),
    };
    tprintln!(
        "[hosted-network] falling back to IBSS on 2.4 GHz channel {PREFERRED_CHANNEL}. IBSS is \
         802.11g-rate and open/WEP only, so the link tops out near 20 Mbit/s of TCP goodput: \
         enough for a scaled-down stream, not for 1080p60"
    );
    if !send_start_ibss(interface, PREFERRED_CHANNEL as u64, ssid, security, pw) {
        return None;
    }
    if !wait_for_ap_mode(interface) {
        stop_host_ap_mode();
        return None;
    }
    Some(security)
}

fn start_via_host_ap(
    interface: &CWInterface,
    name: &str,
    password: &str,
    had_password: bool,
    app: &AppHandle,
) -> Option<StartOutcome> {
    let primary = pick_channel(interface)?;
    let fallback = if unsafe { primary.channelNumber() } == PREFERRED_CHANNEL {
        None
    } else {
        channel_numbered(interface, PREFERRED_CHANNEL)
    };
    let channels: Vec<Retained<CWChannel>> = std::iter::once(primary).chain(fallback).collect();

    if had_password {
        for (index, channel) in channels.iter().enumerate() {
            if index > 0 {
                std::thread::sleep(Duration::from_millis(250));
            }
            for attempt in secured_attempts(password) {
                if try_attempt(interface, channel, name, &attempt) {
                    let _ = KNOWN_SECURED_TYPE.set(attempt.security);
                    return Some(StartOutcome {
                        channel: unsafe { channel.channelNumber() },
                        band: channel_band(channel),
                        security: attempt.label,
                        secured: true,
                    });
                }
            }
        }
        if !open_fallback_allowed() {
            teprintln!(
                "[hosted-network] no secured start succeeded and the open fallback is disabled by \
                 SCREENEXTEND_HOSTAP_ALLOW_OPEN"
            );
            return None;
        }
        teprintln!(
            "[hosted-network] this Mac accepted none of the secured security types, so the only \
             network it can create is unencrypted"
        );
    }

    let open = Attempt {
        security: SECURITY_OPEN,
        label: "securityType 2 (open, no encryption)".to_string(),
        password: None,
    };
    for (index, channel) in channels.iter().enumerate() {
        if index > 0 {
            std::thread::sleep(Duration::from_millis(250));
        }
        if try_attempt(interface, channel, name, &open) {
            if had_password {
                let _ = crate::HostedNetworkNoPassword.emit(app);
            }
            return Some(StartOutcome {
                channel: unsafe { channel.channelNumber() },
                band: channel_band(channel),
                security: open.label,
                secured: false,
            });
        }
    }
    None
}

#[tauri::command]
#[specta::specta]
pub async fn start_hosted_network(app: AppHandle, name: String, password: String) -> bool {
    on_blocking_pool("start_hosted_network", false, move || {
        let _op = operation();
        let state = app.state::<AppState>();
        start_hosted_network_blocking(&app, &state, &name, &password)
    })
    .await
}

fn start_hosted_network_blocking(
    app: &AppHandle,
    state: &AppState,
    name: &str,
    password: &str,
) -> bool {
    let Some(interface) = wifi_interface() else {
        teprintln!("[hosted-network] no Wi-Fi interface: this Mac cannot host a network");
        *state.hosted_network_running.lock_recover() = false;
        return false;
    };

    // read before anything touches the radio: macOS leaves the station address on the
    // interface for seconds after the AP is up, and the verification must not accept it
    let station_ipv4 = interface_bsd_name(&interface)
        .as_deref()
        .and_then(crate::macos_utils::networking::interface_ipv4);

    let backend = probe_hosted_network_backend();
    if backend == HostedNetworkBackend::Unsupported {
        teprintln!(
            "[hosted-network] this Mac exposes neither the HostAP SPI nor IBSS, so ScreenExtend \
             cannot create a network here. Connect both devices to the same Wi-Fi router instead."
        );
        *state.hosted_network_running.lock_recover() = false;
        return false;
    }

    let had_password = !password.is_empty();
    if had_password && password.len() < MIN_PASSWORD_LEN {
        teprintln!(
            "[hosted-network] password is {} characters; Wi-Fi passphrases must be at least \
             {MIN_PASSWORD_LEN}",
            password.len()
        );
        *state.hosted_network_running.lock_recover() = false;
        let _ = crate::HostedNetworkNoPassword.emit(app);
        return false;
    }

    // only stop when there is an AP to stop: stopHostAPMode on an interface associated as a
    // station is untested, and that link is likely the one the user streams over
    if interface_mode_is_host_ap(&interface) {
        tprintln!("[hosted-network] the interface is already in AP mode; stopping it first");
        stop_host_ap_mode();
    }

    let outcome = if backend == HostedNetworkBackend::HostApSpi {
        start_via_host_ap(&interface, name, password, had_password, app)
    } else {
        let secured = if had_password { Some(password) } else { None };
        try_ibss(&interface, name, secured)
            .or_else(|| {
                if had_password && open_fallback_allowed() {
                    let started = try_ibss(&interface, name, None)?;
                    let _ = crate::HostedNetworkNoPassword.emit(app);
                    Some(started)
                } else {
                    None
                }
            })
            .map(|security| StartOutcome {
                channel: PREFERRED_CHANNEL,
                band: "2.4 GHz",
                security: format!("IBSS security {security}"),
                secured: security != IBSS_SECURITY_NONE,
            })
    };

    let Some(outcome) = outcome else {
        teprintln!("[hosted-network] every start attempt failed; the Wi-Fi interface is unchanged");
        *state.hosted_network_running.lock_recover() = false;
        *status().lock_recover() = HostedNetworkStatus::default();
        return false;
    };

    tprintln!(
        "[hosted-network] '{name}' is up on {}: channel {} ({}), {}; checking for a DHCP address",
        backend.as_str(),
        outcome.channel,
        outcome.band,
        outcome.security
    );

    *status().lock_recover() = HostedNetworkStatus {
        backend: Some(backend.as_str()),
        ssid: name.to_string(),
        channel: Some(outcome.channel),
        band: Some(outcome.band),
        security: Some(outcome.security),
        secured: outcome.secured,
        advertised: true,
        host_ipv4: None,
        associated_peer: None,
    };

    *state.stop_hosted_network.lock_recover() = Some(Box::new(stop_host_ap_mode));
    *state.hosted_network_running.lock_recover() = true;
    let bsd = interface_bsd_name(&interface);
    watch_liveness(
        app.clone(),
        WATCH_GENERATION.load(Ordering::Relaxed),
        name.to_string(),
        bsd.clone(),
        station_ipv4,
    );
    true
}

#[tauri::command]
#[specta::specta]
pub async fn stop_hosted_network(app: AppHandle) -> bool {
    on_blocking_pool("stop_hosted_network", false, move || {
        let _op = operation();
        let state = app.state::<AppState>();
        stop_hosted_network_blocking(&state)
    })
    .await
}

fn stop_hosted_network_blocking(state: &AppState) -> bool {
    // taken in its own statement: as a `match` scrutinee the guard would stay held through the
    // stop and the CoreWLAN calls below
    let stopper = state.stop_hosted_network.lock_recover().take();
    match stopper {
        // started here, so stop unconditionally: the radio may not have followed
        Some(stop) => stop(),
        // not started here: only send the SPI when there is an AP to stop, or it is a private
        // selector aimed at the interface the user is associated through
        None => {
            let in_ap_mode = wifi_interface()
                .map(|i| interface_mode_is_host_ap(&i))
                .unwrap_or(false);
            if in_ap_mode {
                stop_host_ap_mode();
            }
        }
    }
    *state.hosted_network_running.lock_recover() = false;

    let stopped = !wifi_interface()
        .map(|i| interface_mode_is_host_ap(&i))
        .unwrap_or(false);
    if !stopped {
        teprintln!("[hosted-network] stop requested but the interface is still in AP mode");
    }
    stopped
}

#[tauri::command]
#[specta::specta]
pub async fn is_hosted_network(app: AppHandle) -> bool {
    on_blocking_pool("is_hosted_network", false, move || {
        let state = app.state::<AppState>();
        is_hosted_network_now(&state)
    })
    .await
}

/// Whether this Mac is running its own AP. Asks CoreWLAN, so callers keep it off the main thread.
pub fn is_hosted_network_now(state: &AppState) -> bool {
    let live = wifi_interface()
        .map(|interface| interface_mode_is_host_ap(&interface))
        .unwrap_or(false);
    live || *state.hosted_network_running.lock_recover()
}

/// Everything the network card can show without opening the log terminal: the tri-state,
/// the backend, the channel and band the ladder settled on, the `securityType` that was
/// accepted, and (the one that matters for consent) whether the AP carries encryption at
/// all. All of it was already logged on every start and reachable through
/// `hosted_network_status()`; none of it had a way to reach the UI.
#[tauri::command]
#[specta::specta]
pub async fn get_hosted_network_status(app: AppHandle) -> crate::HostedNetworkReport {
    on_blocking_pool(
        "get_hosted_network_status",
        not_started_report(),
        move || {
            let state = app.state::<AppState>();
            hosted_network_report(&state)
        },
    )
    .await
}

fn not_started_report() -> crate::HostedNetworkReport {
    crate::HostedNetworkReport {
        state: crate::HostedNetworkReport::NOT_STARTED.to_string(),
        secured: true,
        ..Default::default()
    }
}

fn hosted_network_report(state: &AppState) -> crate::HostedNetworkReport {
    let live = is_hosted_network_now(state);
    let status = hosted_network_status();
    let advertised = live && status.advertised;
    if !advertised {
        return not_started_report();
    }
    crate::HostedNetworkReport {
        // the tri-state means the same on both platforms: is anything serving DHCP behind
        // this SSID (`associated_peer`, the stronger signal, is reported separately)
        state: if status.host_ipv4.is_some() {
            crate::HostedNetworkReport::VERIFIED.to_string()
        } else {
            crate::HostedNetworkReport::ADVERTISED.to_string()
        },
        backend: status.backend.map(str::to_string),
        ssid: status.ssid,
        channel: status.channel.map(|c| c as i32),
        band: status.band.map(str::to_string),
        security: status.security,
        secured: status.secured,
        host_ipv4: status.host_ipv4.map(|ip| ip.to_string()),
        peer: status.associated_peer.map(|ip| ip.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferred_channels_avoid_the_awdl_social_channels() {
        for social in [6, 44, 149] {
            assert!(
                !PREFERRED_5GHZ_CHANNELS.contains(&social),
                "channel {social} is an AWDL social channel"
            );
            assert_ne!(PREFERRED_CHANNEL, social);
        }
    }

    #[test]
    fn wep_is_the_last_secured_candidate() {
        assert_eq!(SECURED_CANDIDATES.last(), Some(&SECURITY_WEP));
        assert!(!SECURED_CANDIDATES.contains(&SECURITY_OPEN));
    }

    /// Read-only inventory of what this Mac's Wi-Fi interface offers. It starts nothing and
    /// changes nothing, so it is safe to run anywhere:
    ///
    /// ```text
    /// cargo test --lib macos_utils::hosted_network::tests::report_hostap_surface -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "read-only report of this Mac's Wi-Fi surface; run with --ignored --nocapture"]
    fn report_hostap_surface() {
        let Some(interface) = wifi_interface() else {
            println!("no Wi-Fi interface");
            return;
        };
        println!("interface        : {:?}", interface_bsd_name(&interface));
        println!("interfaceMode    : {:?}", unsafe {
            interface.interfaceMode()
        });
        println!("powerOn          : {}", unsafe { interface.powerOn() });
        for (label, selector) in [
            (
                "startHostAPModeWithSSID:securityType:channel:password:error:",
                sel_start_host_ap(),
            ),
            ("stopHostAPMode", sel_stop_host_ap()),
            ("startHostAPMode:", sel!(startHostAPMode:)),
            ("enableHostAPMode", sel!(enableHostAPMode)),
            ("disableHostAPMode", sel!(disableHostAPMode)),
            (
                "startIBSSModeWithSSID:security:channel:password:error:",
                sel_start_ibss(),
            ),
            ("stopIBSSMode", sel_stop_ibss()),
        ] {
            println!(
                "responds         : {:<62} {}",
                label,
                responds(&interface, selector)
            );
        }
        println!(
            "backend          : {}",
            probe_hosted_network_backend().as_str()
        );
        if let Some(channels) = unsafe { interface.supportedWLANChannels() } {
            let mut five: Vec<isize> = Vec::new();
            let mut two: Vec<isize> = Vec::new();
            for channel in channels.iter() {
                let n = unsafe { channel.channelNumber() };
                match unsafe { channel.channelBand() } {
                    CWChannelBand::Band5GHz => five.push(n),
                    CWChannelBand::Band2GHz => two.push(n),
                    _ => {}
                }
            }
            five.sort_unstable();
            two.sort_unstable();
            println!("5 GHz channels   : {five:?}");
            println!("2.4 GHz channels : {two:?}");
        }
        println!(
            "would pick       : {:?}",
            pick_channel(&interface).map(|c| unsafe { c.channelNumber() })
        );
    }

    /// One bounded run of what shipping code does: which securityType the SPI accepts, on which
    /// channel and band, how long the radio takes to reach AP mode, and whether anything then
    /// serves DHCP.
    ///
    /// **This takes the Wi-Fi interface.** On a Mac whose only network is that interface it drops
    /// every remote session, so run it detached with a watchdog that restores the radio.
    ///
    /// ```text
    /// cargo test --lib macos_utils::hosted_network::tests::measure_hostap_start -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "takes the Wi-Fi interface; run it manually"]
    fn measure_hostap_start() {
        let Some(interface) = wifi_interface() else {
            println!("no Wi-Fi interface");
            return;
        };
        println!("backend: {:?}", probe_hosted_network_backend());
        let Some(channel) = pick_channel(&interface) else {
            println!("no usable channel");
            return;
        };
        let number = unsafe { channel.channelNumber() };
        println!("channel {number} ({})", channel_band(&channel));
        let name = interface_bsd_name(&interface);
        let station_ipv4 = name
            .as_deref()
            .and_then(crate::macos_utils::networking::interface_ipv4);
        println!("interface {name:?}, station address before the start {station_ipv4:?}");

        let ssid = "ScreenExtend-Measure";
        let password = "screenextend";
        for attempt in secured_attempts(password).into_iter().chain([Attempt {
            security: SECURITY_OPEN,
            label: "securityType 2 (open)".to_string(),
            password: None,
        }]) {
            let t0 = Instant::now();
            let accepted = send_start_host_ap(
                &interface,
                &channel,
                ssid,
                attempt.security,
                attempt.password.as_deref(),
            );
            let accepted_at = t0.elapsed();
            let mode_ok = accepted && wait_for_ap_mode(&interface);
            let mode_at = t0.elapsed();
            let ip = mode_ok
                .then(|| name.clone())
                .flatten()
                .and_then(|n| wait_for_ipv4(&n, station_ipv4, DHCP_SETTLE_TIMEOUT));
            let ip_at = t0.elapsed();
            println!(
                "{}: accepted={accepted} in {accepted_at:?}, ap_mode={mode_ok} at {mode_at:?},                  ip={ip:?} at {ip_at:?}",
                attempt.label
            );
            if mode_ok {
                // hold the AP up so a second device can scan it: the only way to learn what
                // security an accepted `securityType:` advertises
                let hold = crate::envcfg::var("SCREENEXTEND_HOSTAP_HOLD_SECS")
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(0);
                if hold > 0 {
                    println!("holding '{ssid}' up for {hold}s: scan it from another device now");
                    let held = Instant::now();
                    while held.elapsed() < Duration::from_secs(hold) {
                        std::thread::sleep(Duration::from_secs(5));
                        println!(
                            "  t+{:>3}s mode_is_ap={} ipv4={:?}",
                            held.elapsed().as_secs(),
                            interface_mode_is_host_ap(&interface),
                            name.as_deref()
                                .and_then(crate::macos_utils::networking::interface_ipv4),
                        );
                    }
                }
                stop_host_ap_mode();
                std::thread::sleep(Duration::from_millis(400));
                break;
            }
            stop_host_ap_mode();
            std::thread::sleep(Duration::from_millis(400));
        }
        println!("stopped; the radio should rejoin its known network on its own");
    }

    /// The `securityType:` sweep. Run it on a real Mac with a phone nearby:
    ///
    /// ```text
    /// cargo test --lib macos_utils::hosted_network::tests::sweep_security_types -- --ignored --nocapture
    /// ```
    ///
    /// It records, for every candidate, whether the SPI returned YES and whether the radio then
    /// entered AP mode. Scan from a second device to see what each accepted value advertises.
    #[test]
    #[ignore = "takes the Wi-Fi interface; run it manually"]
    fn sweep_security_types() {
        let Some(interface) = wifi_interface() else {
            println!("no Wi-Fi interface");
            return;
        };
        if !responds(&interface, sel_start_host_ap()) {
            println!("startHostAPModeWithSSID:… is absent on this Mac");
            return;
        }
        let Some(channel) = pick_channel(&interface) else {
            println!("no usable channel");
            return;
        };
        let ssid = "ScreenExtend-Sweep";
        let password = "screenextend";
        let station = interface_bsd_name(&interface)
            .as_deref()
            .and_then(crate::macos_utils::networking::interface_ipv4);
        let mut candidates: Vec<u64> = (0..=64).collect();
        candidates.extend([96, 128, 160, 192, 256, 384, 512, 768, 1024, 2048]);
        for security in candidates {
            let accepted = send_start_host_ap(&interface, &channel, ssid, security, Some(password));
            let mode_ok = accepted && wait_for_ap_mode(&interface);
            let ip = mode_ok
                .then(|| interface_bsd_name(&interface))
                .flatten()
                .and_then(|name| wait_for_ipv4(&name, station, DHCP_SETTLE_TIMEOUT));
            println!("securityType {security:5}: accepted={accepted} ap_mode={mode_ok} ip={ip:?}");
            stop_host_ap_mode();
            std::thread::sleep(Duration::from_millis(400));
        }
    }
}
