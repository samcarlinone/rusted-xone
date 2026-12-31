//! Raw access to the dongle.

use crate::recorder::{Logger, Recorder};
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
    fn bulk_out(&mut self, data: Vec<u8>) -> Result<()>;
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
    log: Logger,
}

impl From<TransferError> for Error {
    fn from(e: TransferError) -> Self {
        match e {
            TransferError::Disconnected => Self::Gone,
            TransferError::Cancelled => Self::Timeout("USB transfer"),
            e => Self::Usb(e.to_string()),
        }
    }
}

impl From<nusb::Error> for Error {
    fn from(e: nusb::Error) -> Self {
        match e.kind() {
            nusb::ErrorKind::Disconnected => Self::Gone,
            _ => Self::Usb(e.to_string()),
        }
    }
}

impl NusbDongle {
    pub fn open(info: &DeviceInfo, rec: Recorder) -> Result<Self> {
        let device = info.open().wait()?;
        let iface = device.detach_and_claim_interface(0).wait()?;
        let out = iface.endpoint::<Bulk, Out>(EP_OUT)?;
        Ok(Self {
            iface,
            out,
            out_stalled_since: None,
            stop: Arc::new(AtomicBool::new(false)),
            readers: Vec::new(),
            log: rec.logger("usb"),
        })
    }

    /// Start background readers. `sink` gets every message with the endpoint it came from, or a
    /// failure that ends the reader.
    pub fn start_readers<S>(&mut self, sink: S) -> Result<()>
    where
        S: Fn(Result<(u8, Vec<u8>)>) + Send + Clone + 'static,
    {
        for (addr, len) in [(EP_IN_CMD, 2048), (EP_IN_WLAN, 0x8400)] {
            let reader = Reader {
                ep: self.iface.endpoint::<Bulk, In>(addr)?,
                addr,
                len,
                stop: self.stop.clone(),
                log: self.log.clone(),
            };
            let sink = sink.clone();
            let handle = std::thread::Builder::new()
                .name(format!("usb-in-{addr:02x}"))
                .spawn(move || {
                    if let Err(e) = reader.run(|data| sink(Ok((addr, data)))) {
                        sink(Err(e));
                    }
                })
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
                return Err(e.into());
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
                Err(e @ TransferError::Disconnected) => return Err(e.into()),
                Err(e) if attempt < CONTROL_ATTEMPTS => {
                    self.log.warn(format_args!("{what} failed ({e}), retrying"));
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e.into()),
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

    fn bulk_out(&mut self, data: Vec<u8>) -> Result<()> {
        self.reap()?;
        self.out.submit(Buffer::from(data));
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        while self.out.pending() > 0 {
            match self.out.wait_next_complete(BULK_TIMEOUT) {
                Some(done) => done.status?,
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

struct Reader {
    ep: Endpoint<Bulk, In>,
    addr: u8,
    len: usize,
    stop: Arc<AtomicBool>,
    log: Logger,
}

impl Reader {
    /// Read until told to stop or until reading keeps failing.
    fn run(mut self, on_data: impl Fn(Vec<u8>)) -> Result<()> {
        self.fill_queue(IN_TRANSFERS);
        let mut errors = 0;
        while !self.stop.load(Ordering::Relaxed) {
            let Some(done) = self.ep.wait_next_complete(Duration::from_millis(100)) else {
                continue;
            };
            match done.status {
                Ok(()) => {
                    errors = 0;
                    let n = done.actual_len.min(done.buffer.len());
                    if n > 0 {
                        on_data(done.buffer[..n].to_vec());
                    }
                }
                Err(e @ TransferError::Disconnected) => return Err(e.into()),
                Err(e) => {
                    errors += 1;
                    self.log.warn(format_args!(
                        "read on ep {:02x} failed ({e}), {errors} in a row",
                        self.addr
                    ));
                    if errors >= MAX_IN_ERRORS {
                        return Err(e.into());
                    }
                    if e == TransferError::Stall {
                        self.clear_stall();
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            let mut buf = done.buffer;
            buf.clear();
            buf.set_requested_len(self.len);
            self.ep.submit(buf);
        }
        self.ep.cancel_all();
        Ok(())
    }

    fn fill_queue(&mut self, transfers: usize) {
        while self.ep.pending() < transfers {
            let buf = self.ep.allocate(self.len);
            self.ep.submit(buf);
        }
    }

    fn clear_stall(&mut self) {
        // The halt can only be cleared once nothing is queued.
        self.ep.cancel_all();
        while self.ep.pending() > 0
            && (self.ep.wait_next_complete(Duration::from_secs(1))).is_some()
        {}
        let _ = self.ep.clear_halt().wait();
        // The caller queues one more.
        self.fill_queue(IN_TRANSFERS - 1);
    }
}
