//! Proof-of-storage audits between real nodes: every kind of answer must land in the
//! right outcome so "peer lacks the blob" is never confused with "peer lied".

mod common;

use bytes::Bytes;
use common::config;
use graft::Node;

async fn pair(name: &str) -> (Node, Node, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("graft-audit-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let a = Node::start(config(root.join("a"), false)).await.unwrap();
    let b = Node::start(config(root.join("b"), false)).await.unwrap();
    a.connect_peer(b.local_addr()).await.unwrap();
    b.connect_peer(a.local_addr()).await.unwrap();
    (a, b, root)
}

fn payload(tag: u8) -> Bytes {
    Bytes::from(vec![tag; 48 * 1024])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn honest_holder_passes_and_counters_record_it() {
    let (a, b, _root) = pair("pass").await;
    let hash = a.import_bytes(payload(7)).await.unwrap();
    b.fetch_blob(hash, a.local_addr()).await.unwrap();

    let res = a.audit_peer(b.local_addr(), hash).await.unwrap();
    assert!(res.passed, "{res:?}");
    assert_eq!(res.outcome, "pass");
    assert_eq!(res.reason.as_deref(), Some("ok"));
    assert_eq!(a.status().unwrap().counters.get("audit.pass"), Some(&1));
    assert_eq!(
        b.status().unwrap().counters.get("audit_responder.ok"),
        Some(&1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_without_the_blob_is_missing_not_mismatch() {
    let (a, b, _root) = pair("missing").await;
    // B never receives this blob.
    let hash = a.import_bytes(payload(9)).await.unwrap();

    let res = a.audit_peer(b.local_addr(), hash).await.unwrap();
    assert!(!res.passed);
    assert_eq!(res.outcome, "missing_blob", "{res:?}");
    assert_eq!(res.reason.as_deref(), Some("not_found"));
    let counters = a.status().unwrap().counters;
    assert_eq!(counters.get("audit.missing_blob"), Some(&1));
    assert_eq!(counters.get("audit.mismatch"), None);
    assert_eq!(
        b.status()
            .unwrap()
            .counters
            .get("audit_responder.not_found"),
        Some(&1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn altered_data_is_a_mismatch() {
    let (a, b, root) = pair("mismatch").await;
    let hash = a.import_bytes(payload(3)).await.unwrap();
    b.fetch_blob(hash, a.local_addr()).await.unwrap();

    // Overwrite B's stored payload in place (same length, different bytes).
    let data = root
        .join("b")
        .join("blobs")
        .join("data")
        .join(format!("{}.data", hash.to_hex()));
    std::fs::write(&data, vec![0xEEu8; 48 * 1024]).unwrap();

    let res = a.audit_peer(b.local_addr(), hash).await.unwrap();
    assert_eq!(res.outcome, "mismatch", "{res:?}");
    assert_eq!(res.reason.as_deref(), Some("ok"));
    assert_eq!(a.status().unwrap().counters.get("audit.mismatch"), Some(&1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_peers_that_pinned_for_us_are_audit_targets() {
    let (a, b, _root) = pair("assigned").await;
    let hash = a.import_bytes(payload(5)).await.unwrap();

    // B is connected but was never asked to hold anything: it must not be audited.
    assert!(a.random_audit_peer().is_none());
    assert!(a.random_assigned_hash(b.local_addr().id).unwrap().is_none());

    a.replicate_hashes(&[*hash.as_bytes()], &a.endpoint_id().to_string())
        .await
        .unwrap();

    let target = a.random_audit_peer().expect("B pinned a blob for A");
    assert_eq!(target.id, b.local_addr().id);
    assert_eq!(a.random_assigned_hash(target.id).unwrap(), Some(hash));
    let res = a.audit_peer(target, hash).await.unwrap();
    assert!(res.passed, "{res:?}");
}

/// A corruptor's inline-sized blobs have no payload file to overwrite, so the sim hook
/// must still make the peer fail an audit on them.
#[cfg(feature = "sim")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corrupted_small_blob_is_caught() {
    let (a, b, _root) = pair("inline").await;
    let hash = a
        .import_bytes(Bytes::from(vec![0x42u8; 300]))
        .await
        .unwrap();
    b.fetch_blob(hash, a.local_addr()).await.unwrap();
    assert!(a.audit_peer(b.local_addr(), hash).await.unwrap().passed);

    b.storage().sim_corrupt(hash);
    let res = a.audit_peer(b.local_addr(), hash).await.unwrap();
    assert_eq!(res.outcome, "mismatch", "{res:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rotted_local_copy_is_never_used_to_accuse_a_peer() {
    let (a, b, root) = pair("rot").await;
    let hash = a.import_bytes(payload(8)).await.unwrap();
    b.fetch_blob(hash, a.local_addr()).await.unwrap();
    assert!(a.storage().verify_local(hash).await.unwrap());

    // Bit-rot on the auditor's own disk: the honest peer must not be blamed for it.
    let data = root
        .join("a")
        .join("blobs")
        .join("data")
        .join(format!("{}.data", hash.to_hex()));
    std::fs::write(&data, vec![0u8; 48 * 1024]).unwrap();
    assert!(!a.storage().verify_local(hash).await.unwrap());

    let err = a.audit_peer(b.local_addr(), hash).await.unwrap_err();
    assert!(
        format!("{err:#}").contains("failed verification"),
        "{err:#}"
    );
    let counters = a.status().unwrap().counters;
    assert_eq!(counters.get("audit.skip_local_damaged"), Some(&1));
    assert_eq!(counters.get("audit.mismatch"), None);
}
