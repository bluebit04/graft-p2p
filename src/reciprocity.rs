//! Tokenless barter ledger with trust scores, compute credit, and tit-for-tat throttling.

#![allow(dead_code)]

use crate::sync::MutexExt;
use std::{path::Path, sync::Mutex};

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::Serialize;

const TRUST_DEFAULT: i64 = 50;
const TRUST_PASS_DELTA: i64 = 10;
const TRUST_FAIL_DELTA: i64 = 30;
const TRUST_MIN: i64 = 0;
const TRUST_MAX: i64 = 100;
/// Consecutive audits that could neither pass nor fail the peer (unreadable, refused,
/// garbled) before the peer is treated as having failed: a node that can never prove
/// it holds data is not storing it.
pub const CONTAINMENT_LIMIT: u64 = 3;

/// Per-peer ledger snapshot for status / HTTP responses.
#[derive(Debug, Clone, Serialize)]
pub struct PeerLedgerStatus {
    pub node_id: String,
    pub bytes_served: u64,
    pub bytes_received: u64,
    pub compute_served: u64,
    pub compute_received: u64,
    pub deficit: i64,
    pub audits_passed: u64,
    pub audits_failed: u64,
    pub audits_timeout: u64,
    pub trust_score: u64,
    pub throttled: bool,
    pub onboarded: bool,
}

/// Per-peer bytes/compute ledger stored in SQLite.
#[derive(Debug)]
pub struct ReciprocityLedger {
    conn: Mutex<Connection>,
}

impl ReciprocityLedger {
    /// Open (or create) the ledger database and ensure tables exist.
    pub fn open(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("create data dir {}", data_dir.display()))?;
        let path = data_dir.join("ledger.sqlite");
        let conn = Connection::open(&path)
            .with_context(|| format!("open ledger db {}", path.display()))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS peer_ledger (
                node_id TEXT PRIMARY KEY NOT NULL,
                bytes_served INTEGER NOT NULL DEFAULT 0,
                bytes_received INTEGER NOT NULL DEFAULT 0,
                compute_served INTEGER NOT NULL DEFAULT 0,
                compute_received INTEGER NOT NULL DEFAULT 0,
                audits_passed INTEGER NOT NULL DEFAULT 0,
                audits_failed INTEGER NOT NULL DEFAULT 0,
                audits_timeout INTEGER NOT NULL DEFAULT 0,
                trust_score INTEGER NOT NULL DEFAULT 50,
                throttled INTEGER NOT NULL DEFAULT 0,
                onboarded INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
             );
             -- Blobs a peer confirmed it pinned at our request. Storage audits may only
             -- challenge a peer for a blob it committed to hold.
             CREATE TABLE IF NOT EXISTS peer_assignments (
                node_id TEXT NOT NULL,
                hash TEXT NOT NULL,
                assigned_at TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (node_id, hash)
             );",
        )?;
        let _ = conn.execute(
            "ALTER TABLE peer_ledger ADD COLUMN compute_served INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE peer_ledger ADD COLUMN compute_received INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE peer_ledger ADD COLUMN audits_timeout INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE peer_ledger ADD COLUMN onboarded INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE peer_ledger ADD COLUMN audits_contained INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE peer_ledger ADD COLUMN first_seen TEXT NOT NULL DEFAULT (datetime('now'))",
            [],
        );
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn ensure_peer(&self, node_id: &str) -> Result<()> {
        let conn = self.conn.lock_safe();
        conn.execute(
            "INSERT INTO peer_ledger(
                node_id, bytes_served, bytes_received, compute_served, compute_received,
                audits_passed, audits_failed, audits_timeout, trust_score, throttled, onboarded,
                first_seen
             ) VALUES (?1, 0, 0, 0, 0, 0, 0, 0, ?2, 0, 0, datetime('now'))
             ON CONFLICT(node_id) DO NOTHING",
            rusqlite::params![node_id, TRUST_DEFAULT],
        )?;
        Ok(())
    }

    /// Hours since first_seen, or 0 on error.
    pub fn uptime_hours(&self, node_id: &str) -> Result<f64> {
        self.ensure_peer(node_id)?;
        let conn = self.conn.lock_safe();
        let hours: f64 = conn.query_row(
            "SELECT CAST((julianday('now') - julianday(first_seen)) * 24.0 AS REAL)
             FROM peer_ledger WHERE node_id = ?1",
            [node_id],
            |row| row.get(0),
        )?;
        Ok(hours.max(0.0))
    }

    /// Flag weight: trust/100 * min(1, bytes_received/max_debt) * uptime_factor (0→1 over 24h).
    pub fn flag_weight(&self, node_id: &str, max_debt_bytes: u64) -> Result<f64> {
        let snap = self.peer_snapshot(node_id)?;
        let trust = (snap.trust_score as f64 / 100.0).clamp(0.0, 1.0);
        let recip = if max_debt_bytes == 0 {
            0.0
        } else {
            (snap.bytes_received as f64 / max_debt_bytes as f64).min(1.0)
        };
        let hours = self.uptime_hours(node_id).unwrap_or(0.0);
        let uptime = (hours / 24.0).clamp(0.0, 1.0);
        // Brand-new / zero-contribution peers get near-zero weight.
        Ok(trust * recip * uptime)
    }

    /// Penalty for overturned flags: −20 trust, throttle.
    pub fn apply_false_flag_penalty(&self, node_id: &str) -> Result<()> {
        self.ensure_peer(node_id)?;
        let conn = self.conn.lock_safe();
        let trust: i64 = conn.query_row(
            "SELECT trust_score FROM peer_ledger WHERE node_id = ?1",
            [node_id],
            |row| row.get(0),
        )?;
        let new_trust = (trust - 20).max(TRUST_MIN);
        conn.execute(
            "UPDATE peer_ledger
             SET trust_score = ?1, throttled = 1, updated_at = datetime('now')
             WHERE node_id = ?2",
            rusqlite::params![new_trust, node_id],
        )?;
        Ok(())
    }

    pub fn bytes_served(&self, node_id: &str) -> Result<u64> {
        Ok(self.peer_snapshot(node_id)?.bytes_served)
    }

    pub fn bytes_received(&self, node_id: &str) -> Result<u64> {
        Ok(self.peer_snapshot(node_id)?.bytes_received)
    }

    pub fn record_served(&self, node_id: &str, bytes: u64) -> Result<()> {
        self.ensure_peer(node_id)?;
        let conn = self.conn.lock_safe();
        conn.execute(
            "UPDATE peer_ledger
             SET bytes_served = bytes_served + ?1,
                 updated_at = datetime('now')
             WHERE node_id = ?2",
            rusqlite::params![bytes as i64, node_id],
        )?;
        Ok(())
    }

    pub fn record_received(&self, node_id: &str, bytes: u64) -> Result<()> {
        self.ensure_peer(node_id)?;
        let conn = self.conn.lock_safe();
        conn.execute(
            "UPDATE peer_ledger
             SET bytes_received = bytes_received + ?1,
                 updated_at = datetime('now')
             WHERE node_id = ?2",
            rusqlite::params![bytes as i64, node_id],
        )?;
        Ok(())
    }

    pub fn record_compute_served(&self, node_id: &str, units: u64) -> Result<()> {
        self.ensure_peer(node_id)?;
        let conn = self.conn.lock_safe();
        conn.execute(
            "UPDATE peer_ledger
             SET compute_served = compute_served + ?1,
                 updated_at = datetime('now')
             WHERE node_id = ?2",
            rusqlite::params![units as i64, node_id],
        )?;
        Ok(())
    }

    pub fn record_compute_received(&self, node_id: &str, units: u64) -> Result<()> {
        self.ensure_peer(node_id)?;
        let conn = self.conn.lock_safe();
        conn.execute(
            "UPDATE peer_ledger
             SET compute_received = compute_received + ?1,
                 updated_at = datetime('now')
             WHERE node_id = ?2",
            rusqlite::params![units as i64, node_id],
        )?;
        Ok(())
    }

    pub fn record_audit_pass(&self, node_id: &str) -> Result<PeerLedgerStatus> {
        self.ensure_peer(node_id)?;
        {
            let conn = self.conn.lock_safe();
            let trust: i64 = conn.query_row(
                "SELECT trust_score FROM peer_ledger WHERE node_id = ?1",
                [node_id],
                |row| row.get(0),
            )?;
            let new_trust = (trust + TRUST_PASS_DELTA).min(TRUST_MAX);
            conn.execute(
                "UPDATE peer_ledger
                 SET audits_passed = audits_passed + 1,
                     audits_contained = 0,
                     trust_score = ?1,
                     throttled = 0,
                     updated_at = datetime('now')
                 WHERE node_id = ?2",
                rusqlite::params![new_trust, node_id],
            )?;
        }
        self.peer_snapshot(node_id)
    }

    pub fn record_audit_mismatch(&self, node_id: &str) -> Result<PeerLedgerStatus> {
        self.ensure_peer(node_id)?;
        {
            let conn = self.conn.lock_safe();
            let trust: i64 = conn.query_row(
                "SELECT trust_score FROM peer_ledger WHERE node_id = ?1",
                [node_id],
                |row| row.get(0),
            )?;
            let new_trust = (trust - TRUST_FAIL_DELTA).max(TRUST_MIN);
            conn.execute(
                "UPDATE peer_ledger
                 SET audits_failed = audits_failed + 1,
                     audits_contained = 0,
                     trust_score = ?1,
                     throttled = 1,
                     updated_at = datetime('now')
                 WHERE node_id = ?2",
                rusqlite::params![new_trust, node_id],
            )?;
        }
        self.peer_snapshot(node_id)
    }

    pub fn record_audit_timeout(&self, node_id: &str) -> Result<PeerLedgerStatus> {
        self.ensure_peer(node_id)?;
        {
            let conn = self.conn.lock_safe();
            conn.execute(
                "UPDATE peer_ledger
                 SET audits_timeout = audits_timeout + 1,
                     updated_at = datetime('now')
                 WHERE node_id = ?1",
                [node_id],
            )?;
        }
        self.peer_snapshot(node_id)
    }

    /// An audit that was inconclusive even after re-verification. Costs nothing until
    /// [`CONTAINMENT_LIMIT`] of them happen in a row, then counts as a failed audit.
    /// Returns the snapshot and whether it escalated to a failure.
    pub fn record_audit_contained(&self, node_id: &str) -> Result<(PeerLedgerStatus, bool)> {
        self.ensure_peer(node_id)?;
        let contained: u64 = {
            let conn = self.conn.lock_safe();
            conn.execute(
                "UPDATE peer_ledger
                 SET audits_contained = audits_contained + 1, updated_at = datetime('now')
                 WHERE node_id = ?1",
                [node_id],
            )?;
            conn.query_row(
                "SELECT audits_contained FROM peer_ledger WHERE node_id = ?1",
                [node_id],
                |row| row.get::<_, i64>(0),
            )? as u64
        };
        if contained >= CONTAINMENT_LIMIT {
            return Ok((self.record_audit_mismatch(node_id)?, true));
        }
        Ok((self.peer_snapshot(node_id)?, false))
    }

    /// Consecutive inconclusive audits since the last conclusive one.
    pub fn contained_count(&self, node_id: &str) -> Result<u64> {
        let conn = self.conn.lock_safe();
        Ok(conn
            .query_row(
                "SELECT audits_contained FROM peer_ledger WHERE node_id = ?1",
                [node_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0) as u64)
    }

    pub fn record_audit_fail(&self, node_id: &str) -> Result<PeerLedgerStatus> {
        self.record_audit_mismatch(node_id)
    }

    /// Remember that `node_id` confirmed it pinned `hash` for us.
    pub fn record_assignment(&self, node_id: &str, hash: &str) -> Result<()> {
        self.conn.lock_safe().execute(
            "INSERT INTO peer_assignments(node_id, hash) VALUES (?1, ?2)
             ON CONFLICT(node_id, hash) DO UPDATE SET assigned_at = datetime('now')",
            rusqlite::params![node_id, hash],
        )?;
        Ok(())
    }

    /// A random blob `node_id` committed to hold, if any.
    pub fn random_assignment(&self, node_id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock_safe();
        let mut stmt = conn.prepare(
            "SELECT hash FROM peer_assignments WHERE node_id = ?1 ORDER BY random() LIMIT 1",
        )?;
        let mut rows = stmt.query([node_id])?;
        Ok(match rows.next()? {
            Some(row) => Some(row.get::<_, String>(0)?),
            None => None,
        })
    }

    /// Peers that hold at least one blob we can audit them on.
    pub fn assigned_peers(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock_safe();
        let mut stmt = conn.prepare("SELECT DISTINCT node_id FROM peer_assignments")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn is_onboarded(&self, node_id: &str) -> Result<bool> {
        Ok(self.peer_snapshot(node_id)?.onboarded)
    }

    pub fn mark_onboarded(&self, node_id: &str) -> Result<()> {
        self.ensure_peer(node_id)?;
        let conn = self.conn.lock_safe();
        conn.execute(
            "UPDATE peer_ledger
             SET onboarded = 1, updated_at = datetime('now')
             WHERE node_id = ?1",
            [node_id],
        )?;
        Ok(())
    }

    /// Cold-start serve cap when work-first is disabled.
    pub const COLD_START_MAX_DEBT: u64 = 65_536;

    /// Return true if this peer may download blobs from us.
    pub fn allow_serve(
        &self,
        node_id: &str,
        max_debt_bytes: u64,
        work_first: bool,
    ) -> Result<bool> {
        self.ensure_peer(node_id)?;
        let mut snap = self.peer_snapshot(node_id)?;
        // Compat: peers that already contributed count as onboarded.
        if snap.bytes_received > 0 && !snap.onboarded {
            self.mark_onboarded(node_id)?;
            snap = self.peer_snapshot(node_id)?;
        }
        // work-first off (swarm bring-up): use full max_debt; soft-clear sticky
        // debt throttles once under the active cap so a prior cold-start trip
        // does not permanently block pin replication.
        let cap = if !work_first {
            max_debt_bytes
        } else if snap.bytes_received == 0 {
            max_debt_bytes.min(Self::COLD_START_MAX_DEBT)
        } else {
            max_debt_bytes
        };
        if snap.throttled {
            if !work_first && snap.deficit <= cap as i64 {
                let conn = self.conn.lock_safe();
                conn.execute(
                    "UPDATE peer_ledger
                     SET throttled = 0, updated_at = datetime('now')
                     WHERE node_id = ?1",
                    [node_id],
                )?;
            } else {
                return Ok(false);
            }
        }
        if work_first && !snap.onboarded {
            return Ok(false);
        }
        let deficit = snap.deficit;
        if deficit > cap as i64 {
            let conn = self.conn.lock_safe();
            conn.execute(
                "UPDATE peer_ledger
                 SET throttled = 1, updated_at = datetime('now')
                 WHERE node_id = ?1",
                [node_id],
            )?;
            return Ok(false);
        }
        Ok(true)
    }

    pub fn is_throttled(&self, node_id: &str) -> Result<bool> {
        Ok(self.peer_snapshot(node_id)?.throttled)
    }

    pub fn peer_snapshot(&self, node_id: &str) -> Result<PeerLedgerStatus> {
        self.ensure_peer(node_id)?;
        let conn = self.conn.lock_safe();
        conn.query_row(
            "SELECT node_id, bytes_served, bytes_received, compute_served, compute_received,
                    audits_passed, audits_failed, audits_timeout, trust_score, throttled, onboarded
             FROM peer_ledger WHERE node_id = ?1",
            [node_id],
            row_to_status,
        )
        .map_err(Into::into)
    }

    pub fn list_peers(&self) -> Result<Vec<PeerLedgerStatus>> {
        let conn = self.conn.lock_safe();
        let mut stmt = conn.prepare(
            "SELECT node_id, bytes_served, bytes_received, compute_served, compute_received,
                    audits_passed, audits_failed, audits_timeout, trust_score, throttled, onboarded
             FROM peer_ledger
             ORDER BY node_id",
        )?;
        let rows = stmt.query_map([], row_to_status)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

fn row_to_status(row: &rusqlite::Row<'_>) -> rusqlite::Result<PeerLedgerStatus> {
    let bytes_served: i64 = row.get(1)?;
    let bytes_received: i64 = row.get(2)?;
    let throttled: i64 = row.get(9)?;
    let onboarded: i64 = row.get(10)?;
    Ok(PeerLedgerStatus {
        node_id: row.get(0)?,
        bytes_served: bytes_served as u64,
        bytes_received: bytes_received as u64,
        compute_served: row.get::<_, i64>(3)? as u64,
        compute_received: row.get::<_, i64>(4)? as u64,
        deficit: bytes_served - bytes_received,
        audits_passed: row.get::<_, i64>(5)? as u64,
        audits_failed: row.get::<_, i64>(6)? as u64,
        audits_timeout: row.get::<_, i64>(7)? as u64,
        trust_score: row.get::<_, i64>(8)? as u64,
        throttled: throttled != 0,
        onboarded: onboarded != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Temp data dir that is removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "graft-ledger-test-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn ledger() -> (ReciprocityLedger, TempDir) {
        let dir = TempDir::new();
        let l = ReciprocityLedger::open(&dir.0).unwrap();
        (l, dir)
    }

    const MAX_DEBT: u64 = 1 << 20;

    #[test]
    fn assignments_are_per_peer_and_idempotent() {
        let (l, _d) = ledger();
        assert_eq!(l.random_assignment("a").unwrap(), None);
        l.record_assignment("a", "h1").unwrap();
        l.record_assignment("a", "h1").unwrap();
        l.record_assignment("b", "h2").unwrap();
        assert_eq!(l.random_assignment("a").unwrap().as_deref(), Some("h1"));
        assert_eq!(l.random_assignment("b").unwrap().as_deref(), Some("h2"));
        let mut peers = l.assigned_peers().unwrap();
        peers.sort();
        assert_eq!(peers, vec!["a", "b"]);
    }

    #[test]
    fn new_peer_starts_at_defaults() {
        let (l, _d) = ledger();
        let s = l.peer_snapshot("peer-a").unwrap();
        assert_eq!(s.bytes_served, 0);
        assert_eq!(s.bytes_received, 0);
        assert_eq!(s.deficit, 0);
        assert_eq!(s.trust_score, TRUST_DEFAULT as u64);
        assert!(!s.throttled);
        assert!(!s.onboarded);
        assert_eq!(l.list_peers().unwrap().len(), 1);
    }

    #[test]
    fn byte_and_compute_accounting_accumulates_per_peer() {
        let (l, _d) = ledger();
        l.record_served("a", 100).unwrap();
        l.record_served("a", 50).unwrap();
        l.record_received("a", 30).unwrap();
        l.record_compute_served("a", 4).unwrap();
        l.record_compute_received("a", 1).unwrap();
        l.record_served("b", 7).unwrap();

        let a = l.peer_snapshot("a").unwrap();
        assert_eq!(a.bytes_served, 150);
        assert_eq!(a.bytes_received, 30);
        assert_eq!(a.deficit, 120);
        assert_eq!(a.compute_served, 4);
        assert_eq!(a.compute_received, 1);
        assert_eq!(l.bytes_served("a").unwrap(), 150);
        assert_eq!(l.bytes_received("a").unwrap(), 30);

        let b = l.peer_snapshot("b").unwrap();
        assert_eq!(b.bytes_served, 7);
        assert_eq!(b.bytes_received, 0);
        assert_eq!(b.deficit, 7);
    }

    #[test]
    fn ledger_persists_across_reopen() {
        let dir = TempDir::new();
        {
            let l = ReciprocityLedger::open(&dir.0).unwrap();
            l.record_served("a", 11).unwrap();
            l.record_audit_pass("a").unwrap();
        }
        let l = ReciprocityLedger::open(&dir.0).unwrap();
        let s = l.peer_snapshot("a").unwrap();
        assert_eq!(s.bytes_served, 11);
        assert_eq!(s.audits_passed, 1);
    }

    #[test]
    fn audit_outcomes_move_trust_and_throttle_state() {
        let (l, _d) = ledger();
        let s = l.record_audit_pass("a").unwrap();
        assert_eq!(s.trust_score, (TRUST_DEFAULT + TRUST_PASS_DELTA) as u64);
        assert_eq!(s.audits_passed, 1);
        assert!(!s.throttled);

        let s = l.record_audit_mismatch("a").unwrap();
        assert_eq!(
            s.trust_score,
            (TRUST_DEFAULT + TRUST_PASS_DELTA - TRUST_FAIL_DELTA) as u64
        );
        assert_eq!(s.audits_failed, 1);
        assert!(s.throttled);

        // A timeout is recorded but is not treated as proof of misbehaviour.
        let before = l.peer_snapshot("a").unwrap();
        let s = l.record_audit_timeout("a").unwrap();
        assert_eq!(s.audits_timeout, 1);
        assert_eq!(s.trust_score, before.trust_score);
        assert_eq!(s.throttled, before.throttled);

        // A later pass restores service and trust.
        let s = l.record_audit_pass("a").unwrap();
        assert!(!s.throttled);
        assert_eq!(s.trust_score, before.trust_score + TRUST_PASS_DELTA as u64);
    }

    #[test]
    fn inconclusive_audits_are_contained_then_escalate() {
        let (l, _d) = ledger();
        for i in 1..CONTAINMENT_LIMIT {
            let (s, escalated) = l.record_audit_contained("a").unwrap();
            assert!(!escalated);
            assert!(!s.throttled);
            assert_eq!(s.trust_score, TRUST_DEFAULT as u64);
            assert_eq!(l.contained_count("a").unwrap(), i);
        }
        // A conclusive pass clears containment.
        l.record_audit_pass("a").unwrap();
        assert_eq!(l.contained_count("a").unwrap(), 0);

        for _ in 1..CONTAINMENT_LIMIT {
            l.record_audit_contained("a").unwrap();
        }
        let (s, escalated) = l.record_audit_contained("a").unwrap();
        assert!(escalated);
        assert!(s.throttled);
        assert_eq!(s.audits_failed, 1);
        assert_eq!(l.contained_count("a").unwrap(), 0);
    }

    #[test]
    fn trust_is_clamped_to_bounds() {
        let (l, _d) = ledger();
        for _ in 0..20 {
            l.record_audit_pass("good").unwrap();
        }
        assert_eq!(
            l.peer_snapshot("good").unwrap().trust_score,
            TRUST_MAX as u64
        );
        for _ in 0..10 {
            l.record_audit_fail("bad").unwrap();
        }
        let bad = l.peer_snapshot("bad").unwrap();
        assert_eq!(bad.trust_score, TRUST_MIN as u64);
        assert_eq!(bad.audits_failed, 10);
        assert!(bad.throttled);
    }

    #[test]
    fn false_flag_penalty_lowers_trust_and_throttles() {
        let (l, _d) = ledger();
        l.apply_false_flag_penalty("a").unwrap();
        let s = l.peer_snapshot("a").unwrap();
        assert_eq!(s.trust_score, (TRUST_DEFAULT - 20) as u64);
        assert!(s.throttled);
    }

    #[test]
    fn work_first_refuses_peers_that_have_not_onboarded() {
        let (l, _d) = ledger();
        assert!(!l.allow_serve("new", MAX_DEBT, true).unwrap());
        l.mark_onboarded("new").unwrap();
        assert!(l.allow_serve("new", MAX_DEBT, true).unwrap());

        // Contributing bytes counts as onboarding (compat path).
        l.record_received("contributor", 1).unwrap();
        assert!(l.allow_serve("contributor", MAX_DEBT, true).unwrap());
        assert!(l.is_onboarded("contributor").unwrap());
    }

    #[test]
    fn cold_start_cap_applies_until_the_peer_has_contributed() {
        let (l, _d) = ledger();
        l.mark_onboarded("a").unwrap();

        // Exactly at the cold-start cap is allowed (the check is `deficit > cap`).
        l.record_served("a", ReciprocityLedger::COLD_START_MAX_DEBT)
            .unwrap();
        assert!(l.allow_serve("a", MAX_DEBT, true).unwrap());

        // One byte over the cap is refused and the peer becomes throttled.
        l.record_served("a", 1).unwrap();
        assert!(!l.allow_serve("a", MAX_DEBT, true).unwrap());
        assert!(l.is_throttled("a").unwrap());
    }

    #[test]
    fn throttle_is_sticky_under_work_first_until_an_audit_passes() {
        let (l, _d) = ledger();
        l.mark_onboarded("a").unwrap();
        l.record_served("a", ReciprocityLedger::COLD_START_MAX_DEBT + 1)
            .unwrap();
        assert!(!l.allow_serve("a", MAX_DEBT, true).unwrap());

        // Paying the debt back is not enough by itself while work-first is on.
        l.record_received("a", ReciprocityLedger::COLD_START_MAX_DEBT + 1)
            .unwrap();
        assert_eq!(l.peer_snapshot("a").unwrap().deficit, 0);
        assert!(!l.allow_serve("a", MAX_DEBT, true).unwrap());

        // A passed audit clears the throttle.
        l.record_audit_pass("a").unwrap();
        assert!(l.allow_serve("a", MAX_DEBT, true).unwrap());
    }

    #[test]
    fn without_work_first_the_full_debt_cap_applies_and_throttle_self_clears() {
        let (l, _d) = ledger();
        // Not onboarded, nothing received: still served when work-first is off.
        assert!(l.allow_serve("a", MAX_DEBT, false).unwrap());

        // Over the cap: refused and throttled.
        l.record_served("a", MAX_DEBT + 1).unwrap();
        assert!(!l.allow_serve("a", MAX_DEBT, false).unwrap());
        assert!(l.is_throttled("a").unwrap());

        // Once the deficit is back under the cap the sticky throttle clears.
        l.record_received("a", 2).unwrap();
        assert!(l.allow_serve("a", MAX_DEBT, false).unwrap());
        assert!(!l.is_throttled("a").unwrap());
    }

    #[test]
    fn flag_weight_is_zero_for_brand_new_peers_and_requires_contribution() {
        let (l, _d) = ledger();
        assert_eq!(l.flag_weight("new", MAX_DEBT).unwrap(), 0.0);
        l.record_received("new", MAX_DEBT).unwrap();
        // Fully contributed but just first seen: uptime factor is still ~0.
        let w = l.flag_weight("new", MAX_DEBT).unwrap();
        assert!((0.0..0.01).contains(&w), "weight {w}");
        // A zero debt ceiling never grants weight.
        assert_eq!(l.flag_weight("new", 0).unwrap(), 0.0);
    }
}
