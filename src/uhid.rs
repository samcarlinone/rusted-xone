//! Virtual gamepads through the kernel's `/dev/uhid`.

use crate::ids::Mac;
use crate::pad::{self, Output, PadFactory, VirtualPad};
use crate::recorder::{Dir, Logger, Recorder};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

const DESTROY: u32 = 1;
const OPEN: u32 = 4;
const OUTPUT: u32 = 6;
const GET_REPORT: u32 = 9;
const GET_REPORT_REPLY: u32 = 10;
const CREATE2: u32 = 11;
const INPUT2: u32 = 12;
const SET_REPORT: u32 = 13;
const SET_REPORT_REPLY: u32 = 14;

const EVENT_SIZE: usize = 4 + 128 + 64 + 64 + 2 + 2 + 16 + 4096;
const BUS_BLUETOOTH: u16 = 5;
const EIO: u16 = 5;

type OnOutput = Arc<dyn Fn(Mac, Output) + Send + Sync>;

pub struct UhidFactory {
    on_output: OnOutput,
    rec: Recorder,
}

impl UhidFactory {
    pub fn new(on_output: impl Fn(Mac, Output) + Send + Sync + 'static, rec: Recorder) -> Self {
        Self {
            on_output: Arc::new(on_output),
            rec,
        }
    }
}

struct UhidPad {
    file: File,
    closing: Arc<AtomicBool>,
    battery: Arc<AtomicU8>,
}

fn create_event(mac: Mac) -> Vec<u8> {
    fn text(e: &mut Vec<u8>, s: &str, len: usize) {
        let end = e.len() + len;
        e.extend(&s.as_bytes()[..s.len().min(len - 1)]);
        e.resize(end, 0);
    }
    let mut e = CREATE2.to_ne_bytes().to_vec();
    text(&mut e, pad::NAME, 128);
    text(&mut e, "rusted-xone", 64);
    // Lets Steam and the desktop tell controllers apart.
    text(&mut e, &mac.to_string(), 64);
    e.extend((pad::DESCRIPTOR.len() as u16).to_ne_bytes());
    e.extend(BUS_BLUETOOTH.to_ne_bytes());
    for v in [pad::VENDOR, pad::PRODUCT, pad::VERSION, 0] {
        e.extend(v.to_ne_bytes());
    }
    e.extend(pad::DESCRIPTOR);
    e
}

fn input_event(report: &[u8]) -> Vec<u8> {
    let mut e = INPUT2.to_ne_bytes().to_vec();
    e.extend((report.len() as u16).to_ne_bytes());
    e.extend(report);
    e
}

impl PadFactory for UhidFactory {
    fn create(&mut self, mac: Mac) -> io::Result<Box<dyn VirtualPad>> {
        let mut file = File::options().read(true).write(true).open("/dev/uhid")?;
        file.write_all(&create_event(mac))?;
        let closing = Arc::new(AtomicBool::new(false));
        // "Full" until the controller tells us otherwise, which it does right away.
        let battery = Arc::new(AtomicU8::new(0x83));
        let reader = file.try_clone()?;
        let (stop, on_output, log, rec, mac) = (
            closing.clone(),
            self.on_output.clone(),
            self.rec.logger("uhid"),
            self.rec.clone(),
            mac,
        );
        let level = battery.clone();
        std::thread::Builder::new()
            .name("uhid".into())
            .spawn(move || read_loop(reader, &stop, &level, &log, &rec, |o| on_output(mac, o)))?;
        Ok(Box::new(UhidPad {
            file,
            closing,
            battery,
        }))
    }
}

impl VirtualPad for UhidPad {
    fn send(&mut self, report: &[u8]) -> io::Result<()> {
        self.file.write_all(&input_event(report))
    }

    fn set_battery(&mut self, status: u8) -> io::Result<()> {
        self.battery.store(status, Ordering::Relaxed);
        self.send(&pad::battery_report(status))
    }
}

impl Drop for UhidPad {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Relaxed);
        // The reader holds a second handle, so closing ours would not remove the device.
        let _ = self.file.write_all(&DESTROY.to_ne_bytes());
    }
}

fn read_loop(
    mut file: File,
    stop: &AtomicBool,
    battery: &AtomicU8,
    log: &Logger,
    rec: &Recorder,
    on_output: impl Fn(Output),
) {
    let mut buf = vec![0; EVENT_SIZE];
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 500_000_000,
    };
    while !stop.load(Ordering::Relaxed) {
        let mut fds = [PollFd::new(&file, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Ok(_) => {}
            Err(_) => return,
        }
        let n = match file.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                log.warn(format_args!("read failed: {e}"));
                return;
            }
        };
        let (reply, report) = handle_event(
            &buf[..n],
            pad::battery_report(battery.load(Ordering::Relaxed)),
        );
        if let Some(r) = reply {
            let _ = file.write_all(&r);
        }
        if let Some(r) = report {
            rec.packet(Dir::Out, 'h', r, "from game or kernel", true);
            if let Some(o) = pad::parse_output(r) {
                on_output(o);
            }
        }
    }
}

/// Returns the reply the kernel waits for, if any, and the output report, if any.
fn handle_event(e: &[u8], battery: [u8; 3]) -> (Option<Vec<u8>>, Option<&[u8]>) {
    let u16_at = |i: usize| e.get(i..i + 2).map(|b| u16::from_ne_bytes([b[0], b[1]]));
    let Some(kind) = e.first_chunk::<4>().map(|b| u32::from_ne_bytes(*b)) else {
        return (None, None);
    };
    let reply = |code: u32| {
        e.get(4..8).map(|id| {
            let mut r = code.to_ne_bytes().to_vec();
            r.extend(id);
            r.extend(0u16.to_ne_bytes()); // no error
            r
        })
    };
    match kind {
        OUTPUT => (
            None,
            u16_at(4 + 4096).and_then(|n| e.get(4..4 + usize::from(n))),
        ),
        // Someone starts reading: tell them the battery level without delay.
        OPEN => (Some(input_event(&battery)), None),
        GET_REPORT => {
            let mut r = reply(GET_REPORT_REPLY);
            if e.get(8) == Some(&pad::REPORT_BATTERY) {
                if let Some(r) = &mut r {
                    r.extend((battery.len() as u16).to_ne_bytes());
                    r.extend(battery);
                }
            } else {
                // Refuse: error code, no data.
                r = r.map(|r| [&r[..8], &EIO.to_ne_bytes(), &[0, 0]].concat());
            }
            (r, None)
        }
        SET_REPORT => {
            let data = u16_at(10).and_then(|n| e.get(12..12 + usize::from(n)));
            (reply(SET_REPORT_REPLY), data)
        }
        _ => (None, None),
    }
}
