use std::ffi::{OsString, c_void};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::process::ExitCode;
use std::ptr;
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::fan::{self, Fan, Session};
use crate::smc::{Bus, Result, Smc, message};

const DEFAULT_SECONDS: u32 = 60;
const USAGE: &str = "\
fans — control Mac fans using AppleSMC

Usage:
  fans [status]                                  Show fan RPM and mode
  sudo fans set <fan|all> <rpm> [--seconds <n>]    Hold a target (default 60 seconds)
  sudo fans auto [fan|all]                       Return fans to macOS (default all)
  fans --help
  fans --version

Fan numbers start at 0. Ctrl-C ends a manual session early.
";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Version,
    Status,
    Set {
        fan: Option<u8>,
        rpm: u16,
        seconds: u32,
    },
    Auto {
        fan: Option<u8>,
    },
}

fn fan_id(text: &str) -> std::result::Result<Option<u8>, String> {
    match text {
        "all" => Ok(None),
        _ => text
            .parse()
            .map(Some)
            .map_err(|_| format!("invalid fan '{text}'; expected an index or 'all'")),
    }
}

fn parse(args: &[&str]) -> std::result::Result<Command, String> {
    let set = |fan: &str, rpm: &str, seconds: u32| {
        let rpm = rpm
            .parse::<u16>()
            .ok()
            .filter(|&rpm| rpm > 0)
            .ok_or_else(|| "RPM must be a positive integer up to 65535".to_string())?;
        Ok(Command::Set {
            fan: fan_id(fan)?,
            rpm,
            seconds,
        })
    };
    match args {
        ["-h" | "--help"] => Ok(Command::Help),
        ["-V" | "--version"] => Ok(Command::Version),
        [] | ["status"] => Ok(Command::Status),
        ["auto"] => Ok(Command::Auto { fan: None }),
        ["auto", fan] => Ok(Command::Auto { fan: fan_id(fan)? }),
        ["set", fan, rpm] => set(fan, rpm, DEFAULT_SECONDS),
        ["set", fan, rpm, "--seconds", seconds] => {
            let seconds = seconds
                .parse::<u32>()
                .ok()
                .filter(|&seconds| seconds > 0)
                .ok_or_else(|| "--seconds must be a positive integer".to_string())?;
            set(fan, rpm, seconds)
        }
        _ => Err("invalid arguments".into()),
    }
}

unsafe extern "C" {
    fn geteuid() -> u32;
    fn flock(fd: i32, operation: i32) -> i32;
    fn signal(number: i32, handler: extern "C" fn(i32)) -> *mut c_void;
    fn sigprocmask(operation: i32, set: *const u32, old_set: *mut u32) -> i32;
}

// Darwin's SIGHUP, SIGINT and SIGTERM, stored in the Darwin sigset_t layout.
const STOP_SIGNALS: [i32; 3] = [1, 2, 15];
const STOP_MASK: u32 =
    (1 << (STOP_SIGNALS[0] - 1)) | (1 << (STOP_SIGNALS[1] - 1)) | (1 << (STOP_SIGNALS[2] - 1));
const SIG_UNBLOCK: i32 = 2;
static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn stop(signal: i32) {
    STOP_SIGNAL.store(signal, Ordering::Relaxed);
}

fn stop_signal() -> i32 {
    STOP_SIGNAL.load(Ordering::Relaxed)
}

fn install_signal_handlers() -> Result<()> {
    for number in STOP_SIGNALS {
        if unsafe { signal(number, stop) } as isize == -1 {
            return Err(message(format!(
                "could not handle signal {number}: {}",
                io::Error::last_os_error()
            )));
        }
    }
    // Privileged launchers may leave termination signals blocked across exec.
    // Unblock only the signals whose handlers we just installed.
    if unsafe { sigprocmask(SIG_UNBLOCK, &STOP_MASK, ptr::null_mut()) } != 0 {
        return Err(message(format!(
            "could not unblock termination signals: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

fn lock_writes() -> Result<File> {
    if unsafe { geteuid() } != 0 {
        return Err(message(
            "changing fan control requires root; run this command with sudo",
        ));
    }
    // Share the lock with builds distributed under the previous name.
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open("/var/run/macfans.lock")
        .map_err(|error| message(format!("could not open the fans lock: {error}")))?;
    // LOCK_EX | LOCK_NB. The kernel releases the lock when the file closes.
    if unsafe { flock(lock.as_raw_fd(), 2 | 4) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            return Err(message(
                "another fans command controls the fans; stop it with Ctrl-C first",
            ));
        }
        return Err(message(format!("could not lock fan control: {error}")));
    }
    Ok(lock)
}

fn output(text: &str) -> Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{text}")
        .and_then(|()| stdout.flush())
        .map_err(|error| message(format!("could not write output: {error}")))
}

fn hold(bus: &impl Bus, all: &[Fan], selected: &[Fan], rpm: u16, seconds: u32) -> Result<()> {
    install_signal_handlers()?;
    let mut session = Session::new(bus);
    let operation = (|| {
        if !session.start(all, selected, rpm, || stop_signal() != 0)? {
            return Ok(());
        }
        session.verify(rpm)?;
        let start = Instant::now();
        let duration = Duration::from_secs(u64::from(seconds));
        let mut last_check = start;
        output(&format!(
            "Holding {rpm} RPM for {seconds} s. Press Ctrl-C to restore automatic control."
        ))?;
        while stop_signal() == 0 {
            let remaining = duration.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                break;
            }
            if last_check.elapsed() >= Duration::from_secs(1) {
                session.verify(rpm)?;
                last_check = Instant::now();
            }
            thread::sleep(remaining.min(Duration::from_millis(100)));
        }
        Ok(())
    })();
    let cleanup = session.finish();
    match (operation, cleanup) {
        (Ok(()), Ok(())) => output("Automatic fan control restored."),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(cleanup)) => Err(message(format!("{cleanup}; run sudo fans auto"))),
        (Err(error), Err(cleanup)) => {
            Err(message(format!("{error}; {cleanup}; run sudo fans auto")))
        }
    }
}

fn run(command: Command) -> Result<()> {
    match command {
        Command::Help => output(USAGE.trim_end()),
        Command::Version => output(concat!(
            env!("CARGO_PKG_NAME"),
            " ",
            env!("CARGO_PKG_VERSION")
        )),
        Command::Status => {
            let bus = Smc::open()?;
            let fans = fan::discover(&bus)?;
            fan::status(&bus, &fans, &mut io::stdout().lock())
        }
        Command::Auto { fan } => {
            let _lock = lock_writes()?;
            let bus = Smc::open()?;
            let fans = fan::discover(&bus)?;
            let selected = fan::select(&fans, fan)?;
            fan::automatic(&bus, selected, fan.is_none())?;
            output("Automatic fan control restored.")
        }
        Command::Set { fan, rpm, seconds } => {
            let _lock = lock_writes()?;
            let bus = Smc::open()?;
            let fans = fan::discover(&bus)?;
            hold(&bus, &fans, fan::select(&fans, fan)?, rpm, seconds)
        }
    }
}

pub fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let args: Option<Vec<&str>> = args.iter().map(|arg| arg.to_str()).collect();
    let command = args
        .as_deref()
        .ok_or_else(|| "arguments must be valid UTF-8".into())
        .and_then(parse);
    match command {
        Err(error) => {
            eprintln!("fans: {error}\nRun fans --help for usage.");
            ExitCode::from(2)
        }
        Ok(command) => match run(command) {
            Ok(()) if stop_signal() != 0 => ExitCode::from(128 + stop_signal() as u8),
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("fans: {error}");
                ExitCode::FAILURE
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fan::tests::SimulatedSmc;

    #[test]
    fn terminal_signals_are_unblocked_even_if_the_launcher_blocked_them() {
        const SIG_BLOCK: i32 = 1;
        const SIG_SETMASK: i32 = 3;
        let mut original_mask = 0;
        let mut effective_mask = 0;
        let blocked = unsafe { sigprocmask(SIG_BLOCK, &STOP_MASK, &mut original_mask) };
        let installed = install_signal_handlers();
        let queried = unsafe { sigprocmask(SIG_SETMASK, ptr::null(), &mut effective_mask) };
        let restored = unsafe { sigprocmask(SIG_SETMASK, &original_mask, ptr::null_mut()) };
        installed.unwrap();
        assert_eq!([blocked, queried, restored], [0, 0, 0]);
        assert_eq!(effective_mask & STOP_MASK, 0);
    }

    #[test]
    fn timed_hold_returns_the_fan_to_automatic() {
        let bus = SimulatedSmc::two_fans();
        let fans = fan::discover(&bus).unwrap();
        hold(&bus, &fans, &fans[..1], 3100, 1).unwrap();
        assert_eq!(bus.read(*b"F0md").unwrap().data[0], 0);
        assert_eq!(
            bus.read(*b"F0Tg").unwrap().data[..4],
            3100.0f32.to_le_bytes()
        );
    }
}
