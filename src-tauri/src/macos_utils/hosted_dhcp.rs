//! DHCP for the macOS hosted network.
//!
//! On macOS 26 a HostAP network comes up on its own `apN` interface with nothing but a link-local
//! IPv6 address and nothing serving leases: a phone associates and then never gets an address.
//! This module fixes that behind one administrator prompt per start:
//!
//! 1. it gives the AP interface a static IPv4 (`ifconfig <if> inet <host> netmask … alias`) on a
//!    private /24 that nothing else on this Mac uses, and
//! 2. runs Apple's own DHCP server, `/usr/libexec/bootpd`, in the foreground on that interface
//!    with a configuration file of ours (`-f`), under a detached root watchdog.
//!
//! The configuration lives in a root-only state directory, never in `/etc/bootpd.plist`, and
//! launchd's `com.apple.bootpd` job is not touched: Internet Sharing owns both, a user's file is
//! never at risk, and nothing persistent (a launchd enable override, a file in `/etc`) is left
//! behind if the Mac crashes mid-session.
//!
//! Teardown needs no second prompt. The watchdog removes the address and stops `bootpd` as soon
//! as any of these happens: the app process exits, the app deletes its marker file (every stop,
//! and an AP the OS dropped, which the app's liveness watcher notices), `bootpd` dies, or the
//! interface disappears. Media status is deliberately not a signal: whether `apN` reads
//! `status: active` with no client associated is unverified, and a false "inactive" would tear
//! DHCP down under a working network.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use tauri::AppHandle;

use crate::macos_utils::elevate::{run_privileged, shell_quote, ElevatedError};
use crate::streamer::lock::LockExt;

/// Root-owned and cleared at boot, like the address the watchdog guards.
const STATE_DIR: &str = "/var/run/screenextend-hosted-dhcp";

/// Private /24s to serve, most preferred first. 192.168.73.0/24 is unusual enough to rarely clash
/// with a home router; the rest are fallbacks for a Mac that already reaches it (a VPN, a second
/// LAN). 192.168.137.0/24 is skipped on purpose: it is Windows' Internet Sharing default.
const SUBNET_CANDIDATES: [[u8; 3]; 4] =
    [[192, 168, 73], [192, 168, 74], [10, 73, 73], [172, 20, 73]];

/// Lease pool, as host numbers within the /24. The host takes `.1`.
const RANGE_FIRST: u8 = 10;
const RANGE_LAST: u8 = 200;
const LEASE_SECONDS: u32 = 86_400;

/// A /24 the hosted network serves, named by its first three octets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subnet([u8; 3]);

impl Subnet {
    fn at(self, host: u8) -> Ipv4Addr {
        let [a, b, c] = self.0;
        Ipv4Addr::new(a, b, c, host)
    }
    pub fn network(self) -> Ipv4Addr {
        self.at(0)
    }
    /// The Mac's own address on the AP interface.
    pub fn host(self) -> Ipv4Addr {
        self.at(1)
    }
    pub fn netmask(self) -> Ipv4Addr {
        Ipv4Addr::new(255, 255, 255, 0)
    }
    fn range(self) -> (Ipv4Addr, Ipv4Addr) {
        (self.at(RANGE_FIRST), self.at(RANGE_LAST))
    }
}

fn overlaps(a: Ipv4Addr, a_mask: Ipv4Addr, b: Ipv4Addr, b_mask: Ipv4Addr) -> bool {
    // two networks overlap exactly when they agree under the shorter of the two masks
    let mask = u32::from(a_mask) & u32::from(b_mask);
    u32::from(a) & mask == u32::from(b) & mask
}

/// The first candidate /24 that no address on this Mac (`(address, netmask)` pairs) falls in or
/// covers. Loopback is ignored; a 127/8 never collides with a private candidate anyway.
pub fn choose_subnet(used: &[(Ipv4Addr, Ipv4Addr)]) -> Option<Subnet> {
    SUBNET_CANDIDATES.iter().map(|&p| Subnet(p)).find(|subnet| {
        !used
            .iter()
            .filter(|(ip, _)| !ip.is_loopback() && !ip.is_unspecified())
            .any(|&(ip, mask)| overlaps(subnet.network(), subnet.netmask(), ip, mask))
    })
}

/// Only plain BSD names (`ap1`, `en0`) are ever put into a root shell script.
pub fn valid_interface_name(name: &str) -> bool {
    (1..=15).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// `bootpd`'s configuration: DHCP on `iface` only, one subnet, no BOOTP.
///
/// No `dhcp_router` and no `dhcp_domain_name_server`, deliberately. The Mac does no NAT, so a
/// router option would only make the phone send its internet traffic into a dead end; without
/// one the phone has no default route over this Wi-Fi, iOS keeps cellular as the path to the
/// internet ("No Internet Connection" under the network either way), and the streamer, on the
/// same /24, is reached directly over the AP.
pub fn bootpd_plist(iface: &str, subnet: Subnet) -> String {
    let (first, last) = subnet.range();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Written by ScreenExtend for its hosted network; removed when the network stops. -->
<plist version="1.0">
<dict>
	<key>bootp_enabled</key>
	<false/>
	<key>detect_other_dhcp_server</key>
	<false/>
	<key>dhcp_enabled</key>
	<array>
		<string>{iface}</string>
	</array>
	<key>Subnets</key>
	<array>
		<dict>
			<key>name</key>
			<string>ScreenExtend</string>
			<key>net_address</key>
			<string>{network}</string>
			<key>net_mask</key>
			<string>{netmask}</string>
			<key>net_range</key>
			<array>
				<string>{first}</string>
				<string>{last}</string>
			</array>
			<key>allocate</key>
			<true/>
			<key>lease_max</key>
			<integer>{LEASE_SECONDS}</integer>
		</dict>
	</array>
</dict>
</plist>"#,
        network = subnet.network(),
        netmask = subnet.netmask(),
    )
}

/// The detached root watchdog. Arguments: interface, host address, marker file, app pid, state
/// directory. It starts `bootpd`, then tears everything down once the app is gone, the marker is
/// gone, `bootpd` died, or the interface no longer exists. Teardown is
/// idempotent and only clears the pidfile while it still names this watchdog.
pub const WATCHDOG_SCRIPT: &str = r#"IF=$1 ADDR=$2 MARKER=$3 APP_PID=$4 STATE=$5
BOOTPD_PID=
teardown() {
	trap '' INT TERM HUP
	if [ -n "$BOOTPD_PID" ]; then /bin/kill -KILL "$BOOTPD_PID" 2>/dev/null; fi
	/sbin/ifconfig "$IF" -alias "$ADDR" 2>/dev/null
	if [ "$(/bin/cat "$STATE/watchdog.pid" 2>/dev/null)" = "$$" ]; then
		/bin/rm -f "$STATE/watchdog.pid" "$STATE/bootpd.pid"
	fi
	exit 0
}
trap '' HUP
trap teardown INT TERM
echo "$$" > "$STATE/watchdog.pid"
/usr/libexec/bootpd -D -d -i "$IF" -f "$STATE/bootpd.plist" </dev/null >"$STATE/bootpd.log" 2>&1 &
BOOTPD_PID=$!
echo "$BOOTPD_PID" > "$STATE/bootpd.pid"
while :; do
	/bin/sleep 2
	/bin/kill -0 "$APP_PID" 2>/dev/null || teardown
	[ -e "$MARKER" ] || teardown
	/bin/kill -0 "$BOOTPD_PID" 2>/dev/null || teardown
	/sbin/ifconfig "$IF" >/dev/null 2>&1 || teardown
done"#;

/// The script the administrator prompt runs. Every interpolated value is either validated
/// (`iface`), formatted by us (addresses, pid) or single-quoted (`marker`, file contents).
pub fn setup_script(
    iface: &str,
    subnet: Subnet,
    marker: &Path,
    app_pid: u32,
) -> Result<String, String> {
    if !valid_interface_name(iface) {
        return Err(format!(
            "refusing interface name {iface:?}: only [a-z0-9]+ names are put in a root script"
        ));
    }
    let marker = marker
        .to_str()
        .filter(|m| m.starts_with('/'))
        .ok_or_else(|| format!("marker path {} is not absolute UTF-8", marker.display()))?;
    Ok(format!(
        r#"set -u
STATE={state}
IF={iface}
ADDR={addr}
MASK={mask}
MARKER={marker}
APP_PID={app_pid}
if [ -L "$STATE" ]; then echo "$STATE is a symlink; refusing to use it" >&2; exit 2; fi
/bin/mkdir -p "$STATE" && /bin/chmod 700 "$STATE" || {{ echo "could not create $STATE" >&2; exit 2; }}
old=$(/bin/cat "$STATE/watchdog.pid" 2>/dev/null)
case "$old" in
	''|*[!0-9]*) ;;
	*)
		/bin/kill "$old" 2>/dev/null
		i=0
		while /bin/kill -0 "$old" 2>/dev/null && [ "$i" -lt 10 ]; do /bin/sleep 1; i=$((i + 1)); done
		;;
esac
old=$(/bin/cat "$STATE/bootpd.pid" 2>/dev/null)
case "$old" in
	''|*[!0-9]*) ;;
	*) case "$(/bin/ps -p "$old" -o comm= 2>/dev/null)" in *bootpd) /bin/kill -KILL "$old" 2>/dev/null ;; esac ;;
esac
/bin/rm -f "$STATE/watchdog.pid" "$STATE/bootpd.pid"
printf '%s\n' {plist} > "$STATE/bootpd.plist" || {{ echo "could not write $STATE/bootpd.plist" >&2; exit 2; }}
printf '%s\n' {watchdog} > "$STATE/watchdog.sh" || {{ echo "could not write $STATE/watchdog.sh" >&2; exit 2; }}
/sbin/ifconfig "$IF" -alias "$ADDR" 2>/dev/null
/sbin/ifconfig "$IF" inet "$ADDR" netmask "$MASK" alias || {{ echo "could not add $ADDR to $IF" >&2; exit 3; }}
/bin/sh "$STATE/watchdog.sh" "$IF" "$ADDR" "$MARKER" "$APP_PID" "$STATE" </dev/null >/dev/null 2>&1 &
/bin/sleep 2
pid=$(/bin/cat "$STATE/bootpd.pid" 2>/dev/null)
if [ -n "$pid" ] && /bin/kill -0 "$pid" 2>/dev/null; then exit 0; fi
echo "bootpd did not stay up: $(/usr/bin/tail -n 5 "$STATE/bootpd.log" 2>/dev/null)" >&2
exit 4
"#,
        state = shell_quote(STATE_DIR),
        iface = shell_quote(iface),
        addr = shell_quote(&subnet.host().to_string()),
        mask = shell_quote(&subnet.netmask().to_string()),
        marker = shell_quote(marker),
        plist = shell_quote(&bootpd_plist(iface, subnet)),
        watchdog = shell_quote(WATCHDOG_SCRIPT),
    ))
}

/// What one attempt to serve DHCP came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DhcpOutcome {
    /// `bootpd` is up and the interface holds `host`.
    Serving { host: Ipv4Addr },
    /// The administrator prompt was dismissed.
    Cancelled,
    /// Nothing was attempted, for the reason given.
    Skipped(String),
    /// The privileged script ran and failed; its stderr.
    Failed(String),
}

/// Whether `ip` is the host address of one of our candidate subnets: one only `serve` puts on
/// the AP interface, so finding it there before `serve` ran means a stale alias, not DHCP.
pub fn is_our_host_address(ip: Ipv4Addr) -> bool {
    SUBNET_CANDIDATES.iter().any(|p| Subnet(*p).host() == ip)
}

/// The marker the current watchdog polls for. Removing it is the whole stop path.
static MARKER: Mutex<Option<PathBuf>> = Mutex::new(None);
static MARKER_SERIAL: AtomicU64 = AtomicU64::new(0);

const MARKER_PREFIX: &str = "hosted-dhcp-";
const MARKER_SUFFIX: &str = ".active";

/// One file name per serve, so a watchdog from an earlier start never mistakes a later start's
/// marker for its own and outlives its network.
fn marker_name(pid: u32, serial: u64) -> String {
    format!("{MARKER_PREFIX}{pid}-{serial}{MARKER_SUFFIX}")
}

fn is_marker_name(name: &str) -> bool {
    name.starts_with(MARKER_PREFIX) && name.ends_with(MARKER_SUFFIX)
}

/// Delete the marker, which tells the watchdog to take the address down and stop `bootpd` within
/// a couple of seconds. No prompt, idempotent, and harmless when DHCP was never set up.
pub fn release() {
    let marker = MARKER.lock_recover().take();
    if let Some(marker) = marker {
        match std::fs::remove_file(&marker) {
            Ok(()) => tprintln!("[hosted-network] DHCP released; the watchdog is tearing it down"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => teprintln!(
                "[hosted-network] could not remove the DHCP marker {}: {e}; the watchdog will \
                 still tear down when ScreenExtend exits",
                marker.display()
            ),
        }
    }
}

fn arm_marker(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = crate::data_dir::data_dir(app).map_err(|e| format!("no data directory: {e}"))?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // markers from a run that crashed: their watchdogs saw the pid die and are gone
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_str().is_some_and(is_marker_name) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let pid = std::process::id();
    let marker = dir.join(marker_name(
        pid,
        MARKER_SERIAL.fetch_add(1, Ordering::Relaxed),
    ));
    std::fs::write(&marker, pid.to_string()).map_err(|e| format!("{}: {e}", marker.display()))?;
    *MARKER.lock_recover() = Some(marker.clone());
    Ok(marker)
}

/// Give `iface` an address and serve DHCP on it, behind one administrator prompt. Blocks for as
/// long as the prompt is up, so only ever call it from a worker thread.
pub fn serve(app: &AppHandle, iface: &str) -> DhcpOutcome {
    if !valid_interface_name(iface) {
        return DhcpOutcome::Skipped(format!(
            "the AP interface name {iface:?} is not a plain BSD name"
        ));
    }
    // the AP interface's own addresses are ours to replace (a stale alias from an earlier run)
    let used: Vec<(Ipv4Addr, Ipv4Addr)> = crate::macos_utils::networking::ipv4_networks()
        .into_iter()
        .filter(|(name, _, _)| name != iface)
        .map(|(_, ip, mask)| (ip, mask))
        .collect();
    let Some(subnet) = choose_subnet(&used) else {
        return DhcpOutcome::Skipped(format!(
            "every candidate subnet ({}) overlaps an address this Mac already has",
            SUBNET_CANDIDATES
                .iter()
                .map(|p| format!("{}/24", Subnet(*p).network()))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };

    release();
    let marker = match arm_marker(app) {
        Ok(marker) => marker,
        Err(e) => return DhcpOutcome::Skipped(format!("could not create the DHCP marker: {e}")),
    };
    let script = match setup_script(iface, subnet, &marker, std::process::id()) {
        Ok(script) => script,
        Err(e) => {
            release();
            return DhcpOutcome::Skipped(e);
        }
    };

    tprintln!(
        "[hosted-network] asking for administrator rights to give {iface} {}/24 and serve DHCP \
         ({} to {}) with macOS's bootpd",
        subnet.host(),
        subnet.range().0,
        subnet.range().1
    );
    match run_privileged(&script) {
        Ok(()) => DhcpOutcome::Serving {
            host: subnet.host(),
        },
        Err(ElevatedError::Cancelled(e)) => {
            release();
            tprintln!("[hosted-network] administrator prompt not completed: {e}");
            DhcpOutcome::Cancelled
        }
        Err(ElevatedError::Failed(stderr)) => {
            release();
            DhcpOutcome::Failed(stderr)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    #[test]
    fn the_first_candidate_wins_on_an_ordinary_lan() {
        let used = [
            (ip("192.168.1.20"), ip("255.255.255.0")),
            (ip("127.0.0.1"), ip("255.0.0.0")),
        ];
        let subnet = choose_subnet(&used).unwrap();
        assert_eq!(subnet.host(), ip("192.168.73.1"));
        assert_eq!(subnet.network(), ip("192.168.73.0"));
    }

    #[test]
    fn a_clash_falls_through_to_the_next_candidate() {
        let used = [(ip("192.168.73.5"), ip("255.255.255.0"))];
        assert_eq!(choose_subnet(&used).unwrap().host(), ip("192.168.74.1"));
    }

    #[test]
    fn a_wide_network_that_covers_a_candidate_is_a_clash() {
        // a /16 VPN on 192.168.0.0 covers both 192.168 candidates
        let used = [(ip("192.168.200.9"), ip("255.255.0.0"))];
        assert_eq!(choose_subnet(&used).unwrap().host(), ip("10.73.73.1"));
        // and a 10/8 corporate network takes the next one too
        let used = [
            (ip("192.168.200.9"), ip("255.255.0.0")),
            (ip("10.1.2.3"), ip("255.0.0.0")),
        ];
        assert_eq!(choose_subnet(&used).unwrap().host(), ip("172.20.73.1"));
    }

    #[test]
    fn a_neighbouring_network_is_not_a_clash() {
        let used = [(ip("192.168.72.1"), ip("255.255.255.0"))];
        assert_eq!(choose_subnet(&used).unwrap().host(), ip("192.168.73.1"));
    }

    #[test]
    fn nothing_is_chosen_when_every_candidate_is_taken() {
        let used: Vec<_> = SUBNET_CANDIDATES
            .iter()
            .map(|&p| (Subnet(p).at(50), ip("255.255.255.0")))
            .collect();
        assert_eq!(choose_subnet(&used), None);
    }

    #[test]
    fn only_plain_bsd_names_are_accepted() {
        for good in ["ap1", "en0", "ap10"] {
            assert!(valid_interface_name(good), "{good}");
        }
        for bad in [
            "",
            "ap1;rm",
            "AP1",
            "ap 1",
            "ap1'",
            "en0\n",
            "a-b",
            "abcdefghijklmnop",
        ] {
            assert!(!valid_interface_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_plist_serves_only_the_ap_interface_without_a_router_or_dns() {
        let plist = bootpd_plist("ap1", Subnet([192, 168, 73]));
        assert!(plist.contains("<key>dhcp_enabled</key>\n\t<array>\n\t\t<string>ap1</string>"));
        assert!(plist.contains("<string>192.168.73.0</string>"));
        assert!(plist.contains("<string>192.168.73.10</string>"));
        assert!(plist.contains("<string>192.168.73.200</string>"));
        assert!(plist.contains("<integer>86400</integer>"));
        assert!(!plist.contains("dhcp_router"));
        assert!(!plist.contains("domain_name_server"));
    }

    #[test]
    fn the_plist_is_valid_for_plutil() {
        let dir = std::env::temp_dir().join(format!("se-bootpd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bootpd.plist");
        std::fs::write(&path, bootpd_plist("ap1", Subnet([192, 168, 73]))).unwrap();
        let out = std::process::Command::new("/usr/bin/plutil")
            .arg("-lint")
            .arg(&path)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    #[test]
    fn the_setup_script_refuses_odd_interfaces_and_relative_markers() {
        let subnet = Subnet([192, 168, 73]);
        assert!(setup_script("ap1;reboot", subnet, Path::new("/tmp/m"), 1).is_err());
        assert!(setup_script("ap1", subnet, Path::new("relative/m"), 1).is_err());
    }

    #[test]
    fn the_setup_script_quotes_what_it_interpolates() {
        let marker = Path::new("/Users/o'brien/Library/Application Support/x $(id)/m.active");
        let script = setup_script("ap1", Subnet([192, 168, 73]), marker, 4242).unwrap();
        assert!(script.contains("IF='ap1'\n"));
        assert!(script.contains("ADDR='192.168.73.1'\n"));
        assert!(script.contains("MASK='255.255.255.0'\n"));
        assert!(script.contains("APP_PID=4242\n"));
        assert!(script.contains(
            "MARKER='/Users/o'\\''brien/Library/Application Support/x $(id)/m.active'\n"
        ));
        // the whole script must parse; `sh -n` reads without executing anything
        let out = std::process::Command::new("/bin/sh")
            .arg("-n")
            .arg("-c")
            .arg(&script)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn the_embedded_files_come_out_byte_for_byte() {
        // run only the variable assignments and the two `printf`s, into a scratch directory, and
        // compare: proves the quoting round-trips the plist and the watchdog exactly
        let dir = std::env::temp_dir().join(format!("se-dhcp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let subnet = Subnet([192, 168, 73]);
        let script = setup_script("ap1", subnet, Path::new("/tmp/m"), 1).unwrap();
        let printfs: Vec<&str> = script
            .split("\nprintf ")
            .skip(1)
            .map(|rest| rest.split(" || {").next().unwrap())
            .collect();
        assert_eq!(printfs.len(), 2);
        let mini = format!(
            "STATE={}\nprintf {}\nprintf {}\n",
            shell_quote(dir.to_str().unwrap()),
            printfs[0],
            printfs[1]
        );
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&mini)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let plist = std::fs::read_to_string(dir.join("bootpd.plist")).unwrap();
        let watchdog = std::fs::read_to_string(dir.join("watchdog.sh")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(plist, format!("{}\n", bootpd_plist("ap1", subnet)));
        assert_eq!(watchdog, format!("{WATCHDOG_SCRIPT}\n"));
    }

    #[test]
    fn the_watchdog_parses() {
        let out = std::process::Command::new("/bin/sh")
            .arg("-n")
            .arg("-c")
            .arg(WATCHDOG_SCRIPT)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn only_a_candidate_host_address_reads_as_ours() {
        assert!(is_our_host_address(Ipv4Addr::new(192, 168, 73, 1)));
        assert!(!is_our_host_address(Ipv4Addr::new(192, 168, 73, 10)));
        assert!(!is_our_host_address(Ipv4Addr::new(172, 16, 11, 87)));
    }

    #[test]
    fn marker_names_are_unique_per_serve_and_recognised() {
        let a = marker_name(10, 0);
        let b = marker_name(10, 1);
        assert_ne!(a, b);
        assert!(is_marker_name(&a));
        assert!(!is_marker_name("hosted-network.json"));
    }
}
