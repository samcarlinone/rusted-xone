//! The packet format of GIP, and what the packets are called.

use std::fmt;

pub const CMD_ACK: u8 = 0x01;
pub const CMD_ANNOUNCE: u8 = 0x02;
pub const CMD_STATUS: u8 = 0x03;
pub const CMD_IDENTIFY: u8 = 0x04;
pub const CMD_POWER: u8 = 0x05;
pub const CMD_AUTH: u8 = 0x06;
pub const CMD_GUIDE: u8 = 0x07;
pub const CMD_RUMBLE: u8 = 0x09;
pub const CMD_LED: u8 = 0x0a;
pub const CMD_INPUT: u8 = 0x20;

const OPT_ACCESSORY: u8 = 0x0f;
const OPT_ACK: u8 = 0x10;
const OPT_INTERNAL: u8 = 0x20;
const OPT_CHUNK_START: u8 = 0x40;
const OPT_CHUNK: u8 = 0x80;

/// How a packet relates to the message it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// It is the message.
    Whole,
    /// The first chunk of a message of `total` bytes.
    First { total: usize },
    /// A later chunk. An empty one at the very end marks the message as complete.
    More { at: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub command: u8,
    /// 0 for the controller itself, otherwise a headset or chatpad.
    pub accessory: u8,
    pub wants_ack: bool,
    /// Part of the protocol itself rather than of what games see.
    pub internal: bool,
    pub part: Part,
    pub sequence: u8,
    pub length: usize,
}

fn put_varint(out: &mut Vec<u8>, mut v: usize) {
    while v > 0x7f {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn get_varint(data: &[u8], pos: &mut usize) -> Option<usize> {
    let mut v = 0;
    for shift in [0, 7, 14, 21] {
        let b = *data.get(*pos)?;
        *pos += 1;
        v |= usize::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

impl Header {
    /// A complete message of the protocol itself that needs no acknowledgement. The length is
    /// filled in by `packet`.
    pub fn internal(command: u8, sequence: u8) -> Self {
        Self {
            command,
            accessory: 0,
            wants_ack: false,
            internal: true,
            part: Part::Whole,
            sequence,
            length: 0,
        }
    }

    /// The whole packet with this payload.
    pub fn packet(self, payload: &[u8]) -> Vec<u8> {
        let length = payload.len();
        let mut out = Self { length, ..self }.encode();
        out.extend(payload);
        out
    }

    /// The byte that says all of this on the air.
    pub fn options(&self) -> u8 {
        let mut options = self.accessory & OPT_ACCESSORY;
        if self.wants_ack {
            options |= OPT_ACK;
        }
        if self.internal {
            options |= OPT_INTERNAL;
        }
        options
            | match self.part {
                Part::Whole => 0,
                Part::First { .. } => OPT_CHUNK | OPT_CHUNK_START,
                Part::More { .. } => OPT_CHUNK,
            }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut position = Vec::new();
        match self.part {
            Part::Whole => {}
            Part::First { total: n } | Part::More { at: n } => put_varint(&mut position, n),
        }
        let mut out = vec![self.command, self.options(), self.sequence];
        put_varint(&mut out, self.length);
        // Headers have even length. A redundant varint byte provides the padding.
        if (out.len() + position.len()) % 2 != 0 {
            if let Some(last) = out.last_mut() {
                *last |= 0x80;
            }
            out.push(0);
        }
        out.extend(position);
        out
    }

    /// Returns the header and its encoded size.
    pub fn decode(data: &[u8]) -> Option<(Self, usize)> {
        let &[command, options, sequence, ..] = data else {
            return None;
        };
        let mut pos = 3;
        let length = get_varint(data, &mut pos)?;
        let part = if options & OPT_CHUNK == 0 {
            Part::Whole
        } else {
            match get_varint(data, &mut pos)? {
                total if options & OPT_CHUNK_START != 0 => Part::First { total },
                at => Part::More { at },
            }
        };
        let header = Self {
            command,
            accessory: options & OPT_ACCESSORY,
            wants_ack: options & OPT_ACK != 0,
            internal: options & OPT_INTERNAL != 0,
            part,
            sequence,
            length,
        };
        Some((header, pos))
    }
}

/// The packets in a radio frame. After something unreadable, yields the rest as an error.
pub struct Packets<'a>(pub &'a [u8]);

impl<'a> Iterator for Packets<'a> {
    type Item = Result<(Header, &'a [u8]), &'a [u8]>;

    fn next(&mut self) -> Option<Self::Item> {
        let data = std::mem::take(&mut self.0);
        // Frames may be padded.
        if data.len() <= 3 {
            return None;
        }
        let split = Header::decode(data).and_then(|(h, start)| {
            let end = start + h.length;
            Some((h, data.get(start..end)?, data.get(end..)?))
        });
        Some(match split {
            Some((header, payload, rest)) => {
                self.0 = rest;
                Ok((header, payload))
            }
            None => Err(data),
        })
    }
}

/// Explains a radio frame in one line, for debug files.
pub struct Describe<'a>(pub &'a [u8]);

impl fmt::Display for Describe<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, packet) in Packets(self.0).enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            match packet {
                Ok((header, _)) => write!(f, "{header}")?,
                Err(rest) => match Header::decode(rest) {
                    Some((header, _)) => write!(f, "{header}; truncated")?,
                    None => f.write_str("bad header")?,
                },
            }
        }
        Ok(())
    }
}

impl fmt::Display for Header {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.command {
            CMD_ACK => "ack",
            CMD_ANNOUNCE => "announce",
            CMD_STATUS => "status",
            CMD_IDENTIFY => "identify",
            CMD_POWER => "power",
            CMD_AUTH => "auth",
            CMD_GUIDE => "guide",
            CMD_RUMBLE => "rumble",
            CMD_LED => "led",
            CMD_INPUT => "input",
            _ => "?",
        };
        let Self {
            command,
            sequence,
            length,
            accessory,
            ..
        } = self;
        write!(f, "gip {name}({command:02x}) seq={sequence} len={length}")?;
        match self.part {
            Part::Whole => {}
            Part::First { total } => write!(f, " chunk total={total}")?,
            Part::More { at } => write!(f, " chunk at={at}")?,
        }
        if self.wants_ack {
            f.write_str(" ack-wanted")?;
        }
        if *accessory != 0 {
            write!(f, " accessory={accessory}")?;
        }
        Ok(())
    }
}

/// Whether a frame is one of the high-volume kinds.
pub fn is_noisy(frame: &[u8]) -> bool {
    matches!(frame.first(), Some(&(CMD_INPUT | CMD_RUMBLE)))
}
