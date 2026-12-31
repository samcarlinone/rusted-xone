//! The handshake that proves a controller is genuine and yields the radio encryption key.
//!
//! It resembles TLS 1.2. Older controllers use RSA (v1), newer ones ECDH on P-256 (v2). We
//! start with v1 and switch when the controller answers with v2.

use crate::ids::Key;
use getrandom::SysRng;
use getrandom::rand_core::UnwrapErr;
use hmac::{Hmac, KeyInit, Mac};
use p256::ecdh::EphemeralSecret;
use p256::elliptic_curve::Generate;
use rsa::pkcs1::DecodeRsaPublicKey;
use rsa::{Pkcs1v15Encrypt, PublicKey};
use sha2::{Digest, Sha256};

const TRAILER: usize = 8;

pub const HOST_HELLO: u8 = 0x01;
pub const CLIENT_HELLO: u8 = 0x02;
pub const CLIENT_CERT: u8 = 0x03;
pub const HOST_SECRET: u8 = 0x05;
pub const HOST_FINISH: u8 = 0x07;
pub const CLIENT_FINISH: u8 = 0x08;
pub const HOST_HELLO2: u8 = 0x21;
pub const CLIENT_HELLO2: u8 = 0x22;
pub const CLIENT_CERT2: u8 = 0x23;
pub const CLIENT_PUBKEY2: u8 = 0x24;
pub const HOST_PUBKEY2: u8 = 0x25;
pub const HOST_FINISH2: u8 = 0x26;
pub const CLIENT_FINISH2: u8 = 0x27;

const KEY_LABEL: &str = "EXPORTER DAWN data channel session key for controller";

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Wait,
    Send(Vec<u8>),
    Done(Key),
    Failed(String),
}

/// Anything but the expected answer is a duplicate or a leftover, and is ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    Nothing,
    Acknowledgement,
    Message(u8),
}

pub struct Auth {
    transcript: Sha256,
    last_sent: u8,
    expecting: Expect,
    random_host: [u8; 32],
    random_client: [u8; 32],
    master: [u8; 48],
}

/// The TLS 1.2 pseudo-random function with HMAC-SHA256.
pub fn prf(key: &[u8], label: &str, seed: &[u8], out: &mut [u8]) {
    let mac = |parts: &[&[u8]]| -> [u8; 32] {
        // HMAC accepts keys of any length, so this cannot fail.
        let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
        for p in parts {
            m.update(p);
        }
        m.finalize().into_bytes().into()
    };
    let mut a = mac(&[label.as_bytes(), seed]);
    for chunk in out.chunks_mut(32) {
        chunk.copy_from_slice(&mac(&[&a, label.as_bytes(), seed])[..chunk.len()]);
        a = mac(&[&a]);
    }
}

fn random32() -> Result<[u8; 32], String> {
    let mut b = [0; 32];
    getrandom::fill(&mut b).map_err(|e| format!("no random numbers: {e}"))?;
    Ok(b)
}

impl Auth {
    /// Begin a handshake with a message to send.
    pub fn start() -> (Self, Step) {
        let mut auth = Self {
            transcript: Sha256::new(),
            last_sent: 0,
            expecting: Expect::Nothing,
            random_host: [0; 32],
            random_client: [0; 32],
            master: [0; 48],
        };
        let step = auth.hello(HOST_HELLO);
        (auth, step)
    }

    fn hello(&mut self, command: u8) -> Step {
        self.random_host = match random32() {
            Ok(r) => r,
            Err(e) => return Step::Failed(e),
        };
        let mut body = self.random_host.to_vec();
        body.resize(if command == HOST_HELLO { 40 } else { 36 }, 0);
        self.send(command, &body)
    }

    fn send(&mut self, command: u8, body: &[u8]) -> Step {
        let mut data = vec![command, if command >= HOST_HELLO2 { 2 } else { 1 }];
        data.extend((body.len() as u16).to_be_bytes());
        data.extend(body);
        self.transcript.update(&data);
        self.last_sent = command;
        self.expecting = Expect::Acknowledgement;
        // Context "handshake", options "from host, acknowledge".
        let mut p = vec![0x00, 0x41, 0x00, command];
        p.extend((data.len() as u16).to_be_bytes());
        p.extend(data);
        p.resize(p.len() + TRAILER, 0);
        Step::Send(p)
    }

    /// Ask the controller for its next message.
    fn request(&mut self, command: u8, len: u16) -> Step {
        self.expecting = Expect::Message(command);
        let mut p = vec![0x00, 0x42, 0x00, command];
        p.extend((len + 4).to_be_bytes());
        p.resize(p.len() + TRAILER, 0);
        Step::Send(p)
    }

    fn randoms(&self) -> [u8; 64] {
        let mut r = [0; 64];
        r[..32].copy_from_slice(&self.random_host);
        r[32..].copy_from_slice(&self.random_client);
        r
    }

    fn finished(&self, label: &str) -> [u8; 32] {
        let digest = self.transcript.clone().finalize();
        let mut out = [0; 32];
        prf(&self.master, label, &digest, &mut out);
        out
    }

    pub fn receive(&mut self, p: &[u8]) -> Step {
        let &[context, options, error, command, _, _, ref data @ ..] = p else {
            return Step::Wait;
        };
        if context != 0 {
            return Step::Wait;
        }
        if error != 0 {
            return Step::Failed(format!("controller reported error {error:#04x}"));
        }
        let got = if options & 0x01 != 0 {
            Expect::Acknowledgement
        } else {
            Expect::Message(command)
        };
        if got != self.expecting {
            return Step::Wait;
        }
        self.expecting = Expect::Nothing;
        if options & 0x01 != 0 {
            return if command == 0x01 {
                self.acknowledged()
            } else {
                Step::Failed(format!(
                    "controller rejected step {:#04x} ({command:#04x})",
                    self.last_sent
                ))
            };
        }
        let &[inner, _version, _, _, ref body @ ..] = data else {
            return Step::Failed("short message".into());
        };
        if inner != command {
            if self.last_sent >= HOST_HELLO2 {
                return Step::Failed("unexpected protocol switch".into());
            }
            self.transcript = Sha256::new();
            return self.hello(HOST_HELLO2);
        }
        let step = self.message(inner, body, data);
        step.unwrap_or_else(Step::Failed)
    }

    fn acknowledged(&mut self) -> Step {
        match self.last_sent {
            HOST_HELLO => self.request(CLIENT_HELLO, 80),
            HOST_SECRET => self.finish(HOST_FINISH),
            HOST_FINISH => self.request(CLIENT_FINISH, 64),
            HOST_HELLO2 => self.request(CLIENT_HELLO2, 172),
            HOST_PUBKEY2 => self.finish(HOST_FINISH2),
            HOST_FINISH2 => self.request(CLIENT_FINISH2, 64),
            _ => Step::Wait,
        }
    }

    fn finish(&mut self, command: u8) -> Step {
        let f = self.finished("Host Finished");
        self.send(command, &f)
    }

    /// `raw` is the message as it enters the transcript, `body` its content.
    fn message(&mut self, command: u8, body: &[u8], raw: &[u8]) -> Result<Step, String> {
        match command {
            CLIENT_HELLO | CLIENT_HELLO2 => {
                self.random_client = *body.first_chunk().ok_or("short hello")?;
                self.transcript.update(raw);
                Ok(if command == CLIENT_HELLO {
                    self.request(CLIENT_CERT, 1024)
                } else {
                    self.request(CLIENT_CERT2, 768)
                })
            }
            CLIENT_CERT => {
                self.transcript.update(raw);
                self.exchange_rsa(body)
            }
            CLIENT_CERT2 => {
                self.transcript.update(raw);
                Ok(self.request(CLIENT_PUBKEY2, 128))
            }
            CLIENT_PUBKEY2 => {
                self.transcript.update(raw);
                self.exchange_ecdh(body)
            }
            CLIENT_FINISH | CLIENT_FINISH2 => {
                let theirs: &[u8; 32] = body.first_chunk().ok_or("short finish")?;
                if *theirs != self.finished("Device Finished") {
                    return Err("controller's proof does not match".into());
                }
                let mut key = [0; 16];
                prf(&self.master, KEY_LABEL, &self.randoms(), &mut key);
                Ok(Step::Done(Key(key)))
            }
            c => Err(format!("unexpected message {c:#04x}")),
        }
    }

    fn exchange_rsa(&mut self, cert: &[u8]) -> Result<Step, String> {
        // Microsoft's certificates violate the X.509 standard, so look for the 2048-bit key
        // directly instead of parsing them.
        let start = cert
            .windows(4)
            .position(|w| w == [0x30, 0x82, 0x01, 0x0a])
            .ok_or("no public key in certificate")?;
        let der = cert.get(start..start + 270).ok_or("certificate cut off")?;
        let key = PublicKey::from_pkcs1_der(der).map_err(|e| format!("bad public key: {e}"))?;
        let mut secret = [0; 48];
        getrandom::fill(&mut secret).map_err(|e| format!("no random numbers: {e}"))?;
        let sealed = key
            .encrypt(&mut UnwrapErr(SysRng), Pkcs1v15Encrypt, &secret)
            .map_err(|e| format!("encryption failed: {e}"))?;
        prf(&secret, "Master Secret", &self.randoms(), &mut self.master);
        Ok(self.send(HOST_SECRET, &sealed))
    }

    fn exchange_ecdh(&mut self, body: &[u8]) -> Result<Step, String> {
        let point: &[u8; 64] = body.first_chunk().ok_or("short public key")?;
        let theirs = parse_point(point)?;
        let ours = EphemeralSecret::generate();
        let shared = ours.diffie_hellman(&theirs);
        let secret = Sha256::digest(shared.raw_secret_bytes());
        prf(&secret, "Master Secret", &self.randoms(), &mut self.master);
        Ok(self.send(HOST_PUBKEY2, &point_bytes(&ours.public_key())))
    }
}

pub fn parse_point(raw: &[u8; 64]) -> Result<p256::PublicKey, String> {
    let mut sec1 = vec![0x04];
    sec1.extend(raw);
    p256::PublicKey::from_sec1_bytes(&sec1).map_err(|_| "invalid public key".into())
}

pub fn point_bytes(key: &p256::PublicKey) -> Vec<u8> {
    let point = p256::Sec1Point::from(key);
    point.as_bytes()[1..].to_vec()
}
