//! The virtual gamepad: a Bluetooth Xbox controller as games expect it.
//!
//! This identity was chosen because SDL drives all four motors on it and the kernel's own
//! driver provides rumble and battery level.

use crate::ids::Mac;
use crate::time::MSEC;

/// How strongly the motors run, 0-100: left trigger, right trigger, strong, weak.
pub type Levels = [u8; 4];

pub const VENDOR: u32 = 0x045e;
/// Xbox One controller (model 1708) over Bluetooth LE.
pub const PRODUCT: u32 = 0x0b20;
pub const VERSION: u32 = 0x0511;
pub const NAME: &str = "Xbox Wireless Controller";

pub const REPORT_INPUT: u8 = 1;
pub const REPORT_RUMBLE: u8 = 3;
pub const REPORT_BATTERY: u8 = 4;

#[rustfmt::skip]
pub const DESCRIPTOR: &[u8] = &[
    0x05, 0x01, 0x09, 0x05, 0xa1, 0x01, 0x85, REPORT_INPUT,
    // Left stick: X, Y
    0x09, 0x01, 0xa1, 0x00, 0x09, 0x30, 0x09, 0x31, 0x15, 0x00, 0x27, 0xff, 0xff, 0x00, 0x00,
    0x95, 0x02, 0x75, 0x10, 0x81, 0x02, 0xc0,
    // Right stick: Z, Rz
    0x09, 0x01, 0xa1, 0x00, 0x09, 0x32, 0x09, 0x35, 0x15, 0x00, 0x27, 0xff, 0xff, 0x00, 0x00,
    0x95, 0x02, 0x75, 0x10, 0x81, 0x02, 0xc0,
    // Left trigger: brake, 10 bits + padding
    0x05, 0x02, 0x09, 0xc5, 0x15, 0x00, 0x26, 0xff, 0x03, 0x95, 0x01, 0x75, 0x0a, 0x81, 0x02,
    0x15, 0x00, 0x25, 0x00, 0x75, 0x06, 0x95, 0x01, 0x81, 0x03,
    // Right trigger: accelerator
    0x05, 0x02, 0x09, 0xc4, 0x15, 0x00, 0x26, 0xff, 0x03, 0x95, 0x01, 0x75, 0x0a, 0x81, 0x02,
    0x15, 0x00, 0x25, 0x00, 0x75, 0x06, 0x95, 0x01, 0x81, 0x03,
    // D-pad: hat switch, 1-8, 0 = released
    0x05, 0x01, 0x09, 0x39, 0x15, 0x01, 0x25, 0x08, 0x35, 0x00, 0x46, 0x3b, 0x01, 0x66, 0x14, 0x00,
    0x75, 0x04, 0x95, 0x01, 0x81, 0x42,
    0x75, 0x04, 0x95, 0x01, 0x15, 0x00, 0x25, 0x00, 0x35, 0x00, 0x45, 0x00, 0x65, 0x00, 0x81, 0x03,
    // 15 buttons + padding, then one unused byte
    0x05, 0x09, 0x19, 0x01, 0x29, 0x0f, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x0f, 0x81, 0x02,
    0x75, 0x01, 0x95, 0x01, 0x81, 0x03,
    0x75, 0x08, 0x95, 0x01, 0x81, 0x03,
    // Rumble: motor mask, four levels, duration, delay, repeat
    0x05, 0x0f, 0x09, 0x21, 0x85, REPORT_RUMBLE, 0xa1, 0x02,
    0x09, 0x97, 0x15, 0x00, 0x25, 0x01, 0x75, 0x04, 0x95, 0x01, 0x91, 0x02,
    0x15, 0x00, 0x25, 0x00, 0x75, 0x04, 0x95, 0x01, 0x91, 0x03,
    0x09, 0x70, 0x15, 0x00, 0x25, 0x64, 0x75, 0x08, 0x95, 0x04, 0x91, 0x02,
    0x09, 0x50, 0x66, 0x01, 0x10, 0x55, 0x0e, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x01, 0x91, 0x02,
    0x09, 0xa7, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x01, 0x91, 0x02,
    0x65, 0x00, 0x55, 0x00,
    0x09, 0x7c, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x01, 0x91, 0x02,
    0xc0,
    // Battery: a flag byte that SDL reads, then a percentage that the kernel reads
    0x85, REPORT_BATTERY, 0x75, 0x08, 0x95, 0x01, 0x81, 0x03,
    0x05, 0x06, 0x09, 0x20, 0x15, 0x00, 0x25, 0x64, 0x75, 0x08, 0x95, 0x01, 0x81, 0x02,
    0xc0,
];

/// Everything a gamepad shows at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PadState {
    input: [u8; 14],
    guide: bool,
}

impl PadState {
    pub fn set_input(&mut self, input: [u8; 14]) {
        self.input = input;
    }
    pub fn set_guide(&mut self, down: bool) {
        self.guide = down;
    }

    pub fn report(&self) -> [u8; 17] {
        let word = |i: usize| u16::from_le_bytes([self.input[i], self.input[i + 1]]);
        let b = word(0);
        let mut r = [0u8; 17];
        r[0] = REPORT_INPUT;
        // Signed to unsigned. GIP's Y axis points up, HID's down.
        let sticks = [
            word(6) ^ 0x8000,
            !(word(8) ^ 0x8000),
            word(10) ^ 0x8000,
            !(word(12) ^ 0x8000),
        ];
        for (i, v) in sticks
            .into_iter()
            .chain([word(2).min(1023), word(4).min(1023)])
            .enumerate()
        {
            r[1 + 2 * i..3 + 2 * i].copy_from_slice(&v.to_le_bytes());
        }
        let bit = |n: u32| b >> n & 1 != 0;
        let (up, down, left, right) = (bit(8), bit(9), bit(10), bit(11));
        r[13] = match (up && !down, down && !up, left && !right, right && !left) {
            (true, _, false, false) => 1,
            (true, _, _, true) => 2,
            (_, false, _, true) => 3,
            (_, true, _, true) => 4,
            (_, true, false, _) => 5,
            (_, true, true, _) => 6,
            (false, _, true, _) => 7,
            (true, _, true, _) => 8,
            _ => 0,
        };
        // (GIP button, HID button)
        let map = [
            (4, 0),
            (5, 1),
            (6, 3),
            (7, 4),
            (12, 6),
            (13, 7),
            (3, 10),
            (2, 11),
            (14, 13),
            (15, 14),
        ];
        let mut out = u16::from(self.guide) << 12;
        for (from, to) in map {
            out |= u16::from(bit(from)) << to;
        }
        r[14..16].copy_from_slice(&out.to_le_bytes());
        r
    }
}

pub fn battery_percent(status: u8) -> u8 {
    [10, 40, 70, 100][usize::from(status & 3)]
}

pub fn battery_report(status: u8) -> [u8; 3] {
    [REPORT_BATTERY, status, battery_percent(status)]
}

/// Something a game or the kernel asked of a virtual gamepad.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    Rumble {
        motors: u8,
        level: Levels,
        timing: [u8; 3],
    },
}

pub fn parse_output(r: &[u8]) -> Option<Output> {
    match *r {
        [
            REPORT_RUMBLE,
            motors,
            a,
            b,
            c,
            d,
            duration,
            delay,
            repeat,
            ..,
        ] => Some(Output::Rumble {
            motors,
            level: [a, b, c, d],
            timing: [duration, delay, repeat],
        }),
        _ => None,
    }
}

/// The rumble a game wants, as a function of time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rumble {
    level: Levels,
    start: u64,
    /// Length of one run and of the pause after it.
    on: u64,
    off: u64,
    end: u64,
}

impl Rumble {
    pub fn request(&mut self, o: &Output, now: u64) {
        let Output::Rumble {
            motors,
            level,
            timing: [duration, delay, repeat],
        } = *o;
        // Motors that are not mentioned go on, unless their time is up.
        let mut new = if now < self.end { self.level } else { [0; 4] };
        for (i, bit) in [3, 2, 1, 0].into_iter().enumerate() {
            if motors & 1 << bit != 0 {
                new[i] = level[i].min(100);
            }
        }
        // Times are in units of 10 ms.
        let (on, off) = (
            u64::from(duration) * 10 * MSEC,
            u64::from(delay) * 10 * MSEC,
        );
        *self = Self {
            level: new,
            start: now,
            on,
            off,
            end: now + (on + off) * (u64::from(repeat) + 1),
        };
    }

    /// What the motors should do now, and when that changes.
    pub fn at(&self, now: u64) -> (Levels, u64) {
        if now >= self.end || self.level == [0; 4] {
            return ([0; 4], u64::MAX);
        }
        if self.off == 0 {
            return (self.level, self.end);
        }
        let cycle = self.on + self.off;
        let position = now.saturating_sub(self.start) % cycle;
        if position < self.on {
            (self.level, now + self.on - position)
        } else {
            ([0; 4], now + cycle - position)
        }
    }
}

/// One virtual gamepad. Dropping it unplugs it.
pub trait VirtualPad {
    fn send(&mut self, report: &[u8]) -> std::io::Result<()>;
    fn set_battery(&mut self, status: u8) -> std::io::Result<()>;
}

/// Creates virtual gamepads. Outputs must be delivered tagged with `mac`.
pub trait PadFactory {
    fn create(&mut self, mac: Mac) -> std::io::Result<Box<dyn VirtualPad>>;
}
