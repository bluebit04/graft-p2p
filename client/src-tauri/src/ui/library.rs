//! Quota, pinned items, and cached items.

use std::cell::RefCell;
use std::rc::Rc;

use graft::p2p::{LibraryItem, LibrarySnapshot};
use gtk::prelude::*;

use crate::ui::format::fmt_bytes;
use crate::ui::theme;

pub struct LibraryView {
    pub root: gtk::ScrolledWindow,
    bar: gtk::LevelBar,
    quota: gtk::Label,
    pinned: gtk::ListBox,
    cached: gtk::ListBox,
    on_open: Rc<RefCell<Option<Box<dyn Fn(String)>>>>,
    on_pin: Rc<RefCell<Option<Box<dyn Fn(String, bool)>>>>,
}

impl LibraryView {
    pub fn new() -> Self {
        let bar = gtk::LevelBar::new();
        bar.set_min_value(0.0);
        bar.set_max_value(1.0);
        let quota = gtk::Label::new(Some("Storage"));
        quota.set_xalign(0.0);
        quota.style_context().add_class("quiet");
        let pinned = gtk::ListBox::new();
        let cached = gtk::ListBox::new();
        pinned.set_selection_mode(gtk::SelectionMode::None);
        cached.set_selection_mode(gtk::SelectionMode::None);
        let quota_group = theme::group("Storage quota");
        quota_group.pack_start(&bar, false, false, 0);
        quota_group.pack_start(&quota, false, false, 0);
        let pinned_group = theme::group("Pinned");
        pinned_group.pack_start(&pinned, false, false, 0);
        let cached_group = theme::group("Cached");
        cached_group.pack_start(&cached, false, false, 0);
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 24);
        box_.set_margin(32);
        box_.pack_start(&theme::page("Library"), false, false, 0);
        box_.pack_start(&quota_group, false, false, 0);
        box_.pack_start(&pinned_group, false, false, 0);
        box_.pack_start(&cached_group, false, false, 0);
        let root = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        root.set_shadow_type(gtk::ShadowType::None);
        root.add(&box_);
        Self {
            root,
            bar,
            quota,
            pinned,
            cached,
            on_open: Rc::new(RefCell::new(None)),
            on_pin: Rc::new(RefCell::new(None)),
        }
    }

    pub fn connect_open(&self, f: impl Fn(String) + 'static) {
        *self.on_open.borrow_mut() = Some(Box::new(f));
    }

    pub fn connect_pin(&self, f: impl Fn(String, bool) + 'static) {
        *self.on_pin.borrow_mut() = Some(Box::new(f));
    }

    pub fn set_snapshot(&self, snap: &LibrarySnapshot) {
        let frac = if snap.quota_bytes == 0 {
            0.0
        } else {
            (snap.used_bytes as f64 / snap.quota_bytes as f64).clamp(0.0, 1.0)
        };
        self.bar.set_value(frac);
        self.quota.set_text(&format!(
            "{} / {}",
            fmt_bytes(snap.used_bytes),
            fmt_bytes(snap.quota_bytes)
        ));
        fill_list(&self.pinned, snap.items.iter().filter(|i| i.storage_pinned), &self.on_open, &self.on_pin);
        fill_list(&self.cached, snap.items.iter().filter(|i| !i.storage_pinned), &self.on_open, &self.on_pin);
        self.root.show_all();
    }
}

fn fill_list<'a>(
    list: &gtk::ListBox,
    items: impl Iterator<Item = &'a LibraryItem>,
    on_open: &Rc<RefCell<Option<Box<dyn Fn(String)>>>>,
    on_pin: &Rc<RefCell<Option<Box<dyn Fn(String, bool)>>>>,
) {
    let mut kids = Vec::new();
    list.foreach(|w| kids.push(w.clone()));
    for kid in kids {
        list.remove(&kid);
    }
    let mut any = false;
    for item in items {
        any = true;
        list.add(&row(item, on_open, on_pin));
    }
    if !any {
        let empty = gtk::Label::new(Some("None"));
        empty.set_xalign(0.0);
        empty.style_context().add_class("quiet");
        list.add(&empty);
    }
}

fn row(
    item: &LibraryItem,
    on_open: &Rc<RefCell<Option<Box<dyn Fn(String)>>>>,
    on_pin: &Rc<RefCell<Option<Box<dyn Fn(String, bool)>>>>,
) -> gtk::Box {
    let title = if item.title.is_empty() { item.id.as_str() } else { item.title.as_str() };
    let label = gtk::Label::new(Some(title));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let size = gtk::Label::new(Some(&fmt_bytes(item.size_bytes)));
    size.style_context().add_class("quiet");
    let pin = gtk::Button::with_label(if item.storage_pinned { "Unpin" } else { "Pin" });
    let open = gtk::Button::with_label("Open");
    let id = item.id.clone();
    let pinned = item.storage_pinned;
    let on_pin = Rc::clone(on_pin);
    pin.connect_clicked(move |_| {
        if let Some(f) = on_pin.borrow().as_ref() {
            f(id.clone(), !pinned);
        }
    });
    let id = item.id.clone();
    let on_open = Rc::clone(on_open);
    open.connect_clicked(move |_| {
        if let Some(f) = on_open.borrow().as_ref() {
            f(id.clone());
        }
    });
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_size_request(-1, 32);
    row.set_margin_start(0);
    row.set_margin_end(0);
    row.pack_start(&label, true, true, 0);
    row.pack_start(&size, false, false, 0);
    row.pack_start(&pin, false, false, 0);
    row.pack_start(&open, false, false, 0);
    row
}
