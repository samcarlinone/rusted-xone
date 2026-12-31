//! Userspace driver for Xbox One controllers on the Xbox Wireless Adapter.
//!
//! Layering, bottom to top:
//!   usb        raw transfers to the dongle
//!   radio      MT76 chip: firmware, calibration, channels, beacon, client table
//!   wlan       802.11 framing used on top of the chip
//!   packet     Microsoft's controller protocol (GIP): single packets
//!   transfer   messages that span several packets
//!   gip, auth  the conversation with one controller, and its handshake
//!   pad, uhid  one virtual gamepad: what it shows, how the kernel gets it
//!   pads       all of them, and what games want from them
//!   session    one dongle, from "radio is up" to "something broke"
//!   supervisor finds the dongle, runs sessions, recovers from failures
pub mod auth;
pub mod bytes;
pub mod config;
pub mod control;
pub mod gip;
pub mod ids;
pub mod packet;
pub mod pad;
pub mod pads;
pub mod radio;
pub mod recorder;
pub mod replay;
pub mod report;
pub mod session;
pub mod supervisor;
pub mod time;
pub mod transfer;
pub mod uhid;
pub mod usb;
pub mod wlan;

#[cfg(any(test, feature = "sim"))]
pub mod sim;
#[cfg(test)]
mod tests;
