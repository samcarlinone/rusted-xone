//! Raw access to the dongle.

use crate::recorder::{Level, Recorder};
use nusb::transfer::{
    Buffer, Bulk, ControlIn, ControlOut, ControlType, In, Out, Recipient, TransferError,
};
use nusb::{DeviceInfo, Endpoint, Interface, MaybeFuture};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const EP_IN_WLAN: u8 = 0x84;
pub const EP_IN_CMD: u8 = 0x85;
const EP_OUT: u8 = 0x04;

const CONTROL_TIMEOUT: Duration = Duration::from_secs(1);
const CONTROL_ATTEMPTS: u32 = 3;
const BULK_TIMEOUT: Duration = Duration::from_secs(1);
/// More queued writes than this means the dongle stopped accepting data.
const MAX_QUEUED_OUT: usize = 128;
const IN_TRANSFERS: usize = 8;
const MAX_IN_ERRORS: u32 = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The dongle left the bus (unplugged, or re-enumerating after a firmware start).
    Gone,
    Timeout(&'static str),
    Usb(String),
    Firmware(String),
    /// The dongle still answers but is no longer doing its job.
    Unhealthy(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Gone => write!(f, "dongle disconnected from USB"),
            Error::Timeout(what) => write!(f, "timed out: {what}"),
            Error::Usb(e) => write!(f, "USB error: {e}"),
            Error::Firmware(e) => write!(f, "firmware: {e}"),
            Error::Unhealthy(e) => write!(f, "dongle unhealthy: {e}"),
        }
    }
}
impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// What the radio needs from USB. The simulator and replay implement it too.
pub trait Usb {
    fn control_in(&mut self, request: u8, value: u16, index: u16, len: u16) -> Result<Vec<u8>>;
    fn control_out(&mut self, request: u8, value: u16, index: u16, data: &[u8]) -> Result<()>;
    /// Queue a bulk write. Failures may only surface on a later call.
    fn bulk_out(&mut self, data: &[u8]) -> Result<()>;
    /// Wait for every queued write to finish.
    fn flush(&mut self) -> Result<()>;
    fn sleep(&mut self, d: Duration);
}

pub struct NusbDongle {
    iface: Interface,
    out: Endpoint<Bulk, Out>,
    /// When the oldest still-pending write began to be the oldest.
    out_stalled_since: Option<Instant>,
    stop: Arc<AtomicBool>,
    readers: Vec<JoinHandle<()>>,
    rec: Recorder,
}

fn convert(e: TransferError) -> Error {
    match e {
        TransferError::Disconnected => Error::Gone,
        TransferError::Cancelled => Error::Timeout("USB transfer"),
        e => Error::Usb(e.to_string()),
    }
}

impl NusbDongle {
    pub fn open(info: &DeviceInfo, rec: Recorder) -> Result<Self> {
        let usb = |e: nusb::Error| match e.kind() {
            nusb::ErrorKind::Disconnected => Error::Gone,
            _ => Error::Usb(e.to_string()),
        };
        let device = info.open().wait().map_err(usb)?;
        let iface = device.detach_and_claim_interface(0).wait().map_err(usb)?;
        let out = iface.endpoint::<Bulk, Out>(EP_OUT).map_err(usb)?;
        Ok(Self {
            iface,
            out,
            out_stalled_since: None,
            stop: Arc::new(AtomicBool::new(false)),
            readers: Vec::new(),
            rec,
        })
    }

    /// Start background readers. `on_data` gets every message, `on_error` a fatal failure.
    pub fn start_readers<D, F>(&mut self, on_data: D, on_error: F) -> Result<()>
    where
        D: Fn(u8, Vec<u8>) + Send + Clone + 'static,
        F: Fn(Error) + Send + Clone + 'static,
    {
        for (addr, len) in [(EP_IN_CMD, 2048usize), (EP_IN_WLAN, 0x8400)] {
            let ep = self
                .iface
                .endpoint::<Bulk, In>(addr)
                .map_err(|e| Error::Usb(e.to_string()))?;
            let stop = self.stop.clone();
            let (on_data, on_error, rec) = (on_data.clone(), on_error.clone(), self.rec.clone());
            let handle = std::thread::Builder::new()
                .name(format!("usb-in-{addr:02x}"))
                .spawn(move || read_loop(ep, addr, len, &stop, on_data, on_error, &rec))
                .map_err(|e| Error::Usb(format!("cannot start reader: {e}")))?;
            self.readers.push(handle);
        }
        Ok(())
    }

    fn reap(&mut self) -> Result<()> {
        while self.out.pending() > 0 {
            let Some(done) = self.out.wait_next_complete(Duration::ZERO) else {
                break;
            };
            self.out_stalled_since = None;
            if let Err(e) = done.status {
                if e == TransferError::Stall {
                    let _ = self.out.clear_halt().wait();
                }
                return Err(convert(e));
            }
        }
        if self.out.pending() == 0 {
            self.out_stalled_since = None;
            return Ok(());
        }
        let since = *self.out_stalled_since.get_or_insert_with(Instant::now);
        if self.out.pending() > MAX_QUEUED_OUT || since.elapsed() > BULK_TIMEOUT {
            return Err(Error::Timeout("dongle stopped accepting data"));
        }
        Ok(())
    }

    fn retry<T>(
        &self,
        what: &str,
        mut f: impl FnMut() -> std::result::Result<T, TransferError>,
    ) -> Result<T> {
        let mut attempt = 1;
        loop {
            match f() {
                Ok(v) => return Ok(v),
                Err(TransferError::Disconnected) => return Err(Error::Gone),
                Err(e) if attempt < CONTROL_ATTEMPTS => {
                    self.rec
                        .log(Level::Warn, "usb", format!("{what} failed ({e}), retrying"));
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(convert(e)),
            }
        }
    }
}

impl Usb for NusbDongle {
    fn control_in(&mut self, request: u8, value: u16, index: u16, len: u16) -> Result<Vec<u8>> {
        let setup = ControlIn {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request,
            value,
            index,
            length: len,
        };
        let data = self.retry("control read", || {
            self.iface.control_in(setup, CONTROL_TIMEOUT).wait()
        })?;
        if data.len() != len as usize {
            return Err(Error::Usb(format!(
                "short control read: {} of {len} bytes",
                data.len()
            )));
        }
        Ok(data)
    }

    fn control_out(&mut self, request: u8, value: u16, index: u16, data: &[u8]) -> Result<()> {
        let setup = ControlOut {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request,
            value,
            index,
            data,
        };
        self.retry("control write", || {
            self.iface.control_out(setup, CONTROL_TIMEOUT).wait()
        })
    }

    fn bulk_out(&mut self, data: &[u8]) -> Result<()> {
        self.reap()?;
        self.out.submit(Buffer::from(data.to_vec()));
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        while self.out.pending() > 0 {
            match self.out.wait_next_complete(BULK_TIMEOUT) {
                Some(done) => done.status.map_err(convert)?,
                None => return Err(Error::Timeout("bulk write")),
            }
        }
        self.out_stalled_since = None;
        Ok(())
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
}

impl Drop for NusbDongle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for r in self.readers.drain(..) {
            let _ = r.join();
        }
    }
}

fn read_loop(
    mut ep: Endpoint<Bulk, In>,
    addr: u8,
    len: usize,
    stop: &AtomicBool,
    on_data: impl Fn(u8, Vec<u8>),
    on_error: impl Fn(Error),
    rec: &Recorder,
) {
    for _ in 0..IN_TRANSFERS {
        let buf = ep.allocate(len);
        ep.submit(buf);
    }
    let mut errors = 0;
    while !stop.load(Ordering::Relaxed) {
        let Some(done) = ep.wait_next_complete(Duration::from_millis(100)) else {
            continue;
        };
        match done.status {
            Ok(()) => {
                errors = 0;
                let n = done.actual_len.min(done.buffer.len());
                if n > 0 {
                    on_data(addr, done.buffer[..n].to_vec());
                }
            }
            Err(TransferError::Disconnected) => {
                on_error(Error::Gone);
                return;
            }
            Err(e) => {
                errors += 1;
                rec.log(
                    Level::Warn,
                    "usb",
                    format!("read on ep {addr:02x} failed ({e}), {errors} in a row"),
                );
                if errors >= MAX_IN_ERRORS {
                    on_error(convert(e));
                    return;
                }
                if e == TransferError::Stall {
                    // The halt can only be cleared once nothing is queued.
                    ep.cancel_all();
                    while ep.pending() > 0
                        && ep.wait_next_complete(Duration::from_secs(1)).is_some()
                    {
                    }
                    let _ = ep.clear_halt().wait();
                    while ep.pending() < IN_TRANSFERS - 1 {
                        let buf = ep.allocate(len);
                        ep.submit(buf);
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let mut buf = done.buffer;
        buf.clear();
        buf.set_requested_len(len);
        ep.submit(buf);
    }
    ep.cancel_all();
}
