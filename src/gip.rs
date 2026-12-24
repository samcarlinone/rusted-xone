//! GIP, the protocol spoken by Xbox One controllers.
//!
//! `Link` is one controller's side of the conversation. It does no I/O: feed it packets and
//! the time, then collect what to send and what happened. That makes it testable and lets a
//! debug capture be replayed through the exact same code.

use crate::auth::{Auth, Step};
use crate::recorder::{Level, Recorder, hex};
use std::collections::VecDeque;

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
        let offset = if options & OPT_CHUNK != 0 { get_varint(data, &mut pos)? } else { 0 };
        Some((Self { command, options, sequence, length, offset }, pos))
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
        let mut s = format!("gip {name}({:02x}) seq={} len={}", h.command, h.sequence, h.length);
        if h.options & OPT_CHUNK != 0 {
            let what = if h.options & OPT_CHUNK_START != 0 { "total" } else { "at" };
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Waiting for the controller to identify itself.
    Identifying { asked: u64, attempts: u32 },
    Ready,
    Dead,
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

#[derive(Default)]
struct Rumble {
    /// Left trigger, right trigger, strong, weak: 0-100.
    level: [u8; 4],
    timing: [u8; 3],
    dirty: bool,
    last_sent: u64,
    repeat_stop_at: Option<u64>,
}

pub struct Packet {
    pub data: Vec<u8>,
}

pub struct Link {
    name: String,
    rec: Recorder,
    state: State,
    sequence: u8,
    led: u8,
    incoming: Option<Incoming>,
    outgoing: Option<Outgoing>,
    /// The end marker of the last long message, when to repeat it and how often. Nobody
    /// acknowledges it, and without it the controller never looks at the message.
    end_marker: Option<(Header, u64, u32)>,
    queue: VecDeque<(u8, Vec<u8>)>,
    send: Vec<Packet>,
    events: Vec<Event>,
    auth: Auth,
    auth_activity: Option<u64>,
    auth_attempts: u32,
    /// Next time to repeat "handshake complete", and how often we still will.
    complete_again: Option<(u64, u32)>,
    rumble: Rumble,
    accessory_seen: bool,
    vendor: u16,
}

impl Link {
    pub fn new(name: String, led: u8, rec: Recorder, now: u64) -> Self {
        Self {
            name,
            rec,
            // The controller normally speaks first. If not, `tick` asks after a while.
            state: State::Identifying { asked: now + SEC, attempts: 0 },
            sequence: 0,
            led,
            incoming: None,
            outgoing: None,
            end_marker: None,
            queue: VecDeque::new(),
            send: Vec::new(),
            events: Vec::new(),
            auth: Auth::new(),
            auth_activity: None,
            auth_attempts: 0,
            complete_again: None,
            rumble: Rumble::default(),
            accessory_seen: false,
            vendor: 0,
        }
    }

    fn log(&self, level: Level, msg: impl AsRef<str>) {
        self.rec.log(level, "gip", format!("{}: {}", self.name, msg.as_ref()));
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
        self.put(Header { command, options, sequence, length: payload.len(), offset: 0 }, payload);
    }

    /// Send a message of any size that the controller must acknowledge.
    fn message(&mut self, command: u8, payload: Vec<u8>, now: u64) {
        self.queue.push_back((command, payload));
        self.start_next_message(now);
    }

    fn start_next_message(&mut self, now: u64) {
        if self.outgoing.is_some() {
            return;
        }
        let Some((command, data)) = self.queue.pop_front() else {
            return;
        };
        let sequence = self.next_sequence();
        self.end_marker = None;
        self.outgoing = Some(Outgoing { command, sequence, data, acked: 0, last_activity: now, attempts: 1 });
        self.send_chunks();
    }

    fn send_chunks(&mut self) {
        let Some(o) = &self.outgoing else {
            return;
        };
        let total = o.data.len();
        let base = Header { command: o.command, options: OPT_INTERNAL | OPT_CHUNK, sequence: o.sequence, length: 0, offset: 0 };
        let mut packets = Vec::new();
        if total <= MAX_PAYLOAD {
            packets.push((Header { options: OPT_INTERNAL | OPT_ACK, length: total, ..base }, o.data.clone()));
        } else if o.acked == 0 {
            // The first chunk announces the total length and must be acknowledged alone.
            let h = Header {
                options: base.options | OPT_CHUNK_START | OPT_ACK,
                length: MAX_PAYLOAD,
                offset: total,
                ..base
            };
            packets.push((h, o.data[..MAX_PAYLOAD].to_vec()));
        } else {
            let chunks: Vec<_> = o.data[o.acked..].chunks(MAX_PAYLOAD).take(CHUNK_BURST).collect();
            let mut offset = o.acked;
            for (i, c) in chunks.iter().enumerate() {
                let ack = if i + 1 == chunks.len() { OPT_ACK } else { 0 };
                packets.push((Header { options: base.options | ack, length: c.len(), offset, ..base }, c.to_vec()));
                offset += c.len();
            }
        }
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
        let mut rest = frame;
        while rest.len() > 3 {
            let parsed = Header::decode(rest).and_then(|(h, n)| Some((h, rest.get(n..n + h.length)?, n)));
            let Some((h, payload, n)) = parsed else {
                self.log(Level::Warn, format!("dropped malformed packet {}", hex(rest)));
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
                self.log(Level::Info, "accessory attached to controller (not supported)");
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
                self.log(Level::Warn, format!("dropped message with bad length {}", h.offset));
                return;
            }
            let repeated = self.incoming.as_ref().is_some_and(|i| {
                i.header.sequence == h.sequence && i.header.command == h.command && i.data.len() == h.offset
            });
            if !repeated {
                self.incoming =
                    Some(Incoming { header: h, data: vec![0; h.offset], received: 0, complete_at: None });
            }
            0
        } else {
            h.offset
        };
        let Some(inc) = self.incoming.as_mut().filter(|i| i.header.command == h.command) else {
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
                self.log(Level::Warn, format!("message ended early, {received} of {total} bytes"));
                self.incoming = None;
            }
            return;
        }
        let end = offset + payload.len();
        if end > total {
            self.log(Level::Warn, format!("chunk past the end ({end} of {total})"));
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
                self.log(Level::Debug, format!("missing chunk, have {received}, got {offset}"));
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
            CMD_AUTH
                if self.auth_activity.is_some() => {
                    self.auth_activity = Some(now);
                    let step = self.auth.receive(p);
                    if step != Step::Wait {
                        // The answer proves that our message arrived, acknowledged or not.
                        self.outgoing = None;
                        self.end_marker = None;
                    }
                    self.auth_step(step, now);
                }
            _ => {}
        }
    }

    fn announced(&mut self, p: &[u8], now: u64) {
        let word = |i: usize| p.get(i..i + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]));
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
        match self.state {
            // Our request may still be in flight.
            State::Identifying { asked, attempts } if attempts > 0 && now < asked + 200 * MSEC => {}
            State::Identifying { attempts, .. } => self.ask_identity(attempts, now),
            // It missed that it is in use. Had it restarted, it would have associated again,
            // which creates a new link. The handshake must not be repeated here: over an
            // encrypted connection, that can leave the two sides with different keys.
            State::Ready => {
                self.log(Level::Info, "controller still waiting, repeating setup");
                self.power_on();
            }
            State::Dead => self.ask_identity(0, now),
        }
    }

    fn ask_identity(&mut self, attempts: u32, now: u64) {
        self.state = State::Identifying { asked: now, attempts: attempts + 1 };
        self.simple(CMD_IDENTIFY, OPT_INTERNAL, &[]);
    }

    fn identified(&mut self, p: &[u8], now: u64) {
        if !matches!(self.state, State::Identifying { .. }) {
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
        self.state = State::Ready;
        self.power_on();
        // Clears any rumble left over from a previous connection.
        self.rumble.timing = [0xff, 0, 0xeb];
        self.rumble.dirty = true;
        self.events.push(Event::Ready);
        self.start_auth(now);
        self.flush_rumble(now);
    }

    fn acknowledged(&mut self, p: &[u8], now: u64) {
        let (Some(o), &[_, command, _, lo, hi, ..]) = (&mut self.outgoing, p) else {
            return;
        };
        if command != o.command {
            return;
        }
        let received = usize::from(u16::from_le_bytes([lo, hi]));
        if received > o.data.len() {
            return;
        }
        // An acknowledgement that brings nothing new is a duplicate; the timer covers losses.
        if received <= o.acked {
            return;
        }
        o.acked = received;
        o.last_activity = now;
        o.attempts = 1;
        if received < o.data.len() {
            self.send_chunks();
            return;
        }
        if received <= MAX_PAYLOAD {
            self.outgoing = None;
            self.start_next_message(now);
            return;
        }
        // An empty chunk marks the end.
        let end = Header {
            command: o.command,
            options: OPT_INTERNAL | OPT_CHUNK,
            sequence: o.sequence,
            length: 0,
            offset: received,
        };
        self.outgoing = None;
        self.end_marker = Some((end, now + CHUNK_RETRY, 3));
        self.put(end, &[]);
        self.start_next_message(now);
    }

    // ---- handshake -------------------------------------------------------------------

    fn start_auth(&mut self, now: u64) {
        self.auth = Auth::new();
        self.auth_activity = Some(now);
        self.auth_attempts += 1;
        let step = self.auth.start();
        self.auth_step(step, now);
    }

    fn auth_step(&mut self, step: Step, now: u64) {
        match step {
            Step::Wait => {}
            Step::Send(p) => self.message(CMD_AUTH, p, now),
            Step::Done(key) => {
                self.auth_activity = None;
                self.log(Level::Info, "handshake complete");
                self.simple(CMD_AUTH, OPT_INTERNAL, &[1, 0]);
                self.complete_again = Some((now + SEC, 5));
                self.events.push(Event::SessionKey(key));
            }
            Step::Failed(why) => {
                self.log(Level::Warn, format!("handshake failed: {why}"));
                // Leave the retry to the timer so a confused controller gets a pause.
            }
        }
    }

    // ---- output ----------------------------------------------------------------------

    /// Apply a rumble request: which motors to change (bit 0 weak, 1 strong, 2 right trigger,
    /// 3 left trigger), levels in the order left trigger, right trigger, strong, weak, and
    /// duration, delay, repeat.
    pub fn rumble(&mut self, motors: u8, level: [u8; 4], timing: [u8; 3], now: u64) {
        for (i, bit) in [3, 2, 1, 0].into_iter().enumerate() {
            if motors & 1 << bit != 0 {
                self.rumble.level[i] = level[i].min(100);
            }
        }
        self.rumble.timing = timing;
        self.rumble.dirty = true;
        self.flush_rumble(now);
    }

    fn flush_rumble(&mut self, now: u64) {
        let r = &mut self.rumble;
        let repeat = r.repeat_stop_at.is_some_and(|t| now >= t);
        if self.state != State::Ready || !(r.dirty || repeat) {
            return;
        }
        if now < r.last_sent + RUMBLE_INTERVAL && r.last_sent != 0 {
            return;
        }
        let stop = r.level == [0; 4];
        // Say "stop" twice: a lost one would leave the motors running.
        r.repeat_stop_at = (stop && r.dirty).then_some(now + RUMBLE_STOP_REPEAT);
        r.dirty = false;
        r.last_sent = now;
        let (l, t) = (r.level, r.timing);
        self.simple(CMD_RUMBLE, 0, &[0, 0x0f, l[0], l[1], l[2], l[3], t[0], t[1], t[2]]);
    }

    /// The controller asked to switch to encryption, so it knows the handshake is complete.
    pub fn encryption_on(&mut self) {
        self.complete_again = None;
    }

    pub fn power_off(&mut self) {
        self.simple(CMD_POWER, OPT_INTERNAL, &[POWER_OFF]);
    }

    // ---- time ------------------------------------------------------------------------

    pub fn rumble_due(&self) -> Option<u64> {
        self.rumble.dirty.then_some(self.rumble.last_sent + RUMBLE_INTERVAL)
    }

    pub fn tick(&mut self, now: u64) {
        self.flush_rumble(now);

        if let State::Identifying { asked, attempts } = self.state
            && now >= asked + IDENTIFY_RETRY
        {
            if attempts < IDENTIFY_ATTEMPTS {
                self.log(Level::Debug, format!("asking for identity (attempt {})", attempts + 1));
                self.incoming = None;
                self.ask_identity(attempts, now);
            } else if self.vendor == 0x045e {
                // It is there and it is Microsoft's: the details are not essential.
                self.log(Level::Warn, "controller did not describe itself, assuming a gamepad");
                self.make_ready(now);
            } else {
                self.state = State::Dead;
                self.events.push(Event::Unresponsive);
            }
        }

        if self.incoming.as_ref().is_some_and(|i| i.complete_at.is_some_and(|t| now >= t)) {
            self.finish_incoming(now);
        }

        if let Some(o) = &mut self.outgoing
            && now >= o.last_activity + if o.data.len() <= MAX_PAYLOAD { SHORT_RETRY } else { CHUNK_RETRY }
        {
            o.last_activity = now;
            o.attempts += 1;
            let (attempts, acked) = (o.attempts, o.acked);
            if attempts > CHUNK_ATTEMPTS {
                self.log(Level::Warn, "gave up sending a message");
                self.outgoing = None;
                self.start_next_message(now);
            } else {
                self.log(Level::Debug, format!("resending from {acked} (attempt {attempts})"));
                self.send_chunks();
            }
        }

        if let Some((h, t, left)) = self.end_marker
            && now >= t
        {
            self.put(h, &[]);
            self.end_marker = (left > 1).then_some((h, now + CHUNK_RETRY, left - 1));
        }

        if let Some((t, left)) = self.complete_again
            && now >= t
        {
            self.simple(CMD_AUTH, OPT_INTERNAL, &[1, 0]);
            self.complete_again = (left > 1).then_some((now + SEC, left - 1));
        }

        if let Some(t) = self.auth_activity {
            // Back off: 3, 6, 6... seconds.
            if now >= t + (AUTH_STALL * u64::from(self.auth_attempts.max(1))).min(AUTH_STALL_MAX) {
                if self.auth_attempts < AUTH_ATTEMPTS {
                    self.log(Level::Warn, format!("handshake stalled, restarting (attempt {})", self.auth_attempts + 1));
                    self.outgoing = None;
                    self.queue.clear();
                    self.incoming = None;
                    self.start_auth(now);
                } else {
                    self.log(Level::Error, "handshake keeps failing, continuing without encryption");
                    self.auth_activity = None;
                }
            }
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
    let word = |i: usize| body.get(i..i + 2).map(|b| usize::from(u16::from_le_bytes([b[0], b[1]])));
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
