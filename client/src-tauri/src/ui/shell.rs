//! Graft window: header, six sections, and the in-process node.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use graft::compute::PublishMeta;
use graft::p2p::{FeedItem, ItemDetail, NodeApiStatus};
use gtk::glib;
use gtk::prelude::*;
use tracing::{error, info};

use crate::node_handle::{validate_bootstrap_peers, NodeHandle};
use crate::player::VlcPlayer;
use crate::settings::{save_settings, DesktopSettings};
use crate::ui::bus::{self, UiMsg};
use crate::ui::clipboard;
use crate::ui::feed::{self, FeedView};
use crate::ui::format::{fmt_ratio, short_id};
use crate::ui::library::LibraryView;
use crate::ui::node::NodeView;
use crate::ui::settings::SettingsView;
use crate::ui::studio::StudioView;
use crate::ui::theme;
use crate::ui::watch::WatchView;

const SECTIONS: &[(&str, &str)] = &[
    ("feed", "Feed"),
    ("watch", "Watch"),
    ("library", "Library"),
    ("studio", "Studio"),
    ("node", "Node"),
    ("settings", "Settings"),
];

struct Shell {
    window: gtk::ApplicationWindow,
    header: gtk::HeaderBar,
    stack: gtk::Stack,
    sidebar: gtk::Box,
    peers_label: gtk::Label,
    ratio_label: gtk::Label,
    status_label: gtk::Label,
    player: Arc<VlcPlayer>,
    node: Arc<NodeHandle>,
    settings: RefCell<DesktopSettings>,
    rt: tokio::runtime::Handle,
    tx: glib::Sender<UiMsg>,
    feed: FeedView,
    watch: WatchView,
    library: LibraryView,
    studio: StudioView,
    node_view: NodeView,
    settings_view: SettingsView,
    section: RefCell<String>,
    nav: gtk::ListBox,
    last_status: RefCell<Option<NodeApiStatus>>,
    last_feed: RefCell<Vec<FeedItem>>,
    last_item: RefCell<Option<ItemDetail>>,
    watch_id: RefCell<Option<String>>,
    pending_watch: RefCell<Option<String>>,
    fullscreen: Cell<bool>,
    node_up: Cell<bool>,
    feed_logged: Cell<bool>,
}

pub fn open(
    app: &gtk::Application,
    rt: tokio::runtime::Handle,
    player: Arc<VlcPlayer>,
    node: Arc<NodeHandle>,
    settings: DesktopSettings,
) {
    let slot: Rc<RefCell<Option<Rc<RefCell<Shell>>>>> = Rc::new(RefCell::new(None));
    theme::install();
    let window = gtk::ApplicationWindow::new(app);
    window.set_title("Graft");
    window.set_default_size(1440, 900);
    window.set_size_request(1024, 640);
    window.style_context().add_class("graft");

    let header = gtk::HeaderBar::new();
    header.set_show_close_button(true);
    header.set_title(None);
    let status_label = gtk::Label::new(None);
    status_label.set_xalign(0.0);
    status_label.set_halign(gtk::Align::Start);
    status_label.style_context().add_class("quiet");
    header.pack_start(&status_label);
    window.set_titlebar(Some(&header));

    let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 2);
    sidebar.style_context().add_class("sidebar");
    sidebar.set_size_request(188, -1);
    let wordmark = gtk::Label::new(Some("Graft"));
    wordmark.set_xalign(0.0);
    wordmark.style_context().add_class("display");
    wordmark.style_context().add_class("wordmark");
    sidebar.pack_start(&wordmark, false, false, 0);
    let nav = gtk::ListBox::new();
    nav.set_selection_mode(gtk::SelectionMode::Single);
    nav.style_context().add_class("nav");
    for (_, title) in SECTIONS {
        let mark = gtk::Box::new(gtk::Orientation::Vertical, 0);
        mark.set_size_request(3, -1);
        mark.style_context().add_class("mark");
        let label = gtk::Label::new(Some(title));
        label.set_xalign(0.0);
        label.set_hexpand(true);
        let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row_box.set_margin_top(6);
        row_box.set_margin_bottom(6);
        row_box.set_margin_end(8);
        row_box.pack_start(&mark, false, false, 0);
        row_box.pack_start(&label, true, true, 0);
        let row = gtk::ListBoxRow::new();
        row.add(&row_box);
        row.set_size_request(-1, 28);
        nav.add(&row);
    }
    let slot_nav = Rc::clone(&slot);
    nav.connect_row_selected(move |_, row| {
        let Some(row) = row else {
            return;
        };
        let idx = row.index();
        if idx < 0 || idx as usize >= SECTIONS.len() {
            return;
        }
        let name = SECTIONS[idx as usize].0;
        let Some(shell) = slot_nav.borrow().clone() else {
            return;
        };
        if shell.borrow().section.borrow().as_str() == name {
            return;
        }
        shell.borrow().show_section(name);
    });
    sidebar.pack_start(&nav, false, false, 0);
    let peers_label = gtk::Label::new(Some("— peers"));
    peers_label.set_xalign(0.0);
    peers_label.style_context().add_class("quiet");
    let ratio_label = gtk::Label::new(Some("ratio —"));
    ratio_label.set_xalign(0.0);
    ratio_label.style_context().add_class("quiet");
    sidebar.pack_end(&ratio_label, false, false, 0);
    sidebar.pack_end(&peers_label, false, false, 0);

    let stack = gtk::Stack::new();
    let feed = FeedView::new();
    let player_rc = Rc::new(Arc::clone(&player));
    let slot_fs = Rc::clone(&slot);
    let watch = WatchView::new(player.widget(), &player_rc, move || {
        let Some(shell) = slot_fs.borrow().clone() else {
            return;
        };
        let on = !shell.borrow().fullscreen.get();
        shell.borrow().set_fullscreen(on);
    });
    let library = LibraryView::new();
    let slot_pick = Rc::clone(&slot);
    let slot_pub = Rc::clone(&slot);
    let studio = StudioView::new(
        move || {
            let Some(shell) = slot_pick.borrow().clone() else {
                return;
            };
            let window = shell.borrow().window.clone();
            let slot_path = Rc::clone(&slot_pick);
            clipboard::pick_video(&window, move |path| {
                let Some(shell) = slot_path.borrow().clone() else {
                    return;
                };
                shell.borrow().studio.set_path(path);
            });
        },
        move |path, title, description, tags| {
            let Some(shell) = slot_pub.borrow().clone() else {
                return;
            };
            shell.borrow().publish(path, title, description, tags);
        },
    );
    let slot_seed = Rc::clone(&slot);
    let slot_ticket = Rc::clone(&slot);
    let slot_restart = Rc::clone(&slot);
    let node_view = NodeView::new(
        move |pause| {
            let Some(shell) = slot_seed.borrow().clone() else {
                return;
            };
            shell.borrow().set_seeding(pause);
        },
        move || {
            let Some(shell) = slot_ticket.borrow().clone() else {
                return;
            };
            shell.borrow().copy_ticket();
        },
        move || {
            let Some(shell) = slot_restart.borrow().clone() else {
                return;
            };
            shell.borrow().restart_node();
        },
    );
    let slot_save = Rc::clone(&slot);
    let slot_settings_restart = Rc::clone(&slot);
    let settings_view = SettingsView::new(
        &settings,
        move || {
            let Some(shell) = slot_save.borrow().clone() else {
                return;
            };
            shell.borrow().save();
        },
        move || {
            let Some(shell) = slot_settings_restart.borrow().clone() else {
                return;
            };
            shell.borrow().restart_node();
        },
    );

    stack.add_named(&feed.root, "feed");
    stack.add_named(&watch.root, "watch");
    stack.add_named(&library.root, "library");
    stack.add_named(&studio.root, "studio");
    stack.add_named(&node_view.root, "node");
    let settings_scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    settings_scroll.set_shadow_type(gtk::ShadowType::None);
    settings_scroll.add(&settings_view.root);
    stack.add_named(&settings_scroll, "settings");
    stack.set_visible_child_name("feed");
    stack.set_hexpand(true);
    stack.set_vexpand(true);

    let body = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    body.pack_start(&sidebar, false, false, 0);
    body.pack_start(&stack, true, true, 0);
    window.set_child(Some(&body));

    #[allow(deprecated)]
    let (tx, rx) = glib::MainContext::channel::<UiMsg>(glib::Priority::DEFAULT);

    let shell = Rc::new(RefCell::new(Shell {
        window: window.clone(),
        header: header.clone(),
        stack: stack.clone(),
        sidebar: sidebar.clone(),
        peers_label: peers_label.clone(),
        ratio_label: ratio_label.clone(),
        status_label: status_label.clone(),
        player: Arc::clone(&player),
        node: Arc::clone(&node),
        settings: RefCell::new(settings),
        rt: rt.clone(),
        tx: tx.clone(),
        feed,
        watch,
        library,
        studio,
        node_view,
        settings_view,
        section: RefCell::new("feed".into()),
        nav,
        last_status: RefCell::new(None),
        last_feed: RefCell::new(Vec::new()),
        last_item: RefCell::new(None),
        watch_id: RefCell::new(None),
        pending_watch: RefCell::new(None),
        fullscreen: Cell::new(false),
        node_up: Cell::new(false),
        feed_logged: Cell::new(false),
    }));
    *slot.borrow_mut() = Some(Rc::clone(&shell));
    wire_actions(&shell);

    let inbox = Rc::new(RefCell::new(VecDeque::<UiMsg>::new()));
    let ui = Rc::clone(&shell);
    let inbox_rx = Rc::clone(&inbox);
    rx.attach(None, move |msg| {
        inbox_rx.borrow_mut().push_back(msg);
        let ui = Rc::clone(&ui);
        let inbox_rx = Rc::clone(&inbox_rx);
        glib::idle_add_local_once(move || drain_inbox(&ui, &inbox_rx));
        glib::ControlFlow::Continue
    });

    let closing_player = Arc::clone(&player);
    let closing_node = Arc::clone(&node);
    let closing_rt = rt.clone();
    let slot_key = Rc::clone(&slot);
    window.connect_key_press_event(move |_, event| {
        if event.keyval() == gtk::gdk::keys::constants::Escape {
            if let Some(shell) = slot_key.borrow().clone() {
                if shell.borrow().fullscreen.get() {
                    shell.borrow().set_fullscreen(false);
                    return glib::Propagation::Stop;
                }
            }
        }
        glib::Propagation::Proceed
    });

    window.connect_delete_event(move |_, _| {
        closing_player.stop();
        let node = Arc::clone(&closing_node);
        closing_rt.spawn(async move {
            node.stop().await;
        });
        glib::Propagation::Proceed
    });

    window.show_all();
    shell.borrow().show_section("feed");
    select_section(&shell, "feed");
    start_node(&shell);
    let tick_shell = Rc::clone(&shell);
    glib::timeout_add_local(Duration::from_secs(1), move || {
        tick_shell.borrow().tick();
        glib::ControlFlow::Continue
    });
    if std::env::var_os("GRAFT_SELF_TEST").is_some() {
        schedule_self_test(app.clone(), Rc::clone(&shell));
    }
}

fn drain_inbox(shell: &Rc<RefCell<Shell>>, inbox: &RefCell<VecDeque<UiMsg>>) {
    loop {
        let Some(msg) = inbox.borrow_mut().pop_front() else {
            break;
        };
        shell.borrow().handle(msg);
    }
}

fn wire_actions(shell: &Rc<RefCell<Shell>>) {
    let open_shell = Rc::clone(shell);
    shell.borrow().feed.connect_open(move |id| open_watch(&open_shell, id));
    let studio_shell = Rc::clone(shell);
    shell.borrow().feed.connect_studio(move || select_section(&studio_shell, "studio"));
    let open_shell = Rc::clone(shell);
    shell.borrow().library.connect_open(move |id| open_watch(&open_shell, id));
    let pin_shell = Rc::clone(shell);
    shell.borrow().library.connect_pin(move |id, pin| {
        pin_shell.borrow().pin_storage(id, pin);
    });
    let open_shell = Rc::clone(shell);
    shell.borrow().watch.connect_open(move |id| open_watch(&open_shell, id));
    let action = Rc::clone(shell);
    shell.borrow().watch.connect_item_actions(
        move |pin| {
            let id = action.borrow().watch_id.borrow().clone();
            if let Some(id) = id {
                action.borrow().pin_storage(id, pin);
            }
        },
        {
            let action = Rc::clone(shell);
            move || action.borrow().copy_ticket()
        },
        {
            let action = Rc::clone(shell);
            move || action.borrow().flag_current()
        },
        {
            let action = Rc::clone(shell);
            move |act| action.borrow().vanguard_current(act)
        },
        {
            let action = Rc::clone(shell);
            move |body, parent| action.borrow().post_comment(body, parent)
        },
        {
            let action = Rc::clone(shell);
            move |hash| action.borrow().watch.set_reply(hash)
        },
    );
}

fn start_node(shell: &Rc<RefCell<Shell>>) {
    let s = shell.borrow();
    let settings = s.settings.borrow().clone();
    let node = Arc::clone(&s.node);
    bus::spawn(&s.rt, &s.tx, async move {
        match node.start(&settings).await {
            Ok(()) => UiMsg::NodeStarted(Ok(())),
            Err(err) => UiMsg::NodeStarted(Err(err.to_string())),
        }
    });
}

fn open_watch(shell: &Rc<RefCell<Shell>>, id: String) {
    let url = {
        let s = shell.borrow();
        *s.watch_id.borrow_mut() = Some(id.clone());
        *s.last_item.borrow_mut() = None;
        s.show_section("watch");
        if s.node.media_token().is_empty() {
            *s.pending_watch.borrow_mut() = Some(id.clone());
            None
        } else {
            *s.pending_watch.borrow_mut() = None;
            Some(s.node.media_url(&format!("/graft/{id}/playlist.m3u8")))
        }
    };
    select_section(shell, "watch");
    if let Some(url) = url {
        shell.borrow().request_item(&id);
        let player = Arc::clone(&shell.borrow().player);
        begin_playback(player, url);
    }
}

fn select_section(shell: &Rc<RefCell<Shell>>, name: &str) {
    let Some(index) = SECTIONS.iter().position(|(id, _)| *id == name) else {
        return;
    };
    let list = shell.borrow().nav.clone();
    if list.selected_row().map(|row| row.index() as usize) == Some(index) {
        return;
    }
    if let Some(row) = list.row_at_index(index as i32) {
        list.select_row(Some(&row));
    }
}

fn begin_playback(player: Arc<VlcPlayer>, url: String) {
    let attempts = Rc::new(Cell::new(0u32));
    glib::timeout_add_local(Duration::from_millis(50), move || {
        let n = attempts.get();
        attempts.set(n + 1);
        let widget = player.widget();
        if !widget.is_realized() || widget.allocated_width() < 2 {
            if n >= 80 {
                error!("watch picture was not realized");
                return glib::ControlFlow::Break;
            }
            return glib::ControlFlow::Continue;
        }
        info!("playing {url}");
        if let Err(err) = player.load(&url) {
            error!("{err:#}");
        }
        glib::ControlFlow::Break
    });
}

fn schedule_self_test(app: gtk::Application, shell: Rc<RefCell<Shell>>) {
    let names = ["feed", "watch", "library", "studio", "node", "settings"];
    let step = Rc::new(Cell::new(0usize));
    let shell_steps = Rc::clone(&shell);
    glib::timeout_add_local(Duration::from_millis(400), move || {
        let i = step.get();
        if i < names.len() {
            let name = names[i];
            info!("section {name}");
            shell_steps.borrow().show_section(name);
            select_section(&shell_steps, name);
            step.set(i + 1);
            return glib::ControlFlow::Continue;
        }
        shell_steps.borrow().show_section("watch");
        select_section(&shell_steps, "watch");
        let file = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../sim/fixtures/test.mp4");
        let url = format!("file://{}", file.display());
        info!("self-test picture {url}");
        begin_playback(Arc::clone(&shell_steps.borrow().player), url);
        let app = app.clone();
        let player_shell = Rc::clone(&shell_steps);
        glib::timeout_add_local(Duration::from_secs(2), move || {
            let s = player_shell.borrow();
            let _ = s.player.seek(1.0);
            let _ = s.player.set_volume(40.0);
            let _ = s.player.pause();
            drop(s);
            let app = app.clone();
            let player_shell = Rc::clone(&player_shell);
            glib::timeout_add_local(Duration::from_millis(400), move || {
                let s = player_shell.borrow();
                match s.player.stats() {
                    Ok(stats) => info!("self-test controls {stats}"),
                    Err(err) => error!("self-test controls {err:#}"),
                }
                let _ = s.player.play();
                drop(s);
                let app = app.clone();
                let player_shell = Rc::clone(&player_shell);
                glib::timeout_add_local(Duration::from_secs(6), move || {
                    let s = player_shell.borrow();
                    info!("self-test finished swaps={}", s.player.swap_count());
                    app.quit();
                    glib::ControlFlow::Break
                });
                glib::ControlFlow::Break
            });
            glib::ControlFlow::Break
        });
        glib::ControlFlow::Break
    });
}

impl Shell {
    fn show_section(&self, name: &str) {
        self.stack.set_visible_child_name(name);
        *self.section.borrow_mut() = name.to_string();
        self.request(name);
    }

    fn request(&self, name: &str) {
        if !self.node_up.get() {
            return;
        }
        match name {
            "feed" => self.request_feed(),
            "library" => self.request_library(),
            "node" | "watch" => self.request_status(),
            _ => {}
        }
    }

    fn request_item(&self, id: &str) {
        let node = Arc::clone(&self.node);
        let id = id.to_string();
        bus::spawn(&self.rt, &self.tx, async move {
            let node = match node.node().await {
                Ok(node) => node,
                Err(err) => return UiMsg::Item(Err(err.to_string())),
            };
            match node.item_detail(&id, false).await {
                Ok(item) => UiMsg::Item(Ok(item)),
                Err(err) => UiMsg::Item(Err(err.to_string())),
            }
        });
    }

    fn tick(&self) {
        if self.section.borrow().as_str() == "watch" {
            self.watch.poll(&self.player);
        }
        self.request(self.section.borrow().as_str());
    }

    fn request_feed(&self) {
        let node = Arc::clone(&self.node);
        bus::spawn(&self.rt, &self.tx, async move {
            let node = match node.node().await {
                Ok(node) => node,
                Err(err) => return UiMsg::Feed(Err(err.to_string())),
            };
            match node.feed("", "").await {
                Ok(items) => UiMsg::Feed(Ok(items)),
                Err(err) => UiMsg::Feed(Err(err.to_string())),
            }
        });
    }

    fn request_library(&self) {
        let node = Arc::clone(&self.node);
        bus::spawn(&self.rt, &self.tx, async move {
            let node = match node.node().await {
                Ok(node) => node,
                Err(err) => return UiMsg::Library(Err(err.to_string())),
            };
            match node.library_snapshot().await {
                Ok(snap) => UiMsg::Library(Ok(snap)),
                Err(err) => UiMsg::Library(Err(err.to_string())),
            }
        });
    }

    fn request_status(&self) {
        let node = Arc::clone(&self.node);
        bus::spawn(&self.rt, &self.tx, async move {
            let node = match node.node().await {
                Ok(node) => node,
                Err(err) => return UiMsg::Status(Err(err.to_string())),
            };
            match node.api_node_status() {
                Ok(status) => UiMsg::Status(Ok(status)),
                Err(err) => UiMsg::Status(Err(err.to_string())),
            }
        });
    }

    fn handle(&self, msg: UiMsg) {
        match msg {
            UiMsg::NodeStarted(Ok(())) => {
                info!("node online");
                self.node_up.set(true);
                self.set_note("online");
                self.request_feed();
                self.request_status();
                if let Some(id) = self.pending_watch.borrow_mut().take() {
                    let url = self.node.media_url(&format!("/graft/{id}/playlist.m3u8"));
                    begin_playback(Arc::clone(&self.player), url);
                    self.request_item(&id);
                }
            }
            UiMsg::NodeStarted(Err(err)) => {
                error!("node start: {err}");
                self.set_note("offline");
                self.feed.set_error(&format!("Node did not start: {err}"));
            }
            UiMsg::Feed(Ok(items)) => {
                if !self.feed_logged.get() || self.last_feed.borrow().len() != items.len() {
                    self.feed_logged.set(true);
                    info!("feed items {}", items.len());
                }
                let ids: Vec<_> = items
                    .iter()
                    .filter(|item| feed::wants_thumb(item))
                    .map(|item| item.id.clone())
                    .collect();
                self.feed.set_items(&items);
                *self.last_feed.borrow_mut() = items;
                self.refresh_side();
                for id in ids {
                    self.request_thumb(id);
                }
            }
            UiMsg::Feed(Err(err)) => {
                info!("feed error {err}");
                if self.last_feed.borrow().is_empty() {
                    self.feed.set_error(&err);
                }
            }
            UiMsg::Thumb { id, bytes } => self.feed.set_thumb(&id, &bytes),
            UiMsg::Item(Ok(item)) => {
                self.watch.set_item(&item);
                *self.last_item.borrow_mut() = Some(item);
                self.refresh_side();
            }
            UiMsg::Item(Err(err)) => self.watch.set_notice(&err),
            UiMsg::Library(Ok(snap)) => self.library.set_snapshot(&snap),
            UiMsg::Library(Err(err)) => self.set_note(&err),
            UiMsg::Status(Ok(status)) => {
                let peers = if status.peer_count == 1 {
                    "1 peer".to_string()
                } else {
                    format!("{} peers", status.peer_count)
                };
                self.peers_label.set_text(&peers);
                self.ratio_label.set_text(&format!("ratio {}", fmt_ratio(status.ratio)));
                self.node_view.set_status(&status);
                *self.last_status.borrow_mut() = Some(status);
                self.refresh_side();
            }
            UiMsg::Status(Err(_)) => {}
            UiMsg::Ticket(Ok(ticket)) => clipboard::copy_text(&ticket),
            UiMsg::Ticket(Err(err)) => self.set_note(&err),
            UiMsg::Publish(Ok(id)) => {
                self.studio.set_result(&format!("Published {}", short_id(&id, 12)));
                self.request_feed();
            }
            UiMsg::Publish(Err(err)) => self.studio.set_result(&err),
            UiMsg::Note(text) if text.starts_with("comment:") => {
                let id = text.trim_start_matches("comment:").to_string();
                self.request_item(&id);
            }
            UiMsg::Note(text) if text == "Pinned" || text == "Unpinned" => {
                self.set_note(&text);
                self.request_library();
                if let Some(id) = self.watch_id.borrow().clone() {
                    self.request_item(&id);
                }
            }
            UiMsg::Note(text) if !text.is_empty() => self.set_note(&text),
            UiMsg::Note(_) => {}
        }
    }

    fn refresh_side(&self) {
        let status = self.last_status.borrow();
        let item = self.last_item.borrow();
        let feed = self.last_feed.borrow();
        self.watch.set_side(status.as_ref(), item.as_ref(), &feed);
    }

    fn request_thumb(&self, id: String) {
        let node = Arc::clone(&self.node);
        bus::spawn(&self.rt, &self.tx, async move {
            let Ok(node) = node.node().await else {
                return UiMsg::Note(String::new());
            };
            match node.serve_thumbnail(&id).await {
                Ok((bytes, _)) => UiMsg::Thumb { id, bytes: bytes.to_vec() },
                Err(_) => UiMsg::Note(String::new()),
            }
        });
    }

    fn publish(&self, path: std::path::PathBuf, title: String, description: String, tags: String) {
        self.studio.set_busy(true);
        let node = Arc::clone(&self.node);
        let tags = tags
            .split(',')
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(str::to_string)
            .collect();
        bus::spawn(&self.rt, &self.tx, async move {
            let bytes = match tokio::fs::read(&path).await {
                Ok(bytes) => Bytes::from(bytes),
                Err(err) => return UiMsg::Publish(Err(err.to_string())),
            };
            let node = match node.node().await {
                Ok(node) => node,
                Err(err) => return UiMsg::Publish(Err(err.to_string())),
            };
            match node
                .publish_video(bytes, PublishMeta { title, description, tags })
                .await
            {
                Ok(result) => UiMsg::Publish(Ok(result.video_id.unwrap_or(result.manifest_hash))),
                Err(err) => UiMsg::Publish(Err(err.to_string())),
            }
        });
    }

    fn pin_storage(&self, id: String, pin: bool) {
        let node = Arc::clone(&self.node);
        bus::spawn(&self.rt, &self.tx, async move {
            let node = match node.node().await {
                Ok(node) => node,
                Err(err) => return UiMsg::Note(err.to_string()),
            };
            let result = if pin {
                node.storage_pin_content(&id).await
            } else {
                node.storage_unpin_content(&id).await
            };
            if let Err(err) = result {
                return UiMsg::Note(err.to_string());
            }
            UiMsg::Note(if pin { "Pinned".into() } else { "Unpinned".into() })
        });
    }

    fn copy_ticket(&self) {
        let node = Arc::clone(&self.node);
        bus::spawn(&self.rt, &self.tx, async move {
            let node = match node.node().await {
                Ok(node) => node,
                Err(err) => return UiMsg::Ticket(Err(err.to_string())),
            };
            match node.status() {
                Ok(status) => UiMsg::Ticket(Ok(status.ticket)),
                Err(err) => UiMsg::Ticket(Err(err.to_string())),
            }
        });
    }

    fn flag_current(&self) {
        let Some(id) = self.watch_id.borrow().clone() else {
            return;
        };
        let node = Arc::clone(&self.node);
        bus::spawn(&self.rt, &self.tx, async move {
            let node = match node.node().await {
                Ok(node) => node,
                Err(err) => return UiMsg::Note(err.to_string()),
            };
            match node.cast_flag(&id).await {
                Ok(()) => UiMsg::Note("Flagged".into()),
                Err(err) => UiMsg::Note(err.to_string()),
            }
        });
    }

    fn vanguard_current(&self, action: String) {
        let Some(id) = self.watch_id.borrow().clone() else {
            return;
        };
        let node = Arc::clone(&self.node);
        bus::spawn(&self.rt, &self.tx, async move {
            let node = match node.node().await {
                Ok(node) => node,
                Err(err) => return UiMsg::Note(err.to_string()),
            };
            match node.cast_vanguard(&id, &action).await {
                Ok(()) => UiMsg::Note(format!("Vanguard {action}")),
                Err(err) => UiMsg::Note(err.to_string()),
            }
        });
    }

    fn post_comment(&self, body: String, parent: Option<String>) {
        let body = body.trim().to_string();
        if body.is_empty() {
            return;
        }
        let Some(id) = self.watch_id.borrow().clone() else {
            return;
        };
        let parent = parent.as_deref().and_then(parse_hex32);
        let node = Arc::clone(&self.node);
        self.watch.clear_comment();
        bus::spawn(&self.rt, &self.tx, async move {
            let node = match node.node().await {
                Ok(node) => node,
                Err(err) => return UiMsg::Note(err.to_string()),
            };
            match node.post_comment(&id, body, parent).await {
                Ok(_) => UiMsg::Note(format!("comment:{id}")),
                Err(err) => UiMsg::Note(err.to_string()),
            }
        });
    }

    fn set_seeding(&self, pause: bool) {
        let node = Arc::clone(&self.node);
        bus::spawn(&self.rt, &self.tx, async move {
            let node = match node.node().await {
                Ok(node) => node,
                Err(err) => return UiMsg::Note(err.to_string()),
            };
            node.set_seeding_paused(pause);
            match node.api_node_status() {
                Ok(status) => UiMsg::Status(Ok(status)),
                Err(err) => UiMsg::Note(err.to_string()),
            }
        });
    }

    fn restart_node(&self) {
        let settings = self.settings.borrow().clone();
        let node = Arc::clone(&self.node);
        self.set_note("restarting");
        bus::spawn(&self.rt, &self.tx, async move {
            match node.restart(&settings).await {
                Ok(()) => UiMsg::NodeStarted(Ok(())),
                Err(err) => UiMsg::NodeStarted(Err(err.to_string())),
            }
        });
    }

    fn save(&self) {
        let next = self.settings_view.read(&self.settings.borrow());
        if next.advertise.trim().parse::<std::net::IpAddr>().is_err() {
            self.settings_view.set_message("Reachable IP is not an address");
            return;
        }
        if let Err(err) = validate_bootstrap_peers(&next.bootstrap_peers) {
            self.settings_view.set_message(&err.to_string());
            return;
        }
        match save_settings(&next) {
            Ok(saved) => {
                self.player.set_hwdec(&saved.hwdec);
                *self.settings.borrow_mut() = saved;
                self.settings_view.set_message("Saved");
            }
            Err(err) => self.settings_view.set_message(&err.to_string()),
        }
    }

    fn set_note(&self, text: &str) {
        self.status_label.set_text(text);
    }

    fn set_fullscreen(&self, on: bool) {
        self.fullscreen.set(on);
        self.sidebar.set_visible(!on);
        self.watch.side.set_visible(!on);
        self.watch.details.set_visible(!on);
        self.header.set_visible(!on);
        self.watch.set_immersive(on);
        let _ = self.player.fullscreen(on);
        if on {
            self.window.fullscreen();
        } else {
            self.window.unfullscreen();
        }
    }
}

fn parse_hex32(s: &str) -> Option<[u8; 32]> {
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
