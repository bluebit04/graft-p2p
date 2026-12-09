mod node_handle;
mod player;
mod settings;
mod ui;
mod vlc_ffi;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gtk::prelude::*;

use crate::node_handle::NodeHandle;
use crate::player::VlcPlayer;
use crate::settings::load_settings;
use crate::ui::shell;
use crate::ui::theme;

pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    theme::register_fonts();
    gtk::init().expect("gtk init");
    let rt = tokio::runtime::Runtime::new().expect("tokio");
    let settings = load_settings();
    let player = Arc::new(VlcPlayer::new().expect("libVLC"));
    player.set_hwdec(&settings.hwdec);
    let node = Arc::new(NodeHandle::new());
    let app = gtk::Application::new(Some("dev.graft.desktop"), Default::default());
    let opened = Rc::new(Cell::new(false));
    let handle = rt.handle().clone();
    let node_for_app = Arc::clone(&node);
    app.connect_activate(move |app| {
        if opened.get() {
            return;
        }
        opened.set(true);
        shell::open(
            app,
            handle.clone(),
            Arc::clone(&player),
            Arc::clone(&node_for_app),
            settings.clone(),
        );
    });
    app.run();
    rt.block_on(node.stop());
}
