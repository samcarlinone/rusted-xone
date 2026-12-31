//! `/etc/rusted-xone.conf`: `key = value` lines, `#` comments. Every key is optional.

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
                .is_some_and(|(k, v)| c.set(k.trim(), v.trim()));
            if !ok {
                bad.push(format!("line {}: ignored {line:?}", n + 1));
            }
        }
        (c, bad)
    }

    fn set(&mut self, key: &str, value: &str) -> bool {
        fn put<T>(slot: &mut T, v: Option<T>) -> bool {
            v.map(|v| *slot = v).is_some()
        }
        let flag = || match value {
            "yes" | "true" | "on" | "1" => Some(true),
            "no" | "false" | "off" | "0" => Some(false),
            _ => None,
        };
        let secs = |max: u64| value.parse::<u64>().ok().filter(|v| *v <= max);
        match key {
            "wake" => put(&mut self.wake, flag()),
            "pair_on_start" => put(&mut self.pair_on_start, flag()),
            "pairing_seconds" => put(&mut self.pairing_seconds, secs(600).filter(|v| *v > 0)),
            "grace_seconds" => put(&mut self.grace_seconds, secs(120)),
            "led_brightness" => put(&mut self.led_brightness, secs(50).map(|v| v as u8)),
            "firmware_dir" => put(&mut self.firmware_dir, Some(value.into())),
            "state_file" => put(&mut self.state_file, Some(value.into())),
            _ => false,
        }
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
