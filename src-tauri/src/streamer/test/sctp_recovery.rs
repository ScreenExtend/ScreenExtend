//! How fast a lone reliable DataChannel message is acknowledged, and recovered when its first
//! transmission is lost, over a real webrtc-rs association (ICE, DTLS, SCTP) on an in-process
//! virtual network. Guards the patched timers in `vendor/webrtc-sctp` (see its PATCHES.md):
//! upstream acks a lone packet after 200 ms and floors the retransmission timeout at 1 s, so a
//! dropped click arrives a second late.
//!
//! Peers and channel are set up like `input::tests::transport`, except that the UDP path is a
//! `webrtc-util` vnet router, whose chunk filter drops the client's next DTLS application-data
//! record once armed: that record is the DATA packet carrying the probe message.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::{mpsc, Mutex};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::data_channel::RTCDataChannel;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::util::vnet::chunk::Chunk;
use webrtc::util::vnet::net::{Net, NetConfig};
use webrtc::util::vnet::router::{Router, RouterConfig};

const CLIENT_IP: &str = "10.9.0.2";
const HOST_IP: &str = "10.9.0.3";
/// Big enough that the DATA packet's DTLS record cannot be mistaken for a bare SACK (~65 bytes).
const PAYLOAD: usize = 200;
const DTLS_APPLICATION_DATA: u8 = 23;

/// Drops the client's next DTLS application-data record after `arm`.
#[derive(Default)]
struct Dropper {
    armed: AtomicBool,
    dropped: AtomicUsize,
}

async fn peer(wan: &Arc<Mutex<Router>>, ip: &str) -> Arc<RTCPeerConnection> {
    let net = Arc::new(Net::new(Some(NetConfig {
        static_ips: vec![ip.to_owned()],
        ..Default::default()
    })));
    let nic = net.get_nic().unwrap();
    wan.lock().await.add_net(Arc::clone(&nic)).await.unwrap();
    nic.lock().await.set_router(Arc::clone(wan)).await.unwrap();
    let mut se = SettingEngine::default();
    se.set_vnet(Some(net));
    let api = APIBuilder::new().with_setting_engine(se).build();
    Arc::new(api.new_peer_connection(Default::default()).await.unwrap())
}

struct Probe {
    /// one-way send -> host on_message, per message
    arrive_ms: Vec<f64>,
    /// send -> sender's buffered amount back to 0, i.e. the SACK has been processed
    ack_ms: Vec<f64>,
    /// send -> arrival with the first transmission dropped
    recover_ms: Vec<f64>,
}

async fn run() -> Probe {
    let wan = Arc::new(Mutex::new(
        Router::new(RouterConfig {
            cidr: "10.9.0.0/24".to_owned(),
            ..Default::default()
        })
        .unwrap(),
    ));
    let dropper = Arc::new(Dropper::default());
    let d = Arc::clone(&dropper);
    let client_ip: std::net::IpAddr = CLIENT_IP.parse().unwrap();
    wan.lock()
        .await
        .add_chunk_filter(Box::new(move |c: &(dyn Chunk + Send + Sync)| {
            if c.get_source_ip() != client_ip || !d.armed.load(Ordering::SeqCst) {
                return true;
            }
            let data = c.user_data();
            if data.first() != Some(&DTLS_APPLICATION_DATA) || data.len() < PAYLOAD {
                return true;
            }
            d.armed.store(false, Ordering::SeqCst);
            d.dropped.fetch_add(1, Ordering::SeqCst);
            false
        }))
        .await;
    let client = peer(&wan, CLIENT_IP).await;
    let host = peer(&wan, HOST_IP).await;
    wan.lock().await.start().await.unwrap();

    let (arrived_tx, mut arrived) = mpsc::unbounded_channel::<Instant>();
    host.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
        let tx = arrived_tx.clone();
        Box::pin(async move {
            dc.on_message(Box::new(move |_: DataChannelMessage| {
                let _ = tx.send(Instant::now());
                Box::pin(async {})
            }));
        })
    }));

    // the page's "reliable" channel: ordered, fully reliable
    let reliable = client.create_data_channel("reliable", None).await.unwrap();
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
    while reliable.ready_state() != RTCDataChannelState::Open {
        assert!(Instant::now() < deadline, "channel never opened");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (acked_tx, mut acked) = mpsc::unbounded_channel::<Instant>();
    reliable.set_buffered_amount_low_threshold(0).await;
    reliable
        .on_buffered_amount_low(Box::new(move || {
            let _ = acked_tx.send(Instant::now());
            Box::pin(async {})
        }))
        .await;
    // let the open handshake's own SACKs settle
    tokio::time::sleep(Duration::from_millis(500)).await;

    let msg = Bytes::from(vec![0x5a; PAYLOAD]);
    let ms = |from: Instant, to: Instant| to.duration_since(from).as_secs_f64() * 1e3;
    let wait = Duration::from_secs(10);
    // the first buffered-amount-low event at or after `sent`; earlier ones (the channel-open
    // message's SACK, a duplicate) belong to something else
    async fn acked_after(rx: &mut mpsc::UnboundedReceiver<Instant>, sent: Instant) -> Instant {
        loop {
            let at = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("never acknowledged")
                .unwrap();
            if at >= sent {
                return at;
            }
        }
    }
    let mut probe = Probe {
        arrive_ms: vec![],
        ack_ms: vec![],
        recover_ms: vec![],
    };

    // lone messages, each fully acknowledged before the next: these also give the sender the
    // RTT samples its RTO is computed from, as a session's earlier clicks would
    for _ in 0..20 {
        let sent = Instant::now();
        reliable.send(&msg).await.unwrap();
        let at = tokio::time::timeout(wait, arrived.recv())
            .await
            .unwrap()
            .unwrap();
        let ack = acked_after(&mut acked, sent).await;
        probe.arrive_ms.push(ms(sent, at));
        probe.ack_ms.push(ms(sent, ack));
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // a lone message whose first transmission is lost; between trials a clean message restores
    // a fresh RTT sample
    for _ in 0..5 {
        dropper.armed.store(true, Ordering::SeqCst);
        let sent = Instant::now();
        reliable.send(&msg).await.unwrap();
        let at = tokio::time::timeout(wait, arrived.recv())
            .await
            .unwrap()
            .unwrap();
        acked_after(&mut acked, sent).await;
        probe.recover_ms.push(ms(sent, at));
        assert!(!dropper.armed.load(Ordering::SeqCst), "nothing was dropped");

        let sent = Instant::now();
        reliable.send(&msg).await.unwrap();
        tokio::time::timeout(wait, arrived.recv())
            .await
            .unwrap()
            .unwrap();
        acked_after(&mut acked, sent).await;
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(dropper.dropped.load(Ordering::SeqCst), 5);

    let _ = client.close().await;
    let _ = host.close().await;
    let _ = wan.lock().await.stop().await;
    probe
}

fn median(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    s[s.len() / 2]
}

/// About 2 s once patched (upstream: about 10 s, then fails).
#[test]
fn lone_reliable_message_is_acked_at_once_and_a_lost_one_recovers_fast() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let p = rt.block_on(run());
    let fmt = |v: &[f64]| {
        v.iter()
            .map(|x| format!("{x:.1}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    eprintln!(
        "sctp lone message: arrive median {:.1} ms; ack median {:.1} ms max {:.1} ms; \
         first transmission dropped -> arrival [{}] ms",
        median(&p.arrive_ms),
        median(&p.ack_ms),
        p.ack_ms.iter().copied().fold(0.0, f64::max),
        fmt(&p.recover_ms),
    );
    // Upstream holds the SACK for a lone packet 200 ms. The bound leaves room for a loaded CI
    // runner and a 15.6 ms Windows timer tick.
    assert!(
        median(&p.ack_ms) < 100.0,
        "lone message acked after {:.1} ms (median); is the [patch] for webrtc-sctp in effect?",
        median(&p.ack_ms)
    );
    // RTO_MIN is 220 ms patched, 1000 ms upstream; a recovery near 1 s means the floor is back.
    assert!(
        median(&p.recover_ms) < 600.0,
        "lost first transmission recovered after {:.1} ms (median); is the [patch] for \
         webrtc-sctp in effect?",
        median(&p.recover_ms)
    );
}
