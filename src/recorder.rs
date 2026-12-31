//! Flight recorder.
//!
//! Everything the driver sees and decides ends up here. The last few minutes are kept in
//! memory at all times, so a glitch can be reported after it happened. In debug mode every
//! line also goes straight to a file.

use crate::time::SEC;
use std::collections::VecDeque;
use std::fmt::{self, Display, Write as _};
use std::fs::File;
use std::io::Write as _;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// Gamepad input and rumble arrive hundreds of times per second. They get their own ring so
/// they cannot push out the rare events that explain a failure.
const NOISY_RING_BYTES: usize = 6 << 20;
const EVENT_RING_BYTES: usize = 6 << 20;
/// In debug mode, stop writing noisy lines (but keep the rest) past this size.
const FILE_NOISY_LIMIT: u64 = 64 << 20;
const FILE_HARD_LIMIT: u64 = 256 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    fn letter(self) -> char {
        match self {
            Level::Debug => 'D',
            Level::Info => 'I',
            Level::Warn => 'W',
            Level::Error => 'E',
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    In,
    Out,
}

#[derive(Default)]
struct Ring {
    lines: VecDeque<(u64, String)>,
    bytes: usize,
}

impl Ring {
    fn push(&mut self, seq: u64, line: String, limit: usize) {
        self.bytes += line.len();
        self.lines.push_back((seq, line));
        while self.bytes > limit {
            match self.lines.pop_front() {
                Some((_, l)) => self.bytes -= l.len(),
                None => break,
            }
        }
    }
}

struct Inner {
    seq: u64,
    events: Ring,
    noisy: Ring,
    file: Option<File>,
    file_bytes: u64,
    problems: VecDeque<String>,
    print_from: Option<Level>,
    capture: Option<Vec<String>>,
}

#[derive(Clone)]
pub struct Recorder {
    start: Instant,
    inner: Arc<Mutex<Inner>>,
}

/// Writes messages for one part of the driver, or for one named thing in it.
#[derive(Clone)]
pub struct Logger {
    rec: Recorder,
    area: &'static str,
    name: Option<String>,
}

impl Logger {
    /// Start every message with this name.
    pub fn named(self, name: impl Display) -> Self {
        Self {
            name: Some(name.to_string()),
            ..self
        }
    }

    fn log(&self, level: Level, msg: impl Display) {
        match &self.name {
            Some(name) => self
                .rec
                .log(level, self.area, format_args!("{name}: {msg}")),
            None => self.rec.log(level, self.area, msg),
        }
    }

    pub fn debug(&self, msg: impl Display) {
        self.log(Level::Debug, msg);
    }
    pub fn info(&self, msg: impl Display) {
        self.log(Level::Info, msg);
    }
    pub fn warn(&self, msg: impl Display) {
        self.log(Level::Warn, msg);
    }
    pub fn error(&self, msg: impl Display) {
        self.log(Level::Error, msg);
    }
}

impl Recorder {
    /// `print_from`: also print messages of at least this level to stderr (the journal).
    pub fn new(print_from: Option<Level>) -> Self {
        Self {
            start: Instant::now(),
            inner: Arc::new(Mutex::new(Inner {
                seq: 0,
                events: Ring::default(),
                noisy: Ring::default(),
                file: None,
                file_bytes: 0,
                problems: VecDeque::new(),
                print_from,
                capture: None,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic elsewhere must not take the recorder down with it.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn write_to(&self, file: File) {
        self.lock().file = Some(file);
    }

    /// Microseconds since the driver started.
    pub fn now(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    /// Messages from one part of the driver.
    pub fn logger(&self, area: &'static str) -> Logger {
        Logger {
            rec: self.clone(),
            area,
            name: None,
        }
    }

    pub fn log(&self, level: Level, area: &str, msg: impl Display) {
        let t = Stamp(self.now());
        let mut inner = self.lock();
        if inner.print_from.is_some_and(|min| level >= min) {
            eprintln!("{area}: {msg}");
        }
        if let Some(c) = &mut inner.capture {
            c.push(format!("{} {area}: {msg}", level.letter()));
        }
        let line = format!("{t} {} {area:<7} {msg}", level.letter());
        if level >= Level::Warn {
            inner.problems.push_back(line.clone());
            if inner.problems.len() > 200 {
                inner.problems.pop_front();
            }
        }
        inner.add(line, false);
    }

    /// Record traffic. `what` names the pipe: `w` WLAN in, `c` command in, `b` bulk out.
    pub fn packet(&self, dir: Dir, what: char, data: &[u8], note: impl Display, noisy: bool) {
        let direction = if dir == Dir::In { '<' } else { '>' };
        // Room for a typical note, so that this rarely has to grow.
        let mut line = String::with_capacity(80 + data.len() * 2);
        let _ = write!(line, "{} {direction}{what} ", Stamp(self.now()));
        push_hex(&mut line, data);
        let _ = write!(line, " # {note}");
        self.lock().add(line, noisy);
    }

    /// Record something high-volume that is not a packet.
    pub fn trace(&self, msg: &str) {
        let line = format!("{} . {msg}", Stamp(self.now()));
        self.lock().add(line, false);
    }

    pub fn problems(&self) -> Vec<String> {
        self.lock().problems.iter().cloned().collect()
    }

    /// Everything still in memory, oldest first.
    pub fn dump(&self) -> String {
        let inner = self.lock();
        let mut out = String::with_capacity(inner.events.bytes + inner.noisy.bytes + 1024);
        let (mut a, mut b) = (
            inner.events.lines.iter().peekable(),
            inner.noisy.lines.iter().peekable(),
        );
        loop {
            let next = match (a.peek(), b.peek()) {
                (Some(x), Some(y)) if x.0 < y.0 => a.next(),
                (_, Some(_)) => b.next(),
                (Some(_), None) => a.next(),
                (None, None) => break,
            };
            if let Some((_, line)) = next {
                out.push_str(line);
                out.push('\n');
            }
        }
        out
    }

    /// Collect messages for a caller (tests, replay) from now on.
    pub fn start_capture(&self) {
        self.lock().capture = Some(Vec::new());
    }

    /// The messages collected since the last call.
    pub fn take_captured(&self) -> Vec<String> {
        self.lock()
            .capture
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }
}

impl Inner {
    fn add(&mut self, line: String, noisy: bool) {
        self.seq += 1;
        if let Some(f) = &mut self.file {
            let limit = if noisy {
                FILE_NOISY_LIMIT
            } else {
                FILE_HARD_LIMIT
            };
            if self.file_bytes < limit {
                self.file_bytes += line.len() as u64 + 1;
                let _ = writeln!(f, "{line}");
            }
        }
        let seq = self.seq;
        if noisy {
            self.noisy.push(seq, line, NOISY_RING_BYTES);
        } else {
            self.events.push(seq, line, EVENT_RING_BYTES);
        }
    }
}

/// A time in seconds.
pub struct Stamp(pub u64);

impl Display for Stamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:06}", self.0 / SEC, self.0 % SEC)
    }
}

fn push_hex(out: &mut String, data: &[u8]) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    out.extend(
        data.iter()
            .flat_map(|b| [b >> 4, b & 15])
            .map(|digit| char::from(DIGITS[usize::from(digit)])),
    );
}

pub fn hex(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 2);
    push_hex(&mut s, data);
    s
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.is_ascii() || !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}
