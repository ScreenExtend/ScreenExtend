//! The one-prompt admin repair, as pure functions: which gaps need an administrator, the
//! `repair` flags that fix exactly those in one elevated process, and the report that process
//! writes back. The probe, the launch and the fixes themselves are in
//! `windows_utils::admin_repair`; the decisions are here so every host tests them.

#![cfg_attr(not(windows), allow(dead_code))]

use std::time::Duration;

use serde::{Deserialize, Serialize};
use specta::Type;

use crate::firewall_policy::RuleGap;

pub const GAP_DRIVER_MISSING: &str = "driver-missing";
pub const GAP_DRIVER_UNRESPONSIVE: &str = "driver-unresponsive";
pub const GAP_DRIVER_RESTART: &str = "driver-restart";
pub const GAP_CERT: &str = "cert-missing";
pub const GAP_FIREWALL: &str = "firewall";
pub const ALL_GAPS: [&str; 5] = [
    GAP_DRIVER_MISSING,
    GAP_DRIVER_UNRESPONSIVE,
    GAP_DRIVER_RESTART,
    GAP_CERT,
    GAP_FIREWALL,
];

// `repair`'s exit codes. 2 is usage (as everywhere in the CLI) and 4 matches `drivers restart`.
pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_NOT_ELEVATED: i32 = 4;

/// One thing that needs an administrator.
#[derive(Serialize, Deserialize, Type, Clone, Debug, PartialEq, Eq)]
pub struct AdminGap {
    /// One of the `GAP_*` keys; the desktop UI words it.
    pub key: String,
    /// What the probe saw, for the log and the details line.
    pub detail: String,
}

#[derive(Serialize, Deserialize, Type, Clone, Debug, Default, PartialEq, Eq)]
pub struct AdminGapReport {
    /// `false` where nothing needs an administrator at startup (macOS, Linux).
    pub supported: bool,
    pub gaps: Vec<AdminGap>,
    /// Problems the repair cannot fix (the firewall blocking every app), for the log.
    pub notes: Vec<String>,
}

/// How one elevated repair went, read after the app has re-probed.
#[derive(Serialize, Deserialize, Type, Clone, Debug, Default, PartialEq, Eq)]
pub struct AdminRepairOutcome {
    /// Nothing is left: `remaining` is empty.
    pub ok: bool,
    /// `repaired`, `nothing` (no gaps to begin with), `partial`, `declined` (UAC dismissed),
    /// `timeout`, `crashed` (the elevated process ended without a report), `notStarted`,
    /// `notElevated`, `busy`, `failed` or `unsupported`.
    pub reason: String,
    pub detail: String,
    pub fixes: Vec<FixResult>,
    /// What the re-probe still finds.
    pub remaining: Vec<AdminGap>,
}

/// What the display driver looks like from an unelevated process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverSeen {
    Answering,
    Missing,
    Unresponsive,
    /// Another ScreenExtend holds it. Not a fault, and never a reason to reinstall.
    Busy,
}

/// Everything the probe read, reduced to what decides a gap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observed {
    pub driver: DriverSeen,
    pub needs_restart: bool,
    /// `None`: the store could not be asked.
    pub cert_trusted: Option<bool>,
    /// What this exe's own rules leave uncovered. Profile switches do not enter into it:
    /// Windows asks about an app its rules do not cover even on a profile that is open today.
    /// `Err`: the rules could not be read, which is not a gap.
    pub firewall_rule: Result<Option<RuleGap>, String>,
}

/// The gap keys an observation stands for, in plan order.
pub fn gaps_from(o: &Observed) -> Vec<&'static str> {
    let mut out = Vec::new();
    match o.driver {
        DriverSeen::Missing => out.push(GAP_DRIVER_MISSING),
        DriverSeen::Unresponsive => out.push(GAP_DRIVER_UNRESPONSIVE),
        DriverSeen::Answering if o.needs_restart => out.push(GAP_DRIVER_RESTART),
        // a busy driver belongs to another host: a restart would take its displays
        DriverSeen::Answering | DriverSeen::Busy => {}
    }
    // an install brings the certificate with it, so a missing one only counts beside a driver
    // that is already there
    if o.cert_trusted == Some(false) && matches!(o.driver, DriverSeen::Answering | DriverSeen::Busy)
    {
        out.push(GAP_CERT);
    }
    if matches!(o.firewall_rule, Ok(Some(_))) {
        out.push(GAP_FIREWALL);
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverFix {
    Install,
    Reinstall,
    Restart,
}

impl DriverFix {
    pub fn as_str(self) -> &'static str {
        match self {
            DriverFix::Install => "install",
            DriverFix::Reinstall => "reinstall",
            DriverFix::Restart => "restart",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "install" => Some(DriverFix::Install),
            "reinstall" => Some(DriverFix::Reinstall),
            "restart" => Some(DriverFix::Restart),
            _ => None,
        }
    }

    /// The name of this fix in the report.
    pub fn fix_name(self) -> &'static str {
        match self {
            DriverFix::Install => "driver-install",
            DriverFix::Reinstall => "driver-reinstall",
            DriverFix::Restart => "driver-restart",
        }
    }
}

pub const FIX_CERT: &str = "cert";
pub const FIX_FIREWALL: &str = "firewall";

/// What one `repair` run does. Executed in this order: certificate, driver, firewall.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RepairPlan {
    pub driver: Option<DriverFix>,
    pub cert: bool,
    pub firewall: bool,
}

impl RepairPlan {
    /// The plan for these gaps. Unknown keys are ignored.
    pub fn from_gaps<S: AsRef<str>>(keys: &[S]) -> Self {
        let has = |k: &str| keys.iter().any(|g| g.as_ref() == k);
        // removing and installing again also frees whatever a leaking host held
        let driver = if has(GAP_DRIVER_UNRESPONSIVE) {
            Some(DriverFix::Reinstall)
        } else if has(GAP_DRIVER_MISSING) {
            Some(DriverFix::Install)
        } else if has(GAP_DRIVER_RESTART) {
            Some(DriverFix::Restart)
        } else {
            None
        };
        let installs = matches!(driver, Some(DriverFix::Install | DriverFix::Reinstall));
        RepairPlan {
            driver,
            cert: has(GAP_CERT) && !installs,
            firewall: has(GAP_FIREWALL),
        }
    }

    /// From `repair`'s own arguments. Refuses an unknown driver action and an empty plan.
    pub fn from_cli(driver: Option<&str>, cert: bool, firewall: bool) -> Result<Self, String> {
        let driver = match driver {
            None => None,
            Some(d) => Some(DriverFix::parse(d).ok_or_else(|| {
                format!("--driver takes install, reinstall or restart, not `{d}`")
            })?),
        };
        let plan = RepairPlan {
            driver,
            cert,
            firewall,
        };
        if plan.is_empty() {
            return Err(
                "nothing to repair: pass --driver install|reinstall|restart, --cert or --firewall"
                    .to_string(),
            );
        }
        Ok(plan)
    }

    pub fn is_empty(&self) -> bool {
        self.driver.is_none() && !self.cert && !self.firewall
    }

    /// The fixes in execution order, by report name.
    pub fn fixes(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.cert {
            out.push(FIX_CERT);
        }
        if let Some(d) = self.driver {
            out.push(d.fix_name());
        }
        if self.firewall {
            out.push(FIX_FIREWALL);
        }
        out
    }

    /// The flags, without the subcommand.
    pub fn flags(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(d) = self.driver {
            out.push("--driver".to_string());
            out.push(d.as_str().to_string());
        }
        if self.cert {
            out.push("--cert".to_string());
        }
        if self.firewall {
            out.push("--firewall".to_string());
        }
        out
    }

    /// The whole argument list for the elevated run.
    pub fn args(&self, report: &str, nonce: &str, simulate: Option<&str>) -> Vec<String> {
        let mut out = vec!["repair".to_string()];
        out.extend(self.flags());
        out.extend(["--report".to_string(), report.to_string()]);
        out.extend(["--nonce".to_string(), nonce.to_string()]);
        if let Some(s) = simulate {
            out.extend(["--simulate".to_string(), s.to_string()]);
        }
        out
    }
}

#[derive(Serialize, Deserialize, Type, Clone, Debug, PartialEq, Eq)]
pub struct FixResult {
    pub fix: String,
    pub ok: bool,
    pub detail: String,
}

/// What `repair --report` writes, once, when it is done.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RepairReport {
    pub nonce: String,
    pub pid: u32,
    pub exit_code: i32,
    pub fixes: Vec<FixResult>,
}

/// The overall exit code for a finished set of fixes.
pub fn exit_code_for(fixes: &[FixResult]) -> i32 {
    if fixes.iter().all(|f| f.ok) {
        EXIT_OK
    } else {
        EXIT_FAILED
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReportRead {
    Missing,
    /// Unparseable, or still being written.
    Malformed(String),
    /// Somebody else's report: a nonce this launch did not mint.
    Stale(String),
    Ready(RepairReport),
}

pub fn read_report(text: Option<&str>, nonce: &str) -> ReportRead {
    let Some(text) = text else {
        return ReportRead::Missing;
    };
    match serde_json::from_str::<RepairReport>(text) {
        Ok(r) if r.nonce == nonce => ReportRead::Ready(r),
        Ok(r) => ReportRead::Stale(r.nonce),
        Err(e) => ReportRead::Malformed(e.to_string()),
    }
}

/// The started marker: `<nonce> <pid>`, written first thing by the elevated process so the app
/// knows which process to watch.
pub fn started_marker(nonce: &str, pid: u32) -> String {
    format!("{nonce} {pid}")
}

/// The pid in a started marker, when the nonce is ours.
pub fn read_started(text: Option<&str>, nonce: &str) -> Option<u32> {
    let mut parts = text?.split_whitespace();
    if parts.next()? != nonce {
        return None;
    }
    let pid = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some(pid)
}

/// What `ShellExecuteW` (all `elevated-command` gives back) said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Launch {
    Started,
    /// The UAC prompt was dismissed: `SE_ERR_ACCESSDENIED`.
    Declined,
    Failed(i32),
}

pub fn launch_from_shell_code(code: Option<i32>) -> Launch {
    match code {
        Some(c) if c > 32 => Launch::Started,
        Some(5) => Launch::Declined,
        Some(c) => Launch::Failed(c),
        None => Launch::Failed(-1),
    }
}

/// The elevated process, as far as the app can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Child {
    /// No started marker yet.
    NotSeen,
    Running,
    Exited,
    /// Started, but its liveness cannot be read: only the deadline ends the wait.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Waited {
    Finished(RepairReport),
    /// It exited without a whole report of ours.
    Crashed(String),
    /// Nothing ever started (no marker) within the grace.
    NotStarted,
    TimedOut,
}

pub struct WaitLimits {
    /// From the UAC answer to the started marker.
    pub start_grace: Duration,
    pub timeout: Duration,
}

/// One step of the wait. `read` must be taken after `child`, so an exit seen here cannot hide
/// a report written just before it.
pub fn judge_wait(
    read: &ReportRead,
    child: Child,
    waited: Duration,
    limits: &WaitLimits,
) -> Option<Waited> {
    if let ReportRead::Ready(r) = read {
        return Some(Waited::Finished(r.clone()));
    }
    if child == Child::Exited {
        return Some(Waited::Crashed(match read {
            ReportRead::Missing => "it exited without writing a report".to_string(),
            ReportRead::Malformed(e) => format!("it left an unreadable report ({e})"),
            ReportRead::Stale(n) => format!("the report there belongs to another run ({n})"),
            ReportRead::Ready(_) => unreachable!(),
        }));
    }
    if child == Child::NotSeen && waited >= limits.start_grace {
        return Some(Waited::NotStarted);
    }
    if waited >= limits.timeout {
        return Some(Waited::TimedOut);
    }
    None
}

/// Whether the report covers the plan: every fix present and ok, and a zero exit code.
pub fn report_complete(plan: &RepairPlan, report: &RepairReport) -> bool {
    report.exit_code == EXIT_OK
        && plan
            .fixes()
            .iter()
            .all(|name| report.fixes.iter().any(|f| f.fix == *name && f.ok))
}

/// The outcome reason for a finished wait, before the re-probe has the last word.
pub fn reason_for(plan: &RepairPlan, waited: &Waited) -> &'static str {
    match waited {
        Waited::Finished(r) if r.exit_code == EXIT_NOT_ELEVATED => "notElevated",
        Waited::Finished(r) if report_complete(plan, r) => "repaired",
        Waited::Finished(_) => "partial",
        Waited::Crashed(_) => "crashed",
        Waited::NotStarted => "notStarted",
        Waited::TimedOut => "timeout",
    }
}

/// Test-only behaviour of the elevated process (`repair --simulate`, developer builds only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Simulate {
    /// Every fix reports success without touching the machine, elevated or not.
    Ok,
    /// These fixes report failure and the rest success, without touching the machine.
    Fail(Vec<String>),
    /// Exit abruptly after the started marker.
    Crash,
    /// Never finish.
    Hang,
}

pub fn parse_simulate(s: &str) -> Option<Simulate> {
    match s {
        "ok" => Some(Simulate::Ok),
        "crash" => Some(Simulate::Crash),
        "hang" => Some(Simulate::Hang),
        _ => {
            let list = s.strip_prefix("fail:")?;
            let fixes: Vec<String> = list
                .split(',')
                .map(str::trim)
                .filter(|f| !f.is_empty())
                .map(str::to_string)
                .collect();
            (!fixes.is_empty()).then_some(Simulate::Fail(fixes))
        }
    }
}

/// The gaps a developer build pretends to have (`SE_ADMIN_REPAIR_SIMULATE`): a comma list of
/// gap keys, optionally prefixed `only:` to hide the real probe. Unknown keys are dropped.
pub fn parse_simulated_gaps(s: &str) -> (bool, Vec<&'static str>) {
    let (only, list) = match s.strip_prefix("only:") {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let keys = list
        .split(',')
        .map(str::trim)
        .filter_map(|k| ALL_GAPS.iter().copied().find(|g| *g == k))
        .collect();
    (only, keys)
}

/// The gap a fix answers for, so a fix reported ok can clear a simulated gap.
pub fn gaps_fixed_by(fix: &str) -> &'static [&'static str] {
    match fix {
        "driver-install" => &[GAP_DRIVER_MISSING, GAP_DRIVER_RESTART, GAP_CERT],
        "driver-reinstall" => &[
            GAP_DRIVER_UNRESPONSIVE,
            GAP_DRIVER_MISSING,
            GAP_DRIVER_RESTART,
            GAP_CERT,
        ],
        "driver-restart" => &[GAP_DRIVER_RESTART],
        FIX_CERT => &[GAP_CERT],
        FIX_FIREWALL => &[GAP_FIREWALL],
        _ => &[],
    }
}

#[cfg(test)]
#[path = "test/repair_plan.rs"]
mod tests;
