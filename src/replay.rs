//! Feed the received packets of a debug file through the driver again, without hardware.

use crate::config::Config;
use crate::pad::{PadFactory, VirtualPad};
use crate::radio::Radio;
use crate::recorder::{Recorder, unhex};
use crate::session::{Pads, SEC, Session};
use crate::usb::{EP_IN_CMD, EP_IN_WLAN, Result, Usb};
use crate::wlan::{Mac, mac_string};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

/// Accepts everything, returns values that look healthy.
struct NullUsb;

impl Usb for NullUsb {
    fn control_in(&mut self, _: u8, _: u16, index: u16, len: u16) -> Result<Vec<u8>> {
        let v: u32 = if index == 0x1114 { 0x1f_0640 } else { 0x0c };
        let mut out = v.to_le_bytes().to_vec();
        out.resize(len.into(), 0);
        Ok(out)
    }
    fn control_out(&mut self, _: u8, _: u16, _: u16, _: &[u8]) -> Result<()> {
        Ok(())
    }
    fn bulk_out(&mut self, _: &[u8]) -> Result<()> {
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
    fn sleep(&mut self, _: Duration) {}
}

type Counts = Rc<RefCell<BTreeMap<Mac, u64>>>;

struct CountingPads(Counts);
struct CountingPad(Mac, Counts);

impl PadFactory for CountingPads {
    fn create(&mut self, mac: &Mac) -> std::io::Result<Box<dyn VirtualPad>> {
        Ok(Box::new(CountingPad(*mac, self.0.clone())))
    }
}
impl VirtualPad for CountingPad {
    fn send(&mut self, _: &[u8]) -> std::io::Result<()> {
        *self.1.borrow_mut().entry(self.0).or_default() += 1;
        Ok(())
    }
    fn set_battery(&mut self, _: u8) -> std::io::Result<()> {
        Ok(())
    }
}

/// `12.345678` to microseconds.
fn time(s: &str) -> Option<u64> {
    let (a, b) = s.split_once('.')?;
    if b.len() != 6 {
        return None;
    }
    a.parse::<u64>()
        .ok()?
        .checked_mul(SEC)?
        .checked_add(b.parse().ok()?)
}

fn mac(s: &str) -> Option<Mac> {
    unhex(&s.replace(':', ""))?.try_into().ok()
}

/// Returns the driver's messages, each with the time it would have appeared.
pub fn replay(text: &str) -> Vec<String> {
    let rec = Recorder::new(None);
    rec.start_capture();
    let counts = Counts::default();
    let mut pads = Pads::new(
        Box::new(CountingPads(counts.clone())),
        Config::default().grace_seconds,
        rec.clone(),
    );
    let new_session = |mac: Mac, now: u64| {
        let mut radio = Radio::new(NullUsb, rec.clone());
        radio.mac = mac;
        Session::attach(radio, Config::default(), rec.clone(), now)
    };
    let mut out = Vec::new();
    let mut session: Option<Session<NullUsb>> = None;
    let mut packets = 0u64;

    for line in text.lines() {
        let mut parts = line.splitn(3, ' ');
        let (Some(now), Some(kind), Some(rest)) =
            (parts.next().and_then(time), parts.next(), parts.next())
        else {
            continue;
        };
        if kind == "I"
            && let Some(m) = rest
                .split_once("dongle address ")
                .and_then(|(_, a)| mac(a.trim()))
        {
            pads.dongle_failed();
            session = Some(new_session(m, now));
            continue;
        }
        let ep = match kind {
            "<w" => EP_IN_WLAN,
            "<c" => EP_IN_CMD,
            _ => continue,
        };
        let Some(raw) = rest.split(' ').next().and_then(unhex) else {
            out.push(format!("unreadable packet at {now} us"));
            continue;
        };
        packets += 1;
        let s = session.get_or_insert_with(|| {
            // The start of the capture is gone, so take the address from the packet itself.
            let guess = raw
                .get(40..46)
                .and_then(|b| b.try_into().ok())
                .unwrap_or([0; 6]);
            new_session(guess, now)
        });
        let result = s
            .tick(&mut pads, now)
            .and_then(|()| s.usb_data(ep, &raw, &mut pads, now));
        pads.tick(now);
        let stamp = format!("{}.{:06}", now / SEC, now % SEC);
        out.extend(
            rec.take_captured()
                .into_iter()
                .map(|m| format!("{stamp} {m}")),
        );
        if let Err(e) = result {
            out.push(format!("{stamp} E session ended: {e}"));
            pads.dongle_failed();
            session = None;
        }
    }
    out.push(format!("{packets} packets replayed"));
    for (m, n) in counts.borrow().iter() {
        out.push(format!("{}: {n} gamepad updates", mac_string(m)));
    }
    out
}
