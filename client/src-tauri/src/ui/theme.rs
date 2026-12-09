//! Night walls. Fraunces is sea. The mark and the seek are rose. The empty picture is the same night.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use gtk::prelude::*;

const CSS: &str = r#"
window.graft {
  background-color: #141A22;
  color: #E7EEF4;
  font-family: "Source Sans 3";
  font-size: 14px;
}

window.graft box,
window.graft stack,
window.graft scrolledwindow,
window.graft viewport,
window.graft list,
window.graft list > row {
  background-color: #141A22;
  background-image: none;
  color: #E7EEF4;
}

window.graft label {
  color: #E7EEF4;
}

window.graft label.quiet,
window.graft headerbar .subtitle {
  color: #8B97A6;
  font-size: 13px;
  font-weight: 400;
}

window.graft label.display,
window.graft headerbar .title {
  font-family: Fraunces;
  font-weight: 600;
  color: #6FB3C4;
}

window.graft label.wordmark {
  font-size: 28px;
  padding: 4px 4px 12px 4px;
}

window.graft label.page {
  font-size: 28px;
  padding-bottom: 8px;
}

window.graft label.poster-title {
  font-size: 16px;
}

window.graft label.watch-title {
  font-size: 26px;
}

window.graft label.section {
  font-weight: 600;
  font-size: 15px;
  padding-top: 10px;
  padding-bottom: 2px;
}

window.graft headerbar {
  background-color: #141A22;
  background-image: none;
  border: none;
  box-shadow: none;
}

window.graft headerbar .title {
  font-size: 18px;
}

window.graft headerbar button.titlebutton {
  color: #E7EEF4;
  background-color: transparent;
  border: none;
  box-shadow: none;
  padding: 8px;
  margin: 0 2px;
  min-width: 18px;
  min-height: 18px;
  background-repeat: no-repeat;
  background-position: center;
  background-size: 16px 16px;
}

window.graft headerbar button.titlebutton.close {
  background-image: -gtk-recolor(url("/usr/share/themes/Breeze/assets/breeze-close-symbolic.svg"), color #E7EEF4);
}

window.graft headerbar button.titlebutton.maximize {
  background-image: -gtk-recolor(url("/usr/share/themes/Breeze/assets/breeze-maximize-symbolic.svg"), color #E7EEF4);
}

window.graft headerbar button.titlebutton.minimize {
  background-image: -gtk-recolor(url("/usr/share/themes/Breeze/assets/breeze-minimize-symbolic.svg"), color #E7EEF4);
}

window.graft headerbar button.titlebutton:hover,
window.graft headerbar button.titlebutton.close:hover {
  background-color: transparent;
  color: #C43B6E;
}

window.graft box.sidebar {
  border: none;
  padding: 12px 10px 12px 16px;
}

window.graft list.nav {
  background-color: transparent;
  border: none;
}

window.graft list.nav > row {
  border: none;
  background-color: transparent;
  padding: 0;
  min-height: 28px;
}

window.graft list.nav > row label {
  color: #8B97A6;
  font-weight: 400;
}

window.graft list.nav > row:hover,
window.graft list.nav > row:selected,
window.graft list.nav > row:focus,
window.graft list.nav > row:selected:focus {
  background-color: transparent;
  background-image: none;
  border: none;
  outline: none;
  box-shadow: none;
}

window.graft list.nav > row:selected label {
  color: #E7EEF4;
  font-weight: 600;
}

window.graft box.mark {
  background-color: transparent;
  min-width: 3px;
}

window.graft list.nav > row:selected box.mark {
  background-color: #C43B6E;
}

window.graft button:not(.titlebutton) {
  background-color: transparent;
  background-image: none;
  color: #E7EEF4;
  border: none;
  border-radius: 0;
  box-shadow: none;
  padding: 2px 0;
}

window.graft button:not(.titlebutton):hover,
window.graft button:not(.titlebutton):focus {
  background-color: transparent;
  color: #C43B6E;
  border: none;
}

window.graft button:not(.titlebutton):disabled {
  color: #8B97A6;
  background-color: transparent;
}

window.graft button.poster,
window.graft button.text {
  background-color: transparent;
  border-color: transparent;
  padding: 0;
  border-radius: 0;
}

window.graft button.poster:hover,
window.graft button.text:hover,
window.graft button.icon:hover {
  background-color: transparent;
  color: #C43B6E;
}

window.graft button.poster:hover label.poster-title {
  color: #C43B6E;
}

window.graft button.poster:focus,
window.graft button.text:focus {
  border: none;
  color: #C43B6E;
}

window.graft button.text {
  padding: 2px 0;
}

window.graft button.icon {
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  padding: 4px;
  min-width: 28px;
  min-height: 28px;
}

window.graft button.icon:focus {
  border: none;
  color: #C43B6E;
}

window.graft box.well,
window.graft glarea {
  background-color: #141A22;
  border: none;
}

window.graft overlay,
window.graft revealer {
  background-color: transparent;
  border: none;
}

window.graft box.transport,
window.graft box.transport box {
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  color: #E7EEF4;
}

window.graft box.transport {
  padding: 8px 20px 14px;
}

window.graft box.watch-detail {
  padding: 32px;
  background-color: #141A22;
  background-image: none;
}

window.graft box.side {
  border: none;
}

window.graft box.side label.section {
  padding-top: 0;
}

window.graft scale trough {
  background-color: #2A3544;
  border: none;
  min-height: 2px;
}

window.graft scale highlight {
  background-color: #8B97A6;
  border: none;
}

window.graft scale.seek highlight {
  background-color: #C43B6E;
}

window.graft scale slider {
  background-color: #E7EEF4;
  border: none;
  border-radius: 3px;
  min-width: 6px;
  min-height: 6px;
}

window.graft scale:focus slider {
  background-color: #C43B6E;
}

window.graft entry {
  background-color: transparent;
  background-image: none;
  color: #E7EEF4;
  border-style: solid;
  border-width: 0 0 1px 0;
  border-color: #2A3544;
  border-radius: 0;
  box-shadow: none;
  min-height: 24px;
  padding: 4px 0;
  caret-color: #C43B6E;
}

window.graft entry:focus {
  border-color: #C43B6E;
}

window.graft scrolledwindow {
  border: none;
}

window.graft scrolledwindow.field {
  border-style: solid;
  border-width: 0 0 1px 0;
  border-color: #2A3544;
  background-color: transparent;
}

window.graft textview,
window.graft textview text {
  background-color: transparent;
  color: #E7EEF4;
}

window.graft textview:focus {
  border-color: #C43B6E;
}

window.graft combobox button {
  background-color: transparent;
  background-image: none;
  color: #E7EEF4;
  border-style: solid;
  border-width: 0 0 1px 0;
  border-color: #2A3544;
  border-radius: 0;
  box-shadow: none;
  padding: 4px 0;
}

window.graft combobox button:hover,
window.graft combobox button:focus {
  background-color: transparent;
  border-color: #C43B6E;
  color: #E7EEF4;
}

window.graft checkbutton label {
  color: #E7EEF4;
}

window.graft list {
  border: none;
}

window.graft list > row {
  border: none;
  padding: 0;
  background-color: transparent;
}

window.graft list > row:hover {
  background-color: transparent;
}

window.graft levelbar {
  min-height: 3px;
}

window.graft levelbar block.filled {
  background-color: #C43B6E;
  border: none;
  min-height: 3px;
}

window.graft levelbar block.empty {
  background-color: #2A3544;
  border: none;
}

window.graft selection {
  background-color: #2A3544;
  color: #E7EEF4;
}
"#;

#[link(name = "fontconfig")]
unsafe extern "C" {
    fn FcConfigAppFontAddDir(config: *mut libc::c_void, dir: *const u8) -> i32;
}

/// Register the vendored faces before GTK initializes Fontconfig.
pub fn register_fonts() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/fonts");
    if !dir.is_dir() {
        tracing::warn!("font directory missing: {}", dir.display());
        return;
    }
    let Ok(path) = CString::new(dir.as_os_str().as_bytes().to_vec()) else {
        tracing::warn!("font path is not a C string");
        return;
    };
    let added = unsafe { FcConfigAppFontAddDir(std::ptr::null_mut(), path.as_ptr() as *const u8) };
    if added == 0 {
        tracing::warn!("fontconfig rejected {}", dir.display());
    } else {
        tracing::info!("fonts {}", dir.display());
    }
}

pub fn install() {
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_application_prefer_dark_theme(true);
    }
    let provider = gtk::CssProvider::new();
    if let Err(err) = provider.load_from_data(CSS.as_bytes()) {
        tracing::error!("theme css: {err}");
        return;
    }
    let Some(screen) = gtk::gdk::Screen::default() else {
        tracing::error!("theme css: no screen");
        return;
    };
    gtk::StyleContext::add_provider_for_screen(
        &screen,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    tracing::info!("theme ready");
}

pub fn page(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.style_context().add_class("display");
    label.style_context().add_class("page");
    label
}

pub fn form_grid() -> gtk::Grid {
    let grid = gtk::Grid::new();
    grid.set_column_spacing(16);
    grid.set_row_spacing(8);
    grid
}

pub fn form_pair(grid: &gtk::Grid, row: i32, caption: &str, widget: &gtk::Widget, top: bool) {
    let label = field(caption);
    label.set_valign(if top { gtk::Align::Start } else { gtk::Align::Center });
    label.set_size_request(168, -1);
    widget.set_hexpand(true);
    widget.set_halign(gtk::Align::Fill);
    grid.attach(&label, 0, row, 1, 1);
    grid.attach(widget, 1, row, 1, 1);
}

pub fn group(title: &str) -> gtk::Box {
    let box_ = gtk::Box::new(gtk::Orientation::Vertical, 8);
    box_.pack_start(&section(title), false, false, 0);
    box_
}

pub fn section(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.style_context().add_class("section");
    label
}

pub fn field(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.style_context().add_class("quiet");
    label
}

pub fn cap_form(box_: &gtk::Box) {
    box_.set_halign(gtk::Align::Start);
    box_.set_hexpand(false);
    box_.set_size_request(560, -1);
    box_.style_context().add_class("form");
}
