//! One working dongle and the controllers connected to it.
//!
//! A `Session` starts once the radio is up and ends with the first error it cannot handle.
//! Virtual gamepads live in `Pads`, outside the session, so that they outlast both short
//! controller dropouts and dongle restarts.

use crate::config::Config;
use crate::gip::{self, Event, Link};
use crate::pad::{Output, PadFactory, PadState, Rumble, VirtualPad};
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
/// How long a controller that seems lost may take to prove otherwise.
const LOST_WAIT: u64 = 10 * SEC;
/// The same for one that said goodbye itself.
const LEFT_WAIT: u64 = SEC / 5;
/// Controllers that connect the moment the radio starts tend to get stuck. Unanswered, they
/// try again shortly after, and that works.
const SETTLE: u64 = SEC;
/// Stop checking the chip's setup if it still reads back wrong after being repaired this often.
const REPAIRS: u32 = 3;

// ---- virtual gamepads ----------------------------------------------------------------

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
    rec: Recorder,
    grace: u64,
    retry_create_at: u64,
}

impl Pads {
    pub fn new(factory: Box<dyn PadFactory>, grace_seconds: u64, rec: Recorder) -> Self {
        Self {
            factory,
            entries: HashMap::new(),
            rec,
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
    fn keep(&mut self, mac: &Mac, now: u64) {
        let e = self.entries.entry(*mac).or_default();
        e.kept = now;
        e.expires = now + self.grace;
        if e.device.is_some() || now < self.retry_create_at {
            return;
        }
        match self.factory.create(mac) {
            Ok(device) => {
                self.rec.log(
                    Level::Info,
                    "pad",
                    format!("created gamepad for {}", mac_string(mac)),
                );
                e.device = Some(device);
                if let Some(b) = e.battery {
                    self.send(mac, |d| d.set_battery(b));
                }
                self.show(mac);
            }
            Err(err) => {
                self.rec.log(
                    Level::Error,
                    "pad",
                    format!("cannot create gamepad: {err} (is the uhid module loaded?)"),
                );
                self.retry_create_at = now + SEC;
            }
        }
    }

    fn send(&mut self, mac: &Mac, f: impl FnOnce(&mut dyn VirtualPad) -> std::io::Result<()>) {
        if let Some(e) = self.entries.get_mut(mac)
            && let Some(d) = &mut e.device
            && let Err(err) = f(d.as_mut())
        {
            self.rec.log(
                Level::Warn,
                "pad",
                format!("gamepad broke ({err}), will recreate it"),
            );
            e.device = None;
        }
    }

    fn show(&mut self, mac: &Mac) {
        if let Some(e) = self.entries.get(mac) {
            let report = e.state.report();
            self.send(mac, |d| d.send(&report));
        }
    }

    fn update(&mut self, mac: &Mac, change: impl FnOnce(&mut PadState)) {
        if let Some(e) = self.entries.get_mut(mac) {
            let before = e.state;
            change(&mut e.state);
            if e.state != before {
                self.show(mac);
            }
        }
    }

    fn battery(&mut self, mac: &Mac, status: u8) {
        let Some(e) = self.entries.get_mut(mac) else {
            return;
        };
        if e.battery.replace(status) != Some(status) {
            self.rec.log(
                Level::Info,
                "pad",
                format!(
                    "{} battery about {}% (status {status:02x})",
                    mac_string(mac),
                    crate::pad::battery_percent(status)
                ),
            );
        }
        // Sent on even if unchanged, because programs that started later missed the last one.
        self.send(mac, |d| d.set_battery(status));
    }

    /// Remember what a game wants. Whoever is connected to the controller carries it out.
    pub fn request(&mut self, mac: &Mac, o: &Output, now: u64) {
        if let Some(e) = self.entries.get_mut(mac) {
            e.rumble.request(o, now);
        }
    }

    fn rumble(&self, mac: &Mac, now: u64) -> ([u8; 4], u64) {
        self.entries
            .get(mac)
            .map_or(([0; 4], u64::MAX), |e| e.rumble.at(now))
    }

    /// Let go of all buttons and sticks: we no longer know what they are doing.
    fn release(&mut self, mac: &Mac) {
        self.update(mac, |s| *s = PadState::default());
    }

    /// Unplug the gamepad without waiting for the controller to return.
    fn remove(&mut self, mac: &Mac) {
        if let Some(e) = self.entries.get_mut(mac) {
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
            self.release(&mac);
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
        let rec = &self.rec;
        self.entries.retain(|mac, e| {
            let keep = now <= e.expires;
            if !keep {
                rec.log(
                    Level::Info,
                    "pad",
                    format!("removed gamepad for {}", mac_string(mac)),
                );
            }
            keep
        });
    }
}

// ---- session -------------------------------------------------------------------------

struct Client {
    mac: Mac,
    link: Link,
    /// Set when it seems to be gone: when to believe that. Anything it sends proves otherwise.
    lost_at: Option<u64>,
}

/// What the radio is set up to do. Everything about the beacon, the receive filter and the
/// light follows from this and from who is connected.
#[derive(Clone, Copy)]
enum Listening {
    Normal,
    /// Not advertising pairing, but hearing everything, so that known controllers get through
    /// even if the chip's address filter is too strict.
    Wide {
        until: u64,
    },
    /// `hop_at` is when to move on to another channel, pushed back by any sign of life.
    Pairing {
        until: u64,
        hop_at: u64,
    },
}

impl Listening {
    fn pairing(self) -> bool {
        matches!(self, Self::Pairing { .. })
    }
    fn wide(self) -> bool {
        !matches!(self, Self::Normal)
    }
}

/// Whether the chip's registers can tell us how it is doing.
enum Health {
    Untested,
    /// The check failed on a fresh dongle, so it says nothing about its health.
    Unusable,
    Usable {
        strikes: u32,
    },
}

pub struct Session<U: Usb> {
    pub radio: Radio<U>,
    rec: Recorder,
    cfg: Config,
    clients: [Option<Client>; MAX_CLIENTS],
    listening: Listening,
    /// Ignore controllers that connect before this.
    accept_from: u64,
    next_health: u64,
    health: Health,
    /// Repairs of the chip's setup since it was last found in order. `None`: do not check.
    repairs: Option<u32>,
    /// Channel on which a controller most recently came up.
    pub good_channel: Option<u8>,
    /// When the firmware reported a crash. Cleared by data from a controller.
    crashed_at: Option<u64>,
    /// The last sender we did not know, and how often we heard such data.
    stranger: Option<Mac>,
    stray_frames: u64,
    foreign_frames: u64,
    malformed: u64,
}

impl<U: Usb> Session<U> {
    /// Take over an initialised radio.
    pub fn start(radio: Radio<U>, cfg: Config, rec: Recorder, now: u64) -> Result<Self> {
        let mut s = Self::attach(radio, cfg, rec, now);
        s.accept_from = now + SETTLE;
        s.repairs = Some(0);
        s.listening = Listening::Wide {
            until: now + WIDE_LISTEN,
        };
        if s.cfg.pair_on_start {
            s.set_pairing(true, now)?;
        } else {
            s.apply_listening()?;
        }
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
            listening: Listening::Normal,
            accept_from: 0,
            next_health: now + HEALTH_INTERVAL,
            health: Health::Untested,
            repairs: None,
            good_channel: None,
            crashed_at: None,
            stranger: None,
            stray_frames: 0,
            foreign_frames: 0,
            malformed: 0,
        }
    }

    fn log(&self, level: Level, msg: impl AsRef<str>) {
        self.rec.log(level, "session", msg);
    }

    /// Controllers that are there as far as we know.
    pub fn connected(&self) -> usize {
        self.clients
            .iter()
            .flatten()
            .filter(|c| c.lost_at.is_none())
            .count()
    }

    /// Includes controllers that seem to be gone but have not been removed yet.
    pub fn slots_used(&self) -> usize {
        self.clients.iter().flatten().count()
    }

    pub fn is_pairing(&self) -> bool {
        self.listening.pairing()
    }

    fn slot_of(&self, mac: &Mac) -> Option<u8> {
        self.clients
            .iter()
            .position(|c| c.as_ref().is_some_and(|c| c.mac == *mac))
            .map(|i| i as u8 + 1)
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
                let e = if c.link.is_encrypted() {
                    "encrypted"
                } else {
                    "not encrypted"
                };
                let e = if c.lost_at.is_some() {
                    "out of contact"
                } else {
                    e
                };
                s.push_str(&format!("  slot {}: {} ({e})\n", i + 1, mac_string(&c.mac)));
            }
        }
        s.push_str(&format!(
            "frames ignored: {} foreign, {} malformed, {} from controllers that are not connected\n",
            self.foreign_frames, self.malformed, self.stray_frames
        ));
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
            Message::Data { gip, from } => {
                let note = format!("{}: {}", self.name(from), gip::describe(gip));
                self.rec
                    .packet(Dir::In, pipe, raw, &note, gip::is_noisy(gip));
            }
            m => self
                .rec
                .packet(Dir::In, pipe, raw, &format!("{m:02x?}"), false),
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
                self.log(
                    Level::Warn,
                    "firmware reported a crash, checking whether it still works",
                );
                self.crashed_at.get_or_insert(now);
            }
            Message::PairRequest(mac) => {
                if self.is_pairing() {
                    self.log(Level::Info, format!("pairing with {}", mac_string(&mac)));
                    self.radio.accept_pairing(&mac)?;
                    self.set_pairing(false, now)?;
                } else {
                    self.log(
                        Level::Info,
                        format!("ignored pairing request from {}", mac_string(&mac)),
                    );
                }
            }
            Message::Associate(mac) => self.associate(mac, pads, now)?,
            Message::Disassociate(mac) => {
                if let Some(w) = self.slot_of(&mac) {
                    self.suspect(w, "disconnected", LEFT_WAIT, pads, now)?;
                }
            }
            Message::ClientLost(w) => self.suspect(w, "out of contact", LOST_WAIT, pads, now)?,
            Message::EnableEncryption(mac) => {
                if let Some(w) = self.slot_of(&mac)
                    && let Some(c) = client(&mut self.clients, w)
                {
                    let news = !c.link.is_encrypted();
                    if c.link.encryption_requested(now) {
                        self.radio.confirm_encryption(w, &mac)?;
                        if news {
                            self.log(Level::Info, format!("slot {w}: encryption on"));
                        }
                    } else {
                        self.log(
                            Level::Warn,
                            format!("slot {w}: asked for encryption without a key, ignored"),
                        );
                    }
                }
            }
            Message::Data { from, gip } => {
                self.crashed_at = None;
                self.sign_of_life(now);
                let Some(wcid) = self.slot_of(&from) else {
                    self.stray_frames += 1;
                    if self.stranger.replace(from) != Some(from) {
                        self.log(
                            Level::Warn,
                            format!(
                                "{} is sending but not connected, ignored",
                                mac_string(&from)
                            ),
                        );
                    }
                    return Ok(());
                };
                if let Some(c) = client(&mut self.clients, wcid) {
                    c.link.receive(gip, now);
                    if c.lost_at.take().is_some() {
                        self.log(Level::Info, format!("slot {wcid}: still there"));
                        self.update_led()?;
                    }
                    self.pump(wcid, pads, now)?;
                }
            }
        }
        Ok(())
    }

    fn name(&self, mac: &Mac) -> String {
        self.slot_of(mac)
            .map_or_else(|| mac_string(mac), |w| format!("slot {w}"))
    }

    fn sign_of_life(&mut self, now: u64) {
        if let Listening::Pairing { hop_at, .. } = &mut self.listening {
            *hop_at = now + PAIR_CHANNEL_TIME;
        }
    }

    fn associate(&mut self, mac: Mac, pads: &mut Pads, now: u64) -> Result<()> {
        if now < self.accept_from {
            return Ok(());
        }
        self.sign_of_life(now);
        let known = self.slot_of(&mac);
        if let Some(c) = known.and_then(|w| client(&mut self.clients, w))
            && !c.link.spoke()
            && c.lost_at.is_none()
        {
            // It is still waiting for our answer: repeat it. Once it has sent data, asking
            // again means that it started over.
            return self.radio.confirm_association(&mac);
        }
        // Rather than turn it away, take the slot of one that seems to be gone.
        let free = |s: &Self| s.clients.iter().position(Option::is_none);
        let doubtful = |s: &Self| {
            s.clients
                .iter()
                .position(|c| c.as_ref().is_some_and(|c| c.lost_at.is_some()))
        };
        let slot = known.or_else(|| free(self).or_else(|| doubtful(self)).map(|i| i as u8 + 1));
        let Some(wcid) = slot else {
            self.log(Level::Warn, "all 16 slots in use, controller ignored");
            return Ok(());
        };
        self.log(
            Level::Info,
            format!("slot {wcid}: {} connected", mac_string(&mac)),
        );
        if client(&mut self.clients, wcid).is_some() {
            // Forget the old encryption key before the controller starts over.
            self.radio.clear_key(wcid)?;
            pads.release(&mac);
        }
        self.radio.add_client(wcid, &mac)?;
        let link = Link::new(
            format!("slot {wcid}"),
            self.cfg.led_brightness,
            self.rec.clone(),
            now,
        );
        self.clients[usize::from(wcid) - 1] = Some(Client {
            mac,
            link,
            lost_at: None,
        });
        self.update_led()
    }

    /// Something says that a controller is gone. Such news can be wrong or out of date, so let
    /// go of its buttons, ask it, and forget it only if nothing comes back.
    fn suspect(&mut self, wcid: u8, why: &str, wait: u64, pads: &mut Pads, now: u64) -> Result<()> {
        let Some(c) = client(&mut self.clients, wcid) else {
            return Ok(());
        };
        let believe_at = now + wait;
        if c.lost_at.is_some_and(|t| t <= believe_at) {
            return Ok(());
        }
        let first = c.lost_at.replace(believe_at).is_none();
        let mac = c.mac;
        c.link.suspect(now);
        pads.release(&mac);
        if first {
            self.log(
                Level::Info,
                format!("slot {wcid}: {} {why}", mac_string(&mac)),
            );
        }
        self.update_led()
    }

    fn remove(&mut self, wcid: u8, pads: &mut Pads) -> Result<()> {
        let slot = usize::from(wcid)
            .checked_sub(1)
            .and_then(|i| self.clients.get_mut(i));
        let Some(c) = slot.and_then(Option::take) else {
            return Ok(());
        };
        self.log(
            Level::Info,
            format!("slot {wcid}: {} removed", mac_string(&c.mac)),
        );
        pads.release(&c.mac);
        self.radio.remove_client(wcid)?;
        self.update_led()
    }

    fn flush_link(radio: &mut Radio<U>, wcid: u8, c: &mut Client) -> Result<()> {
        for p in c.link.take_packets() {
            let note = format!("slot {wcid}: {}", gip::describe(&p.data));
            radio.send_data(
                wcid,
                &c.mac,
                c.link.is_encrypted(),
                &p.data,
                &note,
                gip::is_noisy(&p.data),
            )?;
        }
        Ok(())
    }

    /// Carry out what a controller's link decided.
    fn pump(&mut self, wcid: u8, pads: &mut Pads, now: u64) -> Result<()> {
        let Some(c) = client(&mut self.clients, wcid) else {
            return Ok(());
        };
        Self::flush_link(&mut self.radio, wcid, c)?;
        for e in c.link.take_events() {
            match e {
                Event::Ready => {
                    pads.keep(&c.mac, now);
                    self.good_channel = Some(self.radio.channel());
                }
                Event::Input(i) => pads.update(&c.mac, |s| s.set_input(i)),
                Event::Guide(down) => pads.update(&c.mac, |s| s.set_guide(down)),
                Event::Battery(s) => pads.battery(&c.mac, s),
                Event::SessionKey(k) => self.radio.set_key(wcid, &k)?,
                // Deliberate, so do not keep the gamepad around.
                Event::Off => {
                    pads.remove(&c.mac);
                    return self.suspect(wcid, "turned off", LEFT_WAIT, pads, now);
                }
                Event::Silent => return self.suspect(wcid, "silent", LOST_WAIT, pads, now),
                Event::Unresponsive => {
                    self.rec.log(
                        Level::Warn,
                        "session",
                        format!("slot {wcid}: controller never answered, turning it off"),
                    );
                    c.link.power_off();
                    Self::flush_link(&mut self.radio, wcid, c)?;
                    return self.remove(wcid, pads);
                }
            }
        }
        Ok(())
    }

    // ---- requests --------------------------------------------------------------------

    pub fn set_pairing(&mut self, on: bool, now: u64) -> Result<()> {
        let until = now + self.cfg.pairing_seconds * SEC;
        match (&mut self.listening, on) {
            (Listening::Pairing { until: u, .. }, true) => {
                *u = until;
                return Ok(());
            }
            (Listening::Pairing { .. }, false) => self.listening = Listening::Normal,
            (_, true) => {
                self.listening = Listening::Pairing {
                    until,
                    hop_at: now + PAIR_CHANNEL_TIME,
                }
            }
            (_, false) => return Ok(()),
        }
        self.apply_listening()?;
        self.log(Level::Info, if on { "pairing on" } else { "pairing off" });
        self.update_led()
    }

    fn apply_listening(&mut self) -> Result<()> {
        self.radio
            .set_beacon(self.listening.pairing(), self.listening.wide())
    }

    /// Ask every controller to turn itself off.
    pub fn power_off_all(&mut self) -> Result<()> {
        for (i, c) in self.clients.iter_mut().enumerate() {
            if let Some(c) = c {
                c.link.power_off();
                Self::flush_link(&mut self.radio, i as u8 + 1, c)?;
            }
        }
        Ok(())
    }

    fn update_led(&mut self) -> Result<()> {
        self.radio.set_led(if self.is_pairing() {
            Led::Blink
        } else if self.connected() > 0 {
            Led::On
        } else {
            Led::Off
        })
    }

    // ---- time ------------------------------------------------------------------------

    pub fn next_wake(&self, pads: &Pads, now: u64) -> u64 {
        let present = self
            .clients
            .iter()
            .flatten()
            .filter(|c| c.lost_at.is_none() && c.link.is_ready());
        let motors = present.map(|c| {
            let (level, until) = pads.rumble(&c.mac, now);
            c.link.motors_due(level).min(until)
        });
        motors.min().unwrap_or(u64::MAX).min(now + TICK).max(now)
    }

    pub fn tick(&mut self, pads: &mut Pads, now: u64) -> Result<()> {
        for wcid in 1..=MAX_CLIENTS as u8 {
            let Some(c) = client(&mut self.clients, wcid) else {
                continue;
            };
            if c.lost_at.is_some_and(|t| now >= t) {
                self.remove(wcid, pads)?;
                continue;
            }
            c.link.tick(c.lost_at.is_some(), now);
            if c.lost_at.is_none() && c.link.is_ready() {
                pads.keep(&c.mac, now);
                let (level, until) = pads.rumble(&c.mac, now);
                c.link.drive_motors(level, until, now);
            }
            self.pump(wcid, pads, now)?;
        }
        match self.listening {
            Listening::Pairing { until, .. } if now >= until => self.set_pairing(false, now)?,
            Listening::Pairing { hop_at, .. } if now >= hop_at && self.connected() == 0 => {
                self.radio.next_channel()?;
                // The beacon names its channel.
                self.apply_listening()?;
                self.sign_of_life(now);
            }
            Listening::Wide { until } if now >= until => {
                self.listening = Listening::Normal;
                self.apply_listening()?;
            }
            _ => {}
        }
        if self.crashed_at.is_some_and(|t| now >= t + CRASH_WAIT) {
            return Err(crate::usb::Error::Unhealthy("firmware crashed".into()));
        }
        if now >= self.next_health {
            self.next_health = now + HEALTH_INTERVAL;
            self.check_health()?;
            self.check_setup()?;
        }
        Ok(())
    }

    fn check_health(&mut self) -> Result<()> {
        use crate::usb::Error;
        let strikes = match self.health {
            Health::Unusable => return Ok(()),
            Health::Untested => None,
            Health::Usable { strikes } => Some(strikes),
        };
        match (self.radio.health(), strikes) {
            (Ok(()), _) => self.health = Health::Usable { strikes: 0 },
            (Err(Error::Unhealthy(e)), None) => {
                self.log(
                    Level::Warn,
                    format!("health check not usable on this dongle ({e})"),
                );
                self.health = Health::Unusable;
            }
            (Err(e @ Error::Unhealthy(_)), Some(strikes)) => {
                let strikes = strikes + 1;
                self.log(Level::Warn, format!("{e} (strike {strikes})"));
                self.health = Health::Usable { strikes };
                if strikes >= HEALTH_STRIKES {
                    return Err(e);
                }
            }
            (Err(e), _) => return Err(e),
        }
        Ok(())
    }

    /// Compare the chip with what we want it to do, and tell it again if it differs.
    fn check_setup(&mut self) -> Result<()> {
        // The light cannot be read, so just repeat it. Not while blinking, which would stutter.
        if !self.is_pairing() {
            self.update_led()?;
        }
        let Some(repairs) = self.repairs else {
            return Ok(());
        };
        if self
            .radio
            .is_set_up(self.listening.pairing(), self.listening.wide())?
        {
            self.repairs = Some(0);
            return Ok(());
        }
        if repairs >= REPAIRS {
            self.log(
                Level::Warn,
                "radio setup does not read back as written, no longer checking it",
            );
            self.repairs = None;
            return Ok(());
        }
        self.log(Level::Warn, "radio lost its setup, repeating it");
        self.repairs = Some(repairs + 1);
        self.apply_listening()
    }
}

fn client(clients: &mut [Option<Client>], wcid: u8) -> Option<&mut Client> {
    clients.get_mut(usize::from(wcid).checked_sub(1)?)?.as_mut()
}
