//! The MediaTek MT76x2 chip inside the dongle, running Microsoft's firmware.
//!
//! Register values, command numbers and ordering come from the xow, xone and mt76 projects.
//! Where the order looks arbitrary, it is what is known to work on hardware.

use crate::bytes::ReadLe;
use crate::ids::{Key, Mac, Slot};
use crate::recorder::{Dir, Logger, Recorder, hex};
use crate::usb::{Error, Result, Usb};
use crate::wlan;
use std::fmt::Display;
use std::time::Duration;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

// USB vendor requests.
const REQ_DEV_MODE: u8 = 0x01;
const REQ_WRITE: u8 = 0x06;
const REQ_READ: u8 = 0x07;
const REQ_WRITE_CFG: u8 = 0x46;
const REQ_READ_CFG: u8 = 0x47;
const DEV_MODE_RESET: u16 = 0x01;
const DEV_MODE_START: u16 = 0x12;

/// Marks a register that lives in the chip's configuration space.
const CFG: u32 = 1 << 30;
const FW_STATE: u32 = 0x0230 | CFG;
const FW_DMA_LEN: u32 = 0x0234 | CFG;
const RF_PATCH: u32 = 0x0130 | CFG;

const EFUSE_CTRL: u32 = 0x0024;
const EFUSE_DATA: u32 = 0x0028;
const EFUSE_KICK: u32 = 1 << 30;
const CHIP_VERSION: u32 = 0x0000;
const MAC_SYS_CTRL: u32 = 0x1004;
const MAC_RX_TX: u32 = 0x0c;
const RX_FILTER: u32 = 0x1400;
/// Only frames addressed to us.
const FILTER_NORMAL: u32 = 0x017f17;
/// Everything on the channel.
const FILTER_WIDE: u32 = 0x014f13;
const BEACON_TIME: u32 = 0x1114;
/// Interval 0x640, TSF timer, AP sync mode, TBTT timer, transmit beacon.
const BEACON_ON: u32 = 0x001f_0640;

const WLAN_MEM: u32 = 0x41_0000;
const MAC_ADDR: u32 = 0x1008;
const MAC_BSSID: u32 = 0x1010;
const BEACON_MEM: u32 = 0xc000;
fn slot_addr(slot: Slot) -> u32 {
    0x1800 + u32::from(slot.wcid()) * 8
}
fn slot_key(slot: Slot) -> u32 {
    0x8000 + u32::from(slot.wcid()) * 32
}
fn slot_iv(slot: Slot) -> u32 {
    0xa000 + u32::from(slot.wcid()) * 8
}
fn slot_attr(slot: Slot) -> u32 {
    0xa800 + u32::from(slot.wcid()) * 4
}

// Commands to the chip's processor.
const CMD_PACKET: u32 = 0;
const CMD_SELECT: u32 = 1;
const CMD_LOAD_CR: u32 = 2;
const CMD_MICROSOFT: u32 = 3;
const CMD_BURST_WRITE: u32 = 8;
const CMD_LED: u32 = 16;
const CMD_POWER: u32 = 20;
const CMD_WAKE: u32 = 24;
const CMD_CHANNEL: u32 = 30;
const CMD_CALIBRATE: u32 = 31;

// Sub-commands of CMD_MICROSOFT.
const MS_SET_MAC: u32 = 0;
const MS_ADD_CLIENT: u32 = 1;
const MS_REMOVE_CLIENT: u32 = 2;
const MS_IDLE_TIME: u32 = 5;
const MS_CHANNELS: u32 = 7;

const RADIO_OFF: u32 = 0x30;
const RADIO_ON: u32 = 0x31;

const FW_CHUNK: usize = 0x3800;
const FW_ILM: u32 = 0x08_0000;
const FW_DLM: u32 = 0x11_0800;
const FW_HEADER: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Led {
    Blink = 0,
    On = 1,
    Off = 2,
}

/// How hard to try when bringing the firmware up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boot {
    /// Restart firmware that is already running, upload it otherwise.
    Normal,
    /// Always reset the chip and upload again.
    Reload,
}

#[derive(Debug, Clone, Copy)]
struct Channel {
    number: u8,
    /// Which power offset applies: 1-3 on 2.4 GHz, 1-2 on 5 GHz.
    band: u8,
    /// 0 = 20 MHz, 1 = 40 MHz, 2 = 80 MHz.
    width: u8,
    /// 5 GHz power table.
    group: u8,
    scan: bool,
    power: u8,
}

const fn ch(number: u8, band: u8, width: u8, group: u8, scan: bool) -> Channel {
    Channel {
        number,
        band,
        width,
        group,
        scan,
        power: 0,
    }
}

const CHANNELS: [Channel; 12] = [
    ch(0x01, 1, 0, 0, true),
    ch(0x06, 2, 0, 0, true),
    ch(0x0b, 3, 0, 0, true),
    ch(0x24, 1, 1, 1, true),
    ch(0x28, 1, 1, 1, false),
    ch(0x2c, 2, 1, 1, true),
    ch(0x30, 2, 1, 1, false),
    ch(0x95, 1, 2, 5, true),
    ch(0x99, 1, 2, 5, false),
    ch(0x9d, 2, 2, 5, true),
    ch(0xa1, 2, 2, 5, false),
    ch(0xa5, 2, 2, 5, false),
];

const INIT_REGISTERS: [(u32, u32); 63] = [
    (MAC_SYS_CTRL, 0x03),
    (0x0238, 0),
    (MAC_SYS_CTRL, 0),
    (0x1204, 0),
    (0x0070, 0x6b00_6464),
    (0x0208, 0x70),
    (0x0214, 0x2273),
    (0x0218, 0x2344),
    (0x021c, 0x34aa),
    (0x0230, 0x04_1200),
    (0x0250, 0),
    (0x0400, 0x08_0c00),
    (0x0408, 0x1fbf_1f1f),
    (0x0800, 0x01),
    (MAC_SYS_CTRL, MAC_RX_TX),
    (0x1404, 0x13),
    (0x1018, 0x3e_3fff),
    (0x1030, 0xfffc_9855),
    (0x1034, 0xff),
    (0x1104, 0x0109),
    (0x1204, 0),
    (0x1300, 0x06_4320),
    (0x1304, 0x0a_4700),
    (0x1308, 0x04_3238),
    (0x130c, 0x03_212f),
    (0x1328, 0x15_0f0f),
    (0x1330, 0x10_1001),
    (0x1334, 0x01_0000),
    (0x1340, 0x10_583f),
    (0x1348, 0x0a_0f90),
    (0x134c, 0x47d0_1f0f),
    (0x1364, 0x03f4_0003),
    (0x1368, 0x03f4_0003),
    (0x136c, 0x0174_2004),
    (0x1374, 0x0174_2004),
    (0x1378, 0x03f4_2084),
    (0x1380, 0x2c_00dc),
    (0x13a8, 0x2216_0a00),
    (0x13ac, 0x2216_0a76),
    (0x13b0, 0x3f3f_1818),
    (0x13c0, 0x0606),
    (0x13ec, 0x06_0fff),
    (RX_FILTER, FILTER_NORMAL),
    (0x1408, 0x017f),
    (0x140c, 0x8003),
    (0x150c, 0x02),
    (0x1608, 0x02),
    (0x13e0, 0xe3f4_2004),
    (0x13e4, 0xe3f4_2084),
    (0x13e8, 0xe3f4_2104),
    (0x1264, 0),
    (0x1228, 0xee00_0000),
    (0x122c, 0xee00_0000),
    (0x13a0, 0x0f3c_3c3c),
    (0x13a4, 0x0f3c_3c3c),
    (0x0404, 0x1efe_bcf5),
    (0x0a38, 0x0a),
    (0x0504, 0x7f00_0000),
    (0x050c, 0x1a80_0000),
    (0x1100, 0x33a4_0e0a),
    (0x080c, 0x03ff_0223),
    (0x1344, 0),
    (BEACON_TIME, 0x0640),
];
const INIT_REGISTERS_TAIL: [(u32, u32); 2] = [(0x141c, 0xf0e4), (0x110c, 0x015f)];

pub struct Radio<U: Usb> {
    pub usb: U,
    pub mac: Mac,
    channels: [Channel; 12],
    current: usize,
    rec: Recorder,
    log: Logger,
}

impl<U: Usb> Radio<U> {
    pub fn new(usb: U, rec: Recorder) -> Self {
        Self {
            usb,
            mac: Mac([0; 6]),
            channels: CHANNELS,
            current: 0,
            log: rec.logger("radio"),
            rec,
        }
    }

    pub fn channel(&self) -> u8 {
        self.channels[self.current].number
    }

    // ---- registers -------------------------------------------------------------------

    fn read(&mut self, reg: u32) -> Result<u32> {
        let (req, addr) = if reg & CFG != 0 {
            (REQ_READ_CFG, reg & !CFG)
        } else {
            (REQ_READ, reg)
        };
        let d = self
            .usb
            .control_in(req, (addr >> 16) as u16, addr as u16, 4)?;
        let v = d
            .u32_at(0)
            .ok_or_else(|| Error::Usb("short register read".into()))?;
        self.rec.trace(&format!(
            "reg {addr:04x}{} -> {v:08x}",
            if reg & CFG != 0 { "c" } else { "" }
        ));
        Ok(v)
    }

    fn write(&mut self, reg: u32, v: u32) -> Result<()> {
        let (req, addr) = if reg & CFG != 0 {
            (REQ_WRITE_CFG, reg & !CFG)
        } else {
            (REQ_WRITE, reg)
        };
        self.rec.trace(&format!(
            "reg {addr:04x}{} <- {v:08x}",
            if reg & CFG != 0 { "c" } else { "" }
        ));
        self.usb
            .control_out(req, (addr >> 16) as u16, addr as u16, &v.to_le_bytes())
    }

    fn dev_mode(&mut self, mode: u16) -> Result<()> {
        self.rec.trace(&format!("dev_mode {mode:02x}"));
        self.usb.control_out(REQ_DEV_MODE, mode, 0, &[])
    }

    fn poll(&mut self, reg: u32, what: &'static str, done: impl Fn(u32) -> bool) -> Result<()> {
        for _ in 0..50 {
            if done(self.read(reg)?) {
                return Ok(());
            }
            self.usb.sleep(ms(15));
        }
        Err(Error::Timeout(what))
    }

    /// Read calibration data burnt into the chip. Reads start at a multiple of four.
    fn efuse(&mut self, addr: u16, len: usize) -> Result<Vec<u8>> {
        let mut ctrl = self.read(EFUSE_CTRL)?;
        ctrl &= !(0x03ff_00c0);
        ctrl |= EFUSE_KICK | u32::from(addr & !0x0f) << 16;
        self.write(EFUSE_CTRL, ctrl)?;
        self.poll(EFUSE_CTRL, "reading chip calibration", |v| {
            v & EFUSE_KICK == 0
        })?;
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let off = u32::from(addr & 0x0c) + out.len() as u32;
            out.extend(self.read(EFUSE_DATA + off)?.to_le_bytes());
        }
        out.truncate(len);
        Ok(out)
    }

    // ---- commands --------------------------------------------------------------------

    fn command_noted(
        &mut self,
        cmd: u32,
        body: &[u8],
        note: impl Display,
        noisy: bool,
    ) -> Result<()> {
        // Type "command", port "chip processor".
        let msg = wlan::frame_message(1 << 30 | 2 << 27 | cmd << 20, body);
        self.rec.packet(Dir::Out, 'b', &msg, note, noisy);
        self.usb.bulk_out(msg)
    }

    fn command(&mut self, cmd: u32, body: &[u8]) -> Result<()> {
        self.command_noted(cmd, body, format_args!("cmd {cmd}"), false)
    }

    fn command_words(&mut self, cmd: u32, words: &[u32]) -> Result<()> {
        let body: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.command(cmd, &body)
    }

    fn microsoft(&mut self, sub: u32, data: &[u8]) -> Result<()> {
        let mut body = sub.to_le_bytes().to_vec();
        body.extend(data);
        self.command(CMD_MICROSOFT, &body)
    }

    fn burst(&mut self, addr: u32, data: &[u8]) -> Result<()> {
        let mut body = (addr + WLAN_MEM).to_le_bytes().to_vec();
        body.extend(data);
        self.command_noted(
            CMD_BURST_WRITE,
            &body,
            format_args!("write {addr:04x}"),
            false,
        )
    }

    pub fn set_led(&mut self, led: Led) -> Result<()> {
        self.command_words(CMD_LED, &[led as u32])
    }

    // ---- firmware --------------------------------------------------------------------

    /// Bring the firmware up. `Error::Gone` right after an upload is normal: the dongle
    /// may re-enumerate, and the next attempt finds the firmware running.
    pub fn boot(&mut self, image: &[u8], how: Boot) -> Result<()> {
        let state = self.read(FW_STATE)?;
        self.log.debug(format_args!(
            "firmware state {state:08x}, boot mode {how:?}"
        ));
        if how == Boot::Normal && state != 0 {
            // After an upload was cut short this register holds an upload address, and there
            // is nothing to restart. The restart then fails and we fall through.
            match self.restart_firmware() {
                Ok(()) => {
                    self.log.info("restarted running firmware");
                    return Ok(());
                }
                Err(Error::Gone) => return Err(Error::Gone),
                Err(e) => self.log.warn(format_args!(
                    "firmware restart failed ({e}), uploading again"
                )),
            }
        }
        if state != 0 {
            self.patch_rf()?;
            self.dev_mode(DEV_MODE_RESET)?;
            self.usb.sleep(ms(100));
            if let Err(e) = self.poll(FW_STATE, "chip reset", |v| v == 0x8000_0000) {
                if e == Error::Gone {
                    return Err(e);
                }
                self.log.debug(format_args!("{e}, uploading anyway"));
            }
        }
        self.upload(image)
    }

    fn patch_rf(&mut self) -> Result<()> {
        let v = self.read(RF_PATCH)?;
        self.write(RF_PATCH, v & !(1 << 19))
    }

    fn restart_firmware(&mut self) -> Result<()> {
        self.patch_rf()?;
        self.dev_mode(DEV_MODE_START)?;
        self.poll(FW_STATE, "firmware restart", |v| v & 0x8000_0000 != 0)?;
        self.usb.sleep(ms(500));
        Ok(())
    }

    fn upload(&mut self, image: &[u8]) -> Result<()> {
        let (ilm, dlm) = split_firmware(image)?;
        self.log
            .info(format_args!("uploading firmware ({} bytes)", image.len()));
        self.write(0x9018 | CFG, 0x00c0_0000)?;
        self.write(0x0800, 0x01)?;
        self.write(0x09a0, 0x0040_0230)?;
        self.write(0x09a4, 0x01)?;
        self.write(0x09a8, 0x01)?;
        self.write(0x09c4, 0x44)?;
        self.write(0x0a6c, 0x03)?;
        self.upload_part(FW_ILM, ilm)?;
        self.upload_part(FW_DLM, dlm)?;
        self.write(FW_STATE, 0)?;
        self.patch_rf()?;
        self.dev_mode(DEV_MODE_START)?;
        // Give the dongle time to drop off the bus, if it is going to.
        self.usb.sleep(ms(500));
        self.poll(FW_STATE, "firmware start", |v| v & 1 != 0)?;
        self.log.info("firmware running");
        Ok(())
    }

    fn upload_part(&mut self, base: u32, part: &[u8]) -> Result<()> {
        for (i, chunk) in part.chunks(FW_CHUNK).enumerate() {
            let len = (chunk.len() as u32).next_multiple_of(4);
            self.write(FW_STATE, base + (i * FW_CHUNK) as u32)?;
            self.write(FW_DMA_LEN, len << 16)?;
            let msg = wlan::frame_message(1 << 30 | 2 << 27, chunk);
            self.rec
                .trace(&format!("firmware chunk {i} at {base:06x}, {len} bytes"));
            self.usb.bulk_out(msg)?;
            self.usb.flush()?;
            self.poll(FW_DMA_LEN, "firmware upload", |v| {
                v == 0xc000_0000 | len << 16
            })?;
        }
        Ok(())
    }

    // ---- radio setup -----------------------------------------------------------------

    /// Configure the radio. `preferred` is the channel controllers last connected on.
    pub fn init(&mut self, preferred: Option<u8>) -> Result<()> {
        let id = self.efuse(0, 4)?;
        self.log
            .debug(format_args!("chip id {:02x}{:02x}", id[1], id[2]));
        self.command_words(CMD_SELECT, &[1, 1])?;
        self.command_words(CMD_POWER, &[RADIO_ON])?;
        self.command(CMD_LOAD_CR, &[2, 0, 0, 0])?;
        self.usb.flush()?;
        for (reg, v) in INIT_REGISTERS.into_iter().chain(INIT_REGISTERS_TAIL) {
            self.write(reg, v)?;
        }
        self.calibrate_crystal()?;
        self.init_mac()?;
        // Keeps the firmware from dropping idle controllers.
        self.microsoft(MS_IDLE_TIME, &64u32.to_le_bytes())?;
        self.calibrate()?;
        self.init_channels(preferred)?;
        self.usb.sleep(ms(1000));
        // Undo what `prepare_sleep` did, in case the firmware survived a suspend.
        self.wake_on_wireless(false)?;
        self.set_beacon(false, false)?;
        self.usb.flush()
    }

    fn calibrate_crystal(&mut self) -> Result<()> {
        let trim = self.efuse(0x9e, 4)?;
        let raw = trim[2];
        let offset = match raw {
            0xff => 0,
            r if r & 0x80 != 0 => -i32::from(r & 0x7f),
            r => i32::from(r & 0x7f),
        };
        let mut base = trim[3];
        if base == 0 || base == 0xff {
            base = self.efuse(0x3a, 4)?[2];
            if base == 0 || base == 0xff {
                base = 0x14;
            }
        }
        let value = (i32::from(base & 0x7f) + offset).clamp(0, 0x7f) as u32;
        let ctrl = self.read(0x0114 | CFG)?;
        self.write(0x0114 | CFG, ctrl & !0x7f00 | value << 8)?;
        self.write(0x0118 | CFG, 0x7f00)?;
        self.write(0x0020, 0x0091_a7ff)
    }

    fn init_mac(&mut self) -> Result<()> {
        let e = self.efuse(4, 6)?;
        let mut mac = [0; 6];
        mac.copy_from_slice(&e[..6]);
        // Controllers only talk to hosts in this address range.
        if mac[0] != 0x62 {
            mac[..3].copy_from_slice(&[0x62, 0x45, 0xbd]);
        }
        let mac = Mac(mac);
        self.mac = mac;
        self.log.info(format_args!("dongle address {}", mac));
        self.burst(MAC_ADDR, &*mac)?;
        self.burst(MAC_BSSID, &*mac)?;
        self.microsoft(MS_SET_MAC, &*mac)
    }

    fn calibrate(&mut self) -> Result<()> {
        self.write(0x2320, 0x1836_5efa)?;
        self.write(0x2324, 0x1836_5efa)?;
        // Without this reset, controllers associate unreliably.
        self.usb.flush()?;
        self.write(MAC_SYS_CTRL, 0)?;
        self.write(0x0504, 0)?;
        self.write(0x050c, 0)?;
        self.command_words(CMD_CALIBRATE, &[2, 0])?;
        self.command_words(CMD_CALIBRATE, &[3, 1])?;
        self.command_words(CMD_CALIBRATE, &[4, 0])?;
        self.usb.flush()?;
        self.write(MAC_SYS_CTRL, MAC_RX_TX)
    }

    fn channel_power(&mut self, c: Channel) -> Result<u8> {
        let (addr, idx) = if c.width == 0 {
            (0x56, 4)
        } else {
            (0x62 + u16::from(c.group) * 5, 5)
        };
        let e = self.efuse(addr, 8)?;
        let target = e[idx];
        let delta = e[idx + usize::from(c.band)];
        // Bit 7: offset is valid. Bit 6: raise instead of lower.
        Ok(match delta {
            d if d & 0x80 == 0 => target,
            d if d & 0x40 != 0 => target.saturating_add(d & 0x3f),
            d => target.saturating_sub(d & 0x3f),
        })
    }

    fn init_channels(&mut self, preferred: Option<u8>) -> Result<()> {
        self.write(RX_FILTER, FILTER_WIDE)?;
        let mut best = (0, 0);
        for i in 0..self.channels.len() {
            let power = self.channel_power(self.channels[i])?;
            self.channels[i].power = power;
            let c = self.channels[i];
            self.switch_channel(c)?;
            if power > best.1 {
                best = (i, power);
            }
            self.log
                .debug(format_args!("channel {} power {power}", c.number));
        }
        self.write(RX_FILTER, FILTER_NORMAL)?;

        self.current = preferred
            .and_then(|p| self.channels.iter().position(|c| c.number == p))
            .unwrap_or(best.0);
        self.log
            .info(format_args!("using channel {}", self.channel()));

        let mut c = self.channels[self.current];
        c.scan = true;
        self.switch_channel(c)?;
        self.command_words(CMD_POWER, &[RADIO_OFF])?;
        self.usb.flush()?;
        self.usb.sleep(ms(50));
        self.command_words(CMD_POWER, &[RADIO_ON])?;
        c.scan = false;
        self.switch_channel(c)?;

        let mut words = vec![1, u32::from(c.number), self.channels.len() as u32 - 1];
        words.extend(
            self.channels
                .iter()
                .filter(|o| o.number != c.number)
                .map(|o| u32::from(o.number)),
        );
        let body: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.microsoft(MS_CHANNELS, &body)
    }

    fn switch_channel(&mut self, c: Channel) -> Result<()> {
        let mut m = [0u8; 20];
        m[0] = c.number;
        // Use the first transmit and receive stream.
        m[4] = 1;
        m[5] = 1;
        m[16] = c.width;
        m[17] = c.power;
        m[18] = c.scan.into();
        self.command_noted(CMD_CHANNEL, &m, format_args!("channel {}", c.number), false)
    }

    /// Move to the next channel, for controllers that cannot hear us on this one.
    pub fn next_channel(&mut self) -> Result<()> {
        self.current = (self.current + 1) % self.channels.len();
        self.switch_channel(self.channels[self.current])?;
        self.log
            .debug(format_args!("moved to channel {}", self.channel()));
        Ok(())
    }

    /// Set what we advertise (`pairing`) and whether to receive frames not addressed to us.
    pub fn set_beacon(&mut self, pairing: bool, wide: bool) -> Result<()> {
        self.write(RX_FILTER, if wide { FILTER_WIDE } else { FILTER_NORMAL })?;
        let beacon = wlan::beacon(self.mac, self.channel(), pairing);
        self.burst(BEACON_MEM, &beacon)?;
        self.write(BEACON_TIME, BEACON_ON)
    }

    /// Whether the chip still does what `set_beacon` told it. Compares the receive filter and
    /// the part of the beacon that differs between dongles, channels and pairing states.
    pub fn is_set_up(&mut self, pairing: bool, wide: bool) -> Result<bool> {
        self.usb.flush()?;
        if self.read(RX_FILTER)? != if wide { FILTER_WIDE } else { FILTER_NORMAL } {
            return Ok(false);
        }
        let beacon = wlan::beacon(self.mac, self.channel(), pairing);
        for at in [64, 68] {
            if self.read(BEACON_MEM + at)?.to_le_bytes() != beacon[at as usize..][..4] {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Check that the chip is still set up as an active access point.
    pub fn health(&mut self) -> Result<()> {
        let version = self.read(CHIP_VERSION)?;
        let mac = self.read(MAC_SYS_CTRL)?;
        let beacon = self.read(BEACON_TIME)?;
        if version == 0
            || version == u32::MAX
            || mac & MAC_RX_TX != MAC_RX_TX
            || beacon & 0x1f_0000 != 0x1f_0000
        {
            return Err(Error::Unhealthy(format!(
                "version {version:08x}, mac {mac:08x}, beacon {beacon:08x}"
            )));
        }
        Ok(())
    }

    // ---- sleep -----------------------------------------------------------------------

    fn wake_on_wireless(&mut self, on: bool) -> Result<()> {
        let route = [3, 0, 0, 0, on.into()];
        let enable = [1, 0, 0, 0, on.into(), self.channel()];
        if on {
            self.command(CMD_WAKE, &enable)?;
            self.command(CMD_WAKE, &route)
        } else {
            self.command(CMD_WAKE, &route)?;
            self.command(CMD_WAKE, &enable)
        }
    }

    /// Leave the radio in a state where a controller can wake the machine.
    pub fn prepare_sleep(&mut self) -> Result<()> {
        self.write(MAC_SYS_CTRL, 0)?;
        self.wake_on_wireless(true)?;
        self.usb.flush()
    }

    // ---- controllers -----------------------------------------------------------------

    /// Send a management frame outside any controller's slot.
    fn send_wlan(&mut self, frame: &[u8], note: impl Display) -> Result<()> {
        let mut body = wlan::txwi(0xff, frame.len()).to_vec();
        body.extend(frame);
        // WLAN port, EDCA queue, wireless info valid, raw 802.11.
        let msg = wlan::frame_message(2 << 25 | 1 << 24 | 1 << 19, &body);
        self.rec.packet(Dir::Out, 'b', &msg, note, false);
        self.usb.bulk_out(msg)
    }

    pub fn accept_pairing(&mut self, addr: Mac) -> Result<()> {
        let mut f = wlan::mgmt_header(wlan::SUBTYPE_RESERVED, addr, self.mac);
        f.extend([
            0x70, 0x02, 0x00, 0x45, 0x55, 0x01, 0x0f, 0x8f, 0xff, 0x87, 0x1f,
        ]);
        self.send_wlan(&f, "pairing accepted")
    }

    pub fn add_client(&mut self, slot: Slot, addr: Mac) -> Result<()> {
        self.burst(slot_addr(slot), &*addr)?;
        self.microsoft(MS_ADD_CLIENT, &[slot.index(), 0, 0, 0, 0x40, 0x1f, 0, 0])?;
        self.confirm_association(addr)
    }

    pub fn confirm_association(&mut self, addr: Mac) -> Result<()> {
        let mut f = wlan::mgmt_header(wlan::SUBTYPE_ASSOC_RESP, addr, self.mac);
        // Status and association id as sent by Microsoft's driver.
        f.extend([0, 0, 0x10, 0x01, 0x00, 0x0f]);
        f.extend([0; 8]);
        self.send_wlan(&f, "association response")
    }

    pub fn remove_client(&mut self, slot: Slot) -> Result<()> {
        self.microsoft(MS_REMOVE_CLIENT, &[slot.index(), 0, 0, 0])?;
        self.burst(slot_addr(slot), &[0; 6])?;
        self.clear_key(slot)
    }

    pub fn clear_key(&mut self, slot: Slot) -> Result<()> {
        self.burst(slot_iv(slot), &[0; 8])?;
        self.burst(slot_attr(slot), &[0; 4])?;
        self.burst(slot_key(slot), &[0; 16])
    }

    pub fn set_key(&mut self, slot: Slot, key: &Key) -> Result<()> {
        // Never record the key itself.
        let mut body = (slot_key(slot) + WLAN_MEM).to_le_bytes().to_vec();
        body.extend(key.0);
        let msg = wlan::frame_message(1 << 30 | 2 << 27 | CMD_BURST_WRITE << 20, &body);
        self.rec.trace(&format!(
            "session key for {slot} written (value not recorded)"
        ));
        self.usb.bulk_out(msg)?;
        self.burst(slot_iv(slot), &[1, 0, 0, 0x20, 0, 0, 0, 0])?;
        // AES-CCMP, pairwise.
        self.burst(slot_attr(slot), &[0x09, 0, 0, 0])
    }

    /// Tell a controller that encryption is on.
    pub fn confirm_encryption(&mut self, slot: Slot, addr: Mac) -> Result<()> {
        let mut f = wlan::mgmt_header(wlan::SUBTYPE_RESERVED, addr, self.mac);
        f.extend([0x70, 0x10, 0, 0]);
        let mut body = vec![0, 0, 0, slot.index(), 0, 0, 0, 0];
        body.extend(wlan::txwi(slot.index(), f.len()));
        body.extend(f);
        self.command_noted(CMD_PACKET, &body, "encryption confirmed", false)
    }

    pub fn send_data(
        &mut self,
        slot: Slot,
        addr: Mac,
        encrypted: bool,
        gip: &[u8],
        note: impl Display,
        noisy: bool,
    ) -> Result<()> {
        let mut body = vec![0, 0, 0, slot.index(), 0, 0, 0, 0];
        let hdr = wlan::qos_header(addr, self.mac, encrypted);
        body.extend(wlan::txwi(slot.index(), hdr.len() + gip.len()));
        body.extend(hdr);
        // The chip wants the payload aligned to four bytes.
        body.extend([0, 0]);
        body.extend(gip);
        self.command_noted(CMD_PACKET, &body, note, noisy)
    }
}

/// Validate a firmware image and split it into its two parts.
pub fn split_firmware(image: &[u8]) -> Result<(&[u8], &[u8])> {
    let (Some(ilm), Some(dlm)) = (image.u32_at(0), image.u32_at(4)) else {
        return Err(Error::Firmware("file too short".into()));
    };
    if image.len() as u64 != FW_HEADER as u64 + u64::from(ilm) + u64::from(dlm)
        || ilm == 0
        || dlm == 0
    {
        return Err(Error::Firmware(format!(
            "not a dongle firmware file (starts {})",
            hex(&image[..8])
        )));
    }
    Ok(image[FW_HEADER..].split_at(ilm as usize))
}
