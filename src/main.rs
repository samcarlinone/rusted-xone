use rusted_xone::config::{CONFIG_PATH, Config};
use rusted_xone::control::{self, Request};
use rusted_xone::recorder::{Level, Recorder};
use rusted_xone::supervisor::Supervisor;
use rusted_xone::{replay, report};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const USAGE: &str = "\
rusted-xone: Xbox One controllers on the Xbox Wireless Adapter

  rusted-xone status          what the driver is doing
  rusted-xone pair [off]      open or close pairing, like the button on the dongle
  rusted-xone poweroff        turn all controllers off

When something goes wrong:
  sudo rusted-xone report     save the last minutes to one file, after a problem happened
  sudo rusted-xone debug      record everything to one file until Ctrl+C
  rusted-xone replay FILE     run the packets of such a file through the driver
  (report and debug accept a file name)

Used by the system service: run, suspend, resume
";

/// The program is not on the search path on SteamOS, so show commands that can be copied.
fn usage() -> String {
    let me = std::env::args()
        .next()
        .unwrap_or_else(|| "rusted-xone".into());
    USAGE.replace(" rusted-xone ", &format!(" {me} "))
}

type Outcome = Result<(), String>;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["run"] => run(),
        ["debug"] => debug(None),
        ["debug", path] if !path.starts_with('-') => debug(Some(path.into())),
        ["report"] => save_report(None),
        ["report", path] if !path.starts_with('-') => save_report(Some(path.into())),
        ["replay", path] => replay_file(Path::new(path)),
        ["status"] => ask(Request::Status),
        ["pair"] => ask(Request::PairOn),
        ["pair", "off"] => ask(Request::PairOff),
        ["poweroff"] => ask(Request::PowerOff),
        ["suspend"] => ask(Request::Suspend),
        ["resume"] => ask(Request::Resume),
        ["version" | "--version" | "-V"] => {
            println!("rusted-xone {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ["help" | "--help" | "-h"] => {
            print!("{}", usage());
            Ok(())
        }
        _ => Err(format!("unknown or missing command\n\n{}", usage())),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn ask(r: Request) -> Outcome {
    let reply = control::ask(r).map_err(|e| {
        format!("the driver is not running ({e})\ntry: systemctl status rusted-xone")
    })?;
    print!("{reply}");
    Ok(())
}

fn load_config(rec: &Recorder) -> Config {
    let (cfg, bad) = Config::load(Path::new(CONFIG_PATH));
    for b in bad {
        rec.log(Level::Warn, "config", format!("{CONFIG_PATH}: {b}"));
    }
    cfg
}

fn log_panics(rec: &Recorder) {
    let rec = rec.clone();
    std::panic::set_hook(Box::new(move |info| {
        rec.log(
            Level::Error,
            "driver",
            format!("internal error, please report: {info}"),
        );
    }));
}

fn drive(rec: &Recorder, cfg: Config) -> Outcome {
    if control::ask(Request::Status).is_ok() {
        return Err("rusted-xone is already running".into());
    }
    let sup = Supervisor::new(cfg, rec.clone());
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sup.run())) {
        Ok(r) => r.map_err(|e| format!("cannot run: {e} (needs root)")),
        // Already logged. The service manager starts us again.
        Err(_) => Err("stopped after an internal error".into()),
    }
}

fn run() -> Outcome {
    let rec = Recorder::new(Some(Level::Info));
    log_panics(&rec);
    let cfg = load_config(&rec);
    drive(&rec, cfg)
}

fn systemctl(verb: &str) -> bool {
    Command::new("systemctl")
        .args([verb, "--quiet", "rusted-xone.service"])
        .status()
        .is_ok_and(|s| s.success())
}

fn need_root() -> Outcome {
    if rustix::process::geteuid().is_root() {
        Ok(())
    } else {
        Err("this needs root, run it with sudo".into())
    }
}

fn create(path: Option<PathBuf>, kind: &str) -> Result<(PathBuf, std::fs::File), String> {
    let path = path.unwrap_or_else(|| report::default_path(kind));
    let file =
        report::create(&path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    Ok((path, file))
}

fn debug(path: Option<PathBuf>) -> Outcome {
    need_root()?;
    let rec = Recorder::new(Some(Level::Info));
    log_panics(&rec);
    let cfg = load_config(&rec);
    let (path, mut file) = create(path, "debug")?;
    let write = |f: &mut std::fs::File, s: &str| {
        f.write_all(s.as_bytes())
            .map_err(|e| format!("cannot write {}: {e}", path.display()))
    };
    write(&mut file, &report::header(&cfg))?;
    write(&mut file, "\n== LOG ==\n")?;
    rec.write_to(file.try_clone().map_err(|e| e.to_string())?);

    let was_running = systemctl("is-active");
    if was_running && !systemctl("stop") {
        return Err("cannot stop the rusted-xone service".into());
    }
    eprintln!(
        "Recording to {}\nReproduce the problem, then press Ctrl+C.\n",
        path.display()
    );
    let result = drive(&rec, cfg);
    if was_running && !systemctl("start") {
        eprintln!("could not start the service again, try: sudo systemctl start rusted-xone");
    }
    write(&mut file, &report::footer(&rec.problems()))?;
    eprintln!("\nDone. Hand over this file: {}", path.display());
    result
}

fn save_report(path: Option<PathBuf>) -> Outcome {
    need_root()?;
    let (cfg, _) = Config::load(Path::new(CONFIG_PATH));
    let history = control::ask(Request::Dump)
        .unwrap_or_else(|e| format!("(the driver is not running: {e})\n"));
    let (path, mut file) = create(path, "report")?;
    let text = format!("{}\n== STATUS ==\n{history}", report::header(&cfg));
    file.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    println!("Hand over this file: {}", path.display());
    Ok(())
}

fn replay_file(path: &Path) -> Outcome {
    let text = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut out = std::io::stdout().lock();
    for line in replay::replay(&String::from_utf8_lossy(&text)) {
        // Piping into `head` is not an error.
        if writeln!(out, "{line}").is_err() {
            break;
        }
    }
    Ok(())
}
