//! Tauri IPC commands — control plane talks to in-process Node.

use bytes::Bytes;
use serde_json::{json, Value};
use tauri::{AppHandle, Manager, State};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_dialog::DialogExt;

use crate::{node_handle, settings, AppState};

fn map_err(e: impl ToString) -> String {
    e.to_string()
}

#[tauri::command]
pub async fn get_settings(state: State<'_, AppState>) -> Result<settings::DesktopSettings, String> {
    Ok(state.settings.lock().clone())
}

#[tauri::command]
pub async fn save_settings(
    state: State<'_, AppState>,
    settings: settings::DesktopSettings,
) -> Result<settings::DesktopSettings, String> {
    node_handle::validate_bootstrap_peers(&settings.bootstrap_peers).map_err(map_err)?;
    let settings = settings::save_settings(&settings).map_err(map_err)?;
    state.player.set_hwdec(&settings.hwdec);
    *state.settings.lock() = settings.clone();
    Ok(settings)
}

#[tauri::command]
pub async fn get_node(state: State<'_, AppState>) -> Result<Value, String> {
    let node = state.node.node().await.map_err(map_err)?;
    let st = node.api_node_status().map_err(map_err)?;
    Ok(serde_json::to_value(st).unwrap_or(Value::Null))
}

#[tauri::command]
pub async fn get_status(state: State<'_, AppState>) -> Result<Value, String> {
    let node = state.node.node().await.map_err(map_err)?;
    let st = node.status().map_err(map_err)?;
    Ok(serde_json::to_value(st).unwrap_or(Value::Null))
}

#[tauri::command]
pub async fn get_feed(
    state: State<'_, AppState>,
    q: String,
    kind: String,
) -> Result<Value, String> {
    let node = state.node.node().await.map_err(map_err)?;
    let feed = node.feed(&q, &kind).await.map_err(map_err)?;
    Ok(serde_json::to_value(feed).unwrap_or(Value::Null))
}

#[tauri::command]
pub async fn get_item(state: State<'_, AppState>, id: String) -> Result<Value, String> {
    let node = state.node.node().await.map_err(map_err)?;
    let item = node.item_detail(&id, false).await.map_err(map_err)?;
    Ok(serde_json::to_value(item).unwrap_or(Value::Null))
}

#[tauri::command]
pub async fn get_library(state: State<'_, AppState>) -> Result<Value, String> {
    let node = state.node.node().await.map_err(map_err)?;
    let lib = node.library_snapshot().await.map_err(map_err)?;
    Ok(serde_json::to_value(lib).unwrap_or(Value::Null))
}

#[tauri::command]
pub async fn pin_content(state: State<'_, AppState>, id: String) -> Result<Value, String> {
    let node = state.node.node().await.map_err(map_err)?;
    let res = node.storage_pin_content(&id).await.map_err(map_err)?;
    Ok(serde_json::to_value(res).unwrap_or(Value::Null))
}

#[tauri::command]
pub async fn unpin_content(state: State<'_, AppState>, id: String) -> Result<Value, String> {
    let node = state.node.node().await.map_err(map_err)?;
    let res = node.storage_unpin_content(&id).await.map_err(map_err)?;
    Ok(serde_json::to_value(res).unwrap_or(Value::Null))
}

#[tauri::command]
pub async fn set_seeding_paused(
    state: State<'_, AppState>,
    paused: bool,
) -> Result<Value, String> {
    let node = state.node.node().await.map_err(map_err)?;
    node.set_seeding_paused(paused);
    Ok(json!({ "ok": true, "paused": paused }))
}

#[tauri::command]
pub async fn post_comment(
    state: State<'_, AppState>,
    id: String,
    body: String,
    parent: Option<String>,
) -> Result<Value, String> {
    let node = state.node.node().await.map_err(map_err)?;
    let parent_bytes = parent.as_deref().and_then(parse_hex32_opt);
    let hash = node
        .post_comment(&id, body, parent_bytes)
        .await
        .map_err(map_err)?;
    Ok(json!({ "msg_hash": hash }))
}

#[tauri::command]
pub async fn flag_item(state: State<'_, AppState>, id: String) -> Result<Value, String> {
    let node = state.node.node().await.map_err(map_err)?;
    node.cast_flag(&id).await.map_err(map_err)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
pub async fn vote_comment(
    state: State<'_, AppState>,
    id: String,
    msg_hash: String,
    action: String,
) -> Result<Value, String> {
    let _ = id;
    let node = state.node.node().await.map_err(map_err)?;
    node.vote_comment(&msg_hash, &action)
        .await
        .map_err(map_err)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
pub async fn hide_comment(
    state: State<'_, AppState>,
    id: String,
    msg_hash: String,
) -> Result<Value, String> {
    let node = state.node.node().await.map_err(map_err)?;
    node.hide_comment(&id, &msg_hash)
        .await
        .map_err(map_err)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
pub async fn vanguard_action(
    state: State<'_, AppState>,
    id: String,
    action: String,
) -> Result<Value, String> {
    let node = state.node.node().await.map_err(map_err)?;
    node.cast_vanguard(&id, &action)
        .await
        .map_err(map_err)?;
    Ok(json!({ "ok": true }))
}

#[tauri::command]
pub async fn publish_video(
    state: State<'_, AppState>,
    path: String,
    title: String,
    description: String,
    tags: String,
) -> Result<Value, String> {
    let node = state.node.node().await.map_err(map_err)?;
    let data = tokio::fs::read(&path).await.map_err(map_err)?;
    let tag_list = tags
        .split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>();
    let res = node
        .publish_video(
            Bytes::from(data),
            graft::compute::PublishMeta {
                title,
                description,
                tags: tag_list,
            },
        )
        .await
        .map_err(map_err)?;
    Ok(serde_json::to_value(res).unwrap_or(Value::Null))
}

#[tauri::command]
pub async fn pick_files(app: AppHandle) -> Result<Vec<String>, String> {
    let file = app
        .dialog()
        .file()
        .add_filter("Video", &["mp4", "mkv", "webm", "mov", "avi"])
        .blocking_pick_file();
    Ok(file
        .and_then(|f| f.into_path().ok())
        .map(|p| vec![p.display().to_string()])
        .unwrap_or_default())
}

#[tauri::command]
pub async fn pick_directory(app: AppHandle) -> Result<Option<String>, String> {
    let dir = app.dialog().file().blocking_pick_folder();
    Ok(dir
        .and_then(|d| d.into_path().ok())
        .map(|p| p.display().to_string()))
}

#[tauri::command]
pub async fn copy_ticket(app: AppHandle, state: State<'_, AppState>) -> Result<String, String> {
    let node = state.node.node().await.map_err(map_err)?;
    let ticket = node.status().map_err(map_err)?.ticket;
    app.clipboard()
        .write_text(ticket.clone())
        .map_err(map_err)?;
    Ok(ticket)
}

/// Loopback media base for HLS/thumbs (not a user-configured remote gateway).
#[tauri::command]
pub async fn gateway_base(state: State<'_, AppState>) -> Result<String, String> {
    Ok(state.node.media_base())
}

/// Bearer token for loopback media URLs (`?token=`); see `graft::gateway`.
#[tauri::command]
pub async fn gateway_token(state: State<'_, AppState>) -> Result<String, String> {
    Ok(state.node.media_token())
}

#[tauri::command]
pub async fn player_load(state: State<'_, AppState>, url: String) -> Result<(), String> {
    state.player.load(&url).map_err(map_err)
}

#[tauri::command]
pub async fn player_play(state: State<'_, AppState>) -> Result<(), String> {
    state.player.play().map_err(map_err)
}

#[tauri::command]
pub async fn player_pause(state: State<'_, AppState>) -> Result<(), String> {
    state.player.pause().map_err(map_err)
}

#[tauri::command]
pub async fn player_toggle(state: State<'_, AppState>) -> Result<(), String> {
    state.player.toggle_pause().map_err(map_err)
}

#[tauri::command]
pub async fn player_seek(state: State<'_, AppState>, seconds: f64) -> Result<(), String> {
    state.player.seek(seconds).map_err(map_err)
}

#[tauri::command]
pub async fn player_seek_relative(state: State<'_, AppState>, delta: f64) -> Result<(), String> {
    state.player.seek_relative(delta).map_err(map_err)
}

#[tauri::command]
pub async fn player_volume(state: State<'_, AppState>, volume: f64) -> Result<(), String> {
    state.player.set_volume(volume).map_err(map_err)
}

#[tauri::command]
pub async fn player_mute(state: State<'_, AppState>, mute: bool) -> Result<(), String> {
    state.player.set_mute(mute).map_err(map_err)
}

#[tauri::command]
pub async fn player_speed(state: State<'_, AppState>, speed: f64) -> Result<(), String> {
    state.player.set_speed(speed).map_err(map_err)
}

#[tauri::command]
pub async fn player_aid(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    state.player.set_aid(id).map_err(map_err)
}

#[tauri::command]
pub async fn player_sid(state: State<'_, AppState>, id: i64) -> Result<(), String> {
    state.player.set_sid(id).map_err(map_err)
}

#[tauri::command]
pub async fn player_fullscreen(state: State<'_, AppState>, on: bool) -> Result<(), String> {
    state.player.fullscreen(on).map_err(map_err)
}

#[tauri::command]
pub async fn player_stats(state: State<'_, AppState>) -> Result<Value, String> {
    state.player.stats().map_err(map_err)
}

#[tauri::command]
pub async fn player_stop(state: State<'_, AppState>) -> Result<(), String> {
    state.player.stop();
    Ok(())
}

#[tauri::command]
pub async fn player_attach_window(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let win = app
        .get_webview_window("main")
        .ok_or_else(|| "main window missing".to_string())?;
    let xid = crate::surface::parent_xid_from_tauri(&win).map_err(map_err)?;
    state.player.set_parent_xid(xid);
    Ok(())
}

#[tauri::command]
pub async fn player_set_bounds(
    state: State<'_, AppState>,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
) -> Result<(), String> {
    state.player.set_bounds(x, y, w, h).map_err(map_err)
}

#[tauri::command]
pub async fn restart_sidecar(state: State<'_, AppState>) -> Result<(), String> {
    let settings = state.settings.lock().clone();
    state.node.restart(&settings).await.map_err(map_err)?;
    // Keep settings.gateway_base in sync for any leftover readers.
    let mut s = state.settings.lock().clone();
    s.gateway_base = state.node.media_base();
    let _ = settings::save_settings(&s);
    *state.settings.lock() = s;
    Ok(())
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
