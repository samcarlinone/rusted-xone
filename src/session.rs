//! One working dongle and the controllers connected to it.
//!
//! A `Session` starts once the radio is up and ends with the first error it cannot handle.
use crate::config::Config;
use crate::gip::{Event, Link};
use crate::ids::{Mac, Slot};
use crate::packet::{Describe, is_noisy};
use crate::pads::Pads;
use crate::radio::{Led, Radio};
use crate::recorder::{Dir, Logger, Recorder};
use crate::time::SEC;
use crate::usb::{EP_IN_WLAN, Error, Result, Usb};
use crate::wlan::{self, Message};
use std::fmt::{self, Write as _};

const TICK: u64 = SEC / 20;
/// The same while no controller is connected. Sleep longer to save the battery.
const IDLE_TICK: u64 = SEC / 4;
const HEALTH_INTERVAL: u64 = 5 * SEC;
/// How long controllers may stay silent after a reported crash.
const CRASH_WAIT: u64 = SEC;
const HEALTH_STRIKES: u32 = 3;
/// How long to listen on a channel before trying the next one while pairing.
const PAIR_CHANNEL_TIME: u64 = 2 * SEC;
/// After startup, how long to accept frames the normal filter might drop.
const WIDE_LISTEN: u64 = 60 * SEC;
/// How long a controller that seems lost may take to prove otherwise.
const LOST_WAIT: u64 = 10 * SEC;
/// The same for one that said goodbye itself.
const LEFT_WAIT: u64 = SEC / 5;
/// Controllers that connect the moment the radio starts tend to get stuck. Unanswered, they
/// try again shortly after, and that works.
const SETTLE: u64 = SEC;
/// Stop checking the chip's setup if it still reads back wrong after being repaired this often.
const REPAIRS: u32 = 3;

// ---- session -------------------------------------------------------------------------

struct Client {
    mac: Mac,
    link: Link,
    /// Set when it seems to be gone: when to believe that. Anything it sends proves otherwise.
    lost_at: Option<u64>,
}

impl Client {
    fn is_present(&self) -> bool {
        self.lost_at.is_none()
    }

    fn status(&self) -> &'static str {
        match (self.lost_at, self.link.is_encrypted()) {
            (Some(_), _) => "out of contact",
            (None, true) => "encrypted",
            (None, false) => "not encrypted",
        }
    }
}

/// Our copy of the chip's table of controllers.
struct Clients([Option<Client>; Slot::COUNT]);

impl Clients {
    fn entry(&mut self, slot: Slot) -> &mut Option<Client> {
        &mut self.0[usize::from(slot.index())]
    }

    fn get(&mut self, slot: Slot) -> Option<&mut Client> {
        self.entry(slot).as_mut()
    }

    fn iter(&self) -> impl Iterator<Item = (Slot, &Client)> {
        Slot::all()
            .zip(&self.0)
            .filter_map(|(slot, c)| Some((slot, c.as_ref()?)))
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = (Slot, &mut Client)> {
        Slot::all()
            .zip(&mut self.0)
            .filter_map(|(slot, c)| Some((slot, c.as_mut()?)))
    }

    fn slot_of(&self, mac: Mac) -> Option<Slot> {
        self.iter()
            .find_map(|(slot, c)| (c.mac == mac).then_some(slot))
    }

    fn find(&mut self, mac: Mac) -> Option<(Slot, &mut Client)> {
        self.iter_mut().find(|(_, c)| c.mac == mac)
    }

    /// A place for a new controller. Rather than turn it away, take the place of one that
    /// seems to be gone.
    fn vacancy(&self) -> Option<Slot> {
        let empty = Slot::all().zip(&self.0).find(|(_, c)| c.is_none());
        let doubtful = || {
            self.iter()
                .find(|(_, c)| !c.is_present())
                .map(|(slot, _)| slot)
        };
        empty.map(|(slot, _)| slot).or_else(doubtful)
    }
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
    log: Logger,
    cfg: Config,
    clients: Clients,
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
        s.log.info("ready for controllers");
        Ok(s)
    }

    /// Wrap a radio without touching the hardware (used by replay).
    pub fn attach(radio: Radio<U>, cfg: Config, rec: Recorder, now: u64) -> Self {
        Self {
            radio,
            log: rec.logger("session"),
            rec,
            cfg,
            clients: Clients(std::array::from_fn(|_| None)),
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

    /// Controllers that are there as far as we know.
    pub fn connected(&self) -> usize {
        self.clients.iter().filter(|(_, c)| c.is_present()).count()
    }

    /// Includes controllers that seem to be gone but have not been removed yet.
    pub fn slots_used(&self) -> usize {
        self.clients.iter().count()
    }

    pub fn is_pairing(&self) -> bool {
        self.listening.pairing()
    }

    pub fn status(&self) -> String {
        let mut s = format!(
            "dongle: {} on channel {}, pairing {}\ncontrollers: {}\n",
            self.radio.mac,
            self.radio.channel(),
            if self.is_pairing() { "on" } else { "off" },
            self.connected()
        );
        for (slot, c) in self.clients.iter() {
            let _ = writeln!(s, "  {slot}: {} ({})", c.mac, c.status());
        }
        let _ = writeln!(
            s,
            "frames ignored: {} foreign, {} malformed, {} from controllers that are not connected",
            self.foreign_frames, self.malformed, self.stray_frames
        );
        s
    }

    // ---- input -----------------------------------------------------------------------

    pub fn usb_data(&mut self, ep: u8, raw: &[u8], pads: &mut Pads, now: u64) -> Result<()> {
        let msg = wlan::parse(raw, self.radio.mac);
        self.record(ep, raw, &msg);
        match msg {
            Message::Ignored(_) => self.foreign_frames += 1,
            Message::Malformed(why) => {
                self.malformed += 1;
                self.log.debug(format_args!("dropped frame: {why}"));
            }
            Message::Button => {
                self.log.info("pairing button pressed");
                self.set_pairing(true, now)?;
            }
            Message::Crash => {
                self.log
                    .warn("firmware reported a crash, checking whether it still works");
                self.crashed_at.get_or_insert(now);
            }
            Message::PairRequest(mac) if self.is_pairing() => {
                self.log.info(format_args!("pairing with {mac}"));
                self.radio.accept_pairing(mac)?;
                self.set_pairing(false, now)?;
            }
            Message::PairRequest(mac) => {
                self.log
                    .info(format_args!("ignored pairing request from {mac}"));
            }
            Message::Associate(mac) => self.associate(mac, pads, now)?,
            Message::Disassociate(mac) => {
                if let Some(slot) = self.clients.slot_of(mac) {
                    self.suspect(slot, "disconnected", LEFT_WAIT, pads, now)?;
                }
            }
            Message::ClientLost(slot) => {
                self.suspect(slot, "out of contact", LOST_WAIT, pads, now)?;
            }
            Message::EnableEncryption(mac) => self.enable_encryption(mac, now)?,
            Message::Data { from, gip } => self.data(from, gip, pads, now)?,
        }
        Ok(())
    }

    fn record(&self, ep: u8, raw: &[u8], msg: &Message) {
        let pipe = if ep == EP_IN_WLAN { 'w' } else { 'c' };
        let record = |note: fmt::Arguments, noisy| self.rec.packet(Dir::In, pipe, raw, note, noisy);
        match *msg {
            // Do not record other people's traffic, only that there was some.
            Message::Ignored(_) => {}
            Message::Data { gip, from } => {
                let (text, noisy) = (Describe(gip), is_noisy(gip));
                match self.clients.slot_of(from) {
                    Some(slot) => record(format_args!("{slot}: {text}"), noisy),
                    None => record(format_args!("{from}: {text}"), noisy),
                }
            }
            _ => record(format_args!("{msg:02x?}"), false),
        }
    }

    fn data(&mut self, from: Mac, gip: &[u8], pads: &mut Pads, now: u64) -> Result<()> {
        self.crashed_at = None;
        self.sign_of_life(now);
        let Some((slot, c)) = self.clients.find(from) else {
            self.stray_frames += 1;
            if self.stranger.replace(from) != Some(from) {
                self.log
                    .warn(format_args!("{from} is sending but not connected, ignored"));
            }
            return Ok(());
        };
        c.link.receive(gip, now);
        if c.lost_at.take().is_some() {
            self.log.info(format_args!("{slot}: still there"));
            self.update_led()?;
        }
        self.pump(slot, pads, now)
    }

    fn enable_encryption(&mut self, mac: Mac, now: u64) -> Result<()> {
        let Some((slot, c)) = self.clients.find(mac) else {
            return Ok(());
        };
        let repeated = c.link.is_encrypted();
        if !c.link.encryption_requested(now) {
            self.log.warn(format_args!(
                "{slot}: asked for encryption without a key, ignored"
            ));
            return Ok(());
        }
        if !repeated {
            self.log.info(format_args!("{slot}: encryption on"));
        }
        self.radio.confirm_encryption(slot, mac)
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
        let known = self.clients.find(mac);
        if let Some((_, c)) = &known
            && !c.link.spoke()
            && c.is_present()
        {
            // It is still waiting for our answer: repeat it. Once it has sent data, asking
            // again means that it started over.
            return self.radio.confirm_association(mac);
        }
        let known = known.map(|(slot, _)| slot);
        let Some(slot) = known.or_else(|| self.clients.vacancy()) else {
            self.log.warn("all slots in use, controller ignored");
            return Ok(());
        };
        self.log.info(format_args!("{slot}: {mac} connected"));
        if self.clients.get(slot).is_some() {
            // Forget the old encryption key before the controller starts over.
            self.radio.clear_key(slot)?;
            pads.release(mac);
        }
        self.radio.add_client(slot, mac)?;
        let log = self.rec.logger("gip").named(slot);
        *self.clients.entry(slot) = Some(Client {
            mac,
            link: Link::new(log, self.cfg.led_brightness, now),
            lost_at: None,
        });
        self.update_led()
    }

    /// Something says that a controller is gone. Such news can be wrong or out of date, so let
    /// go of its buttons, ask it, and forget it only if nothing comes back.
    fn suspect(
        &mut self,
        slot: Slot,
        why: &str,
        wait: u64,
        pads: &mut Pads,
        now: u64,
    ) -> Result<()> {
        let Some(c) = self.clients.get(slot) else {
            return Ok(());
        };
        let believe_at = now + wait;
        match c.lost_at {
            Some(t) if t <= believe_at => return Ok(()),
            Some(_) => {}
            None => self.log.info(format_args!("{slot}: {} {why}", c.mac)),
        }
        c.lost_at = Some(believe_at);
        c.link.suspect(now);
        pads.release(c.mac);
        self.update_led()
    }

    fn remove(&mut self, slot: Slot, pads: &mut Pads) -> Result<()> {
        let Some(c) = self.clients.entry(slot).take() else {
            return Ok(());
        };
        self.log.info(format_args!("{slot}: {} removed", c.mac));
        pads.release(c.mac);
        self.radio.remove_client(slot)?;
        self.update_led()
    }

    /// Carry out what a controller's link decided.
    fn pump(&mut self, slot: Slot, pads: &mut Pads, now: u64) -> Result<()> {
        let Some(c) = self.clients.get(slot) else {
            return Ok(());
        };
        flush(&mut self.radio, slot, c)?;
        let mac = c.mac;
        for e in c.link.take_events() {
            match e {
                Event::Ready => {
                    pads.keep(mac, now);
                    self.good_channel = Some(self.radio.channel());
                }
                Event::Input(i) => pads.update(mac, |s| s.set_input(i)),
                Event::Guide(down) => pads.update(mac, |s| s.set_guide(down)),
                Event::Battery(status) => pads.battery(mac, status),
                Event::SessionKey(key) => self.radio.set_key(slot, &key)?,
                // Deliberate, so do not keep the gamepad around.
                Event::Off => {
                    pads.remove(mac);
                    return self.suspect(slot, "turned off", LEFT_WAIT, pads, now);
                }
                Event::Silent => return self.suspect(slot, "silent", LOST_WAIT, pads, now),
                Event::Unresponsive => {
                    self.log.warn(format_args!(
                        "{slot}: controller never answered, turning it off"
                    ));
                    c.link.power_off();
                    flush(&mut self.radio, slot, c)?;
                    return self.remove(slot, pads);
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
        self.log.info(if on { "pairing on" } else { "pairing off" });
        self.update_led()
    }

    fn apply_listening(&mut self) -> Result<()> {
        self.radio
            .set_beacon(self.listening.pairing(), self.listening.wide())
    }

    /// Ask every controller to turn itself off.
    pub fn power_off_all(&mut self) -> Result<()> {
        for (slot, c) in self.clients.iter_mut() {
            c.link.power_off();
            flush(&mut self.radio, slot, c)?;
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
        let clients = || self.clients.iter().map(|(_, c)| c);
        let tick = if clients().next().is_some() || self.is_pairing() {
            TICK
        } else {
            IDLE_TICK
        };
        clients()
            .filter(|c| c.is_present() && c.link.is_ready())
            .map(|c| {
                let (levels, until) = pads.rumble(c.mac, now);
                c.link.motors_due(levels).min(until)
            })
            .fold(now + tick, u64::min)
            .max(now)
    }

    pub fn tick(&mut self, pads: &mut Pads, now: u64) -> Result<()> {
        for slot in Slot::all() {
            let Some(c) = self.clients.get(slot) else {
                continue;
            };
            if c.lost_at.is_some_and(|t| now >= t) {
                self.remove(slot, pads)?;
                continue;
            }
            c.link.tick(!c.is_present(), now);
            if c.is_present() && c.link.is_ready() {
                pads.keep(c.mac, now);
                let (levels, until) = pads.rumble(c.mac, now);
                c.link.drive_motors(levels, until, now);
            }
            self.pump(slot, pads, now)?;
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
            return Err(Error::Unhealthy("firmware crashed".into()));
        }
        if now >= self.next_health {
            self.next_health = now + HEALTH_INTERVAL;
            self.check_health()?;
            self.check_setup()?;
        }
        Ok(())
    }

    fn check_health(&mut self) -> Result<()> {
        let strikes = match self.health {
            Health::Unusable => return Ok(()),
            Health::Untested => None,
            Health::Usable { strikes } => Some(strikes),
        };
        match (self.radio.health(), strikes) {
            (Ok(()), _) => self.health = Health::Usable { strikes: 0 },
            (Err(Error::Unhealthy(e)), None) => {
                self.log
                    .warn(format_args!("health check not usable on this dongle ({e})"));
                self.health = Health::Unusable;
            }
            (Err(e @ Error::Unhealthy(_)), Some(strikes)) => {
                let strikes = strikes + 1;
                self.log.warn(format_args!("{e} (strike {strikes})"));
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
            self.log
                .warn("radio setup does not read back as written, no longer checking it");
            self.repairs = None;
            return Ok(());
        }
        self.log.warn("radio lost its setup, repeating it");
        self.repairs = Some(repairs + 1);
        self.apply_listening()
    }
}

/// Send what a controller's link has to say.
fn flush<U: Usb>(radio: &mut Radio<U>, slot: Slot, c: &mut Client) -> Result<()> {
    for data in c.link.take_packets() {
        let note = format_args!("{slot}: {}", Describe(&data));
        radio.send_data(
            slot,
            c.mac,
            c.link.is_encrypted(),
            &data,
            note,
            is_noisy(&data),
        )?;
    }
    Ok(())
}
