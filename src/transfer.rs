//! Messages too long for one packet, in both directions, and things worth saying twice.

use crate::packet::{Header, Part};
use crate::time::{MSEC, SEC};

/// Largest payload of a single packet.
const MAX_PAYLOAD: usize = 58;
/// Unacknowledged chunks in flight.
const CHUNK_BURST: usize = 5;
const CHUNK_RETRY: u64 = 300 * MSEC;
/// Short messages get more time: a controller busy with the handshake may answer late, and
/// it is not known whether it recognises a repeated message.
const SHORT_RETRY: u64 = SEC;
const ATTEMPTS: u32 = 8;
/// How long to wait for the end marker of a message that is otherwise complete.
const END_WAIT: u64 = 500 * MSEC;

/// Something to say a limited number of times, because nobody acknowledges it.
pub struct Repeat {
    at: u64,
    every: u64,
    left: u32,
}

impl Repeat {
    pub fn new(every: u64, times: u32, now: u64) -> Self {
        Self {
            at: now + every,
            every,
            left: times,
        }
    }

    /// Whether to say it now. Counts as said if so.
    pub fn due(&mut self, now: u64) -> bool {
        let due = self.left > 0 && now >= self.at;
        if due {
            self.left -= 1;
            self.at = now + self.every;
        }
        due
    }

    pub fn is_over(&self) -> bool {
        self.left == 0
    }
}

// ---- receiving -----------------------------------------------------------------------

pub struct Incoming {
    pub command: u8,
    sequence: u8,
    data: Vec<u8>,
    received: usize,
    complete_at: Option<u64>,
}

/// What became of a chunk.
pub enum Added {
    Stored,
    /// Something before it is missing.
    Gap,
    PastEnd,
}

impl Incoming {
    pub fn new(first: &Header, total: usize) -> Self {
        Self {
            command: first.command,
            sequence: first.sequence,
            data: vec![0; total],
            received: 0,
            complete_at: None,
        }
    }

    /// Whether this is the first chunk of the same message, sent again.
    pub fn is_repeated_by(&self, first: &Header, total: usize) -> bool {
        (self.command, self.sequence, self.data.len()) == (first.command, first.sequence, total)
    }

    pub fn add(&mut self, at: usize, payload: &[u8], now: u64) -> Added {
        let end = at + payload.len();
        if at > self.received && end <= self.data.len() {
            return Added::Gap;
        }
        let Some(place) = self.data.get_mut(at..end) else {
            return Added::PastEnd;
        };
        place.copy_from_slice(payload);
        self.received = self.received.max(end);
        if self.is_complete() {
            self.complete_at.get_or_insert(now + END_WAIT);
        }
        Added::Stored
    }

    pub fn is_complete(&self) -> bool {
        self.received == self.data.len()
    }

    /// Whether it is complete and its end marker seems to be lost.
    pub fn is_overdue(&self, now: u64) -> bool {
        self.complete_at.is_some_and(|t| now >= t)
    }

    /// Bytes that arrived without a gap, and bytes that are still missing.
    pub fn progress(&self) -> (usize, usize) {
        (self.received, self.data.len() - self.received)
    }

    pub fn into_data(self) -> Vec<u8> {
        self.data
    }
}

// ---- sending -------------------------------------------------------------------------

/// The one message that is on its way, if any.
pub enum Sending {
    Nothing,
    Message(Outgoing),
    /// Without the end marker of a long message, the controller never looks at the message.
    EndMarker {
        packet: Vec<u8>,
        repeat: Repeat,
    },
}

pub struct Outgoing {
    command: u8,
    sequence: u8,
    data: Vec<u8>,
    acked: usize,
    last_activity: u64,
    attempts: u32,
}

/// What to do when a timer runs out.
pub enum Retry {
    NotYet,
    Send(Vec<Vec<u8>>),
    GiveUp,
}

impl Sending {
    /// Start a message and return its first packets.
    pub fn start(command: u8, sequence: u8, data: Vec<u8>, now: u64) -> (Self, Vec<Vec<u8>>) {
        let message = Outgoing {
            command,
            sequence,
            data,
            acked: 0,
            last_activity: now,
            attempts: 1,
        };
        let packets = message.packets();
        (Self::Message(message), packets)
    }

    /// The controller has `received` bytes of a message. Returns what to send next.
    pub fn acknowledged(&mut self, command: u8, received: usize, now: u64) -> Vec<Vec<u8>> {
        let Self::Message(m) = self else {
            return Vec::new();
        };
        let total = m.data.len();
        // An acknowledgement that brings nothing new is a duplicate; the timer covers losses.
        if command != m.command || !(m.acked + 1..=total).contains(&received) {
            return Vec::new();
        }
        m.acked = received;
        m.last_activity = now;
        m.attempts = 1;
        if received < total {
            return m.packets();
        }
        if total <= MAX_PAYLOAD {
            *self = Self::Nothing;
            return Vec::new();
        }
        let packet = m.header(Part::More { at: total }).packet(&[]);
        *self = Self::EndMarker {
            packet: packet.clone(),
            repeat: Repeat::new(CHUNK_RETRY, 3, now),
        };
        vec![packet]
    }

    pub fn retry(&mut self, now: u64) -> Retry {
        match self {
            Self::Message(m) if now >= m.last_activity + m.patience() => {
                m.last_activity = now;
                m.attempts += 1;
                if m.attempts <= ATTEMPTS {
                    return Retry::Send(m.packets());
                }
                *self = Self::Nothing;
                Retry::GiveUp
            }
            Self::EndMarker { packet, repeat } => {
                if repeat.due(now) {
                    Retry::Send(vec![packet.clone()])
                } else {
                    Retry::NotYet
                }
            }
            Self::Message(_) | Self::Nothing => Retry::NotYet,
        }
    }
}

impl Outgoing {
    fn patience(&self) -> u64 {
        if self.data.len() <= MAX_PAYLOAD {
            SHORT_RETRY
        } else {
            CHUNK_RETRY
        }
    }

    fn header(&self, part: Part) -> Header {
        Header {
            part,
            ..Header::internal(self.command, self.sequence)
        }
    }

    /// What to send next, given what has been acknowledged.
    fn packets(&self) -> Vec<Vec<u8>> {
        let asking = |part| Header {
            wants_ack: true,
            ..self.header(part)
        };
        let total = self.data.len();
        if total <= MAX_PAYLOAD {
            return vec![asking(Part::Whole).packet(&self.data)];
        }
        if self.acked == 0 {
            // The first chunk announces the total length and must be acknowledged alone.
            return vec![asking(Part::First { total }).packet(&self.data[..MAX_PAYLOAD])];
        }
        let end = total.min(self.acked + CHUNK_BURST * MAX_PAYLOAD);
        (self.acked..end)
            .step_by(MAX_PAYLOAD)
            .map(|at| {
                let next = end.min(at + MAX_PAYLOAD);
                let part = Part::More { at };
                // Only the last one of a burst asks for an acknowledgement.
                let header = if next == end {
                    asking(part)
                } else {
                    self.header(part)
                };
                header.packet(&self.data[at..next])
            })
            .collect()
    }
}
