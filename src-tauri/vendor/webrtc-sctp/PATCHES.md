# webrtc-sctp, vendored and patched

- Upstream: `webrtc-sctp` **0.17.1** from crates.io (repository `webrtc-rs/webrtc`, path `sctp`,
  commit `e9fe1bc4207a0c6b8d28d5583a118419be60f3c2` per `.cargo_vcs_info.json`).
- Crate checksum (from `src-tauri/Cargo.lock` before the patch, `.crate` SHA-256):
  `2ea6633bf951b3fd71eba3244731c8d0814f6a80300620a4370cad2983a5a42f`
- Wired in by `[patch.crates-io] webrtc-sctp = { path = "vendor/webrtc-sctp" }` in
  `src-tauri/Cargo.toml`. The version is unchanged, so nothing else in the lockfile moves.
- Copied from the cargo registry's unpacked copy of the crate. Removed: `.cargo-ok` (registry
  marker) and `Cargo.lock` (the crate's own `.gitignore` excludes it and a path dependency's
  lockfile is never read). Every other file, including `LICENSE-MIT` and `LICENSE-APACHE`, is as
  published. `.gitattributes` pins the directory to LF so a Windows checkout keeps the bytes.

To compare against upstream: unpack `webrtc-sctp-0.17.1.crate` and `diff -r` it against this
directory; the only differences should be the ones below plus this file.

## Why

Remote-control clicks and keys travel on a reliable DataChannel. A click is a lone message: no
DATA follows it for a while. Upstream's stack made such a message slow in two ways that no API
can configure:

1. The receiver held the SACK for a lone DATA packet for up to 200 ms (delayed ack). The sender
   learns of delivery late, and the 200 ms is part of every RTT sample it takes, so its RTO grows
   by roughly that much.
2. A lost lone DATA chunk cannot be fast-retransmitted (that needs three later SACKs reporting the
   gap, RFC 4960 7.2.4, and no later DATA exists), so it waits for T3-rtx, and the RTO was floored
   at 1 s, starting at 3 s before any RTT sample.

Which side each change helps: clicks and keys go from the browser to the host. The browser's own
SCTP stack (dcSCTP in Chrome) sends and retransmits them, so on that path the host only acks,
and only the SACK change applies. It still matters: the browser's RTT samples, and so its RTO
(220 to 800 ms in dcSCTP), no longer carry this end's 200 ms delay. The RTO changes govern what
the host sends on a reliable channel, and both ends of a webrtc-rs to webrtc-rs association.

## Changes

All values in milliseconds.

| Where | Before | After |
|---|---|---|
| `src/association/association_internal.rs`, `AssociationInternal::new`: `ack_mode` | `AckMode::default()` (`Normal`: lone DATA packet SACKed after `ACK_INTERVAL` = 200) | `AckMode::NoDelay` (every DATA packet SACKed at once) |
| `src/timer/rtx_timer.rs`: `RTO_INITIAL` | 3000 | 500 |
| `src/timer/rtx_timer.rs`: `RTO_MIN` | 1000 | 220 |
| `src/timer/rtx_timer.rs`: `RTO_MAX` | 60000 | 1000 |

Each change carries a comment at the site. The crate's own tests that pinned the old behaviour
were updated, each marked `// patched:`:

- `src/timer/timer_test.rs`: `test_rto_manager_rto_calculation_small_rtt` (expects
  `[1000, 1000, 1000, 1000, 979]`: capped by the new `RTO_MAX`, the last no longer floored), `..._large_rtt` (expects `RTO_MAX` five times),
  `test_rto_manager_calculate_next_timeout` (`RTO_MAX` in place of the literal 60000).
- `src/association/association_internal/association_internal_test.rs`:
  `test_handle_forward_tsn_forward_3unreceived_chunks` and `..._1for1_missing` set
  `a.ack_mode = AckMode::Normal`, since they test Normal mode's delayed ack, which still exists.

`cargo test --lib` in a standalone copy of this directory: 107 passed, 2 failed, the same result
as unmodified upstream 0.17.1. The 2 (`fuzz_artifact_test::{packet,param}_crash_artifacts`) read a
`fuzz/artifacts` directory the published crate does not ship. Before the test updates, the patched
copy had 5 more failures, the ones listed above. The examples do not build standalone (they need
tokio's `signal` feature, which upstream's workspace enables); that is true of upstream as well.

Untouched on purpose:

- `ACK_INTERVAL` (200) stays: with `NoDelay` the ack timer is only reached by the crate's tests,
  which select `Normal` / `AlwaysDelay` explicitly. `NoDelay` is an existing upstream mode, so no
  new ack logic was written.
- RTO estimator (`RTO_ALPHA` 1/8, `RTO_BETA` 1/4), Karn's rule, the T3-rtx doubling backoff
  (`calculate_next_timeout`, capped at `RTO_MAX`), `MAX_INIT_RETRANS` 8 and the T3-rtx
  "retransmit forever" policy are unchanged.
- Fast retransmit triggers at `miss_indicator == 3` (three gap reports), once per chunk, as RFC
  4960 / RFC 9260 specify. It cannot help a lone message and is left alone.
- No max-burst limit exists in this crate. Initial cwnd is `min(4*MTU, max(2*MTU, 4380))` and a
  T3 expiry drops it to one MTU; a few-dozen-byte input message always fits, so cwnd does not
  delay tiny messages.

## Sources for the values

- libwebrtc dcSCTP, `net/dcsctp/public/dcsctp_options.h` (main, read 2026-11):
  `rto_initial = DurationMs(500)`, `rto_max = DurationMs(800)`,
  `rto_min = DurationMs(220)` ("This must be larger than an expected peer delayed ack timeout"),
  `delayed_ack_max_timeout = DurationMs(200)` ("Whatever is smallest of RTO/2 and this will be
  used"). `media/sctp/dcsctp_transport.cc` overrides none of them, so these are what Chrome's
  DataChannels run with.
  <https://chromium.googlesource.com/external/webrtc/+/refs/heads/main/net/dcsctp/public/dcsctp_options.h>
- dcSCTP `net/dcsctp/rx/data_tracker.cc` still delays the SACK for a lone packet (immediate only
  for the first DATA chunk, duplicates, gaps, the I-bit, or every second packet). That is why
  `RTO_MIN` stays above 200 here rather than going to 100.
- RFC 4960 6.2: a SACK SHOULD be generated for at least every second packet and within 200 ms
  of an unacknowledged DATA chunk, and the delay MUST NOT exceed 500 ms. Nothing requires a
  delay; acking every packet satisfies all three.
- RFC 4960 15 suggests RTO.Initial 3 s, RTO.Min 1 s, RTO.Max 60 s; RFC 6298 (TCP) already lowered
  the initial RTO to 1 s, and dcSCTP goes further for the WebRTC use case.

## Measured

`src-tauri/src/streamer/test/sctp_recovery.rs` runs two webrtc-rs peers (ICE, DTLS, SCTP) over an
in-process `webrtc-util` vnet. It sends 20 lone 200-byte messages on an ordered reliable channel,
then 5 more whose first DATA packet the router drops (Windows dev box, debug build):

| | upstream 0.17.1 | patched |
|---|---|---|
| lone message, send -> sender sees the SACK (median) | 217.4 ms | 1.1 to 1.3 ms (3 runs) |
| first transmission dropped, send -> delivery (5 trials) | 1007 to 1013 ms | 231 to 239 ms (3 runs) |

The recovery is the T3-rtx timer at RTO_MIN 220 plus the Windows timer tick. The test asserts a
median ack below 100 ms and a median recovery below 600 ms, so it fails if the `[patch]` stops
applying.

## Risk

`RTO_MAX` is 1000 rather than dcSCTP's 800 or upstream's 60000. It bounds the doubling backoff:
after a Wi-Fi blip the ordered channel (PONG, BYE and everything queued behind them) is retried
within 1 s, and a dead link sees one retransmission a second, which is not a storm. It also caps
the adaptive RTO, so on a high-RTT path (cloud relay, TURN over TCP/TLS) the RTO follows
`SRTT + 4*RTTVAR` only up to 1 s. A path whose RTT samples exceed 1 s would retransmit every
second spuriously (duplicate DATA, cwnd reset to one MTU each time); relayed sessions here are
expected well below that, and 1000 leaves more headroom for them than 800. Before the first RTT
sample a 500 ms initial RTO can retransmit once spuriously when the real RTT is above ~500 ms.
INIT / COOKIE-ECHO retries now go 0.5, 1, 1, ... s, so a handshake that never completes gives
up after about 7.5 s (8 retries).

`RTO_MIN` 220 against dcSCTP's delayed SACK: the browser holds the SACK for a lone packet up to
min(its RTO/2, 200 ms). When the host's only traffic toward the browser is the 1 Hz PONG, each
PONG is a lone packet, so the host's RTT samples include that delay and an occasional sample
lands near 200 ms while the RTO sits close to the 220 floor. A T3 expiry then fires spuriously:
one duplicate PONG (the browser drops it and SACKs at once, as duplicates are acked immediately)
and a cwnd reset to one MTU, which a PONG-sized flow never notices. Harmless; the estimator's
RTTVAR term usually keeps the RTO above the delayed samples.
