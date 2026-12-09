# Third-party notices

Graft itself is licensed under GPL-3.0-or-later (see [LICENSE](LICENSE)). This
file lists third-party code that is copied into this repository and the
external software Graft depends on at runtime. Ordinary Cargo dependencies
are not copied here; they are fetched at build time under their own licenses
(see below).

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

### `client/src-tauri/assets/fonts`

- **Fraunces** Regular and SemiBold, optical size 72, instanced from the
  upstream variable font. Copyright 2018 The Fraunces Project Authors
  (https://github.com/undercasetype/Fraunces). License: SIL Open Font
  License 1.1. See `client/src-tauri/assets/fonts/OFL-Fraunces.txt`.
- **Source Sans 3** is the unmodified variable font
  `SourceSans3[wght].ttf`. Copyright 2010-2020 Adobe. The license reserves
  the name Source, so this tree keeps Adobe's file instead of a renamed
  static cut. License: SIL Open Font License 1.1. See
  `client/src-tauri/assets/fonts/OFL-SourceSans3.txt`.

### `web/hls.min.js`

- Upstream: <https://github.com/video-dev/hls.js> (hls.js 1.5.17)
- License: Apache-2.0.
- Used by the parked static page in `web/` (`web/index.html`, `web/hls-smoke.html`).
  The node does not serve that directory, and the desktop client does not use
  it.

## Runtime dependencies (not distributed here)

- **libVLC 4 / VLC** (LGPL-2.1+ libraries, GPL-2.0+ application): the desktop
  client links a pinned libVLC 4 built by `scripts/build-libvlc.sh` (commit
  `112cf6260aecf04b15ca3b5f0b622e4518693d26`). Video is drawn as an OpenGL
  texture in a GTK 3 `GtkGLArea` on the display the session already opened.
  This linkage is why the client is distributed under GPL-3.0-or-later.
- **FFmpeg**: the node invokes the system `ffmpeg` and `ffprobe` binaries for
  HLS segmentation and transcoding. The desktop build also compiles FFmpeg
  n7.1.1 into `.deps/` when the host has no FFmpeg development libraries, so
  libVLC can decode. FFmpeg's license depends on how it is built (LGPL-2.1+
  or GPL-2+). The `.deps` copy is a build artifact and is not committed.
- **GTK 3**, **iroh**, **iroh-blobs**, **tokio**, **axum**, **rusqlite**
  (bundled SQLite, public domain), **chacha20poly1305**, **blake3** and other
  crates: see their respective licenses via Cargo.

To generate a full dependency license report:

```bash
cargo install cargo-license
cargo license                                  # node
(cd client/src-tauri && cargo license)         # desktop client
```

## Test fixtures

Fixture provenance is documented in [sim/fixtures/README.md](sim/fixtures/README.md).
No third-party media is included.
