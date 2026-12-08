//! End-to-end key custody: real QUIC nodes, real ffmpeg, no shortcut keys.
//!
//! A creator publishes an encrypted video escrowed to five vanguard holders
//! (threshold 3). Viewers must obtain the content key from the holders over
//! `/graft/lease/1`; moderation on the holders must take it away.

use std::{net::IpAddr, path::PathBuf, process::Command, time::Duration};

use bytes::Bytes;
use graft::{
    compute::PublishMeta,
    vanguard::{ModerationKind, SharedVanguard},
    GraftRelayMode, NatKind, Node, NodeConfig,
};

fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn free_tcp_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn config(dir: PathBuf, vanguard: bool) -> NodeConfig {
    let loopback: IpAddr = "127.0.0.1".parse().unwrap();
    NodeConfig {
        port: free_udp_port(),
        http_port: free_tcp_port(),
        bind: loopback,
        advertise: loopback,
        no_relay: true,
        data_dir: dir,
        quota_mb: 256,
        max_debt_bytes: 64 * 1024 * 1024,
        peers: Vec::new(),
        leech: false,
        corruptor: false,
        sybil_leech: false,
        work_first: false,
        pow_c1: 0,
        pow_c2: 0,
        nat: NatKind::Public,
        relay_mode: GraftRelayMode::Swarm,
        relay_http: None,
        relay_server_only: false,
        vanguard,
        vanguard_threshold: 3,
        flag_threshold: 3.0,
        bad_uploader: false,
        brigader: false,
        region: "test".into(),
        http_listen: format!("127.0.0.1:{}", free_tcp_port()),
    }
}

fn make_test_video(path: &std::path::Path) {
    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=160x120:r=5:d=6",
            "-c:v",
            "mpeg4",
        ])
        .arg(path)
        .status()
        .expect("ffmpeg is required for this test");
    assert!(status.success(), "ffmpeg could not make the test video");
}

async fn mesh(nodes: &[&Node]) {
    for a in nodes {
        for b in nodes {
            if a.endpoint_id() != b.endpoint_id() {
                a.connect_peer(b.local_addr()).await.expect("connect peers");
            }
        }
    }
}

fn pause(vg: &SharedVanguard, video: &str, seq: u64) {
    vg.lock().unwrap().apply_moderation(ModerationKind::Pause, video, seq);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn playback_needs_a_quorum_of_live_holders() {
    let root = std::env::temp_dir().join(format!("graft-lease-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let input = root.join("in.mp4");
    make_test_video(&input);

    let mut holders = Vec::new();
    for i in 0..5 {
        holders.push(Node::start(config(root.join(format!("v{i}")), true)).await.unwrap());
    }
    let creator = Node::start(config(root.join("creator"), false)).await.unwrap();
    // Viewers exist (and are connected) before publishing so the announce and
    // replication reach them; each phase below uses a fresh one so no cached
    // lease can mask a refusal.
    let mut viewers = Vec::new();
    for i in 0..4 {
        viewers.push(Node::start(config(root.join(format!("viewer{i}")), false)).await.unwrap());
    }

    let mut everyone: Vec<&Node> = holders.iter().collect();
    everyone.push(&creator);
    everyone.extend(viewers.iter());
    mesh(&everyone).await;
    for h in &holders {
        creator.remember_vanguard(h.local_addr());
    }

    let result = creator
        .publish_video(
            Bytes::from(std::fs::read(&input).unwrap()),
            PublishMeta {
                title: "lease e2e".into(),
                ..Default::default()
            },
        )
        .await
        .expect("publish with escrow to 5 holders");

    let manifest_hash = result.manifest_hash.clone();
    let seg = result.segments[0].name.clone();
    let video_id = {
        let (_, m) = creator
            .find_hls_manifest(&manifest_hash)
            .await
            .unwrap()
            .expect("creator has the manifest");
        m.video_id
    };

    // The creator holds no key at all; only the escrow holders have shares.
    for h in &holders {
        assert!(
            h.vanguard_state().lock().unwrap().get_share(&video_id).is_some(),
            "every holder received its share"
        );
    }
    assert!(creator.vanguard_state().lock().unwrap().get_share(&video_id).is_none());

    // Viewer (not a holder, never saw a key) plays through leases.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (plain, mime) = viewers[0]
        .serve_video_segment(&video_id, &seg)
        .await
        .expect("viewer plays via lease from the holders");
    assert_eq!(mime, "video/mp2t");
    assert_eq!(plain[0], 0x47, "decrypted MPEG-TS sync byte");

    // Two paused holders still leave 3 of 5: a fresh viewer can play.
    pause(&holders[0].vanguard_state(), &video_id, 1);
    pause(&holders[1].vanguard_state(), &video_id, 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (plain, _) = viewers[1]
        .serve_video_segment(&video_id, &seg)
        .await
        .expect("3 live holders are enough");
    assert_eq!(plain[0], 0x47);

    // A third pause leaves 2 shares: below threshold, so no key.
    pause(&holders[2].vanguard_state(), &video_id, 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let err = viewers[2]
        .serve_video_segment(&video_id, &seg)
        .await
        .expect_err("2 live holders must not yield a key");
    assert!(format!("{err:#}").contains("could not assemble"), "{err:#}");

    // Unpausing one restores a quorum.
    holders[2]
        .vanguard_state()
        .lock()
        .unwrap()
        .apply_moderation(ModerationKind::Unpause, &video_id, 2);
    viewers[2]
        .serve_video_segment(&video_id, &seg)
        .await
        .expect("quorum restored after unpause");

    // Revocation shreds shares for good: unpausing does not bring them back.
    for h in &holders {
        h.vanguard_state()
            .lock()
            .unwrap()
            .apply_moderation(ModerationKind::Revoke, &video_id, 9);
        h.vanguard_state()
            .lock()
            .unwrap()
            .apply_moderation(ModerationKind::Unpause, &video_id, 10);
        assert!(h.vanguard_state().lock().unwrap().get_share(&video_id).is_none());
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(viewers[3].serve_video_segment(&video_id, &seg).await.is_err());

    for n in holders {
        let _ = n.shutdown().await;
    }
    let _ = creator.shutdown().await;
    for n in viewers {
        let _ = n.shutdown().await;
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lone_node_degrades_to_self_escrow_and_still_plays_its_own_video() {
    let root = std::env::temp_dir().join(format!("graft-lease-lone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let input = root.join("in.mp4");
    make_test_video(&input);

    let node = Node::start(config(root.join("solo"), false)).await.unwrap();
    let result = node
        .publish_video(Bytes::from(std::fs::read(&input).unwrap()), PublishMeta::default())
        .await
        .expect("a lone node can publish");
    let (_, m) = node
        .find_hls_manifest(&result.manifest_hash)
        .await
        .unwrap()
        .unwrap();
    let (plain, _) = node
        .serve_video_segment(&m.video_id, &result.segments[0].name)
        .await
        .expect("self-escrow plays");
    assert_eq!(plain[0], 0x47);
    let _ = node.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}
