//! Watch: the GL picture, transport, the item, and the swarm column.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use graft::p2p::{CommentNode, FeedItem, ItemDetail, NodeApiStatus};
use gtk::glib;
use gtk::prelude::*;

use crate::player::VlcPlayer;
use crate::ui::format::{fmt_bytes, fmt_duration, fmt_ratio, short_id};
use crate::ui::theme;

pub struct WatchView {
    pub root: gtk::Box,
    pub side: gtk::Box,
    pub controls: gtk::Box,
    pub details: gtk::ScrolledWindow,
    revealer: gtk::Revealer,
    bar_pinned: Rc<Cell<bool>>,
    bar_gen: Rc<Cell<u32>>,
    playing: Rc<Cell<bool>>,
    immersive: Rc<Cell<bool>>,
    speed_open: Rc<Cell<bool>>,
    play: gtk::Button,
    seek: gtk::Scale,
    time: gtk::Label,
    volume: gtk::Scale,
    mute: gtk::Button,
    speed: gtk::ComboBoxText,
    hud: gtk::Label,
    hud_on: Rc<Cell<bool>>,
    title: gtk::Label,
    meta: gtk::Label,
    description: gtk::Label,
    vanguard: gtk::Box,
    comments: gtk::Box,
    comment_entry: gtk::TextView,
    reply: Rc<RefCell<Option<String>>>,
    reply_label: gtk::Label,
    on_pin: Rc<RefCell<Option<Box<dyn Fn(bool)>>>>,
    on_ticket: Rc<RefCell<Option<Box<dyn Fn()>>>>,
    on_flag: Rc<RefCell<Option<Box<dyn Fn()>>>>,
    on_vanguard: Rc<RefCell<Option<Box<dyn Fn(String)>>>>,
    on_comment: Rc<RefCell<Option<Box<dyn Fn(String, Option<String>)>>>>,
    on_reply: Rc<RefCell<Option<Box<dyn Fn(String)>>>>,
    swarm: gtk::Label,
    up_next: gtk::Box,
    seek_drag: Rc<Cell<bool>>,
    vol_drag: Rc<Cell<bool>>,
    speed_hold: Rc<Cell<bool>>,
    on_open: Rc<RefCell<Option<Box<dyn Fn(String)>>>>,
}

impl WatchView {
    pub fn new(
        picture: &gtk::GLArea,
        player: &Rc<std::sync::Arc<VlcPlayer>>,
        on_fullscreen: impl Fn() + 'static,
    ) -> Self {
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        picture.add_events(
            gtk::gdk::EventMask::POINTER_MOTION_MASK
                | gtk::gdk::EventMask::BUTTON_PRESS_MASK
                | gtk::gdk::EventMask::ENTER_NOTIFY_MASK
                | gtk::gdk::EventMask::LEAVE_NOTIFY_MASK,
        );
        let play = icon_button("media-playback-start-symbolic", "Play");
        let back = icon_button("media-seek-backward-symbolic", "Back 10 seconds");
        let forward = icon_button("media-seek-forward-symbolic", "Forward 10 seconds");
        let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.1);
        seek.set_hexpand(true);
        seek.set_draw_value(false);
        seek.style_context().add_class("seek");
        let time = gtk::Label::new(Some("— / —"));
        time.style_context().add_class("quiet");
        let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 130.0, 1.0);
        volume.set_value(100.0);
        volume.set_size_request(120, -1);
        volume.set_draw_value(false);
        let mute = icon_button("audio-volume-high-symbolic", "Mute");
        let speed = gtk::ComboBoxText::new();
        for rate in ["0.5", "0.75", "1", "1.25", "1.5", "2"] {
            speed.append(Some(rate), &format!("{rate}×"));
        }
        speed.set_active_id(Some("1"));
        let fs = icon_button("view-fullscreen-symbolic", "Fullscreen");
        let hud_btn = gtk::Button::with_label("HUD");
        hud_btn.style_context().add_class("text");
        hud_btn.set_relief(gtk::ReliefStyle::None);
        let hud = gtk::Label::new(None);
        hud.set_xalign(0.0);
        hud.style_context().add_class("quiet");
        hud.set_visible(false);
        let seek_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        seek_row.pack_start(&seek, true, true, 0);
        seek_row.pack_start(&time, false, false, 0);
        let tools = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        tools.pack_start(&play, false, false, 0);
        tools.pack_start(&back, false, false, 0);
        tools.pack_start(&forward, false, false, 0);
        tools.pack_start(&spacer, true, true, 0);
        tools.pack_start(&mute, false, false, 0);
        tools.pack_start(&volume, false, false, 0);
        tools.pack_start(&speed, false, false, 0);
        tools.pack_start(&fs, false, false, 0);
        tools.pack_start(&hud_btn, false, false, 0);
        let controls = gtk::Box::new(gtk::Orientation::Vertical, 8);
        controls.style_context().add_class("transport");
        controls.pack_start(&seek_row, false, false, 0);
        controls.pack_start(&tools, false, false, 0);
        let revealer = gtk::Revealer::new();
        revealer.set_transition_type(gtk::RevealerTransitionType::SlideUp);
        revealer.set_transition_duration(180);
        revealer.set_reveal_child(true);
        revealer.set_valign(gtk::Align::End);
        revealer.set_hexpand(true);
        revealer.add(&controls);
        let overlay = gtk::Overlay::new();
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        overlay.add(picture);
        overlay.add_overlay(&revealer);
        let title = gtk::Label::new(Some("Select a video from Feed"));
        title.set_xalign(0.0);
        title.set_wrap(true);
        title.style_context().add_class("display");
        title.style_context().add_class("watch-title");
        let meta = gtk::Label::new(None);
        meta.set_xalign(0.0);
        meta.style_context().add_class("quiet");
        let description = gtk::Label::new(None);
        description.set_xalign(0.0);
        description.set_wrap(true);
        description.set_max_width_chars(66);
        let on_pin: Rc<RefCell<Option<Box<dyn Fn(bool)>>>> = Rc::new(RefCell::new(None));
        let on_ticket: Rc<RefCell<Option<Box<dyn Fn()>>>> = Rc::new(RefCell::new(None));
        let on_flag: Rc<RefCell<Option<Box<dyn Fn()>>>> = Rc::new(RefCell::new(None));
        let on_vanguard: Rc<RefCell<Option<Box<dyn Fn(String)>>>> = Rc::new(RefCell::new(None));
        let on_comment: Rc<RefCell<Option<Box<dyn Fn(String, Option<String>)>>>> = Rc::new(RefCell::new(None));
        let on_reply: Rc<RefCell<Option<Box<dyn Fn(String)>>>> = Rc::new(RefCell::new(None));
        let reply: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let pin = gtk::Button::with_label("Pin storage");
        let unpin = gtk::Button::with_label("Unpin");
        let ticket = gtk::Button::with_label("Copy ticket");
        let flag = gtk::Button::with_label("Flag");
        let pin_cb = Rc::clone(&on_pin);
        pin.connect_clicked(move |_| {
            if let Some(f) = pin_cb.borrow().as_ref() {
                f(true);
            }
        });
        let unpin_cb = Rc::clone(&on_pin);
        unpin.connect_clicked(move |_| {
            if let Some(f) = unpin_cb.borrow().as_ref() {
                f(false);
            }
        });
        let ticket_cb = Rc::clone(&on_ticket);
        ticket.connect_clicked(move |_| {
            if let Some(f) = ticket_cb.borrow().as_ref() {
                f();
            }
        });
        let flag_cb = Rc::clone(&on_flag);
        flag.connect_clicked(move |_| {
            if let Some(f) = flag_cb.borrow().as_ref() {
                f();
            }
        });
        for button in [&pin, &unpin, &ticket, &flag] {
            button.set_relief(gtk::ReliefStyle::None);
            button.style_context().add_class("text");
        }
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 16);
        actions.pack_start(&pin, false, false, 0);
        actions.pack_start(&unpin, false, false, 0);
        actions.pack_start(&ticket, false, false, 0);
        actions.pack_start(&flag, false, false, 0);
        let vanguard = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let comments = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let comment_entry = gtk::TextView::new();
        comment_entry.set_wrap_mode(gtk::WrapMode::Word);
        let comment_scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        comment_scroll.set_size_request(-1, 72);
        comment_scroll.set_shadow_type(gtk::ShadowType::None);
        comment_scroll.style_context().add_class("field");
        comment_scroll.add(&comment_entry);
        let post = gtk::Button::with_label("Post");
        let post_entry = comment_entry.clone();
        let post_reply = Rc::clone(&reply);
        let post_cb = Rc::clone(&on_comment);
        post.connect_clicked(move |_| {
            let Some(buf) = post_entry.buffer() else {
                return;
            };
            let body = buf
                .text(&buf.start_iter(), &buf.end_iter(), false)
                .map(|s| s.to_string())
                .unwrap_or_default();
            let parent = post_reply.borrow().clone();
            if let Some(f) = post_cb.borrow().as_ref() {
                f(body, parent);
            }
        });
        let reply_label = gtk::Label::new(None);
        reply_label.set_xalign(0.0);
        let detail = gtk::Box::new(gtk::Orientation::Vertical, 8);
        detail.style_context().add_class("watch-detail");
        detail.pack_start(&title, false, false, 0);
        detail.pack_start(&meta, false, false, 0);
        detail.pack_start(&description, false, false, 0);
        detail.pack_start(&actions, false, false, 0);
        detail.pack_start(&vanguard, false, false, 0);
        detail.pack_start(&theme::section("Comments"), false, false, 0);
        detail.pack_start(&comments, false, false, 0);
        detail.pack_start(&reply_label, false, false, 0);
        detail.pack_start(&comment_scroll, false, false, 0);
        detail.pack_start(&post, false, false, 0);
        let details = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        details.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        details.set_shadow_type(gtk::ShadowType::None);
        details.set_vexpand(true);
        details.add(&detail);
        let main = gtk::Box::new(gtk::Orientation::Vertical, 6);
        main.set_hexpand(true);
        main.pack_start(&overlay, true, true, 0);
        main.pack_start(&hud, false, false, 0);
        main.pack_start(&details, true, true, 0);
        let swarm = gtk::Label::new(Some("No stream yet"));
        swarm.set_xalign(0.0);
        swarm.set_wrap(true);
        swarm.style_context().add_class("quiet");
        let up_next = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let side = gtk::Box::new(gtk::Orientation::Vertical, 8);
        side.style_context().add_class("side");
        side.set_size_request(280, -1);
        side.set_margin_start(16);
        side.set_margin_end(16);
        side.set_margin_bottom(16);
        side.pack_start(&theme::section("Stream"), false, false, 0);
        side.pack_start(&swarm, false, false, 0);
        let up_next_heading = theme::section("Up next");
        up_next_heading.set_margin_top(16);
        side.pack_start(&up_next_heading, false, false, 0);
        side.pack_start(&up_next, false, false, 0);
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        root.pack_start(&main, true, true, 0);
        root.pack_start(&side, false, false, 0);

        let seek_drag = Rc::new(Cell::new(false));
        let vol_drag = Rc::new(Cell::new(false));
        let speed_hold = Rc::new(Cell::new(false));
        let hud_on = Rc::new(Cell::new(false));
        let bar_pinned = Rc::new(Cell::new(false));
        let bar_gen = Rc::new(Cell::new(0u32));
        let playing = Rc::new(Cell::new(false));
        let immersive = Rc::new(Cell::new(false));
        let speed_open = Rc::new(Cell::new(false));
        let on_fullscreen: Rc<dyn Fn()> = Rc::new(on_fullscreen);
        wire_bar(
            picture,
            &controls,
            &revealer,
            &root,
            &seek,
            &volume,
            &speed,
            &bar_pinned,
            &bar_gen,
            &playing,
            &immersive,
            &speed_open,
            &seek_drag,
            &vol_drag,
            Rc::clone(&on_fullscreen),
        );
        wire_player(
            player,
            &play,
            &back,
            &forward,
            &seek,
            &volume,
            &mute,
            &speed,
            &fs,
            &hud_btn,
            &hud,
            &seek_drag,
            &vol_drag,
            &speed_hold,
            &hud_on,
            on_fullscreen,
        );

        Self {
            root,
            side,
            controls,
            details,
            revealer,
            bar_pinned,
            bar_gen,
            playing,
            immersive,
            speed_open,
            play,
            seek,
            time,
            volume,
            mute,
            speed,
            hud,
            hud_on,
            title,
            meta,
            description,
            vanguard,
            comments,
            comment_entry,
            reply,
            reply_label,
            on_pin,
            on_ticket,
            on_flag,
            on_vanguard,
            on_comment,
            on_reply,
            swarm,
            up_next,
            seek_drag,
            vol_drag,
            speed_hold,
            on_open: Rc::new(RefCell::new(None)),
        }
    }

    pub fn connect_open(&self, f: impl Fn(String) + 'static) {
        *self.on_open.borrow_mut() = Some(Box::new(f));
    }

    pub fn connect_item_actions(
        &self,
        on_pin: impl Fn(bool) + 'static,
        on_ticket: impl Fn() + 'static,
        on_flag: impl Fn() + 'static,
        on_vanguard: impl Fn(String) + 'static,
        on_comment: impl Fn(String, Option<String>) + 'static,
        on_reply: impl Fn(String) + 'static,
    ) {
        *self.on_pin.borrow_mut() = Some(Box::new(on_pin));
        *self.on_ticket.borrow_mut() = Some(Box::new(on_ticket));
        *self.on_flag.borrow_mut() = Some(Box::new(on_flag));
        *self.on_vanguard.borrow_mut() = Some(Box::new(on_vanguard));
        *self.on_comment.borrow_mut() = Some(Box::new(on_comment));
        *self.on_reply.borrow_mut() = Some(Box::new(on_reply));
    }

    pub fn poll(&self, player: &VlcPlayer) {
        let Ok(stats) = player.stats() else {
            return;
        };
        let paused = stats.get("pause").and_then(|v| v.as_bool()).unwrap_or(true);
        self.sync_bar(paused);
        if paused {
            set_icon(&self.play, "media-playback-start-symbolic", "Play");
        } else {
            set_icon(&self.play, "media-playback-pause-symbolic", "Pause");
        }
        let time = stats.get("time_pos").and_then(|v| v.as_f64());
        let dur = stats.get("duration").and_then(|v| v.as_f64());
        self.time.set_text(&format!("{} / {}", fmt_duration(time), fmt_duration(dur)));
        if !self.seek_drag.get() {
            let max = dur.unwrap_or(1.0).max(0.1);
            self.seek.set_range(0.0, max);
            if let Some(time) = time {
                self.seek.set_value(time.clamp(0.0, max));
            }
        }
        if !self.vol_drag.get() {
            if let Some(vol) = stats.get("volume").and_then(|v| v.as_i64()) {
                self.volume.set_value(vol as f64);
            }
        }
        let muted = stats.get("mute").and_then(|v| v.as_bool()).unwrap_or(false);
        if muted {
            set_icon(&self.mute, "audio-volume-muted-symbolic", "Unmute");
        } else {
            set_icon(&self.mute, "audio-volume-high-symbolic", "Mute");
        }
        if !self.speed_hold.get() {
            if let Some(speed) = stats.get("speed").and_then(|v| v.as_f64()) {
                self.speed_hold.set(true);
                self.speed.set_active_id(Some(nearest_rate(speed)));
                self.speed_hold.set(false);
            }
        }
        if self.hud_on.get() {
            self.hud.set_text(&stats.to_string());
        }
    }

    pub fn set_immersive(&self, on: bool) {
        self.immersive.set(on);
        let hide = on && !self.revealer.reveals_child();
        set_player_cursor(&self.root, hide);
    }

    fn sync_bar(&self, paused: bool) {
        let was_playing = self.playing.get();
        self.playing.set(!paused);
        if paused {
            self.bar_gen.set(self.bar_gen.get().wrapping_add(1));
            self.revealer.set_reveal_child(true);
            set_player_cursor(&self.root, false);
        } else if !was_playing {
            arm_bar_hide(
                &self.revealer,
                &self.root,
                &self.bar_gen,
                &self.bar_pinned,
                &self.playing,
                &self.seek_drag,
                &self.vol_drag,
                &self.speed_open,
                &self.immersive,
            );
        }
    }

    pub fn set_item(&self, item: &ItemDetail) {
        self.title.set_text(if item.title.is_empty() { "Untitled" } else { &item.title });
        if item.moderation_state == "active" || item.moderation_state.is_empty() {
            self.meta.set_text(&short_id(&item.creator_pubkey, 12));
        } else {
            self.meta.set_text(&format!(
                "{}\n{}",
                short_id(&item.creator_pubkey, 12),
                item.moderation_state
            ));
        }
        self.description.set_text(&item.description);
        clear_box(&self.comments);
        for comment in &item.comments {
            self.comments
                .pack_start(&comment_block(comment, 0, &self.on_reply), false, false, 0);
        }
        self.comments.show_all();
        clear_box(&self.vanguard);
        if item.is_vanguard {
            for action in ["approve", "reject", "quarantine"] {
                let button = gtk::Button::with_label(action);
                let act = action.to_string();
                let cb = Rc::clone(&self.on_vanguard);
                button.connect_clicked(move |_| {
                    if let Some(f) = cb.borrow().as_ref() {
                        f(act.clone());
                    }
                });
                self.vanguard.pack_start(&button, false, false, 0);
            }
            self.vanguard.show_all();
        }
    }

    pub fn set_side(&self, status: Option<&NodeApiStatus>, item: Option<&ItemDetail>, feed: &[FeedItem]) {
        if let Some(status) = status {
            let segments = item.map(|i| i.segment_count).unwrap_or(0);
            self.swarm.set_text(&format!(
                "node {}\npeers {}\nratio {}\nin {}\nout {}\nsegments {segments}",
                short_id(&status.peer_id, 10),
                status.peer_count,
                fmt_ratio(status.ratio),
                fmt_bytes(status.bytes_in),
                fmt_bytes(status.bytes_out),
            ));
        }
        clear_box(&self.up_next);
        let current = item.map(|i| i.id.as_str());
        let mut shown = 0;
        for entry in feed {
            if Some(entry.id.as_str()) == current {
                continue;
            }
            if shown == 8 {
                break;
            }
            shown += 1;
            let peers = if entry.peer_count == 1 {
                "1 peer".to_string()
            } else {
                format!("{} peers", entry.peer_count)
            };
            let label = gtk::Label::new(Some(&format!(
                "{}\n{peers}",
                if entry.title.is_empty() { "Untitled" } else { &entry.title }
            )));
            label.set_xalign(0.0);
            label.set_wrap(true);
            let button = gtk::Button::new();
            button.style_context().add_class("text");
            button.set_relief(gtk::ReliefStyle::None);
            button.set_halign(gtk::Align::Fill);
            button.add(&label);
            let id = entry.id.clone();
            let on_open = Rc::clone(&self.on_open);
            button.connect_clicked(move |_| {
                if let Some(open) = on_open.borrow().as_ref() {
                    open(id.clone());
                }
            });
            self.up_next.pack_start(&button, false, false, 0);
        }
        if shown == 0 {
            let empty = gtk::Label::new(Some("Nothing queued"));
            empty.set_xalign(0.0);
            empty.set_halign(gtk::Align::Start);
            empty.style_context().add_class("quiet");
            self.up_next.pack_start(&empty, false, false, 0);
        }
        self.up_next.show_all();
    }

    pub fn comment_draft(&self) -> (String, Option<String>) {
        let buf = self.comment_entry.buffer().unwrap();
        let body = buf
            .text(&buf.start_iter(), &buf.end_iter(), false)
            .map(|s| s.to_string())
            .unwrap_or_default();
        (body, self.reply.borrow().clone())
    }

    pub fn clear_comment(&self) {
        if let Some(buf) = self.comment_entry.buffer() {
            buf.set_text("");
        }
        *self.reply.borrow_mut() = None;
        self.reply_label.set_text("");
    }

    pub fn set_notice(&self, text: &str) {
        self.meta.set_text(text);
    }

    pub fn set_reply(&self, hash: String) {
        self.reply_label.set_text(&format!("Replying to {}", short_id(&hash, 8)));
        *self.reply.borrow_mut() = Some(hash);
    }
}

fn icon_button(name: &str, tip: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(Some(name), gtk::IconSize::Button);
    button.set_tooltip_text(Some(tip));
    button.set_relief(gtk::ReliefStyle::None);
    button.style_context().add_class("icon");
    button
}

fn set_icon(button: &gtk::Button, name: &str, tip: &str) {
    let image = gtk::Image::from_icon_name(Some(name), gtk::IconSize::Button);
    button.set_image(Some(&image));
    button.set_always_show_image(true);
    button.set_tooltip_text(Some(tip));
}

fn wire_bar(
    picture: &gtk::GLArea,
    controls: &gtk::Box,
    revealer: &gtk::Revealer,
    root: &gtk::Box,
    seek: &gtk::Scale,
    volume: &gtk::Scale,
    speed: &gtk::ComboBoxText,
    pinned: &Rc<Cell<bool>>,
    generation: &Rc<Cell<u32>>,
    playing: &Rc<Cell<bool>>,
    immersive: &Rc<Cell<bool>>,
    speed_open: &Rc<Cell<bool>>,
    seek_drag: &Rc<Cell<bool>>,
    vol_drag: &Rc<Cell<bool>>,
    on_fullscreen: Rc<dyn Fn()>,
) {
    let poke = Rc::new({
        let revealer = revealer.clone();
        let root = root.clone();
        let generation = Rc::clone(generation);
        let pinned = Rc::clone(pinned);
        let playing = Rc::clone(playing);
        let immersive = Rc::clone(immersive);
        let speed_open = Rc::clone(speed_open);
        let seek_drag = Rc::clone(seek_drag);
        let vol_drag = Rc::clone(vol_drag);
        move || {
            revealer.set_reveal_child(true);
            set_player_cursor(&root, false);
            arm_bar_hide(
                &revealer,
                &root,
                &generation,
                &pinned,
                &playing,
                &seek_drag,
                &vol_drag,
                &speed_open,
                &immersive,
            );
        }
    });
    let motion = poke.clone();
    picture.connect_motion_notify_event(move |_, _| {
        (&*motion)();
        glib::Propagation::Proceed
    });
    let toggle = Rc::clone(&on_fullscreen);
    picture.connect_button_press_event(move |_, event| {
        if event.event_type() == gtk::gdk::EventType::DoubleButtonPress && event.button() == 1 {
            toggle();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    let pin_on = Rc::new({
        let pinned = Rc::clone(pinned);
        let generation = Rc::clone(generation);
        let revealer = revealer.clone();
        let root = root.clone();
        move || {
            pinned.set(true);
            generation.set(generation.get().wrapping_add(1));
            revealer.set_reveal_child(true);
            set_player_cursor(&root, false);
        }
    });
    let enter = pin_on.clone();
    controls.connect_enter_notify_event(move |_, event| {
        if event.detail() != gtk::gdk::NotifyType::Inferior {
            (&*enter)();
        }
        glib::Propagation::Proceed
    });
    let leave_poke = poke.clone();
    let pinned_leave = Rc::clone(pinned);
    let playing_leave = Rc::clone(playing);
    let seek_leave = Rc::clone(seek_drag);
    let vol_leave = Rc::clone(vol_drag);
    let speed_leave = Rc::clone(speed_open);
    controls.connect_leave_notify_event(move |_, event| {
        if event.detail() == gtk::gdk::NotifyType::Inferior {
            return glib::Propagation::Proceed;
        }
        pinned_leave.set(false);
        if playing_leave.get() && !seek_leave.get() && !vol_leave.get() && !speed_leave.get() {
            (&*leave_poke)();
        }
        glib::Propagation::Proceed
    });
    let hold = pin_on.clone();
    seek.connect_button_press_event(move |_, _| {
        (&*hold)();
        glib::Propagation::Proceed
    });
    let release = poke.clone();
    let playing_seek = Rc::clone(playing);
    seek.connect_button_release_event(move |_, _| {
        if playing_seek.get() {
            (&*release)();
        }
        glib::Propagation::Proceed
    });
    let hold = pin_on.clone();
    volume.connect_button_press_event(move |_, _| {
        (&*hold)();
        glib::Propagation::Proceed
    });
    let release = poke.clone();
    let playing_vol = Rc::clone(playing);
    volume.connect_button_release_event(move |_, _| {
        if playing_vol.get() {
            (&*release)();
        }
        glib::Propagation::Proceed
    });
    let speed_open_btn = Rc::clone(speed_open);
    let hold = pin_on.clone();
    speed.connect_button_press_event(move |_, _| {
        speed_open_btn.set(true);
        (&*hold)();
        glib::Propagation::Proceed
    });
    let speed_open_pop = Rc::clone(speed_open);
    let after_menu = poke.clone();
    let playing_menu = Rc::clone(playing);
    let pinned_menu = Rc::clone(pinned);
    speed.connect_popup_shown_notify(move |combo| {
        let open = combo.is_popup_shown();
        speed_open_pop.set(open);
        if !open && playing_menu.get() && !pinned_menu.get() {
            (&*after_menu)();
        }
    });
}

fn arm_bar_hide(
    revealer: &gtk::Revealer,
    root: &gtk::Box,
    generation: &Rc<Cell<u32>>,
    pinned: &Rc<Cell<bool>>,
    playing: &Rc<Cell<bool>>,
    seek_drag: &Rc<Cell<bool>>,
    vol_drag: &Rc<Cell<bool>>,
    speed_open: &Rc<Cell<bool>>,
    immersive: &Rc<Cell<bool>>,
) {
    let ticket = generation.get().wrapping_add(1);
    generation.set(ticket);
    let revealer = revealer.clone();
    let root = root.clone();
    let generation = Rc::clone(generation);
    let pinned = Rc::clone(pinned);
    let playing = Rc::clone(playing);
    let seek_drag = Rc::clone(seek_drag);
    let vol_drag = Rc::clone(vol_drag);
    let speed_open = Rc::clone(speed_open);
    let immersive = Rc::clone(immersive);
    glib::timeout_add_local(Duration::from_millis(2500), move || {
        if generation.get() != ticket
            || pinned.get()
            || !playing.get()
            || seek_drag.get()
            || vol_drag.get()
            || speed_open.get()
        {
            return glib::ControlFlow::Break;
        }
        revealer.set_reveal_child(false);
        set_player_cursor(&root, immersive.get());
        glib::ControlFlow::Break
    });
}

fn set_player_cursor(widget: &impl gtk::prelude::WidgetExt, hide: bool) {
    let Some(top) = widget.toplevel() else {
        return;
    };
    let Some(window) = top.window() else {
        return;
    };
    if hide {
        if let Some(display) = gtk::gdk::Display::default() {
            if let Some(cursor) = gtk::gdk::Cursor::from_name(&display, "none") {
                window.set_cursor(Some(&cursor));
                return;
            }
        }
    }
    window.set_cursor(None);
}

fn wire_player(
    player: &Rc<std::sync::Arc<VlcPlayer>>,
    play: &gtk::Button,
    back: &gtk::Button,
    forward: &gtk::Button,
    seek: &gtk::Scale,
    volume: &gtk::Scale,
    mute: &gtk::Button,
    speed: &gtk::ComboBoxText,
    fs: &gtk::Button,
    hud_btn: &gtk::Button,
    hud: &gtk::Label,
    seek_drag: &Rc<Cell<bool>>,
    vol_drag: &Rc<Cell<bool>>,
    speed_hold: &Rc<Cell<bool>>,
    hud_on: &Rc<Cell<bool>>,
    on_fullscreen: Rc<dyn Fn()>,
) {
    let p = Rc::clone(player);
    play.connect_clicked(move |_| {
        let _ = p.toggle_pause();
    });
    let p = Rc::clone(player);
    back.connect_clicked(move |_| {
        let _ = p.seek_relative(-10.0);
    });
    let p = Rc::clone(player);
    forward.connect_clicked(move |_| {
        let _ = p.seek_relative(10.0);
    });
    let drag = Rc::clone(seek_drag);
    seek.connect_button_press_event(move |_, _| {
        drag.set(true);
        glib::Propagation::Proceed
    });
    let drag = Rc::clone(seek_drag);
    seek.connect_button_release_event(move |_, _| {
        drag.set(false);
        glib::Propagation::Proceed
    });
    let p = Rc::clone(player);
    let drag = Rc::clone(seek_drag);
    seek.connect_value_changed(move |scale| {
        if drag.get() {
            let _ = p.seek(scale.value());
        }
    });
    let drag = Rc::clone(vol_drag);
    volume.connect_button_press_event(move |_, _| {
        drag.set(true);
        glib::Propagation::Proceed
    });
    let drag = Rc::clone(vol_drag);
    volume.connect_button_release_event(move |_, _| {
        drag.set(false);
        glib::Propagation::Proceed
    });
    let p = Rc::clone(player);
    let drag = Rc::clone(vol_drag);
    volume.connect_value_changed(move |scale| {
        if drag.get() {
            let _ = p.set_volume(scale.value());
        }
    });
    let p = Rc::clone(player);
    let mute_btn = mute.clone();
    mute.connect_clicked(move |_| {
        let muted = mute_btn.label().map(|s| s.as_str() == "Mute").unwrap_or(true);
        let _ = p.set_mute(muted);
    });
    let p = Rc::clone(player);
    let hold = Rc::clone(speed_hold);
    speed.connect_changed(move |combo| {
        if hold.get() {
            return;
        }
        if let Some(id) = combo.active_id() {
            if let Ok(rate) = id.parse::<f64>() {
                let _ = p.set_speed(rate);
            }
        }
    });
    fs.connect_clicked(move |_| on_fullscreen());
    let hud_on = Rc::clone(hud_on);
    let hud = hud.clone();
    hud_btn.connect_clicked(move |_| {
        let on = !hud_on.get();
        hud_on.set(on);
        hud.set_visible(on);
    });
}

fn nearest_rate(speed: f64) -> &'static str {
    let rates = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
    let mut best = 1.0;
    for rate in rates {
        if (speed - rate).abs() < (speed - best).abs() {
            best = rate;
        }
    }
    match best {
        r if (r - 0.5).abs() < 0.01 => "0.5",
        r if (r - 0.75).abs() < 0.01 => "0.75",
        r if (r - 1.25).abs() < 0.01 => "1.25",
        r if (r - 1.5).abs() < 0.01 => "1.5",
        r if (r - 2.0).abs() < 0.01 => "2",
        _ => "1",
    }
}

fn clear_box(box_: &gtk::Box) {
    let mut kids = Vec::new();
    box_.foreach(|w| kids.push(w.clone()));
    for kid in kids {
        box_.remove(&kid);
    }
}

fn comment_block(
    comment: &CommentNode,
    depth: u32,
    on_reply: &Rc<RefCell<Option<Box<dyn Fn(String)>>>>,
) -> gtk::Box {
    let block = gtk::Box::new(gtk::Orientation::Vertical, 2);
    block.set_margin_start((depth as i32) * 16);
    let head = gtk::Label::new(Some(&short_id(&comment.author_pubkey, 8)));
    head.set_xalign(0.0);
    head.style_context().add_class("quiet");
    let body = gtk::Label::new(Some(&comment.body));
    body.set_xalign(0.0);
    body.set_wrap(true);
    let reply = gtk::Button::with_label("Reply");
    reply.style_context().add_class("text");
    reply.set_relief(gtk::ReliefStyle::None);
    reply.set_halign(gtk::Align::Start);
    let hash = comment.msg_hash.clone();
    let cb = Rc::clone(on_reply);
    reply.connect_clicked(move |_| {
        if let Some(f) = cb.borrow().as_ref() {
            f(hash.clone());
        }
    });
    block.pack_start(&head, false, false, 0);
    block.pack_start(&body, false, false, 0);
    block.pack_start(&reply, false, false, 0);
    for child in &comment.replies {
        block.pack_start(&comment_block(child, depth + 1, on_reply), false, false, 0);
    }
    block
}
