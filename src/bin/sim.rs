//! Plugs the simulated dongle into this machine's kernel through USB/IP (`vhci-hcd`).
//!
//! Usage: `rusted-xone-sim FILE` writes the firmware file it accepts.
//! `rusted-xone-sim < commands` runs it. Needs root and the vhci-hcd module. Commands:
//!   on N | vanish N | press N HEX14 | guide N 0|1 | stream N MICROSECONDS
//!   button | lost SLOT | crash | hang | broken 0|1 | replug | unplug | plug | faults DROP DUP CORRUPT TRUNCATE
//!   state | latency N COUNT HIDRAW | sleep MS | quit
//! Controller 0 is known and uses the old handshake, 1 is known and uses the new one, 2 is
//! new to the dongle.

use rusted_xone::ids::Mac;
use rusted_xone::recorder::{hex, unhex};
use rusted_xone::sim::{Controller, Dongle, Faults};
use std::collections::VecDeque;
use std::io::{BufRead, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const VHCI: &str = "/sys/devices/platform/vhci_hcd.0";

const DEVICE: [u8; 18] = [
    18, 1, 0, 2, 0xff, 0xff, 0xff, 64, 0x5e, 0x04, 0xfe, 0x02, 0, 1, 0, 0, 0, 1,
];
#[rustfmt::skip]
const CONFIG: [u8; 39] = [
    9, 2, 39, 0, 1, 1, 0, 0x80, 250,
    9, 4, 0, 0, 3, 0xff, 0xff, 0xff, 0,
    7, 5, 0x04, 2, 0, 2, 0,
    7, 5, 0x84, 2, 0, 2, 0,
    7, 5, 0x85, 2, 0, 2, 0,
];

struct Submit {
    seq: u32,
    ep: u32,
    len: usize,
}

struct Plug {
    sock: UnixStream,
    inbox: Vec<u8>,
    waiting: Vec<Submit>,
}

fn be(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

fn header(command: u32, seq: u32, status: i32, actual: usize) -> Vec<u8> {
    let mut h = Vec::with_capacity(48);
    for v in [command, seq, 0, 0, 0, status as u32, actual as u32] {
        h.extend(v.to_be_bytes());
    }
    h.resize(48, 0);
    h
}

impl Plug {
    fn new() -> std::io::Result<Self> {
        let (ours, kernels) = UnixStream::pair()?;
        // Port, socket, device id, speed (3 = high).
        std::fs::write(
            format!("{VHCI}/attach"),
            format!("0 {} 65537 3", kernels.as_raw_fd()),
        )?;
        ours.set_nonblocking(true)?;
        Ok(Self {
            sock: ours,
            inbox: Vec::new(),
            waiting: Vec::new(),
        })
    }

    fn send(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            match self.sock.write(data) {
                Ok(n) => data = &data[n..],
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::yield_now(),
                Err(_) => return,
            }
        }
    }

    fn serve(&mut self, d: &mut Dongle) {
        let mut buf = [0; 65536];
        while let Ok(n) = self.sock.read(&mut buf) {
            if n == 0 {
                break;
            }
            self.inbox.extend(&buf[..n]);
        }
        while self.inbox.len() >= 48 {
            let h = self.inbox[..48].to_vec();
            let (cmd, seq, is_in, ep) = (be(&h, 0), be(&h, 4), be(&h, 12) == 1, be(&h, 16));
            if cmd == 2 {
                self.inbox.drain(..48);
                let target = be(&h, 20);
                let before = self.waiting.len();
                self.waiting.retain(|w| w.seq != target);
                let status = if self.waiting.len() < before { -104 } else { 0 };
                self.send(&header(4, seq, status, 0));
                continue;
            }
            let len = be(&h, 24) as usize;
            let total = 48 + if is_in { 0 } else { len };
            if self.inbox.len() < total {
                break;
            }
            let data: Vec<u8> = self.inbox.drain(..total).skip(48).collect();
            if ep == 0 {
                let reply = control(d, &h[40..48], &data);
                match reply {
                    Some(mut r) => {
                        r.truncate(len);
                        let n = if is_in { r.len() } else { len };
                        let mut m = header(3, seq, 0, n);
                        if is_in {
                            m.extend(r);
                        }
                        self.send(&m);
                    }
                    None => self.send(&header(3, seq, -32, 0)),
                }
            } else if is_in {
                self.waiting.push(Submit { seq, ep, len });
            } else {
                d.bulk_out(&data);
                self.send(&header(3, seq, 0, len));
            }
        }
    }

    fn deliver(&mut self, queue: &mut VecDeque<(u8, Vec<u8>)>) {
        let mut later = VecDeque::new();
        while let Some((ep, data)) = queue.pop_front() {
            let found = self
                .waiting
                .iter()
                .position(|w| w.ep == u32::from(ep & 0x7f) && w.len >= data.len());
            match found {
                Some(i) => {
                    let w = self.waiting.remove(i);
                    let mut m = header(3, w.seq, 0, data.len());
                    m.extend(data);
                    self.send(&m);
                }
                None => later.push_back((ep, data)),
            }
        }
        *queue = later;
        queue.truncate(1000);
    }
}

fn control(d: &mut Dongle, s: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    let value = u16::from_le_bytes([s[2], s[3]]);
    let index = u16::from_le_bytes([s[4], s[5]]);
    match (s[0], s[1]) {
        (0x80, 6) => match s[3] {
            1 => Some(DEVICE.to_vec()),
            2 => Some(CONFIG.to_vec()),
            _ => None,
        },
        (0x80..=0x82, 0) => Some(vec![0, 0]),
        (0x00..=0x02, _) => Some(vec![]),
        (0xc0, r) => d.control_in(r, value, index),
        (0x40, r) => {
            d.control_out(r, value, index, data);
            Some(vec![])
        }
        _ => None,
    }
}

fn main() {
    if let Some(path) = std::env::args().nth(1) {
        std::fs::write(path, rusted_xone::sim::firmware_image()).expect("cannot write firmware");
        return;
    }
    let known = |i, v| Controller::new(Mac([0x7e, 0xed, 0x80, 0, 0, i]), v, true);
    let mut d = Dongle::new(
        vec![
            known(1, 1),
            known(2, 2),
            Controller::new(Mac([0x7e, 0xed, 0x80, 0, 0, 3]), 2, false),
        ],
        7,
    );
    rusted_xone::sim::rsa_key();
    let start = Instant::now();
    let (tx, commands) = channel();
    std::thread::spawn(move || {
        for l in std::io::stdin().lock().lines().map_while(Result::ok) {
            if tx.send(l).is_err() {
                return;
            }
        }
    });
    let mut plug = Some(Plug::new().expect("cannot attach to vhci_hcd"));
    let mut queue = VecDeque::new();
    let mut resume_at = Instant::now();
    let mut replug_at: Option<Instant> = None;
    let mut latency: Option<Latency> = None;
    loop {
        d.advance(start.elapsed().as_micros() as u64);
        while let Some(m) = d.take() {
            queue.push_back(m);
        }
        if let Some(p) = &mut plug {
            p.serve(&mut d);
            p.deliver(&mut queue);
        }
        // Firmware started: leave the bus and come back.
        if d.gone && plug.is_some() {
            println!("sim: re-enumerating");
            detach(&mut plug, &mut queue);
            replug_at = Some(Instant::now() + Duration::from_millis(700));
        }
        if replug_at.is_some_and(|t| Instant::now() >= t) {
            replug_at = None;
            d.replug(false);
            plug = Some(Plug::new().expect("cannot attach again"));
        }
        if let Some(l) = &mut latency
            && l.step(&mut d)
        {
            latency = None;
        }
        if latency.is_none()
            && Instant::now() >= resume_at
            && let Ok(line) = commands.try_recv()
        {
            let w: Vec<&str> = line.split_whitespace().collect();
            let n = w.get(1).and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
            match w[..] {
                ["on", _] => d.controllers[n].turn_on(),
                ["vanish", _] => d.controllers[n].vanish(),
                ["press", _, h] => d.controllers[n].input = unhex(h).unwrap().try_into().unwrap(),
                ["guide", _, g] => d.controllers[n].guide = g == "1",
                ["stream", _, us] => d.controllers[n].input_interval = us.parse().unwrap(),
                ["button"] => d.press_button(),
                ["lost", _] => d.report_lost(n as u8),
                ["crash"] => d.report_crash(),
                ["hang"] => {
                    d.hung = true;
                    d.control_out(0x06, 0, 0x1004, &[0; 4]);
                }
                ["broken", _] => {
                    d.broken = n == 1;
                    d.hung |= d.broken;
                }
                ["unplug" | "replug"] => {
                    detach(&mut plug, &mut queue);
                    if w[0] == "replug" {
                        d.replug(true);
                        std::thread::sleep(Duration::from_millis(500));
                        plug = Some(Plug::new().unwrap());
                    }
                }
                ["plug"] => {
                    d.replug(true);
                    plug = Some(Plug::new().unwrap());
                }
                ["faults", a, b, c, e] => {
                    let p = |s: &str| s.parse().unwrap();
                    d.faults = Faults {
                        drop: p(a),
                        duplicate: p(b),
                        corrupt: p(c),
                        truncate: p(e),
                    };
                }
                ["sleep", _] => resume_at = Instant::now() + Duration::from_millis(n as u64),
                ["latency", _, count, path] => {
                    latency = Some(Latency::new(n, count.parse().unwrap(), path))
                }
                ["quit"] => break,
                ["state"] => {
                    println!(
                        "sim: channel {} light {:?} uploads {} restarts {} wake {} violations {:?}",
                        d.channel, d.led, d.uploads, d.restarts, d.wake_armed, d.violations
                    );
                    for (i, c) in d.controllers.iter().enumerate() {
                        let r = c.rumbles.last().map(|r| hex(r)).unwrap_or_default();
                        println!(
                            "sim: controller {i} {:?} encrypted {} handshakes {} rumbles {} last {r}",
                            c.phase,
                            c.encrypted,
                            c.handshakes,
                            c.rumbles.len()
                        );
                    }
                }
                [] => {}
                _ => println!("sim: unknown command {line}"),
            }
        }
        std::thread::sleep(Duration::from_micros(if latency.is_some() {
            50
        } else {
            500
        }));
    }
    detach(&mut plug, &mut queue);
}

fn detach(plug: &mut Option<Plug>, queue: &mut VecDeque<(u8, Vec<u8>)>) {
    if plug.take().is_some() {
        let _ = std::fs::write(format!("{VHCI}/detach"), "0");
        std::thread::sleep(Duration::from_millis(200));
    }
    queue.clear();
}

/// Measures the time from a controller sending a packet to the report leaving the kernel.
struct Latency {
    controller: usize,
    left: usize,
    seen: Receiver<Instant>,
    sent: Option<Instant>,
    times: Vec<Duration>,
}

impl Latency {
    fn new(controller: usize, count: usize, path: &str) -> Self {
        let (tx, seen) = channel();
        let mut f = std::fs::File::open(path).expect("cannot open hidraw device");
        std::thread::spawn(move || {
            let mut b = [0; 64];
            while f.read(&mut b).is_ok_and(|n| n > 0) {
                if b[0] == 1 && tx.send(Instant::now()).is_err() {
                    return;
                }
            }
        });
        Self {
            controller,
            left: count,
            seen,
            sent: None,
            times: Vec::new(),
        }
    }

    fn step(&mut self, d: &mut Dongle) -> bool {
        match self.sent {
            Some(t) => {
                if let Ok(seen) = self.seen.try_recv() {
                    self.times.push(seen.saturating_duration_since(t));
                    self.sent = None;
                    self.left -= 1;
                } else if t.elapsed() > Duration::from_secs(2) {
                    println!("sim: latency measurement lost a packet");
                    return true;
                }
            }
            None if self.left == 0 => {
                self.times.sort();
                let at = |p: usize| self.times[(self.times.len() - 1) * p / 100].as_micros();
                println!(
                    "sim: latency us median {} p95 {} max {}",
                    at(50),
                    at(95),
                    at(100)
                );
                return true;
            }
            None => {
                d.controllers[self.controller].input[0] ^= 0x10;
                self.sent = Some(Instant::now());
            }
        }
        false
    }
}
