# Graft desktop (Tauri v2)

Native desktop client for Graft. Runs an **in-process** Graft node (quota, mesh, publish) with embedded **libVLC** playback. Loopback HTTP is used only for HLS/thumbs for the player — not as a remote “gateway” UI.

## Requirements (Linux)

- Rust toolchain + Tauri 2 GTK deps:
  `sudo dnf install webkit2gtk4.1-devel libsoup3-devel javascriptcoregtk4.1-devel openssl-devel gcc`
- `vlc` runtime + `vlc-devel` for building (`sudo dnf install vlc vlc-devel`)
- Embedded playback uses **libVLC** (decode, audio, subtitles). Frames are drawn in a GTK widget on the session backend, Wayland or X11. The app does not set `GDK_BACKEND`.

```bash
cd client
npm run tauri dev
```

`src-tauri` sets `__NV_DISABLE_EXPLICIT_SYNC=1` and `WEBKIT_DISABLE_DMABUF_RENDERER=1` on Linux. It does not force `GDK_BACKEND`. Optional: `GRAFT_AUTO_WATCH=<content_id>` loads that item’s HLS into the video widget on startup.

App data lives under `~/.local/share/graft-desktop/` (settings + node data dir).

Headless servers still use the `graft` CLI + [`deploy/graft.service`](../deploy/graft.service).

License: GPL-3.0-or-later (libVLC linkage).
