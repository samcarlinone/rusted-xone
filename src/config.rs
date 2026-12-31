//! `/etc/rusted-xone.conf`: `key = value` lines, `#` comments. Every key is optional.

use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

pub const CONFIG_PATH: &str = "/etc/rusted-xone.conf";
pub const HOME_DIR: &str = "/home/.rusted-xone";
pub const SOCKET_PATH: &str = "/run/rusted-xone.sock";

#[derive(Debug, Clone)]
pub struct Config {
    /// Let a controller wake the machine from sleep.
    pub wake: bool,
    /// Open pairing for `pairing_seconds` whenever the dongle starts.
    pub pair_on_start: bool,
    pub pairing_seconds: u64,
    /// Keep the virtual gamepad this long after a controller drops out.
    pub grace_seconds: u64,
    /// Guide button brightness, 0-50.
    pub led_brightness: u8,
    pub firmware_dir: PathBuf,
    pub state_file: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            wake: true,
            pair_on_start: false,
            pairing_seconds: 60,
            grace_seconds: 5,
            led_brightness: 20,
            firmware_dir: Path::new(HOME_DIR).join("firmware"),
            state_file: Path::new(HOME_DIR).join("state"),
        }
    }
}

impl Config {
    /// Parse a config. Bad lines are skipped and described in the returned list, because a
    /// typo should not cost anyone their controllers.
    pub fn parse(text: &str) -> (Self, Vec<String>) {
        let mut c = Self::default();
        let mut bad = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let ok = line
                .split_once('=')
                .and_then(|(k, v)| c.set(k.trim(), v.trim()))
                .is_some();
            if !ok {
                bad.push(format!("line {}: ignored {line:?}", n + 1));
            }
        }
        (c, bad)
    }

    /// `None` if the key is unknown or the value makes no sense for it.
    fn set(&mut self, key: &str, value: &str) -> Option<()> {
        let flag = || match value {
            "yes" | "true" | "on" | "1" => Some(true),
            "no" | "false" | "off" | "0" => Some(false),
            _ => None,
        };
        let number =
            |allowed: RangeInclusive<u64>| value.parse().ok().filter(|v| allowed.contains(v));
        match key {
            "wake" => self.wake = flag()?,
            "pair_on_start" => self.pair_on_start = flag()?,
            "pairing_seconds" => self.pairing_seconds = number(1..=600)?,
            "grace_seconds" => self.grace_seconds = number(0..=120)?,
            "led_brightness" => self.led_brightness = number(0..=50)? as u8,
            "firmware_dir" => self.firmware_dir = value.into(),
            "state_file" => self.state_file = value.into(),
            _ => return None,
        }
        Some(())
    }

    pub fn load(path: &Path) -> (Self, Vec<String>) {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Self::default(), Vec::new()),
            Err(e) => (
                Self::default(),
                vec![format!("cannot read {}: {e}", path.display())],
            ),
        }
    }
}
