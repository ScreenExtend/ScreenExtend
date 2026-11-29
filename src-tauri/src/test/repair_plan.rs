use super::*;
use crate::firewall_policy::{RuleGap, PROFILE_PRIVATE, PROFILE_PUBLIC, PROTO_TCP, PROTO_UDP};

fn flags(keys: &[&str]) -> String {
    RepairPlan::from_gaps(keys).flags().join(" ")
}

#[test]
fn no_gaps_no_plan() {
    let plan = RepairPlan::from_gaps::<&str>(&[]);
    assert!(plan.is_empty());
    assert!(plan.flags().is_empty());
    assert!(plan.fixes().is_empty());
}

#[test]
fn each_gap_alone() {
    assert_eq!(flags(&[GAP_DRIVER_MISSING]), "--driver install");
    assert_eq!(flags(&[GAP_DRIVER_UNRESPONSIVE]), "--driver reinstall");
    assert_eq!(flags(&[GAP_DRIVER_RESTART]), "--driver restart");
    assert_eq!(flags(&[GAP_CERT]), "--cert");
    assert_eq!(flags(&[GAP_FIREWALL]), "--firewall");
}

#[test]
fn every_pair() {
    let cases: [(&str, &str, &str); 10] = [
        (
            GAP_DRIVER_MISSING,
            GAP_DRIVER_UNRESPONSIVE,
            "--driver reinstall",
        ),
        (GAP_DRIVER_MISSING, GAP_DRIVER_RESTART, "--driver install"),
        (GAP_DRIVER_MISSING, GAP_CERT, "--driver install"),
        (
            GAP_DRIVER_MISSING,
            GAP_FIREWALL,
            "--driver install --firewall",
        ),
        (
            GAP_DRIVER_UNRESPONSIVE,
            GAP_DRIVER_RESTART,
            "--driver reinstall",
        ),
        (GAP_DRIVER_UNRESPONSIVE, GAP_CERT, "--driver reinstall"),
        (
            GAP_DRIVER_UNRESPONSIVE,
            GAP_FIREWALL,
            "--driver reinstall --firewall",
        ),
        (GAP_DRIVER_RESTART, GAP_CERT, "--driver restart --cert"),
        (
            GAP_DRIVER_RESTART,
            GAP_FIREWALL,
            "--driver restart --firewall",
        ),
        (GAP_CERT, GAP_FIREWALL, "--cert --firewall"),
    ];
    for (a, b, want) in cases {
        assert_eq!(flags(&[a, b]), want, "{a} + {b}");
        assert_eq!(flags(&[b, a]), want, "{b} + {a} (order must not matter)");
    }
}

#[test]
fn all_at_once() {
    assert_eq!(flags(&ALL_GAPS), "--driver reinstall --firewall");
}

/// Every one of the 32 subsets against the rule written out a second way.
#[test]
fn every_subset_matches_the_rule() {
    for mask in 0u32..32 {
        let keys: Vec<&str> = ALL_GAPS
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, k)| *k)
            .collect();
        let has = |k| keys.contains(&k);
        let driver = if has(GAP_DRIVER_UNRESPONSIVE) {
            Some("reinstall")
        } else if has(GAP_DRIVER_MISSING) {
            Some("install")
        } else if has(GAP_DRIVER_RESTART) {
            Some("restart")
        } else {
            None
        };
        let cert = has(GAP_CERT) && !matches!(driver, Some("install" | "reinstall"));
        let mut want = Vec::new();
        if let Some(d) = driver {
            want.push("--driver".to_string());
            want.push(d.to_string());
        }
        if cert {
            want.push("--cert".to_string());
        }
        if has(GAP_FIREWALL) {
            want.push("--firewall".to_string());
        }
        let plan = RepairPlan::from_gaps(&keys);
        assert_eq!(plan.flags(), want, "{keys:?}");
        assert_eq!(plan.is_empty(), keys.is_empty(), "{keys:?}");
        // the flags parse back into the same plan, which is what the elevated side runs
        if !plan.is_empty() {
            let back =
                RepairPlan::from_cli(plan.driver.map(DriverFix::as_str), plan.cert, plan.firewall)
                    .unwrap();
            assert_eq!(back, plan);
        }
    }
}

#[test]
fn unknown_gap_keys_are_ignored() {
    assert!(RepairPlan::from_gaps(&["notifications", "driver-busy"]).is_empty());
}

#[test]
fn fixes_run_cert_then_driver_then_firewall() {
    let plan = RepairPlan {
        driver: Some(DriverFix::Restart),
        cert: true,
        firewall: true,
    };
    assert_eq!(plan.fixes(), vec!["cert", "driver-restart", "firewall"]);
}

#[test]
fn the_argument_list_is_complete() {
    let plan = RepairPlan::from_gaps(&[GAP_DRIVER_RESTART, GAP_FIREWALL]);
    assert_eq!(
        plan.args(r"C:\Users\a b\t.json", "n1", None),
        vec![
            "repair",
            "--driver",
            "restart",
            "--firewall",
            "--report",
            r"C:\Users\a b\t.json",
            "--nonce",
            "n1"
        ]
    );
    let sim = plan.args("r", "n", Some("crash"));
    assert_eq!(&sim[sim.len() - 2..], ["--simulate", "crash"]);
}

#[test]
fn the_cli_refuses_bad_plans() {
    assert!(RepairPlan::from_cli(None, false, false).is_err());
    assert!(RepairPlan::from_cli(Some("upgrade"), false, false).is_err());
    assert!(RepairPlan::from_cli(Some(""), true, false).is_err());
    assert_eq!(
        RepairPlan::from_cli(Some("install"), false, true).unwrap(),
        RepairPlan {
            driver: Some(DriverFix::Install),
            cert: false,
            firewall: true
        }
    );
}

fn observed(driver: DriverSeen) -> Observed {
    Observed {
        driver,
        needs_restart: false,
        cert_trusted: Some(true),
        firewall_rule: Ok(None),
    }
}

#[test]
fn a_healthy_machine_has_no_gaps() {
    assert!(gaps_from(&observed(DriverSeen::Answering)).is_empty());
}

#[test]
fn driver_states_map_to_one_gap_each() {
    assert_eq!(
        gaps_from(&observed(DriverSeen::Missing)),
        vec![GAP_DRIVER_MISSING]
    );
    assert_eq!(
        gaps_from(&observed(DriverSeen::Unresponsive)),
        vec![GAP_DRIVER_UNRESPONSIVE]
    );
    let leaking = Observed {
        needs_restart: true,
        ..observed(DriverSeen::Answering)
    };
    assert_eq!(gaps_from(&leaking), vec![GAP_DRIVER_RESTART]);
}

#[test]
fn a_busy_driver_is_never_a_driver_gap() {
    let busy = Observed {
        needs_restart: true,
        ..observed(DriverSeen::Busy)
    };
    assert!(gaps_from(&busy).is_empty());
    // the certificate is still the machine's, so that one stands
    let busy_no_cert = Observed {
        cert_trusted: Some(false),
        ..busy
    };
    assert_eq!(gaps_from(&busy_no_cert), vec![GAP_CERT]);
}

#[test]
fn the_certificate_only_counts_beside_an_installed_driver() {
    for (driver, want) in [
        (DriverSeen::Answering, vec![GAP_CERT]),
        (DriverSeen::Missing, vec![GAP_DRIVER_MISSING]),
        (DriverSeen::Unresponsive, vec![GAP_DRIVER_UNRESPONSIVE]),
    ] {
        let o = Observed {
            cert_trusted: Some(false),
            ..observed(driver)
        };
        assert_eq!(gaps_from(&o), want, "{driver:?}");
    }
    // a store that could not be read is not a missing certificate
    let unknown = Observed {
        cert_trusted: None,
        ..observed(DriverSeen::Answering)
    };
    assert!(gaps_from(&unknown).is_empty());
}

#[test]
fn any_uncovered_profile_or_protocol_is_a_firewall_gap() {
    let with = |v: Result<Option<RuleGap>, String>| Observed {
        firewall_rule: v,
        ..observed(DriverSeen::Answering)
    };
    for g in [
        RuleGap::Uncovered {
            profile: PROFILE_PRIVATE,
            protocol: PROTO_UDP,
        },
        RuleGap::Uncovered {
            profile: PROFILE_PUBLIC,
            protocol: PROTO_TCP,
        },
        RuleGap::Blocked {
            profile: PROFILE_PUBLIC,
        },
    ] {
        assert_eq!(gaps_from(&with(Ok(Some(g)))), vec![GAP_FIREWALL], "{g:?}");
    }
    // covered, or unreadable (which proves nothing either way)
    assert!(gaps_from(&with(Ok(None))).is_empty());
    assert!(gaps_from(&with(Err("COM said no".to_string()))).is_empty());
}

#[test]
fn everything_wrong_at_once() {
    let o = Observed {
        driver: DriverSeen::Answering,
        needs_restart: true,
        cert_trusted: Some(false),
        firewall_rule: Ok(Some(RuleGap::Blocked {
            profile: PROFILE_PUBLIC,
        })),
    };
    let gaps = gaps_from(&o);
    assert_eq!(gaps, vec![GAP_DRIVER_RESTART, GAP_CERT, GAP_FIREWALL]);
    assert_eq!(
        RepairPlan::from_gaps(&gaps).flags().join(" "),
        "--driver restart --cert --firewall"
    );
}

fn report_json(nonce: &str, exit_code: i32, fixes: &[(&str, bool)]) -> String {
    serde_json::to_string(&RepairReport {
        nonce: nonce.to_string(),
        pid: 42,
        exit_code,
        fixes: fixes
            .iter()
            .map(|(f, ok)| FixResult {
                fix: f.to_string(),
                ok: *ok,
                detail: String::new(),
            })
            .collect(),
    })
    .unwrap()
}

#[test]
fn reports_are_read_strictly() {
    assert_eq!(read_report(None, "n"), ReportRead::Missing);
    assert!(matches!(
        read_report(Some(""), "n"),
        ReportRead::Malformed(_)
    ));
    // a report caught halfway through being written
    let whole = report_json("n", 0, &[("firewall", true)]);
    assert!(matches!(
        read_report(Some(&whole[..whole.len() / 2]), "n"),
        ReportRead::Malformed(_)
    ));
    assert!(matches!(
        read_report(Some("{\"nonce\":\"n\"}"), "n"),
        ReportRead::Malformed(_)
    ));
    assert!(matches!(
        read_report(Some("[1,2,3]"), "n"),
        ReportRead::Malformed(_)
    ));
    assert_eq!(
        read_report(Some(&report_json("old", 0, &[])), "n"),
        ReportRead::Stale("old".to_string())
    );
    match read_report(Some(&whole), "n") {
        ReportRead::Ready(r) => assert_eq!(r.fixes.len(), 1),
        other => panic!("{other:?}"),
    }
    // the wire names are camelCase
    assert!(whole.contains("\"exitCode\""));
}

#[test]
fn a_partial_report_is_not_a_repair() {
    let plan = RepairPlan::from_gaps(&[GAP_CERT, GAP_FIREWALL]);
    let read = |json: String| match read_report(Some(&json), "n") {
        ReportRead::Ready(r) => r,
        other => panic!("{other:?}"),
    };
    let all = read(report_json("n", 0, &[("cert", true), ("firewall", true)]));
    assert!(report_complete(&plan, &all));
    assert_eq!(reason_for(&plan, &Waited::Finished(all)), "repaired");
    // one fix missing from the report, even with exit 0
    let short = read(report_json("n", 0, &[("cert", true)]));
    assert!(!report_complete(&plan, &short));
    assert_eq!(reason_for(&plan, &Waited::Finished(short)), "partial");
    let failed = read(report_json("n", 1, &[("cert", true), ("firewall", false)]));
    assert_eq!(reason_for(&plan, &Waited::Finished(failed)), "partial");
    // exit 0 with a failed entry is still not complete
    let lying = read(report_json("n", 0, &[("cert", true), ("firewall", false)]));
    assert!(!report_complete(&plan, &lying));
    let unelevated = read(report_json("n", EXIT_NOT_ELEVATED, &[]));
    assert_eq!(
        reason_for(&plan, &Waited::Finished(unelevated)),
        "notElevated"
    );
}

#[test]
fn exit_codes_follow_the_fixes() {
    let ok = FixResult {
        fix: "cert".into(),
        ok: true,
        detail: String::new(),
    };
    let bad = FixResult {
        ok: false,
        ..ok.clone()
    };
    assert_eq!(exit_code_for(&[]), EXIT_OK);
    assert_eq!(exit_code_for(std::slice::from_ref(&ok)), EXIT_OK);
    assert_eq!(exit_code_for(&[ok, bad]), EXIT_FAILED);
}

#[test]
fn started_markers_name_our_process_only() {
    let m = started_marker("abc", 1234);
    assert_eq!(read_started(Some(&m), "abc"), Some(1234));
    assert_eq!(read_started(Some(&m), "other"), None);
    assert_eq!(read_started(None, "abc"), None);
    assert_eq!(read_started(Some("abc"), "abc"), None);
    assert_eq!(read_started(Some("abc x"), "abc"), None);
    assert_eq!(read_started(Some("abc 1 2"), "abc"), None);
}

#[test]
fn shell_codes_from_elevated_command() {
    assert_eq!(launch_from_shell_code(Some(42)), Launch::Started);
    assert_eq!(launch_from_shell_code(Some(33)), Launch::Started);
    assert_eq!(launch_from_shell_code(Some(5)), Launch::Declined);
    assert_eq!(launch_from_shell_code(Some(2)), Launch::Failed(2));
    assert_eq!(launch_from_shell_code(Some(32)), Launch::Failed(32));
    assert_eq!(launch_from_shell_code(None), Launch::Failed(-1));
}

const LIMITS: WaitLimits = WaitLimits {
    start_grace: Duration::from_secs(30),
    timeout: Duration::from_secs(240),
};

#[test]
fn the_wait_ends_on_a_report_whatever_the_child_looks_like() {
    let r = match read_report(Some(&report_json("n", 0, &[])), "n") {
        ReportRead::Ready(r) => r,
        _ => unreachable!(),
    };
    for child in [
        Child::NotSeen,
        Child::Running,
        Child::Exited,
        Child::Unknown,
    ] {
        assert_eq!(
            judge_wait(
                &ReportRead::Ready(r.clone()),
                child,
                Duration::ZERO,
                &LIMITS
            ),
            Some(Waited::Finished(r.clone()))
        );
    }
}

#[test]
fn a_child_that_dies_midway_is_a_crash_not_a_timeout() {
    let s = Duration::from_secs(3);
    for read in [
        ReportRead::Missing,
        ReportRead::Malformed("eof".into()),
        ReportRead::Stale("x".into()),
    ] {
        assert!(matches!(
            judge_wait(&read, Child::Exited, s, &LIMITS),
            Some(Waited::Crashed(_))
        ));
        // a half-written report from a live child is waited on
        assert_eq!(judge_wait(&read, Child::Running, s, &LIMITS), None);
    }
}

#[test]
fn deadlines() {
    let m = ReportRead::Missing;
    assert_eq!(
        judge_wait(&m, Child::NotSeen, Duration::from_secs(29), &LIMITS),
        None
    );
    assert_eq!(
        judge_wait(&m, Child::NotSeen, Duration::from_secs(30), &LIMITS),
        Some(Waited::NotStarted)
    );
    // once started, only the long deadline applies, also when liveness is unreadable
    for child in [Child::Running, Child::Unknown] {
        assert_eq!(
            judge_wait(&m, child, Duration::from_secs(239), &LIMITS),
            None
        );
        assert_eq!(
            judge_wait(&m, child, Duration::from_secs(240), &LIMITS),
            Some(Waited::TimedOut)
        );
    }
    let plan = RepairPlan::from_gaps(&[GAP_FIREWALL]);
    assert_eq!(reason_for(&plan, &Waited::TimedOut), "timeout");
    assert_eq!(reason_for(&plan, &Waited::NotStarted), "notStarted");
    assert_eq!(reason_for(&plan, &Waited::Crashed("x".into())), "crashed");
}

#[test]
fn simulate_specs() {
    assert_eq!(parse_simulate("ok"), Some(Simulate::Ok));
    assert_eq!(parse_simulate("crash"), Some(Simulate::Crash));
    assert_eq!(parse_simulate("hang"), Some(Simulate::Hang));
    assert_eq!(
        parse_simulate("fail:cert, firewall"),
        Some(Simulate::Fail(vec!["cert".into(), "firewall".into()]))
    );
    assert_eq!(parse_simulate("fail:"), None);
    assert_eq!(parse_simulate("explode"), None);
}

#[test]
fn simulated_gap_specs() {
    assert_eq!(
        parse_simulated_gaps("driver-missing, firewall,bogus"),
        (false, vec![GAP_DRIVER_MISSING, GAP_FIREWALL])
    );
    assert_eq!(
        parse_simulated_gaps("only:cert-missing"),
        (true, vec![GAP_CERT])
    );
    assert_eq!(parse_simulated_gaps("only:"), (true, vec![]));
}

#[test]
fn every_fix_clears_the_gap_that_planned_it() {
    for mask in 1u32..32 {
        let keys: Vec<&str> = ALL_GAPS
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, k)| *k)
            .collect();
        let plan = RepairPlan::from_gaps(&keys);
        for gap in &keys {
            assert!(
                plan.fixes().iter().any(|f| gaps_fixed_by(f).contains(gap)),
                "{gap} in {keys:?} is planned but no fix clears it"
            );
        }
    }
}
