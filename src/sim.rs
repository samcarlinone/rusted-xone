//! A fake dongle with fake controllers, for testing without hardware.
//!
//! It models what the chip, its firmware and the controllers are known to do, including the
//! conditions under which they stay silent, and can inject faults. It is written from the
//! device's side of the protocol and shares only constants and primitives with the driver.
//! It cannot prove anything about real radio behaviour.

use crate::auth::*;
use crate::ids::Mac;
use crate::usb::{EP_IN_CMD, EP_IN_WLAN, Error, Result, Usb};
use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use p256::elliptic_curve::Generate;
use rsa::pkcs1::EncodeRsaPublicKey;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::Duration;

const MS: u64 = 1_000;
const CFG: u32 = 1 << 30;
const FCE_ADDR: u32 = 0x230 | CFG;
const FCE_LEN: u32 = 0x234 | CFG;
pub const SIM_FIRMWARE_ILM: usize = 40_000;
pub const SIM_FIRMWARE_DLM: usize = 5_001;

/// A file the driver accepts as firmware and the simulator recognises.
pub fn firmware_image() -> Vec<u8> {
    let mut f = (SIM_FIRMWARE_ILM as u32).to_le_bytes().to_vec();
    f.extend((SIM_FIRMWARE_DLM as u32).to_le_bytes());
    f.resize(32, 0);
    f.extend((0..SIM_FIRMWARE_ILM + SIM_FIRMWARE_DLM).map(|i| (i * 7 + i / 251) as u8));
    f
}

/// Small deterministic generator, so that failing tests can be repeated.
pub struct Rng(pub u64);
impl Rng {
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn chance(&mut self, p: f64) -> bool {
        p > 0.0 && (self.next() >> 11) as f64 / ((1u64 << 53) as f64) < p
    }
}

/// Probabilities per message, in both directions.
#[derive(Default, Clone, Copy)]
pub struct Faults {
    pub drop: f64,
    pub duplicate: f64,
    pub corrupt: f64,
    pub truncate: f64,
}

// ---- controller ----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Off,
    Searching,
    Associated,
    /// Powered on by the host, sending input.
    Running,
}

struct Sending {
    command: u8,
    seq: u8,
    data: Vec<u8>,
    acked: usize,
    at: u64,
}

pub struct Controller {
    pub mac: Mac,
    pub version: u8,
    /// Knows this dongle from an earlier pairing.
    pub paired: bool,
    pub phase: Phase,
    /// The only channel it listens on, or 0 for any.
    pub channel: u8,
    pub key: Option<[u8; 16]>,
    pub encrypted: bool,
    pub handshakes: u32,
    /// Every rumble command, as received.
    pub rumbles: Vec<[u8; 9]>,
    pub led: Option<u8>,
    pub input: [u8; 14],
    pub guide: bool,
    pub battery: u8,
    /// Time between input packets, or 0 to send only on change.
    pub input_interval: u64,
    /// Never answers identify requests.
    pub mute: bool,
    /// Never acknowledges a request to set its light.
    pub ignores_pings: bool,
    sent_input: [u8; 14],
    sent_guide: bool,
    input_at: u64,
    status_at: u64,
    announce_at: u64,
    next_try: u64,
    seq: u8,
    /// Recent messages, to recognise repeats.
    seen: VecDeque<(u8, u8)>,
    sending: Option<Sending>,
    queue: VecDeque<(u8, Vec<u8>)>,
    receiving: Option<(u8, u8, Vec<u8>, usize)>,
    transcript: Vec<u8>,
    random_host: [u8; 32],
    random_me: [u8; 32],
    master: [u8; 48],
    ecdh: Option<p256::ecdh::EphemeralSecret>,
    last_auth: u8,
    want_encryption: Option<u64>,
}

/// Slow the first time.
pub fn rsa_key() -> &'static rsa::PrivateKey {
    static KEY: OnceLock<rsa::PrivateKey> = OnceLock::new();
    KEY.get_or_init(|| rsa::PrivateKey::new(&mut UnwrapErr(SysRng), 2048).expect("key generation"))
}

fn varint(out: &mut Vec<u8>, mut v: usize) {
    while v > 127 {
        out.push(0x80 | v as u8 & 0x7f);
        v >>= 7;
    }
    out.push(v as u8);
}

fn read_varint(d: &[u8], pos: &mut usize) -> Option<usize> {
    let mut v = 0;
    let mut shift = 0;
    loop {
        let b = *d.get(*pos)?;
        *pos += 1;
        v |= ((b & 0x7f) as usize) << shift;
        shift += 7;
        if b < 0x80 {
            return Some(v);
        }
        if shift > 21 {
            return None;
        }
    }
}

impl Controller {
    pub fn new(mac: Mac, version: u8, paired: bool) -> Self {
        Self {
            mac,
            version,
            paired,
            phase: Phase::Off,
            channel: 0,
            key: None,
            encrypted: false,
            handshakes: 0,
            rumbles: Vec::new(),
            led: None,
            input: [0; 14],
            guide: false,
            battery: 0x8b,
            input_interval: 0,
            mute: false,
            ignores_pings: false,
            sent_input: [0; 14],
            sent_guide: false,
            input_at: 0,
            status_at: 0,
            announce_at: 0,
            next_try: 0,
            seq: 0,
            seen: VecDeque::new(),
            sending: None,
            queue: VecDeque::new(),
            receiving: None,
            transcript: Vec::new(),
            random_host: [0; 32],
            random_me: [0; 32],
            master: [0; 48],
            ecdh: None,
            last_auth: 0,
            want_encryption: None,
        }
    }

    fn reset(&mut self, phase: Phase) {
        self.phase = phase;
        self.key = None;
        self.encrypted = false;
        self.sending = None;
        self.queue.clear();
        self.receiving = None;
        self.want_encryption = None;
        self.announce_at = 0;
        self.next_try = 0;
        self.last_auth = 0;
        self.sent_input = [0; 14];
        self.sent_guide = false;
        self.seen.clear();
    }

    pub fn turn_on(&mut self) {
        self.reset(Phase::Searching);
    }
    /// Battery pulled: gone without a word.
    pub fn vanish(&mut self) {
        self.reset(Phase::Off);
    }

    fn packet(
        &mut self,
        out: &mut Vec<Vec<u8>>,
        command: u8,
        options: u8,
        seq: Option<u8>,
        offset: Option<usize>,
        payload: &[u8],
    ) {
        let seq = seq.unwrap_or_else(|| {
            self.seq = self.seq % 255 + 1;
            self.seq
        });
        let mut p = vec![command, options, seq];
        varint(&mut p, payload.len());
        let mut tail = Vec::new();
        if let Some(o) = offset {
            varint(&mut tail, o);
        }
        if (p.len() + tail.len()) % 2 == 1 {
            *p.last_mut().unwrap() |= 0x80;
            p.push(0);
        }
        p.extend(tail);
        p.extend(payload);
        out.push(p);
    }

    fn message(&mut self, out: &mut Vec<Vec<u8>>, command: u8, data: Vec<u8>, now: u64) {
        if data.len() <= 58 {
            self.packet(out, command, 0x20, None, None, &data);
        } else {
            self.queue.push_back((command, data));
            self.next_message(out, now);
        }
    }

    fn next_message(&mut self, out: &mut Vec<Vec<u8>>, now: u64) {
        if self.sending.is_none()
            && let Some((command, data)) = self.queue.pop_front()
        {
            self.seq = self.seq % 255 + 1;
            self.sending = Some(Sending {
                command,
                seq: self.seq,
                data,
                acked: 0,
                at: now,
            });
            self.send_rest(out, now);
        }
    }

    fn send_rest(&mut self, out: &mut Vec<Vec<u8>>, now: u64) {
        let Some(s) = &mut self.sending else { return };
        s.at = now;
        let (command, seq, acked, total) = (s.command, s.seq, s.acked, s.data.len());
        let data = s.data.clone();
        if acked == 0 {
            self.packet(out, command, 0xf0, Some(seq), Some(total), &data[..58]);
            return;
        }
        let mut pos = acked;
        while pos < total {
            let end = (pos + 58).min(total);
            let ack = if end == total { 0x10 } else { 0 };
            self.packet(
                out,
                command,
                0xa0 | ack,
                Some(seq),
                Some(pos),
                &data[pos..end],
            );
            pos = end;
        }
    }

    /// One GIP frame from the host.
    fn receive(&mut self, frame: &[u8], out: &mut Vec<Vec<u8>>, now: u64) {
        let &[command, options, seq, ..] = frame else {
            return;
        };
        let mut pos = 3;
        let Some(len) = read_varint(frame, &mut pos) else {
            return;
        };
        let offset = if options & 0x80 != 0 {
            match read_varint(frame, &mut pos) {
                Some(o) => o,
                None => return,
            }
        } else {
            0
        };
        // Real controllers require even headers.
        if pos % 2 != 0 {
            return;
        }
        let Some(p) = frame.get(pos..pos + len) else {
            return;
        };
        let ack = |me: &mut Self, out: &mut Vec<Vec<u8>>, got: usize, left: usize| {
            let a = [
                0,
                command,
                0x20,
                got as u8,
                (got >> 8) as u8,
                0,
                0,
                left as u8,
                (left >> 8) as u8,
            ];
            me.packet(out, 1, 0x20, Some(seq), None, &a);
        };
        if options & 0x80 == 0 {
            if options & 0x10 != 0 && !(command == 10 && self.ignores_pings) {
                ack(self, out, len, 0);
            }
            // Repeats are acknowledged but not acted upon.
            if command == 1 || !self.seen.contains(&(command, seq)) {
                self.seen.push_back((command, seq));
                if self.seen.len() > 8 {
                    self.seen.pop_front();
                }
                self.handle(command, p.to_vec(), out, now);
            }
            return;
        }
        if options & 0x40 != 0 {
            let repeated = matches!(&self.receiving, Some((c, s, d, _)) if *c == command && *s == seq && d.len() == offset);
            if !repeated {
                self.receiving = Some((command, seq, vec![0; offset], 0));
            }
        }
        let Some((c, s, data, got)) = &mut self.receiving else {
            if options & 0x10 != 0 {
                ack(self, out, offset + len, 0);
            }
            return;
        };
        if *c != command || *s != seq {
            return;
        }
        let at = if options & 0x40 != 0 { 0 } else { offset };
        if len == 0 {
            if *got == data.len() {
                let d = std::mem::take(data);
                self.receiving = None;
                self.handle(command, d, out, now);
            }
            return;
        }
        if at + len > data.len() {
            return;
        }
        if at <= *got {
            data[at..at + len].copy_from_slice(p);
            *got = (*got).max(at + len);
        }
        let (got, total) = (*got, data.len());
        if options & 0x10 != 0 {
            ack(self, out, got, total - got);
        }
    }

    fn handle(&mut self, command: u8, p: Vec<u8>, out: &mut Vec<Vec<u8>>, now: u64) {
        match command {
            1 => {
                let Some(s) = &mut self.sending else { return };
                if p.len() < 9 || p[1] != s.command {
                    return;
                }
                let got = p[3] as usize | (p[4] as usize) << 8;
                if got > s.data.len() || got <= s.acked {
                    return;
                }
                s.acked = got;
                if got == s.data.len() {
                    let (c, q) = (s.command, s.seq);
                    self.sending = None;
                    self.packet(out, c, 0xa0, Some(q), Some(got), &[]);
                    self.next_message(out, now);
                } else {
                    self.send_rest(out, now);
                }
            }
            4 if !self.mute => {
                let mut d = vec![0; 16];
                let class = b"Windows.Xbox.Input.Gamepad";
                // Offsets of eight tables; only the class list (sixth) is filled in.
                let mut body = vec![0u8; 22];
                body[10] = 22;
                body.push(1);
                body.extend((class.len() as u16).to_le_bytes());
                body.extend(class);
                body.resize(200, 0x55);
                d.extend(body);
                if self.sending.as_ref().is_none_or(|s| s.command != 4) {
                    self.message(out, 4, d, now);
                }
            }
            5 => match p.first() {
                Some(0) => {
                    self.phase = Phase::Running;
                    self.input_at = now;
                    self.status_at = now;
                }
                Some(4) => self.reset(Phase::Off),
                _ => {}
            },
            6 => self.auth(&p, out, now),
            9 => {
                if let Ok(r) = <[u8; 9]>::try_from(&p[..]) {
                    self.rumbles.push(r);
                }
            }
            10 => self.led = p.get(2).copied(),
            _ => {}
        }
    }

    // ---- handshake, controller side --------------------------------------------------

    fn auth(&mut self, p: &[u8], out: &mut Vec<Vec<u8>>, now: u64) {
        if p == [1, 0] {
            if self.key.is_some() && !self.encrypted {
                self.handshakes += 1;
                self.want_encryption = Some(now);
            }
            return;
        }
        let &[0, options, 0, command, hi, lo, ..] = p else {
            return;
        };
        let len = usize::from(hi) << 8 | usize::from(lo);
        if options & 0x02 != 0 {
            self.auth_reply(command, len, out, now);
            return;
        }
        let Some(data) = p.get(6..6 + len) else {
            return;
        };
        let body = &data[4..];
        self.last_auth = command;
        let mut ok = true;
        match command {
            HOST_HELLO | HOST_HELLO2 => {
                self.transcript = data.to_vec();
                self.random_host.copy_from_slice(&body[..32]);
                self.key = None;
            }
            HOST_SECRET => {
                self.transcript.extend(data);
                match rsa_key().decrypt(rsa::Pkcs1v15Encrypt, body) {
                    Ok(pms) => prf(&pms, "Master Secret", &self.randoms(), &mut self.master),
                    Err(_) => ok = false,
                }
            }
            HOST_PUBKEY2 => {
                self.transcript.extend(data);
                let theirs = body.try_into().ok().and_then(|b| parse_point(b).ok());
                match (theirs, &self.ecdh) {
                    (Some(t), Some(ours)) => {
                        let s = Sha256::digest(ours.diffie_hellman(&t).raw_secret_bytes());
                        prf(&s, "Master Secret", &self.randoms(), &mut self.master);
                    }
                    _ => ok = false,
                }
            }
            HOST_FINISH | HOST_FINISH2 => {
                ok = body == self.finished("Host Finished");
                self.transcript.extend(data);
            }
            _ => ok = false,
        }
        self.message(out, 6, vec![0, 0xc1, 0, if ok { 1 } else { 2 }, 0, 0], now);
    }

    fn randoms(&self) -> [u8; 64] {
        let mut r = [0; 64];
        r[..32].copy_from_slice(&self.random_host);
        r[32..].copy_from_slice(&self.random_me);
        r
    }

    fn finished(&self, label: &str) -> [u8; 32] {
        let mut f = [0; 32];
        prf(
            &self.master,
            label,
            &Sha256::digest(&self.transcript),
            &mut f,
        );
        f
    }

    fn auth_reply(&mut self, command: u8, len: usize, out: &mut Vec<Vec<u8>>, now: u64) {
        let mut inner = command;
        let mut body = match command {
            // A newer controller answers the old hello with a new one.
            CLIENT_HELLO if self.version == 2 => {
                inner = CLIENT_HELLO2;
                vec![0; 32]
            }
            CLIENT_HELLO | CLIENT_HELLO2 => {
                getrandom::fill(&mut self.random_me).unwrap();
                self.random_me.to_vec()
            }
            CLIENT_CERT => {
                let mut c = vec![0x30, 0x82, 0x03, 0x00, 1, 2, 3];
                c.extend(rsa_key().to_public_key().to_pkcs1_der().unwrap().as_bytes());
                c.extend([9; 50]);
                c
            }
            CLIENT_CERT2 => b"CERT".to_vec(),
            CLIENT_PUBKEY2 => {
                let e = p256::ecdh::EphemeralSecret::generate();
                let b = point_bytes(&e.public_key());
                self.ecdh = Some(e);
                b
            }
            CLIENT_FINISH | CLIENT_FINISH2 => {
                let mut key = [0; 16];
                prf(
                    &self.master,
                    "EXPORTER DAWN data channel session key for controller",
                    &self.randoms(),
                    &mut key,
                );
                self.key = Some(key);
                self.finished("Device Finished").to_vec()
            }
            _ => return,
        };
        if command != CLIENT_CERT {
            body.resize(len - 4, 0);
        }
        let mut data = vec![inner, self.version];
        data.extend((body.len() as u16).to_be_bytes());
        data.extend(body);
        if inner == command {
            self.transcript.extend(&data);
        }
        let mut p = vec![0, 0xc0, 0, command];
        p.extend((data.len() as u16).to_be_bytes());
        p.extend(data);
        self.message(out, 6, p, now);
    }

    /// Unprompted traffic.
    fn tick(&mut self, out: &mut Vec<Vec<u8>>, now: u64) {
        if self
            .sending
            .as_ref()
            .is_some_and(|s| now >= s.at + 400 * MS)
        {
            self.send_rest(out, now);
        }
        if self.phase == Phase::Associated && now >= self.announce_at && self.sending.is_none() {
            self.announce_at = now + 2_000 * MS;
            let mut a = self.mac.to_vec();
            a.extend([0, 0]);
            for w in [0x045eu16, 0x02ea, 2, 5, 7, 0, 1, 0, 0, 0] {
                a.extend(w.to_le_bytes());
            }
            self.packet(out, 2, 0x20, None, None, &a);
        }
        if self.phase != Phase::Running {
            return;
        }
        if now >= self.status_at {
            self.status_at = now + 20_000 * MS;
            let b = self.battery;
            self.packet(out, 3, 0x20, None, None, &[b, 0, 0, 0]);
        }
        if self.guide != self.sent_guide {
            self.sent_guide = self.guide;
            let g = self.guide.into();
            self.packet(out, 7, 0x30, None, None, &[g, 0x5b]);
        }
        let due = self.input_interval != 0 && now >= self.input_at;
        if due || self.input != self.sent_input {
            self.input_at = now + self.input_interval;
            self.sent_input = self.input;
            let i = self.input;
            self.packet(out, 0x20, 0, None, None, &i);
        }
    }
}

// ---- dongle --------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chip {
    Cold,
    Running,
}

pub struct Dongle {
    pub controllers: Vec<Controller>,
    pub faults: Faults,
    pub rng: Rng,
    /// Drop off the bus once when freshly loaded firmware starts.
    pub reenumerate: bool,
    pub gone: bool,
    /// The chip answers but its processor is dead.
    pub hung: bool,
    /// Firmware can neither be started nor reset until the device is replugged.
    pub broken: bool,
    pub uploads: u32,
    pub restarts: u32,
    pub led: Option<u8>,
    pub channel: u8,
    pub wake_armed: bool,
    pub violations: Vec<String>,
    chip: Chip,
    regs: HashMap<u32, u32>,
    mem: HashMap<u32, u8>,
    efuse: Vec<u8>,
    loaded: Vec<u8>,
    to_host: VecDeque<(u8, Vec<u8>)>,
    now: u64,
}

impl Dongle {
    pub fn new(controllers: Vec<Controller>, seed: u64) -> Self {
        let mut efuse = vec![0; 0x200];
        efuse[..4].copy_from_slice(&[0, 0x12, 0x76, 0]);
        efuse[4..10].copy_from_slice(&[0x6c, 0x5d, 0x3a, 0x11, 0x22, 0x33]);
        for a in [0x5a, 0x67, 0x6c, 0x80] {
            efuse[a] = 0x20;
        }
        efuse[0x81] = 0xc4;
        Self {
            controllers,
            faults: Faults::default(),
            rng: Rng(seed | 1),
            reenumerate: true,
            gone: false,
            hung: false,
            broken: false,
            uploads: 0,
            restarts: 0,
            led: None,
            channel: 0,
            wake_armed: false,
            violations: Vec::new(),
            chip: Chip::Cold,
            regs: HashMap::new(),
            mem: HashMap::new(),
            efuse,
            loaded: Vec::new(),
            to_host: VecDeque::new(),
            now: 0,
        }
    }

    pub fn is_running(&self) -> bool {
        self.chip == Chip::Running
    }

    fn reg(&self, a: u32) -> u32 {
        self.regs.get(&a).copied().unwrap_or(0)
    }

    pub fn bytes(&self, a: u32, n: u32) -> Vec<u8> {
        (a..a + n)
            .map(|a| self.mem.get(&a).copied().unwrap_or(0))
            .collect()
    }

    pub fn mac(&self) -> Mac {
        Mac(self.bytes(0x1008, 6).try_into().unwrap())
    }

    /// Whether controllers can hear the dongle at all.
    pub fn on_air(&self) -> bool {
        self.chip == Chip::Running
            && !self.hung
            && self.reg(0x1004) == 0x0c
            && self.reg(0x1114) & 0x1f_0000 == 0x1f_0000
            && self.reg(0x130 | CFG) & 1 << 19 == 0
            && self.bytes(0xc000 + 20, 1) == [0x80]
            && self.bytes(0xc000 + 20 + 10, 6) == *self.mac()
    }

    pub fn advertises_pairing(&self) -> bool {
        // TXWI 20, header 24, fixed fields 12, then the flag at byte 10 of the elements.
        self.on_air() && self.bytes(0xc000 + 66, 1) == [1]
    }

    fn slot(&self, mac: Mac) -> Option<u8> {
        (1..=16).find(|w| self.bytes(0x1800 + u32::from(*w) * 8, 6) == *mac)
    }

    // ---- USB -------------------------------------------------------------------------

    pub fn control_in(&mut self, request: u8, value: u16, index: u16) -> Option<Vec<u8>> {
        let addr = u32::from(value) << 16 | u32::from(index);
        let a = match request {
            0x07 => addr,
            0x47 => addr | CFG,
            _ => return None,
        };
        let v = match a {
            0 => 0x7612_0044,
            0xc000..0xc800 => u32::from_le_bytes(self.bytes(a, 4).try_into().unwrap()),
            _ => self.reg(a),
        };
        Some(v.to_le_bytes().to_vec())
    }

    pub fn control_out(&mut self, request: u8, value: u16, index: u16, data: &[u8]) {
        let addr = u32::from(value) << 16 | u32::from(index);
        if request == 1 {
            return self.dev_mode(value);
        }
        let Ok(v) = <[u8; 4]>::try_from(data).map(u32::from_le_bytes) else {
            self.violations
                .push(format!("register write of {} bytes", data.len()));
            return;
        };
        match (request, addr) {
            (0x06, 0x24) if v & CFG != 0 => {
                let block = (v >> 16 & 0x3f0) as usize;
                for i in 0..4u32 {
                    let at = block + i as usize * 4;
                    let w = u32::from_le_bytes(self.efuse[at..at + 4].try_into().unwrap());
                    self.regs.insert(0x28 + i * 4, w);
                }
                self.regs.insert(0x24, v & !CFG);
            }
            (0x06, _) => {
                self.regs.insert(addr, v);
            }
            (0x46, _) => {
                self.regs.insert(addr | CFG, v);
            }
            _ => self
                .violations
                .push(format!("unknown request {request:02x}")),
        }
    }

    fn reset_controllers(&mut self) {
        for c in &mut self.controllers {
            if c.phase != Phase::Off {
                c.turn_on();
            }
        }
    }

    fn dev_mode(&mut self, mode: u16) {
        if self.broken {
            return;
        }
        match mode {
            0x01 => {
                self.chip = Chip::Cold;
                self.hung = false;
                self.loaded.clear();
                self.regs.clear();
                self.mem.clear();
                self.regs.insert(FCE_ADDR, 0x8000_0000);
                self.regs.insert(0x130 | CFG, 1 << 19);
                self.reset_controllers();
            }
            0x12 => match self.chip {
                Chip::Running if self.hung => {}
                Chip::Running => {
                    self.restarts += 1;
                    self.mem.clear();
                    self.regs.insert(FCE_ADDR, 0x8000_0000);
                    self.reset_controllers();
                }
                Chip::Cold => {
                    let image = firmware_image();
                    // The upload pads the last part to four bytes.
                    let want = image[32..].iter().copied().chain([0; 3]);
                    if self.reg(FCE_ADDR) == 0 && self.loaded.iter().copied().eq(want) {
                        self.uploads += 1;
                        self.chip = Chip::Running;
                        self.regs.insert(FCE_ADDR, 1);
                        if self.reenumerate {
                            self.gone = true;
                        }
                    }
                }
            },
            _ => self
                .violations
                .push(format!("unknown device mode {mode:02x}")),
        }
    }

    pub fn bulk_out(&mut self, msg: &[u8]) {
        if msg.len() < 8 || !msg.len().is_multiple_of(4) {
            self.violations
                .push(format!("bulk message of {} bytes", msg.len()));
            return;
        }
        let info = u32::from_le_bytes(msg[..4].try_into().unwrap());
        let body = &msg[4..msg.len() - 4];
        if (info & 0xffff) as usize != body.len() {
            self.violations.push("length field does not match".into());
            return;
        }
        if self.chip == Chip::Cold {
            let base = self.reg(FCE_ADDR);
            let at = match base {
                0x08_0000..0x11_0800 => (base - 0x08_0000) as usize,
                _ => (base.wrapping_sub(0x11_0800)) as usize + SIM_FIRMWARE_ILM,
            };
            if at == self.loaded.len() && self.reg(FCE_LEN) as usize == body.len() << 16 {
                self.loaded.extend(body);
                self.regs
                    .insert(FCE_LEN, 0xc000_0000 | (body.len() as u32) << 16);
            }
            return;
        }
        if self.hung {
            return;
        }
        if info >> 30 == 1 {
            self.command(info >> 20 & 0x7f, body);
        } else if info >> 27 & 7 == 0 {
            self.transmit(body);
        } else {
            self.violations
                .push(format!("message to unknown port, info {info:08x}"));
        }
    }

    fn command(&mut self, cmd: u32, b: &[u8]) {
        let word = |i: usize| {
            b.get(i..i + 4)
                .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))
        };
        match cmd {
            // Controller data: slot info, then a transmit descriptor and a frame.
            0 => {
                if b.len() < 8 + 20 + 26 || b[3] != b[8 + 5] {
                    self.violations.push("bad data command".into());
                } else {
                    self.transmit(&b[8..]);
                }
            }
            8 => {
                let a = word(0).wrapping_sub(0x41_0000);
                for (i, v) in b[4..].iter().enumerate() {
                    self.mem.insert(a + i as u32, *v);
                }
            }
            16 => self.led = Some(b[0]),
            24 if word(0) == 1 => self.wake_armed = b[4] == 1,
            30 => self.channel = b[0],
            1 | 2 | 3 | 20 | 24 | 31 => {}
            _ => self.violations.push(format!("unknown command {cmd}")),
        }
    }

    /// Send a frame over the air. `b` starts with the transmit descriptor.
    fn transmit(&mut self, b: &[u8]) {
        let (wi, f) = b.split_at(20);
        let len = usize::from(u16::from_le_bytes([wi[6], wi[7]]));
        if self.reg(0x1004) != 0x0c || f.len() < 24 {
            return;
        }
        let to = Mac(f[4..10].try_into().unwrap());
        let slot = self.slot(to);
        let us = self.mac();
        if f[10..16] != *us {
            self.violations
                .push("frame sent from a foreign address".into());
        }
        let key = slot.map(|w| self.bytes(0x8000 + u32::from(w) * 32, 16));
        let copies = if self.rng.chance(self.faults.drop) {
            0
        } else if self.rng.chance(self.faults.duplicate) {
            2
        } else {
            1
        };
        let now = self.now;
        let Some(i) = self
            .controllers
            .iter()
            .position(|c| c.mac == to && c.phase != Phase::Off)
        else {
            return;
        };
        for _ in 0..copies {
            let c = &mut self.controllers[i];
            let mut out = Vec::new();
            match f[0] {
                0x70 if f.len() >= 26 => match f[25] {
                    0x02 if !c.paired => {
                        c.paired = true;
                        c.next_try = now;
                    }
                    0x10 if c.want_encryption.is_some() => {
                        c.want_encryption = None;
                        c.encrypted = true;
                    }
                    _ => {}
                },
                0x10 if c.phase == Phase::Searching => {
                    c.phase = Phase::Associated;
                    c.announce_at = now + 20 * MS;
                }
                0x88 => {
                    let protected = f[1] & 0x40 != 0;
                    if protected != c.encrypted {
                        // A lost confirmation leaves the two sides out of step for a moment.
                        if self.faults.drop == 0.0 {
                            self.violations.push(format!(
                                "encrypted: frame {protected}, controller {}",
                                c.encrypted
                            ));
                        }
                        return;
                    }
                    if protected && key.as_deref() != c.key.as_ref().map(|k| &k[..]) {
                        self.violations.push("wrong encryption key".into());
                        return;
                    }
                    let Some(gip) = f.get(28..len + 2) else {
                        self.violations.push("frame shorter than announced".into());
                        return;
                    };
                    c.receive(gip, &mut out, now);
                }
                _ => {}
            }
            let went_off = self.controllers[i].phase == Phase::Off;
            for g in out {
                self.receive_air(to, 0x88, &g);
            }
            if went_off {
                self.receive_air(to, 0xa0, &[8, 0]);
                return;
            }
        }
    }

    /// A frame from a controller arrives at the dongle.
    fn receive_air(&mut self, from: Mac, kind: u8, payload: &[u8]) {
        if self.hung || self.gone || self.rng.chance(self.faults.drop) {
            return;
        }
        let us = self.mac();
        let slot = self.slot(from).unwrap_or(0);
        let hdr = if kind == 0x88 { 26 } else { 24 };
        let mut wi = [0u8; 32];
        let l2pad = hdr == 26;
        wi[..4].copy_from_slice(&(if l2pad { 1u32 << 14 } else { 0 }).to_le_bytes());
        let len = (hdr + payload.len()) as u32;
        wi[4..8].copy_from_slice(&(len << 16 | u32::from(slot)).to_le_bytes());
        let mut f = wi.to_vec();
        f.extend([kind, u8::from(kind == 0x88), 0, 0]);
        f.extend(*us);
        f.extend(*from);
        f.extend(*us);
        f.resize(32 + hdr + if l2pad { 2 } else { 0 }, 0);
        f.extend(payload);
        self.emit(EP_IN_WLAN, 0, &f);
    }

    fn emit(&mut self, ep: u8, info: u32, body: &[u8]) {
        let mut m = Vec::new();
        let len = body.len().next_multiple_of(4);
        m.extend((info | len as u32).to_le_bytes());
        m.extend(body);
        m.resize(4 + len + 4, 0);
        if self.rng.chance(self.faults.corrupt) {
            let i = self.rng.next() as usize % m.len();
            m[i] ^= 1 << (self.rng.next() % 8);
        }
        if self.rng.chance(self.faults.truncate) {
            m.truncate(self.rng.next() as usize % m.len());
        }
        if self.rng.chance(self.faults.duplicate) {
            self.to_host.push_back((ep, m.clone()));
        }
        self.to_host.push_back((ep, m));
    }

    pub fn press_button(&mut self) {
        self.emit(EP_IN_CMD, 1 << 27 | 4 << 20, &[0; 4]);
    }
    pub fn report_crash(&mut self) {
        self.emit(EP_IN_CMD, 1 << 27 | 0xd << 20, &[0; 4]);
    }
    pub fn report_lost(&mut self, slot: u8) {
        self.emit(EP_IN_CMD, 1 << 27 | 0xe << 20, &[slot, 0, 0, 0]);
    }
    pub fn inject(&mut self, ep: u8, raw: Vec<u8>) {
        self.to_host.push_back((ep, raw));
    }

    /// The chip forgets what was written to its memory.
    pub fn wipe(&mut self, from: u32, len: u32) {
        for a in from..from + len {
            self.mem.insert(a, 0);
        }
    }

    /// Unplug and plug back in. `power` loses the firmware.
    pub fn replug(&mut self, power: bool) {
        self.gone = false;
        self.to_host.clear();
        if power {
            self.dev_mode(0x01);
            self.regs.insert(FCE_ADDR, 0);
        }
    }

    pub fn advance(&mut self, now: u64) {
        self.now = now;
        if self.gone || self.chip == Chip::Cold {
            return;
        }
        let (on_air, pairing) = (self.on_air(), self.advertises_pairing());
        for i in 0..self.controllers.len() {
            let c = &mut self.controllers[i];
            let mac = c.mac;
            let mut out = Vec::new();
            match c.phase {
                Phase::Off => continue,
                Phase::Searching => {
                    let hears = on_air && (c.channel == 0 || c.channel == self.channel);
                    if hears && now >= c.next_try {
                        c.next_try = now + 100 * MS;
                        if c.paired {
                            self.receive_air(mac, 0x00, &[0; 8]);
                        } else if pairing {
                            self.receive_air(mac, 0x70, &[0x70, 0x01, 0, 0, 0, 0]);
                        }
                    }
                    continue;
                }
                Phase::Associated | Phase::Running => {
                    c.tick(&mut out, now);
                    // Keep asking until the host confirms.
                    if c.want_encryption.is_some_and(|t| now >= t) {
                        c.want_encryption = Some(now + 200 * MS);
                        self.receive_air(mac, 0x70, &[0x70, 0x10, 0, 0]);
                    }
                }
            }
            for g in out {
                self.receive_air(mac, 0x88, &g);
            }
        }
    }

    pub fn take(&mut self) -> Option<(u8, Vec<u8>)> {
        self.to_host.pop_front()
    }
}

// ---- virtual time --------------------------------------------------------------------

/// The dongle as seen by the driver under test. Sleeping advances the shared clock.
#[derive(Clone)]
pub struct SimUsb {
    pub dongle: Rc<RefCell<Dongle>>,
    pub clock: Rc<RefCell<u64>>,
    /// Let this many operations succeed, then fail one.
    pub fail_after: Rc<RefCell<Option<u32>>>,
}

impl SimUsb {
    pub fn new(dongle: Dongle) -> Self {
        Self {
            dongle: Rc::new(RefCell::new(dongle)),
            clock: Rc::default(),
            fail_after: Rc::default(),
        }
    }

    fn check(&self) -> Result<()> {
        if self.dongle.borrow().gone {
            return Err(Error::Gone);
        }
        let mut f = self.fail_after.borrow_mut();
        match *f {
            Some(0) => {
                *f = None;
                Err(Error::Usb("injected".into()))
            }
            Some(n) => {
                *f = Some(n - 1);
                Ok(())
            }
            None => Ok(()),
        }
    }
}

impl Usb for SimUsb {
    fn control_in(&mut self, request: u8, value: u16, index: u16, _: u16) -> Result<Vec<u8>> {
        self.check()?;
        self.dongle
            .borrow_mut()
            .control_in(request, value, index)
            .ok_or_else(|| Error::Usb("stall".into()))
    }
    fn control_out(&mut self, request: u8, value: u16, index: u16, data: &[u8]) -> Result<()> {
        self.check()?;
        self.dongle
            .borrow_mut()
            .control_out(request, value, index, data);
        Ok(())
    }
    fn bulk_out(&mut self, data: Vec<u8>) -> Result<()> {
        self.check()?;
        self.dongle.borrow_mut().bulk_out(&data);
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        self.check()
    }
    fn sleep(&mut self, d: Duration) {
        *self.clock.borrow_mut() += d.as_micros() as u64;
        let now = *self.clock.borrow();
        self.dongle.borrow_mut().advance(now);
    }
}
