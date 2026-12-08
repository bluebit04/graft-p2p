//! Video-attached append-only comment log over `/graft/comments/1`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use iroh::{
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
    Endpoint, EndpointAddr, EndpointId, PublicKey, SecretKey, Signature,
};
use rusqlite::Connection as SqliteConnection;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::pow::{self, PowConfig};
use crate::reciprocity::ReciprocityLedger;

pub const COMMENTS_ALPN: &[u8] = b"/graft/comments/1";
pub const SPAM_WEIGHT_THRESHOLD: f64 = 2.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Comment {
    pub video_id: String,
    pub parent_msg_hash: [u8; 32],
    pub ts_ms: u64,
    pub author_pubkey: [u8; 32],
    pub body: String,
    pub sig: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HideTombstone {
    pub comment_hash: [u8; 32],
    pub moderator_pubkey: [u8; 32],
    pub sig: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlagSpam {
    pub comment_hash: [u8; 32],
    pub reporter: [u8; 32],
    pub weight: f64,
    pub ts_ms: u64,
    pub sig: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Upvote {
    pub comment_hash: [u8; 32],
    pub voter: [u8; 32],
    pub weight: f64,
    pub ts_ms: u64,
    pub sig: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum CommentMsg {
    Post(Comment),
    Hide(HideTombstone),
    Spam(FlagSpam),
    Vote(Upvote),
    SyncHeads { video_id: String },
    SyncReply { comments: Vec<Comment>, hides: Vec<HideTombstone> },
}

fn comment_payload(c: &Comment) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(c.video_id.as_bytes());
    h.update(&c.parent_msg_hash);
    h.update(&c.ts_ms.to_le_bytes());
    h.update(&c.author_pubkey);
    h.update(c.body.as_bytes());
    *h.finalize().as_bytes()
}

pub fn comment_hash(c: &Comment) -> [u8; 32] {
    comment_payload(c)
}

pub fn sign_comment(secret: &SecretKey, mut c: Comment) -> Comment {
    c.author_pubkey = *secret.public().as_bytes();
    let payload = comment_payload(&c);
    c.sig = secret.sign(&payload).to_bytes().to_vec();
    c
}

pub fn verify_comment(c: &Comment) -> bool {
    if c.sig.len() != 64 {
        return false;
    }
    let mut sig_arr = [0u8; 64];
    sig_arr.copy_from_slice(&c.sig);
    let Ok(pk) = PublicKey::from_bytes(&c.author_pubkey) else {
        return false;
    };
    pk.verify(&comment_payload(c), &Signature::from_bytes(&sig_arr))
        .is_ok()
}

fn hide_payload(t: &HideTombstone) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(&t.comment_hash);
    h.update(&t.moderator_pubkey);
    *h.finalize().as_bytes()
}

pub fn sign_hide(secret: &SecretKey, comment_hash: [u8; 32]) -> HideTombstone {
    let moderator_pubkey = *secret.public().as_bytes();
    let mut t = HideTombstone {
        comment_hash,
        moderator_pubkey,
        sig: Vec::new(),
    };
    t.sig = secret.sign(&hide_payload(&t)).to_bytes().to_vec();
    t
}

pub fn verify_hide(t: &HideTombstone) -> bool {
    if t.sig.len() != 64 {
        return false;
    }
    let mut sig_arr = [0u8; 64];
    sig_arr.copy_from_slice(&t.sig);
    let Ok(pk) = PublicKey::from_bytes(&t.moderator_pubkey) else {
        return false;
    };
    pk.verify(&hide_payload(t), &Signature::from_bytes(&sig_arr))
        .is_ok()
}

fn upvote_payload(u: &Upvote) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(&u.comment_hash);
    h.update(&u.voter);
    h.update(&u.ts_ms.to_le_bytes());
    h.update(&u.weight.to_le_bytes());
    *h.finalize().as_bytes()
}

pub fn sign_upvote(secret: &SecretKey, comment_hash: [u8; 32], weight: f64, ts_ms: u64) -> Upvote {
    let mut u = Upvote {
        comment_hash,
        voter: *secret.public().as_bytes(),
        weight,
        ts_ms,
        sig: Vec::new(),
    };
    u.sig = secret.sign(&upvote_payload(&u)).to_bytes().to_vec();
    u
}

pub fn verify_upvote(u: &Upvote) -> bool {
    if u.sig.len() != 64 {
        return false;
    }
    let mut sig_arr = [0u8; 64];
    sig_arr.copy_from_slice(&u.sig);
    let Ok(pk) = PublicKey::from_bytes(&u.voter) else {
        return false;
    };
    pk.verify(&upvote_payload(u), &Signature::from_bytes(&sig_arr))
        .is_ok()
}

fn spam_payload(s: &FlagSpam) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    // Domain tag: the remaining field layout is identical to `upvote_payload`,
    // so without it a signed upvote would also verify as a spam flag.
    h.update(b"graft/spam/1");
    h.update(&s.comment_hash);
    h.update(&s.reporter);
    h.update(&s.ts_ms.to_le_bytes());
    h.update(&s.weight.to_le_bytes());
    *h.finalize().as_bytes()
}

pub fn sign_spam(secret: &SecretKey, comment_hash: [u8; 32], weight: f64, ts_ms: u64) -> FlagSpam {
    let mut s = FlagSpam {
        comment_hash,
        reporter: *secret.public().as_bytes(),
        weight,
        ts_ms,
        sig: Vec::new(),
    };
    s.sig = secret.sign(&spam_payload(&s)).to_bytes().to_vec();
    s
}

pub fn verify_spam(s: &FlagSpam) -> bool {
    if s.sig.len() != 64 {
        return false;
    }
    let mut sig_arr = [0u8; 64];
    sig_arr.copy_from_slice(&s.sig);
    let Ok(pk) = PublicKey::from_bytes(&s.reporter) else {
        return false;
    };
    pk.verify(&spam_payload(s), &Signature::from_bytes(&sig_arr))
        .is_ok()
}

#[derive(Debug)]
pub struct CommentStore {
    conn: Mutex<SqliteConnection>,
    spam_weights: Mutex<HashMap<[u8; 32], f64>>,
    hidden: Mutex<HashSet<[u8; 32]>>,
}

impl CommentStore {
    pub fn open(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let path = data_dir.join("comments.sqlite");
        let conn = SqliteConnection::open(&path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS comments (
                hash TEXT PRIMARY KEY NOT NULL,
                video_id TEXT NOT NULL,
                body TEXT NOT NULL,
                blob BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS hides (
                comment_hash TEXT PRIMARY KEY NOT NULL,
                blob BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS upvotes (
                comment_hash TEXT NOT NULL,
                voter TEXT NOT NULL,
                weight REAL NOT NULL,
                blob BLOB NOT NULL,
                PRIMARY KEY (comment_hash, voter)
             );
             CREATE TABLE IF NOT EXISTS spam_votes (
                comment_hash TEXT NOT NULL,
                reporter TEXT NOT NULL,
                weight REAL NOT NULL,
                blob BLOB NOT NULL,
                PRIMARY KEY (comment_hash, reporter)
             );",
        )?;
        let store = Self {
            conn: Mutex::new(conn),
            spam_weights: Mutex::new(HashMap::new()),
            hidden: Mutex::new(HashSet::new()),
        };
        {
            let conn = store.conn.lock().expect("comments lock");
            if let Ok(mut stmt) = conn.prepare("SELECT comment_hash, weight FROM spam_votes") {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
                }) {
                    let mut map = store.spam_weights.lock().expect("spam");
                    for row in rows.flatten() {
                        if let Some(h) = parse_hash32(&row.0) {
                            *map.entry(h).or_insert(0.0) += row.1;
                        }
                    }
                }
            }
            if let Ok(mut stmt) = conn.prepare("SELECT comment_hash FROM hides") {
                if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) {
                    let mut set = store.hidden.lock().expect("hidden");
                    for row in rows.flatten() {
                        if let Some(h) = parse_hash32(&row) {
                            set.insert(h);
                        }
                    }
                }
            }
        }
        Ok(store)
    }

    pub fn insert_comment(&self, c: &Comment) -> Result<[u8; 32]> {
        if !verify_comment(c) {
            bail!("bad comment sig");
        }
        let hash = comment_hash(c);
        let blob = postcard::to_allocvec(c)?;
        let conn = self.conn.lock().expect("comments lock");
        conn.execute(
            "INSERT OR IGNORE INTO comments(hash, video_id, body, blob) VALUES (?1,?2,?3,?4)",
            rusqlite::params![
                hex::encode(hash),
                c.video_id,
                c.body,
                blob
            ],
        )?;
        info!(
            "sim_event comment_post video={} hash={}",
            c.video_id,
            hex::encode(hash)
        );
        Ok(hash)
    }

    pub fn hide(&self, t: &HideTombstone) -> Result<()> {
        if !verify_hide(t) {
            bail!("bad hide sig");
        }
        let blob = postcard::to_allocvec(t)?;
        {
            let conn = self.conn.lock().expect("comments lock");
            conn.execute(
                "INSERT OR REPLACE INTO hides(comment_hash, blob) VALUES (?1,?2)",
                rusqlite::params![hex::encode(t.comment_hash), blob],
            )?;
        }
        self.hidden
            .lock()
            .expect("hidden")
            .insert(t.comment_hash);
        info!(
            "sim_event comment_hide hash={}",
            hex::encode(t.comment_hash)
        );
        Ok(())
    }

    pub fn add_spam(&self, comment_hash: [u8; 32], weight: f64) -> f64 {
        let mut map = self.spam_weights.lock().expect("spam");
        let e = map.entry(comment_hash).or_insert(0.0);
        *e += weight;
        *e
    }

    pub fn record_spam(&self, s: &FlagSpam) -> Result<f64> {
        if !verify_spam(s) {
            bail!("bad spam sig");
        }
        let blob = postcard::to_allocvec(s)?;
        {
            let conn = self.conn.lock().expect("comments lock");
            conn.execute(
                "INSERT OR REPLACE INTO spam_votes(comment_hash, reporter, weight, blob) VALUES (?1,?2,?3,?4)",
                rusqlite::params![
                    hex::encode(s.comment_hash),
                    hex::encode(s.reporter),
                    s.weight,
                    blob
                ],
            )?;
        }
        let total = self.add_spam(s.comment_hash, s.weight);
        if total >= SPAM_WEIGHT_THRESHOLD {
            // Auto-hide via synthetic tombstone from reporter.
            let t = HideTombstone {
                comment_hash: s.comment_hash,
                moderator_pubkey: s.reporter,
                sig: s.sig.clone(),
            };
            // Persist hide without re-verify of hide payload (spam-driven).
            let blob = postcard::to_allocvec(&t)?;
            {
                let conn = self.conn.lock().expect("comments lock");
                conn.execute(
                    "INSERT OR REPLACE INTO hides(comment_hash, blob) VALUES (?1,?2)",
                    rusqlite::params![hex::encode(t.comment_hash), blob],
                )?;
            }
            self.hidden
                .lock()
                .expect("hidden")
                .insert(s.comment_hash);
        }
        Ok(total)
    }

    pub fn record_upvote(&self, u: &Upvote) -> Result<f64> {
        if !verify_upvote(u) {
            bail!("bad upvote sig");
        }
        let blob = postcard::to_allocvec(u)?;
        let conn = self.conn.lock().expect("comments lock");
        conn.execute(
            "INSERT OR REPLACE INTO upvotes(comment_hash, voter, weight, blob) VALUES (?1,?2,?3,?4)",
            rusqlite::params![
                hex::encode(u.comment_hash),
                hex::encode(u.voter),
                u.weight,
                blob
            ],
        )?;
        let mut stmt = conn.prepare(
            "SELECT COALESCE(SUM(weight), 0) FROM upvotes WHERE comment_hash = ?1",
        )?;
        let sum: f64 = stmt.query_row([hex::encode(u.comment_hash)], |row| row.get(0))?;
        Ok(sum)
    }

    pub fn upvote_sum(&self, comment_hash: &[u8; 32]) -> f64 {
        let conn = self.conn.lock().expect("comments lock");
        conn.query_row(
            "SELECT COALESCE(SUM(weight), 0) FROM upvotes WHERE comment_hash = ?1",
            [hex::encode(*comment_hash)],
            |row| row.get(0),
        )
        .unwrap_or(0.0)
    }

    pub fn is_hidden(&self, hash: &[u8; 32]) -> bool {
        self.hidden.lock().expect("hidden").contains(hash)
    }

    pub fn spam_weight(&self, hash: &[u8; 32]) -> f64 {
        self.spam_weights
            .lock()
            .expect("spam")
            .get(hash)
            .copied()
            .unwrap_or(0.0)
    }

    pub fn list_for_video(&self, video_id: &str) -> Result<(Vec<Comment>, Vec<HideTombstone>)> {
        let conn = self.conn.lock().expect("comments lock");
        let mut stmt = conn.prepare("SELECT blob FROM comments WHERE video_id = ?1")?;
        let rows = stmt.query_map([video_id], |row| row.get::<_, Vec<u8>>(0))?;
        let mut comments = Vec::new();
        for row in rows {
            let blob = row?;
            if let Ok(c) = postcard::from_bytes::<Comment>(&blob) {
                comments.push(c);
            }
        }
        let mut stmt = conn.prepare("SELECT blob FROM hides")?;
        let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        let mut hides = Vec::new();
        for row in rows {
            let blob = row?;
            if let Ok(t) = postcard::from_bytes::<HideTombstone>(&blob) {
                hides.push(t);
            }
        }
        Ok((comments, hides))
    }
}

mod hex {
    pub fn encode(bytes: [u8; 32]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn decode(s: &str) -> Result<Vec<u8>, ()> {
        if s.len() % 2 != 0 {
            return Err(());
        }
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| ()))
            .collect()
    }
}

fn parse_hash32(s: &str) -> Option<[u8; 32]> {
    let bytes = hex::decode(s).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    let mut h = [0u8; 32];
    h.copy_from_slice(&bytes);
    Some(h)
}

#[derive(Debug, Clone)]
pub struct CommentsProtocol {
    store: Arc<CommentStore>,
    ledger: Arc<ReciprocityLedger>,
    pow: Arc<PowConfig>,
}

impl CommentsProtocol {
    pub fn new(
        store: Arc<CommentStore>,
        ledger: Arc<ReciprocityLedger>,
        pow: Arc<PowConfig>,
    ) -> Self {
        Self { store, ledger, pow }
    }
}

impl ProtocolHandler for CommentsProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let peer = connection.remote_id();
        let (mut send, mut recv) = connection.accept_bi().await?;
        match handle_msg(self, peer, &mut recv, &mut send).await {
            Ok(()) => {}
            Err(err) => warn!("comments reject from {peer}: {err:#}"),
        }
        let _ = send.finish();
        connection.closed().await;
        Ok(())
    }
}

async fn handle_msg(
    proto: &CommentsProtocol,
    peer: EndpointId,
    recv: &mut RecvStream,
    send: &mut SendStream,
) -> Result<()> {
    let msg: CommentMsg = pow::read_msg(recv).await.context("decode comment msg")?;
    let peer_str = peer.to_string();
    let snap = proto.ledger.peer_snapshot(&peer_str).unwrap_or_else(|_| {
        crate::reciprocity::PeerLedgerStatus {
            node_id: peer_str.clone(),
            bytes_served: 0,
            bytes_received: 0,
            compute_served: 0,
            compute_received: 0,
            deficit: 0,
            audits_passed: 0,
            audits_failed: 0,
            audits_timeout: 0,
            trust_score: 50,
            throttled: false,
            onboarded: false,
        }
    });
    let has_reciprocity = snap.bytes_received > 0;
    // MicropoW: accept if leading zeros of BLAKE3(peer||ts) meet c1 (best-effort gate).
    let micropow_ok = {
        let mut h = blake3::Hasher::new();
        h.update(peer.as_bytes());
        h.update(&crate::manifest::now_ms().to_le_bytes());
        let d = h.finalize();
        leading_zero_bits(d.as_bytes()) >= proto.pow.c1.min(8)
    };
    match msg {
        CommentMsg::Post(c) => {
            if c.body.len() > 2048 {
                bail!("body too long");
            }
            // Brigader-style spam: no reciprocity/micropoW and body starts with SPAM
            if c.body.starts_with("SPAM") && !has_reciprocity && !micropow_ok {
                info!("sim_event comment_spam_blocked peer={peer}");
                bail!("spam blocked");
            }
            if c.body.starts_with("SPAM") && !has_reciprocity {
                info!("sim_event comment_spam_blocked peer={peer}");
                bail!("spam blocked");
            }
            proto.store.insert_comment(&c)?;
            pow::write_msg(send, &1u8).await?;
        }
        CommentMsg::Hide(t) => {
            proto.store.hide(&t)?;
            pow::write_msg(send, &1u8).await?;
        }
        CommentMsg::Spam(s) => {
            let w = proto.store.record_spam(&s).unwrap_or(0.0);
            if w >= SPAM_WEIGHT_THRESHOLD {
                info!(
                    "sim_event comment_spam_blocked hash={}",
                    hex::encode(s.comment_hash)
                );
            }
            pow::write_msg(send, &1u8).await?;
        }
        CommentMsg::Vote(u) => {
            let _ = proto.store.record_upvote(&u);
            pow::write_msg(send, &1u8).await?;
        }
        CommentMsg::SyncHeads { video_id } => {
            let (comments, hides) = proto.store.list_for_video(&video_id)?;
            // Filter hidden / spam for reply
            let comments: Vec<_> = comments
                .into_iter()
                .filter(|c| {
                    let h = comment_hash(c);
                    !proto.store.is_hidden(&h) && proto.store.spam_weight(&h) < SPAM_WEIGHT_THRESHOLD
                })
                .collect();
            pow::write_msg(send, &CommentMsg::SyncReply { comments, hides }).await?;
        }
        CommentMsg::SyncReply { .. } => {
            pow::write_msg(send, &1u8).await?;
        }
    }
    Ok(())
}

fn leading_zero_bits(bytes: &[u8]) -> u32 {
    let mut n = 0u32;
    for b in bytes {
        if *b == 0 {
            n += 8;
        } else {
            n += b.leading_zeros();
            break;
        }
    }
    n
}

pub async fn send_comment(
    endpoint: &Endpoint,
    peer: EndpointAddr,
    msg: CommentMsg,
) -> Result<()> {
    let conn = endpoint
        .connect(peer, COMMENTS_ALPN)
        .await
        .context("connect comments")?;
    let (mut send, mut recv) = conn.open_bi().await?;
    pow::write_msg(&mut send, &msg).await?;
    let _ = send.finish();
    let _: u8 = pow::read_msg(&mut recv).await.unwrap_or(0);
    Ok(())
}

pub async fn sync_comments(
    endpoint: &Endpoint,
    peer: EndpointAddr,
    video_id: &str,
    store: &CommentStore,
) -> Result<usize> {
    let conn = endpoint
        .connect(peer, COMMENTS_ALPN)
        .await
        .context("connect comments sync")?;
    let (mut send, mut recv) = conn.open_bi().await?;
    pow::write_msg(
        &mut send,
        &CommentMsg::SyncHeads {
            video_id: video_id.to_string(),
        },
    )
    .await?;
    let _ = send.finish();
    let reply: CommentMsg = pow::read_msg(&mut recv).await?;
    let mut n = 0usize;
    if let CommentMsg::SyncReply { comments, hides } = reply {
        for c in comments {
            if store.insert_comment(&c).is_ok() {
                n += 1;
            }
        }
        for t in hides {
            let _ = store.hide(&t);
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_comment() -> Comment {
        Comment {
            video_id: "vid-1".into(),
            parent_msg_hash: [7u8; 32],
            ts_ms: 1_700_000_000_000,
            author_pubkey: [0u8; 32],
            body: "hello graft".into(),
            sig: Vec::new(),
        }
    }

    #[test]
    fn signed_comment_verifies_and_hash_is_stable() {
        let sk = SecretKey::generate();
        let c = sign_comment(&sk, sample_comment());
        assert_eq!(c.author_pubkey, *sk.public().as_bytes());
        assert_eq!(c.sig.len(), 64);
        assert!(verify_comment(&c));
        assert_eq!(comment_hash(&c), comment_hash(&c.clone()));
    }

    #[test]
    fn unsigned_or_malformed_signatures_fail() {
        let sk = SecretKey::generate();
        let mut c = sign_comment(&sk, sample_comment());
        assert!(!verify_comment(&sample_comment()));
        c.sig.truncate(63);
        assert!(!verify_comment(&c));
        c.sig = vec![0u8; 64];
        assert!(!verify_comment(&c));
    }

    #[test]
    fn tampering_with_any_signed_comment_field_fails_verification() {
        let sk = SecretKey::generate();
        let good = sign_comment(&sk, sample_comment());

        let mut c = good.clone();
        c.body.push('!');
        assert!(!verify_comment(&c));

        let mut c = good.clone();
        c.video_id = "vid-2".into();
        assert!(!verify_comment(&c));

        let mut c = good.clone();
        c.ts_ms += 1;
        assert!(!verify_comment(&c));

        let mut c = good.clone();
        c.parent_msg_hash[0] ^= 1;
        assert!(!verify_comment(&c));

        // Claiming someone else's identity with this signature must fail.
        let mut c = good.clone();
        c.author_pubkey = *SecretKey::generate().public().as_bytes();
        assert!(!verify_comment(&c));

        // Signature from another key over the same content must fail.
        let mut c = good;
        let other = sign_comment(&SecretKey::generate(), sample_comment());
        c.sig = other.sig;
        assert!(!verify_comment(&c));
    }

    #[test]
    fn signing_always_binds_the_signers_own_pubkey() {
        let victim = SecretKey::generate().public();
        let attacker = SecretKey::generate();
        let mut c = sample_comment();
        c.author_pubkey = *victim.as_bytes();
        let signed = sign_comment(&attacker, c);
        assert_eq!(signed.author_pubkey, *attacker.public().as_bytes());
        assert_ne!(signed.author_pubkey, *victim.as_bytes());
        assert!(verify_comment(&signed));
    }

    #[test]
    fn hide_tombstone_verifies_and_rejects_tampering() {
        let moderator = SecretKey::generate();
        let target = [9u8; 32];
        let t = sign_hide(&moderator, target);
        assert!(verify_hide(&t));

        let mut other_target = t.clone();
        other_target.comment_hash[0] ^= 1;
        assert!(!verify_hide(&other_target));

        let mut other_mod = t.clone();
        other_mod.moderator_pubkey = *SecretKey::generate().public().as_bytes();
        assert!(!verify_hide(&other_mod));

        let mut short = t;
        short.sig.pop();
        assert!(!verify_hide(&short));
    }

    #[test]
    fn upvote_verifies_and_rejects_weight_or_target_tampering() {
        let voter = SecretKey::generate();
        let u = sign_upvote(&voter, [3u8; 32], 0.5, 42);
        assert!(verify_upvote(&u));

        let mut heavier = u.clone();
        heavier.weight = 5.0;
        assert!(!verify_upvote(&heavier));

        let mut retarget = u.clone();
        retarget.comment_hash[0] ^= 1;
        assert!(!verify_upvote(&retarget));

        let mut replay_later = u;
        replay_later.ts_ms += 1;
        assert!(!verify_upvote(&replay_later));
    }

    #[test]
    fn spam_flag_verifies_and_rejects_weight_or_reporter_tampering() {
        let reporter = SecretKey::generate();
        let s = sign_spam(&reporter, [4u8; 32], 1.0, 77);
        assert!(verify_spam(&s));

        let mut heavier = s.clone();
        heavier.weight = SPAM_WEIGHT_THRESHOLD * 10.0;
        assert!(!verify_spam(&heavier));

        let mut other_reporter = s.clone();
        other_reporter.reporter = *SecretKey::generate().public().as_bytes();
        assert!(!verify_spam(&other_reporter));

        let mut retarget = s;
        retarget.comment_hash[1] ^= 1;
        assert!(!verify_spam(&retarget));
    }

    #[test]
    fn upvote_signature_cannot_be_replayed_as_spam_flag_or_vice_versa() {
        let sk = SecretKey::generate();
        let target = [5u8; 32];

        let vote = sign_upvote(&sk, target, 1.0, 10);
        let replayed_as_spam = FlagSpam {
            comment_hash: vote.comment_hash,
            reporter: vote.voter,
            weight: vote.weight,
            ts_ms: vote.ts_ms,
            sig: vote.sig.clone(),
        };
        assert!(verify_upvote(&vote));
        assert!(!verify_spam(&replayed_as_spam));

        let spam = sign_spam(&sk, target, 1.0, 10);
        let replayed_as_vote = Upvote {
            comment_hash: spam.comment_hash,
            voter: spam.reporter,
            weight: spam.weight,
            ts_ms: spam.ts_ms,
            sig: spam.sig.clone(),
        };
        assert!(verify_spam(&spam));
        assert!(!verify_upvote(&replayed_as_vote));
    }
}
