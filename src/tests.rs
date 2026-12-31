//! Tests of the whole stack below USB, against the simulator in virtual time.

use crate::config::Config;
use crate::ids::{Mac, Slot};
use crate::packet::{Describe, Header, Part};
use crate::pad::{self, Output, PadFactory, PadState, VirtualPad};
use crate::pads::Pads;
use crate::radio::{Boot, Radio};
use crate::recorder::{Level, Recorder, hex, unhex};
use crate::replay;
use crate::session::Session;
use crate::sim::{Controller, Dongle, Faults, Phase, SimUsb, firmware_image};
use crate::time::{MSEC, SEC};
use crate::usb::{EP_IN_CMD, EP_IN_WLAN, Error, Result};
use crate::wlan::{self, Message};
use std::cell::RefCell;
use std::rc::Rc;

const A: Mac = Mac([0x7e, 0xed, 0x80, 1, 2, 3]);
const B: Mac = Mac([0x7e, 0xed, 0x80, 9, 9, 9]);

#[derive(Default)]
struct PadLog {
    alive: bool,
    created: u32,
    reports: Vec<Vec<u8>>,
    /// The next report fails.
    broken: bool,
}
type Log = Rc<RefCell<std::collections::HashMap<Mac, PadLog>>>;
struct Factory(Log);
struct FakePad(Mac, Log);

impl PadFactory for Factory {
    fn create(&mut self, mac: Mac) -> std::io::Result<Box<dyn VirtualPad>> {
        let mut l = self.0.borrow_mut();
        let e = l.entry(mac).or_default();
        assert!(!e.alive, "two gamepads for one controller");
        e.alive = true;
        e.created += 1;
        Ok(Box::new(FakePad(mac, self.0.clone())))
    }
}
impl VirtualPad for FakePad {
    fn send(&mut self, r: &[u8]) -> std::io::Result<()> {
        let mut l = self.1.borrow_mut();
        let p = l.get_mut(&self.0).unwrap();
        if std::mem::take(&mut p.broken) {
            return Err(std::io::Error::other("broken"));
        }
        p.reports.push(r.to_vec());
        Ok(())
    }
    fn set_battery(&mut self, s: u8) -> std::io::Result<()> {
        self.send(&pad::battery_report(s))
    }
}
impl Drop for FakePad {
    fn drop(&mut self) {
        self.1.borrow_mut().get_mut(&self.0).unwrap().alive = false;
    }
}

struct World {
    usb: SimUsb,
    session: Option<Session<SimUsb>>,
    pads: Pads,
    log: Log,
    rec: Recorder,
    cfg: Config,
}

impl World {
    fn new(controllers: Vec<Controller>) -> Self {
        Self::with(controllers, Config::default(), 1)
    }

    fn with(controllers: Vec<Controller>, cfg: Config, seed: u64) -> Self {
        let rec = Recorder::new(None);
        let log = Log::default();
        let pads = Pads::new(
            Box::new(Factory(log.clone())),
            cfg.grace_seconds,
            rec.clone(),
        );
        let mut w = Self {
            usb: SimUsb::new(Dongle::new(controllers, seed)),
            session: None,
            pads,
            log,
            rec,
            cfg,
        };
        w.boot(Boot::Normal).unwrap();
        w
    }

    fn try_boot(&mut self, how: Boot) -> Result<()> {
        let mut r = Radio::new(self.usb.clone(), self.rec.clone());
        r.boot(&firmware_image(), how)?;
        r.init(None)?;
        let now = self.now();
        self.session = Some(Session::start(r, self.cfg.clone(), self.rec.clone(), now)?);
        Ok(())
    }

    /// Start, coping with one re-enumeration, as the supervisor does.
    fn boot(&mut self, how: Boot) -> Result<()> {
        match self.try_boot(how) {
            Err(Error::Gone) => {
                self.usb.dongle.borrow_mut().replug(false);
                self.try_boot(Boot::Normal)
            }
            r => r,
        }
    }

    fn now(&self) -> u64 {
        *self.usb.clock.borrow()
    }

    fn step(&mut self) -> Result<()> {
        *self.usb.clock.borrow_mut() += 2 * MSEC;
        let now = self.now();
        self.usb.dongle.borrow_mut().advance(now);
        let s = self.session.as_mut().expect("no session");
        loop {
            let Some((ep, m)) = self.usb.dongle.borrow_mut().take() else {
                break;
            };
            s.usb_data(ep, &m, &mut self.pads, now)?;
        }
        s.tick(&mut self.pads, now)?;
        self.pads.tick(now);
        Ok(())
    }

    fn run(&mut self, us: u64) {
        let end = self.now() + us;
        while self.now() < end {
            self.step().unwrap();
        }
    }

    fn until(&mut self, what: &str, limit: u64, done: impl Fn(&World) -> bool) {
        let end = self.now() + limit;
        while !done(self) {
            if self.now() >= end {
                panic!(
                    "timed out waiting for {what}\n{}",
                    tail(&self.rec.dump(), 60)
                );
            }
            self.step().unwrap();
        }
    }

    fn pad(&self, i: usize, f: impl FnOnce(&mut Controller)) {
        f(&mut self.usb.dongle.borrow_mut().controllers[i]);
    }
    fn phase(&self, i: usize) -> Phase {
        self.usb.dongle.borrow().controllers[i].phase
    }
    fn alive(&self, m: Mac) -> bool {
        self.log.borrow().get(&m).is_some_and(|p| p.alive)
    }
    fn created(&self, m: Mac) -> u32 {
        self.log.borrow().get(&m).map_or(0, |p| p.created)
    }
    /// Latest input report.
    fn input(&self, m: Mac) -> Vec<u8> {
        let l = self.log.borrow();
        l.get(&m)
            .and_then(|p| p.reports.iter().rev().find(|r| r[0] == 1).cloned())
            .unwrap_or_default()
    }
    fn ready(&self, i: usize) -> bool {
        let d = self.usb.dongle.borrow();
        d.controllers[i].phase == Phase::Running && d.controllers[i].encrypted
    }
    fn no_violations(&self) {
        let v = self.usb.dongle.borrow().violations.clone();
        assert!(v.is_empty(), "{v:?}");
    }
    fn on(&mut self, i: usize) {
        self.pad(i, Controller::turn_on);
        self.until("controller", 10 * SEC, |w| w.ready(i));
    }
    fn rumble(&mut self, m: Mac, level: [u8; 4]) {
        let now = self.now();
        let o = Output::Rumble {
            motors: 0x0f,
            level,
            timing: [0xff, 0, 0xeb],
        };
        self.pads.request(m, &o, now);
    }
}

fn tail(s: &str, n: usize) -> String {
    let l: Vec<_> = s.lines().collect();
    let l: Vec<_> = l
        .into_iter()
        .filter(|l| {
            !l.contains("gip input")
                && !l.contains("alformed")
                && !l.contains(" . ")
                && !l.contains("dropped frame")
                && !l.contains("gip status")
        })
        .collect();
    l[l.len().saturating_sub(n)..].join("\n")
}

fn buttons(b: u16) -> [u8; 14] {
    let mut i = [0; 14];
    i[..2].copy_from_slice(&b.to_le_bytes());
    i
}

fn known(version: u8) -> World {
    World::new(vec![Controller::new(A, version, true)])
}

// ---- connecting ----------------------------------------------------------------------

#[test]
fn known_controllers_connect_with_both_handshakes() {
    for v in [1, 2] {
        let mut w = known(v);
        assert!(!w.usb.dongle.borrow().advertises_pairing());
        w.on(0);
        w.pad(0, |c| c.input = buttons(1 << 4));
        w.run(100 * MSEC);
        assert_eq!(w.input(A)[14], 1, "A button");
        assert_eq!(w.usb.dongle.borrow().led, Some(1));
        assert_eq!(w.created(A), 1);
        assert_eq!(w.usb.dongle.borrow().controllers[0].led, Some(20));
        w.no_violations();
    }
}

#[test]
fn button_pairs_a_new_controller() {
    let mut w = World::new(vec![Controller::new(A, 2, false)]);
    w.pad(0, Controller::turn_on);
    w.run(5 * SEC);
    assert_eq!(w.phase(0), Phase::Searching, "must not pair unasked");
    w.usb.dongle.borrow_mut().press_button();
    w.until("pairing light", SEC, |w| {
        w.usb.dongle.borrow().led == Some(0)
    });
    w.until("pairing", 10 * SEC, |w| w.ready(0));
    assert!(
        !w.usb.dongle.borrow().advertises_pairing(),
        "pairing closes after success"
    );
    w.no_violations();
}

#[test]
fn pairing_times_out_and_changes_channels() {
    let mut w = World::new(vec![]);
    w.usb.dongle.borrow_mut().press_button();
    let mut seen = std::collections::HashSet::new();
    for _ in 0..58 {
        w.run(SEC);
        assert!(w.usb.dongle.borrow().advertises_pairing());
        seen.insert(w.usb.dongle.borrow().channel);
    }
    assert_eq!(seen.len(), 12);
    w.run(4 * SEC);
    assert!(!w.usb.dongle.borrow().advertises_pairing());
    assert_eq!(w.usb.dongle.borrow().led, Some(2));
}

#[test]
fn pairing_finds_a_controller_that_hears_only_one_channel() {
    let mut c = Controller::new(A, 1, false);
    c.channel = 0x9d;
    let mut w = World::new(vec![c]);
    w.pad(0, Controller::turn_on);
    w.usb.dongle.borrow_mut().press_button();
    w.until("pairing", 40 * SEC, |w| w.ready(0));
    assert_eq!(w.session.as_ref().unwrap().good_channel, Some(0x9d));
}

#[test]
fn several_controllers_at_once() {
    let mut w = World::new(
        (0..8)
            .map(|i| Controller::new(Mac([2, 0, 0, 0, 0, i]), 1 + i % 2, true))
            .collect(),
    );
    for i in 0..8 {
        w.pad(i, |c| {
            c.input_interval = 8 * MSEC;
            c.turn_on();
        });
    }
    w.until("all", 20 * SEC, |w| (0..8).all(|i| w.ready(i)));
    for i in 0..8 {
        w.pad(i, |c| c.input = buttons(1 << (4 + i % 4)));
    }
    w.run(100 * MSEC);
    for i in 0..8u8 {
        let want = [1, 2, 8, 16][usize::from(i % 4)];
        assert_eq!(w.input(Mac([2, 0, 0, 0, 0, i]))[14], want);
    }
    w.no_violations();
}

// ---- output --------------------------------------------------------------------------

#[test]
fn rumble_reaches_all_four_motors_and_stops() {
    let mut w = known(1);
    w.on(0);
    w.pad(0, |c| c.rumbles.clear());
    w.rumble(A, [10, 20, 30, 40]);
    w.run(50 * MSEC);
    w.pad(0, |c| {
        assert_eq!(c.rumbles.last().unwrap()[1..6], [0x0f, 10, 20, 30, 40])
    });
    // A burst is thinned out, but the last value always arrives.
    w.pad(0, |c| c.rumbles.clear());
    for i in 0..100 {
        w.rumble(A, [i, 0, 0, 0]);
    }
    w.run(50 * MSEC);
    w.pad(0, |c| {
        assert!(c.rumbles.len() <= 6, "{}", c.rumbles.len());
        assert_eq!(c.rumbles.last().unwrap()[2], 99);
        c.rumbles.clear();
    });
    w.rumble(A, [0; 4]);
    w.run(300 * MSEC);
    w.pad(0, |c| assert_eq!(c.rumbles.len(), 2, "stop is sent twice"));
}

#[test]
fn battery_is_reported() {
    let mut w = known(2);
    w.pad(0, |c| c.battery = 0x89);
    w.on(0);
    w.run(SEC);
    assert!(
        w.log.borrow()[&A]
            .reports
            .iter()
            .any(|r| r == &[4, 0x89, 40])
    );
}

// ---- losing and regaining ------------------------------------------------------------

#[test]
fn short_dropout_keeps_the_gamepad_and_releases_buttons() {
    let mut w = known(2);
    w.on(0);
    w.pad(0, |c| c.input = buttons(0x10));
    w.run(100 * MSEC);
    w.pad(0, Controller::vanish);
    w.usb.dongle.borrow_mut().report_lost(1);
    w.run(100 * MSEC);
    assert!(w.alive(A));
    assert_eq!(w.input(A)[14], 0, "buttons released");
    w.run(2 * SEC);
    w.on(0);
    w.run(10 * SEC);
    assert!(w.alive(A));
    assert_eq!(w.created(A), 1, "games must not notice");
    w.no_violations();
}

#[test]
fn long_dropout_removes_the_gamepad() {
    let mut w = known(2);
    w.on(0);
    w.pad(0, Controller::vanish);
    w.usb.dongle.borrow_mut().report_lost(1);
    w.run(6 * SEC);
    assert!(!w.alive(A));
    w.on(0);
    assert_eq!(w.created(A), 2);
}

#[test]
fn controller_that_restarts_without_notice_reconnects() {
    let mut w = known(1);
    w.on(0);
    // The dongle never noticed that it went away.
    w.pad(0, Controller::turn_on);
    w.until("second connection", 10 * SEC, |w| {
        w.usb.dongle.borrow().controllers[0].handshakes == 2 && w.ready(0)
    });
    assert_eq!(w.created(A), 1);
    assert_eq!(w.session.as_ref().unwrap().connected(), 1);
    w.no_violations();
}

#[test]
fn power_off_command_turns_controllers_off() {
    let mut w = World::new(vec![
        Controller::new(A, 1, true),
        Controller::new(B, 2, true),
    ]);
    w.on(0);
    w.on(1);
    w.session.as_mut().unwrap().power_off_all().unwrap();
    w.until("off", SEC, |w| w.session.as_ref().unwrap().connected() == 0);
    assert_eq!((w.phase(0), w.phase(1)), (Phase::Off, Phase::Off));
    assert_eq!(w.usb.dongle.borrow().led, Some(2));
}

#[test]
fn silent_microsoft_controller_is_used_anyway() {
    let mut w = known(1);
    w.pad(0, |c| c.mute = true);
    w.pad(0, Controller::turn_on);
    w.until("fallback", 20 * SEC, |w| {
        w.phase(0) == Phase::Running && w.alive(A)
    });
}

// ---- wrong, late and missing news ------------------------------------------------------

/// A controller that is connected and holds a button.
fn holding(version: u8) -> World {
    let mut w = known(version);
    w.on(0);
    w.run(2 * SEC);
    w.pad(0, |c| c.input = buttons(0x10));
    w.run(100 * MSEC);
    assert_eq!(w.input(A)[14], 1);
    w
}

fn connected(w: &World) -> usize {
    w.session.as_ref().unwrap().connected()
}

/// The controller works: what it does arrives, and what games want reaches it.
fn works(w: &mut World) {
    assert_eq!(connected(w), 1);
    w.pad(0, |c| c.input = buttons(0x20));
    w.rumble(A, [1, 2, 3, 4]);
    w.run(100 * MSEC);
    assert_eq!(w.input(A)[14], 2);
    w.pad(0, |c| {
        assert_eq!(c.rumbles.last().unwrap()[2..6], [1, 2, 3, 4])
    });
    w.no_violations();
}

/// A frame as the dongle delivers it, with any slot number and sender.
fn air(w: &World, slot: u8, from: Mac, kind: u8, payload: &[u8]) -> Vec<u8> {
    let us = w.usb.dongle.borrow().mac();
    let data = kind == 0x88;
    let len = (if data { 26 } else { 24 } + payload.len()) as u32;
    let mut f = vec![0u8; 32];
    f[..4].copy_from_slice(&(u32::from(data) << 14).to_le_bytes());
    f[4..8].copy_from_slice(&(len << 16 | u32::from(slot)).to_le_bytes());
    f.extend([kind, u8::from(data), 0, 0]);
    f.extend(*us);
    f.extend(*from);
    f.extend(*us);
    f.resize(32 + if data { 28 } else { 24 }, 0);
    f.extend(payload);
    wlan::frame_message(0, &f)
}

fn inject(w: &World, raw: Vec<u8>) {
    w.usb.dongle.borrow_mut().inject(EP_IN_WLAN, raw);
}

#[test]
fn false_report_of_a_lost_controller_does_no_harm() {
    // With and without a steady stream of input to prove the report wrong.
    for interval in [0, 8 * MSEC] {
        let mut w = holding(2);
        w.pad(0, |c| c.input_interval = interval);
        w.usb.dongle.borrow_mut().report_lost(1);
        w.run(60 * SEC);
        works(&mut w);
        assert_eq!(w.created(A), 1);
    }
}

#[test]
fn late_report_of_a_lost_controller_spares_its_new_connection() {
    for delay in [1, 30, 60, 100, 200, 400, 800] {
        let mut w = holding(1);
        w.pad(0, Controller::turn_on);
        w.run(delay * MSEC);
        w.usb.dongle.borrow_mut().report_lost(1);
        w.run(60 * SEC);
        works(&mut w);
        assert_eq!(w.created(A), 1);
    }
}

#[test]
fn controller_that_left_unnoticed_is_missed() {
    let mut w = holding(2);
    w.pad(0, Controller::vanish);
    w.run(6 * SEC);
    assert_eq!(connected(&w), 0);
    assert_eq!(w.input(A)[14], 0, "buttons released");
    w.run(12 * SEC);
    assert!(!w.alive(A));
    assert_eq!(w.session.as_ref().unwrap().slots_used(), 0);
    assert_eq!(w.usb.dongle.borrow().led, Some(2));
}

#[test]
fn controller_that_left_during_the_handshake_is_missed() {
    let mut w = known(2);
    // Not describing itself delays the handshake until it is gone.
    w.pad(0, |c| c.mute = true);
    w.pad(0, Controller::turn_on);
    w.until("association", 5 * SEC, |w| connected(w) == 1);
    w.run(500 * MSEC);
    w.pad(0, Controller::vanish);
    w.run(10 * SEC);
    assert!(w.rec.dump().contains("handshake stalled"));
    w.run(25 * SEC);
    assert_eq!(w.session.as_ref().unwrap().slots_used(), 0);
}

#[test]
fn silence_alone_does_not_disconnect_a_controller_that_never_answers_pings() {
    let mut w = known(2);
    w.pad(0, |c| c.ignores_pings = true);
    w.on(0);
    w.run(600 * SEC);
    works(&mut w);
    assert_eq!(w.created(A), 1);
}

#[test]
fn idle_controller_stays_connected_and_keeps_its_buttons() {
    let mut w = holding(1);
    w.run(600 * SEC);
    assert_eq!(w.input(A)[14], 1);
    works(&mut w);
}

#[test]
fn goodbye_without_a_disconnect_is_enough() {
    let mut w = holding(2);
    w.pad(0, Controller::vanish);
    inject(&w, air(&w, 1, A, 0x88, &[3, 0x20, 9, 4, 0, 0, 0, 0]));
    w.run(SEC);
    assert_eq!((connected(&w), w.alive(A)), (0, false));
    assert_eq!(w.session.as_ref().unwrap().slots_used(), 0);
}

#[test]
fn frames_belong_to_their_sender_whatever_the_slot_says() {
    let mut w = holding(2);
    let mut press = vec![0x20, 0, 9, 14];
    press.extend(buttons(0x40));
    // Someone else's data with our controller's slot number.
    inject(&w, air(&w, 1, B, 0x88, &press));
    inject(&w, air(&w, 1, B, 0xa0, &[8, 0]));
    w.run(100 * MSEC);
    assert_eq!(w.input(A)[14], 1);
    assert!(!w.alive(B));
    // Our controller's data with a wrong one.
    inject(&w, air(&w, 7, A, 0x88, &press));
    w.run(20 * MSEC);
    assert_eq!(w.input(A)[14], 8);
    works(&mut w);
}

#[test]
fn encryption_needs_a_key() {
    let mut w = known(2);
    w.pad(0, Controller::turn_on);
    w.until("association", 5 * SEC, |w| connected(w) == 1);
    inject(&w, air(&w, 1, A, 0x70, &[0x70, 0x10, 0, 0]));
    w.until("connection", 10 * SEC, |w| w.ready(0));
    w.run(SEC);
    works(&mut w);
}

#[test]
fn lost_rumble_commands_make_up_for_themselves() {
    let mut w = holding(2);
    let deaf = |w: &mut World, level| {
        w.usb.dongle.borrow_mut().faults.drop = 1.0;
        w.rumble(A, level);
        w.run(300 * MSEC);
        w.usb.dongle.borrow_mut().faults.drop = 0.0;
    };
    deaf(&mut w, [0, 0, 50, 50]);
    w.run(1100 * MSEC);
    w.pad(0, |c| {
        assert_eq!(c.rumbles.last().unwrap()[2..6], [0, 0, 50, 50])
    });
    // While it lasts it is renewed in time, and no command lasts long by itself.
    w.pad(0, |c| c.rumbles.clear());
    w.run(10 * SEC);
    w.pad(0, |c| {
        assert!((9..=11).contains(&c.rumbles.len()), "{}", c.rumbles.len());
        assert!(
            c.rumbles.iter().all(|r| r[7..] == [0, 0]),
            "no pause, no repeats"
        );
    });
    // If every "stop" gets lost, nothing keeps the motors running.
    w.pad(0, |c| c.rumbles.clear());
    deaf(&mut w, [0; 4]);
    w.run(10 * SEC);
    w.pad(0, |c| assert!(c.rumbles.iter().all(|r| r[2..6] == [0; 4])));
}

#[test]
fn rumble_ends_on_time_and_survives_a_reconnect() {
    let mut w = holding(2);
    let now = w.now();
    let short = Output::Rumble {
        motors: 0x0f,
        level: [0, 0, 9, 9],
        timing: [30, 0, 0],
    };
    w.pad(0, |c| c.rumbles.clear());
    w.pads.request(A, &short, now);
    w.run(200 * MSEC);
    w.pad(0, |c| {
        assert_eq!((c.rumbles.len(), c.rumbles[0][6]), (1, 30))
    });
    w.run(200 * MSEC);
    w.pad(0, |c| assert_eq!(c.rumbles.last().unwrap()[2..6], [0; 4]));

    w.rumble(A, [0, 0, 70, 70]);
    w.run(50 * MSEC);
    w.pad(0, |c| {
        c.turn_on();
        c.rumbles.clear();
    });
    w.until("reconnect", 10 * SEC, |w| w.ready(0));
    w.run(SEC);
    w.pad(0, |c| {
        assert_eq!(c.rumbles.last().unwrap()[2..6], [0, 0, 70, 70])
    });
}

#[test]
fn rumble_requests_over_time() {
    let mut r = pad::Rumble::default();
    let ask = |r: &mut pad::Rumble, motors, timing, now| {
        r.request(
            &Output::Rumble {
                motors,
                level: [10, 20, 30, 200],
                timing,
            },
            now,
        );
    };
    ask(&mut r, 0b0001, [10, 20, 1], 0);
    assert_eq!(r.at(0), ([0, 0, 0, 100], 100 * MSEC));
    assert_eq!(r.at(150 * MSEC), ([0; 4], 300 * MSEC));
    assert_eq!(r.at(350 * MSEC), ([0, 0, 0, 100], 400 * MSEC));
    assert_eq!(r.at(600 * MSEC).0, [0; 4]);
    ask(&mut r, 0b1000, [10, 0, 0], 350 * MSEC);
    assert_eq!(r.at(360 * MSEC).0, [10, 0, 0, 100]);
}

#[test]
fn gamepad_that_breaks_is_replaced_with_the_same_contents() {
    let mut w = holding(2);
    w.log.borrow_mut().get_mut(&A).unwrap().broken = true;
    w.pad(0, |c| c.input = buttons(0x30));
    w.run(100 * MSEC);
    assert_eq!(w.created(A), 2);
    assert_eq!(w.input(A)[14], 3);
}

#[test]
fn radio_setup_that_got_lost_is_repeated() {
    let mut w = holding(2);
    w.usb.dongle.borrow_mut().wipe(0xc000, 128);
    w.run(6 * SEC);
    let d = w.usb.dongle.borrow();
    let us = d.mac();
    assert_eq!(
        d.bytes(0xc000 + 64, 8),
        wlan::beacon(us, d.channel, false)[64..72]
    );
}

#[test]
fn nobody_is_answered_until_the_radio_has_settled() {
    let mut w = known(1);
    let start = w.now();
    w.pad(0, Controller::turn_on);
    w.run(950 * MSEC);
    assert_eq!(connected(&w), 0);
    w.until("connection", 5 * SEC, |w| w.ready(0));
    assert!(w.now() - start > SEC);
}

// ---- dongle failures -----------------------------------------------------------------

#[test]
fn dongle_restart_reconnects_and_keeps_gamepads() {
    let mut w = known(2);
    w.on(0);
    w.pads.dongle_failed();
    w.session = None;
    w.boot(Boot::Normal).unwrap();
    w.until("reconnect", 10 * SEC, |w| w.ready(0));
    assert_eq!(w.created(A), 1);
    let d = w.usb.dongle.borrow();
    assert_eq!((d.uploads, d.restarts), (1, 2));
}

#[test]
fn hung_firmware_is_noticed_and_reloaded() {
    let mut w = known(2);
    w.on(0);
    w.usb.dongle.borrow_mut().hung = true;
    w.usb
        .dongle
        .borrow_mut()
        .control_out(0x06, 0, 0x1004, &[0; 4]);
    let end = w.now() + 30 * SEC;
    let e = loop {
        assert!(w.now() < end, "hang not noticed");
        if let Err(e) = w.step() {
            break e;
        }
    };
    assert!(matches!(e, Error::Unhealthy(_)), "{e}");
    w.session = None;
    w.boot(Boot::Reload).unwrap();
    assert_eq!(w.phase(0), Phase::Searching);
    w.until("reconnect", 10 * SEC, |w| w.ready(0));
    assert_eq!(w.usb.dongle.borrow().uploads, 2);
}

#[test]
fn one_bad_health_reading_is_tolerated() {
    let mut w = known(2);
    w.on(0);
    w.run(6 * SEC);
    w.usb
        .dongle
        .borrow_mut()
        .control_out(0x06, 0, 0x1004, &[0; 4]);
    w.run(5 * SEC);
    w.usb
        .dongle
        .borrow_mut()
        .control_out(0x06, 0, 0x1004, &[0x0c, 0, 0, 0]);
    w.run(30 * SEC);
}

#[test]
fn crash_report_restarts_only_if_controllers_fall_silent() {
    let mut w = known(1);
    w.pad(0, |c| c.input_interval = 8 * MSEC);
    w.on(0);
    w.usb.dongle.borrow_mut().report_crash();
    w.run(5 * SEC);
    w.pad(0, Controller::vanish);
    w.usb.dongle.borrow_mut().report_crash();
    let failed = (0..1000).find_map(|_| w.step().err());
    assert!(matches!(failed, Some(Error::Unhealthy(_))));
}

#[test]
fn startup_survives_an_error_at_any_point() {
    // Fail the nth USB operation, for many n, then start again as the supervisor would.
    let mut n = 0;
    loop {
        let mut w = known(1);
        w.usb.dongle.borrow_mut().replug(true);
        w.session = None;
        *w.usb.fail_after.borrow_mut() = Some(n);
        let first = w.boot(Boot::Normal);
        if w.usb.fail_after.borrow().is_some() {
            assert!(n > 200, "only {n} operations?");
            break;
        }
        assert!(first.is_err(), "error {n} was swallowed");
        w.session = None;
        w.boot(Boot::Normal).unwrap_or_else(|e| {
            panic!("restart after error {n}: {e}\n{}", tail(&w.rec.dump(), 30))
        });
        w.on(0);
        n += 7;
    }
}

#[test]
fn sleep_arms_wakeup_and_start_disarms_it() {
    let mut w = known(1);
    w.session.as_mut().unwrap().radio.prepare_sleep().unwrap();
    assert!(w.usb.dongle.borrow().wake_armed);
    w.session = None;
    w.boot(Boot::Normal).unwrap();
    assert!(!w.usb.dongle.borrow().wake_armed);
    w.on(0);
}

// ---- hostile conditions --------------------------------------------------------------

#[test]
fn connects_and_works_on_a_bad_radio_link() {
    let mut unencrypted = 0;
    for seed in 1..=seeds() {
        for v in [1, 2] {
            let mut w = World::with(
                vec![Controller::new(A, v, true)],
                Config::default(),
                seed * 7919,
            );
            w.usb.dongle.borrow_mut().faults = Faults {
                drop: 0.1,
                duplicate: 0.1,
                corrupt: 0.0,
                truncate: 0.02,
            };
            w.pad(0, |c| c.input_interval = 8 * MSEC);
            w.pad(0, Controller::turn_on);
            w.until("controller", 90 * SEC, |w| w.phase(0) == Phase::Running);
            for _ in 0..60 {
                if !w.ready(0) {
                    w.run(SEC);
                }
            }
            unencrypted += u64::from(!w.ready(0));
            w.pad(0, |c| c.input = buttons(0x10));
            w.run(SEC);
            assert_eq!(w.input(A)[14], 1, "seed {seed}");
        }
    }
    assert!(
        unencrypted * 100 <= seeds(),
        "{unencrypted} runs without encryption"
    );
}

#[test]
fn garbage_never_panics_or_stops_the_driver() {
    let mut w = World::with(
        vec![Controller::new(A, 1, true), Controller::new(B, 2, true)],
        Config::default(),
        42,
    );
    w.usb.dongle.borrow_mut().faults = Faults {
        drop: 0.02,
        duplicate: 0.05,
        corrupt: 0.2,
        truncate: 0.1,
    };
    let mut rng = crate::sim::Rng(99);
    for i in 0..2 {
        w.pad(i, |c| {
            c.input_interval = 8 * MSEC;
            c.turn_on();
        });
    }
    let us = w.usb.dongle.borrow().mac();
    for round in 0..20_000u32 {
        // Random bytes, sometimes dressed up as a data frame for a live slot.
        let mut m: Vec<u8> = (0..rng.next() % 200).map(|_| rng.next() as u8).collect();
        if round % 2 == 0 && m.len() > 80 {
            let len = (m.len() - 40) as u32;
            m[..8].copy_from_slice(&[0; 8]);
            m[8..12].copy_from_slice(&((len << 16) | (1 + round % 3)).to_le_bytes());
            m[36] = 0x88;
            m[37] = 1;
            m[40..46].copy_from_slice(&*us);
            m[46..52].copy_from_slice(&*A);
            m[62] = [1, 2, 3, 4, 6, 7, 0x20][round as usize % 7];
        }
        w.usb.dongle.borrow_mut().inject(
            if round % 3 == 0 {
                EP_IN_CMD
            } else {
                EP_IN_WLAN
            },
            m,
        );
        // Only a reported crash may end a session, and garbage can look like one.
        if let Err(e) = w.step() {
            assert!(matches!(e, Error::Unhealthy(_)), "{e}");
            w.session = None;
            w.boot(Boot::Normal).unwrap();
        }
    }
    // Once the air clears, everything works again.
    w.usb.dongle.borrow_mut().faults = Faults::default();
    w.run(5 * SEC);
    for i in 0..2 {
        w.pad(i, Controller::turn_on);
    }
    w.until("recovery", 30 * SEC, |w| w.ready(0) && w.ready(1));
}

// ---- pieces --------------------------------------------------------------------------

#[test]
fn neighbours_are_ignored() {
    let us = Mac([0x62, 0x45, 0xbd, 1, 2, 3]);
    let mut f = vec![0u8; 4 + 32];
    f[8..12].copy_from_slice(&(24u32 << 16).to_le_bytes());
    f.extend([0x00, 0, 0, 0]);
    f.extend([1, 1, 1, 1, 1, 1]);
    f.extend(*A);
    f.extend([0; 8]);
    f.extend([0; 4]);
    assert!(matches!(wlan::parse(&f, us), Message::Ignored(_)));
    f[40..46].copy_from_slice(&*us);
    assert_eq!(wlan::parse(&f, us), Message::Associate(A));
    f[46] = 0xff;
    assert!(matches!(wlan::parse(&f, us), Message::Malformed(_)));
}

#[test]
fn gip_headers_round_trip() {
    let sizes = [0, 1, 58, 127, 128, 300, 20_000];
    let first = sizes.map(|total| Part::First { total });
    let more = sizes.map(|at| Part::More { at });
    for part in [Part::Whole].into_iter().chain(first).chain(more) {
        for length in sizes {
            for bits in 0..8 {
                let h = Header {
                    accessory: if bits & 1 != 0 { 3 } else { 0 },
                    wants_ack: bits & 2 != 0,
                    internal: bits & 4 != 0,
                    part,
                    length,
                    ..Header::internal(6, 9)
                };
                let e = h.encode();
                assert_eq!(e.len() % 2, 0);
                assert_eq!(Header::decode(&e), Some((h, e.len())));
            }
        }
    }
}

#[test]
fn packets_are_explained() {
    let first = Header {
        part: Part::First { total: 200 },
        wants_ack: true,
        ..Header::internal(6, 7)
    };
    let mut frame = first.packet(&[1, 2]);
    frame.extend(Header::internal(1, 8).packet(&[0; 9]));
    let known = "gip auth(06) seq=7 len=2 chunk total=200 ack-wanted; gip ack(01) seq=8 len=9";
    assert_eq!(Describe(&frame).to_string(), known);
    frame.pop();
    assert_eq!(Describe(&frame).to_string(), format!("{known}; truncated"));
    let all_bits = [6, 0, 1, 0xff, 0xff, 0xff, 0xff];
    assert_eq!(Describe(&all_bits).to_string(), "bad header");
}

#[test]
fn small_types() {
    assert_eq!(A.to_string(), "7e:ed:80:01:02:03");
    assert_eq!("7e:ed:80:01:02:03".parse(), Ok(A));
    for bad in [
        "",
        "7e:ed:80:01:02",
        "7e:ed:80:01:02:03:04",
        "7e:ed:80:01:02:3",
        "zz:ed:80:01:02:03",
    ] {
        assert_eq!(bad.parse::<Mac>(), Err(()));
    }
    assert_eq!((Slot::from_wcid(0), Slot::from_wcid(17)), (None, None));
    for slot in Slot::all() {
        assert_eq!(Slot::from_wcid(slot.wcid()), Some(slot));
        assert_eq!(slot.index() + 1, slot.wcid());
    }
    assert_eq!(Slot::all().count(), Slot::COUNT);
    let key = crate::gip::Event::SessionKey(crate::ids::Key([0xab; 16]));
    assert_eq!(format!("{key:?}"), "SessionKey(Key(secret))");
}

#[test]
fn gamepad_report_layout() {
    let mut s = PadState::default();
    let r = s.report();
    assert_eq!(
        r[..13],
        [1, 0, 0x80, 0xff, 0x7f, 0, 0x80, 0xff, 0x7f, 0, 0, 0, 0]
    );
    let mut i = [0u8; 14];
    i[2..4].copy_from_slice(&1023u16.to_le_bytes());
    i[6..8].copy_from_slice(&i16::MIN.to_le_bytes());
    i[8..10].copy_from_slice(&i16::MAX.to_le_bytes());
    s.set_input(i);
    s.set_guide(true);
    let r = s.report();
    assert_eq!(r[1..5], [0, 0, 0, 0], "left and up are both zero");
    assert_eq!(r[9..11], [0xff, 3]);
    assert_eq!(r[14..16], [0, 0x10], "guide");
    // Up, up-right, right, ... clockwise from 1. Opposite directions cancel out.
    for (bits, hat) in [
        (1, 1),
        (9, 2),
        (8, 3),
        (10, 4),
        (2, 5),
        (6, 6),
        (4, 7),
        (5, 8),
        (0, 0),
        (3, 0),
        (12, 0),
        (15, 0),
        (13, 1),
        (11, 3),
    ] {
        s.set_input(buttons(bits << 8));
        assert_eq!(s.report()[13], hat, "d-pad bits {bits:04b}");
    }
}

#[test]
fn config_tolerates_mistakes() {
    let (c, bad) = Config::parse(
        "# hi\nwake = no\ngrace_seconds=7 # x\nnonsense\nled_brightness = 99\nwake = maybe\n",
    );
    assert!(!c.wake);
    assert_eq!((c.grace_seconds, c.led_brightness), (7, 20));
    assert_eq!(bad.len(), 3);
}

#[test]
fn debug_file_hides_keys_and_can_be_replayed() {
    let mut w = known(1);
    w.on(0);
    w.pad(0, |c| c.input = buttons(0x10));
    w.run(SEC);
    let text = w.rec.dump();
    let key = w.usb.dongle.borrow().controllers[0].key.unwrap();
    assert!(!text.contains(&hex(&key)), "encryption key leaked");
    let out = replay::replay(&text).join("\n");
    assert!(
        out.contains("controller 045e:02ea") && out.contains("identified as"),
        "{out}"
    );
    assert!(out.contains("7e:ed:80:01:02:03: "), "{out}");
}

#[test]
fn history_is_bounded_and_keeps_rare_events() {
    let r = Recorder::new(None);
    r.log(Level::Warn, "x", "the clue");
    for _ in 0..100_000 {
        r.packet(crate::recorder::Dir::In, 'w', &[0; 90], "input", true);
    }
    let d = r.dump();
    assert!(d.contains("the clue"));
    assert!(d.len() < 13 << 20);
    assert_eq!(unhex("0aff"), Some(vec![10, 255]));
    assert_eq!(unhex("0é1"), None);
}

/// More seeds for a thorough run: `SEEDS=500 cargo test --release`.
fn seeds() -> u64 {
    std::env::var("SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(12)
}
