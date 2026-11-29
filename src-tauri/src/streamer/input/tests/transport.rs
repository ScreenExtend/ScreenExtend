//! The 1 kHz pointer burst over a real SCTP association: a webrtc-rs client on loopback opens
//! the page's channels with the page's options, the host side parses and routes on the shared
//! transport runtime exactly as `webrtc_session` does, and a recorder stands where the OS
//! injector would. Nothing reaches the desktop.

use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use bytes::Bytes;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice::mdns::MulticastDnsMode;
use webrtc::peer_connection::RTCPeerConnection;

use super::*;

const LOOPBACK: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

async fn peer() -> Arc<RTCPeerConnection> {
    let mut se = SettingEngine::default();
    se.set_include_loopback_candidate(true);
    se.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);
    se.set_ip_filter(Box::new(|ip: std::net::IpAddr| ip == LOOPBACK));
    let api = APIBuilder::new().with_setting_engine(se).build();
    Arc::new(api.new_peer_connection(Default::default()).await.unwrap())
}

/// The wire bytes `input.js` sends for each frame the burst uses, stamped like a current page.
fn encode(ev: &InputEvent, client_ns: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(64);
    match ev {
        InputEvent::Pointer {
            source,
            id,
            x,
            y,
            buttons,
            phase,
            ..
        } => {
            b.push(match phase {
                Phase::Down => protocol::op::POINTER_DOWN,
                Phase::Up => protocol::op::POINTER_UP,
                _ => protocol::op::POINTER_MOVE,
            });
            b.push(*source);
            b.extend(id.to_le_bytes());
            b.extend(x.to_le_bytes());
            b.extend(y.to_le_bytes());
            b.extend([0u8; 24]);
            b.extend(buttons.to_le_bytes());
        }
        InputEvent::MouseDelta {
            dx,
            dy,
            buttons,
            unadjusted,
        } => {
            b.push(protocol::op::MOUSE_DELTA);
            b.push(0);
            b.extend(dx.to_le_bytes());
            b.extend(dy.to_le_bytes());
            b.extend(buttons.to_le_bytes());
            b.push(u8::from(*unadjusted));
        }
        InputEvent::Wheel {
            dx, dy, dz, mode, ..
        } => {
            b.push(protocol::op::WHEEL);
            b.push(0);
            b.extend(dx.to_le_bytes());
            b.extend(dy.to_le_bytes());
            b.extend(dz.to_le_bytes());
            b.push(*mode);
        }
        InputEvent::Key { down, code, .. } => {
            b.push(protocol::op::KEY);
            b.push(u8::from(*down));
            b.extend(0u16.to_le_bytes());
            b.push(code.len() as u8);
            b.extend(code.as_bytes());
            b.push(0);
        }
        other => panic!("not in the burst: {other:?}"),
    }
    b.extend(client_ns.to_le_bytes());
    b
}

/// Opens the page's channels, waits until both are open, returns them.
async fn connect(
    client: &Arc<RTCPeerConnection>,
    host: &Arc<RTCPeerConnection>,
) -> (
    Arc<RTCDataChannel>,
    Arc<RTCDataChannel>,
    Arc<RTCDataChannel>,
) {
    let fast = client
        .create_data_channel(
            "fast",
            Some(RTCDataChannelInit {
                ordered: Some(false),
                max_retransmits: Some(0),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    let reliable = client.create_data_channel("reliable", None).await.unwrap();
    let motion = client
        .create_data_channel(
            "motion",
            Some(RTCDataChannelInit {
                ordered: Some(false),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    let offer = client.create_offer(None).await.unwrap();
    let mut gathered = client.gathering_complete_promise().await;
    client.set_local_description(offer).await.unwrap();
    let _ = gathered.recv().await;
    host.set_remote_description(client.local_description().await.unwrap())
        .await
        .unwrap();
    let answer = host.create_answer(None).await.unwrap();
    let mut gathered = host.gathering_complete_promise().await;
    host.set_local_description(answer).await.unwrap();
    let _ = gathered.recv().await;
    client
        .set_remote_description(host.local_description().await.unwrap())
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    for dc in [&fast, &reliable, &motion] {
        while dc.ready_state()
            != webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
        {
            assert!(Instant::now() < deadline, "{} never opened", dc.label());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    (fast, reliable, motion)
}

/// 1000 frames at 1 kHz, each on the channel the current page puts it on, through the host's
/// transport runtime, parse and route, into a recorder. Prints the counts and the one-way
/// send -> dispatch latency.
#[test]
#[ignore = "real webrtc-rs association on loopback, about 3 s; run with --ignored --nocapture"]
fn a_1khz_burst_over_sctp_loses_nothing_that_must_arrive() {
    const N: usize = 1000;
    let host_rt = crate::streamer::transport_runtime().expect("transport runtime");
    let client_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (tx, join) = recording_injector(Duration::ZERO);
    let host = host_rt.block_on(peer());
    // the host's on_data_channel handler, reduced to what touches input: parse, then route
    let route_tx = tx.clone();
    host.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
        let tx = route_tx.clone();
        let is_motion = dc.label() == "motion";
        Box::pin(async move {
            dc.on_message(Box::new(move |msg: DataChannelMessage| {
                if let Ok(parsed) = protocol::parse(&msg.data) {
                    if is_motion {
                        tx.route_motion(parsed.ev, parsed.fast, parsed.client_ns, parsed.seq);
                    } else {
                        tx.route(parsed.ev, parsed.fast, parsed.client_ns, parsed.seq);
                    }
                }
                Box::pin(async {})
            }));
        })
    }));
    let client = client_rt.block_on(peer());
    let (fast, reliable, motion) = client_rt.block_on(connect(&client, &host));

    let (fast_frames, reliable_frames) = burst(N);
    // interleave the two producers' frames into one 1 kHz sequence
    let mut seq: Vec<(Arc<RTCDataChannel>, InputEvent)> = Vec::new();
    let (mut f, mut r) = (fast_frames.into_iter(), reliable_frames.into_iter());
    loop {
        let a = f.next();
        let b = r.next();
        if a.is_none() && b.is_none() {
            break;
        }
        for (_, ev) in a.into_iter().chain(b) {
            let ch = match &ev {
                InputEvent::MouseDelta { .. } => &motion,
                InputEvent::Pointer {
                    phase: Phase::Move,
                    buttons: 0,
                    ..
                } => &fast,
                _ => &reliable,
            };
            seq.push((Arc::clone(ch), ev));
        }
    }
    let sent = AtomicU64::new(0);
    let start = Instant::now();
    let mut send_ns = Vec::with_capacity(seq.len());
    for (i, (ch, ev)) in seq.iter().enumerate() {
        let due = start + Duration::from_micros(1000 * i as u64);
        while Instant::now() < due {
            std::hint::spin_loop();
        }
        let now = host_now_ns();
        send_ns.push(now);
        let bytes = Bytes::from(encode(ev, now));
        client_rt.block_on(async { ch.send(&bytes).await.unwrap() });
        sent.fetch_add(1, Ordering::Relaxed);
    }
    // let the tail drain, then stop the injector loop
    std::thread::sleep(Duration::from_millis(300));
    tx.shutdown();
    let out = join.join().unwrap();
    client_rt.block_on(async {
        let _ = client.close().await;
    });
    host_rt.block_on(async {
        let _ = host.close().await;
    });
    check_burst(&out, N);
    // every pointer frame's x is unique, so it pairs a dispatch with its own send
    let sent_at: std::collections::HashMap<u32, u64> = seq
        .iter()
        .zip(&send_ns)
        .filter_map(|((_, ev), at)| match ev {
            InputEvent::Pointer { x, .. } => Some((x.to_bits(), *at)),
            _ => None,
        })
        .collect();
    let mut lat_us: Vec<u64> = out
        .iter()
        .filter_map(|(at, ev)| match ev {
            InputEvent::Pointer { x, .. } => sent_at
                .get(&x.to_bits())
                .map(|s| at.saturating_sub(*s) / 1_000),
            _ => None,
        })
        .collect();
    let (p50, p99, max) = (
        pct(&mut lat_us, 0.5),
        pct(&mut lat_us, 0.99),
        *lat_us.iter().max().unwrap_or(&0),
    );
    eprintln!(
        "sctp burst: {} frames sent at 1 kHz, {} dispatched; send->dispatch p50 {p50} us p99 {p99} us max {max} us",
        sent.load(Ordering::Relaxed),
        out.len()
    );
}
