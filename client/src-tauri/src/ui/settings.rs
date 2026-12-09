//! Settings bound to the desktop file. Restart is a separate control.

use crate::settings::DesktopSettings;
use gtk::prelude::*;

pub struct SettingsView {
    pub root: gtk::Box,
    peers: gtk::TextView,
    quota: gtk::Entry,
    nat: gtk::ComboBoxText,
    region: gtk::ComboBoxText,
    hwdec: gtk::ComboBoxText,
    advertise: gtk::Entry,
    debt: gtk::Entry,
    work_first: gtk::CheckButton,
    notifications: gtk::CheckButton,
    message: gtk::Label,
}

impl SettingsView {
    pub fn new(initial: &DesktopSettings, on_save: impl Fn() + 'static, on_restart: impl Fn() + 'static) -> Self {
        let peers = gtk::TextView::new();
        peers.set_monospace(true);
        peers.buffer().unwrap().set_text(&initial.bootstrap_peers.join("\n"));
        let peers_scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        peers_scroll.set_size_request(-1, 96);
        peers_scroll.add(&peers);
        let quota = gtk::Entry::new();
        quota.set_text(&initial.quota_mb.to_string());
        let nat = combo(&[("cgnat", "CGNAT"), ("public", "Public")]);
        nat.set_active_id(Some(if initial.nat == "public" { "public" } else { "cgnat" }));
        let region = combo(&[
            ("na-east", "North America (East)"),
            ("na-west", "North America (West)"),
            ("eu", "Europe"),
            ("apac", "Asia Pacific"),
        ]);
        let region_id = match initial.region.as_str() {
            "na-west" | "eu" | "apac" => initial.region.as_str(),
            _ => "na-east",
        };
        region.set_active_id(Some(region_id));
        let hwdec = combo(&[
            ("any", "Auto (any)"),
            ("nvdec", "NVIDIA NVDEC"),
            ("vaapi", "VA-API"),
            ("vdpau", "VDPAU"),
            ("none", "Software only"),
        ]);
        hwdec.set_active_id(Some(normalize_hwdec(&initial.hwdec)));
        let advertise = gtk::Entry::new();
        advertise.set_text(&initial.advertise);
        let debt = gtk::Entry::new();
        debt.set_text(&initial.max_debt_bytes.to_string());
        let work_first = gtk::CheckButton::with_label("Work-first reciprocity");
        work_first.set_active(initial.work_first);
        let notifications = gtk::CheckButton::with_label("Desktop notifications");
        notifications.set_active(initial.notifications);
        let message = gtk::Label::new(None);
        message.set_xalign(0.0);
        message.set_wrap(true);
        let save = gtk::Button::with_label("Save");
        let restart = gtk::Button::with_label("Restart node");
        save.connect_clicked(move |_| on_save());
        restart.connect_clicked(move |_| on_restart());
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.pack_start(&save, false, false, 0);
        actions.pack_start(&restart, false, false, 0);
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_margin(16);
        for (caption, widget) in [
            ("Bootstrap tickets, one per line", peers_scroll.upcast::<gtk::Widget>()),
            ("Quota (MB)", quota.clone().upcast()),
            ("NAT", nat.clone().upcast()),
            ("Region", region.clone().upcast()),
            ("Hardware decode", hwdec.clone().upcast()),
            ("Reachable IP", advertise.clone().upcast()),
            ("Max debt bytes", debt.clone().upcast()),
        ] {
            let label = gtk::Label::new(Some(caption));
            label.set_xalign(0.0);
            root.pack_start(&label, false, false, 0);
            root.pack_start(&widget, false, false, 0);
        }
        root.pack_start(&work_first, false, false, 0);
        root.pack_start(&notifications, false, false, 0);
        root.pack_start(&actions, false, false, 0);
        root.pack_start(&message, false, false, 0);
        Self {
            root,
            peers,
            quota,
            nat,
            region,
            hwdec,
            advertise,
            debt,
            work_first,
            notifications,
            message,
        }
    }

    pub fn read(&self, base: &DesktopSettings) -> DesktopSettings {
        let buf = self.peers.buffer().unwrap();
        let text = buf
            .text(&buf.start_iter(), &buf.end_iter(), false)
            .map(|s| s.to_string())
            .unwrap_or_default();
        let bootstrap_peers = text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        DesktopSettings {
            gateway_base: base.gateway_base.clone(),
            bootstrap_peers,
            work_first: self.work_first.is_active(),
            quota_mb: self.quota.text().parse().unwrap_or(base.quota_mb),
            hwdec: self.hwdec.active_id().map(|s| s.to_string()).unwrap_or_else(|| "any".into()),
            tray_enabled: base.tray_enabled,
            autostart: base.autostart,
            notifications: self.notifications.is_active(),
            nat: self.nat.active_id().map(|s| s.to_string()).unwrap_or_else(|| "cgnat".into()),
            region: self.region.active_id().map(|s| s.to_string()).unwrap_or_else(|| "na-east".into()),
            advertise: self.advertise.text().to_string(),
            max_debt_bytes: self.debt.text().parse().unwrap_or(base.max_debt_bytes),
        }
    }

    pub fn set_message(&self, text: &str) {
        self.message.set_text(text);
    }
}

fn combo(items: &[(&str, &str)]) -> gtk::ComboBoxText {
    let combo = gtk::ComboBoxText::new();
    for (id, label) in items {
        combo.append(Some(id), label);
    }
    combo
}

fn normalize_hwdec(hw: &str) -> &str {
    match hw {
        "auto" | "auto-safe" | "cuda" | "any" => "any",
        "no" | "none" => "none",
        "nvdec" | "vaapi" | "vdpau" => hw,
        _ => "any",
    }
}
