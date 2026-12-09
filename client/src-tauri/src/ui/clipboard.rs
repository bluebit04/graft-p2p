//! GDK clipboard and the native file chooser. No Tauri plugins.

use gtk::gio::prelude::FileExt;
use gtk::prelude::*;

pub fn copy_text(text: &str) {
    let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
    clipboard.set_text(text);
}

pub fn pick_video(parent: &impl IsA<gtk::Window>, on_path: impl Fn(std::path::PathBuf) + 'static) {
    let dialog = gtk::FileChooserNative::new(
        Some("Choose a video"),
        Some(parent),
        gtk::FileChooserAction::Open,
        Some("Open"),
        Some("Cancel"),
    );
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("Video"));
    for pat in ["*.mp4", "*.mkv", "*.webm", "*.mov", "*.avi"] {
        filter.add_pattern(pat);
    }
    dialog.add_filter(filter);
    dialog.connect_response(move |dlg, resp| {
        if resp == gtk::ResponseType::Accept {
            if let Some(file) = dlg.file() {
                if let Some(path) = file.path() {
                    on_path(path);
                }
            }
        }
        dlg.hide();
    });
    dialog.show();
}
