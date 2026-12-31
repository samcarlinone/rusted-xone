//! A local socket through which the command line talks to the running driver.

use crate::config::SOCKET_PATH;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Status,
    PairOn,
    PairOff,
    PowerOff,
    Dump,
    Suspend,
    Resume,
}

const NAMES: [(&str, Request); 7] = [
    ("status", Request::Status),
    ("pair", Request::PairOn),
    ("pair-off", Request::PairOff),
    ("poweroff", Request::PowerOff),
    ("dump", Request::Dump),
    ("suspend", Request::Suspend),
    ("resume", Request::Resume),
];

pub fn listen(
    handler: impl Fn(Request, Sender<String>) + Send + Sync + Clone + 'static,
) -> io::Result<()> {
    let _ = std::fs::remove_file(SOCKET_PATH);
    let listener = UnixListener::bind(SOCKET_PATH)?;
    // Any local user may ask for status, pairing or a report.
    std::fs::set_permissions(SOCKET_PATH, std::fs::Permissions::from_mode(0o666))?;
    std::thread::Builder::new()
        .name("control".into())
        .spawn(move || {
            for conn in listener.incoming().flatten() {
                let handler = handler.clone();
                // One thread each, so a stuck client cannot block the others.
                let _ = std::thread::Builder::new()
                    .name("control-conn".into())
                    .spawn(move || {
                        let _ = serve(conn, handler);
                    });
            }
        })?;
    Ok(())
}

fn serve(mut conn: UnixStream, handler: impl Fn(Request, Sender<String>)) -> io::Result<()> {
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    conn.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut line = String::new();
    BufReader::new(conn.try_clone()?.take(64)).read_line(&mut line)?;
    let Some((_, request)) = NAMES.iter().find(|(n, _)| *n == line.trim()) else {
        return conn.write_all(b"unknown request\n");
    };
    let (tx, rx) = channel();
    handler(*request, tx);
    let reply = rx
        .recv_timeout(Duration::from_secs(60))
        .unwrap_or_else(|_| "driver did not answer\n".into());
    conn.write_all(reply.as_bytes())
}

pub fn ask(request: Request) -> io::Result<String> {
    let mut conn = UnixStream::connect(SOCKET_PATH)?;
    conn.set_read_timeout(Some(Duration::from_secs(60)))?;
    let name = NAMES
        .iter()
        .find(|(_, r)| *r == request)
        .map_or("", |(n, _)| n);
    conn.write_all(format!("{name}\n").as_bytes())?;
    let mut reply = String::new();
    conn.read_to_string(&mut reply)?;
    Ok(reply)
}
