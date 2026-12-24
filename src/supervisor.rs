//! Finds the dongle, keeps a session running on it, and recovers when something breaks.

use crate::config::Config;
use crate::control::{self, Request};
use crate::pad::Output;
use crate::radio::{Boot, Radio, split_firmware};
use crate::recorder::{Level, Recorder};
use crate::session::{Pads, SEC, Session};
use crate::uhid::UhidFactory;
use crate::usb::{Error, NusbDongle, Result};
use crate::wlan::Mac;
use nusb::{DeviceInfo, MaybeFuture};
use rustix::time::{ClockId, clock_gettime};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

const VENDOR: u16 = 0x045e;
/// The small adapter (model 1790) and the large original one (model 1713).
pub const PRODUCTS: [u16; 2] = [0x02fe, 0x02e6];
const SCAN_INTERVAL: u64 = SEC;
/// A session that lasted this long clears the failure count.
const STABLE_AFTER: u64 = 60 * SEC;
/// If "resume" never comes, assume the machine did not go to sleep after all.
const SUSPEND_LIMIT: u64 = 60 * SEC;
/// Starting firmware makes some dongles reconnect; more often than this is a fault.
const FREE_RECONNECTS: u32 = 3;

enum Event {
    Usb(u64, u8, Vec<u8>),
    UsbError(u64, Error),
    Pad(Mac, Output),
    Control(Request, Sender<String>),
    Stop,
}

struct Active {
    session: Session<NusbDongle>,
    started: u64,
}

pub struct Supervisor {
    cfg: Config,
    rec: Recorder,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    pads: Pads,
    active: Option<Active>,
    /// Identifies the current session, so late events from an old one are ignored.
    generation: u64,
    next_attempt: u64,
    failures: u32,
    reconnects: u32,
    /// Firmware that died cannot be trusted to restart: load it again.
    reload: bool,
    last_error: Option<String>,
    missing_logged: bool,
    suspended_until: Option<u64>,
    saved_channel: Option<u8>,
    clock_gap: i64,
}

/// Seconds spent asleep since boot.
fn sleep_clock() -> i64 {
    clock_gettime(ClockId::Boottime).tv_sec - clock_gettime(ClockId::Monotonic).tv_sec
}

fn notify(msg: &str) {
    if let Some(path) = std::env::var_os("NOTIFY_SOCKET")
        && let Ok(s) = std::os::unix::net::UnixDatagram::unbound()
    {
        let _ = s.send_to(msg.as_bytes(), path);
    }
}

impl Supervisor {
    pub fn new(cfg: Config, rec: Recorder) -> Self {
        let (tx, rx) = channel();
        let pad_tx = tx.clone();
        let factory = UhidFactory::new(
            move |mac, out| {
                let _ = pad_tx.send(Event::Pad(mac, out));
            },
            rec.clone(),
        );
        let pads = Pads::new(Box::new(factory), cfg.grace_seconds, rec.clone());
        let saved_channel = std::fs::read_to_string(&cfg.state_file)
            .ok()
            .and_then(|s| s.trim().strip_prefix("channel=").and_then(|c| c.parse().ok()));
        Self {
            cfg,
            rec,
            tx,
            rx,
            pads,
            active: None,
            generation: 0,
            next_attempt: 0,
            failures: 0,
            reconnects: 0,
            reload: false,
            last_error: None,
            missing_logged: false,
            suspended_until: None,
            saved_channel,
            clock_gap: sleep_clock(),
        }
    }

    fn log(&self, level: Level, msg: impl AsRef<str>) {
        self.rec.log(level, "driver", msg);
    }

    /// Run until told to stop by a signal.
    pub fn run(mut self) -> std::io::Result<()> {
        let tx = self.tx.clone();
        control::listen(move |r, reply| {
            let _ = tx.send(Event::Control(r, reply));
        })?;
        let tx = self.tx.clone();
        let mut signals = signal_hook::iterator::Signals::new([
            signal_hook::consts::SIGINT,
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGHUP,
        ])?;
        std::thread::Builder::new().name("signals".into()).spawn(move || {
            for _ in signals.forever() {
                let _ = tx.send(Event::Stop);
            }
        })?;
        self.log(Level::Info, format!("rusted-xone {} started", env!("CARGO_PKG_VERSION")));
        notify("READY=1");

        loop {
            notify("WATCHDOG=1");
            let now = self.rec.now();
            let wake = match &self.active {
                Some(a) => a.session.next_wake(now),
                None => now + SEC / 4,
            };
            match self.rx.recv_timeout(Duration::from_micros(wake.saturating_sub(now))) {
                Ok(Event::Stop) => break,
                Ok(e) => self.event(e),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.housekeeping();
        }

        self.log(Level::Info, "stopping");
        self.controllers_off();
        self.active = None;
        self.pads.clear();
        let _ = std::fs::remove_file(crate::config::SOCKET_PATH);
        Ok(())
    }

    fn event(&mut self, e: Event) {
        let now = self.rec.now();
        let result = match e {
            Event::Usb(generation, ep, data) => match &mut self.active {
                Some(a) if generation == self.generation => a.session.usb_data(ep, &data, &mut self.pads, now),
                _ => Ok(()),
            },
            Event::UsbError(generation, e) if generation == self.generation => Err(e),
            Event::UsbError(..) | Event::Stop => Ok(()),
            Event::Pad(mac, out) => match &mut self.active {
                Some(a) => a.session.output(&mac, &out, &mut self.pads, now),
                None => Ok(()),
            },
            Event::Control(r, reply) => {
                let (text, result) = self.request(r, now);
                let _ = reply.send(text);
                result
            }
        };
        if let Err(e) = result {
            self.session_failed(e);
        }
    }

    fn housekeeping(&mut self) {
        let now = self.rec.now();
        if let Some(a) = &mut self.active {
            if let Err(e) = a.session.tick(&mut self.pads, now) {
                self.session_failed(e);
            } else {
                let stable = now > a.started + STABLE_AFTER;
                let channel = a.session.good_channel.take();
                if stable && self.failures > 0 {
                    self.failures = 0;
                    self.last_error = None;
                }
                if channel.is_some() && channel != self.saved_channel {
                    self.saved_channel = channel;
                    self.save_channel();
                }
            }
        }
        self.pads.tick(now);

        let gap = sleep_clock();
        if gap > self.clock_gap + 1 {
            self.log(Level::Info, format!("machine slept for {} s", gap - self.clock_gap));
            self.clock_gap = gap;
            // Normally "resume" does this. This covers a missing sleep hook.
            if self.active.is_some() {
                self.close("restarting after sleep");
            }
            self.suspended_until = None;
            self.next_attempt = now;
        }
        if self.suspended_until.is_some_and(|t| now >= t) {
            self.log(Level::Warn, "expected to sleep but did not, continuing");
            self.suspended_until = None;
        }
        if self.active.is_none() && self.suspended_until.is_none() && now >= self.next_attempt {
            self.try_start();
        }
    }

    fn save_channel(&self) {
        if let Some(c) = self.saved_channel
            && let Err(e) = std::fs::write(&self.cfg.state_file, format!("channel={c}\n"))
        {
            self.log(Level::Debug, format!("cannot remember channel: {e}"));
        }
    }

    // ---- starting and failing --------------------------------------------------------

    fn try_start(&mut self) {
        let now = self.rec.now();
        self.next_attempt = now + SCAN_INTERVAL;
        let found = match nusb::list_devices().wait() {
            Ok(mut l) => l.find(|d| d.vendor_id() == VENDOR && PRODUCTS.contains(&d.product_id())),
            Err(e) => {
                self.log(Level::Warn, format!("cannot list USB devices: {e}"));
                return;
            }
        };
        let Some(info) = found else {
            if !self.missing_logged {
                self.missing_logged = true;
                self.log(Level::Info, "waiting for a dongle to be plugged in");
            }
            return;
        };
        self.missing_logged = false;
        match self.start(&info) {
            Ok(session) => {
                let started = self.rec.now();
                self.active = Some(Active { session, started });
                self.reconnects = 0;
                notify("STATUS=Dongle running");
            }
            Err(e) => self.session_failed(e),
        }
    }

    fn start(&mut self, info: &DeviceInfo) -> Result<Session<NusbDongle>> {
        self.generation += 1;
        let step = self.failures % 6;
        self.log(
            Level::Info,
            format!("starting dongle {:04x}:{:04x} at {}", info.vendor_id(), info.product_id(), info.sysfs_path().display()),
        );
        let image = self.firmware(info.product_id())?;
        // Another driver, usually mt76x2u, may have loaded firmware of its own.
        let foreign = std::fs::read_link(info.sysfs_path().join(interface_name(info)).join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .filter(|n| n != "usbfs");
        if let Some(d) = &foreign {
            self.log(Level::Warn, format!("taking the dongle over from kernel driver {d}"));
        }
        if step == 5 {
            self.log(Level::Warn, "resetting the dongle's USB connection");
            let dev = info.open().wait().map_err(|e| Error::Usb(e.to_string()))?;
            dev.reset().wait().map_err(|e| Error::Usb(e.to_string()))?;
            // Move past this step, and look for the dongle again without a long pause.
            self.failures += 1;
            self.reconnects = 0;
            return Err(Error::Gone);
        }
        self.tune(info);
        let boot = if self.reload || foreign.is_some() || (3..5).contains(&step) { Boot::Reload } else { Boot::Normal };
        let mut radio = Radio::new(NusbDongle::open(info, self.rec.clone())?, self.rec.clone());
        self.reload = false;
        radio.boot(&image, boot)?;
        let (g, data_tx, err_tx) = (self.generation, self.tx.clone(), self.tx.clone());
        radio.usb.start_readers(
            move |ep, data| {
                let _ = data_tx.send(Event::Usb(g, ep, data));
            },
            move |e| {
                let _ = err_tx.send(Event::UsbError(g, e));
            },
        )?;
        notify("WATCHDOG=1");
        radio.init(self.saved_channel)?;
        Session::start(radio, self.cfg.clone(), self.rec.clone(), self.rec.now())
    }

    fn firmware(&self, product: u16) -> Result<Vec<u8>> {
        let name = format!("xone_dongle_{product:04x}.bin");
        let candidates: [PathBuf; 2] = [self.cfg.firmware_dir.join(&name), Path::new("/lib/firmware").join(&name)];
        for path in &candidates {
            match std::fs::read(path) {
                Ok(image) => match split_firmware(&image) {
                    Ok(_) => return Ok(image),
                    Err(e) => self.log(Level::Error, format!("{}: {e}", path.display())),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => self.log(Level::Error, format!("{}: {e}", path.display())),
            }
        }
        Err(Error::Firmware(format!("{} not found, run the installer again to download it", candidates[0].display())))
    }

    /// Best-effort USB settings. The driver works without them.
    fn tune(&self, info: &DeviceInfo) {
        let wake = if self.cfg.wake { "enabled" } else { "disabled" };
        if let Err(e) = std::fs::write(info.sysfs_path().join("power/wakeup"), wake) {
            self.log(Level::Debug, format!("cannot set wake-up: {e}"));
        }
        // Never let the bus suspend the dongle while the machine is awake.
        if let Err(e) = std::fs::write(info.sysfs_path().join("power/control"), "on") {
            self.log(Level::Debug, format!("cannot disable autosuspend: {e}"));
        }
        // Link power management makes this dongle drop out. Takes effect when it next
        // reconnects.
        let path = "/sys/module/usbcore/parameters/quirks";
        if let Ok(old) = std::fs::read_to_string(path) {
            let old = old.trim().trim_matches('\0');
            let id = format!("{VENDOR:04x}:{:04x}:", info.product_id());
            if !old.contains(&id) {
                let sep = if old.is_empty() { "" } else { "," };
                let _ = std::fs::write(path, format!("{old}{sep}{id}k"));
            }
        }
    }

    fn session_failed(&mut self, e: Error) {
        let now = self.rec.now();
        self.active = None;
        self.generation += 1;
        self.pads.dongle_failed(now);
        if e == Error::Gone && self.reconnects < FREE_RECONNECTS {
            self.reconnects += 1;
            self.log(Level::Info, "dongle left the USB bus, looking for it again");
            self.next_attempt = now + SEC / 2;
            return;
        }
        self.reload = matches!(e, Error::Unhealthy(_));
        self.failures += 1;
        // 0.5 s, 1 s, 2 s ... 30 s
        let delay = ((SEC / 2) << (self.failures - 1).min(6)).min(30 * SEC);
        self.next_attempt = now + delay;
        self.last_error = Some(e.to_string());
        self.log(Level::Error, format!("{e}; attempt {} in {:.1} s", self.failures + 1, delay as f64 / SEC as f64));
        notify(&format!("STATUS=Recovering: {e}"));
    }

    fn close(&mut self, why: &str) {
        self.log(Level::Info, why);
        self.active = None;
        self.generation += 1;
        let now = self.rec.now();
        self.pads.dongle_failed(now);
    }

    // ---- requests --------------------------------------------------------------------

    /// Turn controllers off and wait briefly for them to leave.
    fn controllers_off(&mut self) {
        let deadline = self.rec.now() + 2 * SEC;
        if let Some(a) = &mut self.active
            && a.session.connected() > 0
            && a.session.power_off_all().is_err()
        {
            return;
        }
        while let Some(a) = &mut self.active {
            let now = self.rec.now();
            if a.session.connected() == 0 || now >= deadline {
                return;
            }
            match self.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Event::Usb(g, ep, data)) if g == self.generation => {
                    if a.session.usb_data(ep, &data, &mut self.pads, now).is_err() {
                        return;
                    }
                }
                Ok(Event::UsbError(g, _)) if g == self.generation => return,
                Ok(Event::Control(_, reply)) => {
                    let _ = reply.send("busy\n".into());
                }
                Err(RecvTimeoutError::Disconnected) => return,
                _ => {}
            }
        }
    }

    fn request(&mut self, r: Request, now: u64) -> (String, Result<()>) {
        let ok = || "ok\n".to_string();
        const NO_DONGLE: &str = "no working dongle\n";
        match r {
            Request::Status => (self.status(), Ok(())),
            Request::Dump => {
                let mut text = self.status();
                text.push_str("\n== WARNINGS AND ERRORS ==\n");
                for p in self.rec.problems() {
                    text.push_str(&p);
                    text.push('\n');
                }
                text.push_str("\n== LOG ==\n");
                text.push_str(&self.rec.dump());
                (text, Ok(()))
            }
            Request::PairOn | Request::PairOff => match &mut self.active {
                Some(a) => match a.session.set_pairing(r == Request::PairOn, now) {
                    Ok(()) => (ok(), Ok(())),
                    Err(e) => (format!("{e}\n"), Err(e)),
                },
                None => (NO_DONGLE.into(), Ok(())),
            },
            Request::PowerOff => match &mut self.active {
                Some(a) => {
                    let r = a.session.power_off_all();
                    (ok(), r)
                }
                None => (NO_DONGLE.into(), Ok(())),
            },
            Request::Suspend => {
                self.log(Level::Info, "machine is going to sleep");
                self.controllers_off();
                if self.cfg.wake
                    && let Some(a) = &mut self.active
                    && let Err(e) = a.session.radio.prepare_sleep()
                {
                    self.log(Level::Warn, format!("wake-up by controller not armed: {e}"));
                }
                self.active = None;
                self.generation += 1;
                self.pads.clear();
                self.suspended_until = Some(self.rec.now() + SUSPEND_LIMIT);
                (ok(), Ok(()))
            }
            Request::Resume => {
                self.log(Level::Info, "machine woke up");
                self.suspended_until = None;
                self.clock_gap = sleep_clock();
                if self.active.is_none() {
                    self.failures = 0;
                    self.reconnects = 0;
                    self.next_attempt = now;
                }
                (ok(), Ok(()))
            }
        }
    }

    fn status(&self) -> String {
        let mut s = format!("rusted-xone {}\n", env!("CARGO_PKG_VERSION"));
        match (&self.active, self.suspended_until) {
            (Some(a), _) => s.push_str(&a.session.status()),
            (None, Some(_)) => s.push_str("dongle: stopped for sleep\n"),
            (None, None) if self.missing_logged => s.push_str("dongle: not plugged in\n"),
            (None, None) => s.push_str(&format!("dongle: not running, {} failed attempts\n", self.failures)),
        }
        if let Some(e) = &self.last_error {
            s.push_str(&format!("last error: {e}\n"));
        }
        s.push_str(&format!("virtual gamepads: {}\n", self.pads.len()));
        s
    }
}

/// sysfs name of the dongle's only interface, such as `1-2:1.0`.
fn interface_name(info: &DeviceInfo) -> String {
    let dev = info.sysfs_path().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    format!("{dev}:1.0")
}
