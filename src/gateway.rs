//! Axum control plane: JSON API and HLS decrypt/serve (browser SPA parked).

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use anyhow::{Context, Result};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    http::{header, StatusCode},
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

/// Bind the control HTTP server on `{bind}:{http_port}`.
pub async fn serve(node: Arc<Node>, bind: IpAddr, http_port: u16) -> Result<()> {
    let state = AppState { node };
    let app = api_router(state);
    let addr = SocketAddr::new(bind, http_port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind http {addr}"))?;
    info!("http gateway listening on http://{addr}");
    axum::serve(listener, app)
        .await
        .context("http server error")?;
    Ok(())
}

/// Optional second bind (e.g. `--http-listen 127.0.0.1:7101`) with the same API router.
pub async fn serve_listen(node: Arc<Node>, http_listen: String) -> Result<()> {
    let state = AppState { node };
    let app = api_router(state);
    let addr: SocketAddr = http_listen
        .parse()
        .with_context(|| format!("parse --http-listen {http_listen}"))?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind http-listen {addr}"))?;
    info!("http gateway (listen) on http://{addr}");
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
            .body(Body::from(body))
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
                .body(Body::from(body))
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
        .body(Body::from(body))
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
