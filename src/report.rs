//! The text around a debug file: what it is, how to read it, and the system it came from.

use crate::config::{CONFIG_PATH, Config, HOME_DIR};
use crate::supervisor::{PRODUCTS, VENDOR, firmware_name};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

const GUIDE: &str = "\
This file was written by rusted-xone, a userspace driver for Xbox One controllers on the
Xbox Wireless Adapter. It is meant to be handed to whoever is troubleshooting the driver,
human or AI agent. Encryption keys are left out. It does contain the hardware addresses of
the dongle and the controllers.

HOW TO READ IT
  Sections start with '== NAME =='. Start with WARNINGS AND ERRORS or the end of LOG.
  LOG lines are: seconds since the driver started, a marker, then details.
    I W E D  info, warning, error, debug message: area, text
    <w <c    received from the dongle's radio (w) or command (c) pipe, hex, # decoded
    >b       sent to the dongle, hex, # decoded
    >h       a game's or the kernel's output report to the virtual gamepad
    .        register access or other detail ('c' after an address: configuration space)
  gip lines are the controller protocol. 'slot N' is the controller's slot on the dongle.

A HEALTHY START, IN ORDER
  starting dongle > uploading firmware (or restarted running firmware) > dongle address >
  using channel > ready for controllers > slot N: ... connected > controller 045e:... >
  identified as > created gamepad > handshake complete > encryption on
  'dongle left the USB bus' once or twice after an upload is normal.

WHERE TO LOOK IN THE SOURCE
  no 'ready for controllers'    src/radio.rs (boot, init), src/supervisor.rs (try_start)
  controller never connects     src/session.rs (associate), src/wlan.rs (parse)
  connects, then no input       src/gip.rs, src/pad.rs, src/uhid.rs
  handshake problems            src/auth.rs, src/gip.rs, src/transfer.rs (long messages)
  dropouts                      src/session.rs (suspect, check_health), src/gip.rs (check_life), KERNEL LOG for USB
  'rusted-xone replay FILE' feeds the received packets of this file through the driver.
  Handshakes cannot succeed there, because the random numbers differ.
";

fn section(out: &mut String, name: &str, body: &str) {
    let _ = write!(out, "\n== {name} ==\n{}\n", body.trim_end());
}

fn command(cmd: &str, args: &[&str]) -> String {
    match Command::new(cmd).args(args).output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(o) => format!(
            "({cmd} failed: {})\n",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => format!("({cmd} not available: {e})\n"),
    }
}

fn file(path: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
}

fn tail(text: &str, n: usize) -> String {
    let lines: Vec<_> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Kernel messages that could matter to us, and nothing else about the machine.
fn kernel_log() -> String {
    const WORDS: [&str; 9] = [
        "usb",
        "xhci",
        "mt76",
        "hid",
        "xone",
        "xpad",
        "PM: suspend",
        "input: Xbox",
        "045E",
    ];
    let mut log = command(
        "journalctl",
        &["-k", "-b", "--no-pager", "-o", "short-monotonic"],
    );
    if log.starts_with('(') {
        log = command("dmesg", &[]);
    }
    let lines: Vec<_> = log
        .lines()
        .filter(|l| l.starts_with('(') || WORDS.iter().any(|w| l.contains(w)))
        .collect();
    tail(&lines.join("\n"), 400)
}

struct UsbDevice {
    path: PathBuf,
    vendor: String,
    product: String,
}

impl UsbDevice {
    fn all() -> Vec<Self> {
        let entries = std::fs::read_dir("/sys/bus/usb/devices")
            .into_iter()
            .flatten();
        let mut all: Vec<_> = entries
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                // Interfaces are listed as well, but have no numbers of their own.
                let vendor = file(path.join("idVendor"))?;
                let product = file(path.join("idProduct"))?;
                Some(Self {
                    path,
                    vendor,
                    product,
                })
            })
            .collect();
        all.sort_by(|a, b| a.path.cmp(&b.path));
        all
    }

    fn is_dongle(&self) -> bool {
        self.vendor == format!("{VENDOR:04x}")
            && PRODUCTS.iter().any(|p| self.product == format!("{p:04x}"))
    }

    fn get(&self, attribute: &str) -> String {
        file(self.path.join(attribute)).unwrap_or_default()
    }
}

fn usb_devices() -> String {
    let mut out = String::new();
    for d in UsbDevice::all() {
        let name = d.path.file_name().unwrap_or_default().to_string_lossy();
        let _ = write!(
            out,
            "{name:<10} {}:{} {:>5} Mbit/s  {}",
            d.vendor,
            d.product,
            d.get("speed"),
            d.get("product")
        );
        if d.is_dongle() {
            let _ = write!(
                out,
                "  <- dongle, wakeup {}, power {}, revision {}",
                d.get("power/wakeup"),
                d.get("power/control"),
                d.get("bcdDevice")
            );
            if let Ok(driver) = std::fs::read_link(d.path.join(format!("{name}:1.0/driver"))) {
                let driver = driver.file_name().unwrap_or_default().to_string_lossy();
                let _ = write!(out, ", kernel driver {driver}");
            }
        }
        out.push('\n');
    }
    out
}

/// Whether every device between the dongle and the processor may wake the machine.
fn wakeup_path() -> String {
    let mut out = String::new();
    for d in UsbDevice::all().iter().filter(|d| d.is_dongle()) {
        let path = std::fs::canonicalize(&d.path).unwrap_or_default();
        for device in path
            .ancestors()
            .take_while(|p| p.starts_with("/sys/devices/"))
        {
            if let Some(w) = file(device.join("power/wakeup")).filter(|w| !w.is_empty()) {
                let _ = writeln!(out, "{}: {w}", device.display());
            }
        }
    }
    let acpi = file("/proc/acpi/wakeup").unwrap_or_default();
    for l in acpi.lines().filter(|l| l.contains("XH")) {
        let _ = writeln!(out, "ACPI {l}");
    }
    let _ = writeln!(
        out,
        "sleep mode: {}",
        file("/sys/power/mem_sleep").unwrap_or_default()
    );
    out
}

fn firmware(cfg: &Config) -> String {
    let mut out = String::new();
    for p in PRODUCTS {
        let path = cfg.firmware_dir.join(firmware_name(p));
        match std::fs::read(&path) {
            Ok(b) => {
                let sum = crate::recorder::hex(&Sha256::digest(&b));
                let _ = writeln!(out, "{} {} bytes sha256 {sum}", path.display(), b.len());
            }
            Err(e) => {
                let _ = writeln!(out, "{}: {e}", path.display());
            }
        }
    }
    out
}

/// Everything that precedes the log in a debug file.
pub fn header(cfg: &Config) -> String {
    let mut out = format!(
        "== RUSTED-XONE {} DEBUG FILE ==\n{GUIDE}",
        env!("CARGO_PKG_VERSION")
    );

    let os = file("/etc/os-release").unwrap_or_default();
    let os: Vec<_> = os
        .lines()
        .filter(|l| {
            ["PRETTY_NAME", "VERSION_ID", "BUILD_ID"]
                .iter()
                .any(|k| l.starts_with(k))
        })
        .collect();
    let uptime = file("/proc/uptime").unwrap_or_default();
    section(
        &mut out,
        "SYSTEM",
        &format!(
            "written: {}\nkernel: {} {}\nmachine: {} {}\nuptime: {} s\n{}",
            command("date", &["-Iseconds"]).trim(),
            file("/proc/sys/kernel/osrelease").unwrap_or_default(),
            std::env::consts::ARCH,
            file("/sys/class/dmi/id/sys_vendor").unwrap_or_default(),
            file("/sys/class/dmi/id/product_name").unwrap_or_default(),
            uptime.split(' ').next().unwrap_or(""),
            os.join("\n")
        ),
    );

    let config = file(CONFIG_PATH).unwrap_or_else(|| "(no file, defaults in use)".into());
    section(
        &mut out,
        "SETTINGS",
        &format!("{config}\n\nin effect: {cfg:?}"),
    );
    section(&mut out, "FIRMWARE FILES", &firmware(cfg));
    section(&mut out, "USB DEVICES", &usb_devices());

    section(&mut out, "WAKE-UP PATH", &wakeup_path());

    let modules = file("/proc/modules").unwrap_or_default();
    let modules: Vec<_> = modules
        .lines()
        .filter_map(|l| l.split(' ').next())
        .filter(|m| {
            [
                "xone",
                "xpad",
                "xow",
                "mt76",
                "uhid",
                "hid_microsoft",
                "hid_xpadneo",
                "hid_steam",
            ]
            .iter()
            .any(|k| m.starts_with(k))
        })
        .collect();
    section(&mut out, "RELATED KERNEL MODULES", &modules.join("\n"));
    let input = file("/proc/bus/input/devices").unwrap_or_default();
    let input: Vec<_> = input
        .split("\n\n")
        .filter(|b| b.contains("Vendor=045e"))
        .collect();
    section(&mut out, "MICROSOFT INPUT DEVICES", &input.join("\n\n"));
    section(
        &mut out,
        "SERVICE",
        &command(
            "journalctl",
            &[
                "-u",
                "rusted-xone",
                "-b",
                "--no-pager",
                "-n",
                "150",
                "-o",
                "short-monotonic",
            ],
        ),
    );
    section(&mut out, "KERNEL LOG", &kernel_log());
    out
}

/// What to append once a debug run is over.
pub fn footer(problems: &[String]) -> String {
    let mut out = String::new();
    section(
        &mut out,
        "WARNINGS AND ERRORS",
        &if problems.is_empty() {
            "none".into()
        } else {
            problems.join("\n")
        },
    );
    section(&mut out, "KERNEL LOG AT THE END", &kernel_log());
    out
}

/// Where to put a file so that the person who ran the command finds it.
pub fn default_path(kind: &str) -> PathBuf {
    let owner = std::env::var("SUDO_USER").ok().filter(|u| u != "root");
    let home = owner
        .and_then(|u| {
            let passwd = file("/etc/passwd")?;
            let line = passwd
                .lines()
                .find(|l| l.split(':').next() == Some(&u))?
                .to_string();
            line.split(':').nth(5).map(PathBuf::from)
        })
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .filter(|h| h.is_dir())
        .unwrap_or_else(|| HOME_DIR.into());
    let stamp = command("date", &["+%Y%m%d-%H%M%S"]);
    home.join(format!("rusted-xone-{kind}-{}.txt", stamp.trim()))
}

/// Create a new file that belongs to whoever ran sudo. Never follows or replaces anything.
pub fn create(path: &Path) -> std::io::Result<std::fs::File> {
    let f = std::fs::File::options()
        .write(true)
        .create_new(true)
        .open(path)?;
    let id = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u32>().ok());
    if let (Some(uid), Some(gid)) = (id("SUDO_UID"), id("SUDO_GID")) {
        let _ = std::os::unix::fs::fchown(&f, Some(uid), Some(gid));
    }
    Ok(f)
}
