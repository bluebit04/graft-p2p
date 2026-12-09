//! S/Kademlia-style two-stage Proof-of-Work identity (static c1 + dynamic c2).

use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::{Arc, Mutex},
};

use crate::sync::MutexExt;
use anyhow::{Context, Result, bail};
use iroh::{
    EndpointAddr, EndpointId, SecretKey, TransportAddr,
    address_lookup::memory::MemoryLookup,
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

/// ALPN for mutual PoW nonce exchange.
pub const ID_ALPN: &[u8] = b"/graft/id/1";

/// `0` = public, `1` = cgnat.
pub const NAT_PUBLIC: u8 = 0;
pub const NAT_CGNAT: u8 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdHello {
    pub nonce: [u8; 32],
    /// NAT class: 0=public, 1=cgnat. Default 0 for older peers.
    #[serde(default)]
    pub nat: u8,
    /// Geographic region label (e.g. na-east). Empty/unknown for older peers.
    #[serde(default)]
    pub region: String,
    /// Advertised QUIC socket (`host:port`) for PEX tickets. Empty for older peers.
    #[serde(default)]
    pub quic_addr: String,
}

impl IdHello {
    pub fn new(nonce: [u8; 32], cgnat: bool, region: &str, quic_addr: &str) -> Self {
        Self {
            nonce,
            nat: if cgnat { NAT_CGNAT } else { NAT_PUBLIC },
            region: region.to_string(),
            quic_addr: quic_addr.to_string(),
        }
    }

    pub fn is_cgnat(&self) -> bool {
        self.nat == NAT_CGNAT
    }
}

/// Which hash is used for the *dynamic* (nonce) PoW stage.
///
/// Static PoW stays BLAKE3 (cheap key grind at first boot). Dynamic PoW is what
/// an attacker precomputes offline for Sybil identities; Argon2id raises that cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PowHasher {
    #[default]
    Blake3,
    Argon2id,
}

impl PowHasher {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "blake3" | "b3" => Some(Self::Blake3),
            "argon2id" | "argon2" => Some(Self::Argon2id),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blake3 => "blake3",
            Self::Argon2id => "argon2id",
        }
    }
}

/// Argon2id parameters for dynamic PoW. Memory is intentionally modest so a
/// honest node can grind a nonce in seconds; an attacker still pays RAM ×
/// identities. Override with `GRAFT_ARGON2_M_KIB` (KiB) if needed.
pub fn argon2_params() -> argon2::Params {
    let m_kib: u32 = std::env::var("GRAFT_ARGON2_M_KIB")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(64 * 1024); // 64 MiB
    let t_cost: u32 = std::env::var("GRAFT_ARGON2_T")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(2);
    argon2::Params::new(m_kib, t_cost, 1, Some(32)).expect("argon2 params")
}

fn argon2_dynamic_digest(id: &EndpointId, nonce: &[u8; 32]) -> [u8; 32] {
    use argon2::{Algorithm, Argon2, Version};
    let salt = b"graft-pow-v1";
    let mut password = Vec::with_capacity(64);
    password.extend_from_slice(&endpoint_id_bytes(id));
    password.extend_from_slice(nonce);
    let a = Argon2::new(Algorithm::Argon2id, Version::V0x13, argon2_params());
    let mut out = [0u8; 32];
    a.hash_password_into(&password, salt, &mut out)
        .expect("argon2 hash");
    out
}

/// Count leading zero bits in a 32-byte digest.
pub fn leading_zero_bits(digest: &[u8; 32]) -> u32 {
    let mut bits = 0u32;
    for byte in digest {
        if *byte == 0 {
            bits += 8;
            continue;
        }
        bits += byte.leading_zeros();
        break;
    }
    bits
}

pub fn endpoint_id_bytes(id: &EndpointId) -> [u8; 32] {
    *id.as_bytes()
}

pub fn static_digest(id: &EndpointId) -> [u8; 32] {
    *blake3::hash(&endpoint_id_bytes(id)).as_bytes()
}

pub fn dynamic_digest(id: &EndpointId, nonce: &[u8; 32], kind: PowHasher) -> [u8; 32] {
    match kind {
        PowHasher::Blake3 => {
            let mut hasher = blake3::Hasher::new();
            hasher.update(&endpoint_id_bytes(id));
            hasher.update(nonce);
            *hasher.finalize().as_bytes()
        }
        PowHasher::Argon2id => argon2_dynamic_digest(id, nonce),
    }
}

pub fn verify_static(id: &EndpointId, c1: u32) -> bool {
    leading_zero_bits(&static_digest(id)) >= c1
}

pub fn verify_dynamic(id: &EndpointId, nonce: &[u8; 32], c2: u32, kind: PowHasher) -> bool {
    leading_zero_bits(&dynamic_digest(id, nonce, kind)) >= c2
}

pub fn verify_peer_pow(
    id: &EndpointId,
    nonce: &[u8; 32],
    c1: u32,
    c2: u32,
    kind: PowHasher,
) -> Result<()> {
    if !verify_static(id, c1) {
        bail!("peer {id} failed static PoW c1={c1}");
    }
    if !verify_dynamic(id, nonce, c2, kind) {
        bail!(
            "peer {id} failed dynamic PoW c2={c2} hasher={}",
            kind.as_str()
        );
    }
    Ok(())
}

/// Grind a secret key until BLAKE3(EndpointId) has `c1` leading zero bits.
pub fn grind_secret_key(c1: u32) -> SecretKey {
    let mut attempts = 0u64;
    loop {
        let key = SecretKey::generate();
        attempts += 1;
        let id = key.public();
        if verify_static(&id, c1) {
            info!("pow static grind ok c1={c1} attempts={attempts} id={id}");
            return key;
        }
        if attempts.is_multiple_of(10_000) {
            info!("pow static grinding c1={c1} attempts={attempts}");
        }
    }
}

/// Grind a nonce until BLAKE3(EndpointId || nonce) has `c2` leading zero bits.
pub fn grind_nonce(id: &EndpointId, c2: u32, kind: PowHasher) -> [u8; 32] {
    let mut attempts = 0u64;
    loop {
        let nonce: [u8; 32] = rand::random();
        attempts += 1;
        if verify_dynamic(id, &nonce, c2, kind) {
            info!(
                "pow dynamic grind ok c2={c2} hasher={} attempts={attempts}",
                kind.as_str()
            );
            return nonce;
        }
        if attempts.is_multiple_of(1_000) {
            info!(
                "pow dynamic grinding c2={c2} hasher={} attempts={attempts}",
                kind.as_str()
            );
        }
    }
}

/// Load or create `secret.key` satisfying static PoW `c1`.
pub fn load_or_create_secret_key(path: &Path, c1: u32) -> Result<SecretKey> {
    if path.exists() {
        let bytes =
            std::fs::read(path).with_context(|| format!("read secret key {}", path.display()))?;
        let arr: [u8; 32] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("secret key at {} must be 32 bytes", path.display()))?;
        let key = SecretKey::from_bytes(&arr);
        let id = key.public();
        if !verify_static(&id, c1) {
            bail!(
                "existing secret.key at {} fails static PoW c1={c1} (delete data dir or lower --pow-c1)",
                path.display()
            );
        }
        return Ok(key);
    }
    let key = grind_secret_key(c1);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, key.to_bytes())
        .with_context(|| format!("write secret key {}", path.display()))?;
    Ok(key)
}

/// Load or create `pow.nonce` satisfying dynamic PoW `c2`.
pub fn load_or_create_nonce(
    path: &Path,
    id: &EndpointId,
    c2: u32,
    kind: PowHasher,
) -> Result<[u8; 32]> {
    if path.exists() {
        let bytes =
            std::fs::read(path).with_context(|| format!("read pow nonce {}", path.display()))?;
        let arr: [u8; 32] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("pow.nonce at {} must be 32 bytes", path.display()))?;
        if !verify_dynamic(id, &arr, c2, kind) {
            bail!(
                "existing pow.nonce at {} fails dynamic PoW c2={c2} hasher={}",
                path.display(),
                kind.as_str()
            );
        }
        return Ok(arr);
    }
    let nonce = grind_nonce(id, c2, kind);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, nonce).with_context(|| format!("write pow nonce {}", path.display()))?;
    Ok(nonce)
}

/// Inbound identity handshake: verify peer nonce, reply with ours.
#[derive(Debug, Clone)]
pub struct IdentityProtocol {
    pub nonce: [u8; 32],
    pub c1: u32,
    pub c2: u32,
    pub hasher: PowHasher,
    pub local_cgnat: bool,
    pub local_region: String,
    pub local_quic_addr: String,
    known_peers: Arc<Mutex<BTreeSet<EndpointId>>>,
    peer_addrs: Arc<Mutex<HashMap<EndpointId, EndpointAddr>>>,
    peer_nats: Arc<Mutex<HashMap<EndpointId, bool>>>,
    peer_regions: Arc<Mutex<HashMap<EndpointId, String>>>,
    memory_lookup: MemoryLookup,
}

impl IdentityProtocol {
    pub fn new(
        nonce: [u8; 32],
        c1: u32,
        c2: u32,
        hasher: PowHasher,
        local_cgnat: bool,
        local_region: String,
        local_quic_addr: String,
        known_peers: Arc<Mutex<BTreeSet<EndpointId>>>,
        peer_addrs: Arc<Mutex<HashMap<EndpointId, EndpointAddr>>>,
        peer_nats: Arc<Mutex<HashMap<EndpointId, bool>>>,
        peer_regions: Arc<Mutex<HashMap<EndpointId, String>>>,
        memory_lookup: MemoryLookup,
    ) -> Self {
        Self {
            nonce,
            c1,
            c2,
            hasher,
            local_cgnat,
            local_region,
            local_quic_addr,
            known_peers,
            peer_addrs,
            peer_nats,
            peer_regions,
            memory_lookup,
        }
    }
}

impl ProtocolHandler for IdentityProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer = connection.remote_id();
        let (mut send, mut recv) = connection.accept_bi().await?;
        match handle_inbound(
            &mut send,
            &mut recv,
            peer,
            &self.nonce,
            self.c1,
            self.c2,
            self.hasher,
            self.local_cgnat,
            &self.local_region,
            &self.local_quic_addr,
            &self.known_peers,
            &self.peer_addrs,
            &self.peer_nats,
            &self.peer_regions,
            &self.memory_lookup,
        )
        .await
        {
            Ok(()) => info!("id handshake accepted peer={peer}"),
            Err(err) => warn!("id handshake reject peer={peer}: {err:#}"),
        }
        connection.closed().await;
        Ok(())
    }
}

fn endpoint_addr_from_quic(peer: EndpointId, quic_addr: &str) -> EndpointAddr {
    if quic_addr.is_empty() {
        return EndpointAddr::new(peer);
    }
    match quic_addr.parse::<std::net::SocketAddr>() {
        Ok(sock) => EndpointAddr::from_parts(peer, [TransportAddr::Ip(sock)]),
        Err(_) => EndpointAddr::new(peer),
    }
}

fn remember_inbound_peer(
    peer: EndpointId,
    quic_addr: &str,
    known_peers: &Mutex<BTreeSet<EndpointId>>,
    peer_addrs: &Mutex<HashMap<EndpointId, EndpointAddr>>,
    memory_lookup: &MemoryLookup,
) {
    let addr = endpoint_addr_from_quic(peer, quic_addr);
    memory_lookup.add_endpoint_info(addr.clone());
    known_peers.lock_safe().insert(peer);
    peer_addrs.lock_safe().insert(peer, addr);
}

async fn handle_inbound(
    send: &mut SendStream,
    recv: &mut RecvStream,
    peer: EndpointId,
    our_nonce: &[u8; 32],
    c1: u32,
    c2: u32,
    hasher: PowHasher,
    local_cgnat: bool,
    local_region: &str,
    local_quic_addr: &str,
    known_peers: &Mutex<BTreeSet<EndpointId>>,
    peer_addrs: &Mutex<HashMap<EndpointId, EndpointAddr>>,
    peer_nats: &Mutex<HashMap<EndpointId, bool>>,
    peer_regions: &Mutex<HashMap<EndpointId, String>>,
    memory_lookup: &MemoryLookup,
) -> Result<()> {
    let hello: IdHello = read_msg(recv).await.context("decode peer IdHello")?;
    verify_peer_pow(&peer, &hello.nonce, c1, c2, hasher)?;
    peer_nats.lock_safe().insert(peer, hello.is_cgnat());
    if !hello.region.is_empty() {
        peer_regions.lock_safe().insert(peer, hello.region.clone());
    }
    write_msg(
        send,
        &IdHello::new(*our_nonce, local_cgnat, local_region, local_quic_addr),
    )
    .await?;
    send.finish()?;
    // Populate peer_addrs so PEX/status tickets include inbound mesh members.
    remember_inbound_peer(
        peer,
        &hello.quic_addr,
        known_peers,
        peer_addrs,
        memory_lookup,
    );
    Ok(())
}

/// Outbound identity handshake after dialing ID_ALPN.
/// Returns (peer_cgnat, peer_region).
pub async fn handshake_outbound(
    endpoint: &iroh::Endpoint,
    peer: EndpointAddr,
    our_nonce: &[u8; 32],
    c1: u32,
    c2: u32,
    hasher: PowHasher,
    local_cgnat: bool,
    local_region: &str,
    local_quic_addr: &str,
) -> Result<(bool, String)> {
    let peer_id = peer.id;
    let conn = endpoint
        .connect(peer, ID_ALPN)
        .await
        .context("connect ID_ALPN")?;
    let (mut send, mut recv) = conn.open_bi().await.context("open id bi")?;
    write_msg(
        &mut send,
        &IdHello::new(*our_nonce, local_cgnat, local_region, local_quic_addr),
    )
    .await?;
    send.finish()?;
    let hello: IdHello = read_msg(&mut recv).await.context("decode peer IdHello")?;
    verify_peer_pow(&peer_id, &hello.nonce, c1, c2, hasher)?;
    info!(
        "id handshake ok peer={peer_id} peer_cgnat={} region={}",
        hello.is_cgnat(),
        hello.region
    );
    Ok((hello.is_cgnat(), hello.region))
}

pub async fn write_msg<T: Serialize>(send: &mut SendStream, msg: &T) -> Result<()> {
    let bytes = postcard::to_allocvec(msg).context("postcard encode")?;
    let len = u32::try_from(bytes.len()).context("message too large")?;
    send.write_all(&len.to_be_bytes()).await?;
    send.write_all(&bytes).await?;
    Ok(())
}

pub async fn read_msg<T: for<'de> Deserialize<'de>>(recv: &mut RecvStream) -> Result<T> {
    read_msg_max(recv, 64 * 1024).await
}

/// Like [`read_msg`] with a caller-chosen size cap (for protocols that carry
/// signed capsules, which grow with video length).
pub async fn read_msg_max<T: for<'de> Deserialize<'de>>(
    recv: &mut RecvStream,
    max_len: usize,
) -> Result<T> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > max_len {
        bail!("message too large: {len} > {max_len}");
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await?;
    postcard::from_bytes(&buf).context("postcard decode")
}

/// Shared PoW parameters for Node.
#[derive(Debug, Clone)]
pub struct PowConfig {
    pub c1: u32,
    pub c2: u32,
    pub hasher: PowHasher,
    pub nonce: [u8; 32],
}

impl PowConfig {
    pub fn load(
        data_dir: &Path,
        c1: u32,
        c2: u32,
        hasher: PowHasher,
    ) -> Result<(SecretKey, Arc<Self>)> {
        let key = load_or_create_secret_key(&data_dir.join("secret.key"), c1)?;
        let id = key.public();
        let nonce = load_or_create_nonce(&data_dir.join("pow.nonce"), &id, c2, hasher)?;
        Ok((
            key,
            Arc::new(Self {
                c1,
                c2,
                hasher,
                nonce,
            }),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leading_zero_bits_counts_across_bytes() {
        assert_eq!(leading_zero_bits(&[0u8; 32]), 256);
        let mut d = [0xffu8; 32];
        assert_eq!(leading_zero_bits(&d), 0);
        d[0] = 0x80;
        assert_eq!(leading_zero_bits(&d), 0);
        d[0] = 0x01;
        assert_eq!(leading_zero_bits(&d), 7);
        d[0] = 0x00;
        d[1] = 0x0f;
        assert_eq!(leading_zero_bits(&d), 12);
        d[1] = 0x00;
        d[2] = 0x10;
        assert_eq!(leading_zero_bits(&d), 19);
    }

    #[test]
    fn ground_identity_passes_static_pow_and_difficulty_is_monotone() {
        let c1 = 8;
        let key = grind_secret_key(c1);
        let id = key.public();
        assert!(verify_static(&id, c1));
        assert!(verify_static(&id, 0));
        assert!(verify_static(&id, leading_zero_bits(&static_digest(&id))));
        assert!(!verify_static(
            &id,
            leading_zero_bits(&static_digest(&id)) + 1
        ));
    }

    #[test]
    fn random_identity_fails_a_hard_static_target() {
        // Draw until we hold a key that provably misses a 12-bit target
        // (expected on the first draw; the loop makes the test deterministic).
        let id = loop {
            let id = SecretKey::generate().public();
            if !verify_static(&id, 12) {
                break id;
            }
        };
        assert!(!verify_static(&id, 12));
        assert!(verify_peer_pow(&id, &[0u8; 32], 12, 0, PowHasher::Blake3).is_err());
    }

    #[test]
    fn ground_nonce_passes_dynamic_pow() {
        let id = SecretKey::generate().public();
        let nonce = grind_nonce(&id, 8, PowHasher::Blake3);
        assert!(verify_dynamic(&id, &nonce, 8, PowHasher::Blake3));
        assert_eq!(
            dynamic_digest(&id, &nonce, PowHasher::Blake3),
            dynamic_digest(&id, &nonce, PowHasher::Blake3)
        );
    }

    #[test]
    fn nonce_is_bound_to_the_identity_and_value() {
        let id = SecretKey::generate().public();
        let nonce = grind_nonce(&id, 12, PowHasher::Blake3);
        assert!(verify_dynamic(&id, &nonce, 12, PowHasher::Blake3));

        // A different identity must not inherit the proof (retry until the
        // other identity provably misses the target).
        let other = loop {
            let o = SecretKey::generate().public();
            if !verify_dynamic(&o, &nonce, 12, PowHasher::Blake3) {
                break o;
            }
        };
        assert!(!verify_dynamic(&other, &nonce, 12, PowHasher::Blake3));

        // A different nonce for the same identity must not inherit it either.
        let bad_nonce = loop {
            let n: [u8; 32] = rand::random();
            if !verify_dynamic(&id, &n, 12, PowHasher::Blake3) {
                break n;
            }
        };
        assert!(!verify_dynamic(&id, &bad_nonce, 12, PowHasher::Blake3));
    }

    #[test]
    fn verify_peer_pow_requires_both_proofs() {
        let (c1, c2) = (6, 6);
        let key = grind_secret_key(c1);
        let id = key.public();
        let nonce = grind_nonce(&id, c2, PowHasher::Blake3);
        assert!(verify_peer_pow(&id, &nonce, c1, c2, PowHasher::Blake3).is_ok());

        let bad_nonce = loop {
            let n: [u8; 32] = rand::random();
            if !verify_dynamic(&id, &n, c2, PowHasher::Blake3) {
                break n;
            }
        };
        let err = verify_peer_pow(&id, &bad_nonce, c1, c2, PowHasher::Blake3).unwrap_err();
        assert!(err.to_string().contains("dynamic"), "{err}");

        let hard_c1 = leading_zero_bits(&static_digest(&id)) + 1;
        let err = verify_peer_pow(&id, &nonce, hard_c1, c2, PowHasher::Blake3).unwrap_err();
        assert!(err.to_string().contains("static"), "{err}");
    }

    #[test]
    fn secret_key_persists_and_is_revalidated_on_load() {
        let dir = std::env::temp_dir().join(format!(
            "graft-pow-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let path = dir.join("secret.key");
        let key = load_or_create_secret_key(&path, 6).unwrap();
        let again = load_or_create_secret_key(&path, 6).unwrap();
        assert_eq!(key.to_bytes(), again.to_bytes());

        // A stored key that does not meet a harder target is refused.
        let id = key.public();
        let harder = leading_zero_bits(&static_digest(&id)) + 1;
        assert!(load_or_create_secret_key(&path, harder).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn argon2id_nonce_is_memory_hard_and_verifiable() {
        // Keep the memory cost tiny in unit tests so CI stays fast.
        // SAFETY: process-wide env for this test binary only.
        unsafe {
            std::env::set_var("GRAFT_ARGON2_M_KIB", "1024");
            std::env::set_var("GRAFT_ARGON2_T", "1");
        }
        let id = SecretKey::generate().public();
        let nonce = grind_nonce(&id, 4, PowHasher::Argon2id);
        assert!(verify_dynamic(&id, &nonce, 4, PowHasher::Argon2id));
        assert_ne!(
            dynamic_digest(&id, &nonce, PowHasher::Blake3),
            dynamic_digest(&id, &nonce, PowHasher::Argon2id)
        );
    }
}
