// The startup gate: what the compatibility report means for whether ScreenExtend may start.
// A module of its own so `scripts/test-startup-gate.mjs` can run the policy directly, and
// because a component file that also exports plain functions loses fast refresh.
//
// The rule: never stop the user unless starting is impossible. A host that can create one
// virtual display and send video gets "Continue anyway" whatever else is missing; only a
// host that cannot is stopped, and only after the app has tried to fix what it can.

import type {
  AdminGap,
  AdminGapReport,
  AdminRepairOutcome,
  CompatibilityReport,
  DisplayDriverHealth,
  DriverRestartOutcome,
  PermissionStatus,
  SetupGap,
  SetupGapReport,
  UnsupportedApi,
} from "./bindings";

// `lib.rs`'s `SEVERITY_*` constants. `blocking`: this machine cannot stream at all.
// `installable`: a row the app can fix itself.
export const SEVERITY_BLOCKING = "blocking";
export const SEVERITY_INSTALLABLE = "installable";

// `api_key::DISPLAY_DRIVER*` from `lib.rs`. Matched by key, not by prose, so rewording the
// copy cannot silently turn the remediation off.
export const DRIVER_KEY = "display-driver";
export const DRIVER_UNRESPONSIVE_KEY = "display-driver-unresponsive";
export const DRIVER_BUSY_KEY = "display-driver-busy";

export type CompatGate =
  | { kind: "ok" }
  // another ScreenExtend process holds the display driver: nothing is broken or installable
  | { kind: "busy"; rows: UnsupportedApi[] }
  // rows the app can fix itself: fix, re-probe, then decide
  | { kind: "remediate"; rows: UnsupportedApi[] }
  // cannot create a display or send video, remediation already tried: no way past this one
  | { kind: "blocked"; rows: UnsupportedApi[] }
  // something is missing but the host still streams: offer "Continue anyway"
  | { kind: "warn"; rows: UnsupportedApi[] };

export function classifyCompat(
  report: CompatibilityReport,
  opts: { remediated: boolean; dontShowAgain: boolean }
): CompatGate {
  // first, before any remediation: a driver held by another ScreenExtend process is not a
  // fault and must not be reinstalled, and nothing else about this host can be established
  // until that instance is gone
  const busy = report.unsupported_apis.filter(a => a.key === DRIVER_BUSY_KEY);
  if (busy.length > 0 && report.os_supported) return { kind: "busy", rows: busy };

  const installable = report.unsupported_apis.filter(a => a.severity === SEVERITY_INSTALLABLE);
  if (installable.length > 0 && !opts.remediated) {
    return { kind: "remediate", rows: installable };
  }
  // installable rows are hidden while the app can still fix them, shown once it has tried
  const visible = opts.remediated
    ? report.unsupported_apis
    : report.unsupported_apis.filter(a => a.severity !== SEVERITY_INSTALLABLE);
  // an installable row that survived its own remediation blocks: tried, and it still fails
  const blocked =
    !report.os_supported ||
    visible.some(a => a.severity === SEVERITY_BLOCKING) ||
    installable.length > 0;
  if (blocked) return { kind: "blocked", rows: visible };
  if (visible.length > 0 && !opts.dontShowAgain) return { kind: "warn", rows: visible };
  return { kind: "ok" };
}

/// Which rows this launch can act on, and how. A driver that is installed but not answering is
/// removed before it is installed again: installing over one that is already there changes
/// nothing.
///
/// A busy driver is deliberately absent: it has its own gate kind, and nothing here may reach
/// for the elevated installer on account of it.
export function driverRemediation(rows: UnsupportedApi[]): "reinstall" | "install" | null {
  if (rows.some(a => a.key === DRIVER_UNRESPONSIVE_KEY)) return "reinstall";
  if (rows.some(a => a.key === DRIVER_KEY)) return "install";
  return null;
}

/// The driver-memory gate, asked after the compatibility gate (so a missing driver has already
/// been installed) and before `setup()` (so no display of ours exists yet to be taken away).
///
/// The bundled display driver leaks memory into its host process with every display it creates
/// and only a device restart frees it. Past a threshold the only ways out are restart or exit:
/// there is deliberately no "continue anyway", because the alternative is every join timing
/// out. A failed health read, or a platform with no such driver, stops nobody.
export type DriverHealthGate =
  | { kind: "ok" }
  | { kind: "restart"; commitMb: number; threads: number };

export function classifyDriverHealth(health: DisplayDriverHealth | null): DriverHealthGate {
  if (!health || !health.supported || !health.needs_restart) return { kind: "ok" };
  return { kind: "restart", commitMb: health.commit_mb, threads: health.threads };
}

/// The i18n key for why a restart did not happen, keyed on `DriverRestartOutcome.reason`.
/// Anything unrecognised reads as the generic failure rather than as nothing.
export const RESTART_FAILURE_REASONS = [
  "declined",
  "timeout",
  "refused",
  "notElevated",
  "needsReboot",
  "notInstalled",
  "failed",
] as const;

export function restartFailureKey(outcome: DriverRestartOutcome | null): string {
  const reason = outcome?.reason ?? "failed";
  const known = (RESTART_FAILURE_REASONS as readonly string[]).includes(reason);
  return `bootstrap.driverRestart.failure.${known ? reason : "failed"}`;
}

/// What this machine has already tried to do about the display driver since it last booted.
///
/// Every field is a count with a budget of one: a second unrequested elevation prompt for the
/// same fault is worse than doing nothing, and a relaunch that does not fix the driver would
/// repeat on every launch. Scoped to `boot` because restarting the machine is the advice given
/// when the budget runs out, so a restart has to restore it.
export type DriverRepair = {
  boot: string;
  install: number;
  reinstall: number;
  relaunch: number;
};

export type RepairAttempt = "install" | "reinstall" | "relaunch";

export const NO_REPAIRS: DriverRepair = { boot: "", install: 0, reinstall: 0, relaunch: 0 };

/// The saved record, or a fresh one if it belongs to a previous boot.
///
/// An empty `boot` (every platform but Windows, or a failed derivation there) is treated as
/// "this boot", so the budget still holds within a launch. A restart does not reset it there,
/// which costs nothing: no other platform has a driver to install.
export function repairForBoot(saved: DriverRepair | null | undefined, boot: string): DriverRepair {
  if (!saved || saved.boot !== boot) return { ...NO_REPAIRS, boot };
  return {
    boot,
    install: saved.install || 0,
    reinstall: saved.reinstall || 0,
    relaunch: saved.relaunch || 0,
  };
}

export function mayAttempt(repair: DriverRepair, what: RepairAttempt): boolean {
  return repair[what] < 1;
}

export function recordAttempt(repair: DriverRepair, what: RepairAttempt): DriverRepair {
  return { ...repair, [what]: repair[what] + 1 };
}

/// First-run values the store still lacks. The repair record above can be written first, and a
/// store with any key no longer reads as a first run. `storedKeys` are the file's own keys;
/// hosted network credentials that are both empty count as never created.
export function firstRunGaps(
  storedKeys: readonly string[],
  hostedNetwork: { name: string; password: string } | null | undefined,
): { name: boolean; hostedNetwork: boolean } {
  return {
    name: !storedKeys.includes("name"),
    hostedNetwork:
      !storedKeys.includes("hostedNetworkCredentials")
      || !hostedNetwork
      || (hostedNetwork.name === "" && hostedNetwork.password === ""),
  };
}

/// Why startup stopped, which decides what the Setup Error dialog says.
///
/// - `setup`: the Rust `setup` command returned false or threw. Drivers, capture or the
///   encoder, and the only class that may offer "Install Drivers".
/// - `settings`: the saved configuration could not be read or replayed. Nothing is wrong with
///   the host.
/// - `internal`: anything else in the bootstrap itself. Not a verdict on the machine either.
export type SetupFailure = "setup" | "settings" | "internal";

export function classifySetupFailure(what: {
  setupFailed: boolean;
  settingsFailed: boolean;
}): SetupFailure {
  // `setup` outranks the rest: with no virtual display nothing downstream could have worked
  if (what.setupFailed) return "setup";
  if (what.settingsFailed) return "settings";
  return "internal";
}

/// The i18n key for the dialog's leading sentence; the rest of the body is shared.
export function setupErrorBodyKey(failure: SetupFailure): string {
  switch (failure) {
    case "settings":
      return "bootstrap.setupError.settingsBody";
    case "internal":
      return "bootstrap.setupError.internalBody";
    default:
      return "bootstrap.setupError.bodyBeforePrompt";
  }
}

/// Whether this failure may offer to install the display driver.
///
/// Only a failing `setup()` may: an elevated driver install cannot improve a JavaScript error
/// or a malformed settings file, and offering it there turns a config typo into a UAC prompt.
export function offersDriverInstallFor(
  failure: SetupFailure,
  report: CompatibilityReport | null
): boolean {
  return failure === "setup" && offersDriverInstall(report);
}

/// Whether the "Install drivers" control has anything to install: only a host carrying an
/// installable display-driver row has a driver (on macOS `install_drivers` does nothing).
export function offersDriverInstall(report: CompatibilityReport | null): boolean {
  return (report?.unsupported_apis ?? []).some(
    a => a.severity === SEVERITY_INSTALLABLE && a.key.startsWith(DRIVER_KEY)
  );
}

/// The permission rows "Go on regardless" may skip: Accessibility (remote control) and network
/// access (macOS Local Network, the Windows Firewall rule), without which the host still streams
/// through the internet relay. Screen Recording is not here: without it there is nothing to send.
/// Keys from `PermissionStatus.key` in `macos_utils/permissions.rs` and
/// `windows_utils/permissions.rs`.
export const SKIPPABLE_PERMISSIONS: readonly string[] = ["accessibility", "local_network", "firewall"];

/// Whether a row holds the permission gate. `unknown` is a probe that could not learn the
/// answer, not a refusal: only a definite `denied` of a required row holds, and a skipped one
/// does not.
export function permissionBlocks(p: PermissionStatus, skipped: ReadonlySet<string>): boolean {
  if (skipped.has(p.key) && SKIPPABLE_PERMISSIONS.includes(p.key)) return false;
  return p.required && p.state === "denied";
}

/// The rows "Go on regardless" would skip: every blocking row, when all of them are skippable.
/// Empty, so no button, when nothing blocks or when anything unskippable still does.
export function skippablePermissions(
  perms: readonly PermissionStatus[],
  skipped: ReadonlySet<string>,
): string[] {
  const blocking = perms.filter(p => permissionBlocks(p, skipped));
  if (blocking.some(p => !SKIPPABLE_PERMISSIONS.includes(p.key))) return [];
  return blocking.map(p => p.key);
}

/// The one-prompt admin setup (Windows). `probe_admin_gaps` lists everything that needs an
/// administrator before the host can start: the display driver, its certificate, the firewall
/// rule. One dialog lists them and one button raises one UAC prompt that fixes them all.
///
/// Keys from `repair_plan.rs`'s `GAP_*`.
export const ADMIN_GAP_LABELS: Readonly<Record<string, string>> = {
  "driver-missing": "driverMissing",
  "driver-unresponsive": "driverUnresponsive",
  "driver-restart": "driverRestart",
  "cert-missing": "certMissing",
  firewall: "firewall",
};

export function adminGapLabelKey(key: string): string {
  return `bootstrap.adminSetup.gap.${ADMIN_GAP_LABELS[key] ?? "unknown"}`;
}

/// `AdminRepairOutcome.reason` values with their own sentence; the rest read as `failed`.
export const ADMIN_FAILURE_REASONS = [
  "declined",
  "partial",
  "timeout",
  "crashed",
  "notStarted",
  "notElevated",
  "busy",
  "failed",
] as const;

export function adminFailureKey(reason: string | null): string {
  const known = (ADMIN_FAILURE_REASONS as readonly string[]).includes(reason ?? "");
  return `bootstrap.adminSetup.failure.${known ? reason : "failed"}`;
}

/// The admin gate. `open` waits for the button; only a click raises UAC, and only from `open`,
/// so a startup can never show two prompts without the user asking for the second.
export type AdminGate =
  | { phase: "closed" }
  | { phase: "open"; gaps: AdminGap[]; failure: string | null; detail: string }
  | { phase: "repairing"; gaps: AdminGap[] };

export type AdminEvent =
  | { type: "probed"; report: AdminGapReport | null }
  | { type: "click" }
  | { type: "repaired"; outcome: AdminRepairOutcome | null };

/// `raiseUac`: run the one elevated repair now. `continue`: nothing (left) needs an
/// administrator, so startup goes on.
export type AdminEffect = "none" | "raiseUac" | "continue";

export const ADMIN_CLOSED: AdminGate = { phase: "closed" };

export function adminGateStep(
  state: AdminGate,
  event: AdminEvent,
): { state: AdminGate; effect: AdminEffect } {
  const stay = { state, effect: "none" as AdminEffect };
  switch (event.type) {
    case "probed": {
      // a probe while a repair runs is stale by definition
      if (state.phase === "repairing") return stay;
      const gaps = event.report?.supported ? event.report.gaps : [];
      // an unreadable probe stops nobody: `setup()` is the real test
      if (gaps.length === 0) return { state: ADMIN_CLOSED, effect: "continue" };
      return { state: { phase: "open", gaps, failure: null, detail: "" }, effect: "none" };
    }
    case "click":
      if (state.phase !== "open") return stay;
      return { state: { phase: "repairing", gaps: state.gaps }, effect: "raiseUac" };
    case "repaired": {
      if (state.phase !== "repairing") return stay;
      const outcome = event.outcome;
      if (outcome?.ok) return { state: ADMIN_CLOSED, effect: "continue" };
      // the re-probe's list when there is one; a lost answer keeps what was shown
      const gaps = outcome && outcome.remaining.length > 0 ? outcome.remaining : state.gaps;
      return {
        state: {
          phase: "open",
          gaps,
          failure: outcome?.reason ?? "failed",
          detail: outcome?.detail ?? "",
        },
        effect: "none",
      };
    }
  }
}

/// A reinstalled driver that still does not answer is often one this process opened before the
/// reinstall, so a fresh process may see it. Only then, and only within the relaunch budget.
export function relaunchesAfterRepair(outcome: AdminRepairOutcome | null): boolean {
  if (!outcome || outcome.ok) return false;
  return (
    outcome.fixes.some(f => f.fix === "driver-reinstall")
    && outcome.remaining.some(g => g.key === "driver-unresponsive")
  );
}

/// The one-step setup on macOS. `probe_setup_gaps` reads, without prompting, everything this Mac
/// still lacks; one dialog lists it before anything prompts, and its button runs one pass that
/// asks for each item back to back. An administrator password cannot grant a TCC permission, so
/// the pass is a sequence of the system's own prompts and panes, not one prompt.
///
/// Keys and fixes from `macos_policy.rs`'s `GAP_*` and `FIX_*`.
export const SETUP_GAP_LABELS: Readonly<Record<string, string>> = {
  screen_recording: "screenRecording",
  local_network: "localNetwork",
  accessibility: "accessibility",
  audio_driver: "audioDriver",
  system_audio: "systemAudio",
};

/// `fix` picks the wording where one key has two states: System Audio Recording offered as a
/// prompt has never been asked ("not yet allowed"); as a pane it was refused ("not allowed").
export function setupGapLabelKey(key: string, fix?: string): string {
  if (key === "system_audio" && fix === "prompt") return "bootstrap.macSetup.gap.systemAudioUndecided";
  return `bootstrap.macSetup.gap.${SETUP_GAP_LABELS[key] ?? "unknown"}`;
}

// what each optional gap costs, for the proceed button's name. Skipping System Audio Recording
// loses no audio: sessions capture it through ScreenCaptureKit on the Screen Recording grant
const SKIP_COSTS: Readonly<Record<string, "audio" | "remoteControl" | "none">> = {
  audio_driver: "audio",
  system_audio: "none",
  accessibility: "remoteControl",
};

export type SetupLine = { key: string; labelKey: string; optional: boolean };

/// One plain line per missing item, in the probe's order (mandatory first).
export function setupLines(gaps: readonly SetupGap[]): SetupLine[] {
  return gaps.map(g => ({ key: g.key, labelKey: setupGapLabelKey(g.key, g.fix), optional: g.optional }));
}

/// `systemAudioViaScreenCapture`: only System Audio Recording is skipped, which costs nothing.
export type SetupProceed = "audio" | "remoteControl" | "audioAndRemoteControl" | "systemAudioViaScreenCapture";

/// The proceed button, named after exactly what it skips, or null when anything mandatory is
/// missing (or nothing is). An optional gap with no known cost means no button rather than one
/// that names the wrong thing.
export function setupProceed(gaps: readonly SetupGap[]): SetupProceed | null {
  if (gaps.length === 0 || gaps.some(g => !g.optional)) return null;
  const costs = new Set<string>();
  for (const g of gaps) {
    const cost = SKIP_COSTS[g.key];
    if (!cost) return null;
    costs.add(cost);
  }
  if (costs.has("audio") && costs.has("remoteControl")) return "audioAndRemoteControl";
  if (costs.has("audio")) return "audio";
  return costs.has("remoteControl") ? "remoteControl" : "systemAudioViaScreenCapture";
}

export function setupProceedKey(proceed: SetupProceed): string {
  return `bootstrap.macSetup.proceed.${proceed}`;
}

/// Keep in step with `RETRY_PREFIX` in `macos_utils/permissions.rs`.
export const SETUP_RETRY_PREFIX = "retry:";

export type SetupStep =
  | { do: "installAudioDriver" }
  // `request_permission`'s key, with the Retry prefix when the pass asks again
  | { do: "request"; permission: string }
  | { do: "openSettings"; key: string }
  | { do: "relaunch" };

// Screen Recording first: macOS shows one alert at a time. System Audio Recording is an in-place
// prompt only while it has never been asked (`TCCAccessRequest`), and comes last as optional
const PROMPT_ORDER = ["screen_recording", "local_network", "accessibility", "system_audio"];

/// The one pass, in order: the driver install (its one admin prompt), the in-place permission
/// prompts, the panes macOS offers instead of a prompt, and at most one restart, last because it
/// ends this process.
export function setupPassSteps(gaps: readonly SetupGap[]): SetupStep[] {
  const steps: SetupStep[] = [];
  const request = (g: SetupGap): SetupStep => ({
    do: "request",
    permission: (g.retry ? SETUP_RETRY_PREFIX : "") + g.key,
  });
  if (gaps.some(g => g.fix === "install")) steps.push({ do: "installAudioDriver" });
  const rank = (k: string) => {
    const i = PROMPT_ORDER.indexOf(k);
    return i < 0 ? PROMPT_ORDER.length : i;
  };
  const prompts = gaps.filter(g => g.fix === "prompt").sort((a, b) => rank(a.key) - rank(b.key));
  steps.push(...prompts.map(request));
  // mandatory panes last: the last pane opened is the one left in front of the user
  const panes = gaps.filter(g => g.fix === "pane").sort((a, b) => Number(b.optional) - Number(a.optional));
  for (const g of panes) {
    // Local Network has no reset: its Retry probes again and opens the pane only if still refused
    steps.push(g.key === "local_network" ? request(g) : { do: "openSettings", key: g.key });
  }
  // before macOS 11 the Screen Recording Retry clears the entry and restarts the app itself
  const retryRestart = gaps.find(g => g.fix === "retryRestart");
  if (retryRestart) steps.push(request(retryRestart));
  else if (gaps.some(g => g.fix === "relaunch")) steps.push({ do: "relaunch" });
  return steps;
}

/// `install_audio_driver` answers with a sentence of their own; `installed` needs none.
export const SETUP_INSTALL_NOTES: Readonly<Record<string, string>> = {
  cancelled: "installCancelled",
  needs_reboot: "installNeedsReboot",
  failed: "installFailed",
};

export function setupNoteKey(note: string): string {
  return `bootstrap.macSetup.note.${note}`;
}

/// `open` waits for a click; only a click starts a pass, so nothing prompts on its own and a
/// pass never follows another without the user asking. `skipped` is what "Proceed without" set
/// aside for this launch. `screenRecordingListed`: Screen Recording was missing at some point
/// while the gate was up, so a grant that only a relaunch picks up is this gate's to act on.
export type SetupGate =
  | { phase: "closed"; skipped: string[] }
  | {
      phase: "open";
      gaps: SetupGap[];
      skipped: string[];
      screenRecordingListed: boolean;
      note: string | null;
    }
  | { phase: "running"; gaps: SetupGap[]; skipped: string[]; screenRecordingListed: boolean };

export type SetupEvent =
  // `start`: the probe at startup; `poll`: the auto-recheck while the dialog is up
  | { type: "probed"; source: "start" | "poll"; report: SetupGapReport | null }
  | { type: "click" }
  | { type: "proceed" }
  // the pass ran: the re-probe, and the driver install's answer if it ran
  | { type: "passed"; report: SetupGapReport | null; install: string | null };

export type SetupEffect =
  | { kind: "none" }
  | { kind: "runPass"; steps: SetupStep[] }
  | { kind: "continue" }
  | { kind: "relaunch" };

export const SETUP_CLOSED: SetupGate = { phase: "closed", skipped: [] };

const SETUP_NONE: SetupEffect = { kind: "none" };

function settleSetup(
  report: SetupGapReport,
  skipped: string[],
  listedBefore: boolean,
  note: string | null,
): { state: SetupGate; effect: SetupEffect } {
  const gaps = report.gaps.filter(g => !(g.optional && skipped.includes(g.key)));
  const listed = listedBefore || gaps.some(g => g.key === "screen_recording");
  if (gaps.length === 0) {
    const effect: SetupEffect =
      listed && report.screen_recording_relaunch ? { kind: "relaunch" } : { kind: "continue" };
    return { state: { phase: "closed", skipped }, effect };
  }
  return {
    state: { phase: "open", gaps, skipped, screenRecordingListed: listed, note },
    effect: SETUP_NONE,
  };
}

export function setupGateStep(
  state: SetupGate,
  event: SetupEvent,
): { state: SetupGate; effect: SetupEffect } {
  const stay = { state, effect: SETUP_NONE };
  switch (event.type) {
    case "probed": {
      if (state.phase === "running") return stay;
      if (state.phase === "closed") {
        // a late poll after the gate closed must not start up a second time
        if (event.source !== "start") return stay;
        // an unreadable probe, or no such gate on this platform, stops nobody
        if (!event.report?.supported) return { state, effect: { kind: "continue" } };
        return settleSetup(event.report, state.skipped, false, null);
      }
      if (!event.report?.supported) return stay;
      return settleSetup(event.report, state.skipped, state.screenRecordingListed, state.note);
    }
    case "click":
      if (state.phase !== "open") return stay;
      return {
        state: {
          phase: "running",
          gaps: state.gaps,
          skipped: state.skipped,
          screenRecordingListed: state.screenRecordingListed,
        },
        effect: { kind: "runPass", steps: setupPassSteps(state.gaps) },
      };
    case "proceed": {
      if (state.phase !== "open" || setupProceed(state.gaps) === null) return stay;
      const skipped = [...state.skipped, ...state.gaps.map(g => g.key)];
      return { state: { phase: "closed", skipped }, effect: { kind: "continue" } };
    }
    case "passed": {
      if (state.phase !== "running") return stay;
      const install = event.install ? (SETUP_INSTALL_NOTES[event.install] ?? null) : null;
      // a lost re-probe keeps what was shown, so the user can try again
      const report: SetupGapReport = event.report?.supported
        ? event.report
        : { supported: true, gaps: state.gaps, screen_recording_relaunch: false, notes: [] };
      return settleSetup(report, state.skipped, state.screenRecordingListed, install ?? "stillMissing");
    }
  }
}
