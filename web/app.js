(() => {
  const app = document.getElementById("app");
  const searchEl = document.getElementById("search");
  const uploadModal = document.getElementById("upload-modal");
  const nodeDrawer = document.getElementById("node-drawer");
  const pillPeers = document.getElementById("pill-peers");
  const pillRatio = document.getElementById("pill-ratio");

  // Control token: open the page once with ?token=<contents of data-dir/control.token>.
  // It is kept in sessionStorage and stripped from the address bar.
  const qs = new URLSearchParams(location.search);
  if (qs.get("token")) {
    sessionStorage.setItem("graft_token", qs.get("token"));
    history.replaceState(null, "", location.pathname + location.hash);
  }
  const token = () => sessionStorage.getItem("graft_token") || "";
  // Players and <img> cannot send our bearer header, so media URLs carry it.
  const media = (path) => `${path}?token=${encodeURIComponent(token())}`;

  let feedKind = "all";
  let nodeCache = null;
  let activeHls = null;

  function loadScript(src) {
    return new Promise((resolve, reject) => {
      const existing = document.querySelector(`script[src="${src}"]`);
      if (existing && window.Hls) {
        resolve();
        return;
      }
      const s = document.createElement("script");
      s.src = src;
      s.async = true;
      s.onload = () => resolve();
      s.onerror = () => reject(new Error("failed to load " + src));
      document.head.appendChild(s);
    });
  }

  async function ensureHls() {
    if (window.Hls) return window.Hls;
    await loadScript("/hls.min.js");
    if (!window.Hls) throw new Error("hls.js loaded but window.Hls is missing");
    return window.Hls;
  }

  function short(s, n = 8) {
    if (!s) return "";
    if (s.length <= n + 5) return s;
    return s.slice(0, n) + "…" + s.slice(-4);
  }

  function route() {
    const hash = location.hash.replace(/^#/, "") || "/";
    const parts = hash.split("/").filter(Boolean);
    if (parts[0] === "watch" && parts[1]) {
      renderWatch(parts[1]);
    } else {
      renderFeed();
    }
  }

  async function api(path, opts) {
    const res = await fetch(path, {
      ...opts,
      headers: { ...((opts && opts.headers) || {}), Authorization: `Bearer ${token()}` },
    });
    const text = await res.text();
    let data;
    try {
      data = text ? JSON.parse(text) : null;
    } catch {
      throw new Error(text || res.statusText);
    }
    if (!res.ok) throw new Error((data && data.error) || text || res.statusText);
    return data;
  }

  async function refreshNode() {
    try {
      nodeCache = await api("/api/node");
      pillPeers.textContent = String(nodeCache.peer_count || 0);
      const r = nodeCache.ratio;
      pillRatio.textContent =
        !isFinite(r) ? "∞" : r >= 10 ? r.toFixed(1) : r.toFixed(2);
    } catch (_) {
      /* ignore */
    }
  }

  async function renderFeed() {
    const q = searchEl.value.trim();
    app.innerHTML = `<section class="shell">
      <div class="tabs">
        ${["all", "video", "site", "pinned"]
          .map(
            (k) =>
              `<button type="button" class="tab ${
                feedKind === k ? "active" : ""
              }" data-kind="${k}">${
                k === "video" ? "Videos" : k === "site" ? "Sites" : k[0].toUpperCase() + k.slice(1)
              }</button>`
          )
          .join("")}
      </div>
      <div id="feed" class="grid"></div>
      <div id="empty" class="empty hidden"><strong>Nothing here yet</strong>Upload a video to seed your library.</div>
    </section>`;
    app.querySelectorAll(".tab").forEach((btn) => {
      btn.addEventListener("click", () => {
        feedKind = btn.dataset.kind;
        renderFeed();
      });
    });
    const feed = document.getElementById("feed");
    const empty = document.getElementById("empty");
    try {
      const items = await api(
        `/api/feed?kind=${encodeURIComponent(feedKind)}&q=${encodeURIComponent(q)}`
      );
      feed.innerHTML = "";
      if (!items.length) {
        empty.classList.remove("hidden");
        return;
      }
      empty.classList.add("hidden");
      for (const item of items) {
        const a = document.createElement("a");
        a.href = `#/watch/${item.id}`;
        a.className = `card ${item.moderation_state || ""}`;
        const art = document.createElement("div");
        art.className = "card__art";
        const kind = item.type || item.kind;
        if (item.thumbnail_hash && kind === "video") {
          const img = document.createElement("img");
          img.className = "thumb";
          img.alt = "";
          img.loading = "lazy";
          img.src = media(`/graft/${item.id}/thumb.jpg`);
          img.onerror = () => img.remove();
          art.appendChild(img);
        }
        const badge = document.createElement("span");
        badge.className =
          "badge" +
          (item.moderation_state === "paused" || item.moderation_state === "revoked"
            ? " warn"
            : "");
        badge.textContent =
          item.moderation_state === "paused" || item.moderation_state === "revoked"
            ? item.moderation_state
            : kind;
        art.appendChild(badge);
        const meta = document.createElement("div");
        meta.className = "card__meta";
        meta.innerHTML = `<p class="card__title"></p><p class="card__sub"></p>`;
        meta.querySelector(".card__title").textContent = item.title || item.id;
        meta.querySelector(".card__sub").textContent = `${short(
          item.creator_pubkey
        )} · ${item.peer_count} peers`;
        a.appendChild(art);
        a.appendChild(meta);
        feed.appendChild(a);
      }
    } catch (err) {
      empty.classList.remove("hidden");
      empty.innerHTML = `<strong>Could not load feed</strong>${String(err)}`;
    }
  }

  function renderComment(c, item, depth = 0) {
    const div = document.createElement("div");
    div.className = "comment" + (c.hidden ? " hidden" : "");
    div.innerHTML = `
      <div class="comment__meta">${short(c.author_pubkey)} · ${new Date(
        c.ts_ms
      ).toLocaleString()} · ▲ ${Math.round(c.upvotes || 0)}${
        c.hidden ? " · hidden" : ""
      }</div>
      <p class="comment__body"></p>
      <div class="comment__actions">
        <button type="button" data-act="reply">Reply</button>
        <button type="button" data-act="upvote">Upvote</button>
        <button type="button" data-act="spam">Flag spam</button>
        ${item.is_creator ? `<button type="button" data-act="hide">Hide</button>` : ""}
      </div>
      <div class="replies"></div>`;
    div.querySelector(".comment__body").textContent = c.body;
    div.querySelectorAll("button").forEach((btn) => {
      btn.addEventListener("click", async () => {
        try {
          if (btn.dataset.act === "reply") {
            const body = prompt("Reply:");
            if (!body) return;
            await api(`/api/item/${item.id}/comment`, {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({ body, parent_msg_hash: c.msg_hash }),
            });
            renderWatch(item.id);
          } else if (btn.dataset.act === "upvote") {
            await api(`/api/item/${item.id}/comment/${c.msg_hash}/vote`, {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({ action: "upvote" }),
            });
            renderWatch(item.id);
          } else if (btn.dataset.act === "spam") {
            await api(`/api/item/${item.id}/comment/${c.msg_hash}/vote`, {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({ action: "flag_spam" }),
            });
            renderWatch(item.id);
          } else if (btn.dataset.act === "hide") {
            await api(`/api/item/${item.id}/comment/${c.msg_hash}/hide`, {
              method: "POST",
            });
            renderWatch(item.id);
          }
        } catch (err) {
          alert(String(err));
        }
      });
    });
    const replies = div.querySelector(".replies");
    (c.replies || []).forEach((r) => replies.appendChild(renderComment(r, item, depth + 1)));
    return div;
  }

  async function renderWatch(id) {
    app.innerHTML = `<section class="watch-shell"><p class="muted">Loading…</p></section>`;
    try {
      const item = await api(`/api/item/${encodeURIComponent(id)}`);
      const blocked = !item.playback_allowed || item.moderation_state !== "active";
      const kind = item.type || item.kind;
      const poster =
        item.thumbnail_hash && kind === "video"
          ? media(`/graft/${item.id}/thumb.jpg`)
          : "";
      app.innerHTML = `
        <section class="watch-shell">
          <div class="player-wrap">
            <video id="v" controls playsinline preload="auto"></video>
            <button type="button" class="poster-cover ${poster ? "" : "hidden"}" id="poster-cover" aria-label="Play video">
              ${poster ? `<img src="${poster}" alt=""/>` : ""}
              <span class="poster-cover__play">▶</span>
            </button>
          </div>
          <p class="playback-status" id="playback-status">Preparing stream…</p>
          <div class="blocked-banner ${blocked ? "" : "hidden"}" id="blocked">
            Playback blocked — content is ${item.moderation_state || "unavailable"}.
          </div>
          <div class="watch-meta">
            <h1></h1>
            <p class="muted" id="sub"></p>
            <p class="desc" id="desc"></p>
            <div class="actions" id="actions"></div>
          </div>
          <section class="comments">
            <h2>Comments</h2>
            <form class="comment-form" id="cform">
              <textarea name="body" rows="3" placeholder="Add a comment" required></textarea>
              <button type="submit" class="btn">Post</button>
            </form>
            <div class="thread" id="thread"></div>
          </section>
        </section>`;
      app.querySelector("h1").textContent = item.title;
      document.getElementById("sub").textContent = `${short(item.creator_pubkey)} · ${
        item.moderation_state
      } · ${item.segment_count} segments`;
      document.getElementById("desc").textContent = item.description || "";
      const actions = document.getElementById("actions");
      const pinBtn = document.createElement("button");
      pinBtn.className = "btn ghost";
      pinBtn.textContent = item.pinned ? "Unpin" : "Pin";
      pinBtn.onclick = async () => {
        await api(`/api/pin/${item.id}`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ pinned: !item.pinned }),
        });
        renderWatch(id);
      };
      actions.appendChild(pinBtn);
      const flagBtn = document.createElement("button");
      flagBtn.className = "btn ghost";
      flagBtn.textContent = "Flag";
      flagBtn.onclick = async () => {
        if (!confirm("Flag this content?")) return;
        await api(`/api/item/${item.id}/flag`, { method: "POST" });
        alert("Flag cast");
        renderWatch(id);
      };
      actions.appendChild(flagBtn);
      if (item.is_vanguard) {
        for (const act of ["pause", "unpause", "revoke"]) {
          const b = document.createElement("button");
          b.className = act === "revoke" ? "btn danger" : "btn ghost";
          b.textContent = act[0].toUpperCase() + act.slice(1);
          b.onclick = async () => {
            await api(`/api/item/${item.id}/vanguard/${act}`, { method: "POST" });
            renderWatch(id);
          };
          actions.appendChild(b);
        }
      }
      const thread = document.getElementById("thread");
      (item.comments || []).forEach((c) => thread.appendChild(renderComment(c, item)));
      document.getElementById("cform").addEventListener("submit", async (e) => {
        e.preventDefault();
        const body = new FormData(e.target).get("body");
        await api(`/api/item/${item.id}/comment`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ body }),
        });
        renderWatch(id);
      });

      if (!blocked && kind === "video") {
        const video = document.getElementById("v");
        const cover = document.getElementById("poster-cover");
        const statusEl = document.getElementById("playback-status");
        const setStatus = (msg, isErr) => {
          statusEl.textContent = msg;
          statusEl.classList.toggle("err", !!isErr);
        };
        const hideCover = () => cover.classList.add("hidden");
        const src = media(`/graft/${item.id}/playlist.m3u8`);

        if (activeHls) {
          try {
            activeHls.destroy();
          } catch (_) {}
          activeHls = null;
        }

        let hlsReady = false;
        const startPlayback = async () => {
          hideCover();
          try {
            await video.play();
            setStatus(
              Number.isFinite(video.duration)
                ? `Playing · ${video.duration.toFixed(1)}s`
                : "Playing"
            );
          } catch (err) {
            if (err && err.name === "NotAllowedError") {
              setStatus("Ready — use the video controls to play");
              return;
            }
            setStatus("play() failed: " + (err && err.message ? err.message : String(err)), true);
          }
        };
        cover.addEventListener("click", () => {
          if (!hlsReady) {
            setStatus("Still loading stream…");
            return;
          }
          startPlayback();
        });

        try {
          const HlsCtor = await ensureHls();
          if (!HlsCtor.isSupported()) {
            if (video.canPlayType("application/vnd.apple.mpegurl")) {
              video.src = src;
              hlsReady = true;
              setStatus("Ready — click the thumbnail to play");
            } else {
              setStatus("This browser cannot play HLS.", true);
            }
            return;
          }

          // Preflight playlist so we surface HTTP errors immediately.
          const pre = await fetch(src, { cache: "no-store" });
          if (!pre.ok) {
            setStatus(`Playlist HTTP ${pre.status}`, true);
            return;
          }
          const body = await pre.text();
          if (!body.includes("#EXTM3U")) {
            setStatus("Playlist response was not HLS", true);
            return;
          }

          const hls = new HlsCtor({
            enableWorker: false,
            lowLatencyMode: false,
          });
          activeHls = hls;
          hls.loadSource(src);
          hls.attachMedia(video);
          const watchdog = setTimeout(() => {
            if (!hlsReady) {
              setStatus("Timed out loading HLS manifest", true);
            }
          }, 8000);
          hls.on(HlsCtor.Events.MANIFEST_PARSED, () => {
            clearTimeout(watchdog);
            hlsReady = true;
            setStatus("Ready — click the thumbnail to play");
          });
          hls.on(HlsCtor.Events.ERROR, (_, data) => {
            if (!data.fatal) return;
            clearTimeout(watchdog);
            const bits = [
              "HLS error",
              data.type,
              data.details,
              data.response && data.response.code
                ? "HTTP " + data.response.code
                : null,
            ].filter(Boolean);
            setStatus(bits.join(" · "), true);
          });
        } catch (err) {
          setStatus(String(err), true);
        }
      } else if (blocked) {
        document.getElementById("playback-status").textContent = "";
      }
    } catch (err) {
      app.innerHTML = `<section class="watch-shell"><p class="muted">${String(
        err
      )}</p><p><a href="#/">← Feed</a></p></section>`;
    }
  }

  function openUpload() {
    uploadModal.hidden = false;
    uploadModal.classList.add("open");
  }
  function closeUpload() {
    uploadModal.classList.remove("open");
    uploadModal.hidden = true;
  }
  function openNode() {
    const body = document.getElementById("node-body");
    const n = nodeCache || {};
    body.innerHTML = `
      <p class="muted">Id</p><p style="word-break:break-all">${n.peer_id || "—"}</p>
      <p class="muted">Region · NAT · Relay</p>
      <p>${n.region || "—"} · ${n.nat_mode || "—"} · ${n.relay_mode || "—"}</p>
      <p class="muted">Reciprocity</p>
      <p>out ${n.bytes_out || 0} / in ${n.bytes_in || 0} · ratio ${
      n.ratio != null && isFinite(n.ratio) ? n.ratio.toFixed(2) : "—"
    }</p>
      <p class="muted">Vanguard</p><p>${n.vanguard ? "yes" : "no"}</p>
      <p class="muted">Peers</p>
      <table class="peer-table"><thead><tr><th>peer</th><th>region</th><th>rtt</th></tr></thead>
      <tbody>${(n.peers || [])
        .map(
          (p) =>
            `<tr><td>${short(p.peer_id, 10)}</td><td>${p.region || "—"}</td><td>${
              p.rtt_ms != null ? p.rtt_ms.toFixed(0) + " ms" : "—"
            }</td></tr>`
        )
        .join("") || "<tr><td colspan=3>No peers</td></tr>"}</tbody></table>`;
    nodeDrawer.hidden = false;
    nodeDrawer.classList.add("open");
  }
  function closeNode() {
    nodeDrawer.classList.remove("open");
    nodeDrawer.hidden = true;
  }

  document.getElementById("btn-upload").onclick = openUpload;
  document.getElementById("upload-cancel").onclick = closeUpload;
  document.getElementById("btn-node").onclick = () => {
    refreshNode().then(openNode);
  };
  document.getElementById("node-close").onclick = closeNode;
  uploadModal.addEventListener("click", (e) => {
    if (e.target === uploadModal) closeUpload();
  });
  nodeDrawer.addEventListener("click", (e) => {
    if (e.target === nodeDrawer) closeNode();
  });

  const drop = document.getElementById("drop");
  const fileInput = document.getElementById("file");
  drop.addEventListener("dragover", (e) => {
    e.preventDefault();
    drop.classList.add("drag");
  });
  drop.addEventListener("dragleave", () => drop.classList.remove("drag"));
  drop.addEventListener("drop", (e) => {
    e.preventDefault();
    drop.classList.remove("drag");
    if (e.dataTransfer.files[0]) fileInput.files = e.dataTransfer.files;
  });

  document.getElementById("upload-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const status = document.getElementById("upload-status");
    status.hidden = false;
    status.className = "upload-status";
    status.textContent = "Chunking & encrypting…";
    const fd = new FormData();
    fd.append("file", fileInput.files[0]);
    fd.append("title", document.getElementById("title").value);
    fd.append("description", document.getElementById("description").value);
    try {
      const data = await api("/api/publish/video", { method: "POST", body: fd });
      status.textContent = "Published.";
      closeUpload();
      location.hash = `#/watch/${data.video_id || data.manifest_hash}`;
    } catch (err) {
      status.className = "upload-status err";
      status.textContent = String(err);
    }
  });

  let searchTimer;
  searchEl.addEventListener("input", () => {
    clearTimeout(searchTimer);
    searchTimer = setTimeout(() => {
      if ((location.hash.replace(/^#/, "") || "/") === "/" || !location.hash.includes("watch")) {
        renderFeed();
      }
    }, 250);
  });

  window.addEventListener("hashchange", route);
  refreshNode();
  setInterval(refreshNode, 10000);
  route();
})();
