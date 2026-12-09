//! Feed cards. Thumbnails are image bytes, not a document URL.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Cursor;
use std::rc::Rc;

use graft::p2p::FeedItem;
use gtk::prelude::*;

use crate::ui::format::fmt_duration;
use crate::ui::theme;

pub struct FeedView {
    pub root: gtk::ScrolledWindow,
    flow: gtk::FlowBox,
    empty: gtk::Label,
    empty_row: gtk::Box,
    thumbs: RefCell<HashMap<String, gtk::Image>>,
    on_open: Rc<RefCell<Option<Box<dyn Fn(String)>>>>,
    on_studio: Rc<RefCell<Option<Box<dyn Fn()>>>>,
}

impl FeedView {
    pub fn new() -> Self {
        let flow = gtk::FlowBox::new();
        flow.set_selection_mode(gtk::SelectionMode::None);
        flow.set_max_children_per_line(4);
        flow.set_column_spacing(24);
        flow.set_row_spacing(24);
        flow.set_margin(0);
        flow.set_halign(gtk::Align::Start);
        flow.set_homogeneous(false);
        flow.set_no_show_all(true);
        flow.set_visible(false);
        let empty = gtk::Label::new(Some("No items in the feed yet. Join peers or publish from Studio."));
        empty.set_wrap(true);
        empty.set_xalign(0.0);
        empty.set_halign(gtk::Align::Start);
        empty.set_max_width_chars(42);
        empty.set_hexpand(false);
        let on_studio: Rc<RefCell<Option<Box<dyn Fn()>>>> = Rc::new(RefCell::new(None));
        let studio = gtk::Button::with_label("Open Studio");
        let studio_cb = Rc::clone(&on_studio);
        studio.connect_clicked(move |_| {
            if let Some(open) = studio_cb.borrow().as_ref() {
                open();
            }
        });
        studio.set_valign(gtk::Align::Center);
        let empty_row = gtk::Box::new(gtk::Orientation::Horizontal, 16);
        empty_row.pack_start(&empty, false, false, 0);
        empty_row.pack_start(&studio, false, false, 0);
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 8);
        box_.set_margin(32);
        box_.pack_start(&theme::page("Feed"), false, false, 0);
        box_.pack_start(&empty_row, false, false, 0);
        box_.pack_start(&flow, false, false, 0);
        let root = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        root.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        root.set_shadow_type(gtk::ShadowType::None);
        root.add(&box_);
        Self {
            root,
            flow,
            empty,
            empty_row,
            thumbs: RefCell::new(HashMap::new()),
            on_open: Rc::new(RefCell::new(None)),
            on_studio,
        }
    }

    pub fn connect_open(&self, f: impl Fn(String) + 'static) {
        *self.on_open.borrow_mut() = Some(Box::new(f));
    }

    pub fn connect_studio(&self, f: impl Fn() + 'static) {
        *self.on_studio.borrow_mut() = Some(Box::new(f));
    }

    pub fn set_items(&self, items: &[FeedItem]) {
        self.thumbs.borrow_mut().clear();
        let mut kids = Vec::new();
        self.flow.foreach(|w| kids.push(w.clone()));
        for kid in kids {
            self.flow.remove(&kid);
        }
        let empty = items.is_empty();
        self.empty_row.set_visible(empty);
        self.flow.set_no_show_all(empty);
        self.flow.set_visible(!empty);
        for item in items {
            self.flow.add(&self.card(item));
        }
        if empty {
            self.empty_row.show();
        } else {
            self.flow.show_all();
        }
    }

    pub fn set_error(&self, text: &str) {
        self.empty.set_text(text);
        self.empty_row.set_visible(true);
    }

    pub fn set_thumb(&self, id: &str, bytes: &[u8]) {
        let Some(image) = self.thumbs.borrow().get(id).cloned() else {
            return;
        };
        if let Ok(pixbuf) = gtk::gdk_pixbuf::Pixbuf::from_read(Cursor::new(bytes.to_vec())) {
            let fitted = pixbuf.scale_simple(320, 180, gtk::gdk_pixbuf::InterpType::Bilinear);
            image.set_from_pixbuf(fitted.as_ref().or(Some(&pixbuf)));
        }
    }

    fn card(&self, item: &FeedItem) -> gtk::Button {
        let image = gtk::Image::new();
        image.set_hexpand(true);
        image.set_vexpand(true);
        self.thumbs.borrow_mut().insert(item.id.clone(), image.clone());
        let still = gtk::Box::new(gtk::Orientation::Vertical, 0);
        still.set_size_request(320, 180);
        still.style_context().add_class("well");
        still.pack_start(&image, true, true, 0);
        let title = gtk::Label::new(Some(if item.title.is_empty() { "Untitled" } else { &item.title }));
        title.set_xalign(0.0);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.style_context().add_class("display");
        title.style_context().add_class("poster-title");
        let duration = gtk::Label::new(Some(&fmt_duration(item.duration_secs)));
        duration.set_xalign(0.0);
        duration.style_context().add_class("quiet");
        let peers = if item.peer_count == 1 {
            "1 peer".to_string()
        } else {
            format!("{} peers", item.peer_count)
        };
        let peers = gtk::Label::new(Some(&peers));
        peers.set_xalign(0.0);
        peers.style_context().add_class("quiet");
        let body = gtk::Box::new(gtk::Orientation::Vertical, 2);
        body.pack_start(&still, false, false, 0);
        body.pack_start(&title, false, false, 0);
        body.pack_start(&duration, false, false, 0);
        body.pack_start(&peers, false, false, 0);
        if item.moderation_state != "active" && !item.moderation_state.is_empty() {
            let state = gtk::Label::new(Some(&item.moderation_state));
            state.set_xalign(0.0);
            state.style_context().add_class("quiet");
            body.pack_start(&state, false, false, 0);
        }
        body.set_margin_top(0);
        body.set_margin_bottom(8);
        body.set_margin_start(4);
        body.set_margin_end(4);
        let button = gtk::Button::new();
        button.set_relief(gtk::ReliefStyle::None);
        button.style_context().add_class("poster");
        button.add(&body);
        let id = item.id.clone();
        let on_open = Rc::clone(&self.on_open);
        button.connect_clicked(move |_| {
            if let Some(open) = on_open.borrow().as_ref() {
                open(id.clone());
            }
        });
        button
    }
}

pub fn wants_thumb(item: &FeedItem) -> bool {
    item.thumbnail_hash.is_some()
}
