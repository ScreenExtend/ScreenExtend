//! Windows permission rows. The one thing a user (or an administrator) can withhold here is
//! network access: Windows Defender Firewall drops inbound connections to an app no rule
//! allows, and a cancelled "allow access" prompt leaves block rules behind.
//!
//! Reading the firewall needs no elevation. Changing it does, so only an explicit Retry acts,
//! through one UAC prompt; the startup gate's automatic request does nothing here.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use tauri::Manager;

use crate::firewall_policy::{self, FwProfile, FwRule, FwVerdict};
use crate::PermissionStatus;

pub const STATE_GRANTED: &str = "granted";
pub const STATE_DENIED: &str = "denied";
pub const STATE_UNKNOWN: &str = "unknown";

pub const KEY_FIREWALL: &str = "firewall";

/// The prefix the desktop UI puts on `request_permission`'s key for an explicit Retry (same as
/// `RETRY_PREFIX` on macOS).
pub const RETRY_PREFIX: &str = "retry:";

/// The gate polls every 200 ms at first; enumerating every firewall rule over COM is too slow
/// to repeat that often, and the answer only changes when somebody edits the firewall.
const FIREWALL_CACHE: Duration = Duration::from_secs(2);
/// UAC plus two netsh runs; far longer than either takes.
const FIREWALL_CHANGE_TIMEOUT: Duration = Duration::from_secs(120);

/// Last read, cleared after a change so the next check reads fresh.
static FIREWALL_READ: Mutex<Option<(Instant, Result<FwVerdict, String>)>> = Mutex::new(None);

/// This executable's path, without the extended-length prefix the firewall never stores.
pub(crate) fn exe_path() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let s = exe.to_str()?.to_string();
    Some(s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s))
}

fn variant_bool(v: windows::Win32::Foundation::VARIANT_BOOL) -> bool {
    v.as_bool()
}

/// The active profiles and every rule naming this exe, from `INetFwPolicy2`.
fn read_firewall(exe: &str) -> Result<(Vec<FwProfile>, Vec<FwRule>), String> {
    use windows::core::Interface;
    use windows::Win32::NetworkManagement::WindowsFirewall::{
        INetFwPolicy2, INetFwRule, NetFwPolicy2, NET_FW_ACTION_ALLOW, NET_FW_PROFILE_TYPE2,
        NET_FW_RULE_DIR_IN,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::System::Ole::IEnumVARIANT;
    use windows::Win32::System::Variant::{VariantClear, VARIANT, VT_DISPATCH};

    let _com = super::com::ensure_for_this_thread("firewall probe", super::com::Apartment::Mta)
        .map_err(|e| e.to_string())?;
    let err = |what: &str, e: windows::core::Error| format!("{what}: {e}");
    // SAFETY: COM is initialized on this thread for the life of `_com`; every interface below
    // is released by its drop, and each VARIANT the enumerator fills is cleared.
    unsafe {
        let policy: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| err("NetFwPolicy2", e))?;
        let current = policy
            .CurrentProfileTypes()
            .map_err(|e| err("CurrentProfileTypes", e))?;
        let mut profiles = Vec::new();
        for bit in firewall_policy::PROFILES {
            if current & bit == 0 {
                continue;
            }
            let p = NET_FW_PROFILE_TYPE2(bit);
            profiles.push(FwProfile {
                bit,
                enabled: variant_bool(
                    policy
                        .get_FirewallEnabled(p)
                        .map_err(|e| err("FirewallEnabled", e))?,
                ),
                block_all_inbound: variant_bool(
                    policy
                        .get_BlockAllInboundTraffic(p)
                        .map_err(|e| err("BlockAllInboundTraffic", e))?,
                ),
                default_inbound_allow: policy
                    .get_DefaultInboundAction(p)
                    .map_err(|e| err("DefaultInboundAction", e))?
                    == NET_FW_ACTION_ALLOW,
            });
        }

        let enumerator: IEnumVARIANT = policy
            .Rules()
            .and_then(|r| r._NewEnum())
            .and_then(|u| u.cast())
            .map_err(|e| err("Rules", e))?;
        let wanted = firewall_policy::normalize_program(exe);
        let mut rules = Vec::new();
        loop {
            let mut slot = [VARIANT::default()];
            let mut fetched = 0u32;
            let hr = enumerator.Next(&mut slot, &mut fetched);
            if hr.is_err() || fetched == 0 {
                break;
            }
            let inner = &slot[0].Anonymous.Anonymous;
            let rule: Option<INetFwRule> = if inner.vt == VT_DISPATCH {
                inner
                    .Anonymous
                    .pdispVal
                    .as_ref()
                    .and_then(|d| d.cast().ok())
            } else {
                None
            };
            let _ = VariantClear(&mut slot[0]);
            let Some(rule) = rule else { continue };
            // the name first: most rules are some other program's, and skip the other reads
            let Ok(app) = rule.ApplicationName() else {
                continue;
            };
            let app = app.to_string();
            if firewall_policy::normalize_program(&app) != wanted {
                continue;
            }
            rules.push(FwRule {
                app,
                enabled: rule.Enabled().map(variant_bool).unwrap_or(false),
                inbound: rule
                    .Direction()
                    .map(|d| d == NET_FW_RULE_DIR_IN)
                    .unwrap_or(false),
                allow: rule
                    .Action()
                    .map(|a| a == NET_FW_ACTION_ALLOW)
                    .unwrap_or(false),
                profiles: rule.Profiles().unwrap_or(0),
                protocol: rule.Protocol().unwrap_or(firewall_policy::PROTO_ANY),
            });
        }
        Ok((profiles, rules))
    }
}

/// Whether this exe's rules leave Windows a reason to raise its own "allow access" dialog:
/// what the startup admin gate fixes (see [`firewall_policy::rule_gap`]).
pub(crate) fn firewall_rule_gap_fresh() -> Result<Option<firewall_policy::RuleGap>, String> {
    let exe = exe_path().ok_or_else(|| "this executable's path is unreadable".to_string())?;
    let (_, rules) = read_firewall(&exe)?;
    Ok(firewall_policy::rule_gap(&exe, &rules))
}

pub(crate) fn firewall_verdict_fresh() -> Result<FwVerdict, String> {
    let exe = exe_path().ok_or_else(|| "this executable's path is unreadable".to_string())?;
    let (profiles, rules) = read_firewall(&exe)?;
    Ok(firewall_policy::evaluate_firewall(&exe, &profiles, &rules))
}

fn firewall_verdict() -> Result<FwVerdict, String> {
    let mut slot = FIREWALL_READ.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, read)) = slot.as_ref() {
        if at.elapsed() < FIREWALL_CACHE {
            return read.clone();
        }
    }
    let read = firewall_verdict_fresh();
    let changed = slot.as_ref().is_none_or(|(_, last)| *last != read);
    if changed {
        match &read {
            Ok(v) => tprintln!("[permissions] firewall: {v:?}"),
            Err(e) => teprintln!("[permissions] firewall: could not read the firewall ({e})"),
        }
    }
    *slot = Some((Instant::now(), read.clone()));
    read
}

pub(crate) fn forget_firewall_read() {
    *FIREWALL_READ.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

const SETTINGS_HINT: &str = "Press Retry to add a firewall rule for ScreenExtend (Windows asks \
                             for administrator approval), or allow ScreenExtend under Open \
                             Settings. Go on regardless starts without it: devices can then \
                             connect only through the internet relay.";

/// `(state, detail)`
fn firewall_status() -> (&'static str, String) {
    match firewall_verdict() {
        Ok(FwVerdict::Off) => (
            STATE_GRANTED,
            "Windows Firewall is off for this network.".to_string(),
        ),
        Ok(FwVerdict::Allowed) => (
            STATE_GRANTED,
            "Windows Firewall allows ScreenExtend.".to_string(),
        ),
        Ok(FwVerdict::Blocked { profile }) => (
            STATE_DENIED,
            format!(
                "Windows Firewall has a rule blocking ScreenExtend on {} networks, so devices \
                 on this network cannot connect. {SETTINGS_HINT}",
                firewall_policy::profile_name(profile)
            ),
        ),
        Ok(FwVerdict::BlockAll { profile }) => (
            STATE_DENIED,
            format!(
                "Windows Firewall blocks all incoming connections on {} networks, including \
                 allowed apps. Turn that setting off in Windows Security → Firewall & network \
                 protection, or connect through the internet relay.",
                firewall_policy::profile_name(profile)
            ),
        ),
        Ok(FwVerdict::NoRule { profile, .. }) => (
            STATE_DENIED,
            format!(
                "Windows Firewall does not allow ScreenExtend on {} networks yet, so devices on \
                 this network may not be able to connect. {SETTINGS_HINT}",
                firewall_policy::profile_name(profile)
            ),
        ),
        Ok(FwVerdict::NoProfile) => (
            STATE_UNKNOWN,
            "Not connected to a network, so this cannot be checked now.".to_string(),
        ),
        Err(_) => (
            STATE_UNKNOWN,
            "Could not read Windows Firewall's settings. If devices on this network cannot \
             connect, allow ScreenExtend under Open Settings."
                .to_string(),
        ),
    }
}

pub fn probe_permissions() -> Vec<PermissionStatus> {
    let (state, detail) = firewall_status();
    vec![PermissionStatus {
        key: KEY_FIREWALL.to_string(),
        name: "Network access (Windows Firewall)".to_string(),
        description: "Lets devices on this network connect to ScreenExtend.".to_string(),
        state: state.to_string(),
        detail,
        // held like macOS's Accessibility and skippable the same way: the internet relay still
        // works without it
        required: true,
        relaunch_required: false,
    }]
}

/// Counterpart to the macOS warm-up; the firewall read is cached on first use instead.
pub fn prime() {}

/// Off the main thread: the COM rule walk can take tens of milliseconds.
#[tauri::command]
#[specta::specta]
pub async fn check_permissions() -> Vec<PermissionStatus> {
    tauri::async_runtime::spawn_blocking(probe_permissions)
        .await
        .unwrap_or_else(|e| {
            teprintln!("[permissions] the permission probe thread failed: {e}");
            Vec::new()
        })
}

/// The system directory (`C:\Windows\System32`), from the API rather than the environment.
pub(crate) fn system_dir() -> Option<String> {
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = [0u16; 512];
    // SAFETY: the buffer is valid for its whole length, which the call is given
    let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    (len > 0 && len < buf.len()).then(|| String::from_utf16_lossy(&buf[..len]))
}

/// Replace this app's firewall rule with one inbound allow rule, elevated, and report whether
/// the firewall now lets it in. A dismissed UAC prompt is `false` and one log line.
fn allow_through_firewall(owner: Option<isize>) -> bool {
    use super::driver_health::{run_elevated_program, Elevated};
    let (Some(sys), Some(exe)) = (system_dir(), exe_path()) else {
        teprintln!(
            "[permissions] firewall: the system directory or this executable's path is unreadable"
        );
        return false;
    };
    let Some(params) = firewall_policy::firewall_allow_params(&sys, &exe) else {
        teprintln!(
            "[permissions] firewall: not adding a rule, the path {exe} has characters the command \
             line cannot carry safely; allow ScreenExtend in the firewall settings instead"
        );
        return false;
    };
    let cmd = std::path::Path::new(&sys).join("cmd.exe");
    tprintln!("[permissions] firewall: asking for elevation to add an inbound allow rule");
    match run_elevated_program(&cmd, &params, owner, FIREWALL_CHANGE_TIMEOUT, None) {
        Elevated::Exited(0) => {}
        Elevated::Exited(code) => {
            teprintln!("[permissions] firewall: netsh exited with {code}")
        }
        Elevated::Declined => {
            tprintln!("[permissions] firewall: the administrator prompt was dismissed");
            return false;
        }
        Elevated::Busy => {
            teprintln!("[permissions] firewall: another elevated operation is still running");
            return false;
        }
        Elevated::Failed(e) => {
            teprintln!("[permissions] firewall: could not run elevated: {e}");
            return false;
        }
        Elevated::TimedOut => {
            teprintln!("[permissions] firewall: the elevated netsh did not finish in time");
            return false;
        }
    }
    forget_firewall_read();
    matches!(firewall_verdict(), Ok(FwVerdict::Allowed | FwVerdict::Off))
}

/// Only an explicit Retry for `firewall` changes anything; every automatic request returns
/// the current answer without a prompt, so the app never raises UAC at launch.
#[tauri::command]
#[specta::specta]
pub async fn request_permission(app: tauri::AppHandle, key: String) -> bool {
    let (explicit_retry, key) = match key.strip_prefix(RETRY_PREFIX) {
        Some(k) => (true, k.to_string()),
        None => (false, key),
    };
    if key != KEY_FIREWALL {
        return true;
    }
    // parent the UAC prompt to the window so it comes up in front of it
    let owner = app
        .get_webview_window("main")
        .and_then(|w| w.hwnd().ok())
        .map(|h| h.0 as isize);
    tauri::async_runtime::spawn_blocking(move || {
        if explicit_retry {
            allow_through_firewall(owner)
        } else {
            matches!(firewall_verdict(), Ok(FwVerdict::Allowed | FwVerdict::Off))
        }
    })
    .await
    .unwrap_or(false)
}

/// "Allow an app through Windows Firewall", where the user can tick ScreenExtend themselves.
#[tauri::command]
#[specta::specta]
pub fn open_permission_settings(key: String) {
    if key != KEY_FIREWALL {
        return;
    }
    let Some(sys) = system_dir() else {
        teprintln!("[permissions] firewall: the system directory is unreadable");
        return;
    };
    let control = std::path::Path::new(&sys).join("control.exe");
    let opened = std::process::Command::new(&control)
        .args([
            "/name",
            "Microsoft.WindowsFirewall",
            "/page",
            "pageConfigureApps",
        ])
        .spawn();
    if let Err(e) = opened {
        teprintln!("[permissions] firewall: could not open the firewall settings: {e}");
        if let Err(e) = std::process::Command::new(&control)
            .arg("firewall.cpl")
            .spawn()
        {
            teprintln!("[permissions] firewall: firewall.cpl did not open either: {e}");
        }
    }
}

/// Restart the app so it comes back as a fresh process. On macOS this is how a
/// newly granted permission is picked up; here there is no per-process permission
/// cache to escape, so the plain restart is enough.
#[tauri::command]
#[specta::specta]
pub fn relaunch_app(app: tauri::AppHandle) {
    crate::exit_reason::record("relaunch_app: the desktop UI asked for a restart");
    app.restart();
}
