import { invoke } from "@tauri-apps/api/core";
import {
  isPermissionGranted,
  requestPermission,
  sendNotification,
} from "@tauri-apps/plugin-notification";

export type Route =
  | "feed"
  | "watch"
  | "library"
  | "studio"
  | "node"
  | "settings";

export interface PeerRtt {
  peer_id?: string;
  id?: string;
  nat?: string;
  rtt_ms?: number;
  bytes_in?: number;
  bytes_out?: number;
  balance?: number;
  [key: string]: unknown;
}

export interface NodeStatus {
  peer_id: string;
  region: string;
  nat_mode: string;
  relay_mode: string;
  peers: PeerRtt[];
  bytes_in: number;
  bytes_out: number;
  ratio: number;
  vanguard: boolean;
  peer_count: number;
  seeding_paused: boolean;
  used_bytes: number;
  quota_bytes: number;
}

export interface FeedItem {
  id: string;
  type: string;
  manifest_hash: string;
  title: string;
  description: string;
  creator_pubkey: string;
  peer_count: number;
  moderation_state: string;
  pinned: boolean;
  thumbnail_hash?: string;
  duration_secs?: number;
  created_at_ms: number;
}

export interface CommentNode {
  msg_hash: string;
  parent_msg_hash: string;
  author_pubkey: string;
  body: string;
  ts_ms: number;
  upvotes: number;
  hidden: boolean;
  replies: CommentNode[];
}

export interface ItemDetail {
  id: string;
  type: string;
  manifest_hash: string;
  title: string;
  description: string;
  tags: string[];
  creator_pubkey: string;
  moderation_state: string;
  pinned: boolean;
  playback_allowed: boolean;
  thumbnail_hash?: string;
  duration_secs?: number;
  created_at_ms: number;
  segment_count: number;
  comments: CommentNode[];
  is_vanguard: boolean;
  is_creator: boolean;
}

export interface LibraryItem {
  id: string;
  type: string;
  title: string;
  manifest_hash: string;
  size_bytes: number;
  storage_pinned: boolean;
  feed_pinned: boolean;
}

export interface LibrarySnapshot {
  used_bytes: number;
  quota_bytes: number;
  items: LibraryItem[];
}

export interface PlayerStats {
  pause: boolean | null;
  time_pos: number | null;
  duration: number | null;
  volume: number | null;
  mute: boolean | null;
  speed: number | null;
  video_codec: string | null;
  width: number | null;
  height: number | null;
  dropped_frames: number | null;
  buffer_secs: number | null;
  aid: unknown;
  sid: unknown;
  track_list: unknown;
}

export interface DesktopSettings {
  gateway_base: string;
  bootstrap_peers: string[];
  work_first: boolean;
  quota_mb: number;
  hwdec: string;
  tray_enabled: boolean;
  autostart: boolean;
  notifications: boolean;
  nat: string;
  region: string;
  advertise: string;
  max_debt_bytes: number;
}

export const api = {
  getSettings: () => invoke<DesktopSettings>("get_settings"),
  saveSettings: (settings: DesktopSettings) =>
    invoke<DesktopSettings>("save_settings", { settings }),
  getNode: () => invoke<NodeStatus>("get_node"),
  getStatus: () => invoke<Record<string, unknown>>("get_status"),
  getFeed: (q = "", kind = "all") =>
    invoke<FeedItem[]>("get_feed", { q, kind }),
  getItem: (id: string) => invoke<ItemDetail>("get_item", { id }),
  getLibrary: () => invoke<LibrarySnapshot>("get_library"),
  pinContent: (id: string) => invoke("pin_content", { id }),
  unpinContent: (id: string) => invoke("unpin_content", { id }),
  setSeedingPaused: (paused: boolean) =>
    invoke("set_seeding_paused", { paused }),
  postComment: (id: string, body: string, parent?: string) =>
    invoke("post_comment", { id, body, parent: parent ?? null }),
  flagItem: (id: string) => invoke("flag_item", { id }),
  voteComment: (id: string, msgHash: string, action: string) =>
    invoke("vote_comment", { id, msgHash, action }),
  hideComment: (id: string, msgHash: string) =>
    invoke("hide_comment", { id, msgHash }),
  vanguardAction: (id: string, action: string) =>
    invoke("vanguard_action", { id, action }),
  publishVideo: (
    path: string,
    title: string,
    description: string,
    tags: string,
  ) => invoke("publish_video", { path, title, description, tags }),
  pickFiles: () => invoke<string[]>("pick_files"),
  copyTicket: () => invoke<string>("copy_ticket"),
  gatewayBase: () => invoke<string>("gateway_base"),
  gatewayToken: () => invoke<string>("gateway_token"),
  /** Restart the in-process node (IPC name kept for compatibility). */
  restartSidecar: () => invoke("restart_sidecar"),
  playerLoad: (url: string) => invoke("player_load", { url }),
  playerPlay: () => invoke("player_play"),
  playerPause: () => invoke("player_pause"),
  playerToggle: () => invoke("player_toggle"),
  playerSeek: (seconds: number) => invoke("player_seek", { seconds }),
  playerSeekRelative: (delta: number) =>
    invoke("player_seek_relative", { delta }),
  playerVolume: (volume: number) => invoke("player_volume", { volume }),
  playerMute: (mute: boolean) => invoke("player_mute", { mute }),
  playerSpeed: (speed: number) => invoke("player_speed", { speed }),
  playerFullscreen: (on: boolean) => invoke("player_fullscreen", { on }),
  playerStats: () => invoke<PlayerStats>("player_stats"),
  playerStop: () => invoke("player_stop"),
  playerAttachWindow: () => invoke("player_attach_window"),
  playerSetBounds: (x: number, y: number, w: number, h: number) =>
    invoke("player_set_bounds", { x, y, w, h }),
  notify: async (title: string, body: string) => {
    let granted = await isPermissionGranted();
    if (!granted) {
      const perm = await requestPermission();
      granted = perm === "granted";
    }
    if (granted) sendNotification({ title, body });
  },
};

export function fmtBytes(n: number): string {
  if (!Number.isFinite(n) || n < 0) return "—";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let v = n;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v < 10 && i > 0 ? v.toFixed(1) : Math.round(v)} ${units[i]}`;
}

export function fmtDuration(secs?: number | null): string {
  if (secs == null || !Number.isFinite(secs)) return "—";
  const s = Math.max(0, Math.floor(secs));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const r = s % 60;
  if (h > 0) return `${h}:${String(m).padStart(2, "0")}:${String(r).padStart(2, "0")}`;
  return `${m}:${String(r).padStart(2, "0")}`;
}

export function shortId(id: string, n = 8): string {
  if (!id) return "—";
  return id.length <= n * 2 ? id : `${id.slice(0, n)}…${id.slice(-n)}`;
}

/** Deterministic SVG identicon from a pubkey/hash string. */
export function identiconSvg(seed: string, size = 18): string {
  let h = 2166136261;
  for (let i = 0; i < seed.length; i++) {
    h ^= seed.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  const cells: string[] = [];
  for (let y = 0; y < 5; y++) {
    for (let x = 0; x < 5; x++) {
      const bit = (h >>> ((y * 5 + x) % 31)) & 1;
      if (bit) {
        const mx = Math.min(x, 4 - x);
        cells.push(
          `<rect x="${mx}" y="${y}" width="1" height="1" fill="currentColor"/>`,
          mx !== x
            ? `<rect x="${x}" y="${y}" width="1" height="1" fill="currentColor"/>`
            : "",
        );
      }
    }
  }
  const hue = Math.abs(h) % 360;
  return `<svg class="identicon" viewBox="0 0 5 5" width="${size}" height="${size}" style="color:hsl(${hue} 42% 62%)" xmlns="http://www.w3.org/2000/svg">${cells.join("")}</svg>`;
}
