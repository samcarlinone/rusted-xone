//! One working dongle and the controllers connected to it.
//!
//! A `Session` starts once the radio is up and ends with the first error it cannot handle.
//! Virtual gamepads live in `Pads`, outside the session, so that they outlast both short
//! controller dropouts and dongle restarts.

use crate::config::Config;
use crate::gip::{self, Event, Link};
use crate::pad::{Output, PadFactory, PadState, VirtualPad};
use crate::radio::{Led, Radio};
use crate::recorder::{Dir, Level, Recorder};
use crate::usb::{EP_IN_WLAN, Result, Usb};
use crate::wlan::{self, Mac, Message, mac_string};
use std::collections::HashMap;

pub const SEC: u64 = 1_000_000;
const TICK: u64 = SEC / 20;
const HEALTH_INTERVAL: u64 = 5 * SEC;
/// How long controllers may stay silent after a reported crash.
const CRASH_WAIT: u64 = SEC;
const HEALTH_STRIKES: u32 = 3;
/// How long to listen on a channel before trying the next one while pairing.
const PAIR_CHANNEL_TIME: u64 = 2 * SEC;
/// After startup, how long to accept frames the normal filter might drop.
const WIDE_LISTEN: u64 = 60 * SEC;
/// Keep gamepads longer when the dongle itself failed: controllers need time to reconnect.
const DONGLE_GRACE: u64 = 20 * SEC;
const MAX_CLIENTS: usize = 16;

// ---- virtual gamepads ----------------------------------------------------------------

struct PadEntry {
    pad: Box<dyn VirtualPad>,
    state: PadState,
    battery: Option<u8>,
    remove_at: Option<u64>,
}

pub struct Pads {
    factory: Box<dyn PadFactory>,
    entries: HashMap<Mac, PadEntry>,
    rec: Recorder,
    grace: u64,
    retry_create_at: u64,
}

impl Pads {
    pub fn new(factory: Box<dyn PadFactory>, grace_seconds: u64, rec: Recorder) -> Self {
        Self { factory, entries: HashMap::new(), rec, grace: grace_seconds * SEC, retry_create_at: 0 }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn entry(&mut self, mac: &Mac, now: u64) -> Option<&mut PadEntry> {
        if !self.entries.contains_key(mac) {
            if now < self.retry_create_at {
                return None;
            }
            match self.factory.create(mac) {
                Ok(pad) => {
                    self.rec.log(Level::Info, "pad", format!("created gamepad for {}", mac_string(mac)));
                    let entry = PadEntry { pad, state: PadState::default(), battery: None, remove_at: None };
                    self.entries.insert(*mac, entry);
                }
                Err(e) => {
                    self.rec.log(Level::Error, "pad", format!("cannot create gamepad: {e} (is the uhid module loaded?)"));
                    self.retry_create_at = now + SEC;
                    return None;
                }
            }
        }
        self.entries.get_mut(mac)
    }

    fn connect(&mut self, mac: &Mac, now: u64) {
        if let Some(e) = self.entry(mac, now) {
            e.remove_at = None;
        }
    }

    fn update(&mut self, mac: &Mac, now: u64, change: impl FnOnce(&mut PadState)) {
        let Some(e) = self.entry(mac, now) else {
            return;
        };
        e.remove_at = None;
        let before = e.state;
        change(&mut e.state);
        if e.state != before {
            let report = e.state.report();
            let r = e.pad.send(&report);
            self.check(mac, r);
        }
    }

    fn battery(&mut self, mac: &Mac, status: u8, now: u64) {
        let Some(e) = self.entry(mac, now) else {
            return;
        };
        // Sent on even if unchanged, because programs that started later missed the last one.
        let r = e.pad.set_battery(status);
        if e.battery.replace(status) != Some(status) {
            self.rec.log(
                Level::Info,
                "pad",
                format!("{} battery about {}% (status {status:02x})", mac_string(mac), crate::pad::battery_percent(status)),
            );
        }
        self.check(mac, r);
    }

    fn check(&mut self, mac: &Mac, r: std::io::Result<()>) {
        if let Err(e) = r {
            self.rec.log(Level::Warn, "pad", format!("gamepad broke ({e}), will recreate it"));
            self.entries.remove(mac);
        }
    }

    /// Let go of all buttons and sticks, and unplug after `grace` unless the controller returns.
    fn release(&mut self, mac: &Mac, now: u64, grace: u64) {
        if let Some(e) = self.entries.get_mut(mac) {
            e.remove_at = Some(now + grace);
            e.state = PadState::default();
            let r = e.pad.send(&e.state.report());
            self.check(mac, r);
        }
    }

    pub fn dongle_failed(&mut self, now: u64) {
        let grace = if self.grace == 0 { 0 } else { self.grace.max(DONGLE_GRACE) };
        for mac in self.entries.keys().copied().collect::<Vec<_>>() {
            if self.entries.get(&mac).is_some_and(|e| e.remove_at.is_none()) {
                self.release(&mac, now, grace);
            }
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn tick(&mut self, now: u64) {
        let rec = &self.rec;
        self.entries.retain(|mac, e| {
            let keep = e.remove_at.is_none_or(|t| now < t);
            if !keep {
                rec.log(Level::Info, "pad", format!("removed gamepad for {}", mac_string(mac)));
            }
            keep
        });
    }
}

// ---- session -------------------------------------------------------------------------

struct Client {
    mac: Mac,
    link: Link,
    encrypted: bool,
    /// Whether it has sent any data since it associated.
    heard: bool,
}

struct Pairing {
    until: u64,
    /// When to move on to another channel, pushed back by any sign of life.
    hop_at: u64,
}

pub struct Session<U: Usb> {
    pub radio: Radio<U>,
    rec: Recorder,
    cfg: Config,
    clients: [Option<Client>; MAX_CLIENTS],
    pairing: Option<Pairing>,
    wide_until: Option<u64>,
    led: Option<Led>,
    next_health: u64,
    /// `None` until the first check. `Some(false)` if this dongle never passes it.
    health_works: Option<bool>,
    health_strikes: u32,
    /// Channel on which a controller most recently came up.
    pub good_channel: Option<u8>,
    /// When the firmware reported a crash. Cleared by data from a controller.
    crashed_at: Option<u64>,
    foreign_frames: u64,
    malformed: u64,
}

impl<U: Usb> Session<U> {
    /// Take over an initialised radio.
    pub fn start(radio: Radio<U>, cfg: Config, rec: Recorder, now: u64) -> Result<Self> {
        let mut s = Self::attach(radio, cfg, rec, now);
        if s.cfg.pair_on_start {
            s.set_pairing(true, now)?;
        } else {
            // Not advertising pairing, but hearing everything, so that known controllers get
            // through even if the chip's address filter is too strict.
            s.wide_until = Some(now + WIDE_LISTEN);
            s.radio.set_beacon(false, true)?;
        }
        s.update_led()?;
        // Learn right away whether the health check can be trusted on this dongle.
        s.check_health()?;
        s.rec.log(Level::Info, "session", "ready for controllers");
        Ok(s)
    }

    /// Wrap a radio without touching the hardware (used by replay).
    pub fn attach(radio: Radio<U>, cfg: Config, rec: Recorder, now: u64) -> Self {
        Self {
            radio,
            rec,
            cfg,
            clients: std::array::from_fn(|_| None),
            pairing: None,
            wide_until: None,
            led: None,
            next_health: now + HEALTH_INTERVAL,
            health_works: None,
            health_strikes: 0,
            good_channel: None,
            crashed_at: None,
            foreign_frames: 0,
            malformed: 0,
        }
    }

    fn log(&self, level: Level, msg: impl AsRef<str>) {
        self.rec.log(level, "session", msg);
    }

    pub fn connected(&self) -> usize {
        self.clients.iter().flatten().count()
    }

    pub fn is_pairing(&self) -> bool {
        self.pairing.is_some()
    }

    pub fn status(&self) -> String {
        let mut s = format!(
            "dongle: {} on channel {}, pairing {}\ncontrollers: {}\n",
            mac_string(&self.radio.mac),
            self.radio.channel(),
            if self.is_pairing() { "on" } else { "off" },
            self.connected()
        );
        for (i, c) in self.clients.iter().enumerate() {
            if let Some(c) = c {
                let e = if c.encrypted { "encrypted" } else { "not encrypted" };
                s.push_str(&format!("  slot {}: {} ({e})\n", i + 1, mac_string(&c.mac)));
            }
        }
        s.push_str(&format!("frames ignored: {} foreign, {} malformed\n", self.foreign_frames, self.malformed));
        s
    }

    // ---- input -----------------------------------------------------------------------

    pub fn usb_data(&mut self, ep: u8, raw: &[u8], pads: &mut Pads, now: u64) -> Result<()> {
        let us = self.radio.mac;
        let msg = wlan::parse(raw, &us);
        let pipe = if ep == EP_IN_WLAN { 'w' } else { 'c' };
        match &msg {
            // Do not record other people's traffic, only that there was some.
            Message::Ignored(_) => {
                self.foreign_frames += 1;
                return Ok(());
            }
            Message::Data { gip, wcid } => {
                let note = format!("slot {wcid}: {}", gip::describe(gip));
                self.rec.packet(Dir::In, pipe, raw, &note, gip::is_noisy(gip));
            }
            m => self.rec.packet(Dir::In, pipe, raw, &format!("{m:02x?}"), false),
        }
        match msg {
            Message::Ignored(_) => {}
            Message::Malformed(why) => {
                self.malformed += 1;
                self.log(Level::Debug, format!("dropped frame: {why}"));
            }
            Message::Button => {
                self.log(Level::Info, "pairing button pressed");
                self.set_pairing(true, now)?;
            }
            Message::Crash => {
                self.log(Level::Warn, "firmware reported a crash, checking whether it still works");
                self.crashed_at.get_or_insert(now);
            }
            Message::PairRequest(mac) => {
                if self.pairing.is_some() {
                    self.log(Level::Info, format!("pairing with {}", mac_string(&mac)));
                    self.radio.accept_pairing(&mac)?;
                    self.set_pairing(false, now)?;
                } else {
                    self.log(Level::Info, format!("ignored pairing request from {}", mac_string(&mac)));
                }
            }
            Message::Associate(mac) => self.associate(mac, pads, now)?,
            Message::Disassociate(w) => self.lost(w, "disconnected", pads, now)?,
            Message::ClientLost(w) => self.lost(w, "out of contact", pads, now)?,
            Message::EnableEncryption(w) => {
                if let Some(c) = client(&mut self.clients, w) {
                    self.radio.confirm_encryption(w, &c.mac)?;
                    c.encrypted = true;
                    c.link.encryption_on();
                    self.log(Level::Info, format!("slot {w}: encryption on"));
                }
            }
            Message::Data { wcid, gip } => {
                self.crashed_at = None;
                if let Some(p) = &mut self.pairing {
                    p.hop_at = now + PAIR_CHANNEL_TIME;
                }
                if let Some(c) = client(&mut self.clients, wcid) {
                    c.heard = true;
                    c.link.receive(gip, now);
                    self.pump(wcid, pads, now)?;
                }
            }
        }
        Ok(())
    }

    fn associate(&mut self, mac: Mac, pads: &mut Pads, now: u64) -> Result<()> {
        if let Some(p) = &mut self.pairing {
            p.hop_at = now + PAIR_CHANNEL_TIME;
        }
        let known = self.clients.iter().position(|c| c.as_ref().is_some_and(|c| c.mac == mac));
        if let Some(i) = known
            && self.clients[i].as_ref().is_some_and(|c| !c.heard) {
                // It is still waiting for our answer: repeat it. Once it has sent data, asking
                // again means that it started over.
                return self.radio.confirm_association(&mac);
            }
        let Some(i) = known.or_else(|| self.clients.iter().position(Option::is_none)) else {
            self.log(Level::Warn, "all 16 slots in use, controller ignored");
            return Ok(());
        };
        let wcid = i as u8 + 1;
        self.log(Level::Info, format!("slot {wcid}: {} connected", mac_string(&mac)));
        if known.is_some() {
            // Forget the old encryption key before the controller starts over.
            self.radio.clear_key(wcid)?;
            pads.release(&mac, now, pads.grace);
        }
        self.radio.add_client(wcid, &mac)?;
        let link = Link::new(format!("slot {wcid}"), self.cfg.led_brightness, self.rec.clone(), now);
        self.clients[i] = Some(Client { mac, link, encrypted: false, heard: false });
        self.update_led()
    }

    fn lost(&mut self, wcid: u8, why: &str, pads: &mut Pads, now: u64) -> Result<()> {
        let slot = usize::from(wcid).checked_sub(1).and_then(|i| self.clients.get_mut(i));
        let Some(c) = slot.and_then(Option::take) else {
            return Ok(());
        };
        self.log(Level::Info, format!("slot {wcid}: {} {why}", mac_string(&c.mac)));
        pads.release(&c.mac, now, pads.grace);
        self.radio.remove_client(wcid)?;
        self.update_led()
    }

    /// Carry out what a controller's link decided.
    fn pump(&mut self, wcid: u8, pads: &mut Pads, now: u64) -> Result<()> {
        let Some(c) = client(&mut self.clients, wcid) else {
            return Ok(());
        };
        for p in c.link.take_packets() {
            let note = format!("slot {wcid}: {}", gip::describe(&p.data));
            self.radio.send_data(wcid, &c.mac, c.encrypted, &p.data, &note, gip::is_noisy(&p.data))?;
        }
        for e in c.link.take_events() {
            match e {
                Event::Ready => {
                    pads.connect(&c.mac, now);
                    self.good_channel = Some(self.radio.channel());
                }
                Event::Input(i) => pads.update(&c.mac, now, |s| s.set_input(i)),
                Event::Guide(down) => pads.update(&c.mac, now, |s| s.set_guide(down)),
                Event::Battery(s) => pads.battery(&c.mac, s, now),
                Event::SessionKey(k) => self.radio.set_key(wcid, &k)?,
                // Deliberate, so do not keep the gamepad around.
                Event::Off => pads.release(&c.mac, now, 0),
                Event::Unresponsive => {
                    self.log(Level::Warn, format!("slot {wcid}: controller never answered, turning it off"));
                    if let Some(c) = client(&mut self.clients, wcid) {
                        c.link.power_off();
                        for p in c.link.take_packets() {
                            self.radio.send_data(wcid, &c.mac, c.encrypted, &p.data, "power off", false)?;
                        }
                    }
                    return self.lost(wcid, "dropped", pads, now);
                }
            }
        }
        Ok(())
    }

    // ---- requests --------------------------------------------------------------------

    pub fn output(&mut self, mac: &Mac, o: &Output, pads: &mut Pads, now: u64) -> Result<()> {
        let Some(i) = self.clients.iter().position(|c| c.as_ref().is_some_and(|c| c.mac == *mac)) else {
            return Ok(());
        };
        let Output::Rumble { motors, level, timing } = *o;
        if let Some(c) = &mut self.clients[i] {
            c.link.rumble(motors, level, timing, now);
        }
        self.pump(i as u8 + 1, pads, now)
    }

    pub fn set_pairing(&mut self, on: bool, now: u64) -> Result<()> {
        if on {
            let until = now + self.cfg.pairing_seconds * SEC;
            if let Some(p) = &mut self.pairing {
                p.until = until;
                return Ok(());
            }
            self.pairing = Some(Pairing { until, hop_at: now + PAIR_CHANNEL_TIME });
        } else if self.pairing.take().is_none() {
            return Ok(());
        }
        self.wide_until = None;
        self.radio.set_beacon(on, on)?;
        self.log(Level::Info, if on { "pairing on" } else { "pairing off" });
        self.update_led()
    }

    /// Ask every controller to turn itself off.
    pub fn power_off_all(&mut self) -> Result<()> {
        for (i, c) in self.clients.iter_mut().enumerate() {
            if let Some(c) = c {
                c.link.power_off();
                for p in c.link.take_packets() {
                    self.radio.send_data(i as u8 + 1, &c.mac, c.encrypted, &p.data, "power off", false)?;
                }
            }
        }
        Ok(())
    }

    fn update_led(&mut self) -> Result<()> {
        let want = if self.pairing.is_some() {
            Led::Blink
        } else if self.connected() > 0 {
            Led::On
        } else {
            Led::Off
        };
        if self.led != Some(want) {
            self.radio.set_led(want)?;
            self.led = Some(want);
        }
        Ok(())
    }

    // ---- time ------------------------------------------------------------------------

    pub fn next_wake(&self, now: u64) -> u64 {
        let rumble = self.clients.iter().flatten().filter_map(|c| c.link.rumble_due()).min();
        rumble.unwrap_or(u64::MAX).min(now + TICK).max(now)
    }

    pub fn tick(&mut self, pads: &mut Pads, now: u64) -> Result<()> {
        for wcid in 1..=MAX_CLIENTS as u8 {
            if let Some(c) = client(&mut self.clients, wcid) {
                c.link.tick(now);
                self.pump(wcid, pads, now)?;
            }
        }
        if let Some(p) = &self.pairing {
            if now >= p.until {
                self.set_pairing(false, now)?;
            } else if now >= p.hop_at && self.connected() == 0 {
                self.radio.next_channel()?;
                // The beacon names its channel.
                self.radio.set_beacon(true, true)?;
                if let Some(p) = &mut self.pairing {
                    p.hop_at = now + PAIR_CHANNEL_TIME;
                }
            }
        }
        if self.wide_until.is_some_and(|t| now >= t) {
            self.wide_until = None;
            self.radio.set_beacon(false, false)?;
        }
        if self.crashed_at.is_some_and(|t| now >= t + CRASH_WAIT) {
            return Err(crate::usb::Error::Unhealthy("firmware crashed".into()));
        }
        if now >= self.next_health {
            self.next_health = now + HEALTH_INTERVAL;
            self.check_health()?;
        }
        Ok(())
    }

    fn check_health(&mut self) -> Result<()> {
        use crate::usb::Error;
        if self.health_works == Some(false) {
            return Ok(());
        }
        match self.radio.health() {
            Ok(()) => {
                self.health_works = Some(true);
                self.health_strikes = 0;
                Ok(())
            }
            Err(Error::Unhealthy(e)) if self.health_works.is_none() => {
                // A check that fails on a fresh dongle says nothing about its health.
                self.log(Level::Warn, format!("health check not usable on this dongle ({e})"));
                self.health_works = Some(false);
                Ok(())
            }
            Err(e @ Error::Unhealthy(_)) => {
                self.health_strikes += 1;
                self.log(Level::Warn, format!("{e} (strike {})", self.health_strikes));
                if self.health_strikes >= HEALTH_STRIKES { Err(e) } else { Ok(()) }
            }
            Err(e) => Err(e),
        }
    }
}

fn client(clients: &mut [Option<Client>], wcid: u8) -> Option<&mut Client> {
    clients.get_mut(usize::from(wcid).checked_sub(1)?)?.as_mut()
}
