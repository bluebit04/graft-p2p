# Networking evaluation (Phase 6)

## iroh relays vs `/graft/relay/1`

iroh 1.5 ships hole punching and a self-hostable relay (`iroh-relay`). Until this
phase, every Graft endpoint forced `RelayMode::Disabled` and ignored `--no-relay`,
so production nodes never used iroh's NAT traversal.

**Decision:**

- **Production / VPS seed:** leave `--no-relay` off (the new default path). The
  endpoint uses `RelayMode::Default` (n0 fleet) and the portmapper. Optionally
  point `--iroh-relay-url https://host` at a self-hosted `iroh-relay` for the seed.
- **Shadow / private mesh:** keep `--no-relay` (sim generators already pass it).
  The deterministic simulator has no path to the public internet.
- **App-layer `/graft/relay/1`:** keep. It is a *bartered* blob/RPC proxy between
  CGNAT peers that already know each other through Graft tickets. iroh relays
  solve reachability; they do not enforce reciprocity or onboarding. Swarm-mode
  public peers still offer `/graft/relay/1` circuits under the existing ledger
  gates.

## iroh-gossip vs whisper / pex

`iroh-gossip` (0.103) is a broadcast-tree pub/sub. Graft's whisper channel
carries *signed, typed* envelopes (moderation quorum, share escrow, content
announces, BarterCast flow reports) with per-sender trust gates. PEX exchanges
peer tickets under the same ALPN discipline.

**Decision:** do **not** replace whisper or pex with iroh-gossip. The signed
vanguard registry now exists and still travels on whisper
(`WhisperEnvelope::VanguardRegistry`), as do escrow and moderation, which need
the existing request/response and signature checks. A future migration could
put content announces on a gossip topic; the registry does not need a separate
broadcast surface.

## Deploy sketch for a self-hosted iroh-relay

```bash
# On the VPS, alongside the Graft seed (example):
cargo install iroh-relay --version 1.5.0
iroh-relay --host 0.0.0.0 --http-port 80 --https-port 443 \
  --tls-cert /etc/letsencrypt/live/relay.example/fullchain.pem \
  --tls-key  /etc/letsencrypt/live/relay.example/privkey.pem
```

Then on every Graft node:

```
--iroh-relay-url https://relay.example
```

(Do not pass `--no-relay`.)
