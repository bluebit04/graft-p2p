//! Persisted desktop settings.

use std::{
    fs,
    path::PathBuf,
    process::Command,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopSettings {
    pub gateway_base: String,
    pub bootstrap_peers: Vec<String>,
    pub work_first: bool,
    pub quota_mb: u64,
    pub hwdec: String,
    pub tray_enabled: bool,
    pub autostart: bool,
    pub notifications: bool,
    pub nat: String,
    pub region: String,
    pub advertise: String,
    pub max_debt_bytes: u64,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            gateway_base: "http://127.0.0.1:7101".into(),
            bootstrap_peers: Vec::new(),
            work_first: false,
            quota_mb: 1024,
            hwdec: "any".into(),
            tray_enabled: true,
            autostart: false,
            notifications: true,
            nat: "cgnat".into(),
            region: "na-east".into(),
            advertise: "127.0.0.1".into(),
            max_debt_bytes: 33_554_432,
        }
    }
}

pub fn app_data_dir() -> Result<PathBuf> {
    let dir = dirs::data_dir()
        .context("no data dir")?
        .join("graft-desktop");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn settings_path() -> Result<PathBuf> {
    Ok(app_data_dir()?.join("settings.json"))
}

/// Prefer Tailscale IPv4 when advertise is still the local-only default.
fn maybe_fill_tailscale_advertise(s: &mut DesktopSettings) {
    let cur = s.advertise.trim();
    if !cur.is_empty() && cur != "127.0.0.1" {
        return;
    }
    if let Some(ip) = detect_tailscale_ipv4() {
        s.advertise = ip;
    }
}

fn detect_tailscale_ipv4() -> Option<String> {
    let out = Command::new("tailscale").args(["ip", "-4"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let ip = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if ip.is_empty() || !ip.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    Some(ip)
}

pub fn load_settings() -> DesktopSettings {
    let Ok(path) = settings_path() else {
        let mut d = DesktopSettings::default();
        maybe_fill_tailscale_advertise(&mut d);
        return d;
    };
    let mut s = match fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
        Err(_) => DesktopSettings::default(),
    };
    maybe_fill_tailscale_advertise(&mut s);
    s
}

pub fn save_settings(s: &DesktopSettings) -> Result<DesktopSettings> {
    let mut s = s.clone();
    maybe_fill_tailscale_advertise(&mut s);
    let path = settings_path()?;
    let json = serde_json::to_string_pretty(&s)?;
    fs::write(path, json)?;
    Ok(s)
}

pub fn node_data_dir() -> Result<PathBuf> {
    let dir = app_data_dir()?.join("node-data");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}
