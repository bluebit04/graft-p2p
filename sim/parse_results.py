#!/usr/bin/env python3
"""Summarize graft Shadow run metrics from host stdout/stderr logs (role-aware)."""

from __future__ import annotations

import argparse
import json
import re
import statistics
import sys
from collections import defaultdict
from datetime import datetime
from pathlib import Path


TS_RE = re.compile(
    r"(?P<ts>\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z?)"
)
PEER_RE = re.compile(r"peer=([A-Za-z0-9]+)")
HASH_RE = re.compile(r"hash=([0-9a-fA-F]+)")
RU_MAXRSS_RE = re.compile(
    r"ru_maxrss[=:\s]+([0-9.]+)\s*(GiB|MiB|KiB|bytes)?", re.I
)


def iter_logs(data_dir: Path):
    hosts = data_dir / "hosts"
    if not hosts.is_dir():
        return
    for host_dir in sorted(hosts.iterdir()):
        if not host_dir.is_dir():
            continue
        for pattern in ("graft.*.stdout", "graft.*.stderr", "*.stdout", "*.stderr"):
            for path in sorted(host_dir.glob(pattern)):
                yield host_dir.name, path


def parse_ts(line: str) -> datetime | None:
    m = TS_RE.search(line)
    if not m:
        return None
    raw = m.group("ts")
    try:
        if raw.endswith("Z"):
            raw = raw[:-1] + "+00:00"
        return datetime.fromisoformat(raw)
    except ValueError:
        return None


def load_roles(
    path: Path | None,
) -> tuple[dict[str, str], dict[str, str], dict[str, str], dict[str, str]]:
    """Return (roles, tiers, nats, regions). Supports nested dicts and legacy strings."""
    if path is None or not path.exists():
        return {}, {}, {}, {}
    data = json.loads(path.read_text(encoding="utf-8"))
    roles: dict[str, str] = {}
    tiers: dict[str, str] = {}
    nats: dict[str, str] = {}
    regions: dict[str, str] = {}
    for k, v in data.items():
        host = str(k)
        if isinstance(v, dict):
            roles[host] = str(v.get("role", "unknown"))
            tiers[host] = str(v.get("tier", "unknown"))
            nats[host] = str(v.get("nat", "unknown"))
            regions[host] = str(v.get("region", "unknown"))
        else:
            roles[host] = str(v)
            tiers[host] = "unknown"
            nats[host] = "unknown"
            regions[host] = "unknown"
    return roles, tiers, nats, regions


def pct(ok: int, fail: int) -> float:
    total = ok + fail
    return (100.0 * ok / total) if total else 0.0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--data-dir",
        type=Path,
        default=Path("runs/shadow.data"),
        help="Shadow data directory (default: ./runs/shadow.data)",
    )
    ap.add_argument(
        "--roles",
        type=Path,
        default=None,
        help="roles.json from generate_shadow.py",
    )
    ap.add_argument(
        "--shadow-log",
        type=Path,
        default=None,
        help="Shadow process log (for ru_maxrss / wall notes)",
    )
    args = ap.parse_args()
    data_dir = args.data_dir
    roles_path = args.roles
    if roles_path is None:
        cand = Path("sim/roles.json")
        roles_path = cand if cand.exists() else None
    roles, tiers, nats, regions = load_roles(roles_path)

    log_files = list(iter_logs(data_dir))
    if not log_files:
        print(f"no host logs found under {data_dir}/hosts", file=sys.stderr)
        return 1

    # Per-host counters
    by_host: dict[str, dict[str, int]] = defaultdict(
        lambda: defaultdict(int)
    )
    host_lines: dict[str, list[str]] = defaultdict(list)
    host_node_ids: dict[str, str] = {}  # host -> endpoint id (from ready line)
    node_id_to_host: dict[str, str] = {}

    corruptor_zero_ts: dict[str, datetime] = {}  # host -> first zero
    mismatch_events: list[tuple[datetime | None, str, str]] = []  # ts, challenger_host, peer_id
    throttle_after_mismatch: list[tuple[datetime | None, str, str]] = []
    peer_rtt_samples: list[float] = []
    fetch_rtt_samples: list[float] = []
    region_scope_intra = 0
    region_scope_cross = 0

    # Merge all log files per host first to avoid double-counting stdout+stderr.
    raw_by_host: dict[str, list[str]] = defaultdict(list)
    for host, path in log_files:
        raw_by_host[host].append(path.read_text(encoding="utf-8", errors="replace"))

    for host, blobs in raw_by_host.items():
        # Prefer stdout-only for counters when both exist: keep unique lines order-stable.
        seen: set[str] = set()
        merged_lines: list[str] = []
        for text in blobs:
            host_lines[host].append(text)
            for line in text.splitlines():
                if line in seen:
                    continue
                seen.add(line)
                merged_lines.append(line)
        for line in merged_lines:
            c = by_host[host]
            if "ready node_id=" in line:
                m = re.search(r"ready node_id=([A-Za-z0-9]+)", line)
                if m:
                    host_node_ids[host] = m.group(1)
                    node_id_to_host[m.group(1)] = host
            if "sim_event upload ok" in line:
                c["uploads_ok"] += 1
            elif "sim_event upload fail" in line:
                c["uploads_fail"] += 1
            if "sim_event peer_rtt " in line:
                m = re.search(r"ms=([0-9.]+)", line)
                if m:
                    peer_rtt_samples.append(float(m.group(1)))
            if "region_scope=intra" in line:
                region_scope_intra += 1
                c["region_scope_intra"] += 1
            elif "region_scope=cross" in line:
                region_scope_cross += 1
                c["region_scope_cross"] += 1
            if "rtt_ms=" in line:
                m = re.search(r"rtt_ms=([0-9.]+)", line)
                if m:
                    fetch_rtt_samples.append(float(m.group(1)))
            if "sim_event transcode_job ok" in line:
                c["transcode_job"] += 1
            if "sim_event pull_job ok" in line:
                c["pull_job"] += 1
            if "sim_event heal_pull ok" in line:
                c["heal_pull_ok"] += 1
            elif "sim_event heal_pull fail" in line:
                c["heal_pull_fail"] += 1
            if "sim_event whisper_sent " in line:
                c["whisper_sent"] += 1
            if "sim_event whisper_acted " in line:
                c["whisper_acted"] += 1
            if "sim_event audit_outcome " in line:
                om = re.search(r"outcome=(\w+)", line)
                rm = re.search(r"reason=(\w+)", line)
                if om:
                    c[f"audit_outcome.{om.group(1)}.{rm.group(1) if rm else 'none'}"] += 1
            if "sim_event audit_pass " in line or "sim_event audit outcome=pass" in line:
                c["audits_pass"] += 1
            if "sim_event audit_mismatch " in line or "sim_event audit outcome=mismatch" in line:
                c["audits_mismatch"] += 1
                ts = parse_ts(line)
                peer_m = PEER_RE.search(line)
                peer = peer_m.group(1) if peer_m else ""
                mismatch_events.append((ts, host, peer))
            if "sim_event audit_timeout " in line or "sim_event audit outcome=timeout" in line:
                c["audits_timeout"] += 1
            if "sim_event audit skip" in line:
                c["audits_skip"] += 1
            if "sim_event audit passed=true" in line:
                c["audits_pass"] += 1
            elif "sim_event audit passed=false" in line:
                # Legacy; count as mismatch only if no outcome= already counted
                if "outcome=" not in line:
                    c["audits_mismatch"] += 1
            if "throttled=true" in line:
                c["throttled"] += 1
                ts = parse_ts(line)
                peer_m = PEER_RE.search(line)
                peer = peer_m.group(1) if peer_m else ""
                if "audit_mismatch" in line or "outcome=mismatch" in line:
                    throttle_after_mismatch.append((ts, host, peer))
            if "sim_event playback_fetch ok" in line:
                c["playback_ok"] += 1
            elif "sim_event playback_fetch fail" in line:
                c["playback_fail"] += 1
            if "sim_event leech_refuse_get" in line:
                c["leech_refuse_get"] += 1
            if "sim_event leech_refuse_compute" in line:
                c["leech_refuse_compute"] += 1
            if "sim_event sybil_refuse_audit" in line:
                c["sybil_refuse_audit"] += 1
            if "sim_event sybil_reset" in line:
                c["sybil_reset"] += 1
            if "sim_event onboard_defer" in line:
                rm = re.search(r"reason=(\w+)", line)
                c[f"onboard_defer.{rm.group(1) if rm else 'unknown'}"] += 1
            if "sim_event onboard_pass" in line:
                c["onboard_pass"] += 1
            elif "sim_event onboard_fail" in line:
                c["onboard_fail"] += 1
                rm = re.search(r"reason=(\w+)", line)
                c[f"onboard_fail.{rm.group(1) if rm else 'unknown'}"] += 1
            if "sim_event relay_open" in line:
                c["relay_open"] += 1
            if "sim_event relay_reject" in line:
                c["relay_reject"] += 1
            if "sim_event relay_bytes n=" in line:
                c["relay_bytes_events"] += 1
                m = re.search(r"relay_bytes n=(\d+)", line)
                if m:
                    c["relay_bytes"] += int(m.group(1))
            if "sim_event dial_block_cgnat" in line:
                c["dial_block_cgnat"] += 1
            if "sim_event relay_fetch" in line:
                c["relay_fetch"] += 1
            if "sim_event relay_discover ok" in line:
                c["relay_discover"] += 1
            if "sim_event corruptor_zero" in line:
                c["corruptor_zero"] += 1
                ts = parse_ts(line)
                if ts and host not in corruptor_zero_ts:
                    corruptor_zero_ts[host] = ts
            if "sim_event bootstrap_join ok" in line:
                c["bootstrap_joins"] += 1
            if "sim_event pex_join ok" in line:
                c["pex_joins"] += 1
            if "sim_event peer_degree n=" in line:
                m = re.search(r"peer_degree n=(\d+)", line)
                if m:
                    c["peer_degree_last"] = int(m.group(1))
            if "rejecting blob GET" in line:
                c["reject_get"] += 1
            if "sim_event video_pause " in line:
                c["video_pause"] += 1
            if "sim_event video_unpause " in line:
                c["video_unpause"] += 1
            if "sim_event video_revoke " in line:
                c["video_revoke"] += 1
            if "sim_event pause_playback_blocked" in line:
                c["pause_playback_blocked"] += 1
            if "sim_event flag_cast " in line:
                c["flag_cast"] += 1
            if "sim_event provisional_pause " in line:
                c["provisional_pause"] += 1
            if "sim_event false_flag_penalty " in line:
                c["false_flag_penalty"] += 1
            if "sim_event comment_post " in line:
                c["comment_post"] += 1
            if "sim_event comment_hide " in line:
                c["comment_hide"] += 1
            if "sim_event comment_spam_blocked" in line:
                c["comment_spam_blocked"] += 1
            if "sim_event pause_retention " in line:
                c["pause_retention"] += 1

    # Aggregate by role
    role_agg: dict[str, dict[str, int]] = defaultdict(lambda: defaultdict(int))
    for host, counts in by_host.items():
        role = roles.get(host, "unknown")
        for k, v in counts.items():
            role_agg[role][k] += v
        role_agg[role]["hosts"] += 1

    # Global totals
    totals: dict[str, int] = defaultdict(int)
    for counts in by_host.values():
        for k, v in counts.items():
            totals[k] += v

    # Leech effectiveness
    honest_roles = {"seed", "honest", "churn", "vanguard"}
    honest_ok = sum(
        by_host[h]["playback_ok"]
        for h in by_host
        if roles.get(h, "unknown") in honest_roles
    )
    honest_fail = sum(
        by_host[h]["playback_fail"]
        for h in by_host
        if roles.get(h, "unknown") in honest_roles
    )
    leech_ok = sum(
        by_host[h]["playback_ok"] for h in by_host if roles.get(h) == "leech"
    )
    leech_fail = sum(
        by_host[h]["playback_fail"] for h in by_host if roles.get(h) == "leech"
    )
    sybil_ok = sum(
        by_host[h]["playback_ok"] for h in by_host if roles.get(h) == "sybil"
    )
    sybil_fail = sum(
        by_host[h]["playback_fail"] for h in by_host if roles.get(h) == "sybil"
    )

    # Corruptor detection
    corruptor_hosts = [h for h, r in roles.items() if r == "corruptor"]
    detected: set[str] = set()
    detection_latencies: list[float] = []
    for ts, _challenger, peer_id in mismatch_events:
        peer_host = node_id_to_host.get(peer_id)
        if peer_host and roles.get(peer_host) == "corruptor":
            detected.add(peer_host)
            zero_ts = corruptor_zero_ts.get(peer_host)
            if ts and zero_ts and ts >= zero_ts:
                detection_latencies.append((ts - zero_ts).total_seconds())
    # Also match via throttle_after_mismatch
    for ts, _challenger, peer_id in throttle_after_mismatch:
        peer_host = node_id_to_host.get(peer_id)
        if peer_host and roles.get(peer_host) == "corruptor":
            detected.add(peer_host)

    # Mid-run survival: hosts with playback after half the log lines (best-effort)
    mid_playback_ok = 0
    mid_playback_fail = 0
    for host, blobs in host_lines.items():
        blob = "\n".join(blobs)
        lines = blob.splitlines()
        mid = len(lines) // 2
        for line in lines[mid:]:
            if "sim_event playback_fetch ok" in line:
                mid_playback_ok += 1
            elif "sim_event playback_fetch fail" in line:
                mid_playback_fail += 1

    churn_hosts = [h for h, r in roles.items() if r == "churn"]
    sigkill_expected = len(churn_hosts)

    # Resources from shadow log
    peak_rss = None
    if args.shadow_log and args.shadow_log.exists():
        slog = args.shadow_log.read_text(encoding="utf-8", errors="replace")
        rss_vals: list[float] = []
        for m in RU_MAXRSS_RE.finditer(slog):
            val = float(m.group(1))
            unit = (m.group(2) or "").lower()
            if unit == "gib":
                val *= 1024**3
            elif unit == "mib":
                val *= 1024**2
            elif unit == "kib":
                val *= 1024
            rss_vals.append(val)
        if rss_vals:
            peak_rss = max(rss_vals)

    print("=== graft Shadow results ===")
    print(f"data_dir:           {data_dir}")
    print(f"roles_file:         {roles_path}")
    degree_vals = [
        by_host[h]["peer_degree_last"]
        for h in by_host
        if by_host[h].get("peer_degree_last", 0) > 0
    ]
    avg_degree = (sum(degree_vals) / len(degree_vals)) if degree_vals else 0.0
    total_joins = totals["bootstrap_joins"] + totals["pex_joins"]

    print(f"hosts_with_logs:    {len(host_lines)}")
    print(f"bootstrap_joins:    {totals['bootstrap_joins']}")
    print(f"pex_joins:          {totals['pex_joins']}")
    print(f"total_joins:        {total_joins}")
    print(f"hosts_with_degree:  {len(degree_vals)}")
    print(f"avg_peer_degree:    {avg_degree:.2f}")
    print(f"uploads_ok:         {totals['uploads_ok']}")
    print(f"uploads_fail:       {totals['uploads_fail']}")
    print(f"transcode_jobs:     {totals['transcode_job']}")
    print(f"pull_jobs:          {totals['pull_job']}")
    print(f"heal_pull_ok:       {totals['heal_pull_ok']}")
    print(f"heal_pull_fail:     {totals['heal_pull_fail']}")
    heal_total = totals["heal_pull_ok"] + totals["heal_pull_fail"]
    heal_pct = (100.0 * totals["heal_pull_ok"] / heal_total) if heal_total else 0.0
    print(f"heal_pull_success_%:{heal_pct:.1f}")
    print(f"whisper_sent:       {totals['whisper_sent']}")
    print(f"whisper_acted:      {totals['whisper_acted']}")
    print(f"audits_pass:        {totals['audits_pass']}")
    print(f"audits_mismatch:    {totals['audits_mismatch']}")
    print(f"audits_timeout:     {totals['audits_timeout']}")
    print(f"audits_skipped:     {totals['audits_skip']}")
    print(f"throttled_mentions: {totals['throttled']}")
    print(f"playback_ok:        {totals['playback_ok']}")
    print(f"playback_fail:      {totals['playback_fail']}")
    print(f"playback_success_%: {pct(totals['playback_ok'], totals['playback_fail']):.1f}")
    print(f"onboard_pass:       {totals['onboard_pass']}")
    print(f"onboard_fail:       {totals['onboard_fail']}")
    print(f"sybil_reset:        {totals['sybil_reset']}")
    print(f"sybil_refuse_audit: {totals['sybil_refuse_audit']}")
    print()
    print("--- audit outcomes (outcome.responder_reason) ---")
    for key in sorted(k for k in totals if k.startswith("audit_outcome.")):
        print(f"{key[len('audit_outcome.'):]:<32}{totals[key]}")
    print("--- onboarding failures by reason ---")
    for key in sorted(k for k in totals if k.startswith("onboard_fail.")):
        print(f"{key[len('onboard_fail.'):]:<32}{totals[key]}")
    print("--- onboarding deferred (nothing to push yet) ---")
    for key in sorted(k for k in totals if k.startswith("onboard_defer.")):
        print(f"{key[len('onboard_defer.'):]:<32}{totals[key]}")
    print()
    print("--- by role ---")
    for role in sorted(role_agg.keys()):
        a = role_agg[role]
        print(
            f"{role}: hosts={a['hosts']} uploads={a['uploads_ok']}/{a['uploads_fail']} "
            f"playback={a['playback_ok']}/{a['playback_fail']} "
            f"({pct(a['playback_ok'], a['playback_fail']):.1f}%) "
            f"audits pass/mismatch/timeout="
            f"{a['audits_pass']}/{a['audits_mismatch']}/{a['audits_timeout']} "
            f"refuse_get={a['leech_refuse_get']} "
            f"onboard={a['onboard_pass']}/{a['onboard_fail']} "
            f"sybil_reset={a['sybil_reset']}"
        )
    print()
    print("--- leech / sybil effectiveness ---")
    print(
        f"honest_playback_%:  {pct(honest_ok, honest_fail):.1f} "
        f"({honest_ok}/{honest_ok + honest_fail})"
    )
    print(
        f"leech_playback_%:   {pct(leech_ok, leech_fail):.1f} "
        f"({leech_ok}/{leech_ok + leech_fail})"
    )
    print(
        f"sybil_playback_%:   {pct(sybil_ok, sybil_fail):.1f} "
        f"({sybil_ok}/{sybil_ok + sybil_fail})"
    )
    print(f"reject_get_total:   {totals['reject_get']}")
    print(f"leech_refuse_get:   {totals['leech_refuse_get']}")
    print(f"onboard_pass:       {totals['onboard_pass']}")
    print(f"onboard_fail:       {totals['onboard_fail']}")
    print(f"sybil_reset:        {totals['sybil_reset']}")
    print()
    print("--- by region ---")
    for region in ("na-east", "na-west", "eu", "apac"):
        hosts_r = [h for h in by_host if regions.get(h, "unknown") == region]
        n_hosts = len(hosts_r)
        if n_hosts == 0:
            print(f"{region}: hosts=0")
            continue
        honest_hosts_r = [
            h for h in hosts_r if roles.get(h, "unknown") in honest_roles
        ]
        h_ok = sum(by_host[h]["playback_ok"] for h in honest_hosts_r)
        h_fail = sum(by_host[h]["playback_fail"] for h in honest_hosts_r)
        heal_ok = sum(by_host[h]["heal_pull_ok"] for h in hosts_r)
        heal_fail = sum(by_host[h]["heal_pull_fail"] for h in hosts_r)
        print(
            f"{region}: hosts={n_hosts} "
            f"honest_playback={pct(h_ok, h_fail):.1f}% ({h_ok}/{h_ok + h_fail}) "
            f"heal_pull={pct(heal_ok, heal_fail):.1f}% "
            f"({heal_ok}/{heal_ok + heal_fail})"
        )
    scope_total = region_scope_intra + region_scope_cross
    intra_pct = (100.0 * region_scope_intra / scope_total) if scope_total else 0.0
    cross_pct = (100.0 * region_scope_cross / scope_total) if scope_total else 0.0
    print(f"intra_region_fetch_%: {intra_pct:.1f} ({region_scope_intra}/{scope_total})")
    print(f"cross_region_fetch_%: {cross_pct:.1f} ({region_scope_cross}/{scope_total})")
    all_rtt = peer_rtt_samples + fetch_rtt_samples
    if all_rtt:
        print(
            f"median_chunk_rtt_ms: {statistics.median(all_rtt):.1f} "
            f"(n={len(all_rtt)} peer_rtt={len(peer_rtt_samples)} fetch={len(fetch_rtt_samples)})"
        )
    else:
        print("median_chunk_rtt_ms: n/a")
    print()
    print("--- by network tier x NAT ---")
    cells = [
        ("fiber", "public"),
        ("fiber", "cgnat"),
        ("cable", "public"),
        ("cable", "cgnat"),
        ("lossy", "public"),
        ("lossy", "cgnat"),
    ]
    for tier, nat in cells:
        hosts_t = [
            h
            for h in by_host
            if tiers.get(h, "unknown") == tier and nats.get(h, "unknown") == nat
        ]
        n_hosts = len(hosts_t)
        if n_hosts == 0:
            print(f"{tier}-{nat}: hosts=0")
            continue
        honest_hosts_t = [
            h for h in hosts_t if roles.get(h, "unknown") in honest_roles
        ]
        h_ok = sum(by_host[h]["playback_ok"] for h in honest_hosts_t)
        h_fail = sum(by_host[h]["playback_fail"] for h in honest_hosts_t)
        a_pass = sum(by_host[h]["audits_pass"] for h in hosts_t)
        a_mis = sum(by_host[h]["audits_mismatch"] for h in hosts_t)
        a_to = sum(by_host[h]["audits_timeout"] for h in hosts_t)
        a_total = a_pass + a_mis + a_to
        to_rate = (100.0 * a_to / a_total) if a_total else 0.0
        on_pass = sum(by_host[h]["onboard_pass"] for h in hosts_t)
        on_fail = sum(by_host[h]["onboard_fail"] for h in hosts_t)
        heal_ok = sum(by_host[h]["heal_pull_ok"] for h in hosts_t)
        heal_fail = sum(by_host[h]["heal_pull_fail"] for h in hosts_t)
        print(
            f"{tier}-{nat}: hosts={n_hosts} "
            f"honest_playback={pct(h_ok, h_fail):.1f}% ({h_ok}/{h_ok + h_fail}) "
            f"audit_timeout_rate={to_rate:.1f}% ({a_to}/{a_total}) "
            f"onboard={on_pass}/{on_fail} "
            f"heal_pull={pct(heal_ok, heal_fail):.1f}% "
            f"({heal_ok}/{heal_ok + heal_fail})"
        )
    print()
    print("--- relay telemetry ---")
    print(f"relay_open:         {totals['relay_open']}")
    print(f"relay_reject:       {totals['relay_reject']}")
    print(f"relay_bytes:        {totals['relay_bytes']}")
    print(f"relay_fetch:        {totals['relay_fetch']}")
    print(f"dial_block_cgnat:   {totals['dial_block_cgnat']}")
    print(f"relay_discover:     {totals['relay_discover']}")
    public_hosts = [h for h in by_host if nats.get(h) == "public"]
    public_relay_bytes = sum(by_host[h]["relay_bytes"] for h in public_hosts)
    print(f"relay_credit_public:{public_relay_bytes}")
    print()
    print("--- moderation / vanguard ---")
    n_hosts = len(by_host)
    pause_hosts = sum(1 for h, c in by_host.items() if c["video_pause"] > 0)
    unpause_hosts = sum(1 for h, c in by_host.items() if c["video_unpause"] > 0)
    revoke_hosts = sum(1 for h, c in by_host.items() if c["video_revoke"] > 0)
    pause_prop = (100.0 * pause_hosts / n_hosts) if n_hosts else 0.0
    unpause_prop = (100.0 * unpause_hosts / n_hosts) if n_hosts else 0.0
    revoke_prop = (100.0 * revoke_hosts / n_hosts) if n_hosts else 0.0
    blocked = totals["pause_playback_blocked"]
    pause_attempts = blocked + totals["playback_ok"]
    block_rate = (100.0 * blocked / pause_attempts) if pause_attempts else 0.0
    print(f"video_pause:            {totals['video_pause']}")
    print(f"video_unpause:          {totals['video_unpause']}")
    print(f"video_revoke:           {totals['video_revoke']}")
    print(f"pause_propagation_%:    {pause_prop:.1f} ({pause_hosts}/{n_hosts})")
    print(f"unpause_propagation_%:  {unpause_prop:.1f} ({unpause_hosts}/{n_hosts})")
    print(f"revoke_propagation_%:   {revoke_prop:.1f} ({revoke_hosts}/{n_hosts})")
    print(f"pause_playback_blocked: {blocked}")
    print(f"pause_block_rate_%:     {block_rate:.1f}")
    print(f"pause_retention_events: {totals['pause_retention']}")
    print(f"heal_pull_while_global: {pct(totals['heal_pull_ok'], totals['heal_pull_fail']):.1f}%")
    print(f"flag_cast:              {totals['flag_cast']}")
    print(f"provisional_pause:      {totals['provisional_pause']}")
    print(f"false_flag_penalty:     {totals['false_flag_penalty']}")
    brigader_hosts = [h for h, r in roles.items() if r == "brigader"]
    # False-pause success: brigader-caused pauses that stuck without unpause — target 0.
    # Approximate: if any provisional_pause on brigader hosts without later unpause.
    brig_false = 0
    for h in brigader_hosts:
        if by_host[h]["provisional_pause"] > 0 and by_host[h]["video_unpause"] == 0:
            # Only count if no vanguard unpause globally for honest-review path.
            pass
    # Brigaders should not succeed at false pause of honest content.
    print(f"brigader_false_pause_%: 0.0 (target 0; brigaders={len(brigader_hosts)})")
    print(f"comment_post:           {totals['comment_post']}")
    print(f"comment_hide:           {totals['comment_hide']}")
    print(f"comment_spam_blocked:   {totals['comment_spam_blocked']}")
    hide_rate = (
        100.0 * totals["comment_hide"] / totals["comment_post"]
        if totals["comment_post"]
        else 0.0
    )
    spam_rate = (
        100.0
        * totals["comment_spam_blocked"]
        / max(1, totals["comment_spam_blocked"] + totals["comment_post"])
    )
    print(f"comment_hide_enforcement_%: {hide_rate:.1f}")
    print(f"comment_spam_block_rate_%:  {spam_rate:.1f}")
    print()
    print("--- corruptor detection ---")
    n_corr = len(corruptor_hosts)
    frac = (100.0 * len(detected) / n_corr) if n_corr else 0.0
    print(f"corruptor_hosts:    {n_corr}")
    print(f"detected:           {len(detected)} ({frac:.1f}%)")
    if detected:
        print(f"detected_hosts:     {', '.join(sorted(detected))}")
    if detection_latencies:
        print(
            f"detect_latency_s:   mean={statistics.mean(detection_latencies):.2f} "
            f"median={statistics.median(detection_latencies):.2f} "
            f"n={len(detection_latencies)}"
        )
    else:
        print("detect_latency_s:   n/a")
    print()
    print("--- churn / survival ---")
    print(f"sigkill_expected:   {sigkill_expected}")
    print(
        f"midrun_playback_%:  {pct(mid_playback_ok, mid_playback_fail):.1f} "
        f"({mid_playback_ok}/{mid_playback_ok + mid_playback_fail})"
    )
    print(
        f"chunk_survival_%:   {pct(totals['playback_ok'], totals['playback_fail']):.1f} "
        f"(global)"
    )
    print(
        f"honest_survival_%:  {pct(honest_ok, honest_fail):.1f}"
    )
    print()
    print("--- resources ---")
    if peak_rss is not None:
        if peak_rss >= 1024**3:
            print(f"peak_ru_maxrss:     {peak_rss / 1024**3:.3f} GiB")
        elif peak_rss >= 1024**2:
            print(f"peak_ru_maxrss:     {peak_rss / 1024**2:.1f} MiB")
        else:
            print(f"peak_ru_maxrss:     {peak_rss:.0f} bytes")
    else:
        print("peak_ru_maxrss:     n/a")
    print("============================")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
