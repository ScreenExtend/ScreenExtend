use std::io::Write;

pub enum Outcome {
    LaunchGui,
}

fn exit(code: i32) -> ! {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(code)
}

#[cfg(windows)]
pub fn attach_console() {
    use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
pub fn attach_console() {}

/// How a headless host (`serve`) and the probe harness hear that they must stop on Windows, plus
/// the elevated-child and hosted-network readbacks the Windows CLI verbs use.
#[cfg(windows)]
pub(crate) mod win_host {
    use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
    use std::sync::Mutex;
    use std::time::Duration;

    use windows::core::{w, BOOL, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Console::{
        SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT,
        CTRL_SHUTDOWN_EVENT,
    };

    /// How long a console-close, logoff or shutdown notification is held open for the teardown
    /// (BYE, display removal). A ceiling, not a delay: Windows ends the process about 5 s after
    /// the notification whatever the handler does, and the teardown exits sooner.
    pub(crate) const SESSION_END_HOLD: Duration = Duration::from_millis(4500);

    /// What a console control event means to `serve`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct CtrlResponse {
        /// The exit breadcrumb.
        pub reason: &'static str,
        /// Typed by a person. A second one while the first is still being handled is passed on
        /// to the default handler, which ends the process: the way out of a wedged teardown.
        pub interactive: bool,
        /// The process ends when the handler returns, so the handler must not return until the
        /// teardown has had its chance.
        pub hold: bool,
    }

    pub(crate) fn classify_ctrl(ctrl: u32) -> CtrlResponse {
        let (reason, interactive, hold) = match ctrl {
            CTRL_C_EVENT => ("serve: Ctrl+C", true, false),
            CTRL_BREAK_EVENT => ("serve: Ctrl+Break", true, false),
            CTRL_CLOSE_EVENT => ("serve: its console window was closed", false, true),
            // a process that loads user32 is not sent these two (the session-end window below
            // hears a logoff or shutdown); kept so a build that is sent them gets the same
            // teardown, not the default handler's immediate ExitProcess
            CTRL_LOGOFF_EVENT => ("serve: the user is logging off", false, true),
            CTRL_SHUTDOWN_EVENT => ("serve: Windows is shutting down", false, true),
            _ => ("serve: an unrecognised console control event", false, true),
        };
        CtrlResponse {
            reason,
            interactive,
            hold,
        }
    }

    /// The one stop request a `serve` host acts on, wherever it came from.
    ///
    /// The console handler is installed before the channel the main thread waits on exists, so
    /// an early request is remembered and delivered when the channel is armed.
    pub(crate) struct StopSignal {
        inner: Mutex<StopState>,
    }

    struct StopState {
        tx: Option<Sender<()>>,
        reason: Option<&'static str>,
    }

    impl StopSignal {
        pub(crate) const fn new() -> Self {
            Self {
                inner: Mutex::new(StopState {
                    tx: None,
                    reason: None,
                }),
            }
        }

        /// Ask the host to stop. `true` for the first request, which is the one whose reason is
        /// kept; every request is still sent, so a close that follows a Ctrl+C reaches a waiter.
        pub(crate) fn request(&self, reason: &'static str) -> bool {
            let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let first = s.reason.is_none();
            if first {
                s.reason = Some(reason);
            }
            if let Some(tx) = &s.tx {
                let _ = tx.send(());
            }
            first
        }

        /// Hand over the channel the main thread waits on. A request that came in before it is
        /// delivered now.
        pub(crate) fn arm(&self, tx: Sender<()>) {
            let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if s.reason.is_some() {
                let _ = tx.send(());
            }
            s.tx = Some(tx);
        }

        /// Why the host was asked to stop, if it was asked through this signal. `None` after a
        /// wake-up means the control server's `QUIT` sent it.
        pub(crate) fn reason(&self) -> Option<&'static str> {
            self.inner.lock().unwrap_or_else(|e| e.into_inner()).reason
        }
    }

    pub(crate) static SERVE_STOP: StopSignal = StopSignal::new();

    unsafe extern "system" fn serve_console_routine(ctrl: u32) -> BOOL {
        let response = classify_ctrl(ctrl);
        let first = SERVE_STOP.request(response.reason);
        if !first && response.interactive {
            return BOOL(0);
        }
        if response.hold {
            std::thread::sleep(SESSION_END_HOLD);
        }
        BOOL(1)
    }

    /// Install `serve`'s console handler. Replaces the `ctrlc` crate on Windows: its handler
    /// returns at once for every event, and for a console close the system ends the process as
    /// soon as the handler returns, before the BYE and the display removal can run.
    pub(crate) fn install_serve_console_handler() -> bool {
        unsafe { SetConsoleCtrlHandler(Some(serve_console_routine), true).is_ok() }
    }

    /// Install a console handler that does its own work synchronously: the probe's, whose
    /// cleanup is a plain function and whose way out is `exit(130)`.
    pub(crate) fn install_console_handler(routine: unsafe extern "system" fn(u32) -> BOOL) -> bool {
        unsafe { SetConsoleCtrlHandler(Some(routine), true).is_ok() }
    }

    unsafe extern "system" fn session_end_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        use windows::Win32::UI::WindowsAndMessaging::{
            DefWindowProcW, ENDSESSION_LOGOFF, WM_ENDSESSION, WM_QUERYENDSESSION,
        };
        match msg {
            WM_QUERYENDSESSION => LRESULT(1),
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    let reason = if (lparam.0 as u32) & ENDSESSION_LOGOFF != 0 {
                        "serve: the Windows session is ending (logoff)"
                    } else {
                        "serve: the Windows session is ending (shutdown, restart, or an \
                         installer closing the app)"
                    };
                    SERVE_STOP.request(reason);
                    // the process ends once this returns; the main thread exits it sooner
                    std::thread::sleep(SESSION_END_HOLD);
                }
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    /// A hidden top-level window on a thread of its own, so a logoff, shutdown or Restart
    /// Manager close reaches `serve` as `WM_ENDSESSION` and runs the same teardown Ctrl+C does.
    ///
    /// A process that loads user32 is never sent `CTRL_LOGOFF_EVENT` / `CTRL_SHUTDOWN_EVENT`,
    /// and the main thread is parked inside Tauri's `setup` for the life of the host. Top-level
    /// on purpose: a message-only window is not sent the session-end messages.
    pub(crate) fn spawn_session_end_watcher() {
        let spawned = std::thread::Builder::new()
            .name("serve-session-end".into())
            .spawn(|| unsafe {
                use windows::Win32::System::LibraryLoader::GetModuleHandleW;
                use windows::Win32::UI::WindowsAndMessaging::{
                    CreateWindowExW, DispatchMessageW, GetMessageW, RegisterClassW,
                    TranslateMessage, MSG, WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPED,
                };
                const CLASS: PCWSTR = w!("ScreenExtendServeSessionEnd");
                let Ok(instance) = GetModuleHandleW(None) else {
                    teprintln!("[serve] session-end watcher: no module handle");
                    return;
                };
                let class = WNDCLASSW {
                    lpfnWndProc: Some(session_end_proc),
                    hInstance: instance.into(),
                    lpszClassName: CLASS,
                    ..Default::default()
                };
                RegisterClassW(&class);
                if let Err(e) = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    CLASS,
                    w!("ScreenExtend host"),
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                ) {
                    teprintln!(
                        "[serve] session-end watcher: could not create its window ({e}); a \
                         logoff or shutdown will end the host without removing its displays"
                    );
                    return;
                }
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            });
        if let Err(e) = spawned {
            teprintln!("[serve] could not start the session-end watcher: {e}");
        }
    }

    /// How often the parked main thread answers messages that other threads and processes have
    /// sent to its windows.
    const PUMP_INTERVAL: Duration = Duration::from_millis(100);

    const TAO_EVENT_TARGET_CLASS: &str = "Tao Thread Event Target";

    const SESSION_FILTER_ID: usize = 0x5345_454E;

    /// Keeps tao's event target from acting on a session end while its event handler is the one
    /// parked: tao answers `WM_ENDSESSION` by calling its handler again, which is re-entrant
    /// here and panics inside tao. The session-end watcher above is what acts on it.
    unsafe extern "system" fn tao_session_filter(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        use windows::Win32::UI::Shell::DefSubclassProc;
        use windows::Win32::UI::WindowsAndMessaging::{WM_ENDSESSION, WM_QUERYENDSESSION};
        match msg {
            WM_QUERYENDSESSION => LRESULT(1),
            WM_ENDSESSION => LRESULT(0),
            _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
        }
    }

    fn class_name(hwnd: HWND) -> String {
        use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
        let mut buf = [0u16; 128];
        let n = unsafe { GetClassNameW(hwnd, &mut buf) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    /// Every top-level window the calling thread owns.
    fn thread_windows() -> Vec<HWND> {
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::EnumThreadWindows;
        unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let out = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
            out.push(hwnd);
            BOOL(1)
        }
        let mut out: Vec<HWND> = Vec::new();
        unsafe {
            let _ = EnumThreadWindows(
                GetCurrentThreadId(),
                Some(collect),
                LPARAM(&mut out as *mut Vec<HWND> as isize),
            );
        }
        out
    }

    /// Park `serve`'s main thread until `rx` fires, answering sent messages while it waits.
    ///
    /// `serve` runs inside Tauri's `setup`, so the thread never pumps again, and tao's
    /// event-target window on it is a top-level popup, hence a broadcast target. Unanswered,
    /// every `SendMessage(HWND_BROADCAST, ...)` from another process blocks or pays the
    /// hung-window timeout, and the window reads as hung to the whole desktop.
    ///
    /// Only *sent* messages are dispatched (`PM_QS_SENDMESSAGE`, nothing removed): posted ones
    /// stay queued, so tao's own wake-up messages never re-enter its runner. Of the sent
    /// messages tao's target acts on, only `WM_ENDSESSION` reaches its handler, and the
    /// subclass above swallows it.
    pub(crate) fn wait_for_stop(rx: &Receiver<()>) {
        use windows::Win32::UI::Shell::SetWindowSubclass;
        use windows::Win32::UI::WindowsAndMessaging::{
            PeekMessageW, MSG, PEEK_MESSAGE_REMOVE_TYPE, PM_NOREMOVE, PM_QS_SENDMESSAGE,
        };

        if !crate::windows_utils::streamer::tune::on("serve_main_thread_pump") {
            let _ = rx.recv();
            return;
        }
        let mut filtered = 0usize;
        for hwnd in thread_windows() {
            if class_name(hwnd) == TAO_EVENT_TARGET_CLASS
                && unsafe {
                    SetWindowSubclass(hwnd, Some(tao_session_filter), SESSION_FILTER_ID, 0)
                }
                .as_bool()
            {
                filtered += 1;
            }
        }
        tprintln!(
            "[serve] the main thread answers sent window messages while it waits \
             ({filtered} event-target window(s) filtered)"
        );
        let flags = PEEK_MESSAGE_REMOVE_TYPE(PM_NOREMOVE.0 | PM_QS_SENDMESSAGE.0);
        let mut msg = MSG::default();
        loop {
            match rx.recv_timeout(PUMP_INTERVAL) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {}
            }
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, flags);
            }
        }
    }

    /// Quote one argument so the child's command-line parser (the MSVC rules, which Rust's
    /// `std::env::args` follows) reads it back unchanged. `elevated-command` joins its arguments
    /// with a bare space, which splits an SSID or a passphrase that contains one.
    pub(crate) fn quote_arg(arg: &str) -> String {
        if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
            return arg.to_string();
        }
        let mut out = String::with_capacity(arg.len() + 2);
        out.push('"');
        let mut backslashes = 0usize;
        for c in arg.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                    out.push('"');
                    backslashes = 0;
                }
                _ => {
                    out.extend(std::iter::repeat_n('\\', backslashes));
                    out.push(c);
                    backslashes = 0;
                }
            }
        }
        out.extend(std::iter::repeat_n('\\', backslashes * 2));
        out.push('"');
        out
    }

    /// How an elevated child ended.
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum Elevated {
        Exited(u32),
        /// The administrator prompt was dismissed.
        Declined,
        TimedOut,
        Failed(String),
    }

    /// Run this executable elevated with `args` and wait for it, returning its exit code.
    ///
    /// The `elevated-command` crate cannot: it is a bare `ShellExecuteW("runas")`, which returns
    /// once the child is created, and its "status" is ShellExecute's instance value, not an
    /// exit code. Same route as `driver_health::restart_elevated`.
    pub(crate) fn run_elevated_and_wait(args: &[&str], timeout: Duration) -> Elevated {
        use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
        use windows::Win32::UI::Shell::{
            ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
            SHELLEXECUTEINFOW,
        };
        use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => return Elevated::Failed(format!("cannot resolve the executable: {e}")),
        };
        let params = args
            .iter()
            .map(|a| quote_arg(a))
            .collect::<Vec<_>>()
            .join(" ");
        let file = HSTRING::from(exe.as_os_str());
        let params = HSTRING::from(params);
        let verb = HSTRING::from("runas");
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                return Elevated::Declined;
            }
            return Elevated::Failed(format!("could not start the elevated child: {e}"));
        }
        if info.hProcess.is_invalid() {
            return Elevated::Failed("the elevated child returned no process handle".into());
        }
        let waited = unsafe { WaitForSingleObject(info.hProcess, timeout.as_millis() as u32) };
        if waited != WAIT_OBJECT_0 {
            let _ = unsafe { CloseHandle(info.hProcess) };
            return Elevated::TimedOut;
        }
        let mut code = 0u32;
        let got = unsafe { GetExitCodeProcess(info.hProcess, &mut code) };
        let _ = unsafe { CloseHandle(info.hProcess) };
        match got {
            Ok(()) => Elevated::Exited(code),
            Err(e) => Elevated::Failed(format!("could not read the child's exit code: {e}")),
        }
    }

    /// Whether the legacy (`netsh`) hosted network is running, asked of the WLAN service.
    /// `None` when the service cannot answer (no WLAN service, no adapter).
    ///
    /// `WLAN_HOSTED_NETWORK_STATE` carries no string, so this reads the same in every display
    /// language; the `netsh` status line is localized.
    pub(crate) fn legacy_hosted_network_active() -> Option<bool> {
        crate::windows_utils::hosted_network::legacy_hosted_network_active()
    }

    /// Whether Windows' Mobile Hotspot is on. `None` when there is no connection profile to ask
    /// the tethering manager through, or it will not say.
    pub(crate) fn mobile_hotspot_on() -> Option<bool> {
        use windows::Networking::Connectivity::NetworkInformation;
        use windows::Networking::NetworkOperators::{
            NetworkOperatorTetheringManager, TetheringOperationalState,
        };
        let profile = match NetworkInformation::GetInternetConnectionProfile() {
            Ok(p) => p,
            Err(_) => NetworkInformation::GetConnectionProfiles()
                .ok()?
                .into_iter()
                .next()?,
        };
        let manager =
            NetworkOperatorTetheringManager::CreateFromConnectionProfile(&profile).ok()?;
        Some(manager.TetheringOperationalState().ok()? == TetheringOperationalState::On)
    }

    /// 802.11's SSID and WPA2 passphrase bounds, checked before anything asks for elevation.
    pub(crate) fn validate_hotspot_credentials(ssid: &str, password: &str) -> Result<(), String> {
        if ssid.is_empty() || ssid.len() > 32 {
            return Err("the network name must be 1 to 32 bytes".to_string());
        }
        // same rule the elevated child applies before it changes anything
        crate::windows_utils::hosted_network::validate_passphrase(password)
    }

    /// What a `serve` host last replayed, per device token: a fingerprint of the saved row.
    ///
    /// `None` until the first replay, and never used in the desktop app, whose UI writes the
    /// live overrides itself and would leave this out of date.
    static LAST_REPLAY: Mutex<Option<std::collections::BTreeMap<String, String>>> =
        Mutex::new(None);
    static HEADLESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// Mark this process as the headless host, whose live overrides are written only by the
    /// config replay and the join path.
    pub(crate) fn mark_headless() {
        HEADLESS.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    #[derive(Debug, Default, PartialEq, Eq)]
    pub(crate) struct ReplayPlan {
        /// Rows identical to what the last replay applied: leave the live state alone.
        pub skip: std::collections::BTreeSet<String>,
        /// Tokens the last replay applied that `config.json` no longer has.
        pub removed: Vec<String>,
    }

    /// Decide which saved rows a replay must touch.
    ///
    /// Replaying an unchanged row is not a no-op: the join path writes the device's live
    /// orientation into the same override map, so a saved row compared against it can read as a
    /// change and renegotiate (rotate) a display nobody edited.
    pub(crate) fn plan_replay(
        previous: Option<&std::collections::BTreeMap<String, String>>,
        current: &[(String, String)],
    ) -> ReplayPlan {
        let Some(previous) = previous else {
            return ReplayPlan::default();
        };
        let skip = current
            .iter()
            .filter(|(token, print)| previous.get(token) == Some(print))
            .map(|(token, _)| token.clone())
            .collect();
        let removed = previous
            .keys()
            .filter(|token| !current.iter().any(|(t, _)| t == *token))
            .cloned()
            .collect();
        ReplayPlan { skip, removed }
    }

    /// [`plan_replay`] against what this process last applied, recording `current` as the new
    /// baseline. An empty plan outside `serve`.
    pub(crate) fn replay_plan(current: &[(String, String)]) -> ReplayPlan {
        if !HEADLESS.load(std::sync::atomic::Ordering::Relaxed) {
            return ReplayPlan::default();
        }
        let mut last = LAST_REPLAY.lock().unwrap_or_else(|e| e.into_inner());
        let plan = plan_replay(last.as_ref(), current);
        *last = Some(current.iter().cloned().collect());
        plan
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn close_logoff_and_shutdown_hold_ctrl_c_does_not() {
            for ctrl in [CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT] {
                let r = classify_ctrl(ctrl);
                assert!(r.hold, "{ctrl} must hold the process open for the teardown");
                assert!(!r.interactive);
            }
            for ctrl in [CTRL_C_EVENT, CTRL_BREAK_EVENT] {
                let r = classify_ctrl(ctrl);
                assert!(!r.hold && r.interactive);
            }
            // the hold must fit inside the system's ~5 s grace
            assert!(SESSION_END_HOLD < Duration::from_secs(5));
        }

        #[test]
        fn a_stop_requested_before_the_channel_exists_is_delivered_on_arm() {
            let signal = StopSignal::new();
            assert!(signal.request("serve: Ctrl+C"));
            let (tx, rx) = std::sync::mpsc::channel();
            signal.arm(tx);
            assert!(rx.try_recv().is_ok(), "the early request was lost");
            // a second request keeps the first reason but still wakes the waiter
            assert!(!signal.request("serve: its console window was closed"));
            assert!(rx.try_recv().is_ok());
            assert_eq!(signal.reason(), Some("serve: Ctrl+C"));
        }

        #[test]
        fn an_unrequested_signal_names_no_reason() {
            let signal = StopSignal::new();
            let (tx, rx) = std::sync::mpsc::channel();
            signal.arm(tx);
            assert!(rx.try_recv().is_err());
            assert_eq!(signal.reason(), None);
        }

        /// Round-trip through the system's own parser.
        fn parse(cmdline: &str) -> Vec<String> {
            use windows::Win32::Foundation::{LocalFree, HLOCAL};
            use windows::Win32::UI::Shell::CommandLineToArgvW;
            let full = HSTRING::from(format!("prog.exe {cmdline}"));
            let mut n = 0i32;
            let argv = unsafe { CommandLineToArgvW(&full, &mut n) };
            assert!(!argv.is_null());
            let out = (1..n as usize)
                .map(|i| unsafe { (*argv.add(i)).to_string().unwrap() })
                .collect();
            unsafe {
                let _ = LocalFree(Some(HLOCAL(argv as *mut core::ffi::c_void)));
            }
            out
        }

        #[test]
        fn quoted_arguments_survive_the_child_parser() {
            let cases = [
                "plain",
                "my network",
                "pass word with  two spaces",
                "quote\"inside",
                "trailing\\",
                "trailing space\\",
                "back\\\\slashes\\\"quote",
                "",
                "tab\tseparated",
            ];
            let line = cases
                .iter()
                .map(|c| quote_arg(c))
                .collect::<Vec<_>>()
                .join(" ");
            assert_eq!(
                parse(&line),
                cases.iter().map(|s| s.to_string()).collect::<Vec<_>>()
            );
            // what `elevated-command` sends for the same pair: split on the space
            assert_eq!(parse(&["my network", "pw"].join(" ")).len(), 3);
        }

        #[test]
        fn hotspot_credentials_are_checked_before_elevation() {
            assert!(validate_hotspot_credentials("net", "12345678").is_ok());
            assert!(validate_hotspot_credentials("net", "1234567").is_err());
            assert!(validate_hotspot_credentials("net", &"x".repeat(64)).is_err());
            assert!(validate_hotspot_credentials("", "12345678").is_err());
            assert!(validate_hotspot_credentials(&"n".repeat(33), "12345678").is_err());
            assert!(validate_hotspot_credentials("net", "p\u{e4}sswort1").is_err());
        }

        fn rows(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect()
        }

        #[test]
        fn the_first_replay_applies_every_row() {
            let plan = plan_replay(None, &rows(&[("a", "1"), ("b", "2")]));
            assert_eq!(plan, ReplayPlan::default());
        }

        #[test]
        fn a_reload_touches_only_the_rows_that_changed_and_the_ones_removed() {
            let previous: std::collections::BTreeMap<String, String> =
                rows(&[("a", "1"), ("b", "2"), ("gone", "3")])
                    .into_iter()
                    .collect();
            let plan = plan_replay(Some(&previous), &rows(&[("a", "1"), ("b", "changed")]));
            assert_eq!(
                plan.skip.into_iter().collect::<Vec<_>>(),
                vec!["a".to_string()]
            );
            assert_eq!(plan.removed, vec!["gone".to_string()]);
        }
    }
}

fn generate_session_id() -> String {
    use rand::Rng;
    const ALPHA: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    let mut rng = rand::rng();
    (0..12)
        .map(|_| ALPHA[rng.random_range(0..ALPHA.len())] as char)
        .collect()
}

fn generate_otp() -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    (0..6)
        .map(|_| char::from(b'0' + rng.random_range(0..10u8)))
        .collect()
}

fn is_ipv4(ip: &str) -> bool {
    ip.parse::<std::net::Ipv4Addr>().is_ok()
}

fn wifi_qr_payload(ssid: &str, password: &str) -> String {
    let escape = |value: &str| {
        value
            .replace('\\', "\\\\")
            .replace(';', "\\;")
            .replace(',', "\\,")
            .replace(':', "\\:")
            .replace('"', "\\\"")
    };
    if password.is_empty() {
        format!("WIFI:T:nopass;S:{};;", escape(ssid))
    } else {
        format!("WIFI:T:WPA;S:{};P:{};;", escape(ssid), escape(password))
    }
}

fn print_version() {
    println!("ScreenExtend {}", env!("CARGO_PKG_VERSION"));
}

fn print_help() {
    print!(
        r#"ScreenExtend {version}: turn any device into a wireless second monitor.

USAGE:
    ScreenExtend [SUBCOMMAND]

Run with no arguments to open the desktop app.

SUBCOMMANDS:
    serve                 Run the streaming host headlessly (no window) until Ctrl+C
    status                Show session, network, driver and config state
    qr                    Print join QR codes / URLs for the running host's session
    session new           Mint a session id + OTP, apply them to the running host, print
                          the join info
    devices list          List live joins and saved per-device display overrides
    devices set <device>  Save display overrides for a device (token, or an IP that resolves)
    devices reset <device>  Clear saved overrides for a device
    network start <ssid> <password>   Start a hosted Wi-Fi network
    network stop          Stop the hosted network
    network status        Show hosted-network state
    network wifi-on       Turn the Wi-Fi radio on
    network wifi-qr       Print a Wi-Fi join QR for the saved hosted network
    config list           Print all persisted settings
    config get <key>      Read a setting (dotted keys, e.g. serverPorts.http)
    config set <key> <v>  Write a setting (value parsed as JSON, else string)
    config path           Print the config.json path
    turn show             Show the TURN relay configuration
    turn set <urls> [--username U] [--credential C]   Configure the TURN relay
    turn clear            Remove the TURN relay configuration
    account name [value]  Show or set the host display name
    account whoami        Print the OS username
    account avatar set <path> | remove | show
    autostart enable | disable | status
    drivers install | remove          Install/remove the virtual display driver
    drivers restart       Restart the virtual display driver to free the memory it has leaked
                          (Windows, Administrator; refuses while a host is connected)
    repair [--driver install|reinstall|restart] [--cert] [--firewall] [--report <path>]
                          Fix what needs an administrator in one elevated run (Windows):
                          the display driver, its certificate, the firewall rule
    doctor                Check system requirements and permissions
    logs                  Print the running host's log backlog
    update check | install
    display-settings      Open the OS display settings (arrange displays)
    stop                  Ask a running instance to quit

SERVE OPTIONS:
    --http-port <n>       Override the HTTP port
    --https-port <n>      Override the HTTPS port
    --session-id <id>     Use a specific session id (default: random). `-` reads stdin.
    --otp <code>          Use a specific OTP (default: random). `-` reads stdin.
    --otp-file <path>     Read the OTP from a file. Prefer this or `--otp -`:
                          a command line is readable by every process on the machine.
    --no-cloud            Do not register a public "Anywhere (Internet)" session
    --no-qr               Do not render QR codes in the terminal
    --encoder <v>         Video encoder: auto | nvidia | intel | amd | software
                          (default: auto - NVENC, then AMD AMF, then Quick Sync, then x264)
    --software-encode     Force CPU (software) video encoding; alias for --encoder software
    -v, --verbose         Print internal diagnostic logs to the terminal

GLOBAL:
    -h, --help            Show this help
    -V, --version         Show the version

Most commands accept --json for machine-readable output.
"#,
        version = env!("CARGO_PKG_VERSION"),
    );
}

fn user_args() -> Vec<std::ffi::OsString> {
    std::env::args_os()
        .skip(1)
        .filter(|a| !a.to_string_lossy().starts_with("-psn_"))
        .collect()
}

#[cfg(target_os = "macos")]
fn launched_without_terminal() -> bool {
    unsafe { libc::isatty(libc::STDOUT_FILENO) == 0 && libc::isatty(libc::STDERR_FILENO) == 0 }
}

#[cfg(not(target_os = "macos"))]
fn launched_without_terminal() -> bool {
    false
}

pub fn fast_path() {
    let raw: Vec<String> = user_args()
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let Some(first) = raw.first().map(String::as_str) else {
        return;
    };
    // Only the first token counts, or `config set key -h` would print the global help and exit
    // 0 instead of storing `-h`. Per-subcommand help still works: `tauri-plugin-cli` injects
    // `help`/`version` into each declared subcommand, and `probe` parses its own.
    if first == "help" || first == "-h" || first == "--help" {
        attach_console();
        print_help();
        exit(0);
    }
    if first == "version" || first == "-V" || first == "--version" {
        attach_console();
        print_version();
        exit(0);
    }
    // the bench runs before Tauri on purpose: these stages need no runtime, window or AppKit,
    // and every unit of work is a child process of this same binary
    #[cfg(feature = "bench")]
    if first == "bench" && !crate::bench::wants_tauri(&raw[1..]) {
        crate::bench::main(&raw[1..]);
    }
    #[cfg(target_os = "macos")]
    if first == "audio-recover" {
        crate::macos_utils::audio::legacy::routing::watchdog_recover();
        exit(0);
    }
}

pub fn dispatch(app: &tauri::AppHandle) -> Outcome {
    use crate::single_instance;
    // before the GUI early-return: the desktop app's display-driver probe (a Tauri command with
    // no `AppHandle` in reach) needs it to ask the control socket who holds the driver's pipe
    if let Ok(dir) = crate::data_dir::local_data_dir(app) {
        single_instance::remember_ctrl_path(dir.join(single_instance::CTRL_FILE));
    }
    let args = user_args();
    if args.is_empty() {
        return Outcome::LaunchGui;
    }
    attach_console();
    // `probe` is intercepted here, not declared under `plugins.cli`: its ~25 tuning flags are
    // parsed by `streamer::config::Config::from_args`, and `tauri-plugin-cli` rejects any
    // argument it has not been told about. It stays out of `--help`: a developer tool.
    if args[0] == "probe" {
        return probe::run(app);
    }
    // the bench's `live` child, the one unit that needs the Tauri runtime (a virtual display
    // needs `platform::setup`); every other `bench` run exited in `fast_path`
    #[cfg(all(feature = "bench", any(target_os = "macos", windows)))]
    if args[0] == "bench" {
        crate::bench::live_child(app);
    }
    route(app)
}

#[cfg(not(any(windows, target_os = "macos")))]
mod probe {
    pub fn run(_app: &tauri::AppHandle) -> super::Outcome {
        eprintln!("error: the probe harness is not built for this platform");
        super::exit(2)
    }
}

/// The developer probe harness, reachable as `ScreenExtend probe`.
///
/// It runs inside the Tauri app on purpose: `--live` and `--whep-selftest` need a real virtual
/// display, which means `platform::setup` and the `AppState` it builds.
#[cfg(any(windows, target_os = "macos"))]
mod probe {
    use super::exit;
    use super::Outcome;

    #[cfg(target_os = "windows")]
    use crate::windows_utils as platform;

    #[cfg(target_os = "macos")]
    use crate::macos_utils as platform;

    use crate::streamer::config::Config;
    use crate::streamer::Streamer;

    fn print_probe_help() {
        println!(
            r#"ScreenExtend probe: developer capture/encode/transport harness (not a shipped command)

USAGE:
    ScreenExtend probe <MODE> [TUNING FLAGS]

MODES:
    --capture [path]      one captured frame -> PNG           (default capture_probe.png)
    --dxgi [path]         one DXGI-duplication frame -> BMP   (default dxgi_probe.bmp)
    --encode [path]       300 synthetic frames -> Annex-B     (default out.h264)
    --live [path]         150 live frames -> Annex-B          (default live.h264)
    --bitrate             exercise the adaptive-bitrate reconfigure path
    --audio               subscribe to the real system-audio hub and report the capture
                          period as delivered, packet age at the subscriber, and the
                          capture thread's own histograms (see --duration)
    --process-loopback    with --audio, take the Windows process-loopback tier instead of
                          endpoint loopback, which is otherwise only reached when the
                          endpoint tier fails and so cannot be measured
    --whep-selftest       in-process WHEP client against a real virtual display;
                          asserts the answer SDP and that RTP actually flows
                          (requires a build with --features probe)
    --duration <secs>     how long a probe runs. The self-test holds the session open this
                          long after RTP is proven; --live captures for this long instead of
                          stopping at 150 frames; --audio samples for this long (default 10).
                          Without it a run is a liveness check whose histograms describe
                          startup transients.

TUNING FLAGS are the streamer's own and are parsed straight off the command line:
    --encoder <auto|nvidia|intel|software>   --scale <10..100>   --fps <n>   --max-fps <n>
    --qp <1..51>   --h264-profile <baseline|main|high>   --intra-refresh <on|off>
    --monitor <n>   --max-bitrate-kbps <n>   --disable-gpu-encode
    --capture-backend <wgc|dxgi|auto>        Windows capture backend. DXGI is otherwise
                          only reached by WGC failing, so it cannot be measured without this.
                          Spelled out in full because `--capture` above already selects the
                          single-frame PNG probe.
    --synthetic-pattern                      encode a generated pattern, not the desktop
    --workload <mixed|static|scroll|motion|drag>   scripted synthetic workload (implies
                          --synthetic-pattern): a still desktop, scrolling text, full-frame
                          60 fps motion, or a rigid block translating like a dragged window
    --counter             overlay a large frame number + elapsed ms clock, so a 240 fps
                          camera shot of host and client can be differenced
    --turn-url/--turn-username/--turn-credential/--turn-urls/--turn-secret/--turn-ttl
    --stun <a,b,..>   --port <n>   --https-port <n>   --bind-ip <ip>   --lan-ip <ip>

The self-test prints its per-stage telemetry summary on exit; `--whep-selftest` plus
`ScreenExtend status --json` in another shell is the fastest way to see the whole matrix."#
        );
    }

    /// Which probe to run. Taken from the `probe` subcommand's own flags so the CLI reads
    /// `probe --live` rather than `--probe-live`; the streamer's long spellings are still
    /// accepted because `Config::from_args` scans the whole command line either way.
    struct Mode {
        capture: Option<String>,
        dxgi: Option<String>,
        encode: Option<String>,
        live: Option<String>,
        bitrate: bool,
        selftest: bool,
        audio: bool,
        process_loopback: bool,
    }

    fn parse_mode(args: &[String]) -> Mode {
        let mut m = Mode {
            capture: None,
            dxgi: None,
            encode: None,
            live: None,
            bitrate: false,
            selftest: false,
            audio: false,
            process_loopback: false,
        };
        let path_after = |i: usize, default: &str| -> String {
            match args.get(i + 1) {
                Some(v) if !v.starts_with('-') => v.clone(),
                _ => default.to_string(),
            }
        };
        for (i, a) in args.iter().enumerate() {
            match a.as_str() {
                "--capture" | "--probe-capture" => {
                    m.capture = Some(path_after(i, "capture_probe.png"))
                }
                "--dxgi" | "--probe-dxgi" => m.dxgi = Some(path_after(i, "dxgi_probe.bmp")),
                "--encode" | "--probe-encode" => m.encode = Some(path_after(i, "out.h264")),
                "--live" | "--probe-live" => m.live = Some(path_after(i, "live.h264")),
                "--bitrate" | "--probe-bitrate" => m.bitrate = true,
                "--whep-selftest" | "--selftest" => m.selftest = true,
                "--audio" => m.audio = true,
                "--process-loopback" => m.process_loopback = true,
                _ => {}
            }
        }
        m
    }

    /// Config wired to the real `AppState`, the way the shipping server builds it: same virtual
    /// display, same session map, same audio hub. Bound to loopback on high ports so it cannot
    /// collide with a host already serving on 8080/8443.
    #[cfg(any(test, feature = "probe"))]
    fn live_config(app: &tauri::AppHandle, base: Config) -> Config {
        use tauri::Manager;
        let state = app.state::<platform::AppState>();
        *state.session_auth.session_id.lock().unwrap() =
            crate::streamer::test::whep_selftest::SELFTEST_SESSION_ID.to_string();
        *state.session_auth.otp.lock().unwrap() =
            crate::streamer::test::whep_selftest::SELFTEST_OTP.to_string();
        Config {
            bind_ip: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            lan_ip: Some("127.0.0.1".to_string()),
            local_ips: Some(state.local_ips.clone()),
            virtual_display: Some(state.virtual_display.clone()),
            session_auth: Some(state.session_auth.clone()),
            // no override map: the probe runs exactly what its flags say (`apply_join_quality`
            // gives a device with no row the join defaults, `DEFAULT_VIDEO_QUALITY` and scale 100)
            device_overrides: None,
            sessions: Some(state.sessions.clone()),
            disconnect_grace: Some(state.disconnect_grace.clone()),
            user_turn: Some(state.user_turn.clone()),
            banned_devices: Some(state.banned_devices.clone()),
            approved_devices: Some(state.approved_devices.clone()),
            otp_limiter: Some(state.otp_limiter.clone()),
            audio_hub: Some(state.audio_hub.clone()),
            ..base
        }
    }

    /// Measure the host-side audio path the way a joined device sees it: how often the endpoint
    /// actually delivers, and how old a packet is by the time a session could send it.
    ///
    /// It drives a real `AudioHub` (the shipping capture backend, Opus encoder and fan-out). Its
    /// own hub, not `AppState`'s: audio needs no virtual display, and this must stay runnable on
    /// a host with no display driver installed.
    fn audio_probe(secs: u64) -> anyhow::Result<()> {
        use std::time::{Duration, Instant};

        use crate::streamer::audio::host_now_ns;
        use crate::streamer::telemetry::Histogram;

        let secs = if secs == 0 { 10 } else { secs };
        let hub = crate::streamer::audio::AudioHub::new();
        let mut sub = hub.subscribe()?;
        println!(
            "audio probe: {}Hz x{}ch, encoder lookahead {} samples ({:.2} ms); \
             sampling for {secs}s",
            sub.format.sample_rate,
            sub.format.channels,
            sub.lookahead_samples,
            sub.lookahead_samples as f64 * 1000.0 / sub.format.sample_rate.max(1) as f64,
        );

        // Consumer side: the gap between arrivals here, and each packet's age against its own
        // `capture_ns`. The capture thread records its halves in `AudioDiagnostics`; a
        // scheduling hop shows up as the difference.
        let arrival = Histogram::new();
        let age = Histogram::new();
        let mut packets = 0u64;
        let mut bytes = 0u64;
        let mut silent = 0u64;
        let mut discontinuities = 0u64;
        let mut seq_gaps = 0u64;
        let mut last_seq: Option<u32> = None;
        let mut last_arrival: Option<u64> = None;
        let mut size_max = 0usize;
        let mut skew_min_ns = i64::MAX;
        let mut skew_max_ns = i64::MIN;
        let mut skew_sum_ns: i128 = 0;
        let mut ahead_of_clock = 0u64;

        // bounded: a tier that delivers nothing is a result to report, and `blocking_recv` on a
        // silent capture would never return
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(|e| anyhow::anyhow!("probe runtime: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            let next = rt.block_on(async {
                tokio::time::timeout(Duration::from_millis(500), sub.rx.recv()).await
            });
            let Ok(next) = next else {
                continue; // 500 ms with no audio; keep waiting until the deadline
            };
            match next {
                Ok(pkt) => {
                    let now = host_now_ns();
                    if let Some(prev) = last_arrival {
                        arrival.record_span(prev, now);
                    }
                    last_arrival = Some(now);
                    age.record_span(pkt.capture_ns, now);
                    let skew = now as i64 - pkt.capture_ns as i64;
                    skew_min_ns = skew_min_ns.min(skew);
                    skew_max_ns = skew_max_ns.max(skew);
                    skew_sum_ns += skew as i128;
                    if skew < 0 {
                        ahead_of_clock += 1;
                    }
                    if let Some(prev) = last_seq {
                        if pkt.seq != prev.wrapping_add(1) {
                            seq_gaps += 1;
                        }
                    }
                    last_seq = Some(pkt.seq);
                    packets += 1;
                    bytes += pkt.data.len() as u64;
                    size_max = size_max.max(pkt.data.len());
                    if pkt.flags & crate::streamer::audio::FLAG_SILENT != 0 {
                        silent += 1;
                    }
                    if pkt.flags & crate::streamer::audio::FLAG_DISCONTINUITY != 0 {
                        discontinuities += 1;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    seq_gaps += n;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }

        let diagnostics = hub.diagnostics();
        hub.unsubscribe(sub.generation);

        let a = arrival.snapshot();
        let g = age.snapshot();
        println!("\n---- audio probe ({secs}s) ----");
        println!(
            "packets={packets} ({:.1}/s), payload avg={:.1}B max={size_max}B, \
             silent={silent}, discontinuity={discontinuities}, seq gaps={seq_gaps}",
            packets as f64 / secs as f64,
            if packets == 0 {
                0.0
            } else {
                bytes as f64 / packets as f64
            },
        );
        println!(
            "subscriber inter-arrival p50/p90/p99/max = {} ms",
            a.brief()
        );
        println!("capture -> subscriber   p50/p90/p99/max = {} ms", g.brief());
        if packets > 0 {
            println!(
                "capture_ns vs host clock: min={:.2} mean={:.2} max={:.2} ms; \
                 {ahead_of_clock}/{packets} packets stamped ahead of the clock",
                skew_min_ns as f64 / 1.0e6,
                (skew_sum_ns / packets as i128) as f64 / 1.0e6,
                skew_max_ns as f64 / 1.0e6,
            );
        }
        if let Some(d) = diagnostics {
            println!("{}", d.summary());
        }
        if packets == 0 {
            anyhow::bail!(
                "no audio packets in {secs}s: the endpoint delivered nothing, which is the \
                 silent-companion failure mode"
            );
        }
        Ok(())
    }

    /// The display controller the probe's `platform::setup` created, so every exit path can
    /// take its virtual displays away again.
    ///
    /// A display left attached poisons the *next* run: the following `probe --live` fails with
    /// "Failed to convert item to `GraphicsCaptureItem`".
    static PROBE_DISPLAY: std::sync::Mutex<Option<crate::streamer::session::SharedVirtualDisplay>> =
        std::sync::Mutex::new(None);

    /// Remove whatever the probe created. Idempotent, and safe to call from a signal handler or
    /// a panic hook: it takes the controller out, so a second call does nothing.
    fn cleanup_displays() {
        let display = PROBE_DISPLAY
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(display) = display {
            platform::remove_all_displays(&display);
        }
    }

    /// Arm every exit path: normal return, Ctrl+C, and a panic anywhere in the process.
    fn arm_display_cleanup(app: &tauri::AppHandle) {
        {
            use tauri::Manager;
            let state = app.state::<platform::AppState>();
            *PROBE_DISPLAY.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(state.virtual_display.clone());
        }
        // Windows: the cleanup runs inside the console handler itself. `ctrlc` returns from the
        // handler at once, and on a console close the system ends the process as it returns.
        #[cfg(windows)]
        {
            unsafe extern "system" fn probe_console_routine(_ctrl: u32) -> windows::core::BOOL {
                cleanup_displays();
                exit(130)
            }
            if !super::win_host::install_console_handler(probe_console_routine) {
                teprintln!("[probe] could not install the console control handler");
            }
        }
        #[cfg(not(windows))]
        let _ = ctrlc::set_handler(|| {
            cleanup_displays();
            #[cfg(target_os = "macos")]
            crate::macos_utils::audio::legacy::restore_on_exit();
            // 130 is the conventional "terminated by SIGINT", and the harness scripts read it
            exit(130);
        });
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            cleanup_displays();
            previous(info);
        }));
    }

    fn finish(result: anyhow::Result<()>) -> ! {
        cleanup_displays();
        // `exit()` skips destructors and a piped stdout is block-buffered: without this flush
        // the whole report can be lost
        let flush = || {
            use std::io::Write;
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
        };
        for (key, t) in crate::streamer::telemetry::all() {
            if t.frames_encoded.load(std::sync::atomic::Ordering::Relaxed) == 0 {
                continue;
            }
            println!("[{key}] {}", t.summary_line());
        }
        match result {
            Ok(()) => {
                flush();
                exit(0)
            }
            Err(e) => {
                eprintln!("probe failed: {e:?}");
                flush();
                exit(1)
            }
        }
    }

    pub fn run(app: &tauri::AppHandle) -> Outcome {
        let args: Vec<String> = super::user_args()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        if args.iter().any(|a| a == "-h" || a == "--help") || args.len() == 1 {
            print_probe_help();
            exit(0);
        }

        // a diagnostic tool: everything it logs should reach the terminal
        crate::logbus::set_verbose(true);
        let mode = parse_mode(&args);
        let base = Config::from_args();

        if let Some(path) = mode.capture {
            finish(Streamer::new(base).probe_capture(&path));
        }
        if let Some(path) = mode.dxgi {
            finish(Streamer::new(base).probe_dxgi(&path));
        }
        if let Some(path) = mode.encode {
            finish(Streamer::new(base).probe_encode(&path));
        }
        if mode.bitrate {
            finish(Streamer::new(base).probe_bitrate());
        }
        if mode.audio {
            let secs = base.probe_secs;
            #[cfg(target_os = "windows")]
            if mode.process_loopback {
                crate::windows_utils::audio::loopback::PREFER_PROCESS_LOOPBACK
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            finish(audio_probe(secs));
        }

        if mode.live.is_some() || mode.selftest {
            if !tauri::async_runtime::block_on(platform::setup(app.clone())) {
                eprintln!("error: could not initialize the virtual display driver.");
                eprintln!("Install it first (Administrator): ScreenExtend drivers install");
                eprintln!("Check the rest of the environment with: ScreenExtend doctor");
                exit(1);
            }
            arm_display_cleanup(app);
        }

        if let Some(path) = mode.live {
            finish(Streamer::new(base).probe_live(&path));
        }

        if mode.selftest {
            #[cfg(any(test, feature = "probe"))]
            {
                let mut cfg = live_config(app, base);
                cfg.port = 18080;
                cfg.https_port = 18443;
                let telemetry_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                crate::streamer::telemetry::spawn_summary_printer(std::sync::Arc::clone(
                    &telemetry_stop,
                ));
                let result = Streamer::new(cfg).whep_selftest();
                telemetry_stop.store(true, std::sync::atomic::Ordering::Relaxed);
                finish(result);
            }
            #[cfg(not(any(test, feature = "probe")))]
            {
                eprintln!(
                    "error: --whep-selftest is not in this build. It carries a TLS verifier that \n\
                     accepts any certificate, so it is compiled only with `--features probe`:\n\
                     \n    cargo run --features probe -- probe --whep-selftest\n"
                );
                exit(2);
            }
        }

        print_probe_help();
        exit(2)
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn route(_app: &tauri::AppHandle) -> Outcome {
    Outcome::LaunchGui
}

/// The `RELOAD` control verb's handler. There is no config replay on the Linux scaffold, so it
/// reports success and does nothing.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn reload_config_into_state(_app: &tauri::AppHandle) -> Result<(), String> {
    Ok(())
}

/// The `SESSION` control verb's read half, on a build with no `AppState` to read.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn live_session_info(_app: &tauri::AppHandle) -> crate::single_instance::SessionInfo {
    crate::single_instance::SessionInfo::default()
}

/// The `SESSION` control verb's write half, on a build with no `AppState` to write.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn apply_session_credentials(
    _app: &tauri::AppHandle,
    _session_id: &str,
    _otp: &str,
) -> Result<(), String> {
    Err("this build has no session state".to_string())
}

#[cfg(target_os = "macos")]
pub use desktop::forget_saved_device;
#[cfg(any(windows, target_os = "macos"))]
pub use desktop::{
    apply_session_credentials, live_session_info, reload_config_into_state, route, saved_stun_urls,
};

/// The saved STUN list, on a build with no desktop router. Nothing reads it there.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn saved_stun_urls(_app: &tauri::AppHandle) -> Option<Vec<String>> {
    None
}

/// What `status` and `doctor` print for the display driver.
///
/// A free function so the busy wording can be asserted without a running host: the shipped
/// driver does not enter that state on demand.
#[cfg(windows)]
pub fn driver_line(backend: crate::windows_utils::virtual_display::DisplayBackend) -> String {
    use crate::windows_utils::virtual_display::DisplayBackend;
    match backend {
        DisplayBackend::IddDriver => "installed and answering".to_string(),
        DisplayBackend::DriverNotInstalled => {
            "NOT INSTALLED: run `ScreenExtend drivers install` (Administrator)".to_string()
        }
        // Not a fault, and not worth an exit code: a host that is already running has the
        // driver. Never "not answering" here: that sends the reader to reinstall a healthy one.
        DisplayBackend::DriverBusy { holder: Some(pid) } => {
            format!("installed, in use by ScreenExtend (pid {pid})")
        }
        DisplayBackend::DriverBusy { holder: None } => {
            "installed, in use by another ScreenExtend process".to_string()
        }
        DisplayBackend::DriverNotResponding => "installed but not answering its pipe".to_string(),
    }
}

#[cfg(windows)]
#[cfg(test)]
mod test {
    use crate::windows_utils::virtual_display::DisplayBackend;

    /// The busy line has to name the process to close: "not answering" sends the reader to
    /// reinstall a driver that is fine.
    #[test]
    fn the_driver_line_distinguishes_busy_from_dead() {
        assert_eq!(
            super::driver_line(DisplayBackend::DriverBusy {
                holder: Some(71848)
            }),
            "installed, in use by ScreenExtend (pid 71848)"
        );
        assert_eq!(
            super::driver_line(DisplayBackend::DriverBusy { holder: None }),
            "installed, in use by another ScreenExtend process"
        );
        assert_eq!(
            super::driver_line(DisplayBackend::DriverNotResponding),
            "installed but not answering its pipe"
        );
        assert_eq!(
            super::driver_line(DisplayBackend::IddDriver),
            "installed and answering"
        );
    }
}

#[cfg(any(windows, target_os = "macos"))]
mod desktop {
    use super::*;

    use std::sync::Arc;

    use serde_json::Value;
    use tauri::{Listener, Manager};
    use tauri_plugin_cli::{CliExt, Matches};
    use tauri_plugin_store::{Store, StoreExt};

    #[cfg(target_os = "macos")]
    use tauri::path::BaseDirectory;

    use crate::single_instance;
    use crate::streamer::config::EncoderVendor;
    use crate::streamer::lock::LockExt;
    use crate::streamer::session::{
        DEFAULT_DISCONNECT_GRACE_SECS, DEFAULT_HTTPS_PORT, DEFAULT_HTTP_PORT, DEFAULT_VIDEO_QUALITY,
    };

    #[cfg(target_os = "windows")]
    use crate::windows_utils as platform;

    #[cfg(target_os = "macos")]
    use crate::macos_utils as platform;

    const CLOUD_SESSION_DOMAIN: &str = "session.screenextend.app";
    const CONFIG_STORE: &str = "config.json";

    fn arg_str(m: &Matches, key: &str) -> Option<String> {
        m.args
            .get(key)
            .and_then(|d| d.value.as_str().map(str::to_string))
    }

    fn arg_flag(m: &Matches, key: &str) -> bool {
        m.args
            .get(key)
            .map(|d| d.value.as_bool().unwrap_or(d.occurrences > 0))
            .unwrap_or(false)
    }

    fn arg_u16(m: &Matches, key: &str) -> Option<u16> {
        arg_str(m, key).and_then(|s| s.trim().parse::<u16>().ok())
    }

    fn wants_json(m: &Matches) -> bool {
        arg_flag(m, "json")
    }

    fn sub(m: &Matches) -> Option<(&str, &Matches)> {
        m.subcommand
            .as_deref()
            .map(|s| (s.name.as_str(), &s.matches))
    }

    type Cfg = Store<tauri::Wry>;

    fn open_store(app: &tauri::AppHandle) -> Arc<Cfg> {
        match app.store(crate::data_dir::config_store()) {
            Ok(store) => store,
            Err(e) => {
                eprintln!("error: cannot open config store: {e}");
                exit(1);
            }
        }
    }

    /// The saved `stunUrls` setting, for the per-OS `setup` command.
    ///
    /// `None` when the key is absent, which means "keep the built-in default"; `Some(vec![])`
    /// is the distinct, deliberate "no STUN at all".
    pub fn saved_stun_urls(app: &tauri::AppHandle) -> Option<Vec<String>> {
        let store = app.store(crate::data_dir::config_store()).ok()?;
        let raw = get_nested(&store, "stunUrls")?;
        let raw = raw.as_str()?.to_string();
        Some(crate::streamer::session::parse_stun_urls(&raw))
    }

    // The declared shape of config.json: the container half of `src/lib/config-schema.ts` only
    // (types, no ranges, no enums: the host clamps values itself, and a second copy would drift).
    // `scripts/test-config-editor.mjs` regex-parses the tables below out of this file and checks
    // them against `configJsonSchema`, so keep the `const NAME: &Shape = ...` /
    // `const NAME_FIELDS: &[(&str, &Shape)] = ...` form.

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Shape {
        Str,
        Int,
        Num,
        Bool,
        Object(&'static [(&'static str, &'static Shape)]),
        Array(&'static Shape),
    }

    const STR: &Shape = &Shape::Str;
    const INT: &Shape = &Shape::Int;
    const NUM: &Shape = &Shape::Num;
    const BOOL: &Shape = &Shape::Bool;

    const PLACEMENT_FIELDS: &[(&str, &Shape)] = &[("x", INT), ("y", INT)];
    const PLACEMENT: &Shape = &Shape::Object(PLACEMENT_FIELDS);

    const DEVICE_FIELDS: &[(&str, &Shape)] = &[
        ("ip", STR),
        ("token", STR),
        ("name", STR),
        ("scale", INT),
        ("orientation", STR),
        ("refreshRate", INT),
        ("videoScale", INT),
        ("videoQuality", INT),
        ("remoteControl", BOOL),
        ("pointerScope", STR),
        ("autoFrameRate", BOOL),
        ("adaptiveQuality", BOOL),
        ("nativeDpr", BOOL),
        ("autoOrientation", BOOL),
        ("systemAudio", BOOL),
        ("audioOutputDeviceId", STR),
        ("audioOutputDeviceLabel", STR),
        ("os", STR),
        ("screenSize", STR),
        ("dpr", NUM),
        ("maxDpr", NUM),
        ("placement", PLACEMENT),
    ];
    const DEVICE: &Shape = &Shape::Object(DEVICE_FIELDS);
    const DEVICES: &Shape = &Shape::Array(DEVICE);

    const KNOWN_DEVICE_FIELDS: &[(&str, &Shape)] = &[
        ("token", STR),
        ("ip", STR),
        ("name", STR),
        ("os", STR),
        ("screenSize", STR),
        ("lastSeen", INT),
        ("banned", BOOL),
    ];
    const KNOWN_DEVICE: &Shape = &Shape::Object(KNOWN_DEVICE_FIELDS);
    const KNOWN_DEVICES: &Shape = &Shape::Array(KNOWN_DEVICE);

    const SERVER_PORTS_FIELDS: &[(&str, &Shape)] = &[("http", INT), ("https", INT)];
    const SERVER_PORTS: &Shape = &Shape::Object(SERVER_PORTS_FIELDS);

    const HOSTED_NETWORK_FIELDS: &[(&str, &Shape)] = &[("name", STR), ("password", STR)];
    const HOSTED_NETWORK: &Shape = &Shape::Object(HOSTED_NETWORK_FIELDS);
    const PERMANENT_LINK_FIELDS: &[(&str, &Shape)] =
        &[("enabled", BOOL), ("sessionId", STR), ("otp", STR)];
    const PERMANENT_LINK: &Shape = &Shape::Object(PERMANENT_LINK_FIELDS);

    const TURN_CONFIG_FIELDS: &[(&str, &Shape)] =
        &[("urls", STR), ("username", STR), ("credential", STR)];
    const TURN_CONFIG: &Shape = &Shape::Object(TURN_CONFIG_FIELDS);

    const DONT_SHOW_AGAIN_FIELDS: &[(&str, &Shape)] = &[
        ("editDevice", BOOL),
        ("editNetwork", BOOL),
        ("compatibility", BOOL),
        ("configEditor", BOOL),
    ];
    const DONT_SHOW_AGAIN: &Shape = &Shape::Object(DONT_SHOW_AGAIN_FIELDS);

    const DRIVER_REPAIR_FIELDS: &[(&str, &Shape)] = &[
        ("boot", STR),
        ("install", INT),
        ("reinstall", INT),
        ("relaunch", INT),
    ];
    const DRIVER_REPAIR: &Shape = &Shape::Object(DRIVER_REPAIR_FIELDS);

    const CONFIG_FIELDS: &[(&str, &Shape)] = &[
        ("name", STR),
        ("theme", STR),
        ("devices", DEVICES),
        ("knownDevices", KNOWN_DEVICES),
        ("sessionPassword", STR),
        ("publicSessionsEnabled", BOOL),
        ("zoomFactor", NUM),
        ("disableGpuEncode", BOOL),
        ("disableLinkGovernor", BOOL),
        ("configVersion", INT),
        ("legacyVolumeKeyProxy", BOOL),
        ("walkthroughCompleted", BOOL),
        ("disconnectGraceSecs", INT),
        ("serverPorts", SERVER_PORTS),
        ("hostedNetworkCredentials", HOSTED_NETWORK),
        ("permanentLink", PERMANENT_LINK),
        ("turnConfig", TURN_CONFIG),
        ("stunUrls", STR),
        ("dontShowAgain", DONT_SHOW_AGAIN),
        ("driverRepair", DRIVER_REPAIR),
    ];
    const CONFIG: &Shape = &Shape::Object(CONFIG_FIELDS);

    fn config_shape() -> &'static Shape {
        CONFIG
    }

    impl Shape {
        fn field(&'static self, name: &str) -> Option<&'static Shape> {
            match self {
                Shape::Object(fields) => fields
                    .iter()
                    .find(|(field, _)| *field == name)
                    .map(|(_, shape)| *shape),
                _ => None,
            }
        }

        fn accepts(&self, value: &Value) -> bool {
            match self {
                Shape::Str => value.is_string(),
                // a whole-number float is still an integer to every reader here: JSON does not
                // distinguish them, but `serde_json` parses `30` and `30.0` differently
                Shape::Int => value.as_f64().is_some_and(|n| n.fract() == 0.0),
                Shape::Num => value.is_number(),
                Shape::Bool => value.is_boolean(),
                Shape::Object(_) => value.is_object(),
                Shape::Array(_) => value.is_array(),
            }
        }

        fn article(&self) -> &'static str {
            match self {
                Shape::Str => "a string",
                Shape::Int => "a whole number",
                Shape::Num => "a number",
                Shape::Bool => "true or false",
                Shape::Object(_) => "an object",
                Shape::Array(_) => "an array",
            }
        }

        /// Every place `value` disagrees with this shape, as one `[migrate]`-style sentence per
        /// problem.
        fn faults(&'static self, value: &Value, label: &str, out: &mut Vec<String>) {
            if !self.accepts(value) {
                out.push(format!(
                    "{label} is not {} ({}); ignoring it",
                    self.article(),
                    describe(value)
                ));
                return;
            }
            match self {
                Shape::Array(item) => {
                    if let Value::Array(items) = value {
                        for (i, entry) in items.iter().enumerate() {
                            item.faults(entry, &format!("{label}[{i}]"), out);
                        }
                    }
                }
                Shape::Object(fields) => {
                    if let Value::Object(map) = value {
                        for (name, shape) in fields.iter() {
                            if let Some(child) = map.get(*name) {
                                shape.faults(child, &format!("{label}.{name}"), out);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// What a JSON value *is*, in the words the `[migrate]` lines use on both sides.
    fn describe(value: &Value) -> String {
        match value {
            Value::Null => "null".to_string(),
            Value::Bool(_) => "a boolean".to_string(),
            Value::Number(_) => "a number".to_string(),
            Value::String(_) => "a string".to_string(),
            Value::Array(items) => format!("an array of {}", items.len()),
            Value::Object(map) => format!(
                "an object with {} key{}",
                map.len(),
                if map.len() == 1 { "" } else { "s" }
            ),
        }
    }

    /// Walk a dotted path through a snapshot of the store.
    ///
    /// A numeric segment indexes an array (`Value::get("0")` on an array is `None`), as the
    /// write half does. Anything whose container type does not match the path is simply not
    /// there: no error, no panic.
    fn dig(saved: &Saved, key: &str) -> Option<Value> {
        let mut parts = key.split('.');
        let head = parts.next()?;
        let mut cur = saved.get(head)?.clone();
        for part in parts {
            cur = match (&cur, part.parse::<usize>()) {
                (Value::Array(items), Ok(index)) => items.get(index)?.clone(),
                _ => cur.get(part)?.clone(),
            };
        }
        Some(cur)
    }

    fn get_nested(store: &Cfg, key: &str) -> Option<Value> {
        let head = key.split('.').next()?;
        let mut one = Saved::new();
        one.insert(head.to_string(), store.get(head)?);
        dig(&one, key)
    }

    /// Write one dotted key, or refuse and change nothing.
    ///
    /// `config.json` has three writers (the desktop UI, this CLI and whichever app version last
    /// ran). A write that changes a key's **container type** is the one edit no reader can absorb:
    /// `devices` as `{"0": {...}}` is not iterable, and the app does not start.
    ///
    /// So a numeric segment under an array is an index, a segment that would change a
    /// container's type is refused, and the value itself has to match the type the schema
    /// declares.
    fn set_nested(store: &Cfg, key: &str, value: Value) -> Result<(), String> {
        let parts: Vec<&str> = key.split('.').collect();
        if parts.iter().any(|p| p.is_empty()) {
            return Err(format!("`{key}` has an empty path segment"));
        }
        let head = parts[0];
        let version = store.get("configVersion");
        let (root, stamp) = plan_set_migrated(store.get(head), version.as_ref(), &parts, value)?;
        store.set(head, root);
        if let Some(v) = stamp {
            store.set("configVersion", Value::from(v));
        }
        Ok(())
    }

    /// [`plan_set`] for a store that may predate `configVersion`. A write under `devices` there
    /// lands on the rows as the desktop UI would read them (`migrated_device_rows`) and stamps the
    /// version, or the next reader would migrate the value just written (a deliberate 15) away.
    /// Returns the new value for `path[0]` and the version to store, if any.
    fn plan_set_migrated(
        existing: Option<Value>,
        version: Option<&Value>,
        path: &[&str],
        value: Value,
    ) -> Result<(Value, Option<u64>), String> {
        if path[0] != "devices" || version_is_current(version) {
            return Ok((plan_set(existing, path, value)?, None));
        }
        let existing = match existing {
            Some(Value::Array(rows)) => Some(Value::Array(migrated_device_rows(None, &rows))),
            // the wrong container is `plan_set`'s to refuse
            other => other,
        };
        Ok((
            plan_set(existing, path, value)?,
            Some(version_to_write(version)),
        ))
    }

    /// The pure half of [`set_nested`]: given whatever the store currently holds for `path[0]`,
    /// produce what it should hold afterwards, or say why the write is refused.
    fn plan_set(existing: Option<Value>, path: &[&str], value: Value) -> Result<Value, String> {
        let head = path[0];
        place(
            existing,
            config_shape().field(head),
            &path[1..],
            head.to_string(),
            value,
        )
    }

    fn place(
        node: Option<Value>,
        shape: Option<&'static Shape>,
        rest: &[&str],
        label: String,
        value: Value,
    ) -> Result<Value, String> {
        let Some((segment, tail)) = rest.split_first() else {
            if let Some(shape) = shape {
                if !shape.accepts(&value) {
                    return Err(format!(
                        "{label} is {}; refusing to write {}",
                        shape.article(),
                        describe(&value)
                    ));
                }
            }
            return Ok(value);
        };

        match shape {
            Some(Shape::Array(item)) => {
                let mut items = match node {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(items)) => items,
                    Some(other) => {
                        return Err(format!(
                            "{label} is an array, but the config holds {} there; refusing to \
                             change its type. Clear it first with `ScreenExtend config set \
                             {label} []`.",
                            describe(&other)
                        ))
                    }
                };
                let Ok(index) = segment.parse::<usize>() else {
                    return Err(format!(
                        "{label} is an array, so `{segment}` is not a key in it: the next part \
                         of the path has to be a row number (0 … {}).",
                        items.len()
                    ));
                };
                if index > items.len() {
                    return Err(format!(
                        "{label}[{index}] is past the end of {label}, which holds {} row(s); the \
                         next free row is {}. An array with a hole in it is not valid JSON \
                         config.",
                        items.len(),
                        items.len()
                    ));
                }
                let current = items.get(index).cloned();
                let child = place(
                    current,
                    Some(item),
                    tail,
                    format!("{label}[{index}]"),
                    value,
                )?;
                if index == items.len() {
                    items.push(child);
                } else {
                    items[index] = child;
                }
                Ok(Value::Array(items))
            }
            Some(Shape::Object(fields)) => {
                let mut map = match node {
                    None | Some(Value::Null) => serde_json::Map::new(),
                    Some(Value::Object(map)) => map,
                    Some(other) => {
                        return Err(format!(
                            "{label} is an object, but the config holds {} there; refusing to \
                             change its type.",
                            describe(&other)
                        ))
                    }
                };
                let child_shape = fields
                    .iter()
                    .find(|(name, _)| name == segment)
                    .map(|(_, shape)| *shape);
                let child = place(
                    map.get(*segment).cloned(),
                    child_shape,
                    tail,
                    format!("{label}.{segment}"),
                    value,
                )?;
                map.insert((*segment).to_string(), child);
                Ok(Value::Object(map))
            }
            Some(scalar) => Err(format!(
                "{label} is {}, so `{label}.{segment}` names nothing.",
                scalar.article()
            )),
            // a key the table does not describe is inert (`readStore` drops anything not in
            // `defaultConfig`), so the write is allowed, but it still must not turn an array
            // into an object underneath itself
            None => match node {
                Some(Value::Array(mut items)) => {
                    let Ok(index) = segment.parse::<usize>() else {
                        return Err(format!(
                            "{label} holds an array, so `{segment}` is not a key in it."
                        ));
                    };
                    if index > items.len() {
                        return Err(format!(
                            "{label}[{index}] is past the end of {label}, which holds {} row(s).",
                            items.len()
                        ));
                    }
                    let current = items.get(index).cloned();
                    let child = place(current, None, tail, format!("{label}[{index}]"), value)?;
                    if index == items.len() {
                        items.push(child);
                    } else {
                        items[index] = child;
                    }
                    Ok(Value::Array(items))
                }
                Some(Value::Object(mut map)) => {
                    let child = place(
                        map.get(*segment).cloned(),
                        None,
                        tail,
                        format!("{label}.{segment}"),
                        value,
                    )?;
                    map.insert((*segment).to_string(), child);
                    Ok(Value::Object(map))
                }
                None | Some(Value::Null) => {
                    let mut map = serde_json::Map::new();
                    let child = place(None, None, tail, format!("{label}.{segment}"), value)?;
                    map.insert((*segment).to_string(), child);
                    Ok(Value::Object(map))
                }
                Some(other) => Err(format!(
                    "{label} holds {}, so `{label}.{segment}` names nothing.",
                    describe(&other)
                )),
            },
        }
    }

    fn cfg_str(store: &Cfg, key: &str) -> Option<String> {
        get_nested(store, key).and_then(|v| v.as_str().map(str::to_string))
    }

    fn cfg_u64(store: &Cfg, key: &str) -> Option<u64> {
        get_nested(store, key).and_then(|v| v.as_u64())
    }

    fn cfg_bool(store: &Cfg, key: &str) -> Option<bool> {
        get_nested(store, key).and_then(|v| v.as_bool())
    }

    /// Is a host process up?
    ///
    /// The control socket is asked first, because the lock test is destructive: taking the
    /// exclusive lock and dropping it races a starting GUI, which is not holding it between
    /// `acquire_lock` and `std::mem::forget`, and winning it there makes the real instance
    /// believe it is the second one. The lock is the fallback when no control file answers.
    fn host_running(app: &tauri::AppHandle) -> bool {
        let Ok(dir) = crate::data_dir::local_data_dir(app) else {
            return false;
        };
        let ctrl_path = dir.join(single_instance::CTRL_FILE);
        if let Some(reply) =
            single_instance::query_running_instance(&ctrl_path, single_instance::Command::Ping)
        {
            if single_instance::is_ok_reply(&reply) {
                return true;
            }
        }
        match single_instance::acquire_lock(&dir.join(single_instance::LOCK_FILE)) {
            single_instance::LockOutcome::Acquired(file) => {
                drop(file);
                false
            }
            single_instance::LockOutcome::HeldByOther => true,
            single_instance::LockOutcome::Unavailable(e) => {
                eprintln!("warning: could not test the single-instance lock: {e}");
                false
            }
        }
    }

    /// The `SESSION` control verb's read half, run **inside** the host process.
    ///
    /// A session id lives only in memory (a per-run credential, never written to `config.json`),
    /// so this is the only place another process can learn it. An empty `session_id` is the
    /// honest answer while a host is still starting.
    pub fn live_session_info(app: &tauri::AppHandle) -> single_instance::SessionInfo {
        let Some(state) = app.try_state::<platform::AppState>() else {
            return single_instance::SessionInfo::default();
        };
        let (cloud_state, cloud_detail) = state.cloud_status.lock_recover().clone();
        let session_id = state.session_auth.session_id.lock_recover().clone();
        let otp = state.session_auth.otp.lock_recover().clone();
        // "public sessions" for a *running* host means it holds a relay client: the persisted
        // `publicSessionsEnabled` is only the intent, and `serve --no-cloud` overrides it
        let public_sessions = state.cloud.lock_recover().is_some();
        single_instance::SessionInfo {
            session_id,
            otp,
            public_sessions,
            cloud_state,
            cloud_detail,
        }
    }

    /// The `SESSION` control verb's write half, run **inside** the host process.
    ///
    /// Three things have to happen together: `SessionAuth` accepts the new pair, the relay is
    /// re-registered under the new id (a client joining the cloud URL for an unregistered id
    /// gets `503 host offline`), and the desktop UI follows, because it mirrors both values and
    /// pushes its own copy back through `set_session_credentials` whenever either changes.
    pub fn apply_session_credentials(
        app: &tauri::AppHandle,
        session_id: &str,
        otp: &str,
    ) -> Result<(), String> {
        use tauri_specta::Event;

        if app.try_state::<platform::AppState>().is_none() {
            return Err("the host is still starting and has no session state yet".to_string());
        }
        platform::set_session_credentials(app.state(), session_id.to_string(), otp.to_string());

        // only when this host already holds a relay client: on a host started with `--no-cloud`
        // or with public sessions off, registering here would publish a session nobody asked for
        let public = app
            .state::<platform::AppState>()
            .cloud
            .lock_recover()
            .is_some();
        if public {
            platform::register_cloud_session(app.clone(), app.state(), session_id.to_string());
        }

        let payload = crate::SessionIdChange {
            session_id: session_id.to_string(),
            otp: otp.to_string(),
        };
        if let Err(e) = payload.emit(app) {
            teprintln!("[session] failed to emit the session id change event: {e:?}");
        }
        tprintln!("[session] credentials replaced from the CLI (public session: {public})");
        Ok(())
    }

    /// What the running host says it is serving, asked over the control socket from *another*
    /// process. `None` when no host is up, when it is too old to know the verb (it closes the
    /// connection saying nothing), or when it is up but has not minted credentials yet.
    fn live_session(app: &tauri::AppHandle) -> Option<single_instance::SessionInfo> {
        let dir = crate::data_dir::local_data_dir(app).ok()?;
        let reply = single_instance::query_running_instance(
            &dir.join(single_instance::CTRL_FILE),
            single_instance::Command::Session,
        )?;
        let value = serde_json::from_str::<Value>(reply.trim()).ok()?;
        let info = single_instance::SessionInfo::from_json(&value)?;
        if info.session_id.is_empty() {
            return None;
        }
        Some(info)
    }

    /// Where the session id a command is about to print came from.
    ///
    /// `Generated` must never be reached while a host is running: every URL and QR built on a
    /// minted id is for a session that does not exist, and the failure only shows up on the
    /// client, as `503 host offline` from the relay.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum IdSource {
        Flag,
        Host,
        Generated,
    }

    impl IdSource {
        fn as_str(self) -> &'static str {
            match self {
                IdSource::Flag => "flag",
                IdSource::Host => "host",
                IdSource::Generated => "generated",
            }
        }
    }

    /// The running host wins over a mint, and an explicit `--session-id` wins over both.
    fn resolve_session_id(
        flag: Option<String>,
        live: Option<String>,
        mint: impl FnOnce() -> String,
    ) -> (String, IdSource) {
        match (flag, live) {
            (Some(id), _) => (id, IdSource::Flag),
            (None, Some(id)) => (id, IdSource::Host),
            (None, None) => (mint(), IdSource::Generated),
        }
    }

    /// How long `session new` waits for the relay to answer a re-registration (a round trip over
    /// the public internet): the printed "Anywhere (Internet)" URL is only good once the relay
    /// has the id. A timeout prints "still connecting", never an unregistered URL as ready.
    const CLOUD_SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
    const CLOUD_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

    /// Poll the host until its relay leaves `connecting`, or the deadline passes.
    fn wait_for_cloud(app: &tauri::AppHandle) -> Option<single_instance::SessionInfo> {
        let deadline = std::time::Instant::now() + CLOUD_SETTLE_TIMEOUT;
        loop {
            let info = live_session(app)?;
            let settled = info.cloud_state != "connecting" && !info.cloud_state.is_empty();
            if !info.public_sessions || settled || std::time::Instant::now() >= deadline {
                return Some(info);
            }
            std::thread::sleep(CLOUD_POLL_INTERVAL);
        }
    }

    /// Hand new credentials to the running host, then read back what it is serving.
    ///
    /// The desktop UI mirrors the session id and the OTP in React state and pushes its own copy
    /// back through `set_session_credentials` whenever either changes, so a set that returned
    /// `OK` can still be overwritten a moment later by a host that did not follow the change.
    fn push_session_credentials(
        app: &tauri::AppHandle,
        session_id: &str,
        otp: &str,
    ) -> Result<single_instance::SessionInfo, String> {
        let dir = crate::data_dir::local_data_dir(app)
            .map_err(|e| format!("could not resolve the app data directory: {e}"))?;
        let reply = single_instance::query_running_instance(
            &dir.join(single_instance::CTRL_FILE),
            single_instance::Command::SetSession {
                session_id: session_id.to_string(),
                otp: otp.to_string(),
            },
        )
        .ok_or_else(|| "the running host did not answer its control socket".to_string())?;
        let reply = reply.trim();
        if let Some(detail) = reply.strip_prefix("ERR ") {
            return Err(detail.to_string());
        }
        if !single_instance::is_ok_reply(reply) {
            return Err(format!(
                "the running host answered {reply:?}: an older build that does not know the \
                 SESSION verb. Quit it and start the host from this build."
            ));
        }
        let info = wait_for_cloud(app).ok_or_else(|| {
            "the host stopped answering while the session was applied".to_string()
        })?;
        if info.session_id != session_id || info.otp != otp {
            return Err(format!(
                "the host is serving session {}: something replaced the credentials as they \
                 were applied",
                info.session_id
            ));
        }
        Ok(info)
    }

    /// One line about the relay, for `session new`'s human output.
    fn describe_cloud(info: &single_instance::SessionInfo) -> String {
        match info.cloud_state.as_str() {
            "registered" if !info.cloud_detail.is_empty() => info.cloud_detail.clone(),
            "registered" => "registered".to_string(),
            "connecting" => {
                "still connecting, the \"Anywhere (Internet)\" URL is not live yet".to_string()
            }
            "" => "not registered".to_string(),
            other if info.cloud_detail.is_empty() => other.to_string(),
            other => format!("{other} · {}", info.cloud_detail),
        }
    }

    /// What `status` and `doctor` report about the drivers this host depends on.
    ///
    /// Read-only and unelevated on both platforms: Windows probes the display driver's named
    /// pipe and asks `certutil` whether the signing certificate is still trusted, macOS reads
    /// the legacy audio driver's health and whether the installer package is in the bundle.
    struct DriverState {
        rows: Vec<(&'static str, String)>,
        json: Value,
    }

    #[cfg(windows)]
    fn windows_certificate_trusted() -> Option<bool> {
        platform::admin_repair::cert_in_store("root")
    }

    fn driver_state(_app: &tauri::AppHandle) -> DriverState {
        #[cfg(windows)]
        {
            let backend = platform::virtual_display::probe_display_backend();
            let display = super::driver_line(backend);
            let cert = windows_certificate_trusted();
            let cert_text = match cert {
                Some(true) => "trusted in the machine root store".to_string(),
                Some(false) => {
                    "NOT in the root store: the driver will fail to load after a reboot".to_string()
                }
                None => "could not query (certutil unavailable)".to_string(),
            };
            // the leak gate: read unelevated, so `doctor` can always report it
            let health = platform::driver_health::read_health();
            let health_text = if health.needs_restart {
                format!(
                    "{}. Run `ScreenExtend drivers restart` as Administrator with no host running",
                    health.detail
                )
            } else {
                health.detail.clone()
            };
            let mut rows = vec![
                ("Virtual display driver", display),
                ("Signing certificate", cert_text),
                ("Driver host memory", health_text),
            ];
            let mut json = serde_json::json!({
                "virtualDisplay": backend.as_str(),
                "virtualDisplayHolderPid": backend.holder(),
                "displayDriverHealth": health,
                "signingCertificate": match cert {
                    Some(true) => "trusted",
                    Some(false) => "absent",
                    None => "unknown",
                },
            });
            // only a driver that answers on its versioned pipe adds anything here
            if let Some(protocol) = platform::virtual_display::driver_protocol_report() {
                rows.push((
                    "Driver protocol",
                    format!(
                        "v{} (driver {} build {}): {}",
                        protocol["protocol"],
                        protocol["driver"].as_str().unwrap_or("?"),
                        protocol["build"].as_str().unwrap_or("?"),
                        protocol["capabilities"]
                            .as_array()
                            .map(|c| c
                                .iter()
                                .filter_map(|v| v.as_str())
                                .collect::<Vec<_>>()
                                .join(", "))
                            .unwrap_or_default()
                    ),
                ));
                json["driverProtocol"] = protocol;
            }
            DriverState { rows, json }
        }
        #[cfg(target_os = "macos")]
        {
            let status = platform::audio_driver_status();
            let audio = match status.as_str() {
                "ready" => "installed and healthy".to_string(),
                "needs_install" => "not installed: System Audio on 10.15-12.x needs it".to_string(),
                "installed_but_unhealthy" => {
                    "installed but not answering; reinstall it".to_string()
                }
                other => other.to_string(),
            };
            // a build whose bundle is missing the package can only ever fail the install: say
            // so here, not through a generic error
            let pkg = _app
                .path()
                .resolve("resources/ScreenExtendAudio.pkg", BaseDirectory::Resource)
                .ok();
            let pkg_present = pkg.as_deref().is_some_and(|p| p.exists());
            let pkg_text = match (&pkg, pkg_present) {
                (Some(p), true) => format!("bundled ({})", p.display()),
                (Some(p), false) => {
                    format!("MISSING from this build ({})", p.display())
                }
                (None, _) => "could not resolve the bundle resource path".to_string(),
            };
            DriverState {
                rows: vec![
                    ("System audio driver", audio),
                    ("Audio installer package", pkg_text),
                ],
                json: serde_json::json!({
                    "systemAudio": status,
                    "installerPackageBundled": pkg_present,
                }),
            }
        }
    }

    fn cloud_url(session_id: &str) -> String {
        format!("https://{CLOUD_SESSION_DOMAIN}/?id={session_id}")
    }

    fn lan_entries(
        adapters: &[platform::networking::NetworkInfo],
        port: u16,
        session_id: &str,
    ) -> Vec<(String, String)> {
        adapters
            .iter()
            .filter_map(|adapter| {
                let ipv4 = adapter.ip_addresses.iter().find(|ip| is_ipv4(ip))?;
                Some((
                    adapter.network_name.clone(),
                    format!("http://{ipv4}:{port}/?id={session_id}"),
                ))
            })
            .collect()
    }

    fn render_qr(url: &str) {
        if let Err(e) = qr2term::print_qr(url) {
            eprintln!("(could not render QR: {e:?})");
        }
    }

    fn print_join(title: &str, url: &str, qr: bool) {
        println!("\n{title}\n  {url}");
        if qr {
            render_qr(url);
        }
    }

    pub fn route(app: &tauri::AppHandle) -> Outcome {
        let matches = match app.cli().matches() {
            Ok(m) => m,
            Err(e) => {
                if user_args().is_empty() || launched_without_terminal() {
                    return Outcome::LaunchGui;
                }
                eprintln!("error: {e}");
                eprintln!("Run `ScreenExtend --help` for usage.");
                exit(2);
            }
        };

        // `serve --help` reaches the plugin, because `fast_path` only claims help/version as
        // the *first* token. clap reports it as a match with no subcommand and a
        // `help`/`version` arg, which would otherwise fall through to `LaunchGui`.
        if let Some(text) = matches.args.get("help").and_then(|d| d.value.as_str()) {
            println!("{text}");
            exit(0);
        }
        if matches.args.contains_key("version") {
            print_version();
            exit(0);
        }

        let Some((name, m)) = sub(&matches) else {
            return Outcome::LaunchGui;
        };

        match name {
            "serve" => run_serve(app, m),
            "status" => run_status(app, m),
            "qr" => run_qr(app, m),
            "session" => run_session(app, m),
            "devices" => run_devices(app, m),
            "network" => run_network(app, m),
            "config" => run_config(app, m),
            "turn" => run_turn(app, m),
            "stun" => run_stun(app, m),
            "account" => run_account(app, m),
            "autostart" => run_autostart(app, m),
            "drivers" => run_drivers(app, m),
            "repair" => run_repair(app, m),
            "doctor" => run_doctor(app, m),
            "logs" => run_logs(app, m),
            "update" => run_update(app, m),
            "stop" => run_stop(app),
            "display-settings" => run_display_settings(),
            "installdrivers" | "removedrivers" | "hostednetwork" => Outcome::LaunchGui,
            other => {
                eprintln!("error: unknown subcommand `{other}`");
                eprintln!("Run `ScreenExtend --help` for usage.");
                exit(2);
            }
        }
    }

    fn run_serve(app: &tauri::AppHandle, m: &Matches) -> ! {
        crate::logbus::set_verbose(arg_flag(m, "verbose"));

        let lock_dir = match crate::data_dir::local_data_dir(app) {
            Ok(dir) => dir,
            Err(e) => {
                eprintln!("error: {e}");
                exit(1);
            }
        };
        let _ = std::fs::create_dir_all(&lock_dir);
        // same as the desktop branch: a headless host must leave its exit reason behind, and
        // the reason the *last* one left belongs in this one's log
        crate::exit_reason::set_dir(lock_dir.clone());
        crate::exit_reason::report_previous(&lock_dir);
        let lock_path = lock_dir.join(single_instance::LOCK_FILE);
        match single_instance::acquire_lock(&lock_path) {
            single_instance::LockOutcome::Acquired(file) => std::mem::forget(file), // process lifetime
            single_instance::LockOutcome::HeldByOther => {
                eprintln!(
                    "ScreenExtend is already running. Quit it first, or run `ScreenExtend stop`."
                );
                exit(1);
            }
            single_instance::LockOutcome::Unavailable(e) => {
                eprintln!(
                    "error: could not take the single-instance lock at {}: {e}",
                    lock_path.display()
                );
                exit(1);
            }
        }

        // Windows: from here on, a Ctrl+C, a closed console, a logoff or a shutdown each reach
        // the teardown at the end of this function. Installed before any server accepts a join.
        #[cfg(windows)]
        {
            if !win_host::install_serve_console_handler() {
                teprintln!("[serve] could not install the console control handler");
            }
            win_host::spawn_session_end_watcher();
            win_host::mark_headless();
        }

        println!("Starting the ScreenExtend host…");
        let ready = tauri::async_runtime::block_on(platform::setup(app.clone()));
        if !ready {
            eprintln!("error: could not initialize the virtual display driver.");
            eprintln!("Install it first (Administrator): ScreenExtend drivers install");
            exit(1);
        }
        let state = app.state::<platform::AppState>();
        crate::streamer::input::prime();
        platform::permissions::prime();
        // The one first Screen Recording request: nothing else in a headless host asks, and
        // without it the app never appears in the Screen Recording list. `prompt_gate` enforces
        // "once". Off the main thread because the macOS dialog blocks the caller.
        #[cfg(target_os = "macos")]
        {
            platform::permissions::remember_marker_dir(app);
            std::thread::spawn(|| {
                platform::permissions::prompt_gate(
                    platform::permissions::KEY_SCREEN_RECORDING,
                    false,
                )
            });
        }

        let store = app.store(crate::data_dir::config_store()).ok();
        let http = arg_u16(m, "http-port")
            .or_else(|| {
                store
                    .as_deref()
                    .and_then(|s| cfg_u64(s, "serverPorts.http"))
                    .map(|n| n as u16)
            })
            .unwrap_or(DEFAULT_HTTP_PORT);
        let https = arg_u16(m, "https-port")
            .or_else(|| {
                store
                    .as_deref()
                    .and_then(|s| cfg_u64(s, "serverPorts.https"))
                    .map(|n| n as u16)
            })
            .unwrap_or(DEFAULT_HTTPS_PORT);
        state.server_ports.set(http, https);

        let software = arg_flag(m, "software-encode")
            || store
                .as_deref()
                .and_then(|s| cfg_bool(s, "disableGpuEncode"))
                .unwrap_or(false);
        if software {
            state
                .disable_gpu_encode
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }

        // `--encoder` picks the vendor the pipelines try first. `--software-encode` and the
        // persisted `disableGpuEncode` still win, because that toggle is also what the desktop
        // UI sets. `tauri-plugin-cli` has already validated the value against `possibleValues`.
        if let Some(vendor) = arg_str(m, "encoder").and_then(|v| EncoderVendor::parse(&v)) {
            *state.encoder_vendor.lock_recover() = vendor;
            if software && vendor != EncoderVendor::Software {
                eprintln!(
                    "note: --encoder {vendor:?} is overridden by software encoding \
                     (--software-encode, or the saved disableGpuEncode setting)"
                );
            } else {
                println!("Encoder: {}", vendor.as_str());
            }
        }

        if let Some(store) = store.as_deref() {
            apply_saved_config(app, store);
        }
        // logged so a hang in the replay above does not sit between two silent steps
        tprintln!("[serve] saved configuration applied");
        crate::system_awake::hold();

        let session_id = match read_credential(m, "session-id", "SCREENEXTEND_SESSION_ID", None) {
            Ok(Some(id)) => id,
            Ok(None) => generate_session_id(),
            Err(e) => {
                eprintln!("error: {e}");
                exit(2);
            }
        };
        let otp = match read_credential(m, "otp", "SCREENEXTEND_OTP", Some("otp-file")) {
            Ok(Some(code)) => code,
            Ok(None) => generate_otp(),
            Err(e) => {
                eprintln!("error: {e}");
                exit(2);
            }
        };
        platform::set_session_credentials(app.state(), session_id.clone(), otp.clone());

        // Before the adapter servers start: a script that sees `/health` answer must also find
        // the control server, or it stops the host by PID and skips the BYE and display removal.
        // Not earlier: the RELOAD/STATS/SESSION verbs need `AppState`.
        let (tx, rx) = std::sync::mpsc::channel();
        #[cfg(windows)]
        win_host::SERVE_STOP.arm(tx.clone());
        let ctrl_path = lock_dir.join(single_instance::CTRL_FILE);
        let quit_tx = std::sync::Mutex::new(tx.clone());
        if let Err(e) = single_instance::start_control_server(
            app.clone(),
            ctrl_path.clone(),
            |_| {},
            move |_app: &tauri::AppHandle| {
                if let Ok(tx) = quit_tx.lock() {
                    let _ = tx.send(());
                }
            },
            reload_config_into_state,
        ) {
            eprintln!(
                "warning: control server unavailable, `ScreenExtend stop` will not work: {e}"
            );
        }

        platform::networking::watch_for_network_changes(app.clone());

        let cloud = !arg_flag(m, "no-cloud")
            && store
                .as_deref()
                .and_then(|s| cfg_bool(s, "publicSessionsEnabled"))
                .unwrap_or(true);
        if cloud {
            platform::register_cloud_session(app.clone(), app.state(), session_id.clone());
        }

        install_device_listeners(app);

        // Windows, `-v`: from here on a thread of its own echoes each log line, so the capture,
        // encode, audio and transport threads pay a queue push, not a console write (which
        // blocks while a console selection is active). The teardown below flushes the queue.
        #[cfg(windows)]
        if arg_flag(m, "verbose") && crate::windows_utils::streamer::tune::on("logbus_async_echo") {
            crate::logbus::enable_async_echo();
        }

        // Windows: `println!` panics on a closed stdout (`serve | Select-Object -First 3`), and
        // here that would end the host with joins already being accepted: no BYE, no display
        // removal, no breadcrumb. The banner is the one thing lost.
        #[cfg(windows)]
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            print_serve_banner(http, https, &session_id, &otp, cloud, !arg_flag(m, "no-qr"));
        }))
        .is_err()
        {
            teprintln!("[serve] stdout is closed; the join banner was not printed");
        }
        #[cfg(not(windows))]
        print_serve_banner(http, https, &session_id, &otp, cloud, !arg_flag(m, "no-qr"));

        // verbose only: one logbus line per active session every 5 s, so it stays off unless
        // somebody is watching
        let telemetry_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        if arg_flag(m, "verbose") {
            crate::streamer::telemetry::spawn_summary_printer(Arc::clone(&telemetry_stop));
        }

        #[cfg(windows)]
        let _ = writeln!(
            std::io::stdout(),
            "\nHost is running. Press Ctrl+C to stop."
        );
        #[cfg(not(windows))]
        println!("\nHost is running. Press Ctrl+C to stop.");
        let _ = std::io::stdout().flush();

        #[cfg(not(windows))]
        let _ = ctrlc::set_handler(move || {
            let _ = tx.send(());
        });
        // opt-in and unproven; see `main_pump_enabled`
        #[cfg(target_os = "macos")]
        if platform::virtual_display::main_pump_enabled() {
            while matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)) {
                platform::virtual_display::pump_main_run_loop(0.25);
            }
        } else {
            let _ = rx.recv();
        }
        #[cfg(windows)]
        win_host::wait_for_stop(&rx);
        #[cfg(not(any(windows, target_os = "macos")))]
        let _ = rx.recv();

        // the first reason recorded wins, so on Windows this names what actually stopped the
        // host and the "Ctrl+C" record below is a no-op
        #[cfg(windows)]
        crate::exit_reason::record(
            win_host::SERVE_STOP
                .reason()
                .unwrap_or("serve: `ScreenExtend stop` (the control server's QUIT)"),
        );
        crate::logbus::echo_stdout("\nStopping…");
        crate::exit_reason::record("serve: Ctrl+C");
        telemetry_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        single_instance::clear_control_file(&ctrl_path);
        crate::streamer::session::broadcast_bye(
            &state.sessions,
            crate::streamer::session::ByeReason::HostExit,
            crate::BYE_FLUSH_TIMEOUT,
        );
        platform::remove_all_displays(&state.virtual_display);
        crate::system_awake::release();
        // exit(0) skips the legacy capture's own restore, which would leave the Mac silent
        #[cfg(target_os = "macos")]
        crate::macos_utils::audio::legacy::restore_on_exit();
        #[cfg(windows)]
        crate::logbus::flush_async_echo(std::time::Duration::from_millis(500));
        exit(0);
    }

    /// Read a join credential without requiring it on the command line.
    ///
    /// Precedence: the flag, then the `--*-file` path if one is declared for this credential,
    /// then the environment variable, which only a developer build reads ([`crate::envcfg`]).
    /// `-` as the flag's value means "read one line from stdin".
    /// argv is readable by every process on the machine and lands in shell history, so a value
    /// that arrives that way is used but warned about.
    fn read_credential(
        m: &Matches,
        flag: &str,
        env_key: &str,
        file_flag: Option<&str>,
    ) -> Result<Option<String>, String> {
        if let Some(value) = arg_str(m, flag) {
            if value == "-" {
                let mut line = String::new();
                std::io::stdin()
                    .read_line(&mut line)
                    .map_err(|e| format!("could not read --{flag} from stdin: {e}"))?;
                let line = line.trim().to_string();
                if line.is_empty() {
                    return Err(format!("--{flag} - was given but stdin was empty"));
                }
                return Ok(Some(line));
            }
            eprintln!(
                "warning: --{flag} on the command line is visible to every process on this \
                 machine and is written to shell history. Prefer --{flag} - (stdin){}.",
                file_flag.map(|f| format!(" or --{f}")).unwrap_or_default()
            );
            return Ok(Some(value));
        }
        if let Some(path) = file_flag.and_then(|f| arg_str(m, f)) {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("could not read the credential file {path}: {e}"))?;
            let value = text.trim().to_string();
            if value.is_empty() {
                return Err(format!("the credential file {path} is empty"));
            }
            return Ok(Some(value));
        }
        match crate::envcfg::var(env_key) {
            Ok(value) if !value.trim().is_empty() => Ok(Some(value.trim().to_string())),
            _ => Ok(None),
        }
    }

    /// One `[migrate]` line, in the form the desktop UI's normaliser uses, for every saved value
    /// whose type is not the one the config declares. The readers below fall back to the default
    /// in silence, so without it a dropped `devices` array looks like an empty one.
    fn config_faults(saved: &Saved) -> Vec<String> {
        let mut faults = Vec::new();
        for (key, value) in saved {
            // unknown keys are inert: `readStore` drops anything not in `defaultConfig`
            if let Some(shape) = config_shape().field(key) {
                shape.faults(value, key, &mut faults);
            }
        }
        faults
    }

    /// A snapshot of the whole store, so the replay below is a pure function of plain JSON and
    /// can be tested without a `Store`, an `AppHandle` or a file on disk.
    type Saved = serde_json::Map<String, Value>;

    fn saved_str(saved: &Saved, path: &str) -> Option<String> {
        dig(saved, path).and_then(|v| v.as_str().map(str::to_string))
    }

    /// The rows of an array-valued key, or nothing at all when it holds something else: a value
    /// of the wrong container type is *absent*, never an error and never a panic. `config_faults`
    /// has already named it in the log.
    fn saved_rows<'a>(saved: &'a Saved, key: &str) -> &'a [Value] {
        match saved.get(key) {
            Some(Value::Array(rows)) => rows,
            _ => &[],
        }
    }

    /// Everything `apply_saved_config` pushes into `AppState` that is not a device row. A
    /// malformed value reads as absent, so one bad setting does not cost the user the rest of
    /// their configuration.
    #[derive(Debug, PartialEq)]
    struct SavedGlobals {
        turn_urls: String,
        turn_username: String,
        turn_credential: String,
        grace_secs: u64,
        legacy_volume_key_proxy: bool,
    }

    /// The permanent link's pair when it is enabled and complete, else off.
    fn saved_permanent_link(saved: &Saved) -> Option<(String, String)> {
        let link = saved.get("permanentLink")?;
        if link.get("enabled").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let field = |k: &str| link.get(k).and_then(Value::as_str).map(str::to_string);
        Some((field("sessionId")?, field("otp")?))
    }

    fn saved_globals(saved: &Saved) -> SavedGlobals {
        SavedGlobals {
            turn_urls: saved_str(saved, "turnConfig.urls").unwrap_or_default(),
            turn_username: saved_str(saved, "turnConfig.username").unwrap_or_default(),
            turn_credential: saved_str(saved, "turnConfig.credential").unwrap_or_default(),
            grace_secs: dig(saved, "disconnectGraceSecs")
                .and_then(|v| v.as_u64())
                .unwrap_or(DEFAULT_DISCONNECT_GRACE_SECS),
            legacy_volume_key_proxy: dig(saved, "legacyVolumeKeyProxy")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        }
    }

    fn apply_saved_config(app: &tauri::AppHandle, store: &Cfg) {
        let saved: Saved = store.entries().into_iter().collect();
        for fault in config_faults(&saved) {
            teprintln!("[migrate] {fault}");
        }
        let globals = saved_globals(&saved);
        platform::set_turn_config(
            app.state(),
            globals.turn_urls,
            globals.turn_username,
            globals.turn_credential,
        );
        platform::set_disconnect_grace(app.state(), globals.grace_secs as u32);
        platform::set_legacy_volume_key_proxy(globals.legacy_volume_key_proxy);
        crate::streamer::config::set_disable_link_governor(
            saved
                .get("disableLinkGovernor")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        );
        if let Err(e) = crate::streamer::session::apply_permanent_link(saved_permanent_link(&saved))
        {
            teprintln!("[serve] the saved permanent link is not usable and stays off: {e}");
        }
        apply_saved_devices(app, &saved);
        apply_saved_trust(app, &saved);
    }

    /// Replay the ban and auto-join sets from `knownDevices[]`.
    ///
    /// Trust is keyed on the per-device token, not the IP (`streamer/session.rs`). Without this
    /// a headless host is *less* restrictive than the GUI on the same `config.json`: every
    /// banned device can rejoin with the OTP, and every approved device has to retype it.
    fn apply_saved_trust(app: &tauri::AppHandle, saved: &Saved) {
        let entries = parse_saved_trust(saved_rows(saved, "knownDevices"));
        let banned = entries.iter().filter(|e| e.banned).count();
        let approved = entries.len() - banned;
        for entry in entries {
            platform::set_device_banned(app.state(), entry.token.clone(), entry.ip, entry.banned);
            // a banned device is never also auto-join approved: the GUI models the two as
            // exclusive and the join path checks the ban first either way
            platform::set_device_approved(app.state(), entry.token, !entry.banned);
        }
        if banned > 0 || approved > 0 {
            tprintln!("replayed device trust: {approved} approved, {banned} banned");
        }
    }

    #[derive(Debug, PartialEq)]
    struct SavedTrust {
        token: String,
        ip: String,
        banned: bool,
    }

    /// Split out from `apply_saved_trust` so the shape of `knownDevices[]` is testable without
    /// an `AppHandle`. An entry with neither a token nor an IP addresses nothing and is skipped.
    fn parse_saved_trust(known: &[Value]) -> Vec<SavedTrust> {
        known
            .iter()
            .filter_map(|device| {
                let field = |key: &str| {
                    device
                        .get(key)
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string()
                };
                let token = field("token");
                let ip = field("ip");
                if token.is_empty() && ip.is_empty() {
                    return None;
                }
                Some(SavedTrust {
                    token,
                    ip,
                    banned: device
                        .get("banned")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                })
            })
            .collect()
    }

    /// Re-read `config.json` from disk and replay it. This is what the `RELOAD` control verb
    /// runs inside the host process, on behalf of a CLI process that has just written the file.
    pub fn reload_config_into_state(app: &tauri::AppHandle) -> Result<(), String> {
        let store = app
            .store(crate::data_dir::config_store())
            .map_err(|e| format!("cannot open config store: {e}"))?;
        store
            .reload()
            .map_err(|e| format!("cannot re-read config store: {e}"))?;
        apply_saved_config(app, &store);
        // only on a reload, never at `serve` startup, where `--software-encode` has already
        // decided it: lets `config set disableGpuEncode` reach a running host the way the
        // desktop toggle does
        if let Some(software) = store.get("disableGpuEncode").and_then(|v| v.as_bool()) {
            platform::set_disable_gpu_encode(app.state(), software);
        }
        tprintln!("[control] configuration reloaded from disk");
        Ok(())
    }

    /// Ask a running host to re-read its configuration. `true` when it confirmed.
    fn request_reload(app: &tauri::AppHandle) -> bool {
        let Ok(dir) = crate::data_dir::local_data_dir(app) else {
            return false;
        };
        single_instance::query_running_instance(
            &dir.join(single_instance::CTRL_FILE),
            single_instance::Command::Reload,
        )
        .is_some_and(|reply| reply.trim() == "OK")
    }

    /// Print the "applied" / "restart to apply" line after a command that wrote the store.
    fn report_live_apply(app: &tauri::AppHandle) {
        if !host_running(app) {
            return;
        }
        if request_reload(app) {
            println!("(The running host reloaded its configuration.)");
        } else {
            println!("(A host is running but did not answer. Restart it to apply.)");
        }
    }

    fn apply_saved_devices(app: &tauri::AppHandle, saved: &Saved) {
        crate::display_arrange::replace_placements(crate::display_arrange::placements_from_rows(
            saved_rows(saved, "devices"),
        ));
        let rows = migrated_device_rows(saved.get("configVersion"), saved_rows(saved, "devices"));
        // Windows `serve`: a RELOAD replays only the rows that changed since the last replay,
        // and forgets the live override of a row that is gone (`win_host::plan_replay`)
        #[cfg(windows)]
        let plan = win_host::replay_plan(
            &parse_saved_devices(&rows)
                .iter()
                .filter_map(|d| Some((d.token.clone()?, format!("{d:?}"))))
                .collect::<Vec<_>>(),
        );
        #[cfg(windows)]
        for token in &plan.removed {
            let state = app.state::<platform::AppState>();
            let had = state
                .device_overrides
                .lock_recover()
                .remove(token)
                .is_some();
            state.audio_sinks.lock_recover().remove(token);
            if had {
                tprintln!(
                    "[devices] the saved row for {token} was removed; its live override is \
                     forgotten, and a stream it has open keeps its current geometry until it \
                     joins again"
                );
            }
        }
        for d in parse_saved_devices(&rows) {
            // keyed by the device token: a row saved before tokens existed waits until that
            // device joins again and is minted one, because replaying it onto an address
            // would reach whoever holds that address now
            let Some(key) = d.token.clone() else {
                tprintln!(
                    "[devices] the saved row for {} has no device token, so its settings wait \
                     for that device to join once more",
                    d.ip
                );
                continue;
            };
            #[cfg(windows)]
            if plan.skip.contains(&key) {
                continue;
            }
            platform::set_device_override(
                app.state(),
                key.clone(),
                d.scale,
                d.orientation,
                d.refresh_rate,
                d.video_scale,
                d.video_quality,
                d.control,
                d.dpr,
                d.audio,
            );
            platform::set_device_pointer_scope(app.state(), key.clone(), d.pointer_scope.clone());
            platform::set_device_auto_frame_rate(app.state(), key.clone(), d.auto_frame_rate);
            platform::set_device_adaptive_modes(
                app.state(),
                key.clone(),
                d.adaptive_quality,
                d.native_dpr,
                d.auto_orientation,
            );
            // without this a device pinned to a specific host output in the GUI reverts to the
            // default output under `serve`
            if let Some(output) = d.audio_output {
                platform::set_device_audio_output(app.state(), key, output);
            }
        }
    }

    /// The `configVersion` this build writes (`CONFIG_VERSION` in `src/lib/config-defaults.ts`).
    const CONFIG_VERSION: u64 = 1;
    /// `videoQuality` defaults earlier builds shipped (`OLD_VIDEO_QUALITY_DEFAULTS` there).
    const OLD_VIDEO_QUALITY_DEFAULTS: [u64; 2] = [15, 23];

    /// A stored `configVersion` at or past this build's. Anything not a number reads as none.
    fn version_is_current(version: Option<&Value>) -> bool {
        version.and_then(Value::as_f64).unwrap_or(0.0) >= CONFIG_VERSION as f64
    }

    /// What a write stores as `configVersion`: never lower than what a newer build left there.
    fn version_to_write(version: Option<&Value>) -> u64 {
        version
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .max(CONFIG_VERSION)
    }

    /// The device rows as the desktop UI's reader leaves them (`migrateConfig`): in a config older
    /// than `CONFIG_VERSION`, a row still at an old default reads as the current one (`videoQuality`
    /// 15 or 23, `systemAudio` false). `serve` only reads, so the move stays in memory until the UI
    /// or a write under `devices` stores it.
    fn migrated_device_rows(version: Option<&Value>, rows: &[Value]) -> Vec<Value> {
        let mut rows = rows.to_vec();
        if version_is_current(version) {
            return rows;
        }
        for row in rows.iter_mut().filter_map(Value::as_object_mut) {
            let old = row
                .get("videoQuality")
                .and_then(Value::as_u64)
                .is_some_and(|q| OLD_VIDEO_QUALITY_DEFAULTS.contains(&q));
            if old {
                row.insert("videoQuality".into(), Value::from(DEFAULT_VIDEO_QUALITY));
            }
            // every row the desktop UI ever saved carries `systemAudio: false`, the old default
            let audio = crate::streamer::session::DEFAULT_AUDIO_ENABLED;
            if audio && row.get("systemAudio") == Some(&Value::Bool(false)) {
                row.insert("systemAudio".into(), Value::Bool(true));
            }
        }
        rows
    }

    /// `devices[]` and `knownDevices[]` without this token, as the desktop UI's removal leaves
    /// them. A banned row stays: removing a device is not unbanning it.
    #[cfg(any(target_os = "macos", test))]
    fn rows_without_device(
        devices: Vec<Value>,
        known: Vec<Value>,
        token: &str,
    ) -> (Vec<Value>, Vec<Value>) {
        let is = |row: &Value| row.get("token").and_then(Value::as_str) == Some(token);
        let banned = |row: &Value| row.get("banned").and_then(Value::as_bool) == Some(true);
        (
            devices.into_iter().filter(|d| !is(d)).collect(),
            known.into_iter().filter(|k| !is(k) || banned(k)).collect(),
        )
    }

    /// The headless half of removing a device (`serve` has no UI to drop its row): what the
    /// desktop UI's remove does to `config.json`, so the next start neither replays its settings
    /// nor re-approves it.
    #[cfg(target_os = "macos")]
    pub fn forget_saved_device(app: &tauri::AppHandle, token: &str) {
        let store = match app.store(crate::data_dir::config_store()) {
            Ok(store) => store,
            Err(e) => {
                teprintln!("[devices] cannot open the config store to forget {token}: {e}");
                return;
            }
        };
        let known = match get_nested(&store, "knownDevices") {
            Some(Value::Array(rows)) => rows,
            _ => Vec::new(),
        };
        let (devices, known) = rows_without_device(current_device_rows(&store), known, token);
        store.set("devices", Value::Array(devices));
        store.set("knownDevices", Value::Array(known));
        let version = version_to_write(get_nested(&store, "configVersion").as_ref());
        store.set("configVersion", Value::from(version));
        match store.save() {
            Ok(()) => tprintln!("[devices] {token} removed from config.json"),
            Err(e) => {
                teprintln!("[devices] could not save config.json after removing {token}: {e}")
            }
        }
    }

    /// `saved_device_rows` through `migrated_device_rows`, for a `devices` command.
    fn current_device_rows(store: &Cfg) -> Vec<Value> {
        migrated_device_rows(
            get_nested(store, "configVersion").as_ref(),
            &saved_device_rows(store),
        )
    }

    #[derive(Debug, PartialEq)]
    struct SavedDevice {
        /// The device this row belongs to. `None` on a row written before device tokens, which
        /// cannot be replayed until that device joins once more and is minted one.
        token: Option<String>,
        /// Where the device was last seen. A label on this row, never its key.
        ip: String,
        scale: u32,
        orientation: String,
        refresh_rate: u32,
        video_scale: u32,
        video_quality: u32,
        control: bool,
        dpr: f64,
        audio: bool,
        pointer_scope: String,
        auto_frame_rate: bool,
        adaptive_quality: bool,
        native_dpr: bool,
        auto_orientation: bool,
        audio_output: Option<String>,
    }

    /// Split out from `apply_saved_devices` so the defaults for a partially written
    /// `devices[]` entry are testable without an `AppHandle`. The host clamps every value
    /// again on its side, so this only fills gaps.
    fn parse_saved_devices(devices: &[Value]) -> Vec<SavedDevice> {
        devices
            .iter()
            .filter_map(|device| {
                let ip = device
                    .get("ip")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let token = device
                    .get("token")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string);
                if token.is_none() && ip.is_empty() {
                    return None;
                }
                let num = |key: &str, default: u32| {
                    device
                        .get(key)
                        .and_then(|v| v.as_u64())
                        .map(|n| n as u32)
                        .unwrap_or(default)
                };
                Some(SavedDevice {
                    token,
                    ip,
                    scale: num("scale", 100),
                    orientation: device
                        .get("orientation")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Landscape")
                        .to_string(),
                    refresh_rate: num("refreshRate", 60),
                    video_scale: num("videoScale", 100),
                    video_quality: num("videoQuality", DEFAULT_VIDEO_QUALITY as u32),
                    control: device
                        .get("remoteControl")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true),
                    dpr: device.get("dpr").and_then(|v| v.as_f64()).unwrap_or(1.0),
                    // absent is the default (on); a saved `false` is kept as the user's
                    audio: device
                        .get("systemAudio")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(crate::streamer::session::DEFAULT_AUDIO_ENABLED),
                    // absent means the default, the unrestricted reach: a device saved before
                    // the setting existed must not be fenced in by the upgrade. The host reads
                    // it through `PointerScope::from_str`, so an unknown string is the default too
                    pointer_scope: device
                        .get("pointerScope")
                        .and_then(|v| v.as_str())
                        .unwrap_or("all")
                        .to_string(),
                    auto_frame_rate: device
                        .get("autoFrameRate")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    // absent is the default form: quality fixed at the slider, ratio and
                    // orientation following the device
                    adaptive_quality: device
                        .get("adaptiveQuality")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    native_dpr: device
                        .get("nativeDpr")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true),
                    auto_orientation: device
                        .get("autoOrientation")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true),
                    audio_output: device
                        .get("audioOutputDeviceId")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                })
            })
            .collect()
    }

    fn install_device_listeners(app: &tauri::AppHandle) {
        app.listen("device-join", |event| {
            if let Ok(v) = serde_json::from_str::<Value>(event.payload()) {
                let ip = v.get("ip").and_then(|x| x.as_str()).unwrap_or("?");
                let os = v.get("os").and_then(|x| x.as_str()).unwrap_or("");
                let size = v.get("screenSize").and_then(|x| x.as_str()).unwrap_or("");
                // runs on the thread that emitted the join, so it must not panic on a closed pipe
                crate::logbus::echo_stdout(&format!("+ device connected: {ip}  {os} {size}"));
            }
        });
        app.listen("device-remove", |event| {
            if let Ok(v) = serde_json::from_str::<Value>(event.payload()) {
                let ip = v.get("ip").and_then(|x| x.as_str()).unwrap_or("?");
                crate::logbus::echo_stdout(&format!("- device disconnected: {ip}"));
            }
        });
    }

    fn print_serve_banner(
        http_port: u16,
        https_port: u16,
        session_id: &str,
        otp: &str,
        cloud: bool,
        qr: bool,
    ) {
        println!("\n──────────────────────────────────────────");
        println!("Session:  {session_id}");
        println!("OTP:      {otp}");
        println!("──────────────────────────────────────────");

        let adapters = platform::networking::cli_adapters();
        let lan = lan_entries(&adapters, http_port, session_id);
        if lan.is_empty() {
            println!("\nNo local networks found yet. Connect to Wi-Fi/Ethernet, or start a hosted network.");
        }
        for (title, url) in &lan {
            print_join(title, url, qr);
        }
        // the HTTPS endpoint is the one that gets a secure context (SharedArrayBuffer audio,
        // clipboard), but its certificate is self-signed, so it is printed as text and never
        // as a QR, which would put a scanner straight into a certificate warning
        if !lan.is_empty() {
            println!("\nHTTPS (self-signed certificate; accept the warning once):");
            for (title, url) in &lan {
                let secure = url.replacen("http://", "https://", 1).replacen(
                    &format!(":{http_port}/"),
                    &format!(":{https_port}/"),
                    1,
                );
                println!("  {title}: {secure}");
            }
        }
        if cloud {
            print_join("Anywhere (Internet)", &cloud_url(session_id), qr);
        }
    }

    /// Live per-session telemetry, asked of the running host over the single-instance control
    /// socket. `status` is a separate process, so this is the only path to counters that exist
    /// only in the host's memory. `None` when no host is up or it is too old to answer.
    fn live_telemetry(app: &tauri::AppHandle) -> Option<Value> {
        let dir = crate::data_dir::local_data_dir(app).ok()?;
        let reply = single_instance::query_running_instance(
            &dir.join(single_instance::CTRL_FILE),
            single_instance::Command::Stats,
        )?;
        serde_json::from_str::<Value>(reply.trim()).ok()
    }

    fn print_telemetry(telemetry: &Value) {
        let Some(sessions) = telemetry.get("sessions").and_then(|v| v.as_object()) else {
            return;
        };
        println!("\nStreaming sessions:");
        if sessions.is_empty() {
            println!("  (none connected)");
            return;
        }
        // keyed by join id: one row per browser tab, so a device with two open shows two
        for (join, s) in sessions {
            println!(
                "  {join}: capture={} encoder={} frames={}",
                s.get("capture_backend")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?"),
                s.get("encoder").and_then(|v| v.as_str()).unwrap_or("?"),
                s.get("frames_encoded")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
            );
            if let Some(stages) = s.get("stages").and_then(|v| v.as_object()) {
                for (name, h) in stages {
                    let get = |k: &str| h.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
                    println!(
                        "      {name:<20} p50 {:>7.2}  p90 {:>7.2}  p99 {:>7.2}  max {:>8.2} ms  (n={})",
                        get("p50_ms"),
                        get("p90_ms"),
                        get("p99_ms"),
                        get("max_ms"),
                        h.get("count").and_then(|v| v.as_u64()).unwrap_or(0),
                    );
                }
            }
            if let Some(d) = s.get("degradation").and_then(|v| v.as_object()) {
                let hits: Vec<String> = d
                    .iter()
                    .filter(|(_, v)| v.as_u64().unwrap_or(0) != 0)
                    .map(|(k, v)| format!("{k}={}", v.as_u64().unwrap_or(0)))
                    .collect();
                println!(
                    "      degradation: {}",
                    if hits.is_empty() {
                        "none".to_string()
                    } else {
                        hits.join(" ")
                    }
                );
            }
            match s.get("client") {
                Some(c) if !c.is_null() => println!(
                    "      client: video={} audio={} sab={} isolated={} clock={}",
                    c.get("video_path").and_then(|v| v.as_str()).unwrap_or("?"),
                    c.get("audio_path").and_then(|v| v.as_str()).unwrap_or("?"),
                    c.get("sab_available")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    c.get("cross_origin_isolated")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                    c.get("clock_offset_valid")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                ),
                _ => println!("      client: has not reported stats"),
            }
            if let Some(c) = s.get("client").filter(|c| !c.is_null()) {
                let tier = |k: &str| c.get(k).and_then(|v| v.as_str()).unwrap_or("?").to_string();
                println!(
                    "      client tiers: transport={} render={} key={} sink={}",
                    tier("transport_tier"),
                    tier("render_tier"),
                    tier("key_tier"),
                    tier("sink_tier"),
                );
                // every bit here was a swallowed error or an untaken branch on the device
                let degraded: Vec<&str> = c
                    .get("degraded")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                    .unwrap_or_default();
                println!(
                    "      client degraded: {}",
                    if degraded.is_empty() {
                        "none".to_string()
                    } else {
                        degraded.join(" ")
                    }
                );
            }
        }
    }

    fn run_status(app: &tauri::AppHandle, m: &Matches) -> ! {
        let store = open_store(app);
        let running = host_running(app);
        let telemetry = if running { live_telemetry(app) } else { None };
        let live = if running { live_session(app) } else { None };
        // `--session-id` wins, so a URL can be built for a session this machine is not
        // serving; otherwise the id is the one the running host answered with
        let session_id =
            arg_str(m, "session-id").or_else(|| live.as_ref().map(|info| info.session_id.clone()));
        let http = cfg_u64(&store, "serverPorts.http").unwrap_or(DEFAULT_HTTP_PORT as u64) as u16;
        let https =
            cfg_u64(&store, "serverPorts.https").unwrap_or(DEFAULT_HTTPS_PORT as u64) as u16;
        let adapters = platform::networking::cli_adapters();
        let drivers = driver_state(app);

        if wants_json(m) {
            let networks: Vec<Value> = adapters
                .iter()
                .map(|a| {
                    serde_json::json!({
                        "name": a.network_name,
                        "ips": a.ip_addresses,
                    })
                })
                .collect();
            let out = serde_json::json!({
                "hostRunning": running,
                // The session the host is actually serving, never one minted here. The OTP is
                // deliberately absent: `status` output is the kind of thing that gets pasted
                // into a bug report.
                "sessionId": session_id,
                "cloudState": live.as_ref().map(|info| info.cloud_state.clone()),
                "publicSession": live.as_ref().map(|info| info.public_sessions),
                "name": cfg_str(&store, "name"),
                "publicSessionsEnabled": cfg_bool(&store, "publicSessionsEnabled").unwrap_or(true),
                "serverPorts": {
                    "http": http,
                    "https": cfg_u64(&store, "serverPorts.https").unwrap_or(DEFAULT_HTTPS_PORT as u64),
                },
                "turnConfigured": !cfg_str(&store, "turnConfig.urls").unwrap_or_default().is_empty(),
                "hostedNetworkName": cfg_str(&store, "hostedNetworkCredentials.name"),
                "networks": networks,
                "drivers": drivers.json,
                "telemetry": telemetry,
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
            exit(0);
        }

        println!("ScreenExtend {}", env!("CARGO_PKG_VERSION"));
        println!(
            "  Host running:      {}",
            if running { "yes" } else { "no" }
        );
        if let Some(id) = session_id.as_deref() {
            println!("  Session:           {id}");
        }
        if let Some(info) = live.as_ref() {
            println!("  Public session:    {}", describe_cloud(info));
        }
        if let Some(name) = cfg_str(&store, "name") {
            println!("  Account name:      {name}");
        }
        println!(
            "  Public sessions:   {}",
            if cfg_bool(&store, "publicSessionsEnabled").unwrap_or(true) {
                "enabled"
            } else {
                "disabled"
            }
        );
        println!(
            "  Server ports:      http {http}, https {}",
            cfg_u64(&store, "serverPorts.https").unwrap_or(DEFAULT_HTTPS_PORT as u64)
        );
        let turn = cfg_str(&store, "turnConfig.urls").unwrap_or_default();
        println!(
            "  TURN relay:        {}",
            if turn.is_empty() {
                "not configured".to_string()
            } else {
                turn
            }
        );
        if let Some(hn) = cfg_str(&store, "hostedNetworkCredentials.name") {
            println!("  Hosted network:    {hn}");
        }

        println!("\nDrivers:");
        for (label, value) in &drivers.rows {
            println!("  {label:<24} {value}");
        }

        println!("\nNetworks:");
        if adapters.is_empty() {
            println!("  (none active)");
        }
        for adapter in &adapters {
            let ipv4 = adapter.ip_addresses.iter().find(|ip| is_ipv4(ip));
            match (ipv4, &session_id) {
                (Some(ip), Some(id)) => {
                    println!("  {}: http://{ip}:{http}/?id={id}", adapter.network_name);
                    println!(
                        "  {:width$}  https://{ip}:{https}/?id={id} (self-signed)",
                        "",
                        width = adapter.network_name.len()
                    );
                }
                (Some(ip), None) => println!("  {}: {ip}", adapter.network_name),
                (None, _) => println!("  {}: (no IPv4)", adapter.network_name),
            }
        }
        if let Some(t) = telemetry.as_ref() {
            print_telemetry(t);
        }
        if session_id.is_none() {
            if running {
                println!(
                    "\nThe host is up but did not report a session. It is still starting (the desktop\napp mints one a moment after launch), or it predates this build's SESSION control\nverb. Run this again, or `ScreenExtend session new` to set one."
                );
            } else {
                println!(
                    "\nA session id is issued at runtime, by the host that serves it. Run\n`ScreenExtend serve`, or `ScreenExtend session new`, or pass --session-id to build\njoin URLs for a session this machine is not serving."
                );
            }
        }
        exit(0);
    }

    fn run_qr(app: &tauri::AppHandle, m: &Matches) -> ! {
        // The running host's id first; one is minted only when nothing answered. A host can be
        // running and still report no session (still starting, or older than the SESSION verb),
        // so the output keeps the two answers apart.
        let running = host_running(app);
        let live = live_session(app);
        let (session_id, source) = resolve_session_id(
            arg_str(m, "session-id"),
            live.as_ref().map(|info| info.session_id.clone()),
            generate_session_id,
        );
        let target = arg_str(m, "target").unwrap_or_else(|| "all".to_string());
        let store = app.store(crate::data_dir::config_store()).ok();
        let http = store
            .as_deref()
            .and_then(|s| cfg_u64(s, "serverPorts.http"))
            .unwrap_or(DEFAULT_HTTP_PORT as u64) as u16;

        let mut entries: Vec<(String, String)> = Vec::new();
        if target == "lan" || target == "all" {
            entries.extend(lan_entries(
                &platform::networking::cli_adapters(),
                http,
                &session_id,
            ));
        }
        if target == "cloud" || target == "all" {
            entries.push(("Anywhere (Internet)".to_string(), cloud_url(&session_id)));
        }

        if wants_json(m) {
            let out = serde_json::json!({
                "sessionId": session_id,
                "sessionIdSource": source.as_str(),
                "hostRunning": running,
                "hostReportedSession": live.is_some(),
                "publicSession": live.as_ref().map(|info| info.public_sessions),
                "cloudState": live.as_ref().map(|info| info.cloud_state.clone()),
                "targets": entries.iter().map(|(t, u)| serde_json::json!({"title": t, "url": u})).collect::<Vec<_>>(),
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
            exit(0);
        }

        println!("Session: {session_id}");
        match source {
            IdSource::Host => println!("  (the session the running host is serving)"),
            IdSource::Generated if running => println!(
                "  NOTE: a host is running but did not report a session. It is still starting,\n  \
                 or it predates this build's SESSION control verb. The id above was generated\n  \
                 here and is NOT the one being served; run `ScreenExtend session new` to set it."
            ),
            IdSource::Generated => println!(
                "  NOTE: no host is running, so this id was generated here and nothing is\n  \
                 serving it yet. Start the host with it:\n    \
                 ScreenExtend serve --session-id {session_id}\n  \
                 or run `ScreenExtend session new`, which also mints the OTP."
            ),
            IdSource::Flag => {}
        }
        if let Some(info) = live.as_ref() {
            if !info.public_sessions && (target == "cloud" || target == "all") {
                println!(
                    "  NOTE: the running host has no public session registered, so the\n  \
                     \"Anywhere (Internet)\" URL below will report the host offline."
                );
            }
        }
        if entries.is_empty() {
            println!("No join targets (no local networks found).");
        }
        let render = !arg_flag(m, "no-render");
        for (title, url) in entries {
            print_join(&title, &url, render);
        }
        exit(0);
    }

    fn run_session(app: &tauri::AppHandle, m: &Matches) -> ! {
        let Some((name, sm)) = sub(m) else {
            eprintln!("usage: ScreenExtend session new [--json]");
            exit(2);
        };
        match name {
            "new" => {
                let session_id = generate_session_id();
                let otp = generate_otp();
                let store = app.store(crate::data_dir::config_store()).ok();
                let http = store
                    .as_deref()
                    .and_then(|s| cfg_u64(s, "serverPorts.http"))
                    .unwrap_or(DEFAULT_HTTP_PORT as u64) as u16;

                // applied to the running host before anything is printed: a credential the
                // host never heard of makes every URL below a session that does not exist
                let applied = if host_running(app) {
                    match push_session_credentials(app, &session_id, &otp) {
                        Ok(info) => Some(info),
                        Err(e) => {
                            eprintln!(
                                "error: could not apply the new session to the running host: {e}"
                            );
                            eprintln!(
                                "The host is still serving its previous session; nothing changed."
                            );
                            exit(1);
                        }
                    }
                } else {
                    None
                };

                // with a host up, whether the relay carries this session is a fact about that
                // host; with none, it is the saved intent the next `serve` will read
                let cloud = match applied.as_ref() {
                    Some(info) => info.public_sessions,
                    None => store
                        .as_deref()
                        .and_then(|s| cfg_bool(s, "publicSessionsEnabled"))
                        .unwrap_or(true),
                };
                let mut entries =
                    lan_entries(&platform::networking::cli_adapters(), http, &session_id);
                if cloud {
                    entries.push(("Anywhere (Internet)".to_string(), cloud_url(&session_id)));
                }
                let cloud_state = applied
                    .as_ref()
                    .map(|info| info.cloud_state.clone())
                    .unwrap_or_default();

                if wants_json(sm) {
                    let out = serde_json::json!({
                        "sessionId": session_id,
                        "otp": otp,
                        "hostRunning": applied.is_some(),
                        "applied": applied.is_some(),
                        "publicSession": cloud,
                        "cloudState": if cloud_state.is_empty() { Value::Null } else { Value::String(cloud_state.clone()) },
                        "cloudDetail": applied.as_ref().map(|info| info.cloud_detail.clone()),
                        "targets": entries.iter().map(|(t, u)| serde_json::json!({"title": t, "url": u})).collect::<Vec<_>>(),
                    });
                    println!("{}", serde_json::to_string_pretty(&out).unwrap());
                    exit(0);
                }
                println!("Session: {session_id}");
                println!("OTP:     {otp}");
                match applied.as_ref() {
                    Some(info) => {
                        println!("Applied to the running host.");
                        if info.public_sessions {
                            println!("Relay:   {}", describe_cloud(info));
                        }
                    }
                    None => println!("No host is running, so nothing is serving this yet."),
                }
                let render = !arg_flag(sm, "no-render");
                for (title, url) in entries {
                    print_join(&title, &url, render);
                }
                if applied.is_none() {
                    // the OTP on stdin, because `--otp` on a command line is readable by every
                    // process on the machine and is written to shell history
                    println!(
                        "\nStart the host with these credentials:\n  \
                         ScreenExtend serve --session-id {session_id} --otp -\n\
                         and type the OTP ({otp}) when it waits for input."
                    );
                }
                exit(0);
            }
            other => {
                eprintln!("error: unknown session subcommand `{other}`");
                exit(2);
            }
        }
    }

    /// Live joins, asked of the running host over the control socket. Empty when no host is up.
    fn live_joins(app: &tauri::AppHandle) -> Vec<Value> {
        live_telemetry(app)
            .and_then(|t| t.get("joins").cloned())
            .and_then(|v| match v {
                Value::Array(a) => Some(a),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn print_live_joins(joins: &[Value]) {
        println!("Live sessions (one per browser tab):");
        if joins.is_empty() {
            println!("  (none connected)");
            return;
        }
        println!(
            "  {:<34} {:<34} {:<16} {:<20} DISPLAY",
            "JOIN", "DEVICE TOKEN", "IP", "NAME"
        );
        for j in joins {
            let s = |k: &str| j.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let display = match j.get("display") {
                Some(Value::Object(d)) => {
                    let n = |k: &str| d.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
                    format!("{}x{}@{}Hz", n("width"), n("height"), n("refresh"))
                }
                _ => "(none)".to_string(),
            };
            println!(
                "  {:<34} {:<34} {:<16} {:<20} {display}",
                s("joinId"),
                s("token"),
                s("ip"),
                s("name")
            );
        }
    }

    /// Turn whatever the user typed into the device token the settings are stored under.
    ///
    /// A token is used as-is. Anything else is treated as an address and resolved against the
    /// live joins, and only while exactly one device is connected from it: an address is a
    /// place, and is handed on to the next device that asks for it.
    fn resolve_device_key(app: &tauri::AppHandle, saved: &[Value], key: &str) -> Option<String> {
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        let looks_like_token = key.len() == 32
            && key
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if looks_like_token {
            return Some(key.to_string());
        }
        let matching: Vec<String> = live_joins(app)
            .iter()
            .filter(|j| j.get("ip").and_then(|v| v.as_str()) == Some(key))
            .filter_map(|j| j.get("token").and_then(|v| v.as_str()))
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        match matching.len() {
            1 => {
                eprintln!(
                    "note: `{key}` is an address; it resolved to the one device connected from \
                     it. Pass the token to be certain which device you mean."
                );
                return Some(matching[0].clone());
            }
            0 => {}
            n => {
                eprintln!("error: {n} devices are connected from {key}; pass a device token.");
                return None;
            }
        }
        // nothing connected: a saved row that still carries this as its last-seen address is
        // the only remaining hint, and only while exactly one does
        let rows: Vec<String> = saved
            .iter()
            .filter(|d| d.get("ip").and_then(|v| v.as_str()) == Some(key))
            .filter_map(|d| d.get("token").and_then(|v| v.as_str()))
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
        if rows.len() == 1 {
            eprintln!(
                "note: nothing is connected from `{key}`; matched the saved row that was last \
                 seen there."
            );
            return Some(rows[0].clone());
        }
        None
    }

    /// The saved `devices[]` rows, or an empty list if the key holds something else.
    ///
    /// The warning matters: `devices set` writes the list back, so a `devices` key holding an
    /// object is *replaced* by a proper array with one row in it. That must not happen quietly,
    /// because the rows in it are settings the user thought they had.
    fn saved_device_rows(store: &Cfg) -> Vec<Value> {
        match get_nested(store, "devices") {
            Some(Value::Array(rows)) => rows,
            Some(other) => {
                eprintln!(
                    "warning: devices is not an array ({}); ignoring it. Writing here replaces \
                     it with a proper array.",
                    describe(&other)
                );
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    fn run_devices(app: &tauri::AppHandle, m: &Matches) -> ! {
        let Some((name, sm)) = sub(m) else {
            eprintln!("usage: ScreenExtend devices <list|set|reset>");
            exit(2);
        };
        let store = open_store(app);
        match name {
            "list" => {
                let devices = current_device_rows(&store);
                let joins = live_joins(app);
                if wants_json(sm) {
                    let out = serde_json::json!({
                        "joins": joins,
                        "devices": Value::Array(devices),
                    });
                    println!("{}", serde_json::to_string_pretty(&out).unwrap());
                    exit(0);
                }
                print_live_joins(&joins);
                if devices.is_empty() {
                    println!("\nNo saved device overrides.");
                    exit(0);
                }
                println!("\nSaved per-device settings (keyed by device token):");
                println!(
                    "{:<34} {:<16} {:>6} {:<10} {:>8} {:>6} {:>8} {:>8} {:>6} {:>8} {:>8}",
                    "TOKEN",
                    "LAST IP",
                    "SCALE",
                    "ORIENT",
                    "REFRESH",
                    "VSCALE",
                    "VQUAL",
                    "CONTROL",
                    "AUDIO",
                    "POINTER",
                    "AUTOFPS"
                );
                for d in &devices {
                    let s = |k: &str| d.get(k).cloned().unwrap_or(Value::Null);
                    let token = match s("token").as_str() {
                        Some(t) if !t.is_empty() => t.to_string(),
                        _ => "(none: rejoin once)".to_string(),
                    };
                    let ip = s("ip").as_str().unwrap_or("").to_string();
                    let scale = s("scale").as_u64().unwrap_or(100);
                    let orient = s("orientation").as_str().unwrap_or("Landscape").to_string();
                    let refresh = s("refreshRate").as_u64().unwrap_or(60);
                    let vscale = s("videoScale").as_u64().unwrap_or(100);
                    let vqual = s("videoQuality")
                        .as_u64()
                        .unwrap_or(DEFAULT_VIDEO_QUALITY as u64);
                    let control = s("remoteControl").as_bool().unwrap_or(true);
                    let audio = s("systemAudio")
                        .as_bool()
                        .unwrap_or(crate::streamer::session::DEFAULT_AUDIO_ENABLED);
                    let pointer = s("pointerScope").as_str().unwrap_or("all").to_string();
                    let auto_fps = s("autoFrameRate").as_bool().unwrap_or(false);
                    println!(
                        "{token:<34} {ip:<16} {:>5}% {orient:<10} {:>6}Hz {:>5}% {vqual:>8} {:>8} {:>6} {pointer:>8} {:>8}",
                        scale,
                        refresh,
                        vscale,
                        if control { "on" } else { "off" },
                        if audio { "on" } else { "off" },
                        if auto_fps { "on" } else { "off" }
                    );
                }
                exit(0);
            }
            "set" => {
                let Some(key) = arg_str(sm, "ip") else {
                    eprintln!("usage: ScreenExtend devices set <device> [--scale N] [--orientation Portrait|Landscape] [--refresh-rate N] [--video-scale N] [--video-quality N] [--control on|off] [--audio on|off] [--pointer-scope display|all] [--auto-framerate on|off] [--adaptive-quality on|off] [--native-dpr on|off] [--auto-orientation on|off]");
                    eprintln!("  <device> is a device token (see `devices list`); an IP is accepted and resolved to whichever device is connected from it");
                    exit(2);
                };
                let auto_orientation = match orientation_write(
                    arg_str(sm, "orientation").as_deref(),
                    arg_str(sm, "auto-orientation").as_deref(),
                ) {
                    Ok(v) => v,
                    Err(e) => {
                        eprintln!("error: {e}");
                        exit(2);
                    }
                };
                let mut existing = current_device_rows(&store);
                let Some(token) = resolve_device_key(app, &existing, &key) else {
                    eprintln!(
                        "error: `{key}` names no device. Pass a device token from `devices list`, \
                         or an IP while exactly one device is connected from it."
                    );
                    exit(1);
                };
                let mut device = existing
                    .iter()
                    .find(|d| d.get("token").and_then(|v| v.as_str()) == Some(token.as_str()))
                    .cloned()
                    .unwrap_or_else(|| {
                        serde_json::json!({
                            "token": token, "ip": "", "name": "", "scale": 100,
                            "orientation": "Landscape",
                            "refreshRate": 60, "videoScale": 100,
                            "videoQuality": DEFAULT_VIDEO_QUALITY,
                            "remoteControl": true,
                            "systemAudio": crate::streamer::session::DEFAULT_AUDIO_ENABLED,
                            "pointerScope": "all", "autoFrameRate": false,
                            "adaptiveQuality": false, "nativeDpr": true,
                            "autoOrientation": true,
                            "os": "", "screenSize": ""
                        })
                    });
                let obj = device.as_object_mut().unwrap();
                obj.insert("token".into(), Value::String(token.clone()));
                if let Some(v) = arg_str(sm, "scale").and_then(|s| s.parse::<u32>().ok()) {
                    obj.insert("scale".into(), Value::from(v.clamp(25, 200)));
                }
                if let Some(v) = arg_str(sm, "orientation") {
                    obj.insert("orientation".into(), Value::String(v));
                }
                if let Some(v) = arg_str(sm, "refresh-rate").and_then(|s| s.parse::<u32>().ok()) {
                    obj.insert("refreshRate".into(), Value::from(v.clamp(15, 550)));
                }
                if let Some(v) = arg_str(sm, "video-scale").and_then(|s| s.parse::<u32>().ok()) {
                    obj.insert("videoScale".into(), Value::from(v.clamp(10, 100)));
                }
                if let Some(v) = arg_str(sm, "video-quality").and_then(|s| s.parse::<u32>().ok()) {
                    obj.insert("videoQuality".into(), Value::from(v.clamp(1, 51)));
                }
                if let Some(v) = arg_str(sm, "control") {
                    obj.insert("remoteControl".into(), Value::Bool(v == "on"));
                }
                if let Some(v) = arg_str(sm, "audio") {
                    obj.insert("systemAudio".into(), Value::Bool(v == "on"));
                }
                if let Some(v) = arg_str(sm, "pointer-scope") {
                    obj.insert("pointerScope".into(), Value::String(v));
                }
                if let Some(v) = arg_str(sm, "auto-framerate") {
                    obj.insert("autoFrameRate".into(), Value::Bool(v == "on"));
                }
                if let Some(v) = arg_str(sm, "adaptive-quality") {
                    obj.insert("adaptiveQuality".into(), Value::Bool(v == "on"));
                }
                if let Some(v) = arg_str(sm, "native-dpr") {
                    obj.insert("nativeDpr".into(), Value::Bool(v == "on"));
                }
                if let Some(v) = auto_orientation {
                    obj.insert("autoOrientation".into(), Value::Bool(v));
                }

                existing
                    .retain(|d| d.get("token").and_then(|v| v.as_str()) != Some(token.as_str()));
                existing.push(device.clone());
                store.set("devices", Value::Array(existing));
                // the rows went through `current_device_rows`: say so, or a 15 set here moves
                let version = version_to_write(get_nested(&store, "configVersion").as_ref());
                store.set("configVersion", Value::from(version));
                if let Err(e) = store.save() {
                    eprintln!("error: failed to save config: {e}");
                    exit(1);
                }
                println!("Saved override for device {token}: {device}");
                report_live_apply(app);
                exit(0);
            }
            "reset" => {
                let Some(key) = arg_str(sm, "ip") else {
                    eprintln!("usage: ScreenExtend devices reset <device>");
                    exit(2);
                };
                let mut existing = current_device_rows(&store);
                let Some(ip) = resolve_device_key(app, &existing, &key) else {
                    eprintln!("error: `{key}` names no device.");
                    exit(1);
                };
                let before = existing.len();
                existing.retain(|d| d.get("token").and_then(|v| v.as_str()) != Some(ip.as_str()));
                store.set("devices", Value::Array(existing.clone()));
                let version = version_to_write(get_nested(&store, "configVersion").as_ref());
                store.set("configVersion", Value::from(version));
                if let Err(e) = store.save() {
                    eprintln!("error: failed to save config: {e}");
                    exit(1);
                }
                if existing.len() == before {
                    println!("No saved override for {ip}.");
                } else {
                    println!("Cleared saved override for {ip}.");
                    report_live_apply(app);
                }
                exit(0);
            }
            other => {
                eprintln!("error: unknown devices subcommand `{other}`");
                exit(2);
            }
        }
    }

    /// What `devices set` writes to `autoOrientation`, given its two orientation flags.
    ///
    /// While auto-orientation is on the device's own rotation is followed and a saved
    /// orientation is ignored, so an explicit `--orientation` turns it off in the same write;
    /// asking for both at once is refused rather than guessed at.
    fn orientation_write(
        orientation: Option<&str>,
        auto: Option<&str>,
    ) -> Result<Option<bool>, String> {
        match (orientation, auto) {
            (Some(o), Some("on")) => Err(format!(
                "--orientation {o} and --auto-orientation on contradict: with auto-orientation \
                 on the device's own rotation is followed and the orientation is ignored. Pass \
                 one of them."
            )),
            (_, Some(a)) => Ok(Some(a == "on")),
            (Some(_), None) => Ok(Some(false)),
            (None, None) => Ok(None),
        }
    }

    fn run_network(app: &tauri::AppHandle, m: &Matches) -> ! {
        let Some((name, sm)) = sub(m) else {
            eprintln!("usage: ScreenExtend network <start|stop|status|wifi-on|wifi-qr>");
            exit(2);
        };
        match name {
            "wifi-on" => {
                let on = platform::hosted_network::turn_on_wifi_blocking();
                if on {
                    println!("Wi-Fi is on.");
                    exit(0);
                } else {
                    eprintln!("Could not turn on Wi-Fi.");
                    exit(1);
                }
            }
            "wifi-qr" => {
                let store = open_store(app);
                let ssid = cfg_str(&store, "hostedNetworkCredentials.name").unwrap_or_default();
                let password =
                    cfg_str(&store, "hostedNetworkCredentials.password").unwrap_or_default();
                if ssid.is_empty() {
                    eprintln!(
                        "No saved hosted-network name. Set one in the app or with `config set`."
                    );
                    exit(1);
                }
                let payload = wifi_qr_payload(&ssid, &password);
                if wants_json(sm) {
                    println!(
                        "{}",
                        serde_json::json!({"ssid": ssid, "password": password, "qr": payload})
                    );
                    exit(0);
                }
                println!("Network:  {ssid}");
                println!(
                    "Password: {}",
                    if password.is_empty() {
                        "(open)"
                    } else {
                        &password
                    }
                );
                render_qr(&payload);
                exit(0);
            }
            "start" => network_start(app, sm),
            "stop" => network_stop(),
            "status" => network_status(sm),
            other => {
                eprintln!("error: unknown network subcommand `{other}`");
                exit(2);
            }
        }
    }

    /// Whether the legacy (`netsh`) hosted network is running: asked of the WLAN service, with
    /// the `netsh` status line as the fallback when that will not answer. The line is
    /// English-only: on a localized Windows a running network reads as stopped there.
    #[cfg(windows)]
    fn network_started() -> bool {
        if let Some(active) = win_host::legacy_hosted_network_active() {
            return active;
        }
        std::process::Command::new("netsh")
            .args(["wlan", "show", "hostednetwork"])
            .output()
            .map(|o| {
                let out = String::from_utf8_lossy(&o.stdout);
                out.split("Status")
                    .any(|s| s.trim().starts_with(": Started"))
            })
            .unwrap_or(false)
    }

    /// `network start` drives the legacy `netsh` tier only. The two modern tiers cannot be run
    /// from a process that exits: a Wi-Fi Direct access point lives exactly as long as the
    /// process that publishes it, and the Mobile Hotspot start is private to the host's
    /// `hosted_network` module. Both start from the desktop app.
    #[cfg(windows)]
    fn network_start(app: &tauri::AppHandle, m: &Matches) -> ! {
        let (Some(ssid), Some(password)) = (arg_str(m, "ssid"), arg_str(m, "password")) else {
            eprintln!("usage: ScreenExtend network start <ssid> <password|->");
            exit(2);
        };
        // `-` reads the passphrase from stdin, so it is on neither this process's argv nor the
        // shell's history
        let password = if password == "-" {
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line).is_err() {
                eprintln!("error: could not read the password from stdin");
                exit(2);
            }
            line.trim_end_matches(['\r', '\n']).to_string()
        } else {
            eprintln!(
                "warning: a password on the command line is visible to every process on this \
                 machine and is written to shell history. Pass `-` to read it from stdin."
            );
            password
        };
        if let Err(e) = win_host::validate_hotspot_credentials(&ssid, &password) {
            eprintln!("error: {e}");
            exit(2);
        }
        println!("Requesting elevation to start the legacy (netsh) hosted network…");
        // the passphrase goes to the elevated child in a file it deletes, not on its command
        // line, where every process on the machine could read it
        use crate::windows_utils::hosted_network::{run_elevated_hostednetwork, ElevatedRun};
        match run_elevated_hostednetwork(app, &ssid, &password, std::time::Duration::from_secs(120))
        {
            ElevatedRun::Exited(_) => {}
            ElevatedRun::Declined => {
                eprintln!("The administrator prompt was dismissed; nothing was started.");
                exit(1);
            }
            ElevatedRun::TimedOut => {
                eprintln!("The elevated `hostednetwork` step did not finish within 120 s.");
                exit(1);
            }
            ElevatedRun::Failed(e) => {
                eprintln!("error: {e}");
                exit(1);
            }
        }
        // the child's exit code says only that it ran; whether an access point is up is asked
        // of the WLAN service
        if network_started() {
            println!("Hosted network '{ssid}' started.");
            exit(0);
        }
        let best = platform::hosted_network::probe_backend(Some(app));
        eprintln!(
            "Could not start the legacy hosted network. `network start` drives only the netsh \
             tier; this machine's best tier is {}. Start the network from the desktop app.",
            best.as_str()
        );
        exit(1);
    }

    #[cfg(windows)]
    fn network_stop() -> ! {
        let _ = std::process::Command::new("netsh")
            .args(["wlan", "stop", "hostednetwork"])
            .status();
        // success is "not running afterwards", read back, not netsh's exit status: stopping a
        // network that was not running is not a failure
        if network_started() {
            eprintln!("Could not stop the legacy hosted network.");
            exit(1);
        }
        println!("Legacy hosted network stopped.");
        if win_host::mobile_hotspot_on() == Some(true) {
            println!(
                "(Windows Mobile Hotspot is on. `network stop` leaves it alone, since it may not \
                 be ScreenExtend's; turn it off in Settings > Network & internet > Mobile hotspot.)"
            );
        }
        exit(0);
    }

    #[cfg(windows)]
    fn network_status(m: &Matches) -> ! {
        let legacy = network_started();
        let hotspot = win_host::mobile_hotspot_on();
        let started = legacy || hotspot == Some(true);
        if wants_json(m) {
            println!(
                "{}",
                serde_json::json!({
                    "started": started,
                    "legacyHostedNetwork": legacy,
                    "mobileHotspot": hotspot,
                })
            );
        } else {
            let tier = match (legacy, hotspot == Some(true)) {
                (true, true) => " (legacy netsh network and Mobile Hotspot)",
                (true, false) => " (legacy netsh network)",
                (false, true) => " (Mobile Hotspot)",
                (false, false) => "",
            };
            println!(
                "Hosted network: {}{tier}",
                if started { "started" } else { "stopped" }
            );
        }
        exit(0);
    }

    #[cfg(not(windows))]
    fn network_start(_app: &tauri::AppHandle, _m: &Matches) -> ! {
        eprintln!("On macOS the hosted network is tied to the running host: start it from the app or `ScreenExtend serve` (it stops when the host exits).");
        exit(1);
    }

    #[cfg(not(windows))]
    fn network_stop() -> ! {
        eprintln!(
            "On macOS the hosted network stops when the host exits. Stop the app or `serve`."
        );
        exit(1);
    }

    #[cfg(not(windows))]
    fn network_status(_m: &Matches) -> ! {
        eprintln!("On macOS the hosted-network state lives in the running host (app or `serve`).");
        exit(1);
    }

    fn run_config(app: &tauri::AppHandle, m: &Matches) -> ! {
        let Some((name, sm)) = sub(m) else {
            eprintln!("usage: ScreenExtend config <list|get|set|path>");
            exit(2);
        };
        match name {
            "path" => {
                match crate::data_dir::config_dir(app) {
                    Ok(dir) => println!("{}", dir.join(CONFIG_STORE).display()),
                    Err(e) => {
                        eprintln!("error: {e}");
                        exit(1);
                    }
                }
                exit(0);
            }
            "list" => {
                let store = open_store(app);
                let entries = store.entries();
                if wants_json(sm) {
                    let map: serde_json::Map<String, Value> = entries.into_iter().collect();
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&Value::Object(map)).unwrap()
                    );
                } else if entries.is_empty() {
                    println!("(config is empty: run the app once to create it)");
                } else {
                    for (k, v) in entries {
                        println!("{k} = {v}");
                    }
                }
                exit(0);
            }
            "get" => {
                let store = open_store(app);
                let Some(key) = arg_str(sm, "key") else {
                    eprintln!("usage: ScreenExtend config get <key>");
                    exit(2);
                };
                match get_nested(&store, &key) {
                    Some(v) => println!("{v}"),
                    None => {
                        eprintln!("error: key `{key}` not found");
                        exit(1);
                    }
                }
                exit(0);
            }
            "set" => {
                let store = open_store(app);
                let (Some(key), Some(value)) = (arg_str(sm, "key"), arg_str(sm, "value")) else {
                    eprintln!("usage: ScreenExtend config set <key> <value>");
                    exit(2);
                };
                let parsed = serde_json::from_str::<Value>(&value)
                    .unwrap_or_else(|_| Value::String(value.clone()));
                // a refusal changes nothing: not the store's in-memory cache, and not the file,
                // because `store.save()` below never runs
                if let Err(e) = set_nested(&store, &key, parsed) {
                    eprintln!("error: {e}");
                    eprintln!("note: nothing was changed.");
                    exit(2);
                }
                if let Err(e) = store.save() {
                    eprintln!("error: failed to save config: {e}");
                    exit(1);
                }
                println!(
                    "set {key} = {}",
                    get_nested(&store, &key).unwrap_or(Value::Null)
                );
                report_live_apply(app);
                // the reload replays everything that can reach a live `AppState`; these two
                // are read once, when the servers and the pipelines are built
                if key.starts_with("serverPorts") || key == "disableGpuEncode" {
                    println!("(This one is read at startup. Restart the host to apply it.)");
                }
                exit(0);
            }
            other => {
                eprintln!("error: unknown config subcommand `{other}`");
                exit(2);
            }
        }
    }

    fn run_stun(app: &tauri::AppHandle, m: &Matches) -> ! {
        use crate::streamer::config::DEFAULT_STUN_URL;

        let Some((name, sm)) = sub(m) else {
            eprintln!("usage: ScreenExtend stun <show|set|clear>");
            exit(2);
        };
        let store = open_store(app);
        match name {
            "show" => {
                let saved = cfg_str(&store, "stunUrls");
                let urls = saved
                    .clone()
                    .unwrap_or_else(|| DEFAULT_STUN_URL.to_string());
                let parsed = crate::streamer::session::parse_stun_urls(&urls);
                if wants_json(sm) {
                    println!(
                        "{}",
                        serde_json::json!({
                            "urls": parsed,
                            "configured": saved.is_some(),
                            "default": DEFAULT_STUN_URL,
                        })
                    );
                } else if parsed.is_empty() {
                    println!("STUN: disabled (host candidates only on every path)");
                } else {
                    println!("STUN: {}", parsed.join(", "));
                    if saved.is_none() {
                        println!("      (built-in default; nothing configured)");
                    }
                }
                exit(0);
            }
            "set" => {
                let Some(urls) = arg_str(sm, "urls") else {
                    eprintln!("usage: ScreenExtend stun set <urls>");
                    exit(2);
                };
                store.set("stunUrls", Value::String(urls.trim().to_string()));
                if let Err(e) = store.save() {
                    eprintln!("error: failed to save config: {e}");
                    exit(1);
                }
                println!("STUN servers saved. They apply the next time the host starts.");
                exit(0);
            }
            "clear" => {
                // the empty string, not a removed key: "no STUN at all" is a setting, and an
                // absent key means the built-in default
                store.set("stunUrls", Value::String(String::new()));
                if let Err(e) = store.save() {
                    eprintln!("error: failed to save config: {e}");
                    exit(1);
                }
                println!("STUN disabled. Cross-network joins will need a TURN relay.");
                exit(0);
            }
            other => {
                eprintln!("error: unknown `stun` subcommand `{other}`");
                exit(2);
            }
        }
    }

    fn run_turn(app: &tauri::AppHandle, m: &Matches) -> ! {
        let Some((name, sm)) = sub(m) else {
            eprintln!("usage: ScreenExtend turn <show|set|clear>");
            exit(2);
        };
        let store = open_store(app);
        match name {
            "show" => {
                let urls = cfg_str(&store, "turnConfig.urls").unwrap_or_default();
                let username = cfg_str(&store, "turnConfig.username").unwrap_or_default();
                let credential = cfg_str(&store, "turnConfig.credential").unwrap_or_default();
                if wants_json(sm) {
                    println!(
                        "{}",
                        serde_json::json!({"urls": urls, "username": username, "credential": credential})
                    );
                } else if urls.is_empty() {
                    println!("TURN relay: not configured");
                } else {
                    println!("URLs:       {urls}");
                    println!("Username:   {username}");
                    println!(
                        "Credential: {}",
                        if credential.is_empty() {
                            "(none)"
                        } else {
                            "(set)"
                        }
                    );
                }
                exit(0);
            }
            "set" => {
                let Some(urls) = arg_str(sm, "urls") else {
                    eprintln!(
                        "usage: ScreenExtend turn set <urls> [--username U] [--credential C]"
                    );
                    exit(2);
                };
                let obj = serde_json::json!({
                    "urls": urls.trim(),
                    "username": arg_str(sm, "username").unwrap_or_default().trim(),
                    "credential": arg_str(sm, "credential").unwrap_or_default().trim(),
                });
                store.set("turnConfig", obj);
                if let Err(e) = store.save() {
                    eprintln!("error: failed to save config: {e}");
                    exit(1);
                }
                println!("TURN relay saved.");
                report_live_apply(app);
                exit(0);
            }
            "clear" => {
                store.set(
                    "turnConfig",
                    serde_json::json!({"urls": "", "username": "", "credential": ""}),
                );
                if let Err(e) = store.save() {
                    eprintln!("error: failed to save config: {e}");
                    exit(1);
                }
                println!("TURN relay cleared.");
                report_live_apply(app);
                exit(0);
            }
            other => {
                eprintln!("error: unknown turn subcommand `{other}`");
                exit(2);
            }
        }
    }

    fn run_account(app: &tauri::AppHandle, m: &Matches) -> ! {
        let Some((name, sm)) = sub(m) else {
            eprintln!("usage: ScreenExtend account <name|whoami|avatar>");
            exit(2);
        };
        match name {
            "whoami" => {
                println!("{}", crate::get_username());
                exit(0);
            }
            "name" => {
                let store = open_store(app);
                match arg_str(sm, "value") {
                    Some(value) => {
                        let trimmed = value.trim();
                        if trimmed.is_empty() {
                            eprintln!("error: name must not be empty");
                            exit(2);
                        }
                        store.set("name", Value::String(trimmed.to_string()));
                        if let Err(e) = store.save() {
                            eprintln!("error: failed to save config: {e}");
                            exit(1);
                        }
                        println!("Name set to {trimmed}");
                    }
                    None => {
                        println!("{}", cfg_str(&store, "name").unwrap_or_default());
                    }
                }
                exit(0);
            }
            "avatar" => run_avatar(app, sm),
            other => {
                eprintln!("error: unknown account subcommand `{other}`");
                exit(2);
            }
        }
    }

    fn run_avatar(app: &tauri::AppHandle, m: &Matches) -> ! {
        let Some((name, sm)) = sub(m) else {
            eprintln!("usage: ScreenExtend account avatar <set|remove|show>");
            exit(2);
        };
        match name {
            "set" => {
                let Some(path) = arg_str(sm, "path") else {
                    eprintln!("usage: ScreenExtend account avatar set <path>");
                    exit(2);
                };
                let bytes = match std::fs::read(&path) {
                    Ok(b) => b,
                    Err(e) => {
                        eprintln!("error: cannot read {path}: {e}");
                        exit(1);
                    }
                };
                if crate::write_avatar(&app.clone(), &bytes) {
                    println!("Avatar updated.");
                    exit(0);
                }
                eprintln!("error: failed to save avatar.");
                exit(1);
            }
            "remove" => {
                if crate::remove_avatar(app.clone()) {
                    println!("Avatar removed.");
                    exit(0);
                }
                eprintln!("error: failed to remove avatar.");
                exit(1);
            }
            "show" => {
                match crate::read_avatar(&app.clone()) {
                    Some(bytes) => println!("Avatar set ({} bytes).", bytes.len()),
                    None => println!("No avatar set (the default logo is used)."),
                }
                exit(0);
            }
            other => {
                eprintln!("error: unknown avatar subcommand `{other}`");
                exit(2);
            }
        }
    }

    fn run_autostart(app: &tauri::AppHandle, m: &Matches) -> ! {
        use tauri_plugin_autostart::ManagerExt;
        let Some((name, _)) = sub(m) else {
            eprintln!("usage: ScreenExtend autostart <enable|disable|status>");
            exit(2);
        };
        let manager = app.autolaunch();
        match name {
            "enable" => match manager.enable() {
                Ok(()) => {
                    println!("Launch at startup enabled.");
                    exit(0);
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    exit(1);
                }
            },
            "disable" => match manager.disable() {
                Ok(()) => {
                    println!("Launch at startup disabled.");
                    exit(0);
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    exit(1);
                }
            },
            "status" => {
                let enabled = manager.is_enabled().unwrap_or(false);
                println!(
                    "Launch at startup: {}",
                    if enabled { "enabled" } else { "disabled" }
                );
                exit(0);
            }
            other => {
                eprintln!("error: unknown autostart subcommand `{other}`");
                exit(2);
            }
        }
    }

    fn run_drivers(app: &tauri::AppHandle, m: &Matches) -> ! {
        let Some((name, sm)) = sub(m) else {
            eprintln!("usage: ScreenExtend drivers <install|remove|restart>");
            exit(2);
        };
        match name {
            "restart" => run_drivers_restart(app, sm),
            #[cfg(windows)]
            "install" => run_drivers_change(true),
            #[cfg(windows)]
            "remove" => run_drivers_change(false),
            #[cfg(not(windows))]
            "install" => {
                println!("Requesting elevation to install the virtual display driver…");
                platform::install_drivers(app.clone());
                println!("Driver install requested.");
                exit(0);
            }
            #[cfg(not(windows))]
            "remove" => {
                println!("Requesting elevation to remove the virtual display driver…");
                platform::remove_drivers(app.clone());
                println!("Driver removal requested.");
                exit(0);
            }
            other => {
                eprintln!("error: unknown drivers subcommand `{other}`");
                exit(2);
            }
        }
    }

    /// Whether the driver now answers the way a finished install (or removal) should.
    ///
    /// Busy counts as installed: the pipe exists and another process holds it. A pipe that
    /// exists and does not answer is neither, and is waited on, because a freshly installed
    /// driver host takes a moment to start serving.
    #[cfg(windows)]
    fn driver_change_landed(
        install: bool,
        backend: crate::windows_utils::virtual_display::DisplayBackend,
    ) -> bool {
        use crate::windows_utils::virtual_display::DisplayBackend;
        match backend {
            DisplayBackend::IddDriver | DisplayBackend::DriverBusy { .. } => install,
            DisplayBackend::DriverNotInstalled => !install,
            DisplayBackend::DriverNotResponding => false,
        }
    }

    /// `drivers install` / `drivers remove` on Windows: run the legacy subcommand elevated, wait
    /// for it, then ask the driver itself whether the change landed.
    ///
    /// The exit code is the verdict: 0 only when the driver answers as installed (or, for
    /// `remove`, is gone), so a script can tell "installed" from "the prompt was dismissed".
    #[cfg(windows)]
    fn run_drivers_change(install: bool) -> ! {
        use crate::windows_utils::virtual_display::probe_display_backend_fresh;
        use std::time::{Duration, Instant};

        let (verb, legacy) = if install {
            ("install", "installdrivers")
        } else {
            ("remove", "removedrivers")
        };
        println!("Requesting elevation to {verb} the virtual display driver…");
        // the child's exit code is reported, but the driver's own answer below is the verdict:
        // a `nefconc` step can fail on a machine whose driver was already there and still works
        let code = match win_host::run_elevated_and_wait(&[legacy], Duration::from_secs(180)) {
            win_host::Elevated::Exited(code) => code,
            win_host::Elevated::Declined => {
                eprintln!("The administrator prompt was dismissed; nothing was changed.");
                exit(1);
            }
            win_host::Elevated::TimedOut => {
                eprintln!("The elevated `{legacy}` step did not finish within 180 s.");
                exit(1);
            }
            win_host::Elevated::Failed(e) => {
                eprintln!("error: {e}");
                exit(1);
            }
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        let backend = loop {
            let backend = probe_display_backend_fresh();
            if driver_change_landed(install, backend) || Instant::now() >= deadline {
                break backend;
            }
            std::thread::sleep(Duration::from_millis(500));
        };
        if driver_change_landed(install, backend) {
            if code != 0 {
                eprintln!(
                    "note: the elevated `{legacy}` step exited {code}, but the driver answers \
                     as {}.",
                    backend.as_str()
                );
            }
            println!(
                "Virtual display driver {}.",
                if install { "installed" } else { "removed" }
            );
            exit(0);
        }
        eprintln!(
            "The elevated `{legacy}` step exited {code}, and the driver now answers as {}; the \
             {verb} did not take effect.",
            backend.as_str()
        );
        exit(1);
    }

    /// `drivers restart`: restart the virtual display driver in place to free what it has leaked.
    ///
    /// The order is deliberate: every refusal the user can fix (a host in the way) comes before
    /// the elevation check, so the unelevated run tells the whole story, and the elevated run
    /// checks the same things again because it is the one that acts. Every exit writes
    /// `--report` when given: the only channel back to a desktop app that started this via UAC.
    #[cfg(windows)]
    fn run_drivers_restart(app: &tauri::AppHandle, m: &Matches) -> ! {
        use crate::windows_utils::driver_health as dh;
        let (code, outcome) = drivers_restart_in_process(app);
        // every exit writes `--report` when given: the only channel back to a desktop app that
        // started this via UAC
        if let Some(path) = arg_str(m, "report") {
            dh::write_report(std::path::Path::new(&path), &outcome);
        }
        if code == dh::EXIT_RESTARTED {
            println!("{}", outcome.detail);
        } else {
            eprintln!("error: {}", outcome.detail);
        }
        exit(code);
    }

    /// The restart itself, for `drivers restart` and `repair --driver restart`.
    ///
    /// The order is deliberate: every refusal the user can fix (a host in the way) comes before
    /// the elevation check, so the unelevated run tells the whole story, and the elevated run
    /// checks the same things again because it is the one that acts.
    #[cfg(windows)]
    fn drivers_restart_in_process(app: &tauri::AppHandle) -> (i32, crate::DriverRestartOutcome) {
        use crate::windows_utils::driver_health as dh;
        use crate::DriverRestartOutcome;

        fn outcome(reason: &str, detail: String) -> DriverRestartOutcome {
            DriverRestartOutcome {
                ok: false,
                reason: reason.to_string(),
                detail,
                ..Default::default()
            }
        }

        let devices = match dh::find_driver_devices() {
            Ok(d) => d,
            Err(e) => {
                return (
                    dh::EXIT_FAILED,
                    outcome(
                        "failed",
                        format!("could not enumerate display devices: {e}"),
                    ),
                )
            }
        };
        if devices.is_empty() {
            return (
                dh::EXIT_NOT_INSTALLED,
                outcome(
                    "notInstalled",
                    "the ScreenExtend display driver is not installed; nothing to restart \
                     (`ScreenExtend drivers install`)"
                        .to_string(),
                ),
            );
        }
        let ids: Vec<&str> = devices.iter().map(|d| d.instance_id.as_str()).collect();
        println!("Display driver device: {}", ids.join(", "));

        let before = dh::read_health();
        println!("Before: {}", before.detail);

        // refused if it would take displays from a host: this data directory's instance, or any
        // other one (the driver's display list is machine-wide)
        let ctrl = crate::data_dir::local_data_dir(app)
            .ok()
            .map(|d| d.join(single_instance::CTRL_FILE));
        let (stats, running_pid) = match &ctrl {
            Some(path) => (
                single_instance::query_running_instance(path, single_instance::Command::Stats)
                    .and_then(|r| serde_json::from_str::<Value>(r.trim()).ok()),
                single_instance::running_instance_pid_at(path),
            ),
            None => (None, None),
        };
        let others = platform::virtual_display::sibling_processes();
        let monitors = platform::virtual_display::driver_monitor_count();
        if let Some(refusal) = dh::restart_refusal(stats.as_ref(), running_pid, monitors, &others) {
            return (dh::EXIT_REFUSED, outcome("refused", refusal.sentence()));
        }

        // elevation only now: every refusal the user can fix has already been reported
        if !elevated_command::Command::is_elevated() {
            return (
                dh::EXIT_NOT_ELEVATED,
                outcome(
                    "notElevated",
                    "restarting a device needs Administrator: run this from an elevated \
                     terminal, or let the desktop app ask for it"
                        .to_string(),
                ),
            );
        }

        println!("Restarting…");
        match dh::restart_driver_devices() {
            Ok(n) => tprintln!(
                "[driver-restart] restarted {n} device(s): {}",
                ids.join(", ")
            ),
            Err(dh::RestartError::NeedsReboot(why)) => {
                return (dh::EXIT_NEEDS_REBOOT, outcome("needsReboot", why))
            }
            Err(dh::RestartError::Api(why)) => return (dh::EXIT_FAILED, outcome("failed", why)),
        }
        let Some(new_pid) = dh::wait_until_ready(before.pid, dh::READY_TIMEOUT) else {
            return (
                dh::EXIT_TIMEOUT,
                outcome(
                    "timeout",
                    format!(
                        "the driver did not come back answering from a new host process within \
                         {} s",
                        dh::READY_TIMEOUT.as_secs()
                    ),
                ),
            );
        };
        let after = dh::read_health();
        println!("After:  {}", after.detail);
        (
            dh::EXIT_RESTARTED,
            DriverRestartOutcome {
                ok: true,
                reason: "restarted".to_string(),
                detail: format!(
                    "Display driver restarted: host pid {} → {new_pid}, commit {} MB → {} MB, \
                     threads {} → {}.",
                    before
                        .pid
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| "?".to_string()),
                    before.commit_mb,
                    after.commit_mb,
                    before.threads,
                    after.threads
                ),
                commit_mb_before: Some(before.commit_mb),
                commit_mb_after: Some(after.commit_mb),
            },
        )
    }

    #[cfg(windows)]
    fn repair_usage(msg: &str) -> ! {
        eprintln!("error: {msg}");
        eprintln!(
            "usage: ScreenExtend repair [--driver install|reinstall|restart] [--cert] \
             [--firewall] [--report <path>]"
        );
        exit(crate::repair_plan::EXIT_USAGE);
    }

    /// Write `--report` (once, never over an existing file) and exit with the overall code.
    #[cfg(windows)]
    fn repair_finish(
        report: Option<&std::path::Path>,
        nonce: &str,
        code: i32,
        fixes: Vec<crate::repair_plan::FixResult>,
    ) -> ! {
        use std::io::Write;
        if let Some(path) = report {
            let body = crate::repair_plan::RepairReport {
                nonce: nonce.to_string(),
                pid: std::process::id(),
                exit_code: code,
                fixes,
            };
            let written = serde_json::to_vec(&body)
                .map_err(|e| e.to_string())
                .and_then(|json| {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(path)
                        .and_then(|mut f| f.write_all(&json))
                        .map_err(|e| e.to_string())
                });
            if let Err(e) = written {
                eprintln!("error: could not write the report {}: {e}", path.display());
            }
        }
        exit(code);
    }

    /// `repair`: everything at startup that needs an administrator, in one elevated process, so
    /// the desktop app raises one UAC prompt for all of it. Each requested fix runs in order
    /// (certificate, driver, firewall) with the same in-process code as `drivers install`,
    /// `drivers restart` and the firewall Retry; nothing else is touched. The exit code is 0
    /// only when every requested fix landed.
    #[cfg(windows)]
    fn run_repair(app: &tauri::AppHandle, m: &Matches) -> ! {
        use crate::repair_plan::{self as rp, FixResult, RepairPlan, Simulate};
        use crate::windows_utils::admin_repair as ar;

        let simulate = match arg_str(m, "simulate") {
            None => None,
            Some(_) if !crate::envcfg::DEV_ENV => {
                repair_usage("--simulate exists only in developer builds")
            }
            Some(s) => Some(
                rp::parse_simulate(&s)
                    .unwrap_or_else(|| repair_usage(&format!("unknown --simulate `{s}`"))),
            ),
        };
        // a flag given twice is a caller that built its command line wrong; refuse it rather
        // than guess
        for flag in ["cert", "firewall"] {
            if m.args.get(flag).is_some_and(|d| d.occurrences > 1) {
                repair_usage(&format!("--{flag} given more than once"));
            }
        }
        let plan = RepairPlan::from_cli(
            arg_str(m, "driver").as_deref(),
            arg_flag(m, "cert"),
            arg_flag(m, "firewall"),
        )
        .unwrap_or_else(|e| repair_usage(&e));
        let nonce = arg_str(m, "nonce").unwrap_or_default();
        let report = arg_str(m, "report").map(std::path::PathBuf::from);

        // the report is the desktop app's only view of this run, so a path it cannot be written
        // to is refused before anything changes
        if let Some(path) = &report {
            let dir_ok = match path.parent() {
                Some(d) if d.as_os_str().is_empty() => true,
                Some(d) => d.is_dir(),
                None => false,
            };
            if !dir_ok {
                repair_usage(&format!(
                    "the report's folder does not exist: {}",
                    path.display()
                ));
            }
            if path.exists() {
                repair_usage(&format!(
                    "the report file already exists: {}",
                    path.display()
                ));
            }
            let marker = ar::started_path(path);
            let wrote = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&marker)
                .and_then(|mut f| {
                    use std::io::Write;
                    f.write_all(rp::started_marker(&nonce, std::process::id()).as_bytes())
                });
            if let Err(e) = wrote {
                repair_usage(&format!("cannot write {}: {e}", marker.display()));
            }
        }

        match simulate {
            Some(Simulate::Crash) => {
                eprintln!("simulated crash");
                std::process::abort();
            }
            Some(Simulate::Hang) => loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
            },
            _ => {}
        }
        // a simulation never touches the machine: listed fixes fail, the rest succeed
        let pretend = matches!(simulate, Some(Simulate::Ok | Simulate::Fail(_)));
        let failing = match &simulate {
            Some(Simulate::Fail(f)) => f.clone(),
            _ => Vec::new(),
        };

        if !pretend && !elevated_command::Command::is_elevated() {
            eprintln!(
                "error: `repair` needs Administrator: run it from an elevated terminal, or let \
                 the desktop app ask for it. Nothing was changed."
            );
            repair_finish(report.as_deref(), &nonce, rp::EXIT_NOT_ELEVATED, Vec::new());
        }

        let mut fixes = Vec::new();
        for name in plan.fixes() {
            println!("Repairing {name}…");
            let result = if failing.iter().any(|f| f == name) {
                FixResult {
                    fix: name.to_string(),
                    ok: false,
                    detail: "simulated failure".to_string(),
                }
            } else if pretend {
                FixResult {
                    fix: name.to_string(),
                    ok: true,
                    detail: "simulated".to_string(),
                }
            } else {
                match name {
                    rp::FIX_CERT => ar::fix_cert(app),
                    "driver-install" => ar::fix_driver_install(app, false),
                    "driver-reinstall" => ar::fix_driver_install(app, true),
                    "driver-restart" => {
                        let (code, outcome) = drivers_restart_in_process(app);
                        FixResult {
                            fix: name.to_string(),
                            ok: code == crate::windows_utils::driver_health::EXIT_RESTARTED,
                            detail: outcome.detail,
                        }
                    }
                    rp::FIX_FIREWALL => ar::fix_firewall(),
                    other => FixResult {
                        fix: other.to_string(),
                        ok: false,
                        detail: "unknown fix".to_string(),
                    },
                }
            };
            if result.ok {
                println!("  ok: {}", result.detail);
            } else {
                eprintln!("  FAILED: {}", result.detail);
            }
            fixes.push(result);
        }
        let code = rp::exit_code_for(&fixes);
        repair_finish(report.as_deref(), &nonce, code, fixes);
    }

    #[cfg(not(windows))]
    fn run_repair(_app: &tauri::AppHandle, _m: &Matches) -> ! {
        eprintln!(
            "error: `repair` is Windows-only; nothing here needs an administrator at startup"
        );
        exit(2);
    }

    #[cfg(not(windows))]
    fn run_drivers_restart(_app: &tauri::AppHandle, _m: &Matches) -> ! {
        eprintln!(
            "error: `drivers restart` is Windows-only; there is no display driver to restart here"
        );
        exit(2);
    }

    /// `doctor` exits 1 for an unsupported OS and 3 when the OS is fine but a
    /// required permission is denied, so a support script can tell the two apart.
    const DOCTOR_EXIT_PERMISSION: i32 = 3;

    fn tri_state_label(state: &str) -> &'static str {
        match state {
            "granted" => "granted",
            "denied" => "MISSING",
            _ => "unknown",
        }
    }

    #[cfg(target_os = "macos")]
    fn tribool(v: Option<bool>) -> &'static str {
        match v {
            Some(true) => "true",
            Some(false) => "false",
            None => "unknown",
        }
    }

    fn run_doctor(app: &tauri::AppHandle, m: &Matches) -> ! {
        let report = platform::compatibility::check_system_requirements();
        let permissions = platform::permissions::probe_permissions();
        let drivers = driver_state(app);
        let permission_missing = permissions
            .iter()
            // the skippable rows (Accessibility, network access) hold the desktop gate but can be
            // skipped there; the verdict (exit 3) stays what it was: a host that cannot capture
            .any(|p| {
                p.required
                    && p.state == "denied"
                    && !matches!(
                        p.key.as_str(),
                        "accessibility" | "local_network" | "firewall"
                    )
            });

        #[cfg(target_os = "macos")]
        let probes = platform::permissions::raw_probes();
        #[cfg(target_os = "macos")]
        let identity = platform::permissions::identity_report();
        // AirPlay tier only: that backend drives the real Displays picker, and it fails by
        // macOS quietly not creating a display, so "does the picker list us at all?" is the one
        // question a user could otherwise never answer. `probe()` carries its own deadline.
        #[cfg(target_os = "macos")]
        let airplay = if platform::virtual_display::probe_display_backend()
            == platform::virtual_display::DisplayBackend::AirPlayFallback
        {
            Some(platform::airplay::probe())
        } else {
            None
        };

        if wants_json(m) {
            #[allow(unused_mut)]
            let mut out = serde_json::json!({
                "os": { "name": report.os_name, "version": report.os_version, "supported": report.os_supported, "minimum": report.min_os_version },
                "backends": {
                    "capture": report.capture_backend,
                    "encoder": report.encoder_backend,
                    "display": report.display_backend,
                    "audio": report.audio_backend,
                    "hostedNetwork": report.hosted_network_backend,
                    "input": report.input_backend,
                },
                "unsupportedApis": report.unsupported_apis.iter().map(|a| serde_json::json!({
                    "key": a.key, "name": a.name, "description": a.description, "requiredVersion": a.required_version, "severity": a.severity,
                })).collect::<Vec<_>>(),
                "bareMinimumMissing": report.bare_minimum_missing(),
                "permissions": permissions.iter().map(|p| serde_json::json!({
                    "key": p.key, "name": p.name, "state": p.state, "required": p.required,
                    "relaunchRequired": p.relaunch_required, "description": p.description, "detail": p.detail,
                })).collect::<Vec<_>>(),
                "drivers": drivers.json,
            });
            #[cfg(target_os = "macos")]
            {
                out["macos"] = serde_json::json!({
                    "executable": identity.exe_path,
                    "bundle": identity.bundle_path,
                    "translocated": identity.translocated,
                    "designatedRequirement": identity.designated_requirement,
                    "quarantine": identity.quarantine,
                    "sip": identity.sip,
                    "osBuild": identity.os_version,
                    "pid": identity.pid,
                    "parentPid": identity.parent_pid,
                    "parentCommand": identity.parent_command,
                    "probes": {
                        "cgPreflightScreenCaptureAccess": probes.preflight,
                        "cgPreflightScreenCaptureAccessUs": probes.preflight_us,
                        "windowListNameProbe": probes.window_name,
                        "windowListNameProbeUs": probes.window_name_us,
                        "axIsProcessTrusted": probes.ax_trusted,
                        "axSystemWideElement": probes.ax_secondary,
                        "axSystemWideElementUs": probes.ax_secondary_us,
                        "screenCaptureKitAvailable": probes.sck_available,
                        "scShareableContent": probes.sck,
                        "scShareableContentUs": probes.sck_us,
                    },
                    "resetCommands": [
                        "tccutil reset ScreenCapture app.screenextend.desktop",
                        "tccutil reset Accessibility app.screenextend.desktop",
                    ],
                });
                if let Some(result) = &airplay {
                    out["macos"]["airplayPicker"] = match result {
                        Ok(devices) => serde_json::json!({ "devices": devices }),
                        Err(e) => serde_json::json!({ "error": e }),
                    };
                }
            }
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
            exit(doctor_code(report.os_supported, permission_missing));
        }

        println!(
            "Operating system: {} - {}",
            report.os_name, report.os_version
        );
        println!("Minimum required: {}", report.min_os_version);
        println!(
            "Supported:        {}",
            if report.os_supported { "yes" } else { "NO" }
        );
        println!("\nBackends:");
        println!("  Capture:        {}", report.capture_backend);
        println!("  Encoder:        {}", report.encoder_backend);
        println!("  Display:        {}", report.display_backend);
        println!("  Audio:          {}", report.audio_backend);
        println!("  Hosted network: {}", report.hosted_network_backend);
        println!("  Input:          {}", report.input_backend);
        if report.unsupported_apis.is_empty() {
            println!("\nAll capabilities available.");
        } else {
            println!("\nCapability notes:");
            for api in &report.unsupported_apis {
                println!(
                    "  [{}] {} ({}): {}",
                    api.severity, api.name, api.key, api.description
                );
            }
        }
        println!("\nDrivers:");
        for (label, value) in &drivers.rows {
            println!("  {label:<24} {value}");
        }
        if permissions.is_empty() {
            println!("\nPermissions: none are required on this platform.");
        } else {
            println!("\nPermissions:");
            for p in &permissions {
                println!(
                    "  [{}] {} ({})",
                    tri_state_label(&p.state),
                    p.name,
                    if p.required { "required" } else { "optional" }
                );
                println!("      {}", p.description);
                if !p.detail.is_empty() && p.detail != p.description {
                    println!("      {}", p.detail);
                }
                if p.relaunch_required {
                    println!("      Quit and reopen ScreenExtend for this to take effect.");
                }
            }
        }

        #[cfg(target_os = "macos")]
        {
            println!("\nmacOS TCC identity:");
            println!("  Executable:   {}", identity.exe_path);
            println!(
                "  Bundle:       {}",
                identity.bundle_path.as_deref().unwrap_or("(not a bundle)")
            );
            println!(
                "  Translocated: {}",
                if identity.translocated {
                    "YES (Gatekeeper is running a read-only copy; move the app to /Applications)"
                } else {
                    "no"
                }
            );
            println!("  Quarantine:   {}", identity.quarantine);
            println!("  SIP:          {}", identity.sip);
            println!("  OS build:     {}", identity.os_version);
            println!(
                "  Process:      pid {}, parent {} ({})",
                identity.pid, identity.parent_pid, identity.parent_command
            );
            println!("  Designated requirement (this is what TCC matches against):");
            for line in identity.designated_requirement.lines() {
                println!("    {line}");
            }
            println!("\nmacOS raw probes (read them against each other, not on their own):");
            println!(
                "  CGPreflightScreenCaptureAccess: {:<8} ({} us), cached per process; a false here means nothing on its own",
                tribool(probes.preflight),
                probes.preflight_us
            );
            println!(
                "  window-list name probe:         {:<8} ({} us), the live read; unknown means no other window was on screen",
                tribool(probes.window_name),
                probes.window_name_us
            );
            println!("  AXIsProcessTrusted:             {}", probes.ax_trusted);
            println!(
                "  AX system-wide element:         {:<8} ({} us)",
                probes.ax_secondary, probes.ax_secondary_us
            );
            println!("  ScreenCaptureKit available:     {}", probes.sck_available);
            println!(
                "  SCShareableContent:             {:<8} ({} us)",
                tribool(probes.sck),
                probes.sck_us
            );
            if let Some(result) = &airplay {
                println!("\nAirPlay Displays picker (this Mac is on the AirPlay display tier):");
                match result {
                    Ok(devices) if devices.is_empty() => {
                        println!("  the picker lists no AirPlay devices at all")
                    }
                    Ok(devices) => {
                        for name in devices {
                            println!("  {name}");
                        }
                        if !devices.iter().any(|d| d == "ScreenExtend") {
                            println!(
                                "  ScreenExtend is NOT listed - the receiver is not being \
                                 discovered, so no display can be created"
                            );
                        }
                    }
                    Err(e) => println!("  could not read the picker: {e}"),
                }
            }
            println!(
                "\nIf System Settings shows the toggle on but a probe above says denied, the grant \
                 is bound to\na different code identity. Reset it and grant again:\n  \
                 tccutil reset ScreenCapture app.screenextend.desktop\n  \
                 tccutil reset Accessibility app.screenextend.desktop"
            );
        }

        exit(doctor_code(report.os_supported, permission_missing));
    }

    fn doctor_code(os_supported: bool, permission_missing: bool) -> i32 {
        if !os_supported {
            1
        } else if permission_missing {
            DOCTOR_EXIT_PERMISSION
        } else {
            0
        }
    }

    /// Print the running host's log backlog.
    ///
    /// This process's own ring is empty (it started a moment ago), so the lines have to come
    /// from the host over the single-instance control socket. Without a host there is nothing
    /// to print and that is an error, not an empty success.
    fn run_logs(app: &tauri::AppHandle, m: &Matches) -> ! {
        let take = arg_str(m, "lines")
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(usize::MAX);

        let Ok(dir) = crate::data_dir::local_data_dir(app) else {
            eprintln!("error: could not resolve app data directory");
            exit(1);
        };
        let reply = single_instance::query_running_instance(
            &dir.join(single_instance::CTRL_FILE),
            single_instance::Command::Logs,
        );
        let Some(reply) = reply else {
            eprintln!(
                "No running ScreenExtend instance to read logs from.\n\
                 The backlog lives in the host process; start one with `ScreenExtend serve` \
                 or open the app."
            );
            // the backlog died with the host, but the reason it ended did not: this is what
            // tells a host that quit on request from one that vanished
            match crate::exit_reason::previous_summary(&dir) {
                Some(summary) => eprintln!("{summary}"),
                None => eprintln!(
                    "The last host left no exit record, so it did not end through any route \
                     ScreenExtend owns: it was terminated from outside, or it faulted."
                ),
            }
            exit(1);
        };

        let lines: Vec<&str> = reply.lines().collect();
        if lines.is_empty() {
            println!("(the running host has not logged anything yet)");
            exit(0);
        }
        let start = lines.len().saturating_sub(take);
        for line in &lines[start..] {
            println!("{line}");
        }
        exit(0);
    }

    fn run_update(app: &tauri::AppHandle, m: &Matches) -> ! {
        use tauri_plugin_updater::UpdaterExt;
        let Some((name, _)) = sub(m) else {
            eprintln!("usage: ScreenExtend update <check|install>");
            exit(2);
        };
        let updater = match app.updater() {
            Ok(u) => u,
            Err(e) => {
                eprintln!("error: updater unavailable: {e}");
                exit(1);
            }
        };
        match name {
            "check" => match tauri::async_runtime::block_on(updater.check()) {
                Ok(Some(update)) => {
                    println!("Update available: v{}", update.version);
                    if let Some(body) = &update.body {
                        if !body.trim().is_empty() {
                            println!("\n{}", body.trim());
                        }
                    }
                    exit(0);
                }
                Ok(None) => {
                    println!("You're up to date (v{}).", env!("CARGO_PKG_VERSION"));
                    exit(0);
                }
                Err(e) => {
                    eprintln!("error: update check failed: {e}");
                    exit(1);
                }
            },
            "install" => match tauri::async_runtime::block_on(updater.check()) {
                Ok(Some(update)) => {
                    println!("Downloading v{}…", update.version);
                    let result = tauri::async_runtime::block_on(
                        update.download_and_install(|_chunk, _total| {}, || {}),
                    );
                    match result {
                        Ok(()) => {
                            println!("Installed. Restarting…");
                            app.restart();
                        }
                        Err(e) => {
                            eprintln!("error: install failed: {e}");
                            exit(1);
                        }
                    }
                }
                Ok(None) => {
                    println!("Already up to date.");
                    exit(0);
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    exit(1);
                }
            },
            other => {
                eprintln!("error: unknown update subcommand `{other}`");
                exit(2);
            }
        }
    }

    fn run_stop(app: &tauri::AppHandle) -> ! {
        let Ok(dir) = crate::data_dir::local_data_dir(app) else {
            eprintln!("error: could not resolve app data directory");
            exit(1);
        };
        let ctrl_path = dir.join(single_instance::CTRL_FILE);
        // the lock is the authority on whether anything is running: a control file left behind
        // by a crashed run would otherwise have us dial whatever now owns that recycled port
        if !host_running(app) {
            single_instance::clear_control_file(&ctrl_path);
            eprintln!("No running ScreenExtend instance found.");
            exit(1);
        }
        if single_instance::signal_running_instance(&ctrl_path, single_instance::Command::Quit) {
            println!("Asked the running instance to quit.");
            exit(0);
        }
        eprintln!("A ScreenExtend host is running but is not answering on its control port.");
        exit(1);
    }

    fn run_display_settings() -> ! {
        #[cfg(windows)]
        let spawned = std::process::Command::new("control")
            .arg("desk.cpl")
            .spawn()
            .is_ok();
        #[cfg(target_os = "macos")]
        let spawned = std::process::Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.displays")
            .spawn()
            .is_ok();
        if spawned {
            println!("Opened display settings.");
            exit(0);
        }
        eprintln!("Could not open display settings.");
        exit(1);
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn forgetting_a_device_drops_its_rows_and_keeps_a_ban() {
            let devices = vec![
                serde_json::json!({ "token": "a", "scale": 100 }),
                serde_json::json!({ "token": "b", "scale": 150 }),
                serde_json::json!({ "ip": "10.0.0.9" }),
            ];
            let known = vec![
                serde_json::json!({ "token": "a", "banned": false }),
                serde_json::json!({ "token": "b", "banned": false }),
            ];
            let (d, k) = rows_without_device(devices.clone(), known, "a");
            assert_eq!(d, vec![devices[1].clone(), devices[2].clone()]);
            assert_eq!(
                k,
                vec![serde_json::json!({ "token": "b", "banned": false })]
            );

            // removing is not unbanning: the row that holds the ban stays
            let known = vec![serde_json::json!({ "token": "a", "banned": true })];
            let (_, k) = rows_without_device(Vec::new(), known.clone(), "a");
            assert_eq!(k, known);
        }

        #[cfg(windows)]
        #[test]
        fn a_driver_change_lands_only_on_the_drivers_own_answer() {
            use crate::windows_utils::virtual_display::DisplayBackend as B;
            assert!(driver_change_landed(true, B::IddDriver));
            assert!(driver_change_landed(
                true,
                B::DriverBusy { holder: Some(4) }
            ));
            assert!(!driver_change_landed(true, B::DriverNotInstalled));
            assert!(!driver_change_landed(true, B::DriverNotResponding));
            assert!(driver_change_landed(false, B::DriverNotInstalled));
            assert!(!driver_change_landed(false, B::IddDriver));
            assert!(!driver_change_landed(false, B::DriverNotResponding));
        }

        #[test]
        fn an_explicit_orientation_turns_auto_orientation_off() {
            assert_eq!(orientation_write(Some("Portrait"), None), Ok(Some(false)));
            assert_eq!(
                orientation_write(Some("Portrait"), Some("off")),
                Ok(Some(false))
            );
            assert!(orientation_write(Some("Landscape"), Some("on")).is_err());
            assert_eq!(orientation_write(None, Some("on")), Ok(Some(true)));
            assert_eq!(orientation_write(None, None), Ok(None));
        }

        fn set(existing: Option<Value>, key: &str, value: Value) -> Result<Value, String> {
            let parts: Vec<&str> = key.split('.').collect();
            plan_set(existing, &parts, value)
        }

        /// `config set devices.0.refreshRate 30` on a store with no `devices` key must write
        /// row 0 of an array, never `{"0": {...}}`: an object where the schema says array is not
        /// iterable, and the app does not start.
        #[test]
        fn a_numeric_segment_under_an_array_is_an_index_and_never_an_object_key() {
            let written = set(None, "devices.0.refreshRate", Value::from(30)).unwrap();
            assert!(
                written.is_array(),
                "devices must stay an array, got {written}"
            );
            assert_eq!(written, serde_json::json!([{ "refreshRate": 30 }]));
            // the shape that breaks startup
            assert_ne!(written, serde_json::json!({ "0": { "refreshRate": 30 } }));
        }

        /// An index may land on an existing row or append one, and nothing else. An array with a
        /// hole in it is not something any reader on either side can be given.
        #[test]
        fn an_index_past_the_end_is_refused_rather_than_leaving_a_hole() {
            let one = serde_json::json!([{ "token": "a", "refreshRate": 60 }]);

            let edited = set(Some(one.clone()), "devices.0.refreshRate", Value::from(30)).unwrap();
            assert_eq!(
                edited,
                serde_json::json!([{ "token": "a", "refreshRate": 30 }])
            );

            let appended =
                set(Some(one.clone()), "devices.1.refreshRate", Value::from(90)).unwrap();
            assert_eq!(
                appended,
                serde_json::json!([{ "token": "a", "refreshRate": 60 }, { "refreshRate": 90 }])
            );

            let hole = set(Some(one), "devices.2.refreshRate", Value::from(90)).unwrap_err();
            assert!(hole.contains("past the end"), "{hole}");
            assert!(hole.contains("next free row is 1"), "{hole}");
        }

        /// A path that would turn one container into another is refused, and refused *before*
        /// anything is written: `set_nested` returns the error and `store.set` never runs.
        #[test]
        fn a_write_may_not_change_a_container_type() {
            let cases: [(Option<Value>, &str, Value, &str); 6] = [
                // an array cannot be addressed by name...
                (
                    Some(serde_json::json!([])),
                    "devices.first.refreshRate",
                    Value::from(30),
                    "not a key in it",
                ),
                // ...and cannot be replaced by an object
                (None, "devices", serde_json::json!({ "0": {} }), "an array"),
                // an object cannot be replaced by an array, or by a scalar
                (None, "serverPorts", serde_json::json!([8080]), "an object"),
                (
                    None,
                    "serverPorts",
                    Value::String("8080".into()),
                    "an object",
                ),
                // a scalar has nothing underneath it
                (None, "name.first", Value::from(1), "names nothing"),
                // a stored value of the wrong container type is not quietly rebuilt
                // underneath the caller
                (
                    Some(serde_json::json!({ "0": { "refreshRate": 30 } })),
                    "devices.0.refreshRate",
                    Value::from(60),
                    "refusing to change its type",
                ),
            ];
            for (existing, key, value, expected) in cases {
                let err = set(existing, key, value).unwrap_err();
                assert!(err.contains(expected), "`{key}` -> {err}");
            }
        }

        /// The value itself has to be what the config declares, or `config set` is a way to write
        /// a document the editor would reject and the app would have to ignore.
        #[test]
        fn the_written_value_has_to_match_the_declared_type() {
            assert!(set(None, "disconnectGraceSecs", Value::String("ten".into())).is_err());
            assert!(set(None, "publicSessionsEnabled", Value::from(1)).is_err());
            assert!(set(None, "stunUrls", serde_json::json!([])).is_err());
            assert!(set(None, "devices.0.remoteControl", Value::from(1)).is_err());
            assert!(set(None, "devices.0.scale", Value::from(1.5)).is_err());

            // accepted: the right types, including a whole-number float, which is what
            // `serde_json` makes of `150.0`
            assert!(set(None, "disconnectGraceSecs", Value::from(30)).is_ok());
            assert!(set(None, "devices.0.scale", Value::from(150.0)).is_ok());
            assert!(set(None, "zoomFactor", Value::from(1.25)).is_ok());
            assert!(set(None, "turnConfig.urls", Value::String("turn:x".into())).is_ok());
        }

        /// A key the table does not name is inert (`readStore` drops it), so writing one is
        /// allowed. It still may not break a container.
        #[test]
        fn an_unknown_key_is_writable_but_still_cannot_break_a_container() {
            assert_eq!(
                set(None, "somethingNew.nested", Value::from(1)).unwrap(),
                serde_json::json!({ "nested": 1 })
            );
            let err = set(
                Some(serde_json::json!([1, 2])),
                "somethingNew.nested",
                Value::from(1),
            )
            .unwrap_err();
            assert!(err.contains("holds an array"), "{err}");
        }

        /// `devices` an object, everything else fine: the replay has to apply everything else
        /// and say one line about what it dropped.
        #[test]
        fn a_malformed_key_costs_only_itself() {
            let saved: Saved = serde_json::from_value(serde_json::json!({
                "devices": { "0": { "refreshRate": 30 } },
                "knownDevices": "nope",
                "turnConfig": { "urls": "turn:relay:3478", "username": "u", "credential": "c" },
                "disconnectGraceSecs": 45,
                "legacyVolumeKeyProxy": true,
            }))
            .unwrap();

            assert_eq!(
                saved_globals(&saved),
                SavedGlobals {
                    turn_urls: "turn:relay:3478".into(),
                    turn_username: "u".into(),
                    turn_credential: "c".into(),
                    grace_secs: 45,
                    legacy_volume_key_proxy: true,
                }
            );
            assert!(saved_rows(&saved, "devices").is_empty());
            assert!(saved_rows(&saved, "knownDevices").is_empty());

            let faults = config_faults(&saved);
            assert!(
                faults.contains(
                    &"devices is not an array (an object with 1 key); ignoring it".to_string()
                ),
                "{faults:?}"
            );
            assert!(
                faults
                    .contains(&"knownDevices is not an array (a string); ignoring it".to_string()),
                "{faults:?}"
            );
            assert_eq!(faults.len(), 2, "{faults:?}");
        }

        #[test]
        fn every_malformed_global_falls_back_to_its_default() {
            let bad = |patch: Value| -> SavedGlobals {
                saved_globals(&serde_json::from_value(patch).unwrap())
            };
            let defaults = SavedGlobals {
                turn_urls: String::new(),
                turn_username: String::new(),
                turn_credential: String::new(),
                grace_secs: DEFAULT_DISCONNECT_GRACE_SECS,
                legacy_volume_key_proxy: false,
            };
            for patch in [
                serde_json::json!({}),
                serde_json::json!({ "turnConfig": [], "disconnectGraceSecs": "45", "legacyVolumeKeyProxy": "yes" }),
                serde_json::json!({ "turnConfig": null, "disconnectGraceSecs": null, "legacyVolumeKeyProxy": null }),
                serde_json::json!({ "turnConfig": "turn:x", "disconnectGraceSecs": -1, "legacyVolumeKeyProxy": 1 }),
            ] {
                assert_eq!(bad(patch.clone()), defaults, "{patch}");
            }
        }

        /// A row of the wrong type inside a well-formed array is named individually, and the
        /// rows around it still parse. Losing one device's settings is not losing them all.
        #[test]
        fn a_bad_row_is_named_and_the_rows_around_it_survive() {
            let saved: Saved = serde_json::from_value(serde_json::json!({
                "devices": [
                    { "token": "a", "refreshRate": 30 },
                    "not a device",
                    { "token": "b", "scale": "big" },
                ],
            }))
            .unwrap();
            let faults = config_faults(&saved);
            assert_eq!(
                faults,
                vec![
                    "devices[1] is not an object (a string); ignoring it".to_string(),
                    "devices[2].scale is not a whole number (a string); ignoring it".to_string(),
                ]
            );
            let parsed = parse_saved_devices(saved_rows(&saved, "devices"));
            assert_eq!(parsed.len(), 2);
            assert_eq!(parsed[0].token.as_deref(), Some("a"));
            assert_eq!(parsed[0].refresh_rate, 30);
            assert_eq!(parsed[1].token.as_deref(), Some("b"));
            // the bad field falls back to its default; the row survives
            assert_eq!(parsed[1].scale, 100);
        }

        /// A dotted read walks arrays by index, which is what makes `config get` able to name the
        /// row `config set` just wrote.
        #[test]
        fn a_dotted_read_indexes_arrays() {
            let saved: Saved = serde_json::from_value(serde_json::json!({
                "devices": [{ "token": "a" }, { "token": "b" }],
                "serverPorts": { "http": 8080 },
            }))
            .unwrap();
            assert_eq!(dig(&saved, "devices.1.token"), Some(Value::from("b")));
            assert_eq!(dig(&saved, "serverPorts.http"), Some(Value::from(8080)));
            // absent, wrong-typed and out-of-range paths are all simply not there
            assert_eq!(dig(&saved, "devices.9.token"), None);
            assert_eq!(dig(&saved, "devices.token"), None);
            assert_eq!(dig(&saved, "serverPorts.http.deeper"), None);
            assert_eq!(dig(&saved, "nothing.at.all"), None);
        }

        /// The table is the contract `scripts/test-config-editor.mjs` reads out of this file; a
        /// duplicate key in it would make one of the two entries unreachable and the cross-check
        /// would still pass.
        #[test]
        fn the_shape_table_names_each_key_once() {
            fn check(shape: &'static Shape, label: &str) {
                if let Shape::Object(fields) = shape {
                    let mut seen = std::collections::HashSet::new();
                    for (name, child) in fields.iter() {
                        assert!(seen.insert(*name), "{label}.{name} is listed twice");
                        check(child, &format!("{label}.{name}"));
                    }
                } else if let Shape::Array(item) = shape {
                    check(item, &format!("{label}[]"));
                }
            }
            check(config_shape(), "config");
        }

        /// A minted id may only ever be reached when no host answered: any id but the running
        /// host's makes every URL and QR unjoinable.
        #[test]
        fn a_running_host_is_never_answered_with_an_invented_session_id() {
            let live = || Some("WLZ7JHNBC2RG".to_string());
            let bogus = || "793LNG2XGM4V".to_string();

            let (id, source) = resolve_session_id(None, live(), bogus);
            assert_eq!(id, "WLZ7JHNBC2RG");
            assert_eq!(source, IdSource::Host);

            // an explicit --session-id is the operator's call: it builds URLs for a session
            // this machine need not be serving at all
            let (id, source) = resolve_session_id(Some("GIVEN1234567".into()), live(), bogus);
            assert_eq!(id, "GIVEN1234567");
            assert_eq!(source, IdSource::Flag);

            // only with nothing answering is a fresh id the right answer, and the source says so
            let (id, source) = resolve_session_id(None, None, bogus);
            assert_eq!(id, "793LNG2XGM4V");
            assert_eq!(source, IdSource::Generated);
            assert_eq!(source.as_str(), "generated");
        }

        /// A host that is up but has not minted credentials yet (the desktop app does that a
        /// moment after `setup`) must read as "no live session", not as an empty id that would
        /// then be printed into a URL.
        #[test]
        fn an_empty_session_id_from_the_host_is_not_a_session() {
            let info = crate::single_instance::SessionInfo::default();
            assert!(info.session_id.is_empty());
            let (id, source) = resolve_session_id(None, None, || "MINTED123456".to_string());
            assert_eq!((id.as_str(), source), ("MINTED123456", IdSource::Generated));
        }

        /// What `session new` and `status` print about the relay. "connecting" is not "ready",
        /// and saying so is the difference between a URL that works and one that 503s.
        #[test]
        fn the_relay_line_never_calls_a_pending_registration_ready() {
            let info = |state: &str, detail: &str| crate::single_instance::SessionInfo {
                session_id: "MQZ8VLBXBZPH".into(),
                otp: "418203".into(),
                public_sessions: true,
                cloud_state: state.into(),
                cloud_detail: detail.into(),
            };
            assert_eq!(
                describe_cloud(&info("registered", "Registered · x")),
                "Registered · x"
            );
            assert_eq!(describe_cloud(&info("registered", "")), "registered");
            assert!(describe_cloud(&info("connecting", "")).contains("not live yet"));
            assert_eq!(describe_cloud(&info("", "")), "not registered");
            assert_eq!(
                describe_cloud(&info("offline", "no route")),
                "offline · no route"
            );
            assert_eq!(describe_cloud(&info("error", "")), "error");
        }

        /// The shipped binary beside this test binary, or `SE_TEST_BIN`.
        fn shipped_binary() -> Option<std::path::PathBuf> {
            if let Ok(explicit) = crate::envcfg::var("SE_TEST_BIN") {
                let path = std::path::PathBuf::from(explicit);
                return path.exists().then_some(path);
            }
            // `.../target/<profile>/deps/screenextend-<hash>.exe` -> `.../target/<profile>/`
            let exe = std::env::current_exe().ok()?;
            let profile_dir = exe.parent()?.parent()?;
            let name = if cfg!(windows) {
                "ScreenExtend.exe"
            } else {
                "ScreenExtend"
            };
            let path = profile_dir.join(name);
            path.exists().then_some(path)
        }

        fn run_cli(bin: &std::path::Path, args: &[&str]) -> (bool, Value) {
            let out = std::process::Command::new(bin)
                .args(args)
                .output()
                .unwrap_or_else(|e| panic!("running `ScreenExtend {}`: {e}", args.join(" ")));
            let text = String::from_utf8_lossy(&out.stdout);
            // the GUI-subsystem binary attaches to the parent console, but a child process
            // has its stdout captured normally, so the JSON is the whole of it
            let value = serde_json::from_str::<Value>(text.trim()).unwrap_or_else(|e| {
                panic!(
                    "`ScreenExtend {}` did not print JSON ({e}):\n{text}\n{}",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr)
                )
            });
            (out.status.success(), value)
        }

        /// `qr` and `status` against a real `ScreenExtend serve`. The only test of the whole
        /// path: the host mints an id, the control socket answers `SESSION` with it, and the
        /// reporting commands print that id.
        #[test]
        #[ignore = "spawns a real headless host (single-instance lock, display driver, ports); run with --ignored --nocapture"]
        fn qr_and_status_report_the_session_a_live_serve_host_is_serving() {
            let Some(bin) = shipped_binary() else {
                crate::test_support::skip_because(
                    "the live serve session check",
                    "no ScreenExtend binary beside the test executable; build one or set SE_TEST_BIN",
                );
                return;
            };
            let (_, before) = run_cli(&bin, &["status", "--json"]);
            if before.get("hostRunning").and_then(|v| v.as_bool()) == Some(true) {
                crate::test_support::skip_because(
                    "the live serve session check",
                    "another ScreenExtend instance holds the single-instance lock",
                );
                return;
            }

            let session_id = generate_session_id();
            let otp = generate_otp();
            // by flag and file: a shipped build reads no environment variable
            let otp_file =
                std::env::temp_dir().join(format!("screenextend-test-otp-{}", std::process::id()));
            std::fs::write(&otp_file, &otp).expect("writing the OTP file");
            let mut host = std::process::Command::new(&bin)
                .args([
                    "serve",
                    "--no-cloud",
                    "--no-qr",
                    "--session-id",
                    &session_id,
                ])
                .arg("--otp-file")
                .arg(&otp_file)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawning the headless host");

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            let mut status = Value::Null;
            while std::time::Instant::now() < deadline {
                let (_, value) = run_cli(&bin, &["status", "--json"]);
                if value.get("hostRunning").and_then(|v| v.as_bool()) == Some(true)
                    && value.get("sessionId").and_then(|v| v.as_str()).is_some()
                {
                    status = value;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            let _ = std::fs::remove_file(&otp_file);

            let verdict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert_eq!(
                    status.get("sessionId").and_then(|v| v.as_str()),
                    Some(session_id.as_str()),
                    "`status --json` must report the id `serve` was given: {status}"
                );
                let (_, qr) = run_cli(&bin, &["qr", "-t", "lan", "--no-render", "--json"]);
                assert_eq!(
                    qr.get("sessionId").and_then(|v| v.as_str()),
                    Some(session_id.as_str()),
                    "`qr --json` minted its own id instead of reading the host's: {qr}"
                );
                assert_eq!(
                    qr.get("sessionIdSource").and_then(|v| v.as_str()),
                    Some("host")
                );
                for target in qr["targets"].as_array().unwrap_or(&Vec::new()) {
                    let url = target["url"].as_str().unwrap_or_default();
                    assert!(
                        url.contains(&session_id),
                        "join URL for another session: {url}"
                    );
                }

                // the write half: `session new` replaces the pair on the running host, and
                // the next `qr` reads the replacement back
                let (ok, minted) = run_cli(&bin, &["session", "new", "--no-render", "--json"]);
                assert!(ok, "`session new` failed: {minted}");
                assert_eq!(minted.get("applied").and_then(|v| v.as_bool()), Some(true));
                let fresh = minted["sessionId"].as_str().expect("a new id").to_string();
                assert_ne!(fresh, session_id);
                let (_, qr) = run_cli(&bin, &["qr", "-t", "lan", "--no-render", "--json"]);
                assert_eq!(
                    qr.get("sessionId").and_then(|v| v.as_str()),
                    Some(fresh.as_str()),
                    "the host did not take the new session: {qr}"
                );
            }));

            let _ = std::process::Command::new(&bin).arg("stop").status();
            let stopped = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while std::time::Instant::now() < stopped {
                match host.try_wait() {
                    Ok(Some(_)) => break,
                    _ => std::thread::sleep(std::time::Duration::from_millis(250)),
                }
            }
            let _ = host.kill();
            let _ = host.wait();
            if let Err(panic) = verdict {
                std::panic::resume_unwind(panic);
            }
        }

        /// `serve` has to replay trust as well as the display overrides, or a headless host
        /// started from the GUI's `config.json` un-bans every banned device.
        #[test]
        fn saved_trust_keys_on_the_token_and_skips_entries_that_address_nothing() {
            let known = serde_json::json!([
                { "token": "tok-banned", "ip": "192.168.1.9", "banned": true },
                { "token": "tok-ok", "ip": "192.168.1.10" },
                { "token": "  ", "ip": "" },
                { "ip": "192.168.1.11", "banned": true }
            ]);
            let parsed = parse_saved_trust(known.as_array().unwrap());
            assert_eq!(
                parsed,
                vec![
                    SavedTrust {
                        token: "tok-banned".into(),
                        ip: "192.168.1.9".into(),
                        banned: true
                    },
                    SavedTrust {
                        token: "tok-ok".into(),
                        ip: "192.168.1.10".into(),
                        banned: false
                    },
                    SavedTrust {
                        token: String::new(),
                        ip: "192.168.1.11".into(),
                        banned: true
                    },
                ]
            );
        }

        /// The desktop UI's `migrateConfig`, as `serve` and `devices` read it.
        #[test]
        fn an_unversioned_config_reads_old_device_defaults_as_the_new_ones() {
            let rows = serde_json::json!([
                { "token": "a", "videoQuality": 15, "systemAudio": false },
                { "token": "b", "videoQuality": 23, "systemAudio": false },
                { "token": "c", "videoQuality": 30, "systemAudio": true },
                { "token": "d" },
            ]);
            let rows = rows.as_array().unwrap();
            let read = |rows: &[Value]| -> Vec<(u32, bool)> {
                parse_saved_devices(rows)
                    .iter()
                    .map(|d| (d.video_quality, d.audio))
                    .collect()
            };
            let d = DEFAULT_VIDEO_QUALITY as u32;
            let on = crate::streamer::session::DEFAULT_AUDIO_ENABLED;
            assert!(
                on,
                "the audio half of version 1 assumes audio on by default"
            );
            let moved = [(d, true), (d, true), (30, true), (d, true)];
            assert_eq!(read(&migrated_device_rows(None, rows)), moved);
            assert_eq!(
                read(&migrated_device_rows(Some(&Value::from("1")), rows)),
                moved,
                "a malformed version reads as none"
            );
            let current = Value::from(CONFIG_VERSION);
            assert_eq!(
                read(&migrated_device_rows(Some(&current), rows)),
                [(15, false), (23, false), (30, true), (d, true)],
                "a 15 or an off written after the move is a choice"
            );
        }

        #[test]
        fn a_write_never_lowers_the_config_version() {
            assert_eq!(version_to_write(None), CONFIG_VERSION);
            assert_eq!(version_to_write(Some(&Value::from("x"))), CONFIG_VERSION);
            assert_eq!(version_to_write(Some(&Value::from(0))), CONFIG_VERSION);
            assert_eq!(
                version_to_write(Some(&Value::from(CONFIG_VERSION + 4))),
                CONFIG_VERSION + 4
            );
        }

        /// `config set devices.N.…` on an unversioned config: the other rows are migrated, the
        /// value written lands on top and survives, and the version is stamped.
        #[test]
        fn a_dotted_device_write_on_an_unversioned_config_survives_the_migration() {
            let stored = serde_json::json!([
                { "token": "a", "videoQuality": 15, "systemAudio": false },
                { "token": "b", "videoQuality": 15, "systemAudio": false },
            ]);
            let (rows, stamp) = plan_set_migrated(
                Some(stored.clone()),
                None,
                &["devices", "1", "videoQuality"],
                Value::from(15),
            )
            .unwrap();
            assert_eq!(stamp, Some(CONFIG_VERSION));
            let (rows, stamp2) = plan_set_migrated(
                Some(rows),
                stamp.map(Value::from).as_ref(),
                &["devices", "1", "systemAudio"],
                Value::Bool(false),
            )
            .unwrap();
            assert_eq!(stamp2, None, "already current");
            let d = DEFAULT_VIDEO_QUALITY as u64;
            assert_eq!(
                rows,
                serde_json::json!([
                    { "token": "a", "videoQuality": d, "systemAudio": true },
                    { "token": "b", "videoQuality": 15, "systemAudio": false },
                ])
            );
            // what the next reader makes of it: the written 15 and off stay
            let version = Value::from(CONFIG_VERSION);
            let reread = migrated_device_rows(Some(&version), rows.as_array().unwrap());
            assert_eq!(reread[1]["videoQuality"], 15);
            assert_eq!(reread[1]["systemAudio"], false);
            // a key outside `devices` stamps nothing, and a newer version is not lowered
            let (_, none) = plan_set_migrated(None, None, &["stunUrls"], Value::from("")).unwrap();
            assert_eq!(none, None);
            let newer = Value::from(CONFIG_VERSION + 1);
            let (same, none) = plan_set_migrated(
                Some(stored.clone()),
                Some(&newer),
                &["devices", "0", "videoQuality"],
                Value::from(20),
            )
            .unwrap();
            assert_eq!(none, None);
            assert_eq!(
                same[1]["videoQuality"], 15,
                "a current config is not migrated"
            );
            // the wrong container is still refused
            assert!(plan_set_migrated(
                Some(serde_json::json!({ "0": {} })),
                None,
                &["devices", "0", "videoQuality"],
                Value::from(15)
            )
            .is_err());
        }

        #[test]
        fn saved_devices_fill_gaps_and_carry_the_audio_output_pin() {
            let devices = serde_json::json!([
                { "token": "tok-a", "ip": "10.0.0.5" },
                {
                    "token": "tok-b",
                    "ip": "10.0.0.6", "scale": 150, "orientation": "Portrait",
                    "refreshRate": 120, "videoScale": 80, "videoQuality": 20,
                    "remoteControl": false, "systemAudio": true, "dpr": 2.0,
                    "pointerScope": "display", "autoFrameRate": true,
                    "audioOutputDeviceId": "speaker-1"
                },
                { "name": "neither a token nor an address" }
            ]);
            let parsed = parse_saved_devices(devices.as_array().unwrap());
            assert_eq!(
                parsed.len(),
                2,
                "an entry that names no device addresses nothing"
            );
            assert_eq!(
                parsed[0],
                SavedDevice {
                    token: Some("tok-a".into()),
                    ip: "10.0.0.5".into(),
                    scale: 100,
                    orientation: "Landscape".into(),
                    refresh_rate: 60,
                    video_scale: 100,
                    video_quality: DEFAULT_VIDEO_QUALITY as u32,
                    control: true,
                    dpr: 1.0,
                    // absent is the default: on
                    audio: true,
                    pointer_scope: "all".into(),
                    auto_frame_rate: false,
                    adaptive_quality: false,
                    native_dpr: true,
                    auto_orientation: true,
                    audio_output: None,
                }
            );
            assert_eq!(parsed[1].refresh_rate, 120);
            assert!(!parsed[1].control);
            assert!(parsed[1].audio);
            // a saved restriction survives the replay; an absent one is the unrestricted default
            assert_eq!(parsed[1].pointer_scope, "display");
            assert!(parsed[1].auto_frame_rate);
            assert_eq!(parsed[1].audio_output.as_deref(), Some("speaker-1"));
            assert_eq!(parsed[1].token.as_deref(), Some("tok-b"));
        }

        /// A row written before device tokens existed still parses, but cannot be replayed onto
        /// anything: the only thing it names is an address, and an address is handed on to the
        /// next device that asks for it.
        #[test]
        fn a_saved_row_with_no_token_parses_but_names_no_device() {
            let devices = serde_json::json!([{ "ip": "10.0.0.5", "scale": 150 }]);
            let parsed = parse_saved_devices(devices.as_array().unwrap());
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].token, None);
            assert_eq!(parsed[0].scale, 150);
        }
    }
}
