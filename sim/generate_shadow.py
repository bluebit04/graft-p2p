#!/usr/bin/env python3
"""Generate a Shadow 3.x topology for graft (heterogeneous peers + adversarial roles)."""

from __future__ import annotations

import argparse
import json
import random
import subprocess
import sys
from pathlib import Path


# Access-link tiers for --heterogeneous (default).
# Fiber up/down are randomized per-host in [1000, 2500] Mbit at assign time.
TIERS: dict[str, dict[str, float | str]] = {
    "fiber": {
        "down": "1000 Mbit",
        "up": "1000 Mbit",
        "latency_ms": 10,
        "packet_loss": 0.0,
    },
    "cable": {
        "down": "200 Mbit",
        "up": "15 Mbit",
        "latency_ms": 35,
        "packet_loss": 0.002,
    },
    "lossy": {
        "down": "30 Mbit",
        "up": "5 Mbit",
        "latency_ms": 120,
        "packet_loss": 0.03,
    },
}

RELAY_EXTRA_LATENCY_MS = 50

REGIONS = ["na-east", "na-west", "eu", "apac"]
REGION_WEIGHTS = [0.40, 0.20, 0.25, 0.15]
RELAY_REGION = "na-east"

# Symmetric inter-region backbone overlays (ms), added on top of max(tier_lat).
# na-west↔eu locked to na-east↔eu + 8 = 48.
INTER_REGION_MS: dict[tuple[str, str], int] = {
    ("na-east", "na-east"): 2,
    ("na-west", "na-west"): 2,
    ("eu", "eu"): 2,
    ("apac", "apac"): 2,
    ("na-east", "na-west"): 32,
    ("na-west", "na-east"): 32,
    ("na-east", "eu"): 40,
    ("eu", "na-east"): 40,
    ("na-west", "eu"): 48,
    ("eu", "na-west"): 48,
    ("na-west", "apac"): 55,
    ("apac", "na-west"): 55,
    ("eu", "apac"): 85,
    ("apac", "eu"): 85,
    ("na-east", "apac"): 95,
    ("apac", "na-east"): 95,
}


def backbone_ms(ra: str, rb: str) -> int:
    return INTER_REGION_MS.get((ra, rb), INTER_REGION_MS.get((rb, ra), 40))


def parse_duration_secs(s: str) -> float:
    s = s.strip().lower()
    if s.endswith("ms"):
        return float(s[:-2]) / 1000.0
    if s.endswith("s"):
        return float(s[:-1])
    if s.endswith("m"):
        return float(s[:-1]) * 60.0
    if s.endswith("min"):
        return float(s[:-3]) * 60.0
    return float(s)


def format_secs(secs: float) -> str:
    """Shadow accepts integer seconds or millisecond strings; avoid float '3.5s'."""
    ms = int(round(secs * 1000))
    if ms % 1000 == 0:
        return f"{ms // 1000}s"
    return f"{ms} ms"


def host_ip(index: int) -> str:
    """Pack host index into 11.0.{octet3}.{octet4}, skipping .0 and .255."""
    n = index  # 0-based
    octet3 = n // 254
    octet4 = (n % 254) + 1
    return f"11.0.{octet3}.{octet4}"


def ensure_fixture(repo: Path) -> Path:
    fixtures = repo / "sim" / "fixtures"
    fixtures.mkdir(parents=True, exist_ok=True)
    mp4 = fixtures / "test.mp4"
    if mp4.exists() and mp4.stat().st_size > 0:
        return mp4
    cmd = [
        "ffmpeg",
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=320x240:rate=30",
        "-f",
        "lavfi",
        "-i",
        "sine=f=440:r=44100",
        "-t",
        "6",
        "-c:v",
        "mpeg4",
        "-q:v",
        "5",
        "-c:a",
        "aac",
        "-ac",
        "2",
        "-shortest",
        "-force_key_frames",
        "expr:gte(t,n_forced*2)",
        str(mp4),
    ]
    subprocess.run(cmd, check=True)
    print(f"wrote fixture {mp4}", file=sys.stderr)
    return mp4


def assign_regions(nodes: int, rng: random.Random) -> dict[int, str]:
    """Assign geographic regions with fixed weights."""
    out: dict[int, str] = {}
    for i in range(nodes):
        out[i] = rng.choices(REGIONS, weights=REGION_WEIGHTS, k=1)[0]
    return out


def n_seeds_for(nodes: int) -> int:
    return min(5, nodes) if nodes >= 20 else 1


def assign_tiers(
    nodes: int, n_seeds: int, rng: random.Random
) -> tuple[dict[int, str], dict[int, tuple[str, str]]]:
    """Seeds always fiber; remaining: fiber 40% / cable 40% / lossy 20%.

    Returns (tiers, host_bw) where host_bw[i] = (up, down) bandwidth strings.
    Fiber hosts get randomized [1000, 2500] Mbit up and down independently.
    """
    tiers: dict[int, str] = {i: "fiber" for i in range(n_seeds)}
    remaining = [i for i in range(nodes) if i >= n_seeds]
    rng.shuffle(remaining)
    n_rem = len(remaining)
    n_fiber = int(n_rem * 0.40)
    n_cable = int(n_rem * 0.40)
    fiber_extra = remaining[:n_fiber]
    cable = remaining[n_fiber : n_fiber + n_cable]
    lossy = remaining[n_fiber + n_cable :]
    for i in fiber_extra:
        tiers[i] = "fiber"
    for i in cable:
        tiers[i] = "cable"
    for i in lossy:
        tiers[i] = "lossy"

    host_bw: dict[int, tuple[str, str]] = {}
    for i, tier in tiers.items():
        if tier == "fiber":
            up = f"{rng.randint(1000, 2500)} Mbit"
            down = f"{rng.randint(1000, 2500)} Mbit"
            host_bw[i] = (up, down)
        else:
            t = TIERS[tier]
            host_bw[i] = (str(t["up"]), str(t["down"]))
    return tiers, host_bw


def assign_nat(
    tiers: dict[int, str],
    cgnat_pct: float,
    n_seeds: int,
    rng: random.Random,
) -> dict[int, str]:
    """Orthogonal CGNAT: ~cgnat_pct within each tier; seeds always public."""
    nats: dict[int, str] = {i: "public" for i in range(n_seeds)}
    by_tier: dict[str, list[int]] = {"fiber": [], "cable": [], "lossy": []}
    for i, tier in tiers.items():
        if i < n_seeds:
            continue
        by_tier.setdefault(tier, []).append(i)
    for _tier, members in by_tier.items():
        rng.shuffle(members)
        n_cgnat = int(len(members) * cgnat_pct / 100.0)
        for j, idx in enumerate(members):
            nats[idx] = "cgnat" if j < n_cgnat else "public"
    return nats


def _edge_params(
    a: int,
    b: int,
    tiers: dict[int, str] | None,
    rng: random.Random,
    regions: dict[int, str] | None = None,
) -> tuple[int, float]:
    """Return (latency_ms, packet_loss) for edge a–b (or self-loop when a==b)."""
    if tiers is None:
        base = rng.randint(10, 80)
        if regions is not None:
            base += backbone_ms(
                regions.get(a, RELAY_REGION), regions.get(b, RELAY_REGION)
            )
        return base, 0.005
    ta = TIERS[tiers[a]]
    tb = TIERS[tiers[b]]
    lat = max(int(ta["latency_ms"]), int(tb["latency_ms"]))
    if regions is not None:
        lat += backbone_ms(
            regions.get(a, RELAY_REGION), regions.get(b, RELAY_REGION)
        )
    loss = max(float(ta["packet_loss"]), float(tb["packet_loss"]))
    return lat, loss


def build_gml(
    n: int,
    rng: random.Random,
    tiers: dict[int, str] | None = None,
    host_bw: dict[int, tuple[str, str]] | None = None,
    relay_id: int | None = None,
    regions: dict[int, str] | None = None,
) -> str:
    """Build GML for `n` graft nodes; optional external relay as network node `relay_id`."""
    total = n if relay_id is None else n + 1
    lines = ["graph [", "  directed 0"]
    for i in range(n):
        if host_bw is not None and i in host_bw:
            up, down = host_bw[i]
        elif tiers is not None:
            t = TIERS[tiers[i]]
            up, down = str(t["up"]), str(t["down"])
        elif i < max(1, n // 5):
            up = down = "1 Gbit"
        else:
            up, down = "20 Mbit", "200 Mbit"
        lines.append("  node [")
        lines.append(f"    id {i}")
        lines.append(f'    host_bandwidth_up "{up}"')
        lines.append(f'    host_bandwidth_down "{down}"')
        lines.append("  ]")

    if relay_id is not None:
        lines.append("  node [")
        lines.append(f"    id {relay_id}")
        lines.append('    host_bandwidth_up "1000 Mbit"')
        lines.append('    host_bandwidth_down "1000 Mbit"')
        lines.append("  ]")

    edges: set[tuple[int, int]] = set()

    def add_edge(a: int, b: int) -> None:
        if a == b:
            return
        u, v = (a, b) if a < b else (b, a)
        edges.add((u, v))

    if n <= 40:
        for i in range(n):
            for j in range(i + 1, n):
                add_edge(i, j)
    else:
        k = min(8, n - 1)
        for i in range(n):
            for d in range(1, k // 2 + 1):
                add_edge(i, (i + d) % n)
            add_edge(i, (i + n // 3) % n)
            add_edge(i, (i + n // 2) % n)

    if relay_id is not None:
        for i in range(n):
            add_edge(i, relay_id)

    # Self-loops
    for i in range(n):
        latency, loss = _edge_params(i, i, tiers, rng, regions)
        lines.append("  edge [")
        lines.append(f"    source {i}")
        lines.append(f"    target {i}")
        lines.append(f'    latency "{latency} ms"')
        lines.append(f"    packet_loss {loss}")
        lines.append("  ]")
    if relay_id is not None:
        lines.append("  edge [")
        lines.append(f"    source {relay_id}")
        lines.append(f"    target {relay_id}")
        lines.append(f'    latency "{RELAY_EXTRA_LATENCY_MS} ms"')
        lines.append("    packet_loss 0.0")
        lines.append("  ]")

    for u, v in sorted(edges):
        if relay_id is not None and (u == relay_id or v == relay_id):
            peer = v if u == relay_id else u
            if tiers is not None and peer in tiers:
                peer_lat = int(TIERS[tiers[peer]]["latency_ms"])
                peer_loss = float(TIERS[tiers[peer]]["packet_loss"])
            else:
                peer_lat, peer_loss = 10, 0.0
            peer_region = (
                regions.get(peer, RELAY_REGION) if regions is not None else RELAY_REGION
            )
            latency = max(
                peer_lat + backbone_ms(peer_region, RELAY_REGION),
                RELAY_EXTRA_LATENCY_MS,
            )
            loss = peer_loss
        else:
            latency, loss = _edge_params(u, v, tiers, rng, regions)
        lines.append("  edge [")
        lines.append(f"    source {u}")
        lines.append(f"    target {v}")
        lines.append(f'    latency "{latency} ms"')
        lines.append(f"    packet_loss {loss}")
        lines.append("  ]")

    lines.append("]")
    _ = total
    return "\n".join(lines)


def yaml_quote(s: str) -> str:
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"') + '"'


def assign_roles(
    nodes: int,
    churn_pct: float,
    leech_pct: float,
    sybil_pct: float,
    corruptor_pct: float,
    rng: random.Random,
    vanguard_count: int = 5,
    bad_uploader_pct: float = 0.0,
    brigader_pct: float = 0.0,
) -> tuple[dict[str, str], set[int]]:
    """Return ({nodeN: role}, vanguard_ids) including vanguard/bad_uploader/brigader."""
    n_seeds = n_seeds_for(nodes)
    seeds = set(range(n_seeds))
    remaining = [i for i in range(nodes) if i not in seeds]

    n_vanguard = min(max(vanguard_count, 0), nodes)
    # Prefer seeds as vanguards, then fill from remaining.
    vanguard = set(list(range(min(n_seeds, n_vanguard))))
    if len(vanguard) < n_vanguard:
        need = n_vanguard - len(vanguard)
        fill = [i for i in remaining if i not in vanguard]
        rng.shuffle(fill)
        vanguard.update(fill[:need])

    remaining = [i for i in remaining if i not in vanguard]

    n_corrupt = int(nodes * corruptor_pct / 100.0)
    n_sybil = int(nodes * sybil_pct / 100.0)
    n_leech = int(nodes * leech_pct / 100.0)
    n_churn = int(nodes * churn_pct / 100.0)
    n_bad = int(nodes * bad_uploader_pct / 100.0)
    n_brig = int(nodes * brigader_pct / 100.0)

    rng.shuffle(remaining)
    corruptors = set(remaining[:n_corrupt])
    pool = [i for i in remaining if i not in corruptors]
    sybils = set(pool[:n_sybil])
    pool = [i for i in pool if i not in sybils]
    leeches = set(pool[:n_leech])
    pool = [i for i in pool if i not in leeches]
    bad_uploaders = set(pool[:n_bad])
    pool = [i for i in pool if i not in bad_uploaders]
    brigaders = set(pool[:n_brig])
    pool = [i for i in pool if i not in brigaders]
    rng.shuffle(pool)
    churn = set(pool[:n_churn])

    roles: dict[str, str] = {}
    for i in range(nodes):
        name = f"node{i}"
        if i in vanguard:
            # Seeds that are also vanguard keep seed role but get --vanguard flag.
            roles[name] = "seed" if i in seeds else "vanguard"
        elif i in corruptors:
            roles[name] = "corruptor"
        elif i in sybils:
            roles[name] = "sybil"
        elif i in leeches:
            roles[name] = "leech"
        elif i in bad_uploaders:
            roles[name] = "bad_uploader"
        elif i in brigaders:
            roles[name] = "brigader"
        elif i in churn:
            roles[name] = "churn"
        elif i in seeds:
            roles[name] = "seed"
        else:
            roles[name] = "honest"
    return roles, vanguard


def generate(
    nodes: int,
    duration: str,
    churn_pct: float,
    leech_pct: float,
    sybil_pct: float,
    corruptor_pct: float,
    out: Path,
    bin_path: Path,
    seed: int,
    heterogeneous: bool = True,
    cgnat_pct: float = 30.0,
    relay_mode: str = "swarm",
    vanguard_count: int = 5,
    bad_uploader_pct: float = 2.0,
    brigader_pct: float = 0.0,
    regions_enabled: bool = True,
) -> None:
    repo = Path(__file__).resolve().parents[1]
    ensure_fixture(repo)
    rng = random.Random(seed)
    stop_secs = parse_duration_secs(duration)
    churn_at = max(stop_secs / 2.0, 5.0)
    if churn_at >= stop_secs:
        churn_at = max(stop_secs - 1.0, 1.0)

    roles, vanguard_ids = assign_roles(
        nodes,
        churn_pct,
        leech_pct,
        sybil_pct,
        corruptor_pct,
        rng,
        vanguard_count=vanguard_count,
        bad_uploader_pct=bad_uploader_pct,
        brigader_pct=brigader_pct,
    )
    n_seeds = sum(1 for r in roles.values() if r == "seed")

    tier_rng = random.Random(seed ^ 0xC0FFEE)
    nat_rng = random.Random(seed ^ 0xCA7E01)
    region_rng = random.Random(seed ^ 0x6E616D65)
    host_tiers: dict[int, str] | None = None
    host_bw: dict[int, tuple[str, str]] | None = None
    host_nats: dict[int, str] = {i: "public" for i in range(nodes)}
    host_regions: dict[int, str] | None = None
    if heterogeneous:
        host_tiers, host_bw = assign_tiers(nodes, n_seeds, tier_rng)
        host_nats = assign_nat(host_tiers, cgnat_pct, n_seeds, nat_rng)
    if regions_enabled:
        host_regions = assign_regions(nodes, region_rng)
    # Vanguards must be public (and prefer fiber).
    for vi in vanguard_ids:
        host_nats[vi] = "public"
        if host_tiers is not None:
            host_tiers[vi] = "fiber"

    relay_id: int | None = nodes if relay_mode == "external" else None
    gml = build_gml(nodes, rng, host_tiers, host_bw, relay_id, host_regions)
    gml_indented = "\n".join("      " + line if line else "" for line in gml.splitlines())

    seed_ips = [host_ip(i) for i in range(n_seeds)]
    relay_ip = host_ip(relay_id) if relay_id is not None else None

    roles_out: dict[str, dict[str, str]] = {}
    for name, role in roles.items():
        idx = int(name.removeprefix("node"))
        tier = host_tiers[idx] if host_tiers is not None else "unknown"
        entry = {
            "role": role,
            "tier": tier,
            "nat": host_nats.get(idx, "public"),
            "region": (host_regions or {}).get(idx, "unknown"),
        }
        roles_out[name] = entry
    if relay_id is not None:
        roles_out["relay0"] = {
            "role": "relay",
            "tier": "fiber",
            "nat": "public",
            "region": RELAY_REGION,
        }

    # Absolute: hosts run with cwd=<data-dir>/hosts/<name>, so a relative path
    # depends on where --data-directory lives.
    upload_rel = str(repo / "sim" / "fixtures" / "test.mp4")
    lines: list[str] = []
    lines.append("# Auto-generated by sim/generate_shadow.py — do not edit by hand.")
    lines.append("general:")
    lines.append(f"  stop_time: {format_secs(stop_secs)}")
    lines.append("  model_unblocked_syscall_latency: true")
    lines.append("  log_level: info")
    lines.append("")
    lines.append("network:")
    lines.append("  graph:")
    lines.append("    type: gml")
    lines.append("    inline: |")
    lines.append(gml_indented)
    lines.append("")
    lines.append("hosts:")

    # External relay starts first so seeds can advertise its ticket after join.
    if relay_id is not None and relay_ip is not None:
        relay_args = [
            "--port 4101",
            "--http-port 5101",
            f"--bind {relay_ip}",
            f"--advertise {relay_ip}",
            "--no-relay",
            "--data-dir ./data",
            "--quota-mb 64",
            "--max-debt-bytes 262144",
            "--pow-c1 8",
            "--pow-c2 8",
            "--nat public",
            "--relay-mode external",
            "--relay-server-only",
            "--work-first false",
        ]
        lines.append("  relay0:")
        lines.append(f"    network_node_id: {relay_id}")
        lines.append(f"    ip_addr: {yaml_quote(relay_ip)}")
        lines.append("    processes:")
        lines.append(f"    - path: {yaml_quote(str(bin_path))}")
        lines.append(f"      args: {yaml_quote(' '.join(relay_args))}")
        lines.append("      start_time: 0s")
        lines.append("      environment:")
        lines.append('        RUST_LOG: "info"')
        lines.append("      expected_final_state: running")
        lines.append("")

    non_seed_idx = 0
    for i in range(nodes):
        name = f"node{i}"
        role = roles[name]
        ip = host_ip(i)
        nat = host_nats.get(i, "public")
        if role == "seed":
            start = 1.0 + i * 0.5
            if relay_id is not None:
                start = 2.0 + i * 0.5
        else:
            start = 5.0 + non_seed_idx * 0.25
            if relay_id is not None:
                start = 6.0 + non_seed_idx * 0.25
            non_seed_idx += 1
        max_start = max(stop_secs * 0.25, 10.0)
        if start > max_start:
            start = max_start

        args = [
            "--port 4101",
            "--http-port 5101",
            f"--bind {ip}",
            f"--advertise {ip}",
            "--no-relay",
            "--data-dir ./data",
            "--quota-mb 256",
            "--max-debt-bytes 262144",
            "--pow-c1 8",
            "--pow-c2 8",
            "--target-peers 16",
            "--work-first true",
            f"--nat {nat}",
            f"--relay-mode {relay_mode}",
            "--sim-driver",
            f"--upload-file {upload_rel}",
        ]
        region = (host_regions or {}).get(i, "unknown")
        args.append(f"--region {region}")
        if relay_mode == "external" and relay_ip is not None:
            args.append(f"--relay-http http://{relay_ip}:5101")
        if role == "seed":
            if i > 0:
                args.append(f"--bootstrap-http http://{seed_ips[0]}:5101")
            elif relay_mode == "external" and relay_ip is not None:
                # Seed0 learns relay ticket via --relay-http and re-exports it.
                pass
        else:
            boot_ip = seed_ips[(i - n_seeds) % len(seed_ips)]
            args.append(f"--bootstrap-http http://{boot_ip}:5101")
            if role == "leech":
                args.append("--leech")
            elif role == "sybil":
                args.append("--sybil-leech")
            elif role == "corruptor":
                args.append("--corruptor")
            elif role == "bad_uploader":
                args.append("--bad-uploader")
            elif role == "brigader":
                args.append("--brigader")
        if i in vanguard_ids or role == "vanguard" or role == "seed":
            # Seeds that are vanguards (and dedicated vanguard role) run quorum.
            if i in vanguard_ids:
                args.append("--vanguard")
                args.append("--vanguard-threshold 3")

        lines.append(f"  {name}:")
        lines.append(f"    network_node_id: {i}")
        lines.append(f"    ip_addr: {yaml_quote(ip)}")
        lines.append("    processes:")
        lines.append(f"    - path: {yaml_quote(str(bin_path))}")
        lines.append(f"      args: {yaml_quote(' '.join(args))}")
        lines.append(f"      start_time: {format_secs(start)}")
        lines.append("      environment:")
        lines.append('        RUST_LOG: "info"')
        if role == "churn":
            lines.append(f"      shutdown_time: {format_secs(churn_at)}")
            lines.append("      shutdown_signal: SIGKILL")
            lines.append("      expected_final_state:")
            lines.append("        signaled: SIGKILL")
        else:
            lines.append("      expected_final_state: running")
        lines.append("")

    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text("\n".join(lines), encoding="utf-8")

    roles_path = out.parent / "roles.json"
    roles_json = json.dumps(roles_out, indent=2, sort_keys=True) + "\n"
    roles_path.write_text(roles_json, encoding="utf-8")
    default_roles = repo / "sim" / "roles.json"
    if roles_path.resolve() != default_roles.resolve():
        default_roles.write_text(roles_json, encoding="utf-8")

    role_counts = {
        r: sum(1 for v in roles_out.values() if v["role"] == r)
        for r in sorted({v["role"] for v in roles_out.values()})
    }
    tier_counts = {
        t: sum(1 for v in roles_out.values() if v["tier"] == t)
        for t in sorted({v["tier"] for v in roles_out.values()})
    }
    nat_counts = {
        n: sum(1 for v in roles_out.values() if v["nat"] == n)
        for n in sorted({v["nat"] for v in roles_out.values()})
    }
    region_counts = {
        r: sum(1 for v in roles_out.values() if v.get("region") == r)
        for r in sorted({v.get("region", "unknown") for v in roles_out.values()})
    }
    print(
        f"wrote {out} (nodes={nodes} duration={duration} roles={role_counts} "
        f"tiers={tier_counts} nats={nat_counts} regions={region_counts} "
        f"heterogeneous={heterogeneous} "
        f"cgnat_pct={cgnat_pct} relay_mode={relay_mode} regions_enabled={regions_enabled} "
        f"seeds={n_seeds} bin={bin_path})",
        file=sys.stderr,
    )
    print(f"wrote {roles_path}", file=sys.stderr)


def main() -> int:
    repo = Path(__file__).resolve().parents[1]
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--nodes", type=int, default=20)
    ap.add_argument("--duration", default="300s")
    ap.add_argument("--churn-pct", type=float, default=20.0)
    ap.add_argument("--leech-pct", type=float, default=0.0)
    ap.add_argument("--sybil-pct", type=float, default=0.0)
    ap.add_argument("--corruptor-pct", type=float, default=0.0)
    ap.add_argument(
        "--vanguard-count",
        type=int,
        default=5,
        help="Number of Vanguard quorum nodes (public fiber)",
    )
    ap.add_argument(
        "--bad-uploader-pct",
        type=float,
        default=2.0,
        help="Percent of nodes that publish violating videos",
    )
    ap.add_argument(
        "--brigader-pct",
        type=float,
        default=0.0,
        help="Percent of low-reciprocity brigader nodes",
    )
    ap.add_argument(
        "--heterogeneous",
        default=True,
        action=argparse.BooleanOptionalAction,
        help="3-tier GML (fiber/cable/lossy); use --no-heterogeneous for legacy uniform graph",
    )
    ap.add_argument(
        "--cgnat-pct",
        type=float,
        default=30.0,
        help="Percent of non-seed hosts per tier marked CGNAT (orthogonal)",
    )
    ap.add_argument(
        "--relay-mode",
        choices=("external", "swarm"),
        default="swarm",
        help="CGNAT-CGNAT relay: dedicated relay0 vs public swarm peers",
    )
    ap.add_argument(
        "--regions",
        default=True,
        action=argparse.BooleanOptionalAction,
        help="Assign geographic regions and add backbone latency overlays",
    )
    ap.add_argument("--out", type=Path, default=repo / "sim" / "shadow.yaml")
    ap.add_argument(
        "--bin",
        type=Path,
        default=repo / "target" / "sim" / "release" / "graft",
    )
    ap.add_argument("--seed", type=int, default=1)
    args = ap.parse_args()

    if args.nodes < 1:
        print("--nodes must be >= 1", file=sys.stderr)
        return 2
    bin_path = args.bin.resolve()
    generate(
        nodes=args.nodes,
        duration=args.duration,
        churn_pct=args.churn_pct,
        leech_pct=args.leech_pct,
        sybil_pct=args.sybil_pct,
        corruptor_pct=args.corruptor_pct,
        out=args.out.resolve(),
        bin_path=bin_path,
        seed=args.seed,
        heterogeneous=args.heterogeneous,
        cgnat_pct=args.cgnat_pct,
        relay_mode=args.relay_mode,
        vanguard_count=args.vanguard_count,
        bad_uploader_pct=args.bad_uploader_pct,
        brigader_pct=args.brigader_pct,
        regions_enabled=args.regions,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
