//! What Windows Defender Firewall's settings mean for this app, as pure functions.
//!
//! The COM reads and the elevated change live in `windows_utils::permissions`; the decisions
//! are here, platform-neutral, so they are tested on every host.

#![cfg_attr(not(windows), allow(dead_code))]

/// `NET_FW_PROFILE_TYPE2` bits.
pub const PROFILE_DOMAIN: i32 = 1;
pub const PROFILE_PRIVATE: i32 = 2;
pub const PROFILE_PUBLIC: i32 = 4;
pub const PROFILES: [i32; 3] = [PROFILE_DOMAIN, PROFILE_PRIVATE, PROFILE_PUBLIC];

/// `NET_FW_IP_PROTOCOL` values.
pub const PROTO_TCP: i32 = 6;
pub const PROTO_UDP: i32 = 17;
pub const PROTO_ANY: i32 = 256;

/// The name of the rule the app and its installer add.
pub const RULE_NAME: &str = "ScreenExtend";

/// One firewall rule, reduced to what decides whether it applies to this app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FwRule {
    /// `ApplicationName`, as stored.
    pub app: String,
    pub enabled: bool,
    pub inbound: bool,
    pub allow: bool,
    /// `NET_FW_PROFILE_TYPE2` bitmask (all profiles is `0x7FFFFFFF`).
    pub profiles: i32,
    pub protocol: i32,
}

/// One currently active profile's switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FwProfile {
    pub bit: i32,
    pub enabled: bool,
    /// "Block all incoming connections, including those in the list of allowed apps".
    pub block_all_inbound: bool,
    /// Inbound traffic with no matching rule is allowed (not the default).
    pub default_inbound_allow: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FwVerdict {
    /// The firewall is off for every active profile.
    Off,
    /// Inbound TCP and UDP for this exe are allowed on every active profile.
    Allowed,
    /// A rule blocks this exe on this profile (Windows creates one when its own "allow access"
    /// prompt is cancelled). A block rule beats any allow rule.
    Blocked { profile: i32 },
    /// The profile blocks every inbound connection whatever the rules say.
    BlockAll { profile: i32 },
    /// Nothing allows this protocol for this exe on this profile.
    NoRule { profile: i32, protocol: i32 },
    /// No active profile reported, so nothing can be concluded.
    NoProfile,
}

/// A path in the form Windows Firewall compares: no extended-length prefix, backslashes,
/// no surrounding quotes, case-folded (NTFS paths compare case-insensitively).
pub fn normalize_program(path: &str) -> String {
    let p = path.trim().trim_matches('"');
    let p = p
        .strip_prefix(r"\\?\")
        .or_else(|| p.strip_prefix(r"\??\"))
        .unwrap_or(p);
    p.replace('/', "\\").to_lowercase()
}

fn covers(rule_profiles: i32, profile: i32) -> bool {
    rule_profiles & profile != 0
}

fn matches_protocol(rule_protocol: i32, wanted: i32) -> bool {
    rule_protocol == PROTO_ANY || rule_protocol == wanted
}

/// Whether the firewall lets connections reach `exe` on the active profiles.
///
/// Rules are matched on `ApplicationName` only. A rule naming the exe through an environment
/// variable (`%ProgramFiles%\...`) is not matched: rules for an app are written with its full
/// path by Windows' own prompt, netsh and the installer alike.
pub fn evaluate_firewall(exe: &str, profiles: &[FwProfile], rules: &[FwRule]) -> FwVerdict {
    if profiles.is_empty() {
        return FwVerdict::NoProfile;
    }
    let exe = normalize_program(exe);
    let ours: Vec<&FwRule> = rules
        .iter()
        .filter(|r| r.enabled && r.inbound && normalize_program(&r.app) == exe)
        .collect();
    let on: Vec<&FwProfile> = profiles.iter().filter(|p| p.enabled).collect();
    if on.is_empty() {
        return FwVerdict::Off;
    }
    // refusals first, so the row names what actually stops traffic
    for p in &on {
        if p.block_all_inbound {
            return FwVerdict::BlockAll { profile: p.bit };
        }
        let blocked = ours.iter().any(|r| {
            !r.allow
                && covers(r.profiles, p.bit)
                && (matches_protocol(r.protocol, PROTO_UDP)
                    || matches_protocol(r.protocol, PROTO_TCP))
        });
        if blocked {
            return FwVerdict::Blocked { profile: p.bit };
        }
    }
    for p in &on {
        if p.default_inbound_allow {
            continue;
        }
        for protocol in [PROTO_UDP, PROTO_TCP] {
            let allowed = ours.iter().any(|r| {
                r.allow && covers(r.profiles, p.bit) && matches_protocol(r.protocol, protocol)
            });
            if !allowed {
                return FwVerdict::NoRule {
                    profile: p.bit,
                    protocol,
                };
            }
        }
    }
    FwVerdict::Allowed
}

/// Why this exe's own rules leave Windows a reason to ask about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleGap {
    /// A block rule for it (what a cancelled "allow access" prompt leaves behind).
    Blocked { profile: i32 },
    /// Nothing allows this protocol on this profile.
    Uncovered { profile: i32, protocol: i32 },
}

/// Whether the rules naming `exe` allow it inbound on every profile, TCP and UDP, with no block
/// rule. Stricter than [`evaluate_firewall`] on purpose: Windows raises its own "allow access"
/// dialog when the app first listens and its rules do not cover it, whatever the profile
/// switches say, and a profile that is off or inactive today is one network change away. The
/// HTTP servers listen on TCP and WebRTC on UDP, so both count.
pub fn rule_gap(exe: &str, rules: &[FwRule]) -> Option<RuleGap> {
    let exe = normalize_program(exe);
    let ours: Vec<&FwRule> = rules
        .iter()
        .filter(|r| r.enabled && r.inbound && normalize_program(&r.app) == exe)
        .collect();
    for bit in PROFILES {
        let blocked = ours.iter().any(|r| {
            !r.allow
                && covers(r.profiles, bit)
                && (matches_protocol(r.protocol, PROTO_UDP)
                    || matches_protocol(r.protocol, PROTO_TCP))
        });
        if blocked {
            return Some(RuleGap::Blocked { profile: bit });
        }
    }
    for bit in PROFILES {
        for protocol in [PROTO_UDP, PROTO_TCP] {
            let allowed = ours.iter().any(|r| {
                r.allow && covers(r.profiles, bit) && matches_protocol(r.protocol, protocol)
            });
            if !allowed {
                return Some(RuleGap::Uncovered {
                    profile: bit,
                    protocol,
                });
            }
        }
    }
    None
}

pub fn profile_name(bit: i32) -> &'static str {
    match bit {
        PROFILE_DOMAIN => "domain",
        PROFILE_PRIVATE => "private",
        PROFILE_PUBLIC => "public",
        _ => "current",
    }
}

/// The parameters for `cmd.exe` that replace this app's rule with one inbound allow rule for
/// `exe` (every profile, any protocol), in one elevated process so there is one UAC prompt.
///
/// Deleting first keeps a repeated Retry from piling up duplicates; `>nul` hides the "no rules
/// match" a first run prints. `/s` makes cmd strip exactly the outer quotes, `/v:off` keeps `!`
/// literal and `/d` skips AutoRun commands. Inside quotes cmd treats `&`, `|`, `<`, `>` and `^`
/// literally, so the only characters a path cannot carry here are `"` (would end the quoting)
/// and `%` (cmd expands variables even inside quotes): such a path, or a control character, or
/// a path that is not absolute, gets `None` and nothing runs.
pub fn firewall_allow_params(system_dir: &str, exe: &str) -> Option<String> {
    let system_dir = system_dir.trim_end_matches('\\');
    if !safe_path(system_dir) {
        return None;
    }
    let (delete, add) = netsh_rule_args(exe)?;
    let netsh = format!(r"{system_dir}\netsh.exe");
    Some(format!(
        "/d /v:off /s /c \"\"{netsh}\" {delete} >nul 2>&1 & \"{netsh}\" {add}\""
    ))
}

/// Absolute, and nothing cmd or netsh would reinterpret inside double quotes.
fn safe_path(s: &str) -> bool {
    !s.is_empty()
        && !s.chars().any(|c| c == '"' || c == '%' || c.is_control())
        && (s.as_bytes().get(1..3) == Some(b":\\") || s.starts_with(r"\\"))
}

/// netsh's own arguments for the two steps: drop this app's rule, then add the one allow rule.
/// Raw command-line text (the `program="..."` quoting is netsh's), for `raw_arg` or for cmd.
/// `None` for a path [`firewall_allow_params`] would refuse.
pub fn netsh_rule_args(exe: &str) -> Option<(String, String)> {
    if !safe_path(exe) || exe.starts_with(r"\\?\") {
        return None;
    }
    Some((
        // every inbound rule for this exe, whatever it is called: Windows names the block rules
        // a cancelled prompt leaves after the file description, not after ours
        format!("advfirewall firewall delete rule name=all dir=in program=\"{exe}\""),
        format!(
            "advfirewall firewall add rule name=\"{RULE_NAME}\" dir=in action=allow \
             program=\"{exe}\" enable=yes profile=any"
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = r"C:\Program Files\ScreenExtend\ScreenExtend.exe";
    const ALL: i32 = 0x7FFF_FFFF;

    fn rule(app: &str, allow: bool, profiles: i32, protocol: i32) -> FwRule {
        FwRule {
            app: app.to_string(),
            enabled: true,
            inbound: true,
            allow,
            profiles,
            protocol,
        }
    }

    fn on(bit: i32) -> FwProfile {
        FwProfile {
            bit,
            enabled: true,
            block_all_inbound: false,
            default_inbound_allow: false,
        }
    }

    fn off(bit: i32) -> FwProfile {
        FwProfile {
            enabled: false,
            ..on(bit)
        }
    }

    #[test]
    fn paths_compare_the_way_the_firewall_does() {
        assert_eq!(
            normalize_program(EXE),
            normalize_program(&EXE.to_uppercase())
        );
        assert_eq!(
            normalize_program(r"\\?\C:\Program Files\ScreenExtend\ScreenExtend.exe"),
            normalize_program(EXE)
        );
        assert_eq!(
            normalize_program("\"C:/Program Files/ScreenExtend/ScreenExtend.exe\" "),
            normalize_program(EXE)
        );
        assert_ne!(
            normalize_program(r"C:\Program Files\Other\ScreenExtend.exe"),
            normalize_program(EXE)
        );
    }

    #[test]
    fn the_firewall_off_everywhere_is_granted() {
        assert_eq!(
            evaluate_firewall(EXE, &[off(PROFILE_PRIVATE), off(PROFILE_PUBLIC)], &[]),
            FwVerdict::Off
        );
        // a block rule on a profile whose firewall is off stops nothing
        assert_eq!(
            evaluate_firewall(
                EXE,
                &[off(PROFILE_PRIVATE)],
                &[rule(EXE, false, ALL, PROTO_ANY)]
            ),
            FwVerdict::Off
        );
        assert_eq!(evaluate_firewall(EXE, &[], &[]), FwVerdict::NoProfile);
    }

    #[test]
    fn one_any_protocol_rule_for_every_profile_is_enough() {
        let rules = [rule(EXE, true, ALL, PROTO_ANY)];
        for profiles in [
            vec![on(PROFILE_PRIVATE)],
            vec![on(PROFILE_PUBLIC)],
            vec![on(PROFILE_DOMAIN), on(PROFILE_PRIVATE)],
        ] {
            assert_eq!(
                evaluate_firewall(EXE, &profiles, &rules),
                FwVerdict::Allowed
            );
        }
    }

    #[test]
    fn the_rules_windows_own_prompt_creates_count() {
        // "Allow access" for private networks: one TCP and one UDP rule
        let rules = [
            rule(EXE, true, PROFILE_PRIVATE, PROTO_TCP),
            rule(EXE, true, PROFILE_PRIVATE, PROTO_UDP),
        ];
        assert_eq!(
            evaluate_firewall(EXE, &[on(PROFILE_PRIVATE)], &rules),
            FwVerdict::Allowed
        );
        // ...which says nothing about a public network
        assert_eq!(
            evaluate_firewall(EXE, &[on(PROFILE_PUBLIC)], &rules),
            FwVerdict::NoRule {
                profile: PROFILE_PUBLIC,
                protocol: PROTO_UDP
            }
        );
        // only TCP allowed: the stream (UDP) still cannot get in
        assert_eq!(
            evaluate_firewall(
                EXE,
                &[on(PROFILE_PRIVATE)],
                &[rule(EXE, true, PROFILE_PRIVATE, PROTO_TCP)]
            ),
            FwVerdict::NoRule {
                profile: PROFILE_PRIVATE,
                protocol: PROTO_UDP
            }
        );
        assert_eq!(
            evaluate_firewall(
                EXE,
                &[on(PROFILE_PRIVATE)],
                &[rule(EXE, true, PROFILE_PRIVATE, PROTO_UDP)]
            ),
            FwVerdict::NoRule {
                profile: PROFILE_PRIVATE,
                protocol: PROTO_TCP
            }
        );
    }

    #[test]
    fn a_block_rule_beats_any_allow_rule() {
        // a cancelled Windows prompt leaves block rules behind
        let rules = [
            rule(EXE, true, ALL, PROTO_ANY),
            rule(EXE, false, PROFILE_PUBLIC, PROTO_UDP),
        ];
        assert_eq!(
            evaluate_firewall(EXE, &[on(PROFILE_PRIVATE)], &rules),
            FwVerdict::Allowed
        );
        assert_eq!(
            evaluate_firewall(EXE, &[on(PROFILE_PUBLIC)], &rules),
            FwVerdict::Blocked {
                profile: PROFILE_PUBLIC
            }
        );
    }

    #[test]
    fn rules_that_do_not_apply_are_ignored() {
        let mut disabled_block = rule(EXE, false, ALL, PROTO_ANY);
        disabled_block.enabled = false;
        let mut outbound_block = rule(EXE, false, ALL, PROTO_ANY);
        outbound_block.inbound = false;
        let icmp_block = rule(EXE, false, ALL, 1);
        let rules = [
            rule(EXE, true, ALL, PROTO_ANY),
            disabled_block,
            outbound_block,
            icmp_block,
            rule(r"C:\Other\app.exe", false, ALL, PROTO_ANY),
        ];
        assert_eq!(
            evaluate_firewall(EXE, &[on(PROFILE_PUBLIC)], &rules),
            FwVerdict::Allowed
        );
        // an allow rule for another program, or a disabled one, grants nothing
        let mut disabled_allow = rule(EXE, true, ALL, PROTO_ANY);
        disabled_allow.enabled = false;
        assert_eq!(
            evaluate_firewall(
                EXE,
                &[on(PROFILE_PUBLIC)],
                &[
                    rule(r"C:\Other\app.exe", true, ALL, PROTO_ANY),
                    disabled_allow
                ]
            ),
            FwVerdict::NoRule {
                profile: PROFILE_PUBLIC,
                protocol: PROTO_UDP
            }
        );
    }

    #[test]
    fn profile_switches_override_the_rules() {
        let block_all = FwProfile {
            block_all_inbound: true,
            ..on(PROFILE_PUBLIC)
        };
        assert_eq!(
            evaluate_firewall(EXE, &[block_all], &[rule(EXE, true, ALL, PROTO_ANY)]),
            FwVerdict::BlockAll {
                profile: PROFILE_PUBLIC
            }
        );
        let open = FwProfile {
            default_inbound_allow: true,
            ..on(PROFILE_PRIVATE)
        };
        assert_eq!(evaluate_firewall(EXE, &[open], &[]), FwVerdict::Allowed);
        // but an explicit block rule still blocks
        assert_eq!(
            evaluate_firewall(EXE, &[open], &[rule(EXE, false, ALL, PROTO_TCP)]),
            FwVerdict::Blocked {
                profile: PROFILE_PRIVATE
            }
        );
    }

    #[test]
    fn rule_gap_wants_every_profile_and_both_protocols() {
        let first = Some(RuleGap::Uncovered {
            profile: PROFILE_DOMAIN,
            protocol: PROTO_UDP,
        });
        assert_eq!(rule_gap(EXE, &[]), first);
        // the rule `repair --firewall` writes
        assert_eq!(rule_gap(EXE, &[rule(EXE, true, ALL, PROTO_ANY)]), None);
        // what Windows' own prompt leaves for "private networks": domain and public still ask
        let private = [
            rule(EXE, true, PROFILE_PRIVATE, PROTO_TCP),
            rule(EXE, true, PROFILE_PRIVATE, PROTO_UDP),
        ];
        assert_eq!(rule_gap(EXE, &private), first);
        // public-only rules, as this dev box's installed copy has
        let public = [
            rule(EXE, true, PROFILE_PUBLIC, PROTO_TCP),
            rule(EXE, true, PROFILE_PUBLIC, PROTO_UDP),
        ];
        assert_eq!(rule_gap(EXE, &public), first);
        // TCP everywhere but no UDP: WebRTC would still make Windows ask
        assert_eq!(rule_gap(EXE, &[rule(EXE, true, ALL, PROTO_TCP)]), first);
        assert_eq!(
            rule_gap(EXE, &[rule(EXE, true, ALL, PROTO_UDP)]),
            Some(RuleGap::Uncovered {
                profile: PROFILE_DOMAIN,
                protocol: PROTO_TCP
            })
        );
        // per-profile pieces that add up are enough
        let pieces: Vec<FwRule> = PROFILES
            .iter()
            .flat_map(|p| {
                [
                    rule(EXE, true, *p, PROTO_TCP),
                    rule(EXE, true, *p, PROTO_UDP),
                ]
            })
            .collect();
        assert_eq!(rule_gap(EXE, &pieces), None);
    }

    #[test]
    fn rule_gap_ignores_rules_that_do_not_apply_and_honours_blocks() {
        let mut disabled = rule(EXE, true, ALL, PROTO_ANY);
        disabled.enabled = false;
        let mut outbound = rule(EXE, true, ALL, PROTO_ANY);
        outbound.inbound = false;
        let other = rule(r"D:\target\debug\ScreenExtend.exe", true, ALL, PROTO_ANY);
        for r in [disabled, outbound, other] {
            assert!(rule_gap(EXE, std::slice::from_ref(&r)).is_some(), "{r:?}");
        }
        // a block rule beats a full allow rule, on any profile
        assert_eq!(
            rule_gap(
                EXE,
                &[
                    rule(EXE, true, ALL, PROTO_ANY),
                    rule(EXE, false, PROFILE_PRIVATE, PROTO_UDP)
                ]
            ),
            Some(RuleGap::Blocked {
                profile: PROFILE_PRIVATE
            })
        );
        // an ICMP block rule says nothing about the listeners
        assert_eq!(
            rule_gap(
                EXE,
                &[rule(EXE, true, ALL, PROTO_ANY), rule(EXE, false, ALL, 1)]
            ),
            None
        );
        // the path compares the way the firewall compares it
        assert_eq!(
            rule_gap(EXE, &[rule(&EXE.to_uppercase(), true, ALL, PROTO_ANY)]),
            None
        );
    }

    #[test]
    fn the_netsh_command_quotes_the_path_and_runs_once() {
        let params = firewall_allow_params(r"C:\Windows\system32", EXE).unwrap();
        assert_eq!(
            params,
            "/d /v:off /s /c \"\"C:\\Windows\\system32\\netsh.exe\" advfirewall firewall delete \
             rule name=all dir=in program=\"C:\\Program Files\\ScreenExtend\\\
             ScreenExtend.exe\" >nul 2>&1 & \"C:\\Windows\\system32\\netsh.exe\" advfirewall \
             firewall add rule name=\"ScreenExtend\" dir=in action=allow program=\"C:\\Program \
             Files\\ScreenExtend\\ScreenExtend.exe\" enable=yes profile=any\""
        );
        // a trailing separator on the system directory does not double up
        assert_eq!(
            firewall_allow_params(r"C:\Windows\system32\", EXE),
            Some(params)
        );
        // characters that are literal inside cmd quotes are accepted
        let odd = r"D:\Tools & Apps (x86)\a^b!c\ScreenExtend.exe";
        let p = firewall_allow_params(r"C:\Windows\system32", odd).unwrap();
        assert_eq!(p.matches(&format!("program=\"{odd}\"")).count(), 2);
        // an unbalanced quote count would break out of the quoting
        assert_eq!(p.matches('"').count() % 2, 0);
        // UNC installs are absolute too
        assert!(
            firewall_allow_params(r"C:\Windows\system32", r"\\server\share\ScreenExtend.exe")
                .is_some()
        );
    }

    #[test]
    fn the_netsh_command_refuses_what_cmd_would_reinterpret() {
        let sys = r"C:\Windows\system32";
        for exe in [
            r#"C:\Program Files\Screen"Extend\ScreenExtend.exe"#,
            r"C:\Users\%USERNAME%\ScreenExtend.exe",
            "C:\\Program Files\\Screen\nExtend\\ScreenExtend.exe",
            r"ScreenExtend.exe",
            r"..\ScreenExtend.exe",
            r"\\?\C:\Program Files\ScreenExtend\ScreenExtend.exe",
            "",
        ] {
            assert_eq!(firewall_allow_params(sys, exe), None, "{exe:?}");
        }
        assert_eq!(firewall_allow_params("", EXE), None);
        assert_eq!(firewall_allow_params(r"C:\Win%dir%", EXE), None);
    }
}
