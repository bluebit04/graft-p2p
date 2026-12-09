# Graft desktop

Native GTK 3 client. The process runs a Graft node and draws libVLC 4 video
into the Watch section. Feed, Library, Studio, Node, and Settings are the rest
of the window. Nothing is loaded from a local web server.

Playback follows the display GTK already opened. The app does not set
`GDK_BACKEND`. Audio, subtitles, speed, and hardware decode stay in libVLC.
The picture is an OpenGL texture in a `GtkGLArea`.

## Build

libVLC 4 is not the system VLC 3 package. Build the pinned copy, then the client:

```bash
# Fedora example
sudo dnf install gtk3-devel openssl-devel gcc meson ninja-build patchelf nasm git

scripts/build-libvlc.sh
cargo build --manifest-path client/src-tauri/Cargo.toml
./target/debug/graft-desktop
```

`scripts/build-libvlc.sh` pins VLC commit
`112cf6260aecf04b15ca3b5f0b622e4518693d26` and, when the system has no FFmpeg
development libraries, builds FFmpeg n7.1.1 into the same `.deps` prefix.

The binary looks for that prefix via its run path. Leave `.deps/` beside the
repo when you run a dev build.

On Linux the process sets `__NV_DISABLE_EXPLICIT_SYNC=1` when it is unset, so
NVIDIA's explicit sync does not stall the GTK GL area. It does not set
`GDK_BACKEND`, `WAYLAND_DISPLAY`, or `DISPLAY`.

App data lives under `~/.local/share/graft-desktop/` (settings and the node
data directory).

`GRAFT_SELF_TEST=1` walks the six sections, plays `sim/fixtures/test.mp4` in
Watch, pauses, seeks, changes volume, and quits. A normal launch stays on Feed
and does not play that clip.

Headless servers still use the `graft` CLI and
[`deploy/graft.service`](../deploy/graft.service).

License: GPL-3.0-or-later (libVLC linkage).
