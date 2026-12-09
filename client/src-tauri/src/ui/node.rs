//! This node's status, peers, seeding, and ticket.

use graft::p2p::NodeApiStatus;
use gtk::prelude::*;

use crate::ui::format::{fmt_bytes, fmt_ratio, short_id};

pub struct NodeView {
    pub root: gtk::ScrolledWindow,
    grid: gtk::Grid,
    peers: gtk::ListBox,
    seed: gtk::Button,
}

impl NodeView {
    pub fn new(on_seed: impl Fn(bool) + 'static, on_ticket: impl Fn() + 'static, on_restart: impl Fn() + 'static) -> Self {
        let grid = gtk::Grid::new();
        grid.set_column_spacing(16);
        grid.set_row_spacing(6);
        let peers = gtk::ListBox::new();
        let seed = gtk::Button::with_label("Pause seeding");
        let ticket = gtk::Button::with_label("Copy ticket");
        let restart = gtk::Button::with_label("Restart node");
        ticket.connect_clicked(move |_| on_ticket());
        restart.connect_clicked(move |_| on_restart());
        let seed_btn = seed.clone();
        seed.connect_clicked(move |_| {
            let pause = seed_btn.label().map(|s| s.as_str() == "Pause seeding").unwrap_or(true);
            on_seed(pause);
        });
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        actions.pack_start(&seed, false, false, 0);
        actions.pack_start(&ticket, false, false, 0);
        actions.pack_start(&restart, false, false, 0);
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 12);
        box_.set_margin(16);
        box_.pack_start(&gtk::Label::new(Some("This node")), false, false, 0);
        box_.pack_start(&grid, false, false, 0);
        box_.pack_start(&actions, false, false, 0);
        box_.pack_start(&gtk::Label::new(Some("Peers")), false, false, 0);
        box_.pack_start(&peers, true, true, 0);
        let root = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        root.add(&box_);
        Self {
            root,
            grid,
        peers,
        seed,
    }
}

    pub fn set_status(&self, status: &NodeApiStatus) {
        let rows = [
            ("id", short_id(&status.peer_id, 12)),
            ("region", status.region.clone()),
            ("nat", status.nat_mode.clone()),
            ("relay", status.relay_mode.clone()),
            ("vanguard", if status.vanguard { "yes".into() } else { "no".into() }),
            ("seeding", if status.seeding_paused { "paused".into() } else { "active".into() }),
            ("ratio", fmt_ratio(status.ratio)),
            ("storage", format!("{} / {}", fmt_bytes(status.used_bytes), fmt_bytes(status.quota_bytes))),
        ];
        let mut cells = Vec::new();
        self.grid.foreach(|w| cells.push(w.clone()));
        for cell in cells {
            self.grid.remove(&cell);
        }
        for (i, (k, v)) in rows.iter().enumerate() {
            let key = gtk::Label::new(Some(k));
            key.set_xalign(0.0);
            let val = gtk::Label::new(Some(v));
            val.set_xalign(0.0);
            val.set_selectable(true);
            self.grid.attach(&key, 0, i as i32, 1, 1);
            self.grid.attach(&val, 1, i as i32, 1, 1);
        }
        self.seed.set_label(if status.seeding_paused { "Resume seeding" } else { "Pause seeding" });
        let mut kids = Vec::new();
        self.peers.foreach(|w| kids.push(w.clone()));
        for kid in kids {
            self.peers.remove(&kid);
        }
        if status.peers.is_empty() {
            self.peers.add(&gtk::Label::new(Some("No peers yet")));
        }
        for peer in &status.peers {
            let rtt = peer.rtt_ms.map(|ms| format!("{ms:.1} ms")).unwrap_or_else(|| "—".into());
            let line = gtk::Label::new(Some(&format!(
                "{}   {}   {rtt}",
                short_id(&peer.peer_id, 12),
                if peer.region.is_empty() { "—" } else { &peer.region }
            )));
            line.set_xalign(0.0);
            self.peers.add(&line);
        }
        self.grid.show_all();
        self.peers.show_all();
    }
}
