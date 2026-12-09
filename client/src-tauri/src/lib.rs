mod commands;
mod node_handle;
mod player;
mod settings;
mod gl_overlay;
mod mpv_ffi;
mod surface;

use std::sync::Arc;

use parking_lot::Mutex;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Manager, RunEvent, WindowEvent,
};
use tracing::info;

use crate::{node_handle::NodeHandle, player::MpvPlayer, settings::DesktopSettings};

pub struct AppState {
    pub settings: Mutex<DesktopSettings>,
    pub node: Arc<NodeHandle>,
    pub player: Arc<MpvPlayer>,
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let settings = crate::settings::load_settings();
    let player = Arc::new(MpvPlayer::new().expect("libmpv player"));
    player.set_hwdec(&settings.hwdec);

    let node = Arc::new(NodeHandle::new());
    let state = AppState {
        settings: Mutex::new(settings.clone()),
        node: node.clone(),
        player: player.clone(),
    };

    // Start node before the UI window so Feed/Node aren't empty on first paint.
    {
        let node = node.clone();
        let settings = settings.clone();
        tauri::async_runtime::block_on(async move {
            if let Err(err) = node.start(&settings).await {
                tracing::error!("node start: {err:#}");
            } else {
                info!("node media at {}", node.media_base());
            }
        });
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            commands::get_settings,
            commands::save_settings,
            commands::get_node,
            commands::get_status,
            commands::get_feed,
            commands::get_item,
            commands::get_library,
            commands::pin_content,
            commands::unpin_content,
            commands::set_seeding_paused,
            commands::post_comment,
            commands::flag_item,
            commands::vote_comment,
            commands::hide_comment,
            commands::vanguard_action,
            commands::publish_video,
            commands::pick_files,
            commands::pick_directory,
            commands::copy_ticket,
            commands::gateway_base,
            commands::gateway_token,
            commands::player_load,
            commands::player_play,
            commands::player_pause,
            commands::player_toggle,
            commands::player_seek,
            commands::player_seek_relative,
            commands::player_volume,
            commands::player_mute,
            commands::player_speed,
            commands::player_aid,
            commands::player_sid,
            commands::player_fullscreen,
            commands::player_stats,
            commands::player_stop,
            commands::player_set_bounds,
            commands::player_attach_window,
            commands::restart_sidecar,
        ])
        .setup(|app| {
            if let Some(win) = app.get_webview_window("main") {
                let st = app.state::<AppState>();
                if st.player.uses_render_api() {
                    match win.gtk_window() {
                        Ok(gtk_win) => {
                            if let Err(err) = gl_overlay::attach(&gtk_win, st.player.clone()) {
                                tracing::error!("GLArea overlay: {err:#}");
                            }
                        }
                        Err(err) => tracing::error!("gtk_window: {err}"),
                    }
                } else {
                    match surface::parent_xid_from_tauri(&win) {
                        Ok(xid) => {
                            info!("main window XID={xid:#x}");
                            st.player.set_parent_xid(xid);
                        }
                        Err(err) => tracing::error!("parent XID: {err:#}"),
                    }
                }
            }

            // Sync persisted gateway_base to actual media URL.
            {
                let st = app.state::<AppState>();
                let mut s = st.settings.lock().clone();
                s.gateway_base = st.node.media_base();
                let _ = settings::save_settings(&s);
                *st.settings.lock() = s;
            }

            if let Ok(id) = std::env::var("GRAFT_AUTO_WATCH") {
                if !id.is_empty() {
                    let handle = app.handle().clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                        let st = handle.state::<AppState>();
                        if let Err(err) = st.player.set_bounds(220, 48, 960, 540) {
                            tracing::error!("auto-watch bounds: {err:#}");
                            return;
                        }
                        let url = st.node.media_url(&format!("/graft/{id}/playlist.m3u8"));
                        if let Err(err) = st.player.load(&url) {
                            tracing::error!("auto-watch load: {err:#}");
                            return;
                        }
                        info!("auto-watch playing {url}");
                    });
                }
            }

            let show_i = MenuItem::with_id(app, "show", "Open Graft", true, None::<&str>)?;
            let pause_i =
                MenuItem::with_id(app, "pause_seed", "Pause Seeding", true, None::<&str>)?;
            let resume_i =
                MenuItem::with_id(app, "resume_seed", "Resume Seeding", true, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_i, &pause_i, &resume_i, &quit_i])?;

            let _tray = TrayIconBuilder::with_id("main")
                .menu(&menu)
                .tooltip("Graft")
                .icon(app.default_window_icon().unwrap().clone())
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                    "pause_seed" => {
                        let st = app.state::<AppState>();
                        let node = st.node.clone();
                        tauri::async_runtime::spawn(async move {
                            if let Ok(n) = node.node().await {
                                n.set_seeding_paused(true);
                            }
                        });
                    }
                    "resume_seed" => {
                        let st = app.state::<AppState>();
                        let node = st.node.clone();
                        tauri::async_runtime::spawn(async move {
                            if let Ok(n) = node.node().await {
                                n.set_seeding_paused(false);
                            }
                        });
                    }
                    "quit" => {
                        let st = app.state::<AppState>();
                        st.player.stop();
                        let node = st.node.clone();
                        tauri::async_runtime::block_on(async move {
                            node.stop().await;
                        });
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                })
                .build(app)?;

            let app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    let st = app_handle.state::<AppState>();
                    if let Ok(node) = st.node.node().await {
                        if let Ok(n) = node.api_node_status() {
                            let tip = format!(
                                "Graft · peers {} · ratio {:.2}",
                                n.peer_count, n.ratio
                            );
                            if let Some(tray) = app_handle.tray_by_id("main") {
                                let _ = tray.set_tooltip(Some(tip));
                            }
                        }
                    }
                }
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building Graft")
        .run(|app_handle, event| {
            if let RunEvent::Exit = event {
                let st = app_handle.state::<AppState>();
                st.player.stop();
                let node = st.node.clone();
                tauri::async_runtime::block_on(async move {
                    node.stop().await;
                });
            }
        });
}
