//! Publish a local file through the in-process node.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use gtk::prelude::*;

use crate::ui::theme;

pub struct StudioView {
    pub root: gtk::Box,
    path_label: gtk::Label,
    title: gtk::Entry,
    description: gtk::TextView,
    tags: gtk::Entry,
    publish: gtk::Button,
    result: gtk::Label,
    path: Rc<RefCell<Option<PathBuf>>>,
    busy: Rc<Cell<bool>>,
}

impl StudioView {
    pub fn new(on_pick: impl Fn() + 'static, on_publish: impl Fn(PathBuf, String, String, String) + 'static) -> Self {
        let path_label = gtk::Label::new(Some("No file chosen"));
        path_label.set_xalign(0.0);
        path_label.set_selectable(true);
        let pick = gtk::Button::with_label("Choose file");
        let title = gtk::Entry::new();
        title.set_placeholder_text(Some("Title"));
        let description = gtk::TextView::new();
        description.set_wrap_mode(gtk::WrapMode::Word);
        let desc_scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        desc_scroll.set_size_request(-1, 96);
        desc_scroll.set_shadow_type(gtk::ShadowType::None);
        desc_scroll.style_context().add_class("field");
        desc_scroll.add(&description);
        let tags = gtk::Entry::new();
        tags.set_placeholder_text(Some("Tags, comma separated"));
        let publish = gtk::Button::with_label("Publish");
        publish.set_sensitive(false);
        let result = gtk::Label::new(None);
        result.set_xalign(0.0);
        result.set_wrap(true);
        result.set_selectable(true);
        let path = Rc::new(RefCell::new(None));
        let busy = Rc::new(Cell::new(false));
        pick.connect_clicked(move |_| on_pick());
        let path_pub = Rc::clone(&path);
        let title_pub = title.clone();
        let desc_pub = description.clone();
        let tags_pub = tags.clone();
        let busy_pub = Rc::clone(&busy);
        publish.connect_clicked(move |_| {
            let Some(path) = path_pub.borrow().clone() else {
                return;
            };
            if busy_pub.get() {
                return;
            }
            let title = title_pub.text().to_string();
            let tags = tags_pub.text().to_string();
            let buf = desc_pub.buffer().unwrap();
            let body = buf
                .text(&buf.start_iter(), &buf.end_iter(), false)
                .map(|s| s.to_string())
                .unwrap_or_default();
            on_publish(path, title, body, tags);
        });
        let file = gtk::Box::new(gtk::Orientation::Vertical, 4);
        file.pack_start(&pick, false, false, 0);
        file.pack_start(&path_label, false, false, 0);
        let grid = theme::form_grid();
        theme::form_pair(&grid, 0, "File", &file.upcast(), true);
        theme::form_pair(&grid, 1, "Title", &title.clone().upcast(), false);
        theme::form_pair(&grid, 2, "Description", &desc_scroll.upcast(), true);
        theme::form_pair(&grid, 3, "Tags", &tags.clone().upcast(), false);
        theme::form_pair(&grid, 4, "", &publish.clone().upcast(), false);
        let publish_group = theme::group("Publish");
        publish_group.pack_start(&grid, false, false, 0);
        publish_group.pack_start(&result, false, false, 0);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 24);
        root.set_margin(32);
        theme::cap_form(&root);
        root.pack_start(&theme::page("Studio"), false, false, 0);
        root.pack_start(&publish_group, false, false, 0);
        Self {
            root,
            path_label,
            title,
            description,
            tags,
            publish,
            result,
            path,
            busy,
        }
    }

    pub fn set_path(&self, path: PathBuf) {
        self.path_label.set_text(&path.display().to_string());
        *self.path.borrow_mut() = Some(path);
        self.publish.set_sensitive(!self.busy.get());
    }

    pub fn set_busy(&self, busy: bool) {
        self.busy.set(busy);
        let has_path = self.path.borrow().is_some();
        self.publish.set_sensitive(!busy && has_path);
        self.publish.set_label(if busy { "Publishing…" } else { "Publish" });
    }

    pub fn set_result(&self, text: &str) {
        self.result.set_text(text);
        self.set_busy(false);
    }
}
