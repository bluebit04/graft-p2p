//! Feed cards. Thumbnails are image bytes, not a document URL.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Cursor;
use std::rc::Rc;

use graft::p2p::FeedItem;
use gtk::prelude::*;

use crate::ui::format::{fmt_duration, short_id};

pub struct FeedView {
    pub root: gtk::ScrolledWindow,
    flow: gtk::FlowBox,
    empty: gtk::Label,
    thumbs: RefCell<HashMap<String, gtk::Image>>,
    on_open: Rc<RefCell<Option<Box<dyn Fn(String)>>>>,
}

impl FeedView {
    pub fn new() -> Self {
        let flow = gtk::FlowBox::new();
        flow.set_selection_mode(gtk::SelectionMode::None);
        flow.set_max_children_per_line(4);
        flow.set_column_spacing(12);
        flow.set_row_spacing(12);
        flow.set_margin(12);
        let empty = gtk::Label::new(Some("No items in the feed yet. Join peers or publish from Studio."));
        empty.set_wrap(true);
        empty.set_margin(24);
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 8);
        box_.pack_start(&empty, false, false, 0);
        box_.pack_start(&flow, true, true, 0);
        let root = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        root.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        root.add(&box_);
        Self {
            root,
            flow,
            empty,
            thumbs: RefCell::new(HashMap::new()),
            on_open: Rc::new(RefCell::new(None)),
        }
    }

    pub fn connect_open(&self, f: impl Fn(String) + 'static) {
        *self.on_open.borrow_mut() = Some(Box::new(f));
    }

    pub fn set_items(&self, items: &[FeedItem]) {
        self.thumbs.borrow_mut().clear();
        let mut kids = Vec::new();
        self.flow.foreach(|w| kids.push(w.clone()));
        for kid in kids {
            self.flow.remove(&kid);
        }
        let empty = items.is_empty();
        self.empty.set_visible(empty);
        self.flow.set_visible(!empty);
        for item in items {
            self.flow.add(&self.card(item));
        }
        self.flow.show_all();
        if empty {
            self.empty.show();
        }
    }

    pub fn set_error(&self, text: &str) {
        self.empty.set_text(text);
        self.empty.set_visible(true);
    }

    pub fn set_thumb(&self, id: &str, bytes: &[u8]) {
        let Some(image) = self.thumbs.borrow().get(id).cloned() else {
            return;
        };
        if let Ok(pixbuf) = gtk::gdk_pixbuf::Pixbuf::from_read(Cursor::new(bytes.to_vec())) {
            image.set_from_pixbuf(Some(&pixbuf));
        }
    }

    fn card(&self, item: &FeedItem) -> gtk::Button {
        let image = gtk::Image::new();
        image.set_size_request(240, 135);
        self.thumbs.borrow_mut().insert(item.id.clone(), image.clone());
        let title = gtk::Label::new(Some(if item.title.is_empty() { "Untitled" } else { &item.title }));
        title.set_xalign(0.0);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let meta = gtk::Label::new(Some(&format!(
            "{} · {} peers · {} · {}",
            short_id(&item.creator_pubkey, 8),
            item.peer_count,
            fmt_duration(item.duration_secs),
            item.moderation_state
        )));
        meta.set_xalign(0.0);
        meta.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 4);
        body.pack_start(&image, false, false, 0);
        body.pack_start(&title, false, false, 0);
        body.pack_start(&meta, false, false, 0);
        body.set_margin(8);
        let button = gtk::Button::new();
        button.set_relief(gtk::ReliefStyle::None);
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
