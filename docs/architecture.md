# Graft architecture

> Experimental proof of concept. The cryptography and trust mechanisms
> described here have not been audited. See the notice in the
> [README](../README.md).

Graft is a tokenless, reciprocal peer-to-peer network for storing and
transcoding video. Every node donates disk and idle compute and is paid back in
the same currency: bytes and compute units are tracked per peer in a local
ledger, and peers that take more than they give are throttled. There is no
blockchain, no token and no central server; a node only needs to be told about
one other peer to join.

This document describes the code as it exists in this repository. It replaces
an earlier phase-by-phase build brief.

## Components

```mermaid
flowchart LR
    subgraph clientApp [Desktop client - GTK 3]
        ui[GTK shell]
        player[libVLC 4 OpenGL]
        inproc[In-process node]
    end
    subgraph nodeProc [Graft node - Rust]
        gateway[gateway - axum HTTP]
        p2p[p2p - iroh endpoint]
        storage[storage - iroh-blobs FsStore]
        ledger[reciprocity - SQLite ledger]
        compute[compute - ffmpeg jobs]
        manifest[manifest - encrypted HLS]
        vanguard[vanguard - escrow holders]
        audit[audit - proof of storage]
        pow[pow - identity PoW]
        comments[comments and moderation]
        relay[relay and pex]
    end
    ui --> inproc
    player --> gateway
    inproc --> nodeProc
    gateway --> manifest
    gateway --> storage
    p2p --> storage
    p2p --> ledger
    p2p --> audit
    p2p --> compute
    p2p --> vanguard
    p2p --> comments
    p2p --> relay
    p2p --> pow
    compute --> manifest
```

The same library crate (`src/lib.rs`) is linked by the CLI binary
(`src/main.rs`) and by the GTK desktop client (`client/src-tauri`). Headless
servers run the CLI under systemd (`deploy/`); desktop users run an in-process
node inside the app.

## Source map

| Module | Responsibility |
| --- | --- |
| `src/main.rs` | CLI entry point (`clap`): ports, data dir, quota, NAT class, adversarial sim roles. |
| `src/p2p/` | iroh `Endpoint` and `iroh-blobs` setup, peer management, connection gating, audit and publish orchestration. |
| `src/storage.rs` | Quota-enforced blob store on `iroh-blobs` `FsStore`; pins assigned hashes. |
| `src/reciprocity.rs` | Barter ledger in SQLite: bytes and compute served/received per peer, audit counters, trust score, throttling, onboarding. |
| `src/reputation.rs` | BarterCast-style subjective max-flow reputation over the reciprocity ledger, gossiped as bounded flow reports on whisper. Blended into peer selection via `effective_trust`. |
| `src/audit.rs` | Proof-of-storage challenges (`/graft/audit/2`): random byte-range BLAKE3 checks against a peer's pinned blobs. Responders say why they could not answer (`not_found`, `short_read`, `read_error`, `refused`, `bad_request`); challengers classify each attempt as `pass`, `mismatch`, `missing_blob`, `unreadable`, `refused`, `offline` or `indeterminate` and count it in `NodeStatus.counters`. A peer is only audited on blobs it confirmed pinning for us (`peer_assignments` in the ledger); a definitive `mismatch`/`missing_blob` throttles it, an unreachable peer (`offline`) costs nothing, and inconclusive answers are re-verified twice and then "contained" (three in a row count as a failure) (`audit.*`, `onboard.*`, `audit_responder.*`). |
| `src/pow.rs` | Two-stage proof-of-work identity (`/graft/id/1`): static `c1` on the node id, dynamic `c2` on node id plus nonce. |
| `src/compute.rs` | Distributed ffmpeg HLS transcode jobs (`/graft/compute/1`); hardware encoder selection. |
| `src/manifest.rs` | Encrypted HLS manifests and creator-signed key capsules (commitments and holder set, never key material). |
| `src/escrow.rs` | Feldman verifiable secret sharing (`vsss-rs`, ristretto255) of per-video content keys. |
| `src/lease.rs` | Playback leases (`/graft/lease/1`): viewer-bound encrypted share delivery, grant verification, key reconstruction. |
| `src/vanguard_registry.rs` | Signed, epoch-based vanguard membership. New members need `effective_trust >= 70`; rotation marks a proactive share-refresh for subsequent publishes. |
| `src/vanguard.rs` | Vanguard escrow-share custody and per-video moderation state (`Active` / `Paused` / `Revoked`). |
| `src/moderation.rs` | Reciprocity-weighted community flags and provisional pause. |
| `src/comments.rs` | Signed, append-only per-video comment log (`/graft/comments/1`) with hide, vote and spam messages. |
| `src/whisper.rs` | Small gossip channel (`/graft/whisper/1`) for audit mismatches, moderation, flags and escrow. |
| `src/pex.rs` | Bounded peer exchange (`/graft/pex/1`) that grows the mesh toward `--target-peers`. |
| `src/relay.rs` | Application-layer circuit relay (`/graft/relay/1`) for CGNAT-to-CGNAT paths. |
| `src/gateway.rs` | Two Axum listeners: a minimal peer-facing discovery server and the token-protected loopback control plane (JSON API, HLS decryption and serving). |
| `src/sim_driver.rs` | In-process autonomous workload used by the Shadow simulations. |
| `client/` | GTK 3 desktop app. libVLC 4 draws into the Watch section; Feed, Library, Studio, Node, and Settings talk to the in-process node. |
| `sim/` | Shadow topology generator, result parser, fixtures. |
| `deploy/` | systemd unit, installer and env template for real hosts. |
| `web/` | Parked static hls.js page (`web/index.html`, `web/app.js`, `web/style.css`, `web/hls-smoke.html`, vendored `web/hls.min.js`). Not served by the node and not the desktop UI. |

All peer-to-peer protocols run over QUIC (iroh). Nine ALPNs are registered in
`src/p2p/session.rs`:

| ALPN | Role |
| --- | --- |
| `/graft/id/1` | Two-stage identity proof of work. |
| `/iroh-bytes/4` | `iroh-blobs` verified blob transfer (`iroh_blobs::ALPN`). |
| `/graft/audit/2` | Proof-of-storage challenges. |
| `/graft/lease/1` | Playback leases and share delivery. |
| `/graft/compute/1` | Distributed ffmpeg jobs. |
| `/graft/relay/1` | Metered circuit relay. Accepted only by a public swarm node or `--relay-server-only`. |
| `/graft/pex/1` | Bounded peer exchange. |
| `/graft/whisper/1` | Signed gossip: audits, moderation, escrow, the vanguard registry, and flow reports. |
| `/graft/comments/1` | Append-only comment log. |

## Transport and storage

- **Transport.** `iroh` provides QUIC connections, NAT traversal and node
  identity (an Ed25519 key). Nodes may run with `--no-relay` on a private mesh
  and advertise an explicit address.
- **Blobs.** Content is addressed by BLAKE3 hash and transferred with
  `iroh-blobs` verified streaming, so a receiver rejects corrupted data as it
  arrives.
- **Quota.** Each node enforces `--quota-mb` on pinned data.

## Identity and sybil resistance

Node ids must satisfy a two-stage proof of work (`src/pow.rs`). The two stages
do not use the same hash.

1. **Static (`c1`)**: `BLAKE3(node_id)` has at least `c1` leading zero bits.
   The key is ground once and persisted. This stage is always BLAKE3.
2. **Dynamic (`c2`)**: a nonce stored beside the key, combined with the node
   id, has at least `c2` leading zero bits. `--pow-hasher` selects the hash:
   - **BLAKE3** (default, `blake3`): `BLAKE3(node_id || nonce)`. This is the
     fast path for Shadow. `--pow-c1` and `--pow-c2` both default to 8 leading
     zero bits.
   - **Argon2id** (`argon2id`): the memory-hard dynamic stage, recommended for
     real deployments alongside roughly 16 bits. Parameters are 64 MiB, time
     cost 2, parallelism 1, and salt `graft-pow-v1`, overridable with
     `GRAFT_ARGON2_M_KIB` and `GRAFT_ARGON2_T`.

Peers exchange these proofs on `/graft/id/1` and drop peers that fail. This
raises the cost of minting identities; it does not by itself stop a
well-resourced attacker.

## Reciprocity and proof of storage

`src/reciprocity.rs` keeps one ledger row per peer. Serving a peer is allowed
when the peer's deficit (bytes we served minus bytes received) is within the
cap:

- With **work-first** enabled (default), a brand-new peer is not served until
  it has onboarded (contributed work and passed an audit), and until then is
  limited by a small cold-start cap. A throttle caused by a failed audit stays
  in place until the peer passes a later audit.
- With work-first off, the full `--max-debt-bytes` cap applies and an
  over-debt throttle clears itself once the deficit is back under the cap.

`src/reputation.rs` sits beside that SQLite ledger. Each node keeps a
BarterCast-style subjective graph of who gave bytes to whom, drawn from its
own ledger rows and from gossip. A peer's score is the arctan of max-flow
toward us minus max-flow toward them, mapped into 0–100. At most 32 flow
reports (`MAX_REPORTS`) are kept and gossiped on `/graft/whisper/1`.
`effective_trust` (`src/p2p/publish.rs`) blends them as 70% ledger trust and
30% reputation units.

`src/audit.rs` issues random byte-range BLAKE3 challenges. A pass raises trust
and clears throttling; a mismatch lowers trust sharply and throttles; a timeout
is counted but is not treated as proof of misbehavior. Trust is clamped to
0-100.

## Encrypted HLS and key escrow

Published video is transcoded to HLS and encrypted segment by segment:

- **Cipher.** XChaCha20-Poly1305 with a per-video 32-byte key and a unique
  24-byte nonce per segment, derived from a per-video seed and the segment
  index (`src/manifest.rs`). Storage peers only ever hold ciphertext.
- **Key capsule.** A creator-signed `KeyCapsule` binds the video id, nonce
  schedule, the Feldman commitments of the escrow polynomial and the list of
  escrow holders (share `i` belongs to `holders[i - 1]`). The video id is
  derived from the creator key and the first commitment, so a capsule cannot
  be filed under someone else's video. The capsule contains no key material.
- **Verifiable escrow.** The content key is derived from a random ristretto255
  scalar that the creator splits with Feldman VSS (`src/escrow.rs`), by default
  3-of-5. Each share is checked against the capsule's commitments before it is
  stored or used, so a malicious holder cannot silently poison reconstruction.
  The creator discards the secret after dealing; it is never written to disk
  and is not part of the manifest.
- **Playback lease.** To watch, a viewer generates an ephemeral ristretto key
  and asks the capsule's holders over `/graft/lease/1`. A holder refuses unless
  the video is `Active`; otherwise it encrypts its share to the viewer's key
  (ECDH plus XChaCha20-Poly1305) and signs a 60 s grant. The viewer accepts a
  grant only if the signer is the capsule holder for that share index, it is
  fresh, the share decrypts and the share verifies against the commitments.
  With the threshold number of valid shares the viewer reconstructs the key in
  memory; it is cached only until the lease expires and never persisted. A
  node that publishes with fewer holders than the threshold degrades to
  requiring every holder, itself included, so a lone node can still play its
  own video but the key is never available without the holders it named.

```mermaid
sequenceDiagram
    participant Creator
    participant Holders as Escrow holders (vanguards)
    participant Storage as Storage peers
    participant Viewer
    Creator->>Creator: transcode to HLS, deal key (Feldman), encrypt segments
    Creator->>Storage: push ciphertext blobs and signed capsule
    Creator->>Holders: share i plus signed capsule (verified on receipt)
    Viewer->>Storage: fetch manifest, capsule and ciphertext
    Viewer->>Holders: lease request with ephemeral key
    Holders-->>Viewer: signed grant carrying share encrypted to the viewer
    Viewer->>Viewer: verify shares, reconstruct key in memory, decrypt and play
```

Moderation uses the same quorum. Community flags are weighted by the
reporter's trust, contribution and uptime (`src/moderation.rs`). Crossing the
flag threshold produces a provisional **pause**; vanguards can then revoke,
which stops lease issuance and lets them shred their shares
(`Pause` / `Unpause` / `Revoke` in `src/vanguard.rs`). A shredded share cannot
come back by unpausing. Because a viewer needs `threshold` holders, enough
holders pausing (n - threshold + 1) is enough to deny the key.

Known limitations: the escrow is only as strong as the vanguard set, and none
of this has been independently reviewed. Membership is a signed epoch registry
(`src/vanguard_registry.rs`), gossiped on whisper (`src/p2p/gossip.rs`:
`bootstrap_vanguard_registry`, `gossip_vanguard_registry`,
`propose_vanguard_admission`, and inbound `WhisperEnvelope::VanguardRegistry`).
A candidate needs `effective_trust` of at least 70. A later epoch is valid only
when at least the prior epoch's threshold of prior members have signed it, and
a single local key cannot meet a threshold above 1. Bootstrap caveat: genesis
is still signed from the configured ticket set (`--peer` seeds and vanguard
tickets learned from bootstrap `/status`). A lone vanguard can sign a
threshold-1 genesis (the threshold is clamped with `min(members).max(1)`, and
only the local key is used). Hostile vanguards are untested.

## Networking

See [networking.md](networking.md) for the iroh relay / gossip evaluation.

## Control plane and local API security

There are two HTTP listeners (`src/gateway.rs`):

- **Peer discovery** (`--bind:--http-port`, default 5101) serves only
  `GET /status` (tickets, pins, vanguards; no reciprocity ledger or storage
  accounting) and `POST /connect` (16 KiB body, at most 16 requests in flight).
  Publishing, importing, fetching, auditing and library access do not exist on
  it.
- **Control plane** (`--http-listen`, default `127.0.0.1:7101`) carries the
  JSON API, the publisher, and the HLS decryptor. It refuses to bind a
  non-loopback address unless `GRAFT_CONTROL_ALLOW_REMOTE=1`, and every request
  passes:
  1. a `Host` allowlist (`127.0.0.1`, `localhost`, `[::1]`, `::1`; extendable
     with `GRAFT_CONTROL_EXTRA_HOSTS`) so a DNS-rebinding page is refused;
  2. an `Origin` allowlist (the gateway's own loopback origins, extendable with
     `GRAFT_CONTROL_EXTRA_ORIGINS`), applied to every method, so cross-site
     pages cannot read or drive the API. `Guard::new` in `src/gateway.rs` still
     accepts three unused historical shell origins; the GTK client does not
     send them;
  3. a bearer token read from `<data-dir>/control.token` (32 random bytes,
     hex, mode 0600, created on first start). Requests without `Origin`
     (curl, scripts) must send `Authorization: Bearer <token>`. `?token=` is
     accepted only on GET and HEAD under `/graft/`, `/blob/`, and `/watch/`
     (playlists, segments, and `thumb.jpg`). Served playlists rewrite segment
     URIs with the token.

The desktop app reads the token in-process. libVLC opens the loopback playlist
URL with `?token=`, and thumbnails are image bytes drawn in GTK. The client
has no web view.

## Distributed transcoding

`src/compute.rs` queues ffmpeg HLS jobs and can delegate them to an idle peer
over `/graft/compute/1`, importing results into the blob store. Selection rules
encoded in the code (and its unit tests):

- H.264 that is already TV-safe is copied rather than re-encoded.
- Heavy transcodes require a hardware encoder (`h264_nvenc`, then
  `h264_vaapi`); software encoding of heavy jobs is refused. Light jobs may
  fall back to software.
- Compute served and received is credited in the same reciprocity ledger.

## Comments

`src/comments.rs` implements a per-video append-only log of Ed25519-signed
messages: posts, hide tombstones, upvotes and spam flags. Spam-flag signatures
carry a domain tag so a signed upvote cannot be replayed as a spam flag.

## Networking: CGNAT, relay and peer exchange

Peers behind carrier-grade NAT cannot dial each other directly.
`--nat cgnat|public` marks a node's class, and `src/relay.rs` provides an
application-layer circuit relay run by public peers (`--relay-mode swarm`) or a
dedicated relay (`--relay-mode external`). `src/pex.rs` gossips bounded sets of
endpoint tickets so the mesh grows toward `--target-peers` without a central
directory.

## Desktop client

`client/src-tauri` is a native GTK 3 application. It is a separate Cargo
package with its own lockfile, outside the root crate build, so the GTK
dependency tree does not fail `cargo deny` for the node and a plain
`cargo build` does not need GTK or libVLC headers. The app runs a full node
in-process. libVLC 4 decodes, mixes audio, and composites subtitles; finished
frames arrive through `libvlc_video_set_output_callbacks` and are painted as an
OpenGL texture in a `GtkGLArea`
(`client/src-tauri/src/ui/gl_video.rs`). The process does not set
`GDK_BACKEND`. See [client/README.md](../client/README.md).

`web/` is a parked static hls.js page (`web/index.html`, `web/app.js`,
`web/style.css`, `web/hls-smoke.html`, and vendored `web/hls.min.js` 1.5.17).
The control plane does
not serve that directory. `GET /` returns `{"service":"graft","ui":"desktop"}`,
and `/watch/{hash}` redirects to the HLS playlist. The page is not the desktop
UI.

## Simulation and test harness

- `scripts/run-swarm.sh` boots three real node processes on localhost and
  checks a blob transfer, a passing audit, a failing audit after on-disk
  corruption, and an HLS transcode with a node kill. Output goes under
  `runs/cluster/`.
- `sim/generate_shadow.py` generates a [Shadow](https://shadow.github.io/)
  topology (heterogeneous access tiers, CGNAT, packet loss, and adversarial
  roles: leech, sybil, corruptor, churn). `sim/parse_results.py` summarizes the
  logs. Output goes under `runs/`.
- `vendor/noq-udp` is a path-patched fork of n0's `noq-udp` 1.5.0 (see
  [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md)). Shadow's UDP stack
  returns `ENOPROTOOPT` for `IP_PKTINFO` and has no `recvmmsg`; the unix
  backend in `vendor/noq-udp/src/unix.rs` tolerates those so iroh QUIC can
  bind inside Shadow. Root `Cargo.toml` pins it via `[patch.crates-io]`.

Unit tests cover the trust primitives (Feldman escrow, lease grants, proof of
work, ledger accounting, signatures) and transcode selection: `cargo test`.
`tests/lease_e2e.rs` runs real nodes over QUIC with real ffmpeg: publish with
escrow to five holders, play through leases, and check that pausing or revoking
at the holders takes the key away.
