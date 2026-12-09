import "./styles.css";
import {
  api,
  fmtBytes,
  fmtDuration,
  identiconSvg,
  shortId,
  type DesktopSettings,
  type FeedItem,
  type ItemDetail,
  type LibrarySnapshot,
  type NodeStatus,
  type PlayerStats,
  type Route,
} from "./api";

interface AppModel {
  route: Route;
  collapsed: boolean;
  search: string;
  kind: string;
  feed: FeedItem[];
  node: NodeStatus | null;
  item: ItemDetail | null;
  watchId: string | null;
  library: LibrarySnapshot | null;
  settings: DesktopSettings | null;
  gateway: string;
  gatewayToken: string;
  player: PlayerStats | null;
  hud: boolean;
  studioPath: string;
  studioTitle: string;
  studioDesc: string;
  studioTags: string;
  studioBusy: boolean;
  studioMsg: string;
  settingsMsg: string;
  commentDraft: string;
  replyTo: string | null;
  error: string;
}

const state: AppModel = {
  route: "feed",
  collapsed: false,
  search: "",
  kind: "all",
  feed: [],
  node: null,
  item: null,
  watchId: null,
  library: null,
  settings: null,
  gateway: "http://127.0.0.1:7101",
  gatewayToken: "",
  player: null,
  hud: true,
  studioPath: "",
  studioTitle: "",
  studioDesc: "",
  studioTags: "",
  studioBusy: false,
  studioMsg: "",
  settingsMsg: "",
  commentDraft: "",
  replyTo: null,
  error: "",
};

let root: HTMLElement;
let playerTimer: number | null = null;

function fmtRatio(r: number | null | undefined, digits = 2): string {
  return r != null && Number.isFinite(r) ? r.toFixed(digits) : "—";
}

function esc(s: string): string {
  return s
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

/** Loopback media URL; players and <img> cannot send our bearer header. */
function mediaUrl(path: string): string {
  return `${state.gateway}${path}?token=${encodeURIComponent(state.gatewayToken)}`;
}

async function refreshGateway() {
  state.gateway = await api.gatewayBase();
  state.gatewayToken = await api.gatewayToken();
}

async function refreshNode() {
  try {
    state.node = await api.getNode();
    await refreshGateway();
  } catch (e) {
    state.error = String(e);
  }
}

async function refreshFeed() {
  try {
    state.feed = await api.getFeed(state.search, state.kind);
    state.error = "";
  } catch (e) {
    state.error = String(e);
    state.feed = [];
  }
}

async function openWatch(id: string) {
  state.route = "watch";
  state.watchId = id;
  try {
    state.item = await api.getItem(id);
    const url = mediaUrl(`/graft/${id}/playlist.m3u8`);
    try {
      await api.playerAttachWindow();
    } catch {
      /* XID may already be set */
    }
    await api.playerLoad(url);
    startPlayerPoll();
    state.error = "";
  } catch (e) {
    state.error = String(e);
  }
  render();
  syncPlayerBounds();
}

function startPlayerPoll() {
  stopPlayerPoll();
  playerTimer = window.setInterval(async () => {
    if (state.route !== "watch") return;
    try {
      state.player = await api.playerStats();
      const hud = document.querySelector("[data-hud]");
      const seek = document.querySelector<HTMLInputElement>("[data-seek]");
      const time = document.querySelector("[data-time]");
      if (hud) hud.innerHTML = renderHudInner();
      if (seek && state.player.duration) {
        seek.max = String(state.player.duration);
        seek.value = String(state.player.time_pos ?? 0);
      }
      if (time) {
        time.textContent = `${fmtDuration(state.player.time_pos)} / ${fmtDuration(state.player.duration)}`;
      }
    } catch {
      /* player may still be opening */
    }
  }, 500);
}

function stopPlayerPoll() {
  if (playerTimer != null) {
    clearInterval(playerTimer);
    playerTimer = null;
  }
}

function syncPlayerBounds() {
  const el = document.querySelector<HTMLElement>("[data-player-viewport]");
  if (!el) return;
  const r = el.getBoundingClientRect();
  const dpr = window.devicePixelRatio || 1;
  void api.playerSetBounds(
    Math.round(r.left * dpr),
    Math.round(r.top * dpr),
    Math.max(2, Math.round(r.width * dpr)),
    Math.max(2, Math.round(r.height * dpr)),
  );
}

function bindPlayerViewport() {
  const el = document.querySelector("[data-player-viewport]");
  if (!el) return;
  syncPlayerBounds();
  const ro = new ResizeObserver(() => syncPlayerBounds());
  ro.observe(el);
  window.addEventListener("resize", syncPlayerBounds, { once: false });
}

function renderHudInner(): string {
  const p = state.player;
  const n = state.node;
  const item = state.item;
  const feedPeer =
    state.feed.find((f) => f.id === state.watchId)?.peer_count ?? "—";
  return [
    `codec ${esc(String(p?.video_codec ?? "—"))}`,
    `res ${p?.width ?? "—"}×${p?.height ?? "—"}`,
    `drop ${p?.dropped_frames ?? 0}`,
    `buf ${p?.buffer_secs != null ? Number(p.buffer_secs).toFixed(1) : "—"}s`,
    `peers ${feedPeer}`,
    `ratio ${fmtRatio(n?.ratio)}`,
    `mod ${esc(item?.moderation_state ?? "—")}`,
    `vanguard ${item?.is_vanguard ? "yes" : "no"}`,
  ]
    .map((x) => `<span>${x}</span>`)
    .join("");
}

function renderComments(nodes: ItemDetail["comments"], depth = 0): string {
  return nodes
    .map((c) => {
      if (c.hidden) return "";
      return `<div class="comment" style="margin-left:${depth * 12}px">
        <div class="meta-row">${identiconSvg(c.author_pubkey)} <span class="mono">${esc(shortId(c.author_pubkey))}</span>
          <span>· ${c.upvotes} ↑</span></div>
        <div>${esc(c.body)}</div>
        <div class="actions">
          <button data-act="vote" data-hash="${esc(c.msg_hash)}" data-vote="up">Up</button>
          <button data-act="reply" data-hash="${esc(c.msg_hash)}">Reply</button>
          <button data-act="hide" data-hash="${esc(c.msg_hash)}">Hide</button>
        </div>
        ${renderComments(c.replies || [], depth + 1)}
      </div>`;
    })
    .join("");
}

function renderFeed(): string {
  if (!state.feed.length) {
    return `<div class="empty">No items in the feed yet. Join peers or publish from Studio.</div>`;
  }
  return `<div class="feed-grid">${state.feed
    .map((item) => {
      const thumb = item.thumbnail_hash
        ? mediaUrl(`/graft/${item.id}/thumb.jpg`)
        : "";
      return `<article class="card" data-open="${esc(item.id)}">
        <div class="thumb">
          ${thumb ? `<img src="${esc(thumb)}" alt="" loading="lazy" />` : ""}
          <span class="badge mod">${esc(item.moderation_state || item.type)}</span>
          <span class="badge duration">${fmtDuration(item.duration_secs)}</span>
        </div>
        <div class="card-body">
          <h3>${esc(item.title || "Untitled")}</h3>
          <div class="meta-row">
            ${identiconSvg(item.creator_pubkey)}
            <span class="mono">${esc(shortId(item.creator_pubkey))}</span>
            <span>· ${item.peer_count} peers</span>
          </div>
        </div>
      </article>`;
    })
    .join("")}</div>`;
}

function renderWatch(): string {
  const item = state.item;
  if (!item) {
    return `<div class="empty">Select a video from Feed.</div>`;
  }
  const paused = state.player?.pause ?? true;
  return `<div class="theater">
    <div class="theater-main">
      <div class="player-shell">
        <div class="player-viewport" data-player-viewport aria-label="Video"></div>
      </div>
      <div class="player-controls">
        <button data-act="toggle">${paused ? "Play" : "Pause"}</button>
        <button data-act="seek-rel" data-d="-10">−10s</button>
        <input data-seek type="range" min="0" max="${state.player?.duration ?? 100}" value="${state.player?.time_pos ?? 0}" step="0.1" />
        <span data-time class="mono">${fmtDuration(state.player?.time_pos)} / ${fmtDuration(state.player?.duration)}</span>
        <button data-act="seek-rel" data-d="10">+10s</button>
        <label>Vol <input data-vol type="range" min="0" max="130" value="${state.player?.volume ?? 100}" /></label>
        <button data-act="mute">${state.player?.mute ? "Unmute" : "Mute"}</button>
        <select data-speed>
          ${[0.5, 0.75, 1, 1.25, 1.5, 2].map((s) => `<option value="${s}" ${Number(state.player?.speed ?? 1) === s ? "selected" : ""}>${s}×</option>`).join("")}
        </select>
        <button data-act="fs">Fullscreen</button>
        <button data-act="toggle-hud">${state.hud ? "Hide HUD" : "Show HUD"}</button>
      </div>
      ${state.hud ? `<div class="hud" data-hud>${renderHudInner()}</div>` : ""}
      <div class="panel">
        <h2>${esc(item.title)}</h2>
        <div class="meta-row">${identiconSvg(item.creator_pubkey)} <span class="mono">${esc(shortId(item.creator_pubkey, 12))}</span>
          <span>· ${esc(item.moderation_state)}</span></div>
        <p>${esc(item.description || "")}</p>
        <div class="actions">
          <button data-act="pin">Pin storage</button>
          <button data-act="unpin">Unpin</button>
          <button data-act="ticket">Copy ticket</button>
          <button class="danger" data-act="flag">Flag</button>
          ${item.is_vanguard ? `<button data-act="vg" data-v="approve">Approve</button><button data-act="vg" data-v="reject">Reject</button><button data-act="vg" data-v="quarantine">Quarantine</button>` : ""}
        </div>
      </div>
      <div class="panel">
        <h3>Comments</h3>
        <div class="comments">${renderComments(item.comments || [])}</div>
        <div class="form-grid" style="margin-top:0.75rem">
          ${state.replyTo ? `<div class="meta-row">Replying to <span class="mono">${esc(shortId(state.replyTo))}</span> <button data-act="clear-reply">Cancel</button></div>` : ""}
          <textarea data-comment rows="3" placeholder="Write a comment…">${esc(state.commentDraft)}</textarea>
          <button class="primary" data-act="post-comment">Post</button>
        </div>
      </div>
    </div>
    <aside class="side-rail">
      <div class="panel">
        <h3>Stream / Swarm</h3>
        <div class="mono" style="display:grid;gap:0.35rem">
          <div>node ${esc(shortId(state.node?.peer_id ?? "", 10))}</div>
          <div>peers ${state.node?.peer_count ?? 0}</div>
          <div>ratio ${fmtRatio(state.node?.ratio)}</div>
          <div>in ${fmtBytes(state.node?.bytes_in ?? 0)}</div>
          <div>out ${fmtBytes(state.node?.bytes_out ?? 0)}</div>
          <div>segments ${item.segment_count}</div>
        </div>
      </div>
      <div class="panel">
        <h3>Up next</h3>
        ${state.feed
          .filter((f) => f.id !== item.id)
          .slice(0, 8)
          .map(
            (f) => `<button class="ghost" style="width:100%;text-align:left;margin-bottom:0.25rem" data-open="${esc(f.id)}">
              ${esc(f.title || "Untitled")}<br/><span class="mono">${f.peer_count} peers</span>
            </button>`,
          )
          .join("") || `<div class="empty">Nothing queued</div>`}
      </div>
    </aside>
  </div>`;
}

function renderLibrary(): string {
  const lib = state.library;
  if (!lib) return `<div class="empty">Loading library…</div>`;
  const pct =
    lib.quota_bytes > 0
      ? Math.min(100, (100 * lib.used_bytes) / lib.quota_bytes)
      : 0;
  const pinned = lib.items.filter((i) => i.storage_pinned);
  const cached = lib.items.filter((i) => !i.storage_pinned);
  const row = (i: (typeof lib.items)[0]) =>
    `<tr>
      <td>${esc(i.title || i.id)}</td>
      <td class="mono">${esc(shortId(i.manifest_hash))}</td>
      <td>${fmtBytes(i.size_bytes)}</td>
      <td>${i.storage_pinned ? "pinned" : "cached"}</td>
      <td class="actions">
        ${
          i.storage_pinned
            ? `<button data-act="unpin-lib" data-id="${esc(i.id)}">Unpin</button>`
            : `<button data-act="pin-lib" data-id="${esc(i.id)}">Pin</button>`
        }
        <button data-open="${esc(i.id)}">Open</button>
      </td>
    </tr>`;
  return `<div class="panel" style="margin-bottom:1rem">
      <h2>Storage quota</h2>
      <div class="quota"><span style="width:${pct}%"></span></div>
      <div class="meta-row" style="margin-top:0.5rem">${fmtBytes(lib.used_bytes)} / ${fmtBytes(lib.quota_bytes)}</div>
    </div>
    <div class="panel" style="margin-bottom:1rem">
      <h3>Pinned (${pinned.length})</h3>
      <table class="table"><thead><tr><th>Title</th><th>Manifest</th><th>Size</th><th>State</th><th></th></tr></thead>
      <tbody>${pinned.map(row).join("") || `<tr><td colspan="5">No pins</td></tr>`}</tbody></table>
    </div>
    <div class="panel">
      <h3>Cached (${cached.length})</h3>
      <table class="table"><thead><tr><th>Title</th><th>Manifest</th><th>Size</th><th>State</th><th></th></tr></thead>
      <tbody>${cached.map(row).join("") || `<tr><td colspan="5">No cache entries</td></tr>`}</tbody></table>
    </div>`;
}

function renderStudio(): string {
  return `<div class="form-grid">
    <div class="dropzone ${state.studioPath ? "drag" : ""}" data-drop>
      ${
        state.studioPath
          ? `<span class="mono">${esc(state.studioPath)}</span>`
          : "Drop a video here, or pick a file"
      }
      <div style="margin-top:0.75rem"><button data-act="pick">Choose file</button></div>
    </div>
    <label>Title<input data-studio="title" value="${esc(state.studioTitle)}" /></label>
    <label>Description<textarea data-studio="desc" rows="4">${esc(state.studioDesc)}</textarea></label>
    <label>Tags<input data-studio="tags" value="${esc(state.studioTags)}" placeholder="comma,separated" /></label>
    <button class="primary" data-act="publish" ${state.studioBusy || !state.studioPath ? "disabled" : ""}>
      ${state.studioBusy ? "Publishing…" : "Publish"}
    </button>
    ${state.studioMsg ? `<div class="mono">${esc(state.studioMsg)}</div>` : ""}
  </div>`;
}

function renderNode(): string {
  const n = state.node;
  if (!n) return `<div class="empty">Waiting for node…</div>`;
  return `<div class="panel" style="margin-bottom:1rem">
      <h2>This node</h2>
      <div class="mono" style="display:grid;gap:0.35rem;grid-template-columns:repeat(auto-fit,minmax(200px,1fr))">
        <div>id ${esc(shortId(n.peer_id, 12))}</div>
        <div>region ${esc(n.region)}</div>
        <div>nat ${esc(n.nat_mode)}</div>
        <div>relay ${esc(n.relay_mode)}</div>
        <div>vanguard ${n.vanguard ? "yes" : "no"}</div>
        <div>seeding ${n.seeding_paused ? "paused" : "active"}</div>
        <div>ratio ${fmtRatio(n.ratio, 3)}</div>
        <div>storage ${fmtBytes(n.used_bytes)} / ${fmtBytes(n.quota_bytes)}</div>
      </div>
      <div class="actions" style="margin-top:0.75rem">
        <button data-act="toggle-seed">${n.seeding_paused ? "Resume seeding" : "Pause seeding"}</button>
        <button data-act="ticket">Copy ticket</button>
        <button data-act="restart">Restart node</button>
      </div>
    </div>
    <div class="panel">
      <h3>Peers (${n.peers?.length ?? 0})</h3>
      <table class="table">
        <thead><tr><th>Peer</th><th>Region</th><th>RTT</th></tr></thead>
        <tbody>
          ${(n.peers || [])
            .map(
              (p) => `<tr>
              <td class="mono">${esc(shortId(String(p.peer_id || p.id || ""), 12))}</td>
              <td>${esc(String(p.region ?? "—"))}</td>
              <td class="mono">${p.rtt_ms != null ? `${Number(p.rtt_ms).toFixed(1)} ms` : "—"}</td>
            </tr>`,
            )
            .join("") || `<tr><td colspan="3">No peers yet</td></tr>`}
        </tbody>
      </table>
    </div>`;
}

function opt(value: string, label: string, current: string): string {
  return `<option value="${esc(value)}" ${current === value ? "selected" : ""}>${esc(label)}</option>`;
}

function renderSettings(): string {
  const s = state.settings;
  if (!s) return `<div class="empty">Loading settings…</div>`;
  const nat = s.nat === "public" ? "public" : "cgnat";
  const region = ["na-east", "na-west", "eu", "apac"].includes(s.region)
    ? s.region
    : "na-east";
  let hwNorm = s.hwdec;
  if (hwNorm === "auto" || hwNorm === "auto-safe" || hwNorm === "cuda") hwNorm = "any";
  if (hwNorm === "no") hwNorm = "none";
  if (!["any", "nvdec", "vaapi", "vdpau", "none"].includes(hwNorm)) hwNorm = "any";
  return `<div class="form-grid">
    <label>Bootstrap tickets (one per line)<textarea data-set="bootstrap_peers" rows="4">${esc(s.bootstrap_peers.join("\n"))}</textarea></label>
    <p class="field-help">Paste a VPS EndpointTicket (starts with <span class="mono">endpoint…</span>), not an IP. Example: <span class="mono">./deploy/fetch-vps-ticket.sh vps</span></p>
    <label>Quota (MB)<input data-set="quota_mb" type="number" value="${s.quota_mb}" /></label>
    <label>NAT
      <select data-set="nat">
        ${opt("cgnat", "CGNAT (home / carrier NAT — use Tailscale or relay)", nat)}
        ${opt("public", "Public (direct dials OK)", nat)}
      </select>
    </label>
    <label>Region
      <select data-set="region">
        ${opt("na-east", "North America (East)", region)}
        ${opt("na-west", "North America (West)", region)}
        ${opt("eu", "Europe", region)}
        ${opt("apac", "Asia Pacific", region)}
      </select>
    </label>
    <label>Hardware decode (libVLC)
      <select data-set="hwdec">
        ${opt("any", "Auto (any)", hwNorm)}
        ${opt("nvdec", "NVIDIA NVDEC", hwNorm)}
        ${opt("vaapi", "VA-API (Intel/AMD)", hwNorm)}
        ${opt("vdpau", "VDPAU", hwNorm)}
        ${opt("none", "Software only", hwNorm)}
      </select>
    </label>
    <label>Reachable IP<input data-set="advertise" value="${esc(s.advertise)}" /></label>
    <p class="field-help">IP peers use to dial you (QUIC). On home/CGNAT use your Tailscale IP; 127.0.0.1 only works for local-only.</p>
    <label>Max debt bytes<input data-set="max_debt_bytes" type="number" value="${s.max_debt_bytes}" /></label>
    <label><input data-set="work_first" type="checkbox" ${s.work_first ? "checked" : ""} /> Work-first reciprocity</label>
    <label><input data-set="notifications" type="checkbox" ${s.notifications ? "checked" : ""} /> Desktop notifications</label>
    <label><input data-set="tray_enabled" type="checkbox" ${s.tray_enabled ? "checked" : ""} /> Tray enabled</label>
    <div class="actions">
      <button class="primary" data-act="save-settings">Save</button>
      <button data-act="restart">Restart node</button>
    </div>
    ${state.settingsMsg ? `<div class="settings-msg mono">${esc(state.settingsMsg)}</div>` : ""}
  </div>`;
}

function routeTitle(): string {
  switch (state.route) {
    case "feed":
      return "Feed";
    case "watch":
      return "Watch";
    case "library":
      return "Library & Pins";
    case "studio":
      return "Studio";
    case "node":
      return "Node & Mesh";
    case "settings":
      return "Settings";
  }
}

function renderMain(): string {
  switch (state.route) {
    case "feed":
      return renderFeed();
    case "watch":
      return renderWatch();
    case "library":
      return renderLibrary();
    case "studio":
      return renderStudio();
    case "node":
      return renderNode();
    case "settings":
      return renderSettings();
  }
}

function render() {
  const peers = state.node?.peer_count ?? 0;
  const ratio = fmtRatio(state.node?.ratio);
  root.innerHTML = `
  <div class="shell ${state.collapsed ? "collapsed" : ""}">
    <aside class="sidebar">
      <div class="brand">
        <div style="display:flex;align-items:center;gap:0.55rem">
          <span class="mark"></span>
          <h1>Graft</h1>
        </div>
        <button class="ghost" data-act="collapse" title="Collapse">☰</button>
      </div>
      <nav class="nav">
        ${(["feed", "watch", "library", "studio", "node", "settings"] as Route[])
          .map(
            (r) =>
              `<button class="${state.route === r ? "active" : ""}" data-route="${r}">${r[0].toUpperCase()}${r.slice(1)}</button>`,
          )
          .join("")}
      </nav>
      <div class="status-line">
        <span><span class="label">peers </span><span class="mono">${peers}</span></span>
        <span><span class="label">ratio </span><span class="mono">${ratio}</span></span>
        <span class="mono">${state.node?.seeding_paused ? "seed:paused" : "seed:on"}</span>
      </div>
    </aside>
    <section class="main">
      <div class="topbar">
        <strong style="letter-spacing:0.08em;text-transform:uppercase;font-size:12px;color:var(--text-dim)">${routeTitle()}</strong>
        ${
          state.route === "feed"
            ? `<input type="search" placeholder="Search feed" value="${esc(state.search)}" data-search />
               <div class="filters">
                 ${["all", "video", "site"]
                   .map(
                     (k) =>
                       `<button class="${state.kind === k ? "active" : ""}" data-kind="${k}">${k}</button>`,
                   )
                   .join("")}
               </div>`
            : ""
        }
        ${state.error ? `<span style="color:var(--danger)">${esc(state.error)}</span>` : ""}
      </div>
      <div class="content">${renderMain()}</div>
    </section>
  </div>`;
  bind();
}

function readSettingsFromDom(): DesktopSettings {
  const s = state.settings!;
  const get = (k: string) =>
    document.querySelector<
      HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement
    >(`[data-set="${k}"]`);
  const bootstrap = (get("bootstrap_peers")?.value || "")
    .split("\n")
    .map((x) => x.trim())
    .filter(Boolean);
  return {
    ...s,
    gateway_base: s.gateway_base,
    bootstrap_peers: bootstrap,
    quota_mb: Number(get("quota_mb")?.value || s.quota_mb),
    advertise: get("advertise")?.value || s.advertise,
    nat: get("nat")?.value || s.nat,
    region: get("region")?.value || s.region,
    hwdec: get("hwdec")?.value || s.hwdec,
    max_debt_bytes: Number(get("max_debt_bytes")?.value || s.max_debt_bytes),
    work_first: Boolean(
      (get("work_first") as HTMLInputElement | null)?.checked,
    ),
    notifications: Boolean(
      (get("notifications") as HTMLInputElement | null)?.checked,
    ),
    tray_enabled: Boolean(
      (get("tray_enabled") as HTMLInputElement | null)?.checked,
    ),
  };
}

function bind() {
  root.querySelectorAll("[data-route]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      const route = (btn as HTMLElement).dataset.route as Route;
      if (state.route === "watch" && route !== "watch") {
        stopPlayerPoll();
        try {
          await api.playerStop();
        } catch {
          /* ok */
        }
      }
      state.route = route;
      if (route === "feed") await refreshFeed();
      if (route === "library") {
        try {
          state.library = await api.getLibrary();
        } catch (e) {
          state.error = String(e);
        }
      }
      if (route === "settings") {
        try {
          state.settings = await api.getSettings();
        } catch (e) {
          state.error = String(e);
        }
      }
      if (route === "node") await refreshNode();
      render();
    });
  });

  root.querySelectorAll("[data-open]").forEach((card) => {
    card.addEventListener("click", () => {
      const id = (card as HTMLElement).dataset.open!;
      void openWatch(id);
    });
  });

  root.querySelectorAll("[data-kind]").forEach((btn) => {
    btn.addEventListener("click", async () => {
      state.kind = (btn as HTMLElement).dataset.kind || "all";
      await refreshFeed();
      render();
    });
  });

  const search = root.querySelector<HTMLInputElement>("[data-search]");
  search?.addEventListener("change", async () => {
    state.search = search.value;
    await refreshFeed();
    render();
  });

  root.querySelector("[data-act=collapse]")?.addEventListener("click", () => {
    state.collapsed = !state.collapsed;
    render();
  });

  root.querySelector("[data-act=toggle]")?.addEventListener("click", async () => {
    await api.playerToggle();
  });
  root.querySelectorAll("[data-act=seek-rel]").forEach((b) => {
    b.addEventListener("click", async () => {
      const d = Number((b as HTMLElement).dataset.d || 0);
      await api.playerSeekRelative(d);
    });
  });
  root.querySelector<HTMLInputElement>("[data-seek]")?.addEventListener(
    "change",
    async (e) => {
      const v = Number((e.target as HTMLInputElement).value);
      await api.playerSeek(v);
    },
  );
  root.querySelector<HTMLInputElement>("[data-vol]")?.addEventListener(
    "input",
    async (e) => {
      await api.playerVolume(Number((e.target as HTMLInputElement).value));
    },
  );
  root.querySelector("[data-act=mute]")?.addEventListener("click", async () => {
    await api.playerMute(!(state.player?.mute ?? false));
  });
  root.querySelector<HTMLSelectElement>("[data-speed]")?.addEventListener(
    "change",
    async (e) => {
      await api.playerSpeed(Number((e.target as HTMLSelectElement).value));
    },
  );
  root.querySelector("[data-act=fs]")?.addEventListener("click", async () => {
    await api.playerFullscreen(true);
  });
  root.querySelector("[data-act=toggle-hud]")?.addEventListener("click", () => {
    state.hud = !state.hud;
    render();
  });

  root.querySelector("[data-act=pin]")?.addEventListener("click", async () => {
    if (!state.watchId) return;
    await api.pinContent(state.watchId);
    state.item = await api.getItem(state.watchId);
    render();
  });
  root.querySelector("[data-act=unpin]")?.addEventListener("click", async () => {
    if (!state.watchId) return;
    await api.unpinContent(state.watchId);
    state.item = await api.getItem(state.watchId);
    render();
  });
  root.querySelectorAll("[data-act=pin-lib]").forEach((b) => {
    b.addEventListener("click", async (e) => {
      e.stopPropagation();
      const id = (b as HTMLElement).dataset.id!;
      await api.pinContent(id);
      state.library = await api.getLibrary();
      render();
    });
  });
  root.querySelectorAll("[data-act=unpin-lib]").forEach((b) => {
    b.addEventListener("click", async (e) => {
      e.stopPropagation();
      const id = (b as HTMLElement).dataset.id!;
      await api.unpinContent(id);
      state.library = await api.getLibrary();
      render();
    });
  });
  root.querySelectorAll("[data-act=ticket]").forEach((b) => {
    b.addEventListener("click", async () => {
      const t = await api.copyTicket();
      state.error = t ? "Ticket copied" : "No ticket";
      render();
    });
  });
  root.querySelector("[data-act=flag]")?.addEventListener("click", async () => {
    if (!state.watchId) return;
    await api.flagItem(state.watchId);
    state.item = await api.getItem(state.watchId);
    render();
  });
  root.querySelectorAll("[data-act=vg]").forEach((b) => {
    b.addEventListener("click", async () => {
      if (!state.watchId) return;
      const action = (b as HTMLElement).dataset.v!;
      await api.vanguardAction(state.watchId, action);
      state.item = await api.getItem(state.watchId);
      render();
    });
  });
  root.querySelectorAll("[data-act=vote]").forEach((b) => {
    b.addEventListener("click", async () => {
      if (!state.watchId) return;
      const hash = (b as HTMLElement).dataset.hash!;
      const action = (b as HTMLElement).dataset.vote || "up";
      await api.voteComment(state.watchId, hash, action);
      state.item = await api.getItem(state.watchId);
      render();
    });
  });
  root.querySelectorAll("[data-act=hide]").forEach((b) => {
    b.addEventListener("click", async () => {
      if (!state.watchId) return;
      await api.hideComment(state.watchId, (b as HTMLElement).dataset.hash!);
      state.item = await api.getItem(state.watchId);
      render();
    });
  });
  root.querySelectorAll("[data-act=reply]").forEach((b) => {
    b.addEventListener("click", () => {
      state.replyTo = (b as HTMLElement).dataset.hash || null;
      render();
    });
  });
  root.querySelector("[data-act=clear-reply]")?.addEventListener("click", () => {
    state.replyTo = null;
    render();
  });
  root
    .querySelector("[data-act=post-comment]")
    ?.addEventListener("click", async () => {
      if (!state.watchId) return;
      const body =
        root.querySelector<HTMLTextAreaElement>("[data-comment]")?.value || "";
      if (!body.trim()) return;
      await api.postComment(state.watchId, body, state.replyTo || undefined);
      state.commentDraft = "";
      state.replyTo = null;
      state.item = await api.getItem(state.watchId);
      render();
    });

  root.querySelector("[data-act=toggle-seed]")?.addEventListener(
    "click",
    async () => {
      const paused = !(state.node?.seeding_paused ?? false);
      await api.setSeedingPaused(paused);
      await refreshNode();
      render();
    },
  );
  root.querySelector("[data-act=restart]")?.addEventListener("click", async () => {
    try {
      state.settingsMsg = "Restarting node…";
      render();
      await api.restartSidecar();
      await refreshGateway();
      state.settingsMsg = "Node restarted";
      state.error = "";
      if (state.route === "node" || state.route === "settings") await refreshNode();
    } catch (e) {
      state.settingsMsg = String(e);
      state.error = String(e);
    }
    render();
  });

  root.querySelector("[data-act=pick]")?.addEventListener("click", async () => {
    const files = await api.pickFiles();
    if (files[0]) {
      state.studioPath = files[0];
      if (!state.studioTitle) {
        const base = files[0].split(/[/\\]/).pop() || "video";
        state.studioTitle = base.replace(/\.[^.]+$/, "");
      }
      render();
    }
  });
  root.querySelectorAll("[data-studio]").forEach((input) => {
    input.addEventListener("input", () => {
      const key = (input as HTMLElement).dataset.studio;
      const val = (input as HTMLInputElement | HTMLTextAreaElement).value;
      if (key === "title") state.studioTitle = val;
      if (key === "desc") state.studioDesc = val;
      if (key === "tags") state.studioTags = val;
    });
  });
  const drop = root.querySelector("[data-drop]");
  drop?.addEventListener("dragover", (e) => {
    e.preventDefault();
    drop.classList.add("drag");
  });
  drop?.addEventListener("dragleave", () => drop.classList.remove("drag"));
  drop?.addEventListener("drop", (e) => {
    e.preventDefault();
    drop.classList.remove("drag");
    // Tauri file drops need pick dialog; path from browser File is opaque.
    void api.pickFiles().then((files) => {
      if (files[0]) {
        state.studioPath = files[0];
        render();
      }
    });
  });
  root.querySelector("[data-act=publish]")?.addEventListener("click", async () => {
    if (!state.studioPath || state.studioBusy) return;
    state.studioBusy = true;
    state.studioMsg = "Uploading…";
    render();
    try {
      const res = await api.publishVideo(
        state.studioPath,
        state.studioTitle,
        state.studioDesc,
        state.studioTags,
      );
      state.studioMsg = `Published ${JSON.stringify(res)}`;
      if (state.settings?.notifications) {
        await api.notify("Graft", "Publish complete");
      }
      await refreshFeed();
    } catch (e) {
      state.studioMsg = String(e);
    } finally {
      state.studioBusy = false;
      render();
    }
  });

  root
    .querySelector("[data-act=save-settings]")
    ?.addEventListener("click", async () => {
      const next = readSettingsFromDom();
      try {
        state.settingsMsg = "Saving…";
        render();
        state.settings = await api.saveSettings(next);
        state.studioMsg = "";
        try {
          await api.restartSidecar();
          await refreshGateway();
          state.settingsMsg = "Settings saved; node restarted";
          state.error = "";
        } catch (e) {
          state.settingsMsg = `Settings saved, but node restart failed: ${e}`;
          state.error = state.settingsMsg;
        }
      } catch (e) {
        state.settingsMsg = String(e);
        state.error = String(e);
      }
      render();
    });

  if (state.route === "watch") {
    bindPlayerViewport();
  }
}

function onKey(e: KeyboardEvent) {
  if (state.route !== "watch") return;
  const tag = (e.target as HTMLElement)?.tagName;
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return;
  switch (e.key) {
    case " ":
      e.preventDefault();
      void api.playerToggle();
      break;
    case "j":
    case "J":
      void api.playerSeekRelative(-10);
      break;
    case "k":
    case "K":
      void api.playerToggle();
      break;
    case "l":
    case "L":
      void api.playerSeekRelative(10);
      break;
    case "f":
    case "F":
      void api.playerFullscreen(true);
      break;
    case "m":
    case "M":
      void api.playerMute(!(state.player?.mute ?? false));
      break;
    case "ArrowLeft":
      void api.playerSeekRelative(-5);
      break;
    case "ArrowRight":
      void api.playerSeekRelative(5);
      break;
    case "ArrowUp":
      void api.playerVolume(Math.min(130, Number(state.player?.volume ?? 100) + 5));
      break;
    case "ArrowDown":
      void api.playerVolume(Math.max(0, Number(state.player?.volume ?? 100) - 5));
      break;
  }
}

async function boot() {
  root = document.querySelector("#app")!;
  try {
    state.settings = await api.getSettings();
    await refreshGateway();
  } catch {
    /* web preview without tauri */
  }
  await refreshNode();
  await refreshFeed();
  render();
  window.addEventListener("keydown", onKey);
  window.setInterval(() => {
    void refreshNode().then(() => {
      const status = document.querySelector(".status-line");
      if (status && state.node) {
        status.innerHTML = `
          <span><span class="label">peers </span><span class="mono">${state.node.peer_count}</span></span>
          <span><span class="label">ratio </span><span class="mono">${fmtRatio(state.node.ratio)}</span></span>
          <span class="mono">${state.node.seeding_paused ? "seed:paused" : "seed:on"}</span>`;
      }
    });
  }, 5000);
}

boot();
