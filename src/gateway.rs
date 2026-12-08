//! Axum HTTP surfaces.
//!
//! Two listeners with very different trust:
//!
//! * [`serve`] (`--bind:--http-port`, reachable by peers) exposes only a
//!   read-only, sanitized `GET /status` and `POST /connect` for bootstrap
//!   discovery. Nothing here can publish, fetch, audit or read the library.
//! * [`serve_listen`] (`--http-listen`, loopback by default) is the control
//!   plane: JSON API, publishing, HLS decrypt/serve. Every request must pass
//!   [`guard`]: a `Host` allowlist (DNS-rebinding defence), an `Origin`
//!   allowlist (CSRF defence) and a bearer token read from
//!   `<data-dir>/control.token` (mode 0600). Media players that cannot set
//!   headers may use `?token=` on `GET` requests for media paths only.

use std::{
    net::{IpAddr, SocketAddr},
    path::Path as FsPath,
    sync::Arc,
};

use anyhow::{Context, Result};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Multipart, Path, Query, Request, State},
    http::{header, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use bytes::Bytes;
use iroh_blobs::Hash;
use serde::Deserialize;
use serde_json::json;
use tracing::info;

use crate::{
    compute::{self, PublishMeta},
    manifest::HlsManifest,
    p2p::{
        parse_peer_addr, AuditResult, CatalogItem, FetchResult, FeedItem, ItemDetail, LibrarySnapshot,
        Node, NodeApiStatus, NodeStatus, StoragePinResult, TranscodeUploadResult,
    },
};

#[derive(Clone)]
struct AppState {
    node: Arc<Node>,
    /// Control token; appended to playlist URIs so media players stay
    /// authenticated. Empty on the public listener.
    token: Arc<str>,
}

/// Name of the control token file inside the node data directory.
pub const CONTROL_TOKEN_FILE: &str = "control.token";

/// Load the control token from `<data_dir>/control.token`, creating it (32
/// random bytes, hex, mode 0600) if missing or malformed.
pub fn load_or_create_token(data_dir: &FsPath) -> Result<String> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("create data dir {}", data_dir.display()))?;
    let path = data_dir.join(CONTROL_TOKEN_FILE);
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let t = existing.trim();
        if t.len() >= 32 && t.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(t.to_string());
        }
    }
    let raw: [u8; 32] = rand::random();
    let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    write_private(&path, token.as_bytes())?;
    Ok(token)
}

#[cfg(unix)]
fn write_private(path: &FsPath, bytes: &[u8]) -> Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    f.write_all(bytes)?;
    Ok(())
}

#[cfg(not(unix))]
fn write_private(path: &FsPath, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes).with_context(|| format!("write {}", path.display()))
}

/// Request screening for the control plane.
#[derive(Clone)]
struct Guard {
    token_hash: blake3::Hash,
    hosts: Arc<Vec<String>>,
    origins: Arc<Vec<String>>,
}

impl Guard {
    fn new(token: &str, port: u16) -> Self {
        let mut hosts: Vec<String> = ["127.0.0.1", "localhost", "[::1]", "::1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut origins: Vec<String> = [
            format!("http://127.0.0.1:{port}"),
            format!("http://localhost:{port}"),
            format!("http://[::1]:{port}"),
            "tauri://localhost".to_string(),
            "http://tauri.localhost".to_string(),
            "https://tauri.localhost".to_string(),
        ]
        .into();
        // Deployments behind a reverse proxy can extend the allowlists.
        for h in env_list("GRAFT_CONTROL_EXTRA_HOSTS") {
            hosts.push(h.to_ascii_lowercase());
        }
        origins.extend(env_list("GRAFT_CONTROL_EXTRA_ORIGINS"));
        Self {
            token_hash: blake3::hash(token.as_bytes()),
            hosts: Arc::new(hosts),
            origins: Arc::new(origins),
        }
    }

    fn host_allowed(&self, host_header: &str) -> bool {
        let host = host_header.trim().to_ascii_lowercase();
        let name = if let Some(rest) = host.strip_prefix('[') {
            // [::1]:7101
            match rest.split_once(']') {
                Some((v6, _)) => format!("[{v6}]"),
                None => return false,
            }
        } else {
            host.split(':').next().unwrap_or("").to_string()
        };
        self.hosts.iter().any(|h| *h == name)
    }

    fn origin_allowed(&self, origin: &str) -> bool {
        self.origins.iter().any(|o| o == origin)
    }

    fn token_ok(&self, presented: &str) -> bool {
        // blake3::Hash equality is constant-time.
        blake3::hash(presented.as_bytes()) == self.token_hash
    }
}

fn env_list(name: &str) -> Vec<String> {
    std::env::var(name)
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn reject(status: StatusCode, message: &str) -> Response {
    let mut resp = (status, Json(json!({ "error": message }))).into_response();
    if status == StatusCode::UNAUTHORIZED {
        resp.headers_mut()
            .insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
    }
    resp
}

/// Query-string tokens are accepted only for media GETs, where players cannot
/// attach headers.
fn query_token_allowed(method: &Method, path: &str) -> bool {
    matches!(*method, Method::GET | Method::HEAD)
        && (path.starts_with("/graft/") || path.starts_with("/blob/") || path.starts_with("/watch/"))
}

fn query_token(query: Option<&str>) -> Option<&str> {
    query?
        .split('&')
        .find_map(|kv| kv.strip_prefix("token="))
}

async fn guard(State(g): State<Guard>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    // 1. Host allowlist: a DNS-rebinding page reaches us with its own Host.
    match headers.get(header::HOST).and_then(|h| h.to_str().ok()) {
        Some(h) if g.host_allowed(h) => {}
        _ => return reject(StatusCode::FORBIDDEN, "host not allowed"),
    }
    // 2. Origin allowlist: browsers always send Origin on cross-origin and on
    //    non-GET requests. A foreign origin is never acceptable, even with a
    //    valid token. Requests without Origin come from non-browser clients
    //    and must authenticate with the token.
    if let Some(origin) = headers.get(header::ORIGIN) {
        match origin.to_str() {
            Ok(o) if g.origin_allowed(o) => {}
            _ => return reject(StatusCode::FORBIDDEN, "origin not allowed"),
        }
    }
    // 3. Bearer token (the service-info root is the only public path).
    if req.uri().path() == "/" && req.method() == Method::GET {
        return next.run(req).await;
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let presented = bearer.or_else(|| {
        if query_token_allowed(req.method(), req.uri().path()) {
            query_token(req.uri().query())
        } else {
            None
        }
    });
    match presented {
        Some(t) if g.token_ok(t) => next.run(req).await,
        _ => reject(StatusCode::UNAUTHORIZED, "missing or invalid control token"),
    }
}

/// Bound concurrent work on the peer-reachable listener.
async fn shed_load(
    State(sem): State<Arc<tokio::sync::Semaphore>>,
    req: Request,
    next: Next,
) -> Response {
    match sem.try_acquire() {
        Ok(_permit) => next.run(req).await,
        Err(_) => reject(StatusCode::SERVICE_UNAVAILABLE, "busy"),
    }
}

/// Append `?token=` to every URI line of an HLS playlist so players that fetch
/// segments without our headers stay authenticated.
fn tokenize_playlist(body: String, token: &str) -> String {
    if token.is_empty() {
        return body;
    }
    let mut out = String::with_capacity(body.len() + 80);
    for line in body.lines() {
        out.push_str(line);
        if !line.is_empty() && !line.starts_with('#') {
            out.push(if line.contains('?') { '&' } else { '?' });
            out.push_str("token=");
            out.push_str(token);
        }
        out.push('\n');
    }
    out
}

/// Peer-facing router: only what bootstrap discovery needs.
fn public_router(state: AppState) -> Router {
    Router::new()
        .route("/status", get(public_status))
        .route(
            "/connect",
            post(connect).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .with_state(state)
        .layer(middleware::from_fn_with_state(
            Arc::new(tokio::sync::Semaphore::new(16)),
            shed_load,
        ))
}

/// `/status` for peers: tickets, pins and vanguards, without our ledger or
/// storage accounting.
async fn public_status(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let status = state.node.status().map_err(ApiError::from)?;
    let mut v = serde_json::to_value(status).map_err(|e| ApiError::from(anyhow::Error::from(e)))?;
    if let Some(obj) = v.as_object_mut() {
        for k in ["ledger", "used_bytes", "quota_bytes", "max_debt_bytes"] {
            obj.remove(k);
        }
    }
    Ok(Json(v))
}

fn api_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(root_stub))
        .route("/api/feed", get(api_feed))
        .route("/api/item/{id}", get(api_item))
        .route("/api/publish/video", post(api_publish_video))
        .route("/api/item/{id}/comment", post(api_comment))
        .route("/api/item/{id}/comment/{msg_hash}/hide", post(api_hide))
        .route("/api/item/{id}/flag", post(api_flag))
        .route("/api/item/{id}/comment/{msg_hash}/vote", post(api_vote))
        .route("/api/item/{id}/vanguard/{action}", post(api_vanguard))
        .route("/api/node", get(api_node))
        .route("/api/library", get(api_library))
        .route("/api/seeding", post(api_seeding))
        .route("/api/pin/{id}", post(api_pin))
        .route("/api/storage/pin/{id}", post(api_storage_pin))
        .route("/api/storage/unpin/{id}", post(api_storage_unpin))
        .route("/catalog", get(catalog))
        .route("/status", get(status))
        .route("/import", post(import))
        .route("/upload", post(upload))
        .route("/fetch", post(fetch))
        .route("/audit", post(audit))
        .route("/connect", post(connect))
        .route("/watch/{manifest_hash}", get(watch_redirect))
        .route(
            "/watch/{manifest_hash}/playlist.m3u8",
            get(watch_playlist),
        )
        .route("/blob/{hash}", get(blob))
        .route("/graft/{content_id}/playlist.m3u8", get(graft_playlist))
        .route("/graft/{content_id}/index.m3u8", get(graft_playlist))
        .route("/graft/{content_id}/thumb.jpg", get(graft_thumb))
        .route("/graft/{content_id}/{*path}", get(graft_asset))
        .route("/graft/{content_id}/", get(graft_index))
        .route("/graft/{content_id}", get(graft_index))
        .layer(DefaultBodyLimit::max(256 * 1024 * 1024))
        .with_state(state)
}

/// Bind the peer-facing discovery server on `{bind}:{http_port}`
/// (`GET /status`, `POST /connect` only).
pub async fn serve(node: Arc<Node>, bind: IpAddr, http_port: u16) -> Result<()> {
    let state = AppState {
        node,
        token: Arc::from(""),
    };
    let app = public_router(state);
    let addr = SocketAddr::new(bind, http_port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind http {addr}"))?;
    info!("peer discovery http on http://{addr} (status + connect only)");
    axum::serve(listener, app)
        .await
        .context("http server error")?;
    Ok(())
}

/// Bind the authenticated control plane (e.g. `--http-listen 127.0.0.1:7101`).
///
/// Refuses non-loopback addresses unless `GRAFT_CONTROL_ALLOW_REMOTE=1`.
pub async fn serve_listen(node: Arc<Node>, http_listen: String) -> Result<()> {
    let addr: SocketAddr = http_listen
        .parse()
        .with_context(|| format!("parse --http-listen {http_listen}"))?;
    if !addr.ip().is_loopback() && std::env::var("GRAFT_CONTROL_ALLOW_REMOTE").as_deref() != Ok("1")
    {
        anyhow::bail!(
            "--http-listen {addr} is not loopback; the control plane is token-protected but \
             should not be exposed. Set GRAFT_CONTROL_ALLOW_REMOTE=1 to override."
        );
    }
    let token = load_or_create_token(node.data_dir())?;
    let guard_cfg = Guard::new(&token, addr.port());
    let state = AppState {
        node,
        token: Arc::from(token.as_str()),
    };
    let app = api_router(state).layer(middleware::from_fn_with_state(guard_cfg, guard));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind http-listen {addr}"))?;
    info!("control plane on http://{addr} (token in {CONTROL_TOKEN_FILE})");
    axum::serve(listener, app)
        .await
        .context("http-listen server error")?;
    Ok(())
}

async fn root_stub() -> Json<serde_json::Value> {
    Json(json!({
        "service": "graft",
        "ui": "desktop",
    }))
}

async fn watch_redirect(Path(manifest_hash): Path<String>) -> Response {
    // Point legacy watch URLs at the HLS playlist (desktop / mpv), not the parked SPA.
    Response::builder()
        .status(StatusCode::FOUND)
        .header(
            header::LOCATION,
            format!("/watch/{manifest_hash}/playlist.m3u8"),
        )
        .body(Body::empty())
        .unwrap()
}

#[derive(Debug, Deserialize)]
struct FeedQuery {
    #[serde(default)]
    q: String,
    #[serde(default = "default_kind")]
    kind: String,
}

fn default_kind() -> String {
    "all".into()
}

async fn api_feed(
    State(state): State<AppState>,
    Query(q): Query<FeedQuery>,
) -> Result<Json<Vec<FeedItem>>, ApiError> {
    let items = state
        .node
        .feed(&q.q, &q.kind)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(items))
}

#[derive(Debug, Deserialize)]
struct ItemQuery {
    #[serde(default)]
    show_hidden: Option<u8>,
}

async fn api_item(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<ItemQuery>,
) -> Result<Json<ItemDetail>, ApiError> {
    let show = q.show_hidden.unwrap_or(0) != 0;
    let item = state
        .node
        .item_detail(&id, show)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(item))
}

async fn api_publish_video(
    State(state): State<AppState>,
    multipart: Multipart,
) -> Result<Json<TranscodeUploadResult>, ApiError> {
    let (data, title, description) = read_publish_multipart(multipart).await?;
    let result = state
        .node
        .publish_video(
            data,
            PublishMeta {
                title,
                description,
                tags: vec![],
            },
        )
        .await
        .map_err(ApiError::from)?;
    Ok(Json(result))
}

#[derive(Debug, Deserialize)]
struct CommentBody {
    body: String,
    #[serde(default)]
    parent_msg_hash: Option<String>,
}

async fn api_comment(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<CommentBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let parent = body
        .parent_msg_hash
        .as_deref()
        .and_then(|s| parse_hex32_opt(s));
    let hash = state
        .node
        .post_comment(&id, body.body, parent)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(serde_json::json!({ "msg_hash": hash })))
}

async fn api_hide(
    State(state): State<AppState>,
    Path((id, msg_hash)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .node
        .hide_comment(&id, &msg_hash)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn api_flag(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.node.cast_flag(&id).await.map_err(ApiError::from)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
struct VoteBody {
    action: String,
}

async fn api_vote(
    State(state): State<AppState>,
    Path((_id, msg_hash)): Path<(String, String)>,
    Json(body): Json<VoteBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .node
        .vote_comment(&msg_hash, &body.action)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn api_vanguard(
    State(state): State<AppState>,
    Path((id, action)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .node
        .cast_vanguard(&id, &action)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn api_node(State(state): State<AppState>) -> Result<Json<NodeApiStatus>, ApiError> {
    Ok(Json(state.node.api_node_status().map_err(ApiError::from)?))
}

#[derive(Debug, Deserialize)]
struct PinBody {
    pinned: bool,
}

/// Soft feed pin (library filter). Prefer `/api/storage/pin` for FsStore quota pins.
async fn api_pin(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<PinBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.node.set_pinned(&id, body.pinned);
    Ok(Json(serde_json::json!({ "ok": true, "pinned": body.pinned })))
}

async fn api_storage_pin(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<StoragePinResult>, ApiError> {
    Ok(Json(
        state
            .node
            .storage_pin_content(&id)
            .await
            .map_err(ApiError::from)?,
    ))
}

async fn api_storage_unpin(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<StoragePinResult>, ApiError> {
    Ok(Json(
        state
            .node
            .storage_unpin_content(&id)
            .await
            .map_err(ApiError::from)?,
    ))
}

async fn api_library(State(state): State<AppState>) -> Result<Json<LibrarySnapshot>, ApiError> {
    Ok(Json(
        state
            .node
            .library_snapshot()
            .await
            .map_err(ApiError::from)?,
    ))
}

#[derive(Debug, Deserialize)]
struct SeedingBody {
    paused: bool,
}

async fn api_seeding(
    State(state): State<AppState>,
    Json(body): Json<SeedingBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.node.set_seeding_paused(body.paused);
    Ok(Json(serde_json::json!({
        "ok": true,
        "seeding_paused": state.node.seeding_paused()
    })))
}

async fn graft_playlist(
    State(state): State<AppState>,
    Path(content_id): Path<String>,
) -> Result<Response, ApiError> {
    match state.node.serve_video_playlist(&content_id).await {
        Ok(body) => Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
            .body(Body::from(tokenize_playlist(body, &state.token)))
            .unwrap()),
        Err(err) => graft_err(err),
    }
}

async fn graft_thumb(
    State(state): State<AppState>,
    Path(content_id): Path<String>,
) -> Result<Response, ApiError> {
    match state.node.serve_thumbnail(&content_id).await {
        Ok((bytes, mime)) => Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .body(Body::from(bytes))
            .unwrap()),
        Err(err) => graft_err(err),
    }
}

async fn graft_index(
    State(state): State<AppState>,
    Path(content_id): Path<String>,
) -> Result<Response, ApiError> {
    if state
        .node
        .find_hls_manifest(&content_id)
        .await
        .ok()
        .flatten()
        .is_some()
    {
        return graft_playlist(State(state), Path(content_id)).await;
    }
    Err(ApiError {
        status: StatusCode::NOT_FOUND,
        message: format!("content not found: {content_id}"),
    })
}

async fn graft_asset(
    State(state): State<AppState>,
    Path((content_id, path)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    if path == "playlist.m3u8" || path == "index.m3u8" {
        return graft_playlist(State(state), Path(content_id)).await;
    }
    if path == "thumb.jpg" {
        return graft_thumb(State(state), Path(content_id)).await;
    }
    // HLS segment?
    if path.ends_with(".ts") {
        match state.node.serve_video_segment(&content_id, &path).await {
            Ok((bytes, mime)) => {
                return Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, mime)
                    .body(Body::from(bytes))
                    .unwrap());
            }
            Err(err) => {
                let msg = format!("{err:#}").to_lowercase();
                if !msg.contains("not found") && !msg.contains("segment not") {
                    return graft_err(err);
                }
            }
        }
    }
    Err(ApiError {
        status: StatusCode::NOT_FOUND,
        message: format!("asset not found: {content_id}/{path}"),
    })
}

fn graft_err(err: anyhow::Error) -> Result<Response, ApiError> {
    let msg = format!("{err:#}");
    let lower = msg.to_lowercase();
    if lower.contains("paused") || lower.contains("revoked") {
        Err(ApiError {
            status: StatusCode::FORBIDDEN,
            message: msg,
        })
    } else if lower.contains("not found") {
        Err(ApiError {
            status: StatusCode::NOT_FOUND,
            message: msg,
        })
    } else {
        Err(ApiError::from(err))
    }
}

async fn catalog(State(state): State<AppState>) -> Result<Json<Vec<CatalogItem>>, ApiError> {
    let items = state.node.catalog().await.map_err(ApiError::from)?;
    Ok(Json(items))
}

async fn status(State(state): State<AppState>) -> Result<Json<NodeStatus>, ApiError> {
    let status = state.node.status().map_err(ApiError::from)?;
    Ok(Json(status))
}

#[derive(Debug, serde::Serialize)]
struct ImportResponse {
    hash: String,
    size: u64,
}

async fn import(
    State(state): State<AppState>,
    multipart: Multipart,
) -> Result<Json<ImportResponse>, ApiError> {
    let data = read_multipart_file(multipart).await?;
    let size = data.len() as u64;
    let hash = state
        .node
        .import_bytes(data)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ImportResponse {
        hash: hash.to_hex(),
        size,
    }))
}

async fn upload(
    State(state): State<AppState>,
    multipart: Multipart,
) -> Result<Json<TranscodeUploadResult>, ApiError> {
    let data = read_multipart_file(multipart).await?;
    let result = state
        .node
        .upload_and_transcode(data)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(result))
}

#[derive(Debug, Deserialize)]
struct FetchRequest {
    hash: String,
    peer: String,
}

async fn fetch(
    State(state): State<AppState>,
    Json(body): Json<FetchRequest>,
) -> Result<Json<FetchResult>, ApiError> {
    let hash: Hash = body
        .hash
        .parse()
        .map_err(|e| ApiError::bad_request(format!("invalid hash: {e}")))?;
    let peer = parse_peer_addr(&body.peer)
        .map_err(|e| ApiError::bad_request(format!("invalid peer: {e:#}")))?;
    let result = state
        .node
        .fetch_blob(hash, peer)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(result))
}

#[derive(Debug, Deserialize)]
struct AuditRequest {
    hash: String,
    peer: String,
}

async fn audit(
    State(state): State<AppState>,
    Json(body): Json<AuditRequest>,
) -> Result<Json<AuditResult>, ApiError> {
    let hash: Hash = body
        .hash
        .parse()
        .map_err(|e| ApiError::bad_request(format!("invalid hash: {e}")))?;
    let peer = parse_peer_addr(&body.peer)
        .map_err(|e| ApiError::bad_request(format!("invalid peer: {e:#}")))?;
    let result = state
        .node
        .audit_peer(peer, hash)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(result))
}

#[derive(Debug, Deserialize)]
struct ConnectRequest {
    peer: String,
}

#[derive(Debug, serde::Serialize)]
struct ConnectResponse {
    peer_id: String,
    connected: bool,
}

async fn connect(
    State(state): State<AppState>,
    Json(body): Json<ConnectRequest>,
) -> Result<Json<ConnectResponse>, ApiError> {
    let peer = parse_peer_addr(&body.peer)
        .map_err(|e| ApiError::bad_request(format!("invalid peer: {e:#}")))?;
    let peer_id = peer.id.to_string();
    state
        .node
        .connect_peer(peer)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ConnectResponse {
        peer_id,
        connected: true,
    }))
}

async fn watch_playlist(
    State(state): State<AppState>,
    Path(manifest_hash): Path<String>,
) -> Result<Response, ApiError> {
    let hash: Hash = manifest_hash
        .parse()
        .map_err(|e| ApiError::bad_request(format!("invalid manifest hash: {e}")))?;
    let bytes = state
        .node
        .get_or_fetch_blob(hash)
        .await
        .map_err(ApiError::from)?;
    let manifest: HlsManifest = serde_json::from_slice(&bytes)
        .map_err(|e| ApiError::bad_request(format!("invalid manifest blob: {e}")))?;
    if !manifest.video_id.is_empty() {
        // Prefer decrypted graft playlist when possible.
        if let Ok(body) = state.node.serve_video_playlist(&manifest.video_id).await {
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
                .body(Body::from(tokenize_playlist(body, &state.token)))
                .unwrap());
        }
        if !state.node.playback_allowed(&manifest.video_id) {
            return Err(ApiError {
                status: StatusCode::FORBIDDEN,
                message: "playback paused or revoked".into(),
            });
        }
    }
    let body = compute::build_playlist_m3u8(&manifest);
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .body(Body::from(tokenize_playlist(body, &state.token)))
        .unwrap())
}

async fn blob(
    State(state): State<AppState>,
    Path(hash_hex): Path<String>,
) -> Result<Response, ApiError> {
    let hash: Hash = hash_hex
        .parse()
        .map_err(|e| ApiError::bad_request(format!("invalid hash: {e}")))?;
    let bytes = state
        .node
        .get_or_fetch_blob(hash)
        .await
        .map_err(ApiError::from)?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable")
        .body(Body::from(bytes))
        .unwrap())
}

async fn read_multipart_file(mut multipart: Multipart) -> Result<Bytes, ApiError> {
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::bad_request(format!("multipart error: {e}")))?
    {
        let name = field.name().unwrap_or("").to_string();
        if name == "file" || name == "blob" || name.is_empty() {
            let data = field
                .bytes()
                .await
                .map_err(|e| ApiError::bad_request(format!("read upload: {e}")))?;
            if data.is_empty() {
                return Err(ApiError::bad_request("uploaded file is empty"));
            }
            return Ok(data);
        }
    }
    Err(ApiError::bad_request(
        "multipart upload must include a file field",
    ))
}

async fn read_publish_multipart(
    mut multipart: Multipart,
) -> Result<(Bytes, String, String), ApiError> {
    let mut file: Option<Bytes> = None;
    let mut title = String::new();
    let mut description = String::new();
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::bad_request(format!("multipart error: {e}")))?
    {
        let name = field.name().unwrap_or("").to_string();
        if name == "file" || name == "blob" {
            let data = field
                .bytes()
                .await
                .map_err(|e| ApiError::bad_request(format!("read upload: {e}")))?;
            if data.is_empty() {
                return Err(ApiError::bad_request("uploaded file is empty"));
            }
            file = Some(data);
        } else if name == "title" {
            title = field
                .text()
                .await
                .map_err(|e| ApiError::bad_request(format!("title: {e}")))?;
        } else if name == "description" {
            description = field
                .text()
                .await
                .map_err(|e| ApiError::bad_request(format!("description: {e}")))?;
        }
    }
    let data = file.ok_or_else(|| ApiError::bad_request("multipart must include file"))?;
    Ok((data, title, description))
}

fn parse_hex32_opt(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: format!("{err:#}"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = serde_json::json!({ "error": self.message });
        (self.status, Json(body)).into_response()
    }
}
