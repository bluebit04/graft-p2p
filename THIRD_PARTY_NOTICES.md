# Third-party notices

Graft itself is licensed under GPL-3.0-or-later (see [LICENSE](LICENSE)). This
file lists third-party code that is copied into this repository and the
external software Graft depends on at runtime. Ordinary Cargo and npm
dependencies are not copied here; they are fetched at build time under their own
licenses (see below).

## Code vendored in this repository

### `vendor/noq-udp`

- Upstream: <https://github.com/n0-computer/noq> (crate `noq-udp` 1.5.0)
- License: MIT OR Apache-2.0. See `vendor/noq-udp/LICENSE-MIT` and
  `vendor/noq-udp/LICENSE-APACHE`.
- Copyright (c) 2018-2025 The quinn Developers; Copyright (c) 2025 N0, Inc.
- Used through `[patch.crates-io]` in the root [Cargo.toml](Cargo.toml). The
  vendored copy is patched so QUIC can bind under the Shadow network simulator,
  whose UDP stack returns `ENOPROTOOPT` for `IP_PKTINFO` and lacks `recvmmsg`
  (see `vendor/noq-udp/src/unix.rs`). The original manifest is kept as
  `Cargo.toml.orig`.

### `web/hls.min.js`

- Upstream: <https://github.com/video-dev/hls.js> (hls.js 1.5.17)
- License: Apache-2.0.
- Used by the loopback HLS player page in `web/`.

## Runtime dependencies (not distributed here)

- **libVLC / VLC** (LGPL-2.1+ libraries, GPL-2.0+ application): the desktop
  client links against libVLC for embedded playback on X11 or XWayland. Native
  Wayland is not supported yet. This linkage is why the client is distributed
  under GPL-3.0-or-later.
- **FFmpeg**: the node invokes the system `ffmpeg` and `ffprobe` binaries for
  HLS segmentation and transcoding. FFmpeg's license depends on how your
  distribution builds it (LGPL-2.1+ or GPL-2+). It is not bundled.
- **Tauri**, **iroh**, **iroh-blobs**, **tokio**, **axum**, **rusqlite**
  (bundled SQLite, public domain), **chacha20poly1305**, **blake3** and other
  crates: see their respective licenses via Cargo.

To generate a full dependency license report:

```bash
cargo install cargo-license
cargo license                                  # node
(cd client/src-tauri && cargo license)         # desktop client
(cd client && npx license-checker --summary)   # frontend
```

## Test fixtures

Fixture provenance is documented in [sim/fixtures/README.md](sim/fixtures/README.md).
No third-party media is included.
