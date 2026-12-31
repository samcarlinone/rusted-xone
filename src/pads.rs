//! The virtual gamepads and what is known about them.
//!
//! They live outside the session, so that they outlast both short controller dropouts and
//! dongle restarts.

use crate::ids::Mac;
use crate::pad::{Levels, Output, PadFactory, PadState, Rumble, VirtualPad, battery_percent};
use crate::recorder::{Logger, Recorder};
use crate::time::SEC;
use std::collections::HashMap;

/// Keep gamepads longer when the dongle itself failed: controllers need time to reconnect.
const DONGLE_GRACE: u64 = 20 * SEC;

/// What a controller shows and what games want from it. The device follows from this and can be
/// created again at any time.
#[derive(Default)]
struct PadEntry {
    device: Option<Box<dyn VirtualPad>>,
    state: PadState,
    battery: Option<u8>,
    rumble: Rumble,
    /// Last time the controller was known to be connected.
    kept: u64,
    /// The gamepad is unplugged then, unless the controller is confirmed again before.
    expires: u64,
}

pub struct Pads {
    factory: Box<dyn PadFactory>,
    entries: HashMap<Mac, PadEntry>,
    log: Logger,
    grace: u64,
    retry_create_at: u64,
}

impl Pads {
    pub fn new(factory: Box<dyn PadFactory>, grace_seconds: u64, rec: Recorder) -> Self {
        Self {
            factory,
            entries: HashMap::new(),
            log: rec.logger("pad"),
            grace: grace_seconds * SEC,
            retry_create_at: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Confirm that a controller is connected. Must be repeated for as long as it is.
    pub fn keep(&mut self, mac: Mac, now: u64) {
        let e = self.entries.entry(mac).or_default();
        e.kept = now;
        e.expires = now + self.grace;
        if e.device.is_some() || now < self.retry_create_at {
            return;
        }
        match self.factory.create(mac) {
            Ok(device) => {
                self.log.info(format_args!("created gamepad for {}", mac));
                e.device = Some(device);
                if let Some(b) = e.battery {
                    self.send(mac, |d| d.set_battery(b));
                }
                self.show(mac);
            }
            Err(err) => {
                self.log.error(format_args!(
                    "cannot create gamepad: {err} (is the uhid module loaded?)"
                ));
                self.retry_create_at = now + SEC;
            }
        }
    }

    fn send(&mut self, mac: Mac, f: impl FnOnce(&mut dyn VirtualPad) -> std::io::Result<()>) {
        if let Some(e) = self.entries.get_mut(&mac)
            && let Some(d) = &mut e.device
            && let Err(err) = f(d.as_mut())
        {
            self.log
                .warn(format_args!("gamepad broke ({err}), will recreate it"));
            e.device = None;
        }
    }

    fn show(&mut self, mac: Mac) {
        if let Some(e) = self.entries.get(&mac) {
            let report = e.state.report();
            self.send(mac, |d| d.send(&report));
        }
    }

    pub fn update(&mut self, mac: Mac, change: impl FnOnce(&mut PadState)) {
        if let Some(e) = self.entries.get_mut(&mac) {
            let before = e.state;
            change(&mut e.state);
            if e.state != before {
                self.show(mac);
            }
        }
    }

    pub fn battery(&mut self, mac: Mac, status: u8) {
        let Some(e) = self.entries.get_mut(&mac) else {
            return;
        };
        if e.battery.replace(status) != Some(status) {
            self.log.info(format_args!(
                "{} battery about {}% (status {status:02x})",
                mac,
                battery_percent(status)
            ));
        }
        // Sent on even if unchanged, because programs that started later missed the last one.
        self.send(mac, |d| d.set_battery(status));
    }

    /// Remember what a game wants. Whoever is connected to the controller carries it out.
    pub fn request(&mut self, mac: Mac, o: &Output, now: u64) {
        if let Some(e) = self.entries.get_mut(&mac) {
            e.rumble.request(o, now);
        }
    }

    pub fn rumble(&self, mac: Mac, now: u64) -> (Levels, u64) {
        self.entries
            .get(&mac)
            .map_or(([0; 4], u64::MAX), |e| e.rumble.at(now))
    }

    /// Let go of all buttons and sticks: we no longer know what they are doing.
    pub fn release(&mut self, mac: Mac) {
        self.update(mac, |s| *s = PadState::default());
    }

    /// Unplug the gamepad without waiting for the controller to return.
    pub fn remove(&mut self, mac: Mac) {
        if let Some(e) = self.entries.get_mut(&mac) {
            e.expires = 0;
        }
    }

    /// Controllers need time to reconnect. That time runs from when they were last connected,
    /// so a dongle that keeps failing does not extend it.
    pub fn dongle_failed(&mut self) {
        let grace = if self.grace == 0 {
            0
        } else {
            self.grace.max(DONGLE_GRACE)
        };
        for mac in self.entries.keys().copied().collect::<Vec<_>>() {
            self.release(mac);
            if let Some(e) = self.entries.get_mut(&mac)
                && e.expires != 0
            {
                e.expires = e.expires.max(e.kept + grace);
            }
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn tick(&mut self, now: u64) {
        self.entries.retain(|mac, e| {
            let keep = now <= e.expires;
            if !keep {
                self.log.info(format_args!("removed gamepad for {mac}"));
            }
            keep
        });
    }
}
