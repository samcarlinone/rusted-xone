//! GIP, the protocol spoken by Xbox One controllers.
//!
//! `Link` is one controller's side of the conversation. It does no I/O: feed it packets and
//! the time, then collect what to send and what happened. That makes it testable and lets a
//! debug capture be replayed through the exact same code.

use crate::auth::{Auth, Step};
use crate::recorder::{Level, Recorder, hex};

const SEC: u64 = 1_000_000;
const MSEC: u64 = 1_000;

const OPT_ACK: u8 = 0x10;
const OPT_INTERNAL: u8 = 0x20;
const OPT_CHUNK_START: u8 = 0x40;
const OPT_CHUNK: u8 = 0x80;

const CMD_ACK: u8 = 0x01;
const CMD_ANNOUNCE: u8 = 0x02;
const CMD_STATUS: u8 = 0x03;
const CMD_IDENTIFY: u8 = 0x04;
const CMD_POWER: u8 = 0x05;
const CMD_AUTH: u8 = 0x06;
const CMD_GUIDE: u8 = 0x07;
const CMD_RUMBLE: u8 = 0x09;
const CMD_LED: u8 = 0x0a;
const CMD_INPUT: u8 = 0x20;

const POWER_ON: u8 = 0x00;
const POWER_OFF: u8 = 0x04;

/// Largest payload of a single packet.
const MAX_PAYLOAD: usize = 58;
/// Unacknowledged chunks in flight.
const CHUNK_BURST: usize = 5;
const MAX_MESSAGE: usize = 0xffff;

const IDENTIFY_RETRY: u64 = SEC;
const IDENTIFY_ATTEMPTS: u32 = 5;
const CHUNK_RETRY: u64 = 300 * MSEC;
/// Short messages get more time: a controller busy with the handshake may answer late, and
/// it is not known whether it recognises a repeated message.
const SHORT_RETRY: u64 = SEC;
const CHUNK_ATTEMPTS: u32 = 8;
const AUTH_STALL: u64 = 3 * SEC;
const AUTH_STALL_MAX: u64 = 6 * SEC;
const AUTH_ATTEMPTS: u32 = 10;
/// The controller firmware misbehaves when rumble packets come closer than this.
const RUMBLE_INTERVAL: u64 = 10 * MSEC;
const RUMBLE_STOP_REPEAT: u64 = 100 * MSEC;
/// Motors stop by themselves unless told to go on, so that nothing we fail to say can leave
/// them running. A renewal is due well before the longest run of a single command, 2.55 s.
const RUMBLE_RENEW: u64 = SEC;
const RUMBLE_UNIT: u64 = 10 * MSEC;

/// Ask a controller for a sign of life after this much silence.
const QUIET: u64 = 2 * SEC;
const PING_INTERVAL: u64 = SEC / 2;
/// Unanswered requests after which a controller that used to answer is considered silent.
const PINGS: u32 = 5;
/// The handshake demands answers all the time, so silence during it needs no further proof.
const HANDSHAKE_SILENCE: u64 = 20 * SEC;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub command: u8,
    pub options: u8,
    pub sequence: u8,
    pub length: usize,
    /// Position of a chunk, or the total length in the first one.
    pub offset: usize,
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
    for i in 0..4 {
        let b = *data.get(*pos)?;
        *pos += 1;
        v |= usize::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

impl Header {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![self.command, self.options, self.sequence];
        put_varint(&mut out, self.length);
        let mut offset = Vec::new();
        if self.options & OPT_CHUNK != 0 {
            put_varint(&mut offset, self.offset);
        }
        // Headers have even length. A redundant varint byte provides the padding.
        if (out.len() + offset.len()) % 2 != 0 {
            if let Some(last) = out.last_mut() {
                *last |= 0x80;
            }
            out.push(0);
        }
        out.extend(offset);
        out
    }

    /// Returns the header and its encoded size.
    pub fn decode(data: &[u8]) -> Option<(Self, usize)> {
        let &[command, options, sequence, ..] = data else {
            return None;
        };
        let mut pos = 3;
        let length = get_varint(data, &mut pos)?;
        let offset = if options & OPT_CHUNK != 0 {
            get_varint(data, &mut pos)?
        } else {
            0
        };
        Some((
            Self {
                command,
                options,
                sequence,
                length,
                offset,
            },
            pos,
        ))
    }
}

/// One line of explanation for a packet, for debug files.
pub fn describe(data: &[u8]) -> String {
    let mut parts = Vec::new();
    let mut rest = data;
    while rest.len() > 3 {
        let Some((h, n)) = Header::decode(rest) else {
            parts.push("bad header".into());
            break;
        };
        let name = match h.command {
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
        let mut s = format!(
            "gip {name}({:02x}) seq={} len={}",
            h.command, h.sequence, h.length
        );
        if h.options & OPT_CHUNK != 0 {
            let what = if h.options & OPT_CHUNK_START != 0 {
                "total"
            } else {
                "at"
            };
            s.push_str(&format!(" chunk {what}={}", h.offset));
        }
        if h.options & OPT_ACK != 0 {
            s.push_str(" ack-wanted");
        }
        if h.options & 0x0f != 0 {
            s.push_str(&format!(" accessory={}", h.options & 0x0f));
        }
        parts.push(s);
        match rest.get(n + h.length..) {
            Some(r) => rest = r,
            None => {
                parts.push("truncated".into());
                break;
            }
        }
    }
    parts.join("; ")
}

/// Whether a packet is one of the high-volume kinds.
pub fn is_noisy(data: &[u8]) -> bool {
    matches!(data.first(), Some(&(CMD_INPUT | CMD_RUMBLE)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The controller introduced itself and can be used.
    Ready,
    Input([u8; 14]),
    Guide(bool),
    /// Raw status byte: bits 0-1 level, bits 2-3 battery type.
    Battery(u8),
    SessionKey([u8; 16]),
    /// The controller said goodbye.
    Off,
    /// It never introduced itself, despite several requests.
    Unresponsive,
    /// It used to answer and no longer does. Repeated until it is heard again.
    Silent,
}

/// How far the conversation has got. Whatever only matters in one phase lives inside it, so
/// leaving a phase cannot leave anything behind.
enum Phase {
    /// Waiting for the controller to identify itself.
    Greeting {
        asked: u64,
        attempts: u32,
    },
    Handshake(Box<Handshake>),
    /// The key is known on both sides, but the controller has not asked to use it yet. Until
    /// then, "handshake complete" is repeated `left` more times.
    Confirming {
        again: u64,
        left: u32,
    },
    Encrypted,
    /// The handshake never worked out. Controllers can be used without it.
    Plain,
}

struct Handshake {
    auth: Auth,
    sending: Sending,
    /// When the controller last contributed something.
    progress: u64,
    attempt: u32,
}

enum Sending {
    Nothing,
    Message(Outgoing),
    /// Nobody acknowledges the end marker of a long message, and without it the controller
    /// never looks at the message. So repeat it `left` more times.
    EndMarker {
        header: Header,
        again: u64,
        left: u32,
    },
}

struct Incoming {
    header: Header,
    data: Vec<u8>,
    received: usize,
    complete_at: Option<u64>,
}

struct Outgoing {
    command: u8,
    sequence: u8,
    data: Vec<u8>,
    acked: usize,
    last_activity: u64,
    attempts: u32,
}

impl Outgoing {
    /// What to send next, given what has been acknowledged.
    fn packets(&self) -> Vec<(Header, Vec<u8>)> {
        let total = self.data.len();
        let base = Header {
            command: self.command,
            options: OPT_INTERNAL | OPT_CHUNK,
            sequence: self.sequence,
            length: 0,
            offset: 0,
        };
        if total <= MAX_PAYLOAD {
            return vec![(
                Header {
                    options: OPT_INTERNAL | OPT_ACK,
                    length: total,
                    ..base
                },
                self.data.clone(),
            )];
        }
        if self.acked == 0 {
            // The first chunk announces the total length and must be acknowledged alone.
            let options = base.options | OPT_CHUNK_START | OPT_ACK;
            let h = Header {
                options,
                length: MAX_PAYLOAD,
                offset: total,
                ..base
            };
            return vec![(h, self.data[..MAX_PAYLOAD].to_vec())];
        }
        let chunks: Vec<_> = self.data[self.acked..]
            .chunks(MAX_PAYLOAD)
            .take(CHUNK_BURST)
            .collect();
        let mut offset = self.acked;
        let mut packets = Vec::new();
        for (i, c) in chunks.iter().enumerate() {
            let ack = if i + 1 == chunks.len() { OPT_ACK } else { 0 };
            packets.push((
                Header {
                    options: base.options | ack,
                    length: c.len(),
                    offset,
                    ..base
                },
                c.to_vec(),
            ));
            offset += c.len();
        }
        packets
    }
}

/// What we last told the motors.
struct Motors {
    level: [u8; 4],
    at: u64,
    /// When to say it again.
    again: Option<u64>,
}

/// What we know about whether the controller is still there.
struct Life {
    /// When it last sent anything, or when it connected.
    heard: u64,
    spoke: bool,
    /// It has answered a ping before, so silence means something.
    answers: bool,
    next_ping: u64,
    /// Pings since it was last heard, and since it connected.
    unanswered: u32,
    pings: u32,
}

pub struct Packet {
    pub data: Vec<u8>,
}

pub struct Link {
    name: String,
    rec: Recorder,
    phase: Phase,
    life: Life,
    sequence: u8,
    led: u8,
    incoming: Option<Incoming>,
    send: Vec<Packet>,
    events: Vec<Event>,
    /// `None` until the first command, which clears what an earlier connection left running.
    motors: Option<Motors>,
    accessory_seen: bool,
    vendor: u16,
}

impl Link {
    pub fn new(name: String, led: u8, rec: Recorder, now: u64) -> Self {
        Self {
            name,
            rec,
            // The controller normally speaks first. If not, `tick` asks after a while.
            phase: Phase::Greeting {
                asked: now + SEC,
                attempts: 0,
            },
            life: Life {
                heard: now,
                spoke: false,
                answers: false,
                next_ping: now,
                unanswered: 0,
                pings: 0,
            },
            sequence: 0,
            led,
            incoming: None,
            send: Vec::new(),
            events: Vec::new(),
            motors: None,
            accessory_seen: false,
            vendor: 0,
        }
    }

    fn log(&self, level: Level, msg: impl AsRef<str>) {
        self.rec
            .log(level, "gip", format!("{}: {}", self.name, msg.as_ref()));
    }

    /// Whether it has sent anything since it connected.
    pub fn spoke(&self) -> bool {
        self.life.spoke
    }
    /// Whether it introduced itself and can be used.
    pub fn is_ready(&self) -> bool {
        !matches!(self.phase, Phase::Greeting { .. })
    }
    pub fn is_encrypted(&self) -> bool {
        matches!(self.phase, Phase::Encrypted)
    }

    pub fn take_packets(&mut self) -> Vec<Packet> {
        std::mem::take(&mut self.send)
    }

    pub fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    // ---- sending ---------------------------------------------------------------------

    fn next_sequence(&mut self) -> u8 {
        self.sequence = self.sequence.checked_add(1).unwrap_or(1);
        self.sequence
    }

    fn put(&mut self, h: Header, payload: &[u8]) {
        let mut data = h.encode();
        data.extend(payload);
        self.send.push(Packet { data });
    }

    fn simple(&mut self, command: u8, options: u8, payload: &[u8]) {
        let sequence = self.next_sequence();
        self.put(
            Header {
                command,
                options,
                sequence,
                length: payload.len(),
                offset: 0,
            },
            payload,
        );
    }

    /// Send a message of any size that the controller must acknowledge.
    fn message(&mut self, command: u8, data: Vec<u8>, now: u64) {
        let sequence = self.next_sequence();
        if let Phase::Handshake(h) = &mut self.phase {
            let o = Outgoing {
                command,
                sequence,
                data,
                acked: 0,
                last_activity: now,
                attempts: 1,
            };
            let packets = o.packets();
            h.sending = Sending::Message(o);
            self.put_all(packets);
        }
    }

    fn put_all(&mut self, packets: Vec<(Header, Vec<u8>)>) {
        for (h, p) in packets {
            self.put(h, &p);
        }
    }

    fn acknowledge(&mut self, h: &Header, received: usize, remaining: usize) {
        let mut p = [0u8; 9];
        p[1] = h.command;
        p[2] = OPT_INTERNAL | h.options & 0x0f;
        p[3..5].copy_from_slice(&(received as u16).to_le_bytes());
        p[7..9].copy_from_slice(&(remaining as u16).to_le_bytes());
        let ack = Header {
            command: CMD_ACK,
            options: OPT_INTERNAL | h.options & 0x0f,
            sequence: h.sequence,
            length: p.len(),
            offset: 0,
        };
        self.put(ack, &p);
    }

    // ---- receiving -------------------------------------------------------------------

    /// Process one frame, which may hold several packets.
    pub fn receive(&mut self, frame: &[u8], now: u64) {
        self.life.heard = now;
        self.life.spoke = true;
        self.life.unanswered = 0;
        let mut rest = frame;
        while rest.len() > 3 {
            let parsed =
                Header::decode(rest).and_then(|(h, n)| Some((h, rest.get(n..n + h.length)?, n)));
            let Some((h, payload, n)) = parsed else {
                self.log(
                    Level::Warn,
                    format!("dropped malformed packet {}", hex(rest)),
                );
                return;
            };
            self.packet(h, payload, now);
            rest = &rest[n + h.length..];
        }
    }

    fn packet(&mut self, h: Header, payload: &[u8], now: u64) {
        if h.options & 0x0f != 0 {
            // Headset or chatpad. Unsupported: be polite and otherwise ignore it.
            if !self.accessory_seen {
                self.accessory_seen = true;
                self.log(
                    Level::Info,
                    "accessory attached to controller (not supported)",
                );
            }
            if h.options & OPT_ACK != 0 && h.options & OPT_CHUNK == 0 {
                self.acknowledge(&h, payload.len(), 0);
            }
            return;
        }
        if h.options & OPT_CHUNK != 0 {
            self.chunk(h, payload, now);
            return;
        }
        if h.options & OPT_ACK != 0 {
            self.acknowledge(&h, payload.len(), 0);
        }
        self.dispatch(h.command, payload, now);
    }

    fn chunk(&mut self, h: Header, payload: &[u8], now: u64) {
        let offset = if h.options & OPT_CHUNK_START != 0 {
            if h.offset > MAX_MESSAGE || h.offset < payload.len() {
                self.log(
                    Level::Warn,
                    format!("dropped message with bad length {}", h.offset),
                );
                return;
            }
            let repeated = self.incoming.as_ref().is_some_and(|i| {
                i.header.sequence == h.sequence
                    && i.header.command == h.command
                    && i.data.len() == h.offset
            });
            if !repeated {
                self.incoming = Some(Incoming {
                    header: h,
                    data: vec![0; h.offset],
                    received: 0,
                    complete_at: None,
                });
            }
            0
        } else {
            h.offset
        };
        let Some(inc) = self
            .incoming
            .as_mut()
            .filter(|i| i.header.command == h.command)
        else {
            // Controllers repeat the end marker, and may repeat chunks of a finished message
            // when our acknowledgement got lost.
            if !payload.is_empty() && h.options & OPT_ACK != 0 {
                self.acknowledge(&h, offset + payload.len(), 0);
            }
            return;
        };
        let total = inc.data.len();
        if payload.is_empty() {
            if inc.received == total {
                self.finish_incoming(now);
            } else {
                let received = inc.received;
                self.log(
                    Level::Warn,
                    format!("message ended early, {received} of {total} bytes"),
                );
                self.incoming = None;
            }
            return;
        }
        let end = offset + payload.len();
        if end > total {
            self.log(
                Level::Warn,
                format!("chunk past the end ({end} of {total})"),
            );
            return;
        }
        let gap = offset > inc.received;
        if !gap {
            inc.data[offset..end].copy_from_slice(payload);
            inc.received = inc.received.max(end);
        }
        let received = inc.received;
        if received == total && inc.complete_at.is_none() {
            // In case the end marker never arrives.
            inc.complete_at = Some(now + 500 * MSEC);
        }
        // Reporting only what arrived in order makes the controller resend the rest.
        if h.options & OPT_ACK != 0 || received == total || gap {
            if gap {
                self.log(
                    Level::Debug,
                    format!("missing chunk, have {received}, got {offset}"),
                );
            }
            self.acknowledge(&h, received, total - received);
        }
    }

    fn finish_incoming(&mut self, now: u64) {
        if let Some(i) = self.incoming.take() {
            self.dispatch(i.header.command, &i.data, now);
        }
    }

    fn dispatch(&mut self, command: u8, p: &[u8], now: u64) {
        match command {
            CMD_INPUT => {
                if let Some(input) = p.first_chunk::<14>() {
                    self.events.push(Event::Input(*input));
                } else {
                    self.log(Level::Warn, "short input packet");
                }
            }
            CMD_GUIDE => {
                if let [down, 0x5b, ..] = p {
                    self.events.push(Event::Guide(*down & 1 != 0));
                }
            }
            CMD_STATUS => match p.first() {
                Some(s) if s & 0x80 == 0 => {
                    self.log(Level::Info, "controller is turning off");
                    self.events.push(Event::Off);
                }
                Some(s) => self.events.push(Event::Battery(*s)),
                None => {}
            },
            CMD_ANNOUNCE => self.announced(p, now),
            CMD_IDENTIFY => self.identified(p, now),
            CMD_ACK => self.acknowledged(p, now),
            CMD_AUTH => {
                if let Phase::Handshake(h) = &mut self.phase {
                    h.progress = now;
                    let step = h.auth.receive(p);
                    if step != Step::Wait {
                        // The answer proves that our message arrived, acknowledged or not.
                        h.sending = Sending::Nothing;
                    }
                    self.auth_step(step, now);
                }
            }
            _ => {}
        }
    }

    fn announced(&mut self, p: &[u8], now: u64) {
        let word = |i: usize| {
            p.get(i..i + 2)
                .map_or(0, |b| u16::from_le_bytes([b[0], b[1]]))
        };
        self.vendor = word(8);
        self.log(
            Level::Info,
            format!(
                "controller {:04x}:{:04x}, firmware {}.{}.{}",
                self.vendor,
                word(10),
                word(12),
                word(14),
                word(16)
            ),
        );
        match self.phase {
            // Our request may still be in flight.
            Phase::Greeting { asked, attempts } if attempts > 0 && now < asked + 200 * MSEC => {}
            Phase::Greeting { attempts, .. } => self.ask_identity(attempts, now),
            // It missed that it is in use. Had it restarted, it would have associated again,
            // which creates a new link. The handshake must not be repeated here: over an
            // encrypted connection, that can leave the two sides with different keys.
            _ => {
                self.log(Level::Info, "controller still waiting, repeating setup");
                self.power_on();
            }
        }
    }

    fn ask_identity(&mut self, attempts: u32, now: u64) {
        self.phase = Phase::Greeting {
            asked: now,
            attempts: attempts + 1,
        };
        self.simple(CMD_IDENTIFY, OPT_INTERNAL, &[]);
    }

    fn identified(&mut self, p: &[u8], now: u64) {
        if self.is_ready() {
            return;
        }
        let classes = device_classes(p);
        self.log(Level::Info, format!("identified as {classes:?}"));
        if !classes.iter().any(|c| c == "Windows.Xbox.Input.Gamepad") {
            self.log(Level::Warn, "not a known gamepad type, trying anyway");
        }
        self.make_ready(now);
    }

    fn power_on(&mut self) {
        self.simple(CMD_POWER, OPT_INTERNAL, &[POWER_ON]);
        self.simple(CMD_LED, OPT_INTERNAL, &[0, 0x01, self.led]);
    }

    fn make_ready(&mut self, now: u64) {
        self.power_on();
        self.events.push(Event::Ready);
        self.start_auth(1, now);
    }

    fn acknowledged(&mut self, p: &[u8], now: u64) {
        let &[_, command, _, lo, hi, ..] = p else {
            return;
        };
        if command == CMD_LED {
            self.life.answers = true;
            return;
        }
        let Phase::Handshake(h) = &mut self.phase else {
            return;
        };
        let Sending::Message(o) = &mut h.sending else {
            return;
        };
        let received = usize::from(u16::from_le_bytes([lo, hi]));
        // An acknowledgement that brings nothing new is a duplicate; the timer covers losses.
        if command != o.command || received > o.data.len() || received <= o.acked {
            return;
        }
        o.acked = received;
        o.last_activity = now;
        o.attempts = 1;
        if received < o.data.len() {
            let packets = o.packets();
            self.put_all(packets);
        } else if received <= MAX_PAYLOAD {
            h.sending = Sending::Nothing;
        } else {
            // An empty chunk marks the end.
            let header = Header {
                command: o.command,
                options: OPT_INTERNAL | OPT_CHUNK,
                sequence: o.sequence,
                length: 0,
                offset: received,
            };
            h.sending = Sending::EndMarker {
                header,
                again: now + CHUNK_RETRY,
                left: 3,
            };
            self.put(header, &[]);
        }
    }

    // ---- handshake -------------------------------------------------------------------

    fn start_auth(&mut self, attempt: u32, now: u64) {
        let mut auth = Auth::new();
        let step = auth.start();
        self.phase = Phase::Handshake(Box::new(Handshake {
            auth,
            sending: Sending::Nothing,
            progress: now,
            attempt,
        }));
        self.auth_step(step, now);
    }

    fn auth_step(&mut self, step: Step, now: u64) {
        match step {
            Step::Wait => {}
            Step::Send(p) => self.message(CMD_AUTH, p, now),
            Step::Done(key) => {
                self.log(Level::Info, "handshake complete");
                self.phase = Phase::Confirming {
                    again: now + SEC,
                    left: 5,
                };
                self.simple(CMD_AUTH, OPT_INTERNAL, &[1, 0]);
                self.events.push(Event::SessionKey(key));
            }
            Step::Failed(why) => {
                self.log(Level::Warn, format!("handshake failed: {why}"));
                // Leave the retry to the timer so a confused controller gets a pause.
            }
        }
    }

    /// The controller wants to switch to encryption. Returns whether we can: without a key
    /// from a finished handshake, the request is a leftover or a mistake.
    pub fn encryption_requested(&mut self, now: u64) -> bool {
        match self.phase {
            Phase::Encrypted => true,
            Phase::Confirming { .. } => {
                self.phase = Phase::Encrypted;
                self.life.next_ping = now + PING_INTERVAL;
                true
            }
            _ => false,
        }
    }

    // ---- output ----------------------------------------------------------------------

    /// Make the motors do `level`: left trigger, right trigger, strong, weak. Call this
    /// again and again; it sends something only when that is needed. `until` is when the
    /// level will change next.
    pub fn drive_motors(&mut self, level: [u8; 4], until: u64, now: u64) {
        if !self.is_ready() || now < self.motors_due(level) {
            return;
        }
        let changed = self.motors.as_ref().is_none_or(|m| m.level != level);
        let again = if level != [0; 4] {
            Some(now + RUMBLE_RENEW)
        } else {
            // A lost "stop" would leave them running until the last command expires.
            changed.then_some(now + RUMBLE_STOP_REPEAT)
        };
        self.motors = Some(Motors {
            level,
            at: now,
            again,
        });
        let duration = until
            .saturating_sub(now)
            .div_ceil(RUMBLE_UNIT)
            .clamp(1, 255) as u8;
        let [lt, rt, strong, weak] = level;
        self.simple(
            CMD_RUMBLE,
            0,
            &[0, 0x0f, lt, rt, strong, weak, duration, 0, 0],
        );
    }

    /// When `drive_motors` has something to send if the motors should do `level`.
    pub fn motors_due(&self, level: [u8; 4]) -> u64 {
        match &self.motors {
            None => 0,
            Some(m) if m.level != level => m.at + RUMBLE_INTERVAL,
            Some(m) => m.again.unwrap_or(u64::MAX),
        }
    }

    pub fn power_off(&mut self) {
        self.simple(CMD_POWER, OPT_INTERNAL, &[POWER_OFF]);
    }

    /// Something suggests that the controller is gone: ask it right away.
    pub fn suspect(&mut self, now: u64) {
        self.life.next_ping = now;
    }

    // ---- time ------------------------------------------------------------------------

    /// `suspected`: whether we need to know if the controller is still there.
    pub fn tick(&mut self, suspected: bool, now: u64) {
        if self
            .incoming
            .as_ref()
            .is_some_and(|i| i.complete_at.is_some_and(|t| now >= t))
        {
            self.finish_incoming(now);
        }
        match &mut self.phase {
            &mut Phase::Greeting { asked, attempts } => self.tick_greeting(asked, attempts, now),
            Phase::Handshake(_) => self.tick_handshake(now),
            Phase::Confirming { again, left } if *left > 0 && now >= *again => {
                *again = now + SEC;
                *left -= 1;
                self.simple(CMD_AUTH, OPT_INTERNAL, &[1, 0]);
            }
            _ => {}
        }
        self.check_life(suspected, now);
    }

    fn tick_greeting(&mut self, asked: u64, attempts: u32, now: u64) {
        if now < asked + IDENTIFY_RETRY {
            return;
        }
        if attempts < IDENTIFY_ATTEMPTS {
            self.log(
                Level::Debug,
                format!("asking for identity (attempt {})", attempts + 1),
            );
            self.incoming = None;
            self.ask_identity(attempts, now);
        } else if self.vendor == 0x045e {
            // It is there and it is Microsoft's: the details are not essential.
            self.log(
                Level::Warn,
                "controller did not describe itself, assuming a gamepad",
            );
            self.make_ready(now);
        } else {
            self.events.push(Event::Unresponsive);
        }
    }

    fn tick_handshake(&mut self, now: u64) {
        let Phase::Handshake(h) = &mut self.phase else {
            return;
        };
        let attempt = h.attempt;
        // Back off: 3, 6, 6... seconds.
        if now >= h.progress + (AUTH_STALL * u64::from(attempt)).min(AUTH_STALL_MAX) {
            if attempt < AUTH_ATTEMPTS {
                self.log(
                    Level::Warn,
                    format!("handshake stalled, restarting (attempt {})", attempt + 1),
                );
                self.incoming = None;
                self.start_auth(attempt + 1, now);
            } else {
                self.log(
                    Level::Error,
                    "handshake keeps failing, continuing without encryption",
                );
                self.phase = Phase::Plain;
            }
            return;
        }
        let mut gave_up = false;
        let packets = match &mut h.sending {
            Sending::Message(o)
                if now
                    >= o.last_activity
                        + if o.data.len() <= MAX_PAYLOAD {
                            SHORT_RETRY
                        } else {
                            CHUNK_RETRY
                        } =>
            {
                o.last_activity = now;
                o.attempts += 1;
                gave_up = o.attempts > CHUNK_ATTEMPTS;
                if gave_up { Vec::new() } else { o.packets() }
            }
            Sending::EndMarker {
                header,
                again,
                left,
            } if *left > 0 && now >= *again => {
                *again = now + CHUNK_RETRY;
                *left -= 1;
                vec![(*header, Vec::new())]
            }
            _ => return,
        };
        if gave_up {
            h.sending = Sending::Nothing;
            self.log(Level::Warn, "gave up sending a message");
        } else {
            self.log(Level::Debug, "resending part of the handshake");
            self.put_all(packets);
        }
    }

    fn check_life(&mut self, suspected: bool, now: u64) {
        let quiet = now.saturating_sub(self.life.heard);
        let settled = match self.phase {
            Phase::Greeting { .. } => return,
            Phase::Handshake(_) => {
                if quiet >= HANDSHAKE_SILENCE {
                    self.events.push(Event::Silent);
                }
                false
            }
            Phase::Confirming { left, .. } => left == 0,
            Phase::Encrypted | Phase::Plain => true,
        };
        let l = &self.life;
        if l.answers && l.unanswered >= PINGS && quiet >= QUIET {
            self.events.push(Event::Silent);
        }
        // Find out early whether it answers at all, so that later silence can be judged.
        let learning = !l.answers && l.pings < PINGS;
        let wondering = quiet >= QUIET && (l.answers || l.unanswered < PINGS);
        if now >= l.next_ping && (suspected || settled && (learning || wondering)) {
            self.life.next_ping = now + PING_INTERVAL;
            self.life.unanswered += 1;
            self.life.pings += 1;
            // Setting the light to what it already is changes nothing, but must be acknowledged.
            self.simple(CMD_LED, OPT_INTERNAL | OPT_ACK, &[0, 0x01, self.led]);
        }
    }
}

/// Class names from an identify response. Tolerates anything.
fn device_classes(p: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    // Offsets are relative to byte 16; the class list offset is the sixth of them.
    let Some(body) = p.get(16..) else {
        return out;
    };
    let word = |i: usize| {
        body.get(i..i + 2)
            .map(|b| usize::from(u16::from_le_bytes([b[0], b[1]])))
    };
    let Some(mut pos) = word(10).filter(|o| *o != 0) else {
        return out;
    };
    let count = body.get(pos).copied().unwrap_or(0);
    pos += 1;
    for _ in 0..count {
        let Some(s) = word(pos).and_then(|n| body.get(pos + 2..pos + 2 + n)) else {
            break;
        };
        pos += 2 + s.len();
        out.push(String::from_utf8_lossy(s).into_owned());
    }
    out
}
