//! BarterCast-style subjective reputation.
//!
//! Each node keeps a local view of directed "gave bytes to" edges (from its own
//! ledger and from gossiped peer reports). Reputation of peer `j` is
//!
//! ```text
//! arctan(maxflow(j → self) − maxflow(self → j)) / (π/2)
//! ```
//!
//! mapped into `[0, 100]` for use alongside the existing trust score. This is
//! not sybil-proof (see SybilRes / accounting-mechanism impossibility results);
//! it raises the cost of a cold-start leech by requiring flow through
//! intermediate honest peers.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use serde::{Deserialize, Serialize};

/// Cap on how many peer reports we keep and gossip (top uploaders + recent).
pub const MAX_REPORTS: usize = 32;
/// Cap on edges considered when computing max-flow (keeps it cheap).
pub const MAX_FLOW_NODES: usize = 64;

/// One directed observation: `from` gave `bytes` to `to`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FlowReport {
    pub from: [u8; 32],
    pub to: [u8; 32],
    pub bytes: u64,
    /// Reporter's wall-clock ms; used only for freshness / replacement.
    pub ts_ms: u64,
}

/// Subjective graph held by one node.
#[derive(Debug, Default, Clone)]
pub struct ReputationView {
    /// Directed capacity: (from, to) → bytes given.
    edges: BTreeMap<([u8; 32], [u8; 32]), u64>,
    /// Newest report timestamp per edge (so gossip can replace stale ones).
    edge_ts: BTreeMap<([u8; 32], [u8; 32]), u64>,
}

impl ReputationView {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record (or reinforce) a directed edge.
    pub fn observe(&mut self, from: [u8; 32], to: [u8; 32], bytes: u64, ts_ms: u64) {
        if from == to || bytes == 0 {
            return;
        }
        let key = (from, to);
        let prev_ts = self.edge_ts.get(&key).copied().unwrap_or(0);
        if ts_ms < prev_ts {
            return;
        }
        // Take the max observed capacity for an edge: under-reports shouldn't erase
        // a stronger local observation, and gossip carries the reporter's view.
        let entry = self.edges.entry(key).or_insert(0);
        *entry = (*entry).max(bytes);
        self.edge_ts.insert(key, ts_ms);
    }

    pub fn ingest_report(&mut self, r: &FlowReport) {
        self.observe(r.from, r.to, r.bytes, r.ts_ms);
    }

    pub fn ingest_reports(&mut self, reports: &[FlowReport]) {
        for r in reports {
            self.ingest_report(r);
        }
    }

    /// Snapshot of our strongest outbound edges (for gossip). Prefer edges
    /// involving `self_id`, then the highest capacities.
    pub fn gossip_payload(&self, self_id: &[u8; 32], limit: usize) -> Vec<FlowReport> {
        let mut rows: Vec<_> = self
            .edges
            .iter()
            .map(|(&(from, to), &bytes)| {
                let ts = self.edge_ts.get(&(from, to)).copied().unwrap_or(0);
                let local = from == *self_id || to == *self_id;
                (
                    local,
                    bytes,
                    FlowReport {
                        from,
                        to,
                        bytes,
                        ts_ms: ts,
                    },
                )
            })
            .collect();
        rows.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then(b.1.cmp(&a.1))
                .then(b.2.ts_ms.cmp(&a.2.ts_ms))
        });
        rows.into_iter().take(limit).map(|(_, _, r)| r).collect()
    }

    /// BarterCast score of `peer` relative to `self_id`, in `[-1.0, 1.0]`.
    pub fn score(&self, self_id: &[u8; 32], peer: &[u8; 32]) -> f64 {
        if self_id == peer {
            return 1.0;
        }
        let toward_us = max_flow(self, peer, self_id);
        let toward_them = max_flow(self, self_id, peer);
        let delta = toward_us as f64 - toward_them as f64;
        (delta.atan() / (std::f64::consts::PI / 2.0)).clamp(-1.0, 1.0)
    }

    /// Map [`score`] into the ledger's 0..=100 trust units.
    pub fn trust_units(&self, self_id: &[u8; 32], peer: &[u8; 32]) -> u64 {
        let s = self.score(self_id, peer);
        (((s + 1.0) / 2.0) * 100.0).round().clamp(0.0, 100.0) as u64
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }
}

/// Edmonds–Karp max-flow on the subjective graph, truncated to [`MAX_FLOW_NODES`].
fn max_flow(view: &ReputationView, source: &[u8; 32], sink: &[u8; 32]) -> u64 {
    if source == sink {
        return u64::MAX / 4;
    }

    // Collect the node set, preferring nodes on edges incident to source or sink.
    let mut nodes: BTreeSet<[u8; 32]> = BTreeSet::new();
    nodes.insert(*source);
    nodes.insert(*sink);
    for &(a, b) in view.edges.keys() {
        if a == *source || a == *sink || b == *source || b == *sink {
            nodes.insert(a);
            nodes.insert(b);
        }
    }
    for &(a, b) in view.edges.keys() {
        if nodes.len() >= MAX_FLOW_NODES {
            break;
        }
        nodes.insert(a);
        nodes.insert(b);
    }
    let index: HashMap<[u8; 32], usize> = nodes
        .iter()
        .copied()
        .enumerate()
        .map(|(i, n)| (n, i))
        .collect();
    let n = index.len();
    let Some(&s) = index.get(source) else {
        return 0;
    };
    let Some(&t) = index.get(sink) else {
        return 0;
    };

    let mut cap = vec![vec![0u64; n]; n];
    for (&(a, b), &w) in &view.edges {
        let (Some(&i), Some(&j)) = (index.get(&a), index.get(&b)) else {
            continue;
        };
        cap[i][j] = cap[i][j].saturating_add(w);
    }

    let mut flow = 0u64;
    loop {
        let mut parent = vec![None; n];
        let mut q = VecDeque::new();
        q.push_back(s);
        parent[s] = Some(s);
        while let Some(u) = q.pop_front() {
            if u == t {
                break;
            }
            for v in 0..n {
                if parent[v].is_none() && cap[u][v] > 0 {
                    parent[v] = Some(u);
                    q.push_back(v);
                }
            }
        }
        if parent[t].is_none() {
            break;
        }
        let mut add = u64::MAX;
        let mut v = t;
        while v != s {
            let u = parent[v].unwrap();
            add = add.min(cap[u][v]);
            v = u;
        }
        if add == 0 || add == u64::MAX {
            break;
        }
        let mut v = t;
        while v != s {
            let u = parent[v].unwrap();
            cap[u][v] -= add;
            cap[v][u] = cap[v][u].saturating_add(add);
            v = u;
        }
        flow = flow.saturating_add(add);
        // Bound iterations so a dense graph can't stall a tick.
        if flow > (1u64 << 40) {
            break;
        }
    }
    flow
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> [u8; 32] {
        let mut a = [0u8; 32];
        a[0] = n;
        a
    }

    #[test]
    fn direct_uploader_scores_high() {
        let me = id(1);
        let peer = id(2);
        let mut v = ReputationView::new();
        v.observe(peer, me, 10_000, 1);
        assert!(v.score(&me, &peer) > 0.9);
        assert!(v.trust_units(&me, &peer) >= 90);
    }

    #[test]
    fn leech_scores_low() {
        let me = id(1);
        let peer = id(2);
        let mut v = ReputationView::new();
        v.observe(me, peer, 10_000, 1);
        assert!(v.score(&me, &peer) < -0.9);
        assert!(v.trust_units(&me, &peer) <= 10);
    }

    #[test]
    fn transitive_flow_through_middleman() {
        let me = id(1);
        let mid = id(2);
        let peer = id(3);
        let mut v = ReputationView::new();
        // peer → mid → me
        v.observe(peer, mid, 5_000, 1);
        v.observe(mid, me, 5_000, 1);
        let s = v.score(&me, &peer);
        assert!(
            s > 0.5,
            "transitive contributor should be positive, got {s}"
        );
    }

    #[test]
    fn sybil_island_without_bridge_is_worthless() {
        let me = id(1);
        let honest = id(2);
        let sybil_a = id(10);
        let sybil_b = id(11);
        let mut v = ReputationView::new();
        v.observe(honest, me, 1_000, 1);
        // Sybils praise each other heavily but have no path into me.
        v.observe(sybil_a, sybil_b, 1_000_000, 1);
        v.observe(sybil_b, sybil_a, 1_000_000, 1);
        assert_eq!(v.score(&me, &sybil_a), 0.0);
        assert!(v.score(&me, &honest) > 0.5);
    }

    #[test]
    fn gossip_prefers_local_edges() {
        let me = id(1);
        let mut v = ReputationView::new();
        v.observe(me, id(2), 100, 1);
        v.observe(id(8), id(9), 999_999, 1);
        let g = v.gossip_payload(&me, 1);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].from, me);
    }
}
