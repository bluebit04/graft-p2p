//! Shared helpers for integration tests.
#![allow(dead_code)]

use std::{net::IpAddr, path::PathBuf};

use graft::{GraftRelayMode, NatKind, NodeConfig};

/// Route `tracing` output to the test harness when `RUST_LOG` is set.
pub fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
}

pub fn free_udp_port() -> u16 {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub fn free_tcp_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub fn config(dir: PathBuf, vanguard: bool) -> NodeConfig {
    let loopback: IpAddr = "127.0.0.1".parse().unwrap();
    NodeConfig {
        port: free_udp_port(),
        http_port: free_tcp_port(),
        bind: loopback,
        advertise: loopback,
        no_relay: true,
        iroh_relay_url: None,
        data_dir: dir,
        quota_mb: 256,
        max_debt_bytes: 64 * 1024 * 1024,
        peers: Vec::new(),
        adversary: Default::default(),
        work_first: false,
        pow_c1: 0,
        pow_c2: 0,
        pow_hasher: "blake3".into(),
        nat: NatKind::Public,
        relay_mode: GraftRelayMode::Swarm,
        relay_http: None,
        relay_server_only: false,
        vanguard,
        vanguard_threshold: 3,
        flag_threshold: 3.0,
        region: "test".into(),
        http_listen: format!("127.0.0.1:{}", free_tcp_port()),
    }
}
