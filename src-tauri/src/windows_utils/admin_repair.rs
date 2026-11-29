//! Everything at startup that needs an administrator, fixed behind one UAC prompt.
//!
//! The probe runs unelevated: the display driver (missing, silent, or leaked past the restart
//! threshold), its signing certificate, and the firewall rule for this exe. The fix is one
//! elevated `ScreenExtend repair` with exactly the flags those gaps need, launched through
//! `elevated-command`. That crate is a bare `ShellExecuteW("runas")`: it returns once UAC is
//! answered, with no process handle and no exit code. So the child writes a started marker
//! (nonce + pid) and then a report (nonce + per-fix results) next to it, and this side polls
//! for them, watching the pid so a child that dies midway is told apart from a slow one.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::firewall_policy::{self, FwVerdict, RuleGap};
use crate::repair_plan::{
    self, AdminGap, AdminGapReport, AdminRepairOutcome, Child, DriverSeen, FixResult, Launch,
    Observed, RepairPlan, WaitLimits, Waited,
};

use super::driver_health;
use super::permissions;
use super::virtual_display::{self, DisplayBackend};

/// Subject of the bundled `ScreenExtend.cer`.
const CERT_SUBJECT: &str = "ScreenExtend App";

/// UAC answered to the started marker: process creation plus Tauri's setup.
const START_GRACE: Duration = Duration::from_secs(45);
/// The whole repair. A driver install is up to 180 s (`DRIVER_COMMAND_TIMEOUT`), a restart up
/// to 30 s more, the rest is seconds.
const REPAIR_TIMEOUT: Duration = Duration::from_secs(300);
/// A freshly installed driver serves its pipe a moment after the elevated child is gone.
const DRIVER_READY_WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(250);

// developer-build test hooks, read through `envcfg` so a shipped build sees none of them
const SIM_GAPS_ENV: &str = "SE_ADMIN_REPAIR_SIMULATE";
const SIM_CHILD_ENV: &str = "SE_ADMIN_REPAIR_SIMULATE_CHILD";
const SIM_LAUNCH_ENV: &str = "SE_ADMIN_REPAIR_SIMULATE_LAUNCH";
const TIMEOUT_ENV: &str = "SE_ADMIN_REPAIR_TIMEOUT_MS";

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Whether `store` (`root`, `TrustedPublisher`) holds the driver's certificate. `None` when
/// certutil could not be run. The exact subject first, then a scan of the listing, so a
/// re-issued certificate under another CN is still found.
pub fn cert_in_store(store: &str) -> Option<bool> {
    use std::os::windows::process::CommandExt;
    let exact = std::process::Command::new("certutil")
        .args(["-store", store, CERT_SUBJECT])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if exact.status.success() {
        return Some(true);
    }
    let listing = std::process::Command::new("certutil")
        .args(["-store", store])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !listing.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&listing.stdout).to_ascii_lowercase();
    Some(text.contains("screenextend"))
}

/// Both stores the driver's signature is checked against.
pub fn certificate_trusted() -> Option<bool> {
    match (cert_in_store("root"), cert_in_store("TrustedPublisher")) {
        (Some(true), Some(true)) => Some(true),
        (Some(false), _) | (_, Some(false)) => Some(false),
        _ => None,
    }
}

fn driver_seen(backend: DisplayBackend) -> DriverSeen {
    match backend {
        DisplayBackend::IddDriver => DriverSeen::Answering,
        DisplayBackend::DriverNotInstalled => DriverSeen::Missing,
        DisplayBackend::DriverNotResponding => DriverSeen::Unresponsive,
        DisplayBackend::DriverBusy { .. } => DriverSeen::Busy,
    }
}

fn protocol_name(p: i32) -> &'static str {
    if p == firewall_policy::PROTO_TCP {
        "TCP"
    } else {
        "UDP"
    }
}

fn observe() -> (Observed, Result<FwVerdict, String>) {
    let backend = virtual_display::probe_display_backend_fresh();
    let driver = driver_seen(backend);
    let needs_restart =
        driver == DriverSeen::Answering && driver_health::read_health().needs_restart;
    permissions::forget_firewall_read();
    let observed = Observed {
        driver,
        needs_restart,
        cert_trusted: certificate_trusted(),
        firewall_rule: permissions::firewall_rule_gap_fresh(),
    };
    // only for the block-all note: the gap itself is the rule coverage above
    (observed, permissions::firewall_verdict_fresh())
}

fn gap_detail(key: &str, o: &Observed) -> String {
    match key {
        repair_plan::GAP_DRIVER_MISSING => "the virtual display driver is not installed".into(),
        repair_plan::GAP_DRIVER_UNRESPONSIVE => {
            "the virtual display driver is installed but does not answer".into()
        }
        repair_plan::GAP_DRIVER_RESTART => {
            "the display driver's host has leaked past the restart threshold".into()
        }
        repair_plan::GAP_CERT => {
            "the driver's signing certificate is not in the machine's trusted stores".into()
        }
        repair_plan::GAP_FIREWALL => match &o.firewall_rule {
            Ok(Some(RuleGap::Blocked { profile })) => format!(
                "a firewall rule blocks this ScreenExtend on {} networks",
                firewall_policy::profile_name(*profile)
            ),
            Ok(Some(RuleGap::Uncovered { profile, protocol })) => format!(
                "no firewall rule allows this ScreenExtend ({}) in over {} on {} networks, so                  Windows would ask when it starts listening",
                permissions::exe_path().unwrap_or_default(),
                protocol_name(*protocol),
                firewall_policy::profile_name(*profile)
            ),
            _ => "the firewall does not allow ScreenExtend".into(),
        },
        "simulated" => "simulated".into(),
        _ => String::new(),
    }
}

/// Developer builds: gaps the probe pretends to see, cleared once a repair reports the fix that
/// answers for them. `None` until first read from the environment.
static SIMULATED: Mutex<Option<(bool, Vec<&'static str>)>> = Mutex::new(None);

fn simulated() -> (bool, Vec<&'static str>) {
    let mut slot = SIMULATED.lock().unwrap_or_else(|e| e.into_inner());
    slot.get_or_insert_with(|| {
        crate::envcfg::var(SIM_GAPS_ENV)
            .map(|s| repair_plan::parse_simulated_gaps(&s))
            .unwrap_or_default()
    })
    .clone()
}

fn clear_simulated(fixes: &[FixResult]) {
    let mut slot = SIMULATED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, gaps)) = slot.as_mut() {
        for f in fixes.iter().filter(|f| f.ok) {
            let cleared = repair_plan::gaps_fixed_by(&f.fix);
            gaps.retain(|g| !cleared.contains(g));
        }
    }
}

/// The unelevated probe the bootstrap asks first.
pub fn probe() -> AdminGapReport {
    let (only, fake) = simulated();
    let (o, verdict) = observe();
    let mut keys: Vec<&'static str> = if only {
        Vec::new()
    } else {
        repair_plan::gaps_from(&o)
    };
    for k in &fake {
        if !keys.contains(k) {
            keys.push(k);
        }
    }
    // plan order, whatever order the simulation listed them in
    keys.sort_by_key(|k| repair_plan::ALL_GAPS.iter().position(|g| g == k));
    let gaps: Vec<AdminGap> = keys
        .iter()
        .map(|k| AdminGap {
            key: k.to_string(),
            detail: if fake.contains(k) {
                format!("{} (simulated)", gap_detail(k, &o))
            } else {
                gap_detail(k, &o)
            },
        })
        .collect();
    let mut notes = Vec::new();
    if let Ok(FwVerdict::BlockAll { profile }) = verdict {
        notes.push(format!(
            "Windows Firewall blocks every incoming connection on {} networks, allowed apps \
             included; no rule can change that, so devices on this network cannot connect",
            firewall_policy::profile_name(profile)
        ));
    }
    if gaps.is_empty() {
        tprintln!("[admin-repair] nothing needs an administrator");
    } else {
        tprintln!(
            "[admin-repair] needs an administrator: {}",
            gaps.iter()
                .map(|g| format!("{} ({})", g.key, g.detail))
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    for n in &notes {
        teprintln!("[admin-repair] {n}");
    }
    AdminGapReport {
        supported: true,
        gaps,
        notes,
    }
}

/// This executable, without the extended-length prefix.
fn exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("no executable path: {e}"))?;
    let s = exe.to_string_lossy();
    Ok(PathBuf::from(
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_string(),
    ))
}

fn nonce() -> String {
    let bytes: [u8; 16] = rand::random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn started_path(report: &Path) -> PathBuf {
    let mut s = report.as_os_str().to_owned();
    s.push(".started");
    PathBuf::from(s)
}

/// How the child was started, which decides how its liveness is read.
enum Started {
    /// Through UAC: only its marker can name it.
    Elevated,
    /// A developer-build direct spawn (`SE_ADMIN_REPAIR_SIMULATE_LAUNCH=direct`).
    Direct(std::process::Child),
}

fn launch(args: &[String]) -> Result<Started, Launch> {
    let exe = exe().map_err(|e| {
        teprintln!("[admin-repair] {e}");
        Launch::Failed(-1)
    })?;
    match crate::envcfg::var(SIM_LAUNCH_ENV).ok().as_deref() {
        Some("declined") => return Err(Launch::Declined),
        Some("failed") => return Err(Launch::Failed(2)),
        Some("direct") => {
            use std::os::windows::process::CommandExt;
            return std::process::Command::new(&exe)
                .args(args)
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map(Started::Direct)
                .map_err(|e| {
                    teprintln!("[admin-repair] direct spawn failed: {e}");
                    Launch::Failed(-1)
                });
        }
        _ => {}
    }
    // elevated-command joins the arguments with bare spaces, so each one is quoted here for the
    // child's parser (a report path under a user name with a space in it)
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(args.iter().map(|a| crate::cli::win_host::quote_arg(a)));
    let code = elevated_command::Command::new(cmd)
        .output()
        .ok()
        .and_then(|o| o.status.code());
    match repair_plan::launch_from_shell_code(code) {
        Launch::Started => Ok(Started::Elevated),
        other => Err(other),
    }
}

/// Whether `pid` is still running: a SYNCHRONIZE handle when the elevated process grants one,
/// otherwise the system process list (readable unelevated).
fn pid_state(pid: u32) -> Child {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };
    // SAFETY: the handle is checked and closed on every path
    unsafe {
        if let Ok(h) = OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        ) {
            let w = WaitForSingleObject(h, 0);
            let _ = CloseHandle(h);
            if w == WAIT_OBJECT_0 {
                return Child::Exited;
            }
            if w == WAIT_TIMEOUT {
                return Child::Running;
            }
        }
    }
    match driver_health::process_list() {
        Ok(list) if list.iter().any(|p| p.pid == pid) => Child::Running,
        Ok(_) => Child::Exited,
        Err(_) => Child::Unknown,
    }
}

fn read_text(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn limits() -> WaitLimits {
    let timeout = crate::envcfg::var(TIMEOUT_ENV)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(REPAIR_TIMEOUT);
    WaitLimits {
        start_grace: START_GRACE.min(timeout),
        timeout,
    }
}

/// Poll until the child reports, dies, or runs out of time. Returns the pid when one was seen,
/// so a timed-out child can be watched to its end.
fn wait_for(started: &mut Started, report: &Path, nonce: &str) -> (Waited, Option<u32>) {
    let limits = limits();
    let marker = started_path(report);
    let began = Instant::now();
    let mut pid = None;
    loop {
        let child = match started {
            Started::Direct(c) => {
                pid = Some(c.id());
                match c.try_wait() {
                    Ok(Some(_)) => Child::Exited,
                    Ok(None) => Child::Running,
                    Err(_) => Child::Unknown,
                }
            }
            Started::Elevated => {
                if pid.is_none() {
                    pid = repair_plan::read_started(read_text(&marker).as_deref(), nonce);
                }
                match pid {
                    Some(p) => pid_state(p),
                    None => Child::NotSeen,
                }
            }
        };
        let read = repair_plan::read_report(read_text(report).as_deref(), nonce);
        if let Some(done) = repair_plan::judge_wait(&read, child, began.elapsed(), &limits) {
            return (done, pid);
        }
        std::thread::sleep(POLL);
    }
}

/// Holds the elevated-operation slot until a child that outlived the wait has gone, so nothing
/// this process starts can reconfigure the driver under it.
fn watch_to_the_end(slot: driver_health::ElevatedSlot, pid: Option<u32>, files: Vec<PathBuf>) {
    let spawned = std::thread::Builder::new()
        .name("se-repair-watch".into())
        .spawn(move || {
            if let Some(pid) = pid {
                let deadline = Instant::now() + Duration::from_secs(30 * 60);
                while pid_state(pid) != Child::Exited && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            for f in files {
                let _ = std::fs::remove_file(f);
            }
            drop(slot);
            tprintln!("[admin-repair] the repair that outlived its wait has ended");
        });
    if spawned.is_err() {
        teprintln!("[admin-repair] could not watch the timed-out repair");
    }
}

fn wait_for_driver(plan: &RepairPlan) {
    if plan.driver.is_none() {
        return;
    }
    let deadline = Instant::now() + DRIVER_READY_WAIT;
    while Instant::now() < deadline {
        if matches!(
            virtual_display::probe_display_backend_fresh(),
            DisplayBackend::IddDriver | DisplayBackend::DriverBusy { .. }
        ) {
            return;
        }
        std::thread::sleep(POLL);
    }
}

fn outcome(reason: &str, detail: String, fixes: Vec<FixResult>) -> AdminRepairOutcome {
    let remaining = probe().gaps;
    let ok = remaining.is_empty();
    let reason = match (ok, reason) {
        (true, _) => "repaired",
        // every fix said yes and the machine still says no
        (false, "repaired") => "partial",
        (false, r) => r,
    };
    if ok {
        tprintln!("[admin-repair] repaired: {detail}");
    } else {
        teprintln!(
            "[admin-repair] {reason}: {detail}; still missing: {}",
            remaining
                .iter()
                .map(|g| g.key.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    AdminRepairOutcome {
        ok,
        reason: reason.to_string(),
        detail,
        fixes,
        remaining,
    }
}

/// The one elevated repair: probe, launch `repair` with exactly the needed flags, wait for its
/// report, re-probe.
pub fn repair() -> AdminRepairOutcome {
    let Some(slot) = driver_health::claim_elevated_slot() else {
        return outcome(
            "busy",
            "an earlier elevated operation from this app is still running".into(),
            Vec::new(),
        );
    };
    let before = probe();
    let keys: Vec<&str> = before.gaps.iter().map(|g| g.key.as_str()).collect();
    let plan = RepairPlan::from_gaps(&keys);
    if plan.is_empty() {
        return AdminRepairOutcome {
            ok: true,
            reason: "nothing".into(),
            detail: "nothing needed an administrator".into(),
            ..Default::default()
        };
    }
    let nonce = nonce();
    let report = std::env::temp_dir().join(format!("screenextend-repair-{nonce}.json"));
    let marker = started_path(&report);
    let _ = std::fs::remove_file(&report);
    let _ = std::fs::remove_file(&marker);
    let simulate = crate::envcfg::var(SIM_CHILD_ENV).ok();
    let args = plan.args(&report.to_string_lossy(), &nonce, simulate.as_deref());
    tprintln!(
        "[admin-repair] asking for elevation once: repair {}",
        plan.flags().join(" ")
    );

    let mut started = match launch(&args) {
        Ok(s) => s,
        Err(Launch::Declined) => {
            return outcome(
                "declined",
                "the administrator prompt was dismissed".into(),
                Vec::new(),
            )
        }
        Err(Launch::Failed(code)) => {
            return outcome(
                "failed",
                format!("the elevated repair could not be started (ShellExecute {code})"),
                Vec::new(),
            )
        }
        Err(Launch::Started) => unreachable!(),
    };
    let (waited, pid) = wait_for(&mut started, &report, &nonce);
    let reason = repair_plan::reason_for(&plan, &waited);
    let (detail, fixes) = match &waited {
        Waited::Finished(r) => (
            format!("`repair {}` exited {}", plan.flags().join(" "), r.exit_code),
            r.fixes.clone(),
        ),
        Waited::Crashed(why) => (
            format!("the elevated repair ended early: {why}"),
            Vec::new(),
        ),
        Waited::NotStarted => (
            format!(
                "the elevated repair never started within {} s",
                START_GRACE.as_secs()
            ),
            Vec::new(),
        ),
        Waited::TimedOut => (
            "the elevated repair has not finished; it is left to complete".into(),
            Vec::new(),
        ),
    };
    clear_simulated(&fixes);
    if matches!(waited, Waited::TimedOut | Waited::NotStarted) {
        watch_to_the_end(slot, pid, vec![report, marker]);
    } else {
        let _ = std::fs::remove_file(&report);
        let _ = std::fs::remove_file(&marker);
        drop(slot);
        wait_for_driver(&plan);
    }
    outcome(reason, detail, fixes)
}

// the elevated side, called from `cli::run_repair`

/// `repair --firewall`: replace this app's rule with one inbound allow rule, then read the
/// firewall back. The rule names this executable, which is the app's own.
pub fn fix_firewall() -> FixResult {
    use std::os::windows::process::CommandExt;
    let fail = |detail: String| FixResult {
        fix: repair_plan::FIX_FIREWALL.into(),
        ok: false,
        detail,
    };
    let (Some(sys), Some(exe)) = (permissions::system_dir(), permissions::exe_path()) else {
        return fail("the system directory or this executable's path is unreadable".into());
    };
    let Some((delete, add)) = firewall_policy::netsh_rule_args(&exe) else {
        return fail(format!(
            "the path {exe} has characters netsh cannot be given safely; allow ScreenExtend in \
             the firewall settings instead"
        ));
    };
    let netsh = Path::new(&sys).join("netsh.exe");
    // "no rules match" on a first run is expected
    let _ = std::process::Command::new(&netsh)
        .raw_arg(&delete)
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match std::process::Command::new(&netsh)
        .raw_arg(&add)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            return fail(format!(
                "netsh exited {:?}: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).trim()
            ))
        }
        Err(e) => return fail(format!("could not run netsh: {e}")),
    }
    permissions::forget_firewall_read();
    match permissions::firewall_rule_gap_fresh() {
        Ok(None) => FixResult {
            fix: repair_plan::FIX_FIREWALL.into(),
            ok: true,
            detail: format!("inbound allow rule added for {exe}"),
        },
        Ok(Some(g)) => fail(format!("the rule was added but {g:?} remains")),
        Err(e) => fail(format!(
            "the rule was added but the firewall could not be read back: {e}"
        )),
    }
}

/// `repair --cert`: trust the bundled certificate, then read both stores back.
pub fn fix_cert(app: &tauri::AppHandle) -> FixResult {
    let ran = tauri::async_runtime::block_on(crate::legacy_install_cert(app));
    let (ok, detail) = match (ran, certificate_trusted()) {
        (Err(e), _) => (false, e),
        (Ok(()), Some(true)) => (
            true,
            "certificate trusted in Root and TrustedPublisher".into(),
        ),
        (Ok(()), Some(false)) => (
            false,
            "certutil ran but the certificate is not there".into(),
        ),
        (Ok(()), None) => (
            false,
            "certutil ran but the stores could not be read back".into(),
        ),
    };
    FixResult {
        fix: repair_plan::FIX_CERT.into(),
        ok,
        detail,
    }
}

/// Wait for the driver to answer after an install, the way `drivers install` does.
fn driver_answers_within(timeout: Duration) -> DisplayBackend {
    let deadline = Instant::now() + timeout;
    loop {
        let backend = virtual_display::probe_display_backend_fresh();
        if matches!(
            backend,
            DisplayBackend::IddDriver | DisplayBackend::DriverBusy { .. }
        ) || Instant::now() >= deadline
        {
            return backend;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// `repair --driver install|reinstall`: the same steps as the legacy `installdrivers` (and
/// `removedrivers` first, for a reinstall), in this process, then the driver's own answer.
pub fn fix_driver_install(app: &tauri::AppHandle, reinstall: bool) -> FixResult {
    let fix = if reinstall {
        repair_plan::DriverFix::Reinstall
    } else {
        repair_plan::DriverFix::Install
    };
    let mut notes = Vec::new();
    if reinstall {
        // a failed removal is not fatal: the install that follows is what counts
        if let Err(e) = tauri::async_runtime::block_on(crate::legacy_remove_drivers(app)) {
            notes.push(format!("removal: {e}"));
        }
    }
    if let Err(e) = tauri::async_runtime::block_on(crate::legacy_install_drivers(app)) {
        notes.push(e);
    }
    let backend = driver_answers_within(Duration::from_secs(20));
    let ok = matches!(
        backend,
        DisplayBackend::IddDriver | DisplayBackend::DriverBusy { .. }
    );
    let mut detail = format!("the driver now answers as {}", backend.as_str());
    if !notes.is_empty() {
        detail.push_str(&format!(" ({})", notes.join("; ")));
    }
    FixResult {
        fix: fix.fix_name().into(),
        ok,
        detail,
    }
}

/// What needs an administrator before this host can start. Read-only; off the main thread,
/// since certutil and the firewall's rule walk take a moment.
#[tauri::command]
#[specta::specta]
pub async fn probe_admin_gaps() -> AdminGapReport {
    tauri::async_runtime::spawn_blocking(probe)
        .await
        .unwrap_or_else(|e| {
            teprintln!("[admin-repair] the probe thread failed: {e}");
            AdminGapReport {
                supported: true,
                ..Default::default()
            }
        })
}

/// Fix everything [`probe_admin_gaps`] finds behind one UAC prompt. Only ever called from the
/// bootstrap's button, so every prompt is one the user asked for.
#[tauri::command]
#[specta::specta]
pub async fn run_admin_repair() -> AdminRepairOutcome {
    tauri::async_runtime::spawn_blocking(repair)
        .await
        .unwrap_or_else(|e| AdminRepairOutcome {
            reason: "failed".into(),
            detail: format!("the repair task did not complete: {e}"),
            ..Default::default()
        })
}
