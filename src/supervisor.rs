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

/// What the driver is doing. Exactly one of these at any time.
enum Phase {
    /// Looking for a dongle, next at `at`. `told`: the user knows that none is plugged in.
    Searching {
        at: u64,
        told: bool,
    },
    Running(Box<Running>),
    /// The dongle failed. Try again at `at`.
    Retrying {
        at: u64,
    },
    /// About to sleep. If that has not happened by `until`, go on.
    Asleep {
        until: u64,
    },
}

struct Running {
    session: Session<NusbDongle>,
    started: u64,
    /// Late events from an earlier attempt carry another number and are ignored.
    generation: u64,
}

/// What went wrong recently and what that means for the next attempt.
#[derive(Default)]
struct Recovery {
    failures: u32,
    reconnects: u32,
    /// Firmware that died cannot be trusted to restart. Set until it has been loaded again.
    reload: bool,
    last_error: Option<String>,
}

impl Recovery {
    fn step(&self) -> u32 {
        self.failures % 6
    }

    fn wants_usb_reset(&self) -> bool {
        self.step() == 5
    }

    fn boot(&self) -> Boot {
        if self.reload || (3..5).contains(&self.step()) {
            Boot::Reload
        } else {
            Boot::Normal
        }
    }

    fn booted(&mut self, how: Boot, result: &Result<()>) {
        // After an upload the dongle may leave the bus and return with the firmware running.
        if how == Boot::Reload && matches!(result, Ok(()) | Err(Error::Gone)) {
            self.reload = false;
        }
    }

    /// Returns how long to wait before the next attempt.
    fn failed(&mut self, e: &Error) -> u64 {
        if *e == Error::Gone && self.reconnects < FREE_RECONNECTS {
            self.reconnects += 1;
            return SEC / 2;
        }
        self.reload |= matches!(e, Error::Unhealthy(_));
        self.failures += 1;
        self.last_error = Some(e.to_string());
        // 0.5 s, 1 s, 2 s ... 30 s
        ((SEC / 2) << (self.failures - 1).min(6)).min(30 * SEC)
    }
}

pub struct Supervisor {
    cfg: Config,
    rec: Recorder,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    pads: Pads,
    phase: Phase,
    recovery: Recovery,
    /// Number of the latest attempt to start.
    generation: u64,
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
        let saved_channel = std::fs::read_to_string(&cfg.state_file).ok().and_then(|s| {
            s.trim()
                .strip_prefix("channel=")
                .and_then(|c| c.parse().ok())
        });
        Self {
            cfg,
            rec,
            tx,
            rx,
            pads,
            phase: Phase::Searching { at: 0, told: false },
            recovery: Recovery::default(),
            generation: 0,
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
        std::thread::Builder::new()
            .name("signals".into())
            .spawn(move || {
                for _ in signals.forever() {
                    let _ = tx.send(Event::Stop);
                }
            })?;
        self.log(
            Level::Info,
            format!("rusted-xone {} started", env!("CARGO_PKG_VERSION")),
        );
        notify("READY=1");

        loop {
            notify("WATCHDOG=1");
            let now = self.rec.now();
            let wake = match &self.phase {
                Phase::Running(r) => r.session.next_wake(&self.pads, now),
                _ => now + SEC / 4,
            };
            match self
                .rx
                .recv_timeout(Duration::from_micros(wake.saturating_sub(now)))
            {
                Ok(Event::Stop) => break,
                Ok(e) => self.event(e),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.housekeeping();
        }

        self.log(Level::Info, "stopping");
        self.controllers_off();
        self.phase = Phase::Searching {
            at: u64::MAX,
            told: true,
        };
        self.pads.clear();
        let _ = std::fs::remove_file(crate::config::SOCKET_PATH);
        Ok(())
    }

    fn event(&mut self, e: Event) {
        let now = self.rec.now();
        let result = match e {
            Event::Usb(generation, ep, data) => match &mut self.phase {
                Phase::Running(r) if r.generation == generation => {
                    r.session.usb_data(ep, &data, &mut self.pads, now)
                }
                _ => Ok(()),
            },
            Event::UsbError(generation, e) => match &self.phase {
                Phase::Running(r) if r.generation == generation => Err(e),
                _ => Ok(()),
            },
            Event::Stop => Ok(()),
            // Carried out by the session's next `tick`, which follows every event, or once
            // the controller is back.
            Event::Pad(mac, out) => {
                self.pads.request(&mac, &out, now);
                Ok(())
            }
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
        if let Phase::Running(r) = &mut self.phase {
            let result = r.session.tick(&mut self.pads, now);
            let stable = now > r.started + STABLE_AFTER;
            let channel = r.session.good_channel.take();
            if let Err(e) = result {
                self.session_failed(e);
            } else if stable && self.recovery.failures > 0 {
                self.recovery = Recovery::default();
            }
            if channel.is_some() && channel != self.saved_channel {
                self.saved_channel = channel;
                self.save_channel();
            }
        }
        self.pads.tick(now);

        let gap = sleep_clock();
        if gap > self.clock_gap + 1 {
            self.log(
                Level::Info,
                format!("machine slept for {} s", gap - self.clock_gap),
            );
            self.clock_gap = gap;
            // Normally "resume" does this. This covers a missing sleep hook.
            if matches!(self.phase, Phase::Running(_)) {
                self.log(Level::Info, "restarting after sleep");
                self.pads.dongle_failed();
            }
            self.phase = Phase::Searching {
                at: now,
                told: false,
            };
        }
        match self.phase {
            Phase::Asleep { until } if now >= until => {
                self.log(Level::Warn, "expected to sleep but did not, continuing");
                self.phase = Phase::Searching {
                    at: now,
                    told: false,
                };
            }
            Phase::Searching { at, told } if now >= at => self.try_start(told),
            Phase::Retrying { at } if now >= at => self.try_start(false),
            _ => {}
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

    fn try_start(&mut self, told: bool) {
        let at = self.rec.now() + SCAN_INTERVAL;
        let found = match nusb::list_devices().wait() {
            Ok(mut l) => l.find(|d| d.vendor_id() == VENDOR && PRODUCTS.contains(&d.product_id())),
            Err(e) => {
                self.log(Level::Warn, format!("cannot list USB devices: {e}"));
                self.phase = Phase::Searching { at, told };
                return;
            }
        };
        let Some(info) = found else {
            if !told {
                self.log(Level::Info, "waiting for a dongle to be plugged in");
            }
            self.phase = Phase::Searching { at, told: true };
            return;
        };
        match self.start(&info) {
            Ok(session) => {
                let (started, generation) = (self.rec.now(), self.generation);
                self.phase = Phase::Running(Box::new(Running {
                    session,
                    started,
                    generation,
                }));
                self.recovery.reconnects = 0;
                notify("STATUS=Dongle running");
            }
            Err(e) => self.session_failed(e),
        }
    }

    fn start(&mut self, info: &DeviceInfo) -> Result<Session<NusbDongle>> {
        self.generation += 1;
        self.log(
            Level::Info,
            format!(
                "starting dongle {:04x}:{:04x} at {}",
                info.vendor_id(),
                info.product_id(),
                info.sysfs_path().display()
            ),
        );
        let image = self.firmware(info.product_id())?;
        // Another driver, usually mt76x2u, may have loaded firmware of its own.
        let foreign =
            std::fs::read_link(info.sysfs_path().join(interface_name(info)).join("driver"))
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .filter(|n| n != "usbfs");
        if let Some(d) = &foreign {
            self.log(
                Level::Warn,
                format!("taking the dongle over from kernel driver {d}"),
            );
        }
        if self.recovery.wants_usb_reset() {
            self.log(Level::Warn, "resetting the dongle's USB connection");
            let dev = info.open().wait().map_err(|e| Error::Usb(e.to_string()))?;
            dev.reset().wait().map_err(|e| Error::Usb(e.to_string()))?;
            // Move past this step, and look for the dongle again without a long pause.
            self.recovery.failures += 1;
            self.recovery.reconnects = 0;
            return Err(Error::Gone);
        }
        self.tune(info);
        let how = if foreign.is_some() {
            Boot::Reload
        } else {
            self.recovery.boot()
        };
        let mut radio = Radio::new(NusbDongle::open(info, self.rec.clone())?, self.rec.clone());
        let booted = radio.boot(&image, how);
        self.recovery.booted(how, &booted);
        booted?;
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
        let candidates: [PathBuf; 2] = [
            self.cfg.firmware_dir.join(&name),
            Path::new("/lib/firmware").join(&name),
        ];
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
        Err(Error::Firmware(format!(
            "{} not found, run the installer again to download it",
            candidates[0].display()
        )))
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
        let failures_before = self.recovery.failures;
        let delay = self.recovery.failed(&e);
        self.phase = Phase::Retrying {
            at: self.rec.now() + delay,
        };
        self.pads.dongle_failed();
        if self.recovery.failures == failures_before {
            self.log(Level::Info, "dongle left the USB bus, looking for it again");
            return;
        }
        let next = self.recovery.failures + 1;
        self.log(
            Level::Error,
            format!("{e}; attempt {next} in {:.1} s", delay as f64 / SEC as f64),
        );
        notify(&format!("STATUS=Recovering: {e}"));
    }

    // ---- requests --------------------------------------------------------------------

    /// Turn controllers off and wait briefly for them to leave.
    fn controllers_off(&mut self) {
        let deadline = self.rec.now() + 2 * SEC;
        if let Phase::Running(r) = &mut self.phase
            && r.session.slots_used() > 0
            && r.session.power_off_all().is_err()
        {
            return;
        }
        while let Phase::Running(r) = &mut self.phase {
            let now = self.rec.now();
            if r.session.slots_used() == 0 || now >= deadline {
                return;
            }
            let result = match self.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Event::Usb(g, ep, data)) if g == r.generation => {
                    r.session.usb_data(ep, &data, &mut self.pads, now)
                }
                Ok(Event::UsbError(g, _)) if g == r.generation => return,
                Ok(Event::Control(_, reply)) => {
                    let _ = reply.send("busy\n".into());
                    Ok(())
                }
                Err(RecvTimeoutError::Disconnected) => return,
                _ => Ok(()),
            };
            if result
                .and_then(|()| r.session.tick(&mut self.pads, now))
                .is_err()
            {
                return;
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
            Request::PairOn | Request::PairOff => match &mut self.phase {
                Phase::Running(a) => match a.session.set_pairing(r == Request::PairOn, now) {
                    Ok(()) => (ok(), Ok(())),
                    Err(e) => (format!("{e}\n"), Err(e)),
                },
                _ => (NO_DONGLE.into(), Ok(())),
            },
            Request::PowerOff => match &mut self.phase {
                Phase::Running(a) => {
                    let r = a.session.power_off_all();
                    (ok(), r)
                }
                _ => (NO_DONGLE.into(), Ok(())),
            },
            Request::Suspend => {
                self.log(Level::Info, "machine is going to sleep");
                self.controllers_off();
                if self.cfg.wake
                    && let Phase::Running(a) = &mut self.phase
                    && let Err(e) = a.session.radio.prepare_sleep()
                {
                    self.log(Level::Warn, format!("wake-up by controller not armed: {e}"));
                }
                self.phase = Phase::Asleep {
                    until: self.rec.now() + SUSPEND_LIMIT,
                };
                self.pads.clear();
                (ok(), Ok(()))
            }
            Request::Resume => {
                self.log(Level::Info, "machine woke up");
                self.clock_gap = sleep_clock();
                if !matches!(self.phase, Phase::Running(_)) {
                    // Keep a pending firmware reload: sleeping does not repair anything.
                    self.recovery = Recovery {
                        reload: self.recovery.reload,
                        ..Recovery::default()
                    };
                    self.phase = Phase::Searching {
                        at: now,
                        told: false,
                    };
                }
                (ok(), Ok(()))
            }
        }
    }

    fn status(&self) -> String {
        let mut s = format!("rusted-xone {}\n", env!("CARGO_PKG_VERSION"));
        match &self.phase {
            Phase::Running(r) => s.push_str(&r.session.status()),
            Phase::Asleep { .. } => s.push_str("dongle: stopped for sleep\n"),
            Phase::Searching { .. } => s.push_str("dongle: not plugged in\n"),
            Phase::Retrying { .. } => {
                s.push_str(&format!(
                    "dongle: not running, {} failed attempts\n",
                    self.recovery.failures
                ));
            }
        }
        if let Some(e) = &self.recovery.last_error {
            s.push_str(&format!("last error: {e}\n"));
        }
        s.push_str(&format!("virtual gamepads: {}\n", self.pads.len()));
        s
    }
}

/// sysfs name of the dongle's only interface, such as `1-2:1.0`.
fn interface_name(info: &DeviceInfo) -> String {
    let dev = info
        .sysfs_path()
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("{dev}:1.0")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_needed_reload_is_not_forgotten_when_an_attempt_fails() {
        let mut r = Recovery::default();
        r.failed(&Error::Unhealthy("dead".into()));
        assert_eq!(r.boot(), Boot::Reload);
        // The dongle could not even be opened, then the upload got stuck.
        r.failed(&Error::Usb("busy".into()));
        assert_eq!(r.boot(), Boot::Reload);
        let stuck = Err(Error::Timeout("firmware upload"));
        r.booted(Boot::Reload, &stuck);
        r.failed(&Error::Timeout("firmware upload"));
        assert_eq!(r.boot(), Boot::Reload);
        r = Recovery {
            reload: true,
            ..Recovery::default()
        };
        r.booted(Boot::Reload, &Ok(()));
        assert_eq!(r.boot(), Boot::Normal);
    }

    #[test]
    fn recovery_escalates_and_waits_longer() {
        let mut r = Recovery::default();
        for _ in 0..FREE_RECONNECTS {
            assert_eq!((r.failed(&Error::Gone), r.failures), (SEC / 2, 0));
        }
        let mut seen = Vec::new();
        for _ in 0..8 {
            seen.push((r.boot() == Boot::Reload, r.wants_usb_reset()));
            assert!(r.failed(&Error::Usb("x".into())) <= 30 * SEC);
        }
        assert_eq!(
            seen[2..6],
            [(false, false), (true, false), (true, false), (false, true)]
        );
    }
}
