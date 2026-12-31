//! GIP, the protocol spoken by Xbox One controllers.
//!
//! `Link` is one controller's side of the conversation. It does no I/O: feed it packets and
//! the time, then collect what to send and what happened. That makes it testable and lets a
//! debug capture be replayed through the exact same code.

use crate::auth::{Auth, Step};
use crate::bytes::ReadLe;
use crate::ids::Key;
use crate::packet::{
    CMD_ACK, CMD_ANNOUNCE, CMD_AUTH, CMD_GUIDE, CMD_IDENTIFY, CMD_INPUT, CMD_LED, CMD_POWER,
    CMD_RUMBLE, CMD_STATUS, Header, Packets, Part,
};
use crate::pad::Levels;
use crate::recorder::{Logger, hex};
use crate::time::{MSEC, SEC};
use crate::transfer::{Added, Incoming, Repeat, Retry, Sending};

const POWER_ON: u8 = 0x00;
const POWER_OFF: u8 = 0x04;

const MAX_MESSAGE: usize = 0xffff;

const IDENTIFY_RETRY: u64 = SEC;
const IDENTIFY_ATTEMPTS: u32 = 5;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The controller introduced itself and can be used.
    Ready,
    Input([u8; 14]),
    Guide(bool),
    /// Raw status byte: bits 0-1 level, bits 2-3 battery type.
    Battery(u8),
    SessionKey(Key),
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
    /// then, "handshake complete" is repeated a few times.
    Confirming(Repeat),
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

/// What we last told the motors.
struct Motors {
    level: Levels,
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

impl Life {
    fn heard(&mut self, now: u64) {
        self.heard = now;
        self.spoke = true;
        self.unanswered = 0;
    }
}

pub struct Link {
    log: Logger,
    phase: Phase,
    life: Life,
    sequence: u8,
    led: u8,
    incoming: Option<Incoming>,
    send: Vec<Vec<u8>>,
    events: Vec<Event>,
    /// `None` until the first command, which clears what an earlier connection left running.
    motors: Option<Motors>,
    accessory_seen: bool,
    vendor: u16,
}

impl Link {
    pub fn new(log: Logger, led: u8, now: u64) -> Self {
        Self {
            log,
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

    pub fn take_packets(&mut self) -> Vec<Vec<u8>> {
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

    fn send(&mut self, header: Header, payload: &[u8]) {
        let sequence = self.next_sequence();
        self.send
            .push(Header { sequence, ..header }.packet(payload));
    }

    fn send_internal(&mut self, command: u8, payload: &[u8]) {
        self.send(Header::internal(command, 0), payload);
    }

    fn acknowledge(&mut self, h: &Header, received: usize, remaining: usize) {
        let answer = Header {
            accessory: h.accessory,
            ..Header::internal(CMD_ACK, h.sequence)
        };
        let [r0, r1] = (received as u16).to_le_bytes();
        let [m0, m1] = (remaining as u16).to_le_bytes();
        // The third byte repeats the options of the answer itself.
        let options = answer.options();
        let payload = [0, h.command, options, r0, r1, 0, 0, m0, m1];
        self.send.push(answer.packet(&payload));
    }

    // ---- receiving -------------------------------------------------------------------

    /// Process one frame, which may hold several packets.
    pub fn receive(&mut self, frame: &[u8], now: u64) {
        self.life.heard(now);
        for packet in Packets(frame) {
            match packet {
                Ok((h, payload)) => self.packet(&h, payload, now),
                Err(rest) => self
                    .log
                    .warn(format_args!("dropped malformed packet {}", hex(rest))),
            }
        }
    }

    fn packet(&mut self, h: &Header, payload: &[u8], now: u64) {
        if h.accessory != 0 {
            // Headset or chatpad. Unsupported: be polite and otherwise ignore it.
            if !std::mem::replace(&mut self.accessory_seen, true) {
                self.log
                    .info("accessory attached to controller (not supported)");
            }
            if h.wants_ack && h.part == Part::Whole {
                self.acknowledge(h, payload.len(), 0);
            }
            return;
        }
        match h.part {
            Part::Whole => {
                if h.wants_ack {
                    self.acknowledge(h, payload.len(), 0);
                }
                self.dispatch(h.command, payload, now);
            }
            Part::First { total } if total > MAX_MESSAGE || total < payload.len() => {
                self.log
                    .warn(format_args!("dropped message with bad length {total}"));
            }
            Part::First { total } => {
                if !(self.incoming.as_ref()).is_some_and(|i| i.is_repeated_by(h, total)) {
                    self.incoming = Some(Incoming::new(h, total));
                }
                self.chunk(h, 0, payload, now);
            }
            Part::More { at } => self.chunk(h, at, payload, now),
        }
    }

    fn chunk(&mut self, h: &Header, at: usize, payload: &[u8], now: u64) {
        let Some(message) = (self.incoming.as_mut()).filter(|i| i.command == h.command) else {
            // Controllers repeat the end marker, and may repeat chunks of a finished message
            // when our acknowledgement got lost.
            if !payload.is_empty() && h.wants_ack {
                self.acknowledge(h, at + payload.len(), 0);
            }
            return;
        };
        if payload.is_empty() {
            // The end marker.
            let (received, missing) = message.progress();
            if missing > 0 {
                self.log.warn(format_args!(
                    "message ended early, {received} bytes, {missing} missing"
                ));
                self.incoming = None;
            }
            self.finish_incoming(now);
            return;
        }
        let added = message.add(at, payload, now);
        let (received, missing) = message.progress();
        match added {
            Added::PastEnd => {
                self.log.warn(format_args!("chunk past the end, at {at}"));
                return;
            }
            Added::Stored if !h.wants_ack && missing > 0 => return,
            Added::Stored => {}
            Added::Gap => self
                .log
                .debug(format_args!("missing chunk, have {received}, got {at}")),
        }
        // Reporting only what arrived in order makes the controller resend the rest.
        self.acknowledge(h, received, missing);
    }

    fn finish_incoming(&mut self, now: u64) {
        if let Some(message) = self.incoming.take() {
            self.dispatch(message.command, &message.into_data(), now);
        }
    }

    fn dispatch(&mut self, command: u8, p: &[u8], now: u64) {
        match command {
            CMD_INPUT => match p.first_chunk() {
                Some(input) => self.events.push(Event::Input(*input)),
                None => self.log.warn("short input packet"),
            },
            CMD_GUIDE => {
                if let [down, 0x5b, ..] = p {
                    self.events.push(Event::Guide(down & 1 != 0));
                }
            }
            CMD_STATUS => match p.first() {
                Some(s) if s & 0x80 == 0 => {
                    self.log.info("controller is turning off");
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
        let word = |at| p.u16_at(at).unwrap_or(0);
        self.vendor = word(8);
        self.log.info(format_args!(
            "controller {:04x}:{:04x}, firmware {}.{}.{}",
            self.vendor,
            word(10),
            word(12),
            word(14),
            word(16)
        ));
        match self.phase {
            // Our request may still be in flight.
            Phase::Greeting { asked, attempts } if attempts > 0 && now < asked + 200 * MSEC => {}
            Phase::Greeting { attempts, .. } => self.ask_identity(attempts, now),
            // It missed that it is in use. Had it restarted, it would have associated again,
            // which creates a new link. The handshake must not be repeated here: over an
            // encrypted connection, that can leave the two sides with different keys.
            _ => {
                self.log.info("controller still waiting, repeating setup");
                self.power_on();
            }
        }
    }

    fn ask_identity(&mut self, attempts: u32, now: u64) {
        self.phase = Phase::Greeting {
            asked: now,
            attempts: attempts + 1,
        };
        self.send_internal(CMD_IDENTIFY, &[]);
    }

    fn identified(&mut self, p: &[u8], now: u64) {
        if self.is_ready() {
            return;
        }
        let classes = device_classes(p);
        self.log.info(format_args!("identified as {classes:?}"));
        if !classes.iter().any(|c| c == "Windows.Xbox.Input.Gamepad") {
            self.log.warn("not a known gamepad type, trying anyway");
        }
        self.make_ready(now);
    }

    fn power_on(&mut self) {
        self.send_internal(CMD_POWER, &[POWER_ON]);
        self.send_internal(CMD_LED, &[0, 0x01, self.led]);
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
        } else if let Phase::Handshake(h) = &mut self.phase {
            let received = usize::from(u16::from_le_bytes([lo, hi]));
            self.send
                .extend(h.sending.acknowledged(command, received, now));
        }
    }

    // ---- handshake -------------------------------------------------------------------

    fn start_auth(&mut self, attempt: u32, now: u64) {
        let (auth, step) = Auth::start();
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
            Step::Send(p) => {
                let sequence = self.next_sequence();
                if let Phase::Handshake(h) = &mut self.phase {
                    let (sending, packets) = Sending::start(CMD_AUTH, sequence, p, now);
                    h.sending = sending;
                    self.send.extend(packets);
                }
            }
            Step::Done(key) => {
                self.log.info("handshake complete");
                self.phase = Phase::Confirming(Repeat::new(SEC, 5, now));
                self.send_internal(CMD_AUTH, &[1, 0]);
                self.events.push(Event::SessionKey(key));
            }
            Step::Failed(why) => {
                self.log.warn(format_args!("handshake failed: {why}"));
                // Leave the retry to the timer so a confused controller gets a pause.
            }
        }
    }

    /// The controller wants to switch to encryption. Returns whether we can: without a key
    /// from a finished handshake, the request is a leftover or a mistake.
    pub fn encryption_requested(&mut self, now: u64) -> bool {
        match self.phase {
            Phase::Encrypted => true,
            Phase::Confirming(_) => {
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
    pub fn drive_motors(&mut self, level: Levels, until: u64, now: u64) {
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
        let command = Header {
            internal: false,
            ..Header::internal(CMD_RUMBLE, 0)
        };
        self.send(command, &[0, 0x0f, lt, rt, strong, weak, duration, 0, 0]);
    }

    /// When `drive_motors` has something to send if the motors should do `level`.
    pub fn motors_due(&self, level: Levels) -> u64 {
        match &self.motors {
            None => 0,
            Some(m) if m.level != level => m.at + RUMBLE_INTERVAL,
            Some(m) => m.again.unwrap_or(u64::MAX),
        }
    }

    pub fn power_off(&mut self) {
        self.send_internal(CMD_POWER, &[POWER_OFF]);
    }

    /// Something suggests that the controller is gone: ask it right away.
    pub fn suspect(&mut self, now: u64) {
        self.life.next_ping = now;
    }

    // ---- time ------------------------------------------------------------------------

    /// `suspected`: whether we need to know if the controller is still there.
    pub fn tick(&mut self, suspected: bool, now: u64) {
        if (self.incoming.as_ref()).is_some_and(|i| i.is_overdue(now)) {
            self.finish_incoming(now);
        }
        match &mut self.phase {
            &mut Phase::Greeting { asked, attempts } => self.tick_greeting(asked, attempts, now),
            Phase::Handshake(_) => self.tick_handshake(now),
            Phase::Confirming(repeat) => {
                if repeat.due(now) {
                    self.send_internal(CMD_AUTH, &[1, 0]);
                }
            }
            Phase::Encrypted | Phase::Plain => {}
        }
        self.check_life(suspected, now);
    }

    fn tick_greeting(&mut self, asked: u64, attempts: u32, now: u64) {
        if now < asked + IDENTIFY_RETRY {
            return;
        }
        if attempts < IDENTIFY_ATTEMPTS {
            self.log.debug(format_args!(
                "asking for identity (attempt {})",
                attempts + 1
            ));
            self.incoming = None;
            self.ask_identity(attempts, now);
        } else if self.vendor == 0x045e {
            // It is there and it is Microsoft's: the details are not essential.
            self.log
                .warn("controller did not describe itself, assuming a gamepad");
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
                self.log.warn(format_args!(
                    "handshake stalled, restarting (attempt {})",
                    attempt + 1
                ));
                self.incoming = None;
                self.start_auth(attempt + 1, now);
            } else {
                self.log
                    .error("handshake keeps failing, continuing without encryption");
                self.phase = Phase::Plain;
            }
            return;
        }
        match h.sending.retry(now) {
            Retry::NotYet => {}
            Retry::Send(packets) => {
                self.log.debug("resending part of the handshake");
                self.send.extend(packets);
            }
            Retry::GiveUp => self.log.warn("gave up sending a message"),
        }
    }

    fn check_life(&mut self, suspected: bool, now: u64) {
        let quiet = now.saturating_sub(self.life.heard);
        let settled = match &self.phase {
            Phase::Greeting { .. } => return,
            Phase::Handshake(_) => {
                if quiet >= HANDSHAKE_SILENCE {
                    self.events.push(Event::Silent);
                }
                false
            }
            Phase::Confirming(repeat) => repeat.is_over(),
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
            let ping = Header {
                wants_ack: true,
                ..Header::internal(CMD_LED, 0)
            };
            self.send(ping, &[0, 0x01, self.led]);
        }
    }
}

/// Class names from an identify response. Whatever cannot be read is left out.
fn device_classes(p: &[u8]) -> Vec<String> {
    // Offsets are relative to byte 16; the class list offset is the sixth of them.
    let body = p.get(16..).unwrap_or_default();
    let list = match body.u16_at(10) {
        Some(at) if at != 0 => body.get(usize::from(at)..).unwrap_or_default(),
        _ => return Vec::new(),
    };
    let Some((&count, mut rest)) = list.split_first() else {
        return Vec::new();
    };
    let next = std::iter::from_fn(|| {
        let length = usize::from(rest.u16_at(0)?);
        let (name, more) = rest.get(2..)?.split_at_checked(length)?;
        rest = more;
        Some(String::from_utf8_lossy(name).into_owned())
    });
    next.take(count.into()).collect()
}
