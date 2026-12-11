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

use crate::fan::{self, Speed};
use crate::smc::{Result, Smc, message};

mod background;

const DEFAULT_SECONDS: u32 = 60;
const USAGE: &str = "\
fans — control Mac fans using AppleSMC

Usage:
  fans [status]                                  Show fan RPM and mode
  sudo fans set <fan|all> <speed> [-t <seconds>]   Hold a target in the background
  sudo fans auto [fan|all]                       Return fans to macOS (default all)
  fans --help
  fans --version

Fan numbers start at 0. The default duration is 60 seconds.
Speed can be RPM, min, max, or a percentage of each fan's maximum (e.g. 60%).
Use -t 0 for no time limit. Run sudo fans auto to end a session.
";

#[derive(Debug, PartialEq)]
enum Command {
    Help,
    Version,
    Status,
    Set {
        fan: Option<u8>,
        speed: Speed,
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
    let set = |fan: &str, speed: &str, seconds: u32| {
        Ok(Command::Set {
            fan: fan_id(fan)?,
            speed: speed.parse()?,
            seconds,
        })
    };
    match args {
        ["-h" | "--help"] => Ok(Command::Help),
        ["-V" | "--version"] => Ok(Command::Version),
        [] | ["status"] => Ok(Command::Status),
        ["auto"] => Ok(Command::Auto { fan: None }),
        ["auto", fan] => Ok(Command::Auto { fan: fan_id(fan)? }),
        ["set", fan, speed] => set(fan, speed, DEFAULT_SECONDS),
        ["set", fan, speed, "-t", seconds] => {
            let seconds = seconds
                .parse::<u32>()
                .map_err(|_| "-t requires a non-negative integer number of seconds".to_string())?;
            set(fan, speed, seconds)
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

fn require_root() -> Result<()> {
    if unsafe { geteuid() } != 0 {
        return Err(message(
            "changing fan control requires root; run this command with sudo",
        ));
    }
    Ok(())
}

fn try_lock_writes() -> Result<Option<File>> {
    require_root()?;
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
            return Ok(None);
        }
        return Err(message(format!("could not lock fan control: {error}")));
    }
    Ok(Some(lock))
}

fn lock_writes() -> Result<File> {
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        if let Some(lock) = try_lock_writes()? {
            return Ok(lock);
        }
        if Instant::now() >= deadline {
            return Err(message(
                "another fans session is active; run sudo fans auto first",
            ));
        }
        // A finishing worker may have restored the mode but still be clearing Ftst.
        thread::sleep(Duration::from_millis(25));
    }
}

fn output(text: &str) -> Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{text}")
        .and_then(|()| stdout.flush())
        .map_err(|error| message(format!("could not write output: {error}")))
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
            let lock = match try_lock_writes()? {
                Some(lock) => Some(lock),
                None if background::automatic(fan)? => None,
                None => Some(lock_writes()?),
            };
            if let Some(_lock) = lock {
                let bus = Smc::open()?;
                let fans = fan::discover(&bus)?;
                let selected = fan::select(&fans, fan)?;
                fan::automatic(&bus, selected, fan.is_none())?;
            }
            output("Automatic fan control restored.")
        }
        Command::Set {
            fan,
            speed,
            seconds,
        } => {
            require_root()?;
            background::start(fan, speed, seconds)?;
            let duration = if seconds == 0 {
                "until automatic control is restored".into()
            } else {
                format!("for {seconds} s")
            };
            let target = match speed {
                Speed::Rpm(rpm) => format!("{rpm} RPM"),
                _ => speed.to_string(),
            };
            output(&format!(
                "Starting fan target {target} in the background {duration}. Run sudo fans auto to stop."
            ))
        }
    }
}

pub fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let args: Option<Vec<&str>> = args.iter().map(|arg| arg.to_str()).collect();
    if let Some([background::WORKER_ARG, fan, speed, time]) = args.as_deref() {
        return background::worker(fan, speed, time);
    }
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
    fn time_option_accepts_zero_and_positive_seconds() {
        for (input, seconds) in [
            (vec!["set", "0", "3100"], 60),
            (vec!["set", "0", "3100", "-t", "0"], 0),
            (vec!["set", "0", "3100", "-t", "180"], 180),
        ] {
            assert_eq!(
                parse(&input).unwrap(),
                Command::Set {
                    fan: Some(0),
                    speed: Speed::Rpm(3100),
                    seconds
                }
            );
        }
        assert!(parse(&["set", "0", "3100", "-t", "-1"]).is_err());
        assert!(parse(&["set", "0", "3100", "--seconds", "30"]).is_err());
    }

    #[test]
    fn set_accepts_named_and_percentage_speeds() {
        for (argument, speed) in [
            ("min", Speed::Min),
            ("max", Speed::Max),
            ("60%", Speed::Percent(60.0)),
            ("62.5%", Speed::Percent(62.5)),
            ("100%", Speed::Percent(100.0)),
        ] {
            assert_eq!(
                parse(&["set", "all", argument, "-t", "0"]).unwrap(),
                Command::Set {
                    fan: None,
                    speed,
                    seconds: 0
                }
            );
            assert_eq!(speed.to_string().parse::<Speed>().unwrap(), speed);
        }
        for invalid in ["0%", "-1%", "101%", "%", "NaN%", "inf%"] {
            assert!(parse(&["set", "all", invalid]).is_err());
        }
    }
}
