# graft-p2p

graft-p2p is a tokenless, reciprocal peer-to-peer video storage and transcoding
network, written in Rust. Nodes donate disk space and idle compute and are
repaid in kind: bytes and compute are tracked per peer, and peers that take more
than they give are throttled. There is no blockchain, no token and no central
server. (The binary and crate are named `graft`.)

> This project is unrelated to [graft.rs](https://graft.rs), the transactional
> storage engine from Orbiting Hail.

- **Transport:** [iroh](https://github.com/n0-computer/iroh) QUIC with NAT
  traversal, plus application-layer relay and peer exchange for CGNAT.
- **Storage:** content-addressed blobs with BLAKE3-verified streaming
  (`iroh-blobs`), quota-limited per node, with proof-of-storage audits.
- **Privacy of stored content:** HLS segments are encrypted with
  XChaCha20-Poly1305; the key is split with Feldman verifiable secret sharing
  (default 3-of-5) across *vanguard* nodes, which hand each viewer their share
  encrypted to that viewer under a short-lived signed lease. No key is stored
  in any manifest.
- **Transcoding:** ffmpeg HLS jobs that can be offloaded to peers; heavy jobs
  require a hardware encoder (NVENC or VAAPI).
- **Desktop client:** a native GTK 3 app that runs a node in-process and plays
  video with libVLC 4 (OpenGL into a `GtkGLArea`).

> **Warning: experimental, unaudited cryptography.** This is a proof of concept.
> The encryption, key-escrow, proof-of-work, proof-of-storage and signature code
> has not been reviewed by anyone qualified, and the protocols may change without
> notice or compatibility. **Do not use graft-p2p for sensitive, private or
> irreplaceable data**, and do not rely on its moderation or access control for
> anything that matters.

## How this was built

AI assistance was used heavily to draft the Rust code. The architecture, the
real-hardware deployment and the Shadow simulations were human-driven, and the
results below come from those runs. Treat the code as a research prototype and
read it before trusting it.

## What has been tested

All figures below are from my own local runs (Nov 2026). They are not produced
by CI and have not been independently reproduced; the harness to re-run them is
in [`sim/`](sim/).

- **Unit and end-to-end tests:** `cargo test` (Feldman escrow, lease grants,
  proof of work, reciprocity ledger, signatures, segment encryption, transcode
  selection, and a real-node lease/moderation test in `tests/lease_e2e.rs`).
- **Local swarm:** `scripts/run-swarm.sh` starts three real node processes and
  checks a blob transfer, a passing audit, a failing audit after on-disk
  corruption, and an HLS transcode with a node kill.
- **Real hardware:** a small multi-node deployment on real machines: a public
  VPS seed plus home nodes behind CGNAT (see [`deploy/`](deploy/)).
- **Shadow simulation:** the [Shadow](https://shadow.github.io/) network
  simulator with 50-, 500- and 1000-node topologies (heterogeneous access
  tiers, CGNAT, packet loss, and adversarial roles: leeches, sybils,
  corruptors, churn). Headline 1000-node run (300 s simulated, CGNAT relay
  matrix, swarm relays):
  - honest peers: 100% playback success (4333/4333), average peer degree 17.6
  - leeches 17.0% and sybils 14.4% playback success (they are being refused,
    which is the intent)
  - self-heal pulls: 98.1% success

Later commits added pinned-blob audit filtering and audit containment. In a
smaller sim that cut onboarding failures from 440 to 5 and false audit
accusations to zero. The 1000-node topology has not been re-run.

### Known gaps

These are real problems in the current results, not footnotes:

- **Onboarding fails a lot.** In the 1000-node swarm run, 3790 onboardings
  passed and 10691 failed (about 26% pass); for honest-role nodes alone it was
  2598 passed vs 7486 failed. I have not yet established whether this is a
  protocol problem, a simulation artifact, or both.
- **Audits are noisy.** Honest nodes see 6-8% audit timeouts, and in that run
  honest peers still logged 897 audit mismatches against 5817 passes. Because a
  mismatch throttles a peer, noise like this hurts honest nodes. Corruptor
  detection was 74-81% (not 100%), and corruptors still achieved 59% playback
  success.
- **Adversarial playback is not solved.** Leeches and sybils are mostly refused,
  but 14-17% of their playback attempts still succeed. Uploads also failed often
  across all roles in the same run (4452 ok vs 2943 failed).
- **The moderation/vanguard scenario performed much worse.** In the 1000-node
  moderation run, overall playback success was 38.5%, self-heal success 65.2%,
  and honest-tier audit timeouts were 13-23%.
- **Scale and real-world conditions beyond this are untested**, including
  long-lived churn, hostile vanguards and real-world abuse.

## Build and run

Requirements: a recent stable Rust toolchain (the crate uses edition 2024),
`ffmpeg` and `ffprobe` on `PATH`, and `python3` for the helper scripts. Heavy
transcodes additionally need NVENC or VAAPI support in your ffmpeg and driver.

### Node (CLI)

```bash
cd graft-p2p   # the cloned repository
cargo build --release
./target/release/graft --help

# Start a node (defaults: QUIC 4101/udp, peer discovery HTTP 5101, token-protected
# control plane on 127.0.0.1:7101; the token is in <data-dir>/control.token)
./target/release/graft --data-dir ./data --quota-mb 1024

# Join an existing node using its EndpointTicket (shown by /status)
./target/release/graft --data-dir ./data --peer <ticket>
```

Run a local three-node swarm and its end-to-end checks (output under
`runs/cluster/`, which is git-ignored):

```bash
./scripts/run-swarm.sh
```

For a long-running host, [`deploy/install-node.sh`](deploy/install-node.sh)
installs a systemd unit; copy and edit
[`deploy/graft.env.example`](deploy/graft.env.example) for your host.

### Desktop client

The client is a native GTK 3 application. Playback is libVLC 4, built into
`.deps/` and drawn with OpenGL into the Watch section, so it follows the
session that is already open (Wayland, X11, or whatever GTK chose). The app
does not set `GDK_BACKEND`. The window is Feed, Watch, Library, Studio, Node,
and Settings. It is not a video player with a page behind it, and it does not
load a site from localhost.

```bash
# Fedora example. Debian uses the same tool names via apt.
sudo dnf install gtk3-devel openssl-devel gcc meson ninja-build patchelf nasm git

scripts/build-libvlc.sh
cargo build --manifest-path client/src-tauri/Cargo.toml
./target/debug/graft-desktop
```

More detail is in [client/README.md](client/README.md). `web/` is a parked
static page: the node does not serve it, and it is not the desktop UI.

### Simulations

Requires [Shadow](https://shadow.github.io/) installed separately.

The simulation workload, adversarial roles (`--leech`, `--corruptor`, `--sybil-leech`,
`--bad-uploader`, `--brigader`, `--sim-driver`) and `sim_event` log lines exist only when the
crate is built with the `sim` feature. A normal build has none of them, so a release binary cannot
be told to misbehave.

```bash
cargo build --release --features sim --target-dir target/sim
python3 sim/generate_shadow.py --nodes 1000 --duration 300s   # writes sim/shadow.yaml
shadow --data-directory runs/shadow.data sim/shadow.yaml
python3 sim/parse_results.py                                  # summarize metrics
```

See `python3 sim/generate_shadow.py --help` for adversarial-role and topology
options. Test media is generated, not downloaded:
[sim/fixtures/README.md](sim/fixtures/README.md).

## Documentation

- [docs/architecture.md](docs/architecture.md): modules, protocols, trust and
  encryption design.
- [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md): vendored code and runtime
  dependencies.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE). The desktop client links libVLC, which
is why the project is GPL. Third-party components are listed in
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
