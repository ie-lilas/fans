use std::env;
use std::ffi::{CString, c_char};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use super::{fan_id, install_signal_handlers, lock_writes, output, stop_signal};
use crate::fan::{self, Fan, Session, Speed};
use crate::smc::{Bus, Result, Smc, message};

pub const WORKER_ARG: &str = "--background-worker";
const SOCKET_PATH: &str = "/var/run/fans-control.sock";
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const FIRMWARE_HANDOFF: Duration = Duration::from_secs(5);

unsafe extern "C" {
    fn setsid() -> i32;
    fn getpeereid(socket: i32, user: *mut u32, group: *mut u32) -> i32;
    fn syslog(priority: i32, format: *const c_char, ...);
}

fn ipc_error(error: io::Error) -> crate::smc::Error {
    message(format!("background fan control: {error}"))
}

fn check_reply(mut reply: impl BufRead) -> Result<bool> {
    let mut line = String::new();
    match reply.read_line(&mut line) {
        Ok(0) => return Ok(false),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => return Ok(false),
        Err(error) => return Err(ipc_error(error)),
    }
    match line.trim_end() {
        "OK" => Ok(true),
        response => Err(message(response)),
    }
}

pub fn start(fan: Option<u8>, speed: Speed, seconds: u32) -> Result<()> {
    let program = env::current_exe().map_err(ipc_error)?;
    let mut child = Command::new(program);
    child
        .arg(WORKER_ARG)
        .arg(fan.map_or_else(|| "all".into(), |id| id.to_string()))
        .arg(speed.to_string())
        .arg(seconds.to_string())
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    // Detach before exec so closing the invoking terminal cannot hang up the worker.
    unsafe {
        child.pre_exec(|| {
            if setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut worker = child.spawn().map_err(ipc_error)?;
    let ack = worker.stdout.take().expect("piped worker stdout");
    match check_reply(BufReader::new(ack)) {
        Ok(true) => Ok(()),
        result => {
            let _ = worker.wait();
            result.and_then(|_| Err(message("the background controller closed without a reply")))
        }
    }
}

pub fn automatic(fan: Option<u8>) -> Result<bool> {
    let mut stream = match UnixStream::connect(SOCKET_PATH) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(ipc_error(error)),
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(ipc_error)?;
    let request = match fan {
        Some(id) => [1, id],
        None => [0, 0],
    };
    match stream.write_all(&request) {
        Ok(()) => check_reply(BufReader::new(stream)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(ipc_error(error)),
    }
}

// This path is managed only by the process that holds the existing write lock.
struct ControlSocket<'a> {
    path: &'a Path,
    listener: UnixListener,
}

impl<'a> ControlSocket<'a> {
    fn bind(path: &'a Path) -> Result<Self> {
        match fs::symlink_metadata(path) {
            Ok(metadata)
                if metadata.file_type().is_socket()
                    && metadata.uid() == unsafe { super::geteuid() } =>
            {
                fs::remove_file(path).map_err(ipc_error)?;
            }
            Ok(_) => return Err(message(format!("unexpected file at {}", path.display()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(ipc_error(error)),
        }
        let socket = Self {
            path,
            listener: UnixListener::bind(path).map_err(ipc_error)?,
        };
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(ipc_error)?;
        socket.listener.set_nonblocking(true).map_err(ipc_error)?;
        Ok(socket)
    }
}

impl Drop for ControlSocket<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.path);
    }
}

fn request(stream: &mut UnixStream) -> io::Result<Option<u8>> {
    let mut uid = 0;
    let mut gid = 0;
    if unsafe { getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if uid != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let mut command = [0; 2];
    stream.read_exact(&mut command)?;
    match command {
        [0, 0] => Ok(None),
        [1, fan] => Ok(Some(fan)),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

fn run_session(
    session: &mut Session<'_, impl Bus>,
    fans: &[Fan],
    listener: &UnixListener,
    speed: Speed,
    seconds: u32,
) -> Result<Option<UnixStream>> {
    let start = Instant::now();
    let duration = (seconds != 0).then(|| Duration::from_secs(u64::from(seconds)));
    let mut last_check = None;
    let mut last_reapply: Option<Instant> = None;
    while stop_signal() == 0 {
        let elapsed = start.elapsed();
        if duration.is_some_and(|duration| elapsed >= duration) {
            return Ok(None);
        }
        match listener.accept() {
            Ok((mut stream, _)) => match request(&mut stream) {
                Ok(id) => match fan::select(fans, id)
                    .and_then(|selected| session.release(selected, id.is_none()))
                {
                    Ok(true) => return Ok(Some(stream)),
                    Ok(false) => {
                        let _ = writeln!(stream, "OK");
                    }
                    Err(error) => {
                        let _ = writeln!(stream, "{error}");
                    }
                },
                Err(error) => {
                    let _ = writeln!(stream, "{error}");
                }
            },
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(ipc_error(error)),
        }
        if last_check.is_none_or(|check: Instant| check.elapsed() >= Duration::from_secs(1)) {
            if let Err(error) = session.verify() {
                // Reacquire a permanent target after a transient handoff without
                // repeatedly contesting firmware that keeps taking control back.
                if duration.is_some()
                    || last_reapply
                        .is_some_and(|attempt| attempt.elapsed() < Duration::from_secs(10))
                {
                    return Err(error);
                }
                if !session.reapply(fans, speed, || stop_signal() != 0)? {
                    return Ok(None);
                }
                last_reapply = Some(Instant::now());
            }
            last_check = Some(Instant::now());
        }
        thread::sleep(duration.map_or(POLL_INTERVAL, |duration| {
            POLL_INTERVAL.min(duration.saturating_sub(start.elapsed()))
        }));
    }
    Ok(None)
}

fn serve(fan: Option<u8>, speed: Speed, seconds: u32, acknowledged: &mut bool) -> Result<()> {
    let lock = lock_writes()?;
    let socket = ControlSocket::bind(Path::new(SOCKET_PATH))?;
    let bus = Smc::open()?;
    let fans = fan::discover(&bus)?;
    let mut session = Session::new(&bus);
    let targets = session.prepare(fan::select(&fans, fan)?, speed)?;
    // Allow the thermal manager to observe Ftst being cleared by a previous
    // worker before starting another override. The caller does not wait here.
    let handoff_delay = if bus.optional(fan::TEST)?.is_some() {
        lock.metadata()
            .and_then(|info| info.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .map_or(Duration::ZERO, |elapsed| {
                FIRMWARE_HANDOFF.saturating_sub(elapsed)
            })
    } else {
        Duration::ZERO
    };
    install_signal_handlers()?;
    // Reply after validating the request and taking ownership, before any SMC writes.
    output("OK")?;
    *acknowledged = true;

    let operation = (|| {
        let handoff = Instant::now();
        while stop_signal() == 0 {
            let remaining = handoff_delay.saturating_sub(handoff.elapsed());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(remaining.min(POLL_INTERVAL));
        }
        if !session.apply(&fans, targets, || stop_signal() != 0)? {
            return Ok(None);
        }
        run_session(&mut session, &fans, &socket.listener, speed, seconds)
    })();
    let cleanup = session.finish();
    let _ = lock.set_modified(SystemTime::now());
    drop(socket);
    drop(lock);
    match (operation, cleanup) {
        (Ok(Some(mut stream)), Ok(())) => {
            let _ = writeln!(stream, "OK");
            Ok(())
        }
        (Ok(None), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(cleanup)) => Err(message(format!("{cleanup}; run sudo fans auto"))),
        (Err(error), Err(cleanup)) => {
            Err(message(format!("{error}; {cleanup}; run sudo fans auto")))
        }
    }
}

pub fn worker(fan: &str, speed: &str, time: &str) -> ExitCode {
    let mut acknowledged = false;
    let result = (|| {
        let fan = fan_id(fan).map_err(message)?;
        let speed = speed.parse().map_err(message)?;
        let seconds = time
            .parse::<u32>()
            .map_err(|error| message(error.to_string()))?;
        serve(fan, speed, seconds, &mut acknowledged)
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if acknowledged {
                if let Ok(error) = CString::new(error.to_string()) {
                    unsafe { syslog(3, c"fans: %s".as_ptr(), error.as_ptr()) };
                }
            } else {
                let _ = output(&error.to_string());
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fan::tests::SimulatedSmc;

    #[test]
    fn timed_background_session_restores_automatic_control() {
        let path = env::temp_dir().join(format!("fans-timer-{}.sock", std::process::id()));
        let socket = ControlSocket::bind(&path).unwrap();
        let bus = SimulatedSmc::two_fans();
        let fans = fan::discover(&bus).unwrap();
        let mut session = Session::new(&bus);
        let speed = Speed::Rpm(3200);
        let targets = session.prepare(&fans[..1], speed).unwrap();
        assert!(session.apply(&fans, targets, || false).unwrap());
        assert!(
            run_session(&mut session, &fans, &socket.listener, speed, 1)
                .unwrap()
                .is_none()
        );
        session.finish().unwrap();
        assert_eq!(bus.read(*b"F0md").unwrap().data[0], 0);
    }
}
